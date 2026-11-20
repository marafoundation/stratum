use crate::target::hash_rate_from_target;
use bitcoin::Target;
use tracing::debug;

/// Default minimum hashrate (H/s) if not specified.
const DEFAULT_MIN_HASHRATE: f32 = 1.0;

/// Most the believed hashrate may fall below the channel's declared hashrate while no shares arrive.
///
/// *Displacement* is that ratio, `d = H_true / H_believed`. A belief `d` times too low serves a
/// difficulty `d` times too easy, so a miner asked for `r*` shares a minute sends `r*·d` when it
/// returns. Bounding displacement bounds the flood.
///
/// A ratio rather than a count of eases, because a count only equals a ratio for one step size.
/// The two agreed while a silent channel took the fixed `÷3` arm, where two eases and a ratio of
/// `9` were the same bound; the form was deliberately changed to the ratio while they still agreed,
/// so the change was checkable as a no-op against an unchanged bound test. This patch removes that
/// arm, and the forms part company here: silence now eases through the estimator, so the number of
/// evaluations it takes to reach `9×` depends on the step size rather than being fixed at two.
/// `min_allowed_hashrate` is no substitute: from a 200 TH belief its `1.0` H/s default is some
/// thirty eases away.
///
/// Anchored on the declaration: [`VardiffState::declared_hashrate`] is the belief the first
/// evaluation is handed, which for a channel opened at its declared `nominal_hash_rate` is that
/// declaration, and only [`VardiffState::redeclare_nominal`] moves it after that. Shares never do,
/// because a fade is a run of small evidence, and an anchor that followed it would carry the bound
/// down with the belief. So this is a bound **per channel, not per outage**: a channel that goes dark
/// repeatedly rests no lower than a ninth of its declaration however often it does. A channel opened
/// at anything other than a declaration is anchored on that instead: a translator opens each SV1
/// miner, which declares nothing, at its configured minimum hashrate, so there the bound is a ninth
/// of that minimum, and a miner running at twice the minimum can be eased to `18×` below its truth.
///
/// Only silence is bounded. An evaluation that sees a share is not floored, so a miner that really
/// has declined below the bound is followed on its evidence, and nine leaves room for the partial
/// failures a miner still reports through: two of three hashboards lost leave a third of the
/// declaration, five of six a sixth. Where shares are rare compared with the evaluation cadence,
/// only the evaluations that see one can take the belief below the bound. And silence never raises a
/// belief: one that evidence has already taken below the bound is held there.
const MAX_SILENT_DISPLACEMENT: f32 = 9.0;

/// Share rate below which the decision threshold is sized from a Poisson interval rather than a
/// sequential test, in shares per minute.
///
/// Below this the per-window share count is small enough that its own sampling spread dominates,
/// so the threshold has to be widened by that spread or the controller chases counting noise. At
/// or above it there are enough shares per window for a sequential test to be the tighter choice.
pub(crate) const SPARSE_SPM_SEAM: f32 = 6.0;

/// Two-sided 99% normal quantile, used to widen the sparse-branch threshold by the sampling
/// spread of the observed share count.
const POISSON_Z: f64 = 2.576;

/// Floor on the *base* threshold, as a fraction, before the directional multiplier and the
/// persistence discount scale it.
///
/// Both branches add this, so as a window lengthens and the evidence term vanishes, this is what
/// remains — the thing the fixed 15% ladder set far too high. Shared between them deliberately:
/// "how small a deviation is worth acting on" is one policy, not two.
///
/// It is not the smallest deviation the controller will ever act on, and the difference is the
/// point. [`TIGHTEN_MULTIPLIER`] scales it too, so on a long window the loosening bar approaches
/// this 5% while the tightening bar approaches `5% × 8 = 40%`, or 16% once a same-direction run
/// has earned its full discount. Over-delivery below that is never corrected at any window length.
///
/// That gap is the asymmetric dead zone, and it is deliberate: it is where the controller's
/// settled offset comes from. Widening this constant or narrowing the multiplier moves the dead
/// zone and therefore moves the offset.
///
/// # Why this value, and it is not the reason this comment used to give
///
/// **The derivable justification is a noise floor.** Firing on counting noise requires the decaying
/// threshold to reach the noise level, `ev(w) + floor <= sigma`; so if `floor >= sigma` there is no
/// window that satisfies it and noise-driven hunting is impossible at any window length. At the
/// shipped memory `0.05` sits at `1 sigma` for `r*tau = 12 000` — 33.3 shares a minute — and at
/// `0.949 sigma` at [`REFERENCE_SPM`]. So the value very nearly pins hunting to impossible at the
/// rate the rest of the boundary is calibrated against, by arithmetic and with no appeal to miner
/// behaviour.
///
/// **What this comment asserted instead, for months, was that the dead zone "parks the excursion
/// band below the level at which a switch-miner leaves" — and that threshold has never been
/// sourced.** It is an amplitude claim; the only number attached to it anywhere is a *duration*, a
/// 600–1800 s repointing delay introduced hypothetically. Six places in the corpus inherit the claim
/// from this comment, so it is labelled here rather than repeated: **assumption, unmeasured.**
///
/// Measured since, and it does not vindicate the sentence so much as make it unnecessary: across 19
/// production units held at an identical difficulty, spanning `1.57x` in sustained misplacement over
/// 259 unit-hours, **zero departed** — an upper bound of one per 3.6 unit-days at up to `1.372x`.
/// Whether those units run any switching policy at all is unknown, so read it as a bound on the
/// hazard and not as a threshold.
///
/// **The offset is a fraction of the threshold in force, not a figure in percent**: it is bounded at
/// `0.206` of that threshold (worst, at 6 shares a minute), and because the threshold is itself wide at
/// sparse rates the largest offset in percent is at 2 shares a minute instead: `19.35%` against a
/// `116%` bar, `0.167` of it. Both readings are held by
/// `regimes::a_stable_channel_is_left_largely_alone`. An earlier form of this comment cited a single
/// `−6.12%` in simulation, which was one rate's reading standing in for a rate-dependent quantity —
/// and measured against the broken feed besides. The `−6.96%` hardware figure is unaffected, having
/// come off a rig rather than the harness, but it is likewise one deployment's rate, and it **cannot be
/// converted to the ratio form** from anything recorded here: the threshold in force was not captured
/// alongside it. So the two halves of this offset are still quoted in different units, and closing that
/// needs the rig to log the bar it was applying — one field, and the next hardware run can supply it.
pub(crate) const MIN_THRESHOLD_FRACTION: f64 = 0.05;

/// Deviation required after one minute of observation, as a fraction, on the dense branch.
///
/// Divided by the window's length in minutes, so the requirement relaxes as observation
/// accumulates: a deviation too small to act on after one minute becomes actionable after several.
///
/// Named for what it is rather than for a method. An earlier form of this called itself a CUSUM,
/// after the cumulative-sum control chart, but nothing here accumulates anything — the value is a
/// fixed requirement divided by elapsed time. Importing the name would have promised a sequential
/// test the code does not perform.
pub(crate) const EVIDENCE_AT_ONE_MINUTE: f64 = 1.5;

/// Share rate at which [`EVIDENCE_AT_ONE_MINUTE`] is calibrated, in shares per minute.
///
/// A channel run at `k` times this rate sees `k` times as many shares per window, and a count's
/// *relative* spread falls as `1/sqrt(count)` — so the same window carries `sqrt(k)` times the
/// resolving power. The requirement is scaled by `sqrt(k)` to match, which keeps the false-fire
/// rate roughly flat across deployments rather than letting a high-rate channel retarget on noise
/// a low-rate one would ignore.
pub(crate) const REFERENCE_SPM: f64 = 30.0;

/// Extra evidence required before *tightening*, as a multiple of the loosening requirement.
///
/// Tightening is the direction that can compound: raise the difficulty on a miner that is already
/// slowing and it delivers still fewer shares, which reads as slower again. Loosening cannot
/// compound that way, so the two directions do not warrant the same burden of proof.
///
/// Safe here only because a share is worth its own difficulty. A miner producing `H/D` shares at
/// difficulty `D` is credited `(H/D)·D = H`, so `D` cancels and easing the difficulty pays nothing
/// extra — measured at zero gain under difficulty-weighted accounting, against `+29.4%` under
/// share-count accounting. The same asymmetry on a chain, where a solution pays a fixed reward
/// regardless of difficulty, was farmed: Bitcoin Cash's Emergency Difficulty Adjustment shipped in
/// August 2017 and was replaced within months. The mechanism is not safe in general; it is safe
/// under this accounting.
pub(crate) const TIGHTEN_MULTIPLIER: f64 = 8.0;

/// How much the threshold relaxes per extra observation pointing the same way, as a fraction.
///
/// A deviation that keeps appearing in the same direction is different evidence from one that
/// flickers: a shortfall seen five evaluations running is more likely real than five coincidences,
/// while noise changes sign and earns nothing. So the bar comes down as the direction repeats, and
/// resets the moment it reverses.
pub(crate) const DIRECTION_DISCOUNT_PER_OBSERVATION: f64 = 0.06;

/// Ceiling on the accumulated same-direction discount, as a fraction.
///
/// Without a ceiling a long run would drive the threshold to zero and the controller would act on
/// noise indefinitely.
pub(crate) const MAX_DIRECTION_DISCOUNT: f64 = 0.6;

/// Run length at which the discount reaches [`MAX_DIRECTION_DISCOUNT`].
///
/// The stored run is clamped here. Counting past the point where the count changes nothing would
/// keep state whose value is never read.
const DIRECTION_RUN_AT_MAX_DISCOUNT: u32 =
    1 + (MAX_DIRECTION_DISCOUNT / DIRECTION_DISCOUNT_PER_OBSERVATION) as u32;

/// Least extra evidence tightening ever requires, as a multiple of the loosening requirement.
///
/// [`TIGHTEN_MULTIPLIER`] is the burden of proof at a fresh run, and the discount erodes it, because
/// the discount scales the whole threshold and applies to both directions. So the multiplier the
/// controller actually enforces is a *range*, of which this is the floor, and it is the number that
/// governs: an asymmetry that survives only at run 1 is not an asymmetry.
///
/// Derived, because it is the product of two constants chosen separately and it is not obvious from
/// either. The assertion below is the part worth having. The two can be tuned into an *inversion* --
/// at a discount ceiling above `1 - 1/TIGHTEN_MULTIPLIER`, currently `0.875`, a sustained run makes
/// tightening require *less* evidence than loosening, which reverses the safety property the
/// multiplier exists for rather than merely weakening it. Nothing else in the file would notice, so
/// the relation is enforced here at compile time.
// Read by the relation test and by the assertion below, neither of which rustc counts as a use.
#[allow(dead_code)]
pub(crate) const MIN_EFFECTIVE_TIGHTEN_MULTIPLIER: f64 =
    TIGHTEN_MULTIPLIER * (1.0 - MAX_DIRECTION_DISCOUNT);
