//! Responsive mode ([`VardiffState::responsive`]): what it changes, and where it must change nothing.
//!
//! The mode is opt-in, so the default's behaviour is the rest of this suite's. These tests pin the
//! mode's own claims: a far opening and a large rise are closed in a few evaluations rather than
//! tens of minutes, and below the sparse seam, and on a silence, it behaves as the default does.

use super::TEST_MIN_ALLOWED_HASHRATE;
use crate::{
    target::hash_rate_to_target,
    vardiff::{classic::VardiffState, clock::MockClock, Vardiff},
};
use std::sync::Arc;

const TICK_SECS: u64 = 60;
const CLOCK_ORIGIN: u64 = 1_000_000;
const TRUE_HASHRATE: f32 = 1.0e14;

/// A channel driven at a 60 s tick with shares at exactly the rate its true hashrate implies at the
/// current belief, so each test's outcome is the controller's alone.
struct Channel {
    vardiff: VardiffState,
    clock: Arc<MockClock>,
    belief: f32,
    spm: f32,
    owed: f64,
}

impl Channel {
    fn new(responsive: bool, belief: f32, spm: f32) -> Self {
        let clock = Arc::new(MockClock::new(CLOCK_ORIGIN));
        let vardiff = VardiffState::new_with_clock(TEST_MIN_ALLOWED_HASHRATE, clock.clone())
            .expect("a positive floor and a mock clock construct");
        let vardiff = if responsive {
            vardiff.responsive()
        } else {
            vardiff
        };
        Channel {
            vardiff,
            clock,
            belief,
            spm,
            owed: 0.0,
        }
    }

    /// One tick at `true_hashrate`; returns the belief after the evaluation.
    fn tick(&mut self, true_hashrate: f32) -> f32 {
        self.clock.advance(TICK_SECS);
        self.owed += self.spm as f64 * true_hashrate as f64 / self.belief as f64;
        while self.owed >= 1.0 {
            self.vardiff.increment_shares_since_last_update();
            self.owed -= 1.0;
        }
        let target =
            hash_rate_to_target(self.belief.into(), self.spm.into()).expect("valid target");
        if let Ok(Some(new)) = self.vardiff.try_vardiff(self.belief, &target, self.spm) {
            self.belief = new;
        }
        self.belief
    }

    /// Minutes until the belief is within `tolerance` of `true_hashrate`, if within `limit`.
    fn minutes_to_within(&mut self, true_hashrate: f32, tolerance: f32, limit: u32) -> Option<u32> {
        (1..=limit).find(|_| (self.tick(true_hashrate) / true_hashrate - 1.0).abs() <= tolerance)
    }
}

#[test]
fn the_mode_is_off_unless_asked_for() {
    let state = VardiffState::new().expect("constructs");
    assert!(!state.is_responsive());
    assert!(state.responsive().is_responsive());
}

/// A channel opened at a 23rd of its hashrate, a far under-declaration. The first evaluation's window
/// is clean, so the fresh start can go the whole way; the default is held to its partial step and 2x
/// bound and takes many minutes.
#[test]
fn a_far_opening_is_closed_on_the_first_evaluations() {
    for spm in [6.0, 30.0] {
        let opened = TRUE_HASHRATE / 23.0;
        let responsive = Channel::new(true, opened, spm).minutes_to_within(TRUE_HASHRATE, 0.3, 120);
        let default = Channel::new(false, opened, spm).minutes_to_within(TRUE_HASHRATE, 0.3, 120);
        assert!(
            responsive.is_some_and(|m| m <= 2),
            "at {spm} spm the responsive mode reached 0.3 in {responsive:?} minutes, not on its first \
             evaluations"
        );
        assert!(
            default.is_some_and(|m| m >= 6),
            "at {spm} spm the default reached 0.3 in {default:?} minutes; the opening no longer \
             separates the two and the test is not exercising the fresh start"
        );
    }
}

/// A settled channel whose hashrate quadruples. Two evaluations of evidence at four times the expected
/// count clear the restart, which re-seeds the estimate and moves the whole way.
#[test]
fn a_large_rise_is_closed_by_a_restart() {
    for spm in [6.0, 30.0] {
        let mut responsive = Channel::new(true, TRUE_HASHRATE, spm);
        let mut default = Channel::new(false, TRUE_HASHRATE, spm);
        for _ in 0..30 {
            responsive.tick(TRUE_HASHRATE);
            default.tick(TRUE_HASHRATE);
        }
        let risen = 4.0 * TRUE_HASHRATE;
        let r = responsive.minutes_to_within(risen, 0.1, 240);
        let d = default.minutes_to_within(risen, 0.1, 240);
        assert!(
            r.is_some_and(|m| m <= 5),
            "at {spm} spm the responsive mode reached 0.1 after a x4 rise in {r:?} minutes"
        );
        assert!(
            d.map_or(true, |m| m >= 3 * r.unwrap_or(0)),
            "at {spm} spm the default reached 0.1 in {d:?} minutes against the responsive mode's \
             {r:?}; the rise no longer separates them"
        );
    }
}

/// Below the sparse seam a cluster of shares can look decisive while carrying little information, so
/// the mode's larger step, larger bound and restart stand down there, and with a far opening's first
/// window too thin to qualify the mode must match the default tick for tick.
#[test]
fn below_the_seam_the_mode_behaves_as_the_default() {
    let spm = 2.0;
    let mut responsive = Channel::new(true, TRUE_HASHRATE, spm);
    let mut default = Channel::new(false, TRUE_HASHRATE, spm);
    let profile = |minute: u32| match minute {
        0..=59 => TRUE_HASHRATE,
        60..=119 => 4.0 * TRUE_HASHRATE,
        120..=149 => 0.0,
        150..=209 => TRUE_HASHRATE / 3.0,
        _ => TRUE_HASHRATE,
    };
    for minute in 0..300 {
        let h = profile(minute);
        assert_eq!(
            responsive.tick(h).to_bits(),
            default.tick(h).to_bits(),
            "the modes diverged at minute {minute} at {spm} spm"
        );
    }
}

/// A miner that goes silent. The mode's larger step acts only on tightening moves backed by precise
/// evidence, and a silence offers neither, so every move through it is bounded as the default's is.
#[test]
fn a_silence_eases_no_faster_than_the_default_allows() {
    for spm in [6.0, 30.0] {
        let mut channel = Channel::new(true, TRUE_HASHRATE, spm);
        for _ in 0..30 {
            channel.tick(TRUE_HASHRATE);
        }
        let mut belief = channel.belief;
        for minute in 0..60 {
            let next = channel.tick(0.0);
            assert!(
                next >= belief / 2.0,
                "at {spm} spm, minute {minute} of a silence, the belief fell {belief} -> {next}, more \
                 than the default's 2x bound"
            );
            belief = next;
        }
    }
}

/// A change too small to restart, here a 1.5x rise, is handled exactly as the default handles it:
/// outside a fresh start or a restart, every move is the default's partial step and 2x bound.
#[test]
fn a_change_below_the_restart_is_handled_as_the_default_handles_it() {
    for spm in [6.0, 30.0] {
        let mut responsive = Channel::new(true, TRUE_HASHRATE, spm);
        let mut default = Channel::new(false, TRUE_HASHRATE, spm);
        for minute in 0..240 {
            let h = if minute < 60 {
                TRUE_HASHRATE
            } else {
                1.5 * TRUE_HASHRATE
            };
            assert_eq!(
                responsive.tick(h).to_bits(),
                default.tick(h).to_bits(),
                "the modes diverged at minute {minute} at {spm} spm"
            );
        }
    }
}