// `assertions_on_constants`: folding to `true` is exactly what is wanted here — the assertion is a
// compile-time check on a relation between constants, and it fires by failing to compile.
#[allow(clippy::assertions_on_constants)]
const _: () = assert!(
    MIN_EFFECTIVE_TIGHTEN_MULTIPLIER > 1.0,
    "the same-direction discount has eroded the tighten asymmetry past parity: at this discount \
     ceiling a sustained run makes tightening cheaper than loosening, inverting the property \
     TIGHTEN_MULTIPLIER exists for"
);

/// Fraction of the gap to the new estimate that a first retarget closes.
///
/// A full retarget jumps the belief straight to the estimate. That is the largest move consistent
/// with the evidence, and on a tick-quantised loop it is slightly too large — the estimate carries
/// the sampling noise of one window, so moving the whole way transfers that noise into the
/// difficulty. Moving part of the way keeps most of the correction and leaves the rest to the next
/// evaluation, which has fresh evidence.
pub(crate) const STEP_FRACTION_BASE: f32 = 0.2;

/// Extra fraction closed per consecutive retarget in the same direction.
///
/// Repeated moves the same way say the partial steps are not keeping up, so the steps grow. A
/// reversal resets to [`STEP_FRACTION_BASE`], because the direction changing is evidence the previous run had
/// gone far enough.
pub(crate) const STEP_FRACTION_GROWTH: f32 = 0.05;

/// Ceiling on the fraction a single retarget may close.
///
/// Defensive rather than load-bearing: it takes nine consecutive same-direction retargets to reach,
/// and the longest run observed in a measured `3x` step response was six, so in that scenario the
/// ceiling never binds and the effective range is `0.2` to `0.45`.
pub(crate) const STEP_FRACTION_MAX: f32 = 0.6;

/// Consecutive same-direction retargets at which the step fraction reaches [`STEP_FRACTION_MAX`].
///
/// Derived rather than written down, so it cannot drift from the three constants it depends on.
/// The stored run is clamped here, so it never holds a value that changes nothing.
const RUN_AT_MAX_STEP_FRACTION: u32 =
    1 + ((STEP_FRACTION_MAX - STEP_FRACTION_BASE) / STEP_FRACTION_GROWTH) as u32;

/// Most one evaluation may multiply or divide the believed hashrate by.
///
/// One window of evidence should not be able to move the belief arbitrarily far, in either
/// direction, however large the deviation it reports.
///
/// Replaces a one-sided special case that multiplied by 10, 5 or 3 according to which of three
/// elapsed-time buckets the window fell in. Two shapes were wrong there. Bucketing by elapsed time
/// duplicated what the threshold already does with the window — a short window is already held to a
/// higher evidence bar, so widening its permitted step pulls against that. And the factor applied
/// to the *pre-move* estimate rather than to the move made, so once retargets became partial the
/// documented factor was never the factor applied.
///
/// `2.0` is not uniformly tighter than what it replaces, and the comparison worth making is a
/// trajectory rather than a pair of constants. Measured against a source whose share rate does not
/// respond to the target, the buckets applied steps anywhere from `×1.40` to `×6.40` depending on
/// window length and how far a same-direction run had grown the step fraction; this bound applies
/// `×2.00` on every fire. So it is looser than the buckets at the start of a long-window run and
/// tighter everywhere else.
///
/// Sixty evaluations against that source, `k` being the multiple of the target rate delivered:
///
/// | source            | buckets     | this bound  |
/// |-------------------|-------------|-------------|
/// | `k=20`, 61 s      | `3.2e26×`   | `5.8e17×`   |
/// | `k=20`, 29 s      | `3.3e20×`   | `1.1e12×`   |
/// | `k=100`, 61 s     | `5.2e19×`   | `1.2e18×`   |
/// | `k=100`, 29 s     | `6.5e31×`   | `1.2e18×`   |
///
/// The gain is not monotone in intensity, and quoting one figure for it would mislead: it is
/// fourteen orders of magnitude at the worst bucket case and only `46×` at `k=100` with 61-second
/// windows. What the bound does buy unconditionally is that the displacement no longer depends on
/// the source at all — every row above is `2^60` once the bound binds.
///
/// This bounds the *rate* at which such a climb proceeds. It does not stop one — a bound on step
/// size cannot, because each step is individually warranted by the evidence in front of it.
/// Recognising that raising the difficulty is not reducing the share rate is a separate mechanism,
/// and is not attempted here.
///
/// **Its two arms are not equally alive, and that follows from the step fraction.** A retarget moves
/// `f` of the gap, so it lands at `h·(1 + f·(estimate/h − 1))`. Downward that cannot reach `h/ratio`
/// unless `f > 1/ratio`, whatever the estimate — at `f = 0.2` even an estimate of *zero* only reaches
/// `0.8·h`. So the easing arm is unreachable until a same-direction retarget run has grown `f` past
/// `1/MAX_STEP_RATIO`, and then it additionally needs the estimate to collapse by roughly `6×`. The
/// tightening arm has no such gate: it binds whenever the estimate exceeds `h·(1 + (ratio−1)/f)`,
/// which at `f = 0.2` is `6·h` and at `f = 0.6` is `2.67·h`.
pub(crate) const MAX_STEP_RATIO: f32 = 2.0;

/// Step fraction at which [`MAX_STEP_RATIO`]'s easing arm starts to be reachable at all.
///
/// Derived rather than written down, so it tracks the bound instead of restating it. The relation is
/// worth enforcing rather than only documenting: at `STEP_FRACTION_MAX <= 1/MAX_STEP_RATIO` the easing
/// arm is dead code at *every* run length, and a reader would have no way to tell from either constant.
/// It is live here by `0.1` of step fraction — reached at a retarget run of 8 against a clamp of 9 —
/// so the margin is thin, and shrinking `STEP_FRACTION_MAX` or raising `MAX_STEP_RATIO` closes it.
// As above: read by the relation test and by the assertion, neither of which counts as a use.
#[allow(dead_code)]
pub(crate) const STEP_FRACTION_ENGAGING_THE_EASING_BOUND: f32 = 1.0 / MAX_STEP_RATIO;
#[allow(clippy::assertions_on_constants)]
const _: () = assert!(
    STEP_FRACTION_MAX > STEP_FRACTION_ENGAGING_THE_EASING_BOUND,
    "MAX_STEP_RATIO's easing arm is unreachable at every step fraction the accelerating retarget can \
     produce, so it is dead code: a partial step of f cannot divide the belief by more than 1/(1-f)"
);

/// Longest window the dense threshold is allowed to be measured over, in seconds.
///
/// The dense branch carries an evidence term `EVIDENCE_AT_ONE_MINUTE / window_minutes`, and the
/// window runs from the last retarget -- so on a channel that submits shares but never fires it grows
/// without bound and that term decays to nothing, leaving the bare `MIN_THRESHOLD_FRACTION`. Bounding
/// the window bounds the term from below, which bounds the threshold from below.
///
/// What it buys, as a lift: at 6.45 shares a minute the evidence term cannot fall below 4.64 pp, so the
/// asymptotic bar is 9.64 pp rather than the bare 5.00 pp floor. Measured on a stable channel, which is
/// the case it exists for, that cuts unnecessary retargets 1.3x at 6 shares a minute (3.08 an hour to
/// 2.42) and 2.1x at 12 (1.75 to 0.83).
///
/// The same lift is the cost. The term is a term *in the threshold*, so holding it up delays every
/// retarget the threshold gates, including the wanted ones: a real decline on a long-quiet channel
/// must clear more before it is acted on.
///
/// **Where 900 comes from, and what it is not.** The estimator's own spread is
/// `sigma = sqrt(30 / (r * tau))` -- see [`EWMA_TAU_SECS`] -- so a bar below `sigma` is a bar the
/// controller's own wobble clears. Requiring the capped bar to sit at `sigma` gives a cap of
/// `60 * EVIDENCE_AT_ONE_MINUTE * sqrt(r / REFERENCE_SPM) / (sigma - MIN_THRESHOLD_FRACTION)`, which at
/// the shipped `tau` is 593 s at 6 shares a minute, 1708 s at 12, and diverges as `sigma` falls to the
/// floor near 33. So a single constant cannot be `sigma`-matched across the band, and **900 is the
/// matched value at about 8 shares a minute** -- looser than matched below that, tighter than needed
/// above it. It is a defensible middle rather than a derivation, and the rate-aware form is the open
/// question. The earlier claim that it was derived cited `tau = 1200 s`, a candidate this branch does
/// not ship; at `tau = 360` the same AR(1) up-crossing estimate gives about 1.3x rather than the 2.4x
/// quoted, so the measurement above is what the cap rests on.
pub(crate) const WINDOW_CAP_SECS: u64 = 900;

/// Shortest window an evaluation will act on, in seconds.
///
/// Was an unnamed `15` inline. Named rather than derived, because it is not the threshold's job done
/// twice: [`Self::dense_threshold`] deliberately does not clamp its window at one minute, so a short
/// window already yields a proportionally higher bar and the bar alone refuses ordinary noise measured
/// over a moment. What the bar cannot refuse is a *large* deviation measured over a moment — a channel
/// whose declared nominal is a hundredfold out reports thousands of percent on its first evaluation and
/// clears any bar — so this is a rate limiter on the retarget loop rather than a second noise gate, and
/// what it bounds is how often [`MAX_STEP_RATIO`] may be spent.
const MIN_EVALUATION_INTERVAL_SECS: u64 = 15;

/// Cadence the controller is nominally evaluated at, in seconds.
///
/// Not enforced and not enforceable here: how often `try_vardiff` is called is the caller's, and
/// [`MIN_EVALUATION_INTERVAL_SECS`] is the only thing this crate says about it. It exists because the
/// estimator's spread depends on the interval as well as the rate, so any design-time comparison of a
/// threshold against that spread has to name a cadence, and this is the one the figures in this file are
/// quoted at.
#[allow(dead_code)] // read by the sigma helpers, which are test-only.
const NOMINAL_TICK_SECS: u64 = 60;

/// Time constant of the EWMA estimator, in seconds.
///
/// Old evidence decays on the clock at `e^(−Δt/tau)`, which is what makes the window unable to
/// entrench: it forgets whether or not the controller ever decides to act.
///
/// It also sets how precisely anything can be known. The estimator's relative spread is
/// `sigma = sqrt(30 / (r * tau))` with `r` in shares per minute -- 20.4% at 2, 11.8% at 6, 5.3% at 30 --
/// so `r * tau` is the only quantity that buys precision, and `tau` is the only half of it this crate
/// controls. Buying precision with `tau` costs agility, which is why this is a balance and not a
/// maximum.
///
/// **Which cell strikes that balance was re-derived against the repaired sampler, and it is the dense
/// end, not the sparse one** (`tau_split.rs`; the earlier rationale here named the 2-4 share rates and
/// was measured against the broken feed). On a sustained 5 %/hr decline this value leaves every rate
/// below the calibration rate settling in *under*-difficulty -- −12.49 % at 2 shares a minute, rising
/// monotonically with rate to +1.90 % at 30 -- so the only cell on the over-difficulty side is the
/// densest, and it is the first to cross the 5 % gate as `tau` grows, at 1080. On that decline every cell
/// is inside the gate at 720, which read as about a factor of two of headroom above this value.
///
/// **That headroom is not there, and the corner that settles it is measured.**
/// `wander::the_shallow_declines_memory_headroom_does_not_survive_a_steeper_one` runs the case where a
/// sleepier memory and a deeper disturbance push the settled position the same way -- a 10 %/hr decline
/// under hot wander. There this value holds every rate inside the gate (worst +2.62 % at 30 spm) and one
/// step sleepier puts 30 spm outside it (+5.31 %). The steadiness gain that motivated raising it is
/// sparse-only besides: under hot wander it vanishes at the dense end (0.97x at 12 spm, against 1.11x
/// at 2). So the remaining live option is a `tau` split in the sparse band rather than a raise, which
/// `tau_split.rs` notes is two lines and a calibration decision.
///
/// What is settled is that this value is not selected by the
/// sparse rates, so an argument for moving it has to be made at the top of the band.
pub(crate) const EWMA_TAU_SECS: u64 = 360;

/// Memory of the share-count dispersion estimate, in seconds.
///
/// The dense bar is scaled by the estimate's own spread and widened by the measured dispersion of
/// the counts (see [`VardiffState::dense_threshold_dispersed`]). Dispersion is a property of how a
/// miner and its path deliver shares, which changes slowly, so it is averaged over five of the
/// estimator's memories.
pub(crate) const DISPERSION_TAU_SECS: f64 = 1800.0;

/// Responsive mode ([`VardiffState::responsive`]): the fewest shares a window must hold before the
/// controller moves the whole way on it, in a fresh start or a restart.
///
/// A large ratio is not the same as precise evidence: two minutes after a silence, or a burst of
/// clustered shares at a sparse rate, read as overwhelming while carrying little information. Sixteen
/// shares put a rate estimate within about `1/sqrt(16) = 25%`. A restart counts them as
/// `shares / max(1, dispersion)`, so clustered shares count for less.
pub(crate) const RESPONSIVE_MIN_EFFECTIVE_SHARES: f64 = 16.0;

/// Responsive mode: the bound on a fresh start or a restart, which move the whole way to an estimate
/// taken from a clean window.
pub(crate) const RESPONSIVE_RESTART_MAX_STEP_RATIO: f32 = 32.0;

/// Responsive mode: a restart needs the last two evaluations' shares to be at least this many times
/// off the belief, either way...
pub(crate) const RESPONSIVE_RESTART_MIN_RATIO: f64 = 2.0;

/// ...and this many standard deviations off it, the deviation measured against
/// `sqrt(expected * max(1, dispersion))`.
pub(crate) const RESPONSIVE_RESTART_Z: f64 = 6.0;

/// Responsive mode: the restart's window, in evaluation periods.
const RESPONSIVE_RESTART_WINDOW: u64 = 2;

/// Doubt ease ([`VardiffState::with_doubt`]): the drop CUSUM's alarm level, in nats. A one-sided
/// Poisson CUSUM for a halving of the share rate against the belief at its last neutral point.
/// At 3.5, a steady channel at 6 shares a minute alarms about once every three hours.
const DOUBT_THRESHOLD_NATS: f64 = 3.5;

/// Doubt ease: how far an alarm eases the belief, as a ratio. Never below the silence floor.
const DOUBT_EASE_RATIO: f64 = 0.5;

/// Doubt ease state: a one-sided CUSUM for a drop, and the ease it is holding, if any.
#[derive(Debug, Clone)]
struct DoubtState {
    /// The CUSUM, in nats, divided by the measured dispersion.
    cusum: f64,
    /// The belief the CUSUM measures against: the belief at its last neutral point.
    reference: Option<f64>,
    /// The ratio of the ease being held, while one is.
    held: Option<f64>,
}

use super::{
    clock::{Clock, SystemClock},
    error::VardiffError,
    Vardiff,
};
use std::sync::Arc;

/// Test-only: which of the three window-cap forms a controller applies.
///
/// The cap bounds the window the threshold's evidence term is measured over, which bounds the bar from
/// below. What it should bound it *to* is rate-dependent, and the shipped form answers that with a
/// constant plus a seam gate. These are the two candidates that were measured against it.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowCapForm {
    /// What ships: [`WINDOW_CAP_SECS`] at or above [`SPARSE_SPM_SEAM`], uncapped below it.
    Shipped,
    /// [`VardiffState::sigma_matched_window_secs`] at every rate -- one rule, no seam, no gate.
    ///
    /// **Measured and rejected**, for two independent reasons; see `window_cap_form.rs`. It is looser
    /// than the shipped constant above about 8 shares a minute, so it costs the retargets the cap exists
    /// to prevent, and capping the sparse window at all costs settled over-difficulty on a slow decline
    /// however far out the cap is placed.
    SigmaMatched,
    /// The shipped form, never looser than the `sigma`-matched window: `min` of the two above the seam,
    /// uncapped below it.
    ///
    /// The residue of the rejected form. It keeps the seam gate, so it cannot reintroduce the sparse
    /// failure, and it changes nothing above 8 shares a minute, where the constant is already the
    /// tighter of the two -- so it is confined to the band between the seam and 8, which is where
    /// `relations.rs` records the two constants disagreeing.
    TighterOfBoth,
}

/// Represents the dynamic state for a variable difficulty (Vardiff) connection.
///
/// Tracks performance and adjusts the mining target to achieve a desired share rate.
///
/// Construct with [`VardiffState::new`] or [`VardiffState::new_with_min`]. The struct is
/// `#[non_exhaustive]` so that controller state can be added without a breaking change:
/// every field of a constructible `pub` struct is part of its public API, whether the field
/// itself is `pub` or private, so without this attribute each added field forces a major
/// version. Nothing is constructing this by struct literal — the only literal is in
/// `new_with_min` below — so the attribute costs callers nothing.
#[derive(Debug)]
#[non_exhaustive]
pub struct VardiffState {
    /// Count of shares received since the last difficulty adjustment.
    pub shares_since_last_update: u32,
    /// Unix timestamp (seconds) of the last difficulty adjustment.
    pub timestamp_of_last_update: u64,
    /// The lowest hashrate (H/s) the system will allow; values below this are clamped.
    pub min_allowed_hashrate: f32,
    /// Source of "current time". Defaults to [`SystemClock`], so production behaviour is
    /// unchanged; tests substitute a [`MockClock`] to drive elapsed time explicitly.
    ///
    /// [`MockClock`]: super::clock::MockClock
    clock: Arc<dyn Clock>,
    /// The declared hashrate the silence bound is anchored on: an evaluation that sees no shares may
    /// not ease the belief below `declared_hashrate / MAX_SILENT_DISPLACEMENT`. `0.0` means "not yet
    /// anchored"; the first evaluation anchors it to the opening belief, and only
    /// [`VardiffState::redeclare_nominal`] moves it after that.
    declared_hashrate: f32,
    /// Unix timestamp (seconds) of the last *evaluation*, as distinct from the last retarget.
    ///
    /// The estimator needs its own clock reference. `timestamp_of_last_update` advances only when
    /// the controller retargets, so it measures the window the decision boundary cares about. The
    /// EWMA consumes the pending share count on every evaluation, so its interval is the gap since
    /// the previous evaluation; dividing one by the other would pair a single evaluation's shares
    /// with the time since the last retarget and under-read the rate by exactly the factor by
    /// which the channel had gone unretargeted.
    timestamp_of_last_evaluation: u64,
    /// EWMA-smoothed share rate, in shares per minute. Difficulty-relative: it is rescaled on
    /// every retarget by [`VardiffState::rescale_ewma`].
    rate: f64,
    /// Direction of the last evaluation's move: `+1` tightening, `-1` loosening, `0` unset.
    last_direction: i8,
    /// Direction of the last *retarget*, as distinct from the last evaluation. Kept separately
    /// because the two count different events: the threshold discount responds to how long a
    /// deviation has persisted across evaluations, while the step fraction responds to how many times the
    /// controller has actually moved the belief the same way. Most evaluations do not retarget, so
    /// one counter cannot serve both.
    last_fire_direction: i8,
    /// Consecutive retargets in the same direction, counting the most recent.
    consecutive_fires_same_direction: u32,
    /// How many consecutive evaluations have moved the same way, counting the current one.
    consecutive_same_direction: u32,
    /// Whether `rate` holds an observation yet. An unseeded filter takes its first observation
    /// whole rather than blending it against a zero prior, which would start every channel with a
    /// fictitious idle period.
    rate_seeded: bool,
    /// Measured dispersion of the per-evaluation share counts: an EWMA of
    /// `(n_k - n_{k-1})^2 / (n_k + n_{k-1})` over consecutive counts, which reads 1 for Poisson
    /// arrivals and more when shares arrive in clusters. Consecutive differences count a change in
    /// level once, rather than as dispersion. Starts at 1.
    dispersion: f64,
    /// The previous evaluation's share count, for [`VardiffState::dispersion`].
    previous_pending_shares: Option<u32>,
    /// The decision threshold used by the most recent evaluation, in percent, or `None` before the
    /// first one.
    ///
    /// Recorded because **the threshold is what bounds settled error**, and nothing outside this
    /// module could see it. A threshold controller does not act below its threshold, so its settled
    /// position is bounded by this number and not by any criterion written beneath it — which is why
    /// tests that want to reason about settled error had been recomputing the threshold formula
    /// alongside the implementation, free to drift from it. Read it with
    /// [`VardiffState::last_threshold_pct`].
    last_threshold_pct: Option<f64>,
    /// Whether the responsive changes are on. See [`VardiffState::responsive`].
    responsive: bool,
    /// Responsive mode: when the current run of same-direction retargets began, for a tightening run
    /// that began with a restart.
    run_start_secs: Option<u64>,
    /// Responsive mode: whether the current retarget run began with a restart.
    run_from_restart: bool,
    /// Doubt ease, when on. See [`VardiffState::with_doubt`].
    doubt: Option<DoubtState>,
    /// Doubt ease: the restart waits while an ease is held.
    restart_paused: bool,
    /// Test-only: run the *validated champion's* sparse boundary instead of this one.
    ///
    /// Below [`SPARSE_SPM_SEAM`] the configuration the simulation framework selected does not apply
    /// the tighten multiplier or the persistence discount at all: its boundary switches to a bare,
    /// symmetric Poisson interval there, and only the dense arm carries the directional machinery.
    /// This controller applies both at every rate, because it sizes the base by branch and then
    /// scales it once, after the dispatch. So the two artifacts agree above the seam and disagree
    /// below it, and the regime where they disagree is the one with the least evidence per decision.
    ///
    /// Which of the two should ship is a calibration question, not a correctness one, and it is not
    /// this flag's to answer. The flag exists so the gap can be *measured* on the trajectory harness
    /// rather than argued from the formulas, and so that closing it becomes a test change someone has
    /// to look at. See `test/sparse_parity.rs`.
    #[cfg(test)]
    champion_sparse_boundary: bool,
    /// Test-only: which window-cap form this controller applies. See [`WindowCapForm`].
    #[cfg(test)]
    window_cap_form: WindowCapForm,
    /// Test-only: run the estimator at a different time constant. `None` uses [`EWMA_TAU_SECS`].
    ///
    /// Varied by `tau_split.rs`, which asks whether the shipped memory is selected by rates most
    /// channels do not run at.
    #[cfg(test)]
    tau_override_secs: Option<u64>,
    /// Test-only: `(split_rate, below, at_or_above)` -- two memories either side of an arbitrary rate.
    ///
    /// The split rate is a parameter rather than [`SPARSE_SPM_SEAM`] because the two are not the same
    /// number: the seam is where the count-based bar stops dominating, and the rate where a sleepier memory
    /// starts failing the decline gate is a different question. Takes precedence over
    /// [`Self::tau_override_secs`], so a split arm is unambiguous.
    #[cfg(test)]
    tau_split_secs: Option<(f32, u64, u64)>,
}

impl VardiffState {
    /// Creates a new `VardiffState` with the default minimum hashrate.
    ///
    /// # Arguments
    /// * `estimated_hashrate` - The initial hashrate estimate.
    pub fn new() -> Result<Self, VardiffError> {
        Self::new_with_min(DEFAULT_MIN_HASHRATE)
    }

    /// Creates a new `VardiffState` with a specific minimum hashrate.
    ///
    /// # Arguments
    /// * `min_allowed_hashrate` - The minimum hashrate to enforce. A non-positive or non-finite
    ///   value is meaningless as a floor (and would reintroduce the division-by-zero that
    ///   [`Vardiff::try_vardiff`] guards against), so it falls back to the default.
    pub fn new_with_min(min_allowed_hashrate: f32) -> Result<Self, VardiffError> {
        Self::new_with_clock(min_allowed_hashrate, Arc::new(SystemClock))
    }

    /// Creates a new `VardiffState` reading time from `clock`.
    ///
    /// The controller's behaviour is a function of elapsed time — which window has passed, how
    /// long a channel has been silent, how many evaluations have gone by without acting — so
    /// testing it means controlling the clock rather than waiting on one. [`VardiffState::new`]
    /// and [`VardiffState::new_with_min`] supply [`SystemClock`] and behave exactly as before.
    ///
    /// # Arguments
    /// * `min_allowed_hashrate` - As [`VardiffState::new_with_min`].
    /// * `clock` - Time source. Shared, because the algorithm reads it while a test driver
    ///   advances it.
    pub fn new_with_clock(
        min_allowed_hashrate: f32,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, VardiffError> {
        let timestamp_secs = clock.now_secs()?;

        let min_allowed_hashrate = if min_allowed_hashrate.is_finite() && min_allowed_hashrate > 0.0
        {
            min_allowed_hashrate
        } else {
            DEFAULT_MIN_HASHRATE
        };

        Ok(VardiffState {
            shares_since_last_update: 0,
            timestamp_of_last_update: timestamp_secs,
            min_allowed_hashrate,
            clock,
            declared_hashrate: 0.0,
            timestamp_of_last_evaluation: timestamp_secs,
            last_direction: 0,
            last_fire_direction: 0,
            consecutive_fires_same_direction: 0,
            consecutive_same_direction: 0,
            rate: 0.0,
            rate_seeded: false,
            dispersion: 1.0,
            previous_pending_shares: None,
            last_threshold_pct: None,
            responsive: false,
            run_start_secs: None,
            run_from_restart: false,
            doubt: None,
            restart_paused: false,
            #[cfg(test)]
            champion_sparse_boundary: false,
            #[cfg(test)]
            window_cap_form: WindowCapForm::Shipped,
            #[cfg(test)]
            tau_override_secs: None,
            #[cfg(test)]
            tau_split_secs: None,
        })
    }

    /// Turns on the responsive changes. Consuming, so a controller is chosen once, at construction.
    ///
    /// Off by default, and with them off nothing below changes. They keep the controller's linear core
    /// -- the EWMA on the share rate, the rescale after a retarget, and every move a part of the way
    /// toward the estimate -- and change when and how far it moves:
    ///
    /// 1. **A fresh start.** A channel's first evaluation seeds its rate from that window alone, with no
    ///    EWMA lag. If the window held at least `RESPONSIVE_MIN_EFFECTIVE_SHARES` shares and the
    ///    deviation clears the loosening bar (not tightening's [`TIGHTEN_MULTIPLIER`]), the belief moves
    ///    the whole way to that estimate, bounded by [`RESPONSIVE_RESTART_MAX_STEP_RATIO`].
    /// 2. **A restart.** When the last two evaluations' shares are at least
    ///    [`RESPONSIVE_RESTART_MIN_RATIO`] times off the belief and [`RESPONSIVE_RESTART_Z`] standard
    ///    deviations off it, with at least `RESPONSIVE_MIN_EFFECTIVE_SHARES` effective shares and at or
    ///    above [`SPARSE_SPM_SEAM`], the estimate is re-seeded from those two evaluations and the belief
    ///    moves the whole way to it, bounded by `RESPONSIVE_RESTART_MAX_STEP_RATIO`.
    /// 3. **The tightening clock after a restart.** Through a run of tightening retargets that began
    ///    with a restart, the bar's window runs from the run's first move rather than restarting at
    ///    each one, so the last stretch after a large rise isn't paced by the bar's reset.
    ///
    /// Every other move takes the usual partial step and [`MAX_STEP_RATIO`] bound.
    ///
    /// Every move is still `belief + g (estimate - belief)` with `0 < g <= 1`, so in the noise-free
    /// limit the controller cannot diverge: `V = kappa^2 + c eps^2`, with `kappa` and `eps` the
    /// estimate's and the belief's relative errors, never rises from one evaluation to the next for
    /// `0 < c < (1 - alpha^2) / alpha^2`, `alpha` the EWMA's per-period decay.
    pub fn responsive(mut self) -> Self {
        self.responsive = true;
        self
    }

    /// Whether the responsive changes are on.
    pub fn is_responsive(&self) -> bool {
        self.responsive
    }

    /// Turns on the doubt ease, on top of the responsive mode. Consuming, like [`Self::responsive`].
    ///
    /// Beside the controller runs a one-sided CUSUM for a drop: each evaluation adds
    /// `(lambda / 2 - n * ln 2) / max(1, dispersion)`, where `n` is the evaluation's shares and
    /// `lambda` the shares expected at the belief of its last neutral point, floored at zero. At
    /// [`DOUBT_THRESHOLD_NATS`] the belief eases by [`DOUBT_EASE_RATIO`], not below the silence
    /// floor, and the ease is held: the restart waits. When the CUSUM is back at zero the ease is
    /// withdrawn to the controller's own estimate, never past the level before the ease nor below
    /// the current belief.
    pub fn with_doubt(mut self) -> Self {
        self.doubt = Some(DoubtState { cusum: 0.0, reference: None, held: None });
        self
    }

    /// Whether the doubt ease is on.
    pub fn has_doubt(&self) -> bool {
        self.doubt.is_some()
    }

    /// The doubt ease's CUSUM and whether it is holding an ease, for logging.
    pub fn doubt_state(&self) -> Option<(f64, bool)> {
        self.doubt.as_ref().map(|d| (d.cusum, d.held.is_some()))
    }

    /// Re-anchors the silence bound on a newly declared hashrate, such as the `nominal_hash_rate`
    /// an `UpdateChannel` carries.
    ///
    /// This is the only way the anchor moves once the first evaluation has set it, so it is for an
    /// explicit declaration and not for anything derived from shares. A value that is not a
    /// positive, finite number is refused and the previous anchor stands: a proxy declares `0.0`
    /// while no mining devices are connected, and an anchor of zero would bound nothing.
    pub fn redeclare_nominal(&mut self, nominal_hash_rate: f32) {
        if nominal_hash_rate.is_finite() && nominal_hash_rate > 0.0 {
            self.declared_hashrate = nominal_hash_rate;
        }
    }

    /// Test-only: switch the sparse arm to the validated champion's boundary.
    ///
    /// See [`VardiffState::champion_sparse_boundary`]. Consuming, so an arm is chosen once at
    /// construction and cannot be flipped mid-trajectory.
    #[cfg(test)]
    pub(crate) fn with_champion_sparse_boundary(mut self) -> Self {
        self.champion_sparse_boundary = true;
        self
    }

    /// Test-only: apply a different window-cap form. See [`WindowCapForm`].
    ///
    /// Consuming, so a form is chosen once at construction and cannot change mid-trajectory.
    #[cfg(test)]
    pub(crate) fn with_window_cap_form(mut self, form: WindowCapForm) -> Self {
        self.window_cap_form = form;
        self
    }

    /// Test-only: run the estimator at `tau_secs` instead of [`EWMA_TAU_SECS`].
    ///
    /// Consuming, for the same reason: the memory cannot change mid-trajectory.
    #[cfg(test)]
    pub(crate) fn with_tau_secs(mut self, tau_secs: u64) -> Self {
        self.tau_override_secs = Some(tau_secs.max(1));
        self
    }

    /// Test-only: run a different memory either side of `split_rate`.
    #[cfg(test)]
    pub(crate) fn with_tau_split(mut self, split_rate: f32, below: u64, at_or_above: u64) -> Self {
        self.tau_split_secs = Some((split_rate, below.max(1), at_or_above.max(1)));
        self
    }

    /// Sets the count of shares since the last update.
    /// The decision threshold the most recent evaluation used, in percent, or `None` before the
    /// first evaluation.
    ///
    /// **This is the quantity that bounds settled error.** The controller does not act while the
    /// deviation is below it, so wherever it stops is inside this number — a criterion asking for a
    /// settled error tighter than the threshold is asking for precision the trigger cannot deliver.
    /// Exposed so that a test can assert against the threshold actually used rather than against a
    /// copy of the formula, which would be free to drift from the implementation it is checking.
    ///
    /// It is the *directional, discounted* value, i.e. after the tighten multiplier and after the
    /// same-direction relaxation — the number the deviation was actually compared against, not the
    /// branch's base.
    pub fn last_threshold_pct(&self) -> Option<f64> {
        self.last_threshold_pct
    }

    pub fn set_shares_since_last_update(&mut self, shares_since_last_update: u32) {
        self.shares_since_last_update = shares_since_last_update;
    }

    /// Test-only: the current same-direction run and its recorded direction.
    #[cfg(test)]
    pub(crate) fn direction_run(&self) -> (i8, u32) {
        (self.last_direction, self.consecutive_same_direction)
    }

    /// Test-only: the recorded retarget direction and the length of the current retarget run.
    #[cfg(test)]
    pub(crate) fn fire_run(&self) -> (i8, u32) {
        (
            self.last_fire_direction,
            self.consecutive_fires_same_direction,
        )
    }

    /// Test-only: the EWMA's smoothed rate, in shares per minute.
    #[cfg(test)]
    pub(crate) fn ewma_rate(&self) -> f64 {
        self.rate
    }

    /// The estimator's own relative spread, as a fraction, for a channel evaluated every `dt_secs`.
    ///
    /// It is the scale every threshold has to be read against: a bar below `sigma` is a bar the
    /// controller's own wobble clears, so a deviation that crosses it is as likely to be the estimator
    /// moving as the miner.
    ///
    /// `1 / sqrt(lambda * n_eff)`: `lambda` shares arrive per evaluation and the filter averages
    /// `n_eff = (1 + alpha) / (1 - alpha)` of them. This is the exact form rather than the closed one,
    /// because the closed form is an approximation whose range of validity is worth not having to
    /// remember — see `the_closed_form_for_sigma_holds_at_the_nominal_cadence`. Matches the pinned
    /// research instrument's `ratio_std_for`.
    #[cfg(test)]
    pub(crate) fn estimator_spread_at(shares_per_minute: f32, dt_secs: u64) -> f64 {
        if shares_per_minute <= 0.0 || dt_secs == 0 {
            return f64::INFINITY;
        }
        let alpha = (-(dt_secs as f64) / (EWMA_TAU_SECS as f64)).exp();
        if !(0.0..1.0).contains(&alpha) {
            return f64::INFINITY;
        }
        let n_eff = (1.0 + alpha) / (1.0 - alpha);
        let lambda = shares_per_minute as f64 * (dt_secs as f64 / 60.0);
        1.0 / (lambda * n_eff).sqrt()
    }

    /// [`Self::estimator_spread_at`] at [`NOMINAL_TICK_SECS`].
    ///
    /// The spread depends on how often the controller is *asked*, which is a property of the caller and
    /// not of this crate. Every use of `sigma` here is a design-time comparison against a threshold, so
    /// it needs one cadence to quote, and the nominal one is it.
    #[cfg(test)]
    pub(crate) fn estimator_spread(shares_per_minute: f32) -> f64 {
        Self::estimator_spread_at(shares_per_minute, NOMINAL_TICK_SECS)
    }

    /// Window at which this rate's threshold has decayed to the estimator's own spread, in seconds, or
    /// `None` if it never does.
    ///
    /// This is what [`WINDOW_CAP_SECS`] is a single-valued stand-in for, and the reason one constant
    /// cannot do the job: the answer depends on the rate, through both the bar and `sigma`, and the two
    /// branches decay at different speeds. Solved rather than searched, once per branch.
    ///
    /// `None` above the rate where `sigma` has fallen to [`MIN_THRESHOLD_FRACTION`] -- about 33 shares a
    /// minute at the shipped `tau`. There the floor alone already holds the bar clear of the spread, so
    /// there is nothing for a cap to protect and capping would only cost reaction time.
    #[cfg(test)]
    pub(crate) fn sigma_matched_window_secs(shares_per_minute: f32) -> Option<u64> {
        let headroom = Self::estimator_spread(shares_per_minute) - MIN_THRESHOLD_FRACTION;
        if headroom <= 0.0 || !headroom.is_finite() || shares_per_minute <= 0.0 {
            return None;
        }
        let secs = if shares_per_minute < SPARSE_SPM_SEAM {
            // `Z/sqrt(lambda) + 0.5/lambda = headroom` is a quadratic in `u = sqrt(lambda)`:
            // `headroom*u^2 - Z*u - 0.5 = 0`. Only the positive root is a window.
            let u =
                (POISSON_Z + (POISSON_Z * POISSON_Z + 2.0 * headroom).sqrt()) / (2.0 * headroom);
            60.0 * u * u / shares_per_minute as f64
        } else {
            // `E*sqrt(r/REF)*60/t = headroom`, directly.
            60.0 * EVIDENCE_AT_ONE_MINUTE * (shares_per_minute as f64 / REFERENCE_SPM).sqrt()
                / headroom
        };
        secs.is_finite().then(|| secs.round() as u64)
    }

    /// The window this evaluation may measure over before the anchor is moved, or `None` for uncapped.
    ///
    /// Two forms. The shipped one is [`WINDOW_CAP_SECS`] above the seam and uncapped below it. The
    /// `sigma`-matched one is [`Self::sigma_matched_window_secs`] at every rate, which is the candidate
    /// that replaces both the constant and the seam gate with one rule -- see `window_cap_form.rs` for
    /// what it costs.
    fn window_cap_secs(&self, shares_per_minute: f32) -> Option<u64> {
        #[cfg(test)]
        match self.window_cap_form {
            WindowCapForm::SigmaMatched => {
                return Self::sigma_matched_window_secs(shares_per_minute)
            }
            WindowCapForm::TighterOfBoth => {
                return (shares_per_minute >= SPARSE_SPM_SEAM).then(|| {
                    Self::sigma_matched_window_secs(shares_per_minute)
                        .map_or(WINDOW_CAP_SECS, |matched| matched.min(WINDOW_CAP_SECS))
                })
            }
            WindowCapForm::Shipped => {}
        }
        (shares_per_minute >= SPARSE_SPM_SEAM).then_some(WINDOW_CAP_SECS)
    }

    /// Decay factor for an interval of `dt_secs`: `e^(−Δt/tau)`.
    ///
    /// Derived from the *measured* interval rather than a nominal period, so a late, early or
    /// missed evaluation changes how much the filter forgets by the right amount instead of
    /// silently altering its memory. This is the same reason `tau` is parameterised in seconds
    /// rather than in evaluations.
    fn ewma_alpha(&self, dt_secs: u64, shares_per_minute: f32) -> f64 {
        (-(dt_secs as f64) / (self.tau_secs(shares_per_minute) as f64)).exp()
    }

    /// The estimator's time constant for this controller, in seconds.
    ///
    /// [`EWMA_TAU_SECS`] in every build. A method rather than the constant read directly because the
    /// memory is the one parameter a test needs to vary: it is what `tau_split.rs` measures, and the
    /// figure that selects it is measured at rates most channels do not run at.
    /// Takes the rate so a *split* is expressible: one memory below some rate and another at or above it.
    ///
    /// Both forms are now closed by measurement rather than merely unchosen. A uniform raise has no headroom,
    /// and a split has nothing to select -- a sleepier memory worsens the over-difficulty excursion at every
    /// rate, and worst in the sparse band a split would hand it to. See `tau_split.rs`.
    fn tau_secs(&self, shares_per_minute: f32) -> u64 {
        #[cfg(test)]
        {
            if let Some((split_rate, below, at_or_above)) = self.tau_split_secs {
                return if shares_per_minute < split_rate {
                    below
                } else {
                    at_or_above
                };
            }
            if let Some(tau) = self.tau_override_secs {
                return tau;
            }
        }
        let _ = shares_per_minute;
        EWMA_TAU_SECS
    }

    /// Folds the pending share count into the EWMA and returns
    /// `(realized shares per minute, implied hashrate)`.
    ///
    /// Replaces the cumulative mean `shares / elapsed`, whose window only ever reset when the
    /// controller decided to retarget. That coupling is why the old estimator entrenched: a window
    /// that grows whenever the controller declines to act is least able to notice that it should.
    /// An EWMA holds its memory in the coefficient instead, so evidence ages on the clock and the
    /// estimator cannot be starved of forgetting by a run of no-fire decisions.
    ///
    /// Consumes the pending count, so callers that need it — the silence anchor, the log line —
    /// must read it first.
    fn estimate(
        &mut self,
        dt_secs: u64,
        hashrate: f32,
        target: &Target,
        shares_per_minute: f32,
        reseed_spm: Option<f64>,
    ) -> (f64, f32) {
        // Smooth a *rate*, not a raw count. `try_vardiff` is not called on a fixed cadence, so
        // folding the count directly would make the estimate scale with however long the caller
        // happened to wait — five shares over five minutes would read the same as five over one.
        let observed_spm = if dt_secs > 0 {
            self.shares_since_last_update as f64 / (dt_secs as f64 / 60.0)
        } else {
            0.0
        };

        // An unseeded EWMA takes the first observation whole; blending against a zero prior would
        // start every channel with a fictitious idle period.
        // A responsive restart re-seeds the rate from its own window instead of blending.
        self.rate = if let Some(reseed) = reseed_spm {
            reseed
        } else if self.rate_seeded {
            let alpha = self.ewma_alpha(dt_secs, shares_per_minute);
            alpha * self.rate + (1.0 - alpha) * observed_spm
        } else {
            observed_spm
        };
        self.rate_seeded = true;
        self.shares_since_last_update = 0;

        let realized_share_per_min = self.rate;

        let h_estimate = match hash_rate_from_target(
            target.to_le_bytes().into(),
            realized_share_per_min,
        ) {
            Ok(h) => h as f32,
            Err(e) => {
                debug!(
                    target: "vardiff",
                    "Target->Hashrate conversion failed: {:?}. Falling back using previous hashrate and realized_shares_per_minute", e
                );
                hashrate * realized_share_per_min as f32 / shares_per_minute
            }
        };

        (realized_share_per_min, h_estimate)
    }

    /// Records this evaluation's direction and returns the length of the current same-direction
    /// run, counting this evaluation.
    fn note_direction(&mut self, tightening: bool) -> u32 {
        let direction: i8 = if tightening { 1 } else { -1 };
        if direction == self.last_direction {
            self.consecutive_same_direction =
                (self.consecutive_same_direction + 1).min(DIRECTION_RUN_AT_MAX_DISCOUNT);
        } else {
            self.last_direction = direction;
            self.consecutive_same_direction = 1;
        }
        self.consecutive_same_direction
    }

    /// Smallest deviation worth acting on, as a percentage, given the evidence in this window.
    ///
    /// Replaces a fixed ladder of six rungs whose loosest was 15% after five minutes. That floor
    /// was set once, for no stated share rate, so every deviation under it was unseeable however
    /// long the channel ran or however many shares it delivered: a channel 12% off target simply
    /// never retargeted. Sizing the threshold from the evidence instead means the controller acts
    /// as soon as the deviation is larger than what sampling noise could explain.
    ///
    /// Two branches, because the thing that limits confidence changes with the share rate. Below
    /// [`SPARSE_SPM_SEAM`] the window holds few enough shares that the count's own spread
    /// dominates, so the threshold is widened by that spread. At or above it, enough shares arrive
    /// for a sequential test to be tighter.
    ///
    /// Whichever branch sizes it, tightening then requires [`TIGHTEN_MULTIPLIER`] times as much,
    /// because tightening is the direction that can compound.
    fn threshold(
        &self,
        dt_secs: u64,
        shares_per_minute: f32,
        tightening: bool,
        same_direction_run: u32,
    ) -> f64 {
        let sparse = shares_per_minute < SPARSE_SPM_SEAM;
        let base = if sparse {
            Self::sparse_threshold(dt_secs, shares_per_minute)
        } else {
            Self::dense_threshold_dispersed(dt_secs, shares_per_minute, self.dispersion)
        };

        // The champion's sparse arm stops here: a bare, symmetric Poisson interval, with neither the
        // multiplier nor the discount below the seam. Returning before both is what makes this arm the
        // champion's rather than an approximation of it.
        #[cfg(test)]
        if sparse && self.champion_sparse_boundary {
            return base;
        }

        // Applied here rather than inside each branch: the direction that needs resisting does not
        // depend on which branch sized the threshold, so it belongs once, after the dispatch.
        //
        // `tightening` is read from the move the controller is about to make, not from whether the
        // observed rate exceeds the target. Those agree only while the caller's `target` and
        // `hashrate` describe the same difficulty, which nothing in this signature enforces — and
        // if they disagree, deciding from the rate would apply the extra burden of proof to a
        // loosening move and withhold it from a tightening one, inverting the property.
        let directional = if tightening {
            base * TIGHTEN_MULTIPLIER
        } else {
            base
        };

        // Relax in proportion to how long the deviation has pointed this way. Applied to both
        // directions, because persistence is evidence either way — but note it therefore erodes
        // the tightening multiplier: at the ceiling an 8x requirement becomes 3.2x.
        let discount = (DIRECTION_DISCOUNT_PER_OBSERVATION
            * same_direction_run.saturating_sub(1) as f64)
            .min(MAX_DIRECTION_DISCOUNT);
        directional * (1.0 - discount)
    }

    /// Sparse branch: widen the threshold by the sampling spread of the expected share count.
    ///
    /// Share arrivals are Poisson, which is the one piece of statistics this needs: the count in a
    /// window has variance equal to its mean, so its standard deviation is the square root of the
    /// mean.
    ///
    /// With `lambda` shares expected in the window, the count's standard deviation is
    /// `sqrt(lambda)`, so a deviation of `z·sqrt(lambda)` shares is within ordinary variation. As a
    /// fraction of `lambda` that is `z/sqrt(lambda)`, which shrinks as the window lengthens — the
    /// threshold tightens on its own as evidence accumulates. The `+0.5` is the continuity
    /// correction for treating a discrete count as continuous.
    fn sparse_threshold(dt_secs: u64, shares_per_minute: f32) -> f64 {
        let lambda = (shares_per_minute as f64 / 60.0) * dt_secs as f64;
        if lambda <= 0.0 {
            // No evidence can arrive in a zero-length window; refuse to act.
            return f64::INFINITY;
        }
        ((POISSON_Z * lambda.sqrt() + 0.5) / lambda + MIN_THRESHOLD_FRACTION) * 100.0
    }

    /// Dense branch: require a fixed deviation after one minute, relaxed in proportion to the
    /// window.
    ///
    /// The requirement is divided by the length of the window in minutes, so a deviation too small
    /// to act on after one minute becomes actionable after several. Deliberately *not* clamped at
    /// one minute: a shorter window then yields a proportionally higher threshold, which is what
    /// makes a separate minimum-interval guard unnecessary. A one-second window demands roughly
    /// 9000%, so noise measured over a moment cannot move the difficulty.
    fn dense_threshold(dt_secs: u64, shares_per_minute: f32) -> f64 {
        let window_minutes = dt_secs as f64 / 60.0;
        if window_minutes <= 0.0 {
            return f64::INFINITY;
        }
        let spm_factor = (shares_per_minute as f64 / REFERENCE_SPM).sqrt();
        (EVIDENCE_AT_ONE_MINUTE * spm_factor / window_minutes + MIN_THRESHOLD_FRACTION) * 100.0
    }

    /// Dense branch with the requirement scaled by the estimate's spread and widened by dispersion.
    ///
    /// [`VardiffState::dense_threshold`] scales its one-minute requirement by
    /// `sqrt(spm / REFERENCE_SPM)`, which rises with the share rate. That is not what counting noise
    /// asks for, whose relative spread falls as `1/sqrt(spm)`; what the rising factor buys is quiet
    /// when shares arrive in clusters at high rates. This states that margin instead: the
    /// requirement follows the estimate's spread, `sqrt(SEAM / spm)` calibrated at the seam, times
    /// `sqrt(max(1, dispersion))`, and is never larger than [`VardiffState::dense_threshold`]'s.
    /// At and below the seam the two are equal.
    fn dense_threshold_dispersed(dt_secs: u64, shares_per_minute: f32, dispersion: f64) -> f64 {
        let window_minutes = dt_secs as f64 / 60.0;
        if window_minutes <= 0.0 {
            return f64::INFINITY;
        }
        let spm = shares_per_minute as f64;
        let seam = SPARSE_SPM_SEAM as f64;
        let deployed = EVIDENCE_AT_ONE_MINUTE * (spm / REFERENCE_SPM).sqrt();
        let spread = EVIDENCE_AT_ONE_MINUTE * (seam / REFERENCE_SPM).sqrt() * (seam / spm).sqrt();
        let k = (spread * dispersion.max(1.0).sqrt()).min(deployed);
        (k / window_minutes + MIN_THRESHOLD_FRACTION) * 100.0
    }

    /// Moves the belief part of the way to the estimate, further on each repeat in one direction.
    ///
    /// Returns the new belief. `fire_run` is the run this move would make, from
    /// [`VardiffState::prospective_fire_run`], so a run of same-direction moves accelerates and a
    /// reversal starts over.
    fn partial_retarget(&self, estimate: f32, current: f32, fire_run: u32) -> f32 {
        let step_fraction = (STEP_FRACTION_BASE
            + STEP_FRACTION_GROWTH * (fire_run.saturating_sub(1)) as f32)
            .min(STEP_FRACTION_MAX);
        current + step_fraction * (estimate - current)
    }

    /// What the retarget run would become if this evaluation's move reaches the wire.
    ///
    /// Read-only, and separate from [`VardiffState::commit_fire`] for a reason the step fraction
    /// depends on. The fraction has to be known *before* the move is computed, but whether the move
    /// counts as a retarget is only known *after* it has survived the floors and clamps below — an
    /// evaluation whose whole move is absorbed sends nothing and has not demonstrated that its steps
    /// are too small. Mutating here would ramp the fraction on moves that never happened: a channel
    /// pinned at `min_allowed_hashrate` or at the silence floor re-enters this path on every
    /// evaluation, and the accumulated run would then be spent on the first move that did land.
    fn prospective_fire_run(&self, tightening: bool) -> u32 {
        let direction: i8 = if tightening { 1 } else { -1 };
        if direction == self.last_fire_direction {
            (self.consecutive_fires_same_direction + 1).min(RUN_AT_MAX_STEP_FRACTION)
        } else {
            1
        }
    }

    /// Records a retarget that reached the wire, advancing or restarting the run.
    ///
    /// The run is read before the direction is stored, because it is the comparison with the
    /// previous retarget's direction that tells a continuation from a reversal.
    fn commit_fire(&mut self, tightening: bool) {
        self.consecutive_fires_same_direction = self.prospective_fire_run(tightening);
        self.last_fire_direction = if tightening { 1 } else { -1 };
    }

    /// Rescales the EWMA after a retarget so its stored rate refers to the new difficulty.
    ///
    /// `rate` counts shares against whatever target was in force when they were found, so it is a
    /// difficulty-relative quantity. Retargeting changes that reference: after moving the belief by
    /// `ratio`, the same physical hashrate produces `rate / ratio` shares per period. Without this
    /// the next evaluation would compare pre-retarget evidence against a post-retarget target and
    /// read a deviation that is an artefact of the controller's own action.
    fn rescale_ewma(&mut self, new_hashrate: f32, old_hashrate: f32) {
        if old_hashrate <= 0.0 || new_hashrate <= 0.0 {
            self.rate = 0.0;
            self.rate_seeded = false;
            return;
        }
        let ratio = new_hashrate as f64 / old_hashrate as f64;
        if ratio > 0.0 && ratio.is_finite() {
            self.rate /= ratio;
        } else {
            self.rate = 0.0;
            self.rate_seeded = false;
        }
    }
}

impl Vardiff for VardiffState {
    fn last_update_timestamp(&self) -> u64 {
        self.timestamp_of_last_update
    }

    fn shares_since_last_update(&self) -> u32 {
        self.shares_since_last_update
    }

    fn min_allowed_hashrate(&self) -> f32 {
        self.min_allowed_hashrate
    }

    /// Sets the timestamp of the last update.
    fn set_timestamp_of_last_update(&mut self, timestamp_of_last_update: u64) {
        self.timestamp_of_last_update = timestamp_of_last_update;
        // Re-anchoring the decision window re-anchors the estimator's clock with it. Leaving the
        // two references to disagree would let the estimator measure its pending shares against a
        // different interval than the one the caller just declared, which reads as a rate error
        // proportional to the gap between them.
        self.timestamp_of_last_evaluation = timestamp_of_last_update;
    }

    /// Increments the share counter by one.
    fn increment_shares_since_last_update(&mut self) {
        self.shares_since_last_update += 1;
    }

    /// Resets the share counter and updates the timestamp to now.
    fn reset_counter(&mut self) -> Result<(), VardiffError> {
        let timestamp_secs = self.clock.now_secs()?;
        self.set_timestamp_of_last_update(timestamp_secs);
        self.set_shares_since_last_update(0);
        // The EWMA is discarded rather than rescaled here: `reset_counter` is the "start over"
        // path (a backwards clock step), where there is no difficulty ratio to rescale by.
        // Rescaling belongs to `rescale_ewma`, on the retarget path.
        self.rate = 0.0;
        self.rate_seeded = false;
        self.timestamp_of_last_evaluation = timestamp_secs;
        // The dispersion estimate starts over with the rest of the evidence.
        self.dispersion = 1.0;
        self.previous_pending_shares = None;
        // Also clear both same-direction runs. A stale count would carry its accumulated discount
        // into the next cycle and lower the bar on evidence that no longer exists — and because the
        // discount applies to tightening too, it would erode the very reluctance the asymmetry
        // provides. The retarget run is cleared for the same reason: a stale one would let the next
        // move be larger than a first move should be.
        self.last_direction = 0;
        self.consecutive_same_direction = 0;
        self.last_fire_direction = 0;
        self.consecutive_fires_same_direction = 0;
        self.run_start_secs = None;
        self.run_from_restart = false;
        Ok(())
    }

    /// Checks channel performance and potentially updates the hashrate and target.
    ///
    /// It calculates the realized share rate since the last update. If the
    /// deviation from the target rate is significant enough (based on internal,
    /// time-sensitive thresholds), it estimates a new hashrate and applies it.
    ///
    /// It returns `Ok(Some(new_hashrate))` when an update occurs,
    /// `Ok(None)` when conditions don't warrant an update, and
    /// `Err` for actual processing errors.
    fn try_vardiff(
        &mut self,
        hashrate: f32,
        target: &Target,
        shares_per_minute: f32,
    ) -> Result<Option<f32>, VardiffError> {
        if self.doubt.is_none() {
            return self.frc_try_vardiff(hashrate, target, shares_per_minute);
        }
        let now = self.clock.now_secs()?;
        // The doubt reads only evaluations the controller makes: the same early returns.
        let evaluates = now
            .checked_sub(self.timestamp_of_last_update)
            .is_some_and(|delta| delta > MIN_EVALUATION_INTERVAL_SECS)
            && shares_per_minute.is_finite()
            && shares_per_minute > 0.0;
        if !evaluates {
            return self.frc_try_vardiff(hashrate, target, shares_per_minute);
        }
        let pending = self.shares_since_last_update as f64;
        let eval_dt = now.saturating_sub(self.timestamp_of_last_evaluation).max(1) as f64;
        let min_hashrate = if self.min_allowed_hashrate.is_finite() && self.min_allowed_hashrate > 0.0 {
            self.min_allowed_hashrate
        } else {
            DEFAULT_MIN_HASHRATE
        };
        let belief = if hashrate.is_finite() { hashrate.max(min_hashrate) } else { min_hashrate };
        let (reference, held) = {
            let d = self.doubt.as_mut().expect("checked above");
            (*d.reference.get_or_insert(belief as f64), d.held)
        };

        // The controller's own rule, unchanged, with its restart waiting while an ease is held.
        self.restart_paused = held.is_some() && self.responsive;
        let moved = self.frc_try_vardiff(hashrate, target, shares_per_minute);
        self.restart_paused = false;
        let moved = moved?;
        let after = moved.unwrap_or(belief);
        let after64 = after as f64;

        let lambda = shares_per_minute as f64 * eval_dt / 60.0 * reference / belief as f64;
        let dispersion = self.dispersion.max(1.0);
        let rate = self.rate;
        let silent_floor = if self.declared_hashrate > 0.0 {
            (self.declared_hashrate as f64 / MAX_SILENT_DISPLACEMENT as f64).min(after64)
        } else {
            0.0
        };
        let d = self.doubt.as_mut().expect("checked above");
        d.cusum = (d.cusum + (lambda / 2.0 - pending * std::f64::consts::LN_2) / dispersion).max(0.0);
        let mut ratio = None;
        if d.held.is_none() && d.cusum >= DOUBT_THRESHOLD_NATS {
            let to = (after64 * DOUBT_EASE_RATIO).max(silent_floor);
            if to < after64 {
                ratio = Some(to / after64);
                d.held = ratio;
                debug!(target: "vardiff", "Doubt: CUSUM {:.2} nats, easing {:.2} -> {:.2} H/s", d.cusum, after, to);
            }
        } else if let (Some(h), true) = (d.held, d.cusum == 0.0) {
            // Withdraw to the controller's own estimate at the current target, at most back to the
            // level before the ease and never below the current belief.
            let estimate = after64 * rate / shares_per_minute as f64;
            let to = after64.max((after64 / h).min(estimate));
            ratio = (to > after64).then(|| to / after64);
            d.held = None;
            debug!(target: "vardiff", "Doubt: withdrawn, {:.2} -> {:.2} H/s", after, to);
        }
        if d.cusum == 0.0 && d.held.is_none() {
            d.reference = Some(after64 * ratio.unwrap_or(1.0));
        }
        let Some(ratio) = ratio else {
            return Ok(moved);
        };
        let out = ((after64 * ratio) as f32).max(min_hashrate);
        if out == after {
            return Ok(moved);
        }
        self.rescale_ewma(out, after);
        self.set_timestamp_of_last_update(now);
        Ok(Some(out))
    }
}

impl VardiffState {
    /// The controller's own evaluation: [`Vardiff::try_vardiff`] without the doubt ease.
    fn frc_try_vardiff(
        &mut self,
        hashrate: f32,
        target: &Target,
        shares_per_minute: f32,
    ) -> Result<Option<f32>, VardiffError> {
        let now = self.clock.now_secs()?;

        let delta_time = match now.checked_sub(self.timestamp_of_last_update) {
            Some(delta_time) => delta_time,
            None => {
                // The clock stepped backwards (e.g. NTP correction), leaving the recorded
                // timestamp in the future, so elapsed time is unmeasurable. Re-anchor the
                // window to `now` and skip just this round: the `MIN_EVALUATION_INTERVAL_SECS`
                // guard below returns before `reset_counter()` runs, so without re-anchoring here
                // every later round would measure against the same stale future timestamp
                // and vardiff would stall for the whole length of the backwards step.
                debug!(
                    target: "vardiff",
                    "Clock stepped backwards (recorded {}, now {}); re-anchoring vardiff window",
                    self.timestamp_of_last_update,
                    now
                );
                self.reset_counter()?;
                return Ok(None);
            }
        };

        if delta_time <= MIN_EVALUATION_INTERVAL_SECS {
            return Ok(None);
        }

        // `shares_per_minute` is the operator's target rate and arrives unvalidated: it comes from
        // configuration, and the two callers in `sv2-apps` pass it straight through. Every use of it
        // below assumes it is a positive, finite number, and one of them is a divisor.
        //
        // The reachable failure is a NaN belief, and it escapes rather than being caught. If
        // `hash_rate_from_target` errors, [`VardiffState::estimate`] falls back to
        // `hashrate * realized / shares_per_minute`; at `shares_per_minute == 0.0` with nothing
        // realized that is `0.0 / 0.0`. The deviation computed from a NaN estimate is also NaN, and
        // `NaN < threshold` is **false**, so the "deviation too small to act on" return is skipped
        // and the NaN travels on. `f32::clamp` propagates NaN rather than clamping it, `NaN <
        // min_hashrate` is false, and `NaN == hashrate` is false — so all three guards below pass it
        // through and the caller is handed NaN as a hashrate to set a difficulty from.
        //
        // Declining to act is the only safe answer: a target rate of zero or a non-finite one has no
        // difficulty that satisfies it, so there is nothing to converge to. Checked here rather than
        // at the fallback because the fallback is not the only place the assumption is made, and a
        // guard at the entry cannot be bypassed by a later edit that adds another use.
        if !shares_per_minute.is_finite() || shares_per_minute <= 0.0 {
            debug!(
                target: "vardiff",
                "shares_per_minute {shares_per_minute} is not a positive finite rate; \
                 no difficulty satisfies it, so this evaluation is skipped",
            );
            return Ok(None);
        }

        // `min_allowed_hashrate` is validated in `new_with_min`, but the field is `pub`,
        // so direct assignment can still plant a non-finite or non-positive floor;
        // sanitize it here as well before relying on it.
        let min_hashrate =
            if self.min_allowed_hashrate.is_finite() && self.min_allowed_hashrate > 0.0 {
                self.min_allowed_hashrate
            } else {
                DEFAULT_MIN_HASHRATE
            };

        // `hashrate` is the channel's nominal hashrate, which originates from the
        // miner-supplied `nominal_hash_rate` and is only checked for negativity upstream.
        // It is the divisor for the delta percentage below and the base every special-case
        // cap scales (`hashrate * 10.0`, `hashrate / 1.5`), so a value at or below the floor
        // just pins the result back to that floor instead of converging, and `0.0`/`NaN`
        // produce `inf`/`NaN` percentages that disable every `should_update` arm outright.
        // The output is already clamped to the floor below, so clamp the baseline to the
        // same floor. `is_finite` is still needed: `inf` survives a plain `max()` and makes
        // the percentage `inf / inf == NaN`.
        let hashrate = if hashrate.is_finite() {
            hashrate.max(min_hashrate)
        } else {
            debug!(
                target: "vardiff",
                "Prior hashrate {hashrate} unusable; using minimum {min_hashrate}",
            );
            min_hashrate
        };

        // Interval the estimator measures over: since the previous evaluation, not since the
        // previous retarget. Saturates rather than wrapping if the clock stepped backwards between
        // the two references; `delta_time` above already handles that case for the window.
        let eval_dt = now.saturating_sub(self.timestamp_of_last_evaluation).max(1);
        self.timestamp_of_last_evaluation = now;

        // Read the pending count before the estimator consumes it: the silence bound below applies
        // only to an evaluation that saw no shares. An unanchored channel anchors to its opening
        // belief, which for a channel opened at its declared rate is the declaration.
        let pending_shares = self.shares_since_last_update;
        let first_evaluation = !self.rate_seeded;
        let previous_pending = self.previous_pending_shares;
        if let Some(previous) = self.previous_pending_shares {
            let (n, p) = (pending_shares as f64, previous as f64);
            if n + p > 0.0 {
                let alpha = (-(eval_dt as f64) / DISPERSION_TAU_SECS).exp();
                let d = n - p;
                self.dispersion = alpha * self.dispersion + (1.0 - alpha) * (d * d / (n + p));
            }
        }
        self.previous_pending_shares = Some(pending_shares);
        if self.declared_hashrate <= 0.0 {
            self.declared_hashrate = hashrate;
        }

        // Responsive mode: the last two evaluations' shares, and whether they warrant a restart.
        let recent_shares = pending_shares as f64 + previous_pending.map_or(0.0, |p| p as f64);
        let effective_recent = recent_shares / self.dispersion.max(1.0);
        let dense = shares_per_minute >= SPARSE_SPM_SEAM;
        let restart = self.responsive
            && !self.restart_paused
            && self.rate_seeded
            && previous_pending.is_some()
            && delta_time >= RESPONSIVE_RESTART_WINDOW * NOMINAL_TICK_SECS - 1
            && dense
            && {
                let expected = RESPONSIVE_RESTART_WINDOW as f64 * shares_per_minute as f64;
                let z = (recent_shares - expected) / (expected * self.dispersion.max(1.0)).sqrt();
                let ratio = (recent_shares + 0.5) / expected;
                recent_shares >= RESPONSIVE_MIN_EFFECTIVE_SHARES
                    && effective_recent >= RESPONSIVE_MIN_EFFECTIVE_SHARES
                    && z.abs() >= RESPONSIVE_RESTART_Z
                    && (ratio >= RESPONSIVE_RESTART_MIN_RATIO
                        || ratio <= 1.0 / RESPONSIVE_RESTART_MIN_RATIO)
            };
        let reseed = restart.then(|| recent_shares / RESPONSIVE_RESTART_WINDOW as f64);

        let (realized_share_per_min, estimated_hashrate) =
            self.estimate(eval_dt, hashrate, target, shares_per_minute, reseed);

        debug!(
            target: "vardiff",
            "Hashrate update check triggered:
            - Elapsed time: {}s
            - Shares since last update: {}
            - Realized shares per minute: {:.4}
            - Current miner target: {:?}",
            delta_time,
            pending_shares,
            realized_share_per_min,
            target
        );

        let mut new_hashrate = estimated_hashrate;

        let hashrate_delta = new_hashrate - hashrate;
        let hashrate_delta_percentage = (hashrate_delta.abs() / hashrate) * 100.0;

        debug!(
            target: "vardiff",
            "Calculated new hashrate: {:.2} H/s (Δ {:.2}%, previous {:.2} H/s)",
            new_hashrate,
            hashrate_delta_percentage,
            hashrate,
        );

        let tightening = estimated_hashrate > hashrate;
        let same_direction_run = self.note_direction(tightening);
        // Responsive mode: through a tightening run that began with a restart, the bar's window runs
        // from the run's first move.
        let bar_window = match self.run_start_secs {
            Some(start)
                if self.responsive
                    && tightening
                    && self.run_from_restart
                    && self.last_fire_direction == 1 =>
            {
                now.saturating_sub(start)
            }
            _ => delta_time,
        };
        let mut threshold = self.threshold(
            bar_window,
            shares_per_minute,
            tightening,
            same_direction_run,
        );
        // Responsive mode: a restart, or a fresh start on a precise first window that clears the
        // loosening bar, is held to the loosening bar and moves the whole way.
        let loosening_bar =
            || self.threshold(delta_time, shares_per_minute, false, same_direction_run);
        let full_step = restart
            || (self.responsive
                && first_evaluation
                && pending_shares as f64 >= RESPONSIVE_MIN_EFFECTIVE_SHARES
                && hashrate_delta_percentage as f64 >= loosening_bar());
        if full_step {
            threshold = threshold.min(loosening_bar());
        }
        self.last_threshold_pct = Some(threshold);

        debug!(
            target: "vardiff",
            "Deviation {:.2}% against a threshold of {:.2}% over {}s",
            hashrate_delta_percentage,
            threshold,
            delta_time,
        );

        if (hashrate_delta_percentage as f64) < threshold {
            // Re-anchor the window once it reaches the cap, so the averaging window cannot grow with
            // channel age. Only the anchor moves: the belief is preserved, because nothing about the
            // miner changed and no difficulty was set -- `reset_counter` would discard the EWMA, which
            // is the backwards-clock "start over" path and the wrong tool here.
            //
            // Not applied below the sparse seam. There the threshold is a statistic of the window's
            // own count, `(POISSON_Z * sqrt(lambda) + 0.5) / lambda` with
            // `lambda = shares_per_minute * window / 60`, so bounding the window bounds the threshold
            // from BELOW at a rate where it needs to keep falling -- and a declining channel is left
            // stranded above a bar that has stopped coming down to meet it. Measured on the research
            // branch at +29.9% settled over-difficulty before the seam gate was added.
            // NOT on the tighten direction, and this is the narrower half of the cap's story.
            //
            // The cap's justification is a false-fire budget, and a false fire is a move made on noise.
            // Holding the bar up is how that budget is met. But the bar the cap holds up is already
            // multiplied by `TIGHTEN_MULTIPLIER` on the tighten side, so on that side the cap defends a
            // floor eight times higher than the one it was derived against -- and a deviation smaller
            // than that floor can never close, however long it persists.
            //
            // Measured: a channel whose belief sat 9.4% below a power-of-two boundary held there for
            // 17.9 hours on hardware, serving one octave low and delivering 2.27x its target share
            // rate, with a 25.7% deviation against a 64% bar that the cap prevented from decaying.
            // Classic, on the identical path, crossed on its first retarget because it retargets in
            // full. Reproduced in `test::regimes::the_quantised_path_crosses_the_octave_boundary`.
            //
            // The loosening side keeps the cap unchanged: that is the direction the budget was derived
            // for, and the direction on which a decaying bar strands a declining channel.
            if !tightening
                && self
                    .window_cap_secs(shares_per_minute)
                    .is_some_and(|cap| delta_time >= cap)
            {
                self.set_timestamp_of_last_update(now);
            }
            return Ok(None);
        }

        // The `÷1.5, ÷2, ÷3` zero-share arm is gone with the ladder that made it necessary. It
        // existed because the old `>= 100.0` rung fired on a zero estimate, which would otherwise
        // have driven the belief straight at `min_allowed_hashrate`.
        //
        // The threshold above mostly covers that now, but not everywhere, and the exception is
        // worth stating precisely. A zero estimate is a deviation of exactly 100%, so it fires
        // wherever the threshold sits below that. At one evaluation period the dense threshold is
        // 155% *at 30 shares a minute*, the rate `EVIDENCE_AT_ONE_MINUTE` is calibrated for, and it
        // scales as `sqrt(spm / REFERENCE_SPM)` — so it crosses 100% at about 12.4 shares a minute,
        // and below `SPARSE_SPM_SEAM` the sparse branch raises the bar out of reach again. Measured
        // at a 61-second window, a zero-share evaluation fires for `6 <= spm < 12.4` and nowhere
        // else, a band that contains this crate's own test rate of 10.
        //
        // When it does fire, `MAX_STEP_RATIO` bounds the single step and the displacement floor
        // below still pins where the descent settles — the same `9x` the arm was bounded to.
        // Move part of the way rather than all of it. The run this reads is *prospective*: it is
        // what the run becomes if this move reaches the wire, and it is committed below only once
        // that is known. See `prospective_fire_run` for why the two cannot be one step.
        let fire_run = self.prospective_fire_run(tightening);
        // Responsive mode: a fresh start or a restart moves the whole way, under its own bound.
        let step_ratio = if full_step {
            RESPONSIVE_RESTART_MAX_STEP_RATIO
        } else {
            MAX_STEP_RATIO
        };
        new_hashrate = if full_step {
            hashrate + (new_hashrate - hashrate)
        } else {
            self.partial_retarget(new_hashrate, hashrate, fire_run)
        };

        // Bound the move itself, in both directions. One window of evidence does not warrant an
        // unbounded change of belief, however large the deviation it reports.
        let bounded = new_hashrate.clamp(hashrate / step_ratio, hashrate * step_ratio);
        if bounded != new_hashrate {
            debug!(
                target: "vardiff",
                "Move bounded to {:.0}x per evaluation: {:.2} -> {:.2} H/s",
                step_ratio,
                new_hashrate,
                bounded,
            );
            new_hashrate = bounded;
        }

        // Bound the ease on absent evidence. Applied as a floor on the value rather than as a gate
        // on the decision, which is what makes the bound exact: a gate lets the step that crosses
        // it through, so the realized displacement depends on the step size, while a floor pins it
        // at `MAX_SILENT_DISPLACEMENT` for any estimator. Only downward movement is constrained,
        // and only on an evaluation that saw no shares. The floor is capped at the current belief,
        // so a belief that evidence has taken below the bound is held rather than lifted to it.
        if pending_shares == 0 && self.declared_hashrate > 0.0 {
            let silent_floor = (self.declared_hashrate / MAX_SILENT_DISPLACEMENT).min(hashrate);
            if new_hashrate < silent_floor {
                debug!(
                    target: "vardiff",
                    "Ease bounded at {:.0}x below the declared hashrate, or at the current belief: \
                     {:.2} -> {:.2} H/s",
                    MAX_SILENT_DISPLACEMENT,
                    new_hashrate,
                    silent_floor,
                );
                new_hashrate = silent_floor;
            }
        }

        if new_hashrate < min_hashrate {
            debug!(
                target: "vardiff",
                "New hashrate {:.2} H/s below minimum threshold {:.2} H/s — clamping",
                new_hashrate,
                min_hashrate
            );
            new_hashrate = min_hashrate;
        }

        // Re-anchor the evaluation window directly rather than through `reset_counter`, which also
        // discards the EWMA. The estimator's memory must survive a retarget — rescaled, not
        // dropped — or the controller would forget its evidence every time it acted, which is the
        // coupling this patch exists to remove. `estimate` has already consumed the share count.
        //
        // Nothing left to say when the bound absorbed the whole move: stay off the wire rather
        // than resending the difficulty the channel already has.
        if new_hashrate == hashrate {
            self.set_timestamp_of_last_update(now);
            return Ok(None);
        }

        // Past every floor and clamp, so this move is going out. Only now does it count toward the
        // run that sizes the next step.
        let direction: i8 = if tightening { 1 } else { -1 };
        if self.responsive
            && (direction != self.last_fire_direction || self.run_start_secs.is_none())
        {
            self.run_start_secs = Some(now);
            self.run_from_restart = restart;
        }
        self.commit_fire(tightening);
        self.rescale_ewma(new_hashrate, hashrate);
        self.set_timestamp_of_last_update(now);

        Ok(Some(new_hashrate))
    }
}
