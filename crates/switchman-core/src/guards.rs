//! Circuit Breaker and In-Flight Reservation Rules
//!
//! The two rules SPEC-0001 "Attempt-Scoped Guards" and "In-Flight
//! Accounting" put on shared state, as pure functions. The circuit breaker is
//! one value per backend; the in-flight counts are one vector, a count per
//! backend indexed by `BackendId::index`. Time is always an argument, a
//! `u64` of milliseconds since the epoch, so nothing here reads a clock and
//! every test passes time in instead of sleeping.
//!
//! Every function is total: no preconditions and no panic, so the unverified
//! shell can call them with whatever it has. A call the state does not allow
//! yields `None` and changes nothing. Each `exec` function is specified by a
//! `spec` twin and the proofs are stated over the twins, as in `failover`.
//! The locking that makes a read and a write one step belongs to #23.
//!
//! Governing: ADR-0001, SPEC-0001 REQ "Attempt-Scoped Guards" and
//! REQ "In-Flight Accounting".
//!
//! @joestump 12/28/2026 - Added with the breaker transitions, the reservation
//!   counts and their proofs, for #14.
use vstd::prelude::*;

verus! {

/// Circuit Breaker
///
/// `Closed { failures }` counts consecutive failed attempts. Once the count
/// reaches `breaker.failures` the breaker is `Open { until }`, a deadline in
/// milliseconds. Once the deadline has passed, `admit` lets exactly one trial
/// through and the breaker is `HalfOpen { trial_in_flight: true }` until that
/// trial reports. A trial that succeeds closes the breaker; one that fails
/// opens it again for `breaker.open_seconds`. A trial cancelled by the client
/// counts as neither and is given back, so another trial can be let through.
///
/// A result that arrives for an attempt started before the breaker changed is
/// applied to the breaker as it is now: a late failure still counts, a late
/// success closes a breaker whose open time has passed.
pub mod breaker {
    // Only the specs and proofs need the prelude, and they are erased in a
    // normal build.
    #[cfg(verus_only)]
    use super::*;

    /// The state of one backend's circuit breaker.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Breaker {
        Closed { failures: u32 },
        Open { until: u64 },
        HalfOpen { trial_in_flight: bool },
    }

    /// A new breaker: closed, with no failures.
    pub closed spec fn new() -> Breaker {
        Breaker::Closed { failures: 0 }
    }

    /// `breaker.failures` and `breaker.open_seconds` of SPEC-0006, the latter
    /// in milliseconds.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Settings {
        pub failures: u32,
        pub open_millis: u64,
    }

    pub closed spec fn wf(settings: Settings) -> bool {
        1 <= settings.failures
    }

    /// Whether an attempt may start now, and the breaker to store if it may.
    /// `Some(state)` means go ahead and store `state`; `None` means the
    /// attempt is refused with reason `circuit_open`. A closed breaker admits
    /// every attempt. An open one admits none before its deadline and one
    /// trial afterwards. A half-open one admits nothing while its trial runs.
    pub open spec fn admit_spec(state: Breaker, now: u64) -> Option<Breaker> {
        match state {
            Breaker::Closed { failures } => Some(Breaker::Closed { failures }),
            Breaker::Open { until } => {
                if now >= until {
                    Some(Breaker::HalfOpen { trial_in_flight: true })
                } else {
                    None
                }
            },
            Breaker::HalfOpen { trial_in_flight } => {
                if trial_in_flight {
                    None
                } else {
                    Some(Breaker::HalfOpen { trial_in_flight: true })
                }
            },
        }
    }

    /// Exec twin of `admit_spec`.
    pub fn admit(state: &Breaker, now: u64) -> (next: Option<Breaker>)
        ensures
            next == admit_spec(*state, now),
    {
        match *state {
            Breaker::Closed { failures } => Some(Breaker::Closed { failures }),
            Breaker::Open { until } => {
                if now >= until {
                    Some(Breaker::HalfOpen { trial_in_flight: true })
                } else {
                    None
                }
            },
            Breaker::HalfOpen { trial_in_flight } => {
                if trial_in_flight {
                    None
                } else {
                    Some(Breaker::HalfOpen { trial_in_flight: true })
                }
            },
        }
    }

    /// The result of a failed attempt. From closed, the failure count rises
    /// until it reaches `settings.failures`, then the breaker opens. From
    /// half-open, the trial failed and the breaker opens again. An already
    /// open breaker is left alone: the failure belongs to an earlier attempt.
    /// The deadline is `now + settings.open_millis` when that fits in a
    /// `u64`, and saturates otherwise.
    pub open spec fn on_failure_spec(state: Breaker, settings: Settings, now: u64) -> Breaker {
        let until: u64 = if now + settings.open_millis <= u64::MAX as int {
            (now + settings.open_millis) as u64
        } else {
            u64::MAX
        };
        match state {
            Breaker::Closed { failures } => {
                if failures as int + 1 >= settings.failures as int {
                    Breaker::Open { until }
                } else {
                    Breaker::Closed { failures: (failures + 1) as u32 }
                }
            },
            Breaker::HalfOpen { trial_in_flight: _ } => Breaker::Open { until },
            Breaker::Open { until } => Breaker::Open { until },
        }
    }

    /// Exec twin of `on_failure_spec`.
    pub fn on_failure(state: &Breaker, settings: Settings, now: u64) -> (next: Breaker)
        ensures
            next == on_failure_spec(*state, settings, now),
    {
        let until = now.saturating_add(settings.open_millis);
        match *state {
            Breaker::Closed { failures } => {
                if failures.saturating_add(1) >= settings.failures {
                    Breaker::Open { until }
                } else {
                    Breaker::Closed { failures: failures + 1 }
                }
            },
            Breaker::HalfOpen { trial_in_flight: _ } => Breaker::Open { until },
            Breaker::Open { until } => Breaker::Open { until },
        }
    }

    /// The result of a successful attempt. A closed breaker forgets its
    /// failures. A trial that succeeds closes the breaker. A success that
    /// arrives while the breaker is still open belongs to an earlier attempt
    /// and changes nothing; once the open time has passed it closes.
    pub open spec fn on_success_spec(state: Breaker, now: u64) -> (next: Breaker)
    {
        match state {
            Breaker::Closed { failures: _ } => Breaker::Closed { failures: 0 },
            Breaker::HalfOpen { trial_in_flight: _ } => Breaker::Closed { failures: 0 },
            Breaker::Open { until } => {
                if now >= until {
                    Breaker::Closed { failures: 0 }
                } else {
                    Breaker::Open { until }
                }
            },
        }
    }

    /// Exec twin of `on_success_spec`.
    pub fn on_success(state: &Breaker, now: u64) -> (next: Breaker)
        ensures
            next == on_success_spec(*state, now),
    {
        match *state {
            Breaker::Closed { failures: _ } => Breaker::Closed { failures: 0 },
            Breaker::HalfOpen { trial_in_flight: _ } => Breaker::Closed { failures: 0 },
            Breaker::Open { until } => {
                if now >= until {
                    Breaker::Closed { failures: 0 }
                } else {
                    Breaker::Open { until }
                }
            },
        }
    }

    /// A trial attempt was cancelled by the client. It counts as neither a
    /// success nor a failure, so the breaker stays half-open and lets one more
    /// trial through. A breaker that is not half-open is returned unchanged.
    pub open spec fn on_cancel_spec(state: Breaker) -> (next: Breaker)
    {
        match state {
            Breaker::HalfOpen { trial_in_flight: _ } => Breaker::HalfOpen { trial_in_flight: false },
            s => s,
        }
    }

    /// Exec twin of `on_cancel_spec`.
    pub fn on_cancel(state: &Breaker) -> (next: Breaker)
        ensures
            next == on_cancel_spec(*state),
    {
        match *state {
            Breaker::HalfOpen { trial_in_flight: _ } => Breaker::HalfOpen { trial_in_flight: false },
            s => s,
        }
    }

    /// A closed breaker holds fewer failures than it takes to open it.
    pub open spec fn sound(state: Breaker, settings: Settings) -> bool {
        match state {
            Breaker::Closed { failures } => failures < settings.failures,
            _ => true,
        }
    }

    /// A failure applied to a sound breaker leaves a sound breaker, so the
    /// failure count never reaches the threshold while closed.
    pub proof fn lemma_failure_keeps_sound(state: Breaker, settings: Settings, now: u64)
        requires
            wf(settings),
            sound(state, settings),
        ensures
            sound(on_failure_spec(state, settings, now), settings),
    {
        match state {
            Breaker::Closed { failures } => {
                if !(failures as int + 1 >= settings.failures as int) {
                    assert(failures as int + 1 < settings.failures as int);
                }
            },
            _ => {}
        }
    }

    /// An opened breaker refuses every attempt until its deadline and admits
    /// exactly one trial at it.
    pub proof fn lemma_open_refuses_until_deadline(state: Breaker, settings: Settings, now: u64)
        requires
            wf(settings),
            settings.open_millis >= 1,
            state is HalfOpen || (state is Closed && state->failures + 1 >= settings.failures),
        ensures
            (on_failure_spec(state, settings, now)) is Open
                && admit_spec(
                    on_failure_spec(state, settings, now),
                    ((on_failure_spec(state, settings, now)->until) as int - 1) as u64,
                ) is None
                && admit_spec(on_failure_spec(state, settings, now), on_failure_spec(state, settings, now)->until) == Some(Breaker::HalfOpen { trial_in_flight: true }),
    {
        let opened = on_failure_spec(state, settings, now);
        assert(opened is Open);
        if settings.open_millis <= u64::MAX as int - now as int {
            assert((opened->until) as int == now as int + settings.open_millis as int);
        } else {
            assert(opened->until == u64::MAX);
        }
        assert(opened->until >= 1);
    }

    /// A half-open breaker admits no second trial while the first runs, and
    /// once that trial is cancelled it admits exactly one more.
    pub proof fn lemma_half_open_admits_one_trial(now: u64)
        ensures
            admit_spec(Breaker::HalfOpen { trial_in_flight: true }, now) is None,
            admit_spec(on_cancel_spec(Breaker::HalfOpen { trial_in_flight: true }), now) == Some(
                Breaker::HalfOpen { trial_in_flight: true },
            ),
    {
    }

    /// A success leaves a closed breaker with no failures, or an open one
    /// exactly as it was.
    pub proof fn lemma_success_closes(state: Breaker, now: u64)
        ensures
            (on_success_spec(state, now)) is Closed
                || (state is Open && on_success_spec(state, now) == state),
    {
    }

    /// A trial that fails opens the breaker again; a trial that succeeds
    /// closes it.
    pub proof fn lemma_trial_outcomes(settings: Settings, now: u64)
        requires
            wf(settings),
        ensures
            on_failure_spec(Breaker::HalfOpen { trial_in_flight: true }, settings, now) is Open,
            on_success_spec(Breaker::HalfOpen { trial_in_flight: true }, now) == new(),
    {
    }

    /// `n` failures in a row on a breaker, all reported at `now`.
    pub open spec fn fail_n(state: Breaker, settings: Settings, now: u64, n: nat) -> Breaker
        decreases n,
    {
        if n == 0 {
            state
        } else {
            on_failure_spec(fail_n(state, settings, now, (n - 1) as nat), settings, now)
        }
    }

    /// Fewer than `settings.failures` failures leave a closed breaker that
    /// counts exactly them.
    pub proof fn lemma_failures_below_threshold(settings: Settings, now: u64, n: nat)
        requires
            wf(settings),
            n < settings.failures,
        ensures
            fail_n(new(), settings, now, n) == (Breaker::Closed { failures: n as u32 }),
        decreases n,
    {
        if n > 0 {
            lemma_failures_below_threshold(settings, now, (n - 1) as nat);
            assert(fail_n(new(), settings, now, (n - 1) as nat) == (Breaker::Closed {
                failures: (n - 1) as u32,
            }));
            assert(fail_n(new(), settings, now, n) == on_failure_spec(
                Breaker::Closed { failures: (n - 1) as u32 },
                settings,
                now,
            ));
            assert(n as int + 1 <= settings.failures as int);
        }
    }

    /// `settings.failures` failures in a row open the breaker.
    pub proof fn lemma_consecutive_failures_open(settings: Settings, now: u64)
        requires
            wf(settings),
        ensures
            fail_n(new(), settings, now, settings.failures as nat) is Open,
    {
        let n = settings.failures as nat;
        assert(n >= 1);
        if n > 1 {
            lemma_failures_below_threshold(settings, now, (n - 1) as nat);
        }
        assert(fail_n(new(), settings, now, n) == on_failure_spec(
            Breaker::Closed { failures: (n - 1) as u32 },
            settings,
            now,
        ));
    }

    /// An open breaker stays open however many late failures reach it.
    pub proof fn lemma_open_stays_open(state: Breaker, settings: Settings, now: u64, n: nat)
        requires
            state is Open,
        ensures
            fail_n(state, settings, now, n) is Open,
        decreases n,
    {
        if n > 0 {
            lemma_open_stays_open(state, settings, now, (n - 1) as nat);
        }
    }

    /// Proof test: the scenario of the requirement, end to end with time
    /// passed in.
    #[cfg(verus_only)]
    #[test]
    proof fn proof_test_opens_then_one_trial() {
        let settings = Settings { failures: 3, open_millis: 30_000 };
        let mut s = new();
        assert(admit_spec(s, 1_000) == Some(s));
        s = fail_n(s, settings, 1_000, 2);
        assert(s == (Breaker::Closed { failures: 2 }));
        assert(admit_spec(s, 1_001) == Some(s));
        s = on_failure_spec(s, settings, 1_002);
        assert(s == (Breaker::Open { until: 31_002 }));
        lemma_open_stays_open(s, settings, 1_003, 5);
        lemma_open_refuses_until_deadline(Breaker::Closed { failures: 2 }, settings, 1_002);
        assert(admit_spec(s, 31_001) is None);
        s = admit_spec(s, 31_002).unwrap();
        assert(s == (Breaker::HalfOpen { trial_in_flight: true }));
        lemma_half_open_admits_one_trial(31_003);
        assert(admit_spec(s, 31_003) is None);
        s = on_cancel_spec(s);
        s = admit_spec(s, 31_004).unwrap();
        assert(s == (Breaker::HalfOpen { trial_in_flight: true }));
        s = on_failure_spec(s, settings, 31_005);
        assert(s == (Breaker::Open { until: 61_005 }));
        s = admit_spec(s, 61_005).unwrap();
        s = on_success_spec(s, 61_006);
        assert(s == new());
    }
}

/// In-Flight Accounting
///
/// One count per backend. `reserve` raises the count of the backend a request
/// is sent to, `move_to` lowers one backend's count and raises another's when
/// the failover machine moves on, and `release` lowers it when the request
/// ends for any reason. Counts are `u64`, so none can be negative; the rule
/// that keeps it honest is that a release or a move off a zero count, or any
/// call naming a backend that does not exist, is refused with `false` and
/// changes nothing. It never wraps.
pub mod inflight {
    // Only the specs and proofs need the prelude, and they are erased in a
    // normal build.
    #[cfg(verus_only)]
    use super::*;

    /// Raise the count of backend `index` by one.
    pub open spec fn reserve_spec(counts: Seq<u64>, index: int) -> Option<Seq<u64>> {
        if 0 <= index < counts.len() && counts[index] < u64::MAX {
            Some(counts.update(index, (counts[index] + 1) as u64))
        } else {
            None
        }
    }

    /// Lower the count of backend `index` by one. Refused when it is zero.
    pub open spec fn release_spec(counts: Seq<u64>, index: int) -> Option<Seq<u64>> {
        if 0 <= index < counts.len() && counts[index] > 0 {
            Some(counts.update(index, (counts[index] - 1) as u64))
        } else {
            None
        }
    }

    /// Lower the count of `from` by one and raise the one of `to`. Refused
    /// unless both halves are possible, in which case nothing changes.
    pub open spec fn move_spec(counts: Seq<u64>, from: int, to: int) -> Option<Seq<u64>> {
        match release_spec(counts, from) {
            Some(after_release) => reserve_spec(after_release, to),
            None => None,
        }
    }

    // A slice would do, but the shell owns a `Vec` and the count of
    // backends does not change.
    #[allow(clippy::ptr_arg)]
    /// Lower the count of backend `index` by one. Returns whether it happened.
    pub fn release(counts: &mut Vec<u64>, index: usize) -> (ok: bool)
        ensures
            match release_spec(old(counts)@, index as int) {
                Some(next) => ok && final(counts)@ == next,
                None => !ok && final(counts)@ == old(counts)@,
            },
    {
        if index < counts.len() && counts[index] > 0 {
            counts[index] -= 1;
            true
        } else {
            false
        }
    }

    // A slice would do, but the shell owns a `Vec` and the count of
    // backends does not change.
    #[allow(clippy::ptr_arg)]
    /// Raise the count of backend `index` by one. Returns whether it happened.
    pub fn reserve(counts: &mut Vec<u64>, index: usize) -> (ok: bool)
        ensures
            match reserve_spec(old(counts)@, index as int) {
                Some(next) => ok && final(counts)@ == next,
                None => !ok && final(counts)@ == old(counts)@,
            },
    {
        if index < counts.len() && counts[index] < u64::MAX {
            counts[index] += 1;
            true
        } else {
            false
        }
    }

    // A slice would do, but the shell owns a `Vec` and the count of
    // backends does not change.
    #[allow(clippy::ptr_arg)]
    /// Lower the count of backend `from` by one and raise the one of `to`.
    /// Returns whether it happened; a refusal changes nothing.
    pub fn move_to(counts: &mut Vec<u64>, from: usize, to: usize) -> (ok: bool)
        ensures
            match move_spec(old(counts)@, from as int, to as int) {
                Some(next) => ok && final(counts)@ == next,
                None => !ok && final(counts)@ == old(counts)@,
            },
    {
        if !release(counts, from) {
            return false;
        }
        if !reserve(counts, to) {
            counts[from] += 1;
            return false;
        }
        true
    }

    /// The reservations held, over all backends.
    pub open spec fn total(counts: Seq<u64>) -> int
        decreases counts.len(),
    {
        if counts.len() == 0 {
            0
        } else {
            counts[0] as int + total(counts.skip(1))
        }
    }

    /// Changing one count changes the total by the difference.
    pub proof fn lemma_update_total(counts: Seq<u64>, index: int, value: u64)
        requires
            0 <= index < counts.len(),
        ensures
            total(counts.update(index, value)) == total(counts) - counts[index] as int + value as int,
        decreases counts.len(),
    {
        if index == 0 {
            assert(counts.update(0, value).skip(1) =~= counts.skip(1));
        } else {
            assert(counts.update(index, value).skip(1) =~= counts.skip(1).update(index - 1, value));
            lemma_update_total(counts.skip(1), index - 1, value);
        }
    }

    /// Reserving adds one reservation, releasing gives one back, and moving
    /// keeps the number held.
    pub proof fn lemma_reservation_totals(counts: Seq<u64>, from: int, to: int)
        requires
            0 <= from < counts.len(),
            counts[from] > 0,
        ensures
            (reserve_spec(counts, to)) is Some ==> total(reserve_spec(counts, to).unwrap()) == total(counts) + 1,
            total(release_spec(counts, from).unwrap()) == total(counts) - 1,
            (move_spec(counts, from, to)) is Some ==> total(move_spec(counts, from, to).unwrap()) == total(counts),
    {
        let released = release_spec(counts, from).unwrap();
        lemma_update_total(counts, from, (counts[from] - 1) as u64);
        if let Some(reserved) = reserve_spec(counts, to) {
            lemma_update_total(counts, to, (counts[to] + 1) as u64);
        }
        if let Some(moved) = move_spec(counts, from, to) {
            let raised = reserve_spec(released, to).unwrap();
            assert(moved == raised);
            lemma_update_total(released, to, (released[to] + 1) as u64);
        }
    }

    /// Releasing what was reserved gives the counts back exactly.
    pub proof fn lemma_reserve_then_release(counts: Seq<u64>, index: int)
        requires
            0 <= index < counts.len(),
            counts[index] < u64::MAX,
        ensures
            release_spec(reserve_spec(counts, index).unwrap(), index) == Some(counts),
    {
    }

    /// Every accepted call leaves every count unchanged but the ones it names,
    /// and the counts stay non-negative by their type.
    pub proof fn lemma_others_untouched(counts: Seq<u64>, index: int, other: int)
        requires
            0 <= index < counts.len(),
            0 <= other < counts.len(),
            other != index,
            counts[index] > 0,
            counts[index] < u64::MAX,
        ensures
            release_spec(counts, index).unwrap()[other] == counts[other],
            reserve_spec(counts, index).unwrap()[other] == counts[other],
    {
    }

    /// Proof test: the failover scenario, `a` drops by one and `b` rises.
    #[cfg(verus_only)]
    #[test]
    proof fn proof_test_move_and_release() {
        let counts = seq![1u64, 0u64, 2u64];
        let moved = move_spec(counts, 0, 1).unwrap();
        assert(moved[0] == 0 && moved[1] == 1 && moved[2] == 2);
        lemma_reservation_totals(counts, 0, 1);
        assert(total(moved) == 3);
        assert(release_spec(moved, 0) is None);
        assert(release_spec(moved, 3) is None);
        assert(move_spec(moved, 0, 1) is None);
        lemma_reserve_then_release(moved, 2);
        let released = release_spec(moved, 1).unwrap();
        assert(released[1] == 0);
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::breaker::{Breaker, Settings};
    use super::inflight;

    const T0: u64 = 1_700_000_000_000;
    const SECONDS: u64 = 30_000;

    fn settings() -> Settings {
        Settings {
            failures: 3,
            open_millis: SECONDS,
        }
    }

    /// Drive the breaker the way the shell will: `admit` before an attempt,
    /// then report the result.
    fn fail_until_open(settings: Settings, now: u64) -> Breaker {
        let mut state = Breaker::Closed { failures: 0 };
        while super::breaker::admit(&state, now).is_some() {
            state = super::breaker::on_failure(&state, settings, now);
        }
        state
    }

    #[test]
    fn three_failures_in_a_row_open_for_the_open_time() {
        let s = settings();
        let mut state = Breaker::Closed { failures: 0 };
        state = super::breaker::on_failure(&state, s, T0);
        assert_eq!(state, Breaker::Closed { failures: 1 });
        state = super::breaker::on_failure(&state, s, T0);
        assert_eq!(
            super::breaker::admit(&state, T0),
            Some(Breaker::Closed { failures: 2 })
        );
        state = super::breaker::on_failure(&state, s, T0);
        assert_eq!(
            state,
            Breaker::Open {
                until: T0 + SECONDS
            }
        );
        assert_eq!(super::breaker::admit(&state, T0 + SECONDS - 1), None);
        assert_eq!(super::breaker::admit(&state, T0 + SECONDS - 1), None);
    }

    #[test]
    fn a_success_closes_and_forgets_earlier_failures() {
        let s = settings();
        let state = Breaker::Closed { failures: 2 };
        assert_eq!(
            super::breaker::on_success(&state, T0),
            Breaker::Closed { failures: 0 }
        );
        // So the next failure is the first again.
        assert_eq!(
            fail_until_open(s, T0),
            Breaker::Open {
                until: T0 + SECONDS
            }
        );
        // A success from an attempt started before the breaker opened does
        // not cut the open time short.
        let open = Breaker::Open {
            until: T0 + SECONDS,
        };
        assert_eq!(super::breaker::on_success(&open, T0 + 1), open);
    }

    #[test]
    fn after_the_open_time_exactly_one_trial_is_let_through() {
        let s = settings();
        let open = Breaker::Open {
            until: T0 + SECONDS,
        };
        let trial = super::breaker::admit(&open, T0 + SECONDS).expect("one trial is due");
        assert_eq!(
            trial,
            Breaker::HalfOpen {
                trial_in_flight: true
            }
        );
        assert_eq!(super::breaker::admit(&trial, T0 + SECONDS + 1), None);
        assert_eq!(super::breaker::admit(&trial, T0 + SECONDS + 2), None);
        // A failed trial opens it again.
        let reopened = super::breaker::on_failure(&trial, s, T0 + SECONDS + 1);
        assert_eq!(
            reopened,
            Breaker::Open {
                until: T0 + 2 * SECONDS + 1
            }
        );
        assert_eq!(super::breaker::admit(&reopened, T0 + 2 * SECONDS), None);
        // A successful trial closes it.
        let trial = super::breaker::admit(&reopened, T0 + 2 * SECONDS + 1).unwrap();
        assert_eq!(
            super::breaker::on_success(&trial, T0 + 2 * SECONDS + 2),
            Breaker::Closed { failures: 0 }
        );
    }

    #[test]
    fn a_cancelled_trial_lets_another_through() {
        let trial = Breaker::HalfOpen {
            trial_in_flight: true,
        };
        let after_cancel = super::breaker::on_cancel(&trial);
        assert_eq!(
            after_cancel,
            Breaker::HalfOpen {
                trial_in_flight: false
            }
        );
        for i in 1..=5u64 {
            let again = super::breaker::admit(&after_cancel, T0 + SECONDS + i)
                .expect("another trial is due");
            assert_eq!(
                again,
                Breaker::HalfOpen {
                    trial_in_flight: true
                }
            );
            // Cancelling is not a failure: the breaker never opens.
            assert_eq!(super::breaker::on_cancel(&again), after_cancel);
        }
        // Nothing else is half-open, so a cancel elsewhere changes nothing.
        let open = Breaker::Open { until: T0 };
        assert_eq!(super::breaker::on_cancel(&open), open);
    }

    #[test]
    fn eight_requests_for_four_idle_backends_give_two_each() {
        let mut counts = vec![0u64; 4];
        for _ in 0..8 {
            // Least in flight, ties to the lowest index: the router's choice
            // among equals is applied through `reserve` alone.
            let target = counts
                .iter()
                .enumerate()
                .min_by_key(|&(index, count)| (*count, index))
                .map(|(index, _)| index)
                .unwrap();
            assert!(inflight::reserve(&mut counts, target));
        }
        assert_eq!(counts, vec![2, 2, 2, 2]);
    }

    #[test]
    fn a_failed_attempt_moves_the_reservation() {
        let (a, b) = (0usize, 1usize);
        let mut counts = vec![1u64, 0u64];
        assert!(inflight::move_to(&mut counts, a, b));
        assert_eq!(counts, vec![0, 1]);
        // A disconnect after commit releases it.
        assert!(inflight::release(&mut counts, b));
        assert_eq!(counts, vec![0, 0]);
    }

    #[test]
    fn releasing_below_zero_is_refused_and_never_wraps() {
        let original = vec![0u64, 2];
        for from in [0usize, 2] {
            let mut counts = original.clone();
            assert!(!inflight::release(&mut counts, from), "{from}");
            assert_eq!(counts, original);
            assert!(!inflight::move_to(&mut counts, from, 1), "{from}");
            assert_eq!(counts, original);
        }
        assert!(!inflight::reserve(&mut original.clone(), 9));
        let mut full = vec![u64::MAX];
        assert!(!inflight::reserve(&mut full, 0));
        assert_eq!(full, vec![u64::MAX]);
    }

    #[test]
    fn a_move_to_the_same_backend_keeps_the_count() {
        let mut counts = vec![3u64];
        assert!(inflight::move_to(&mut counts, 0, 0));
        assert_eq!(counts, vec![3]);
    }

    /// A small deterministic generator, so the test needs no dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn a_random_sequence_of_calls_ends_with_every_count_at_zero() {
        const BACKENDS: usize = 5;
        for seed in 1..=20u64 {
            let mut rng = Rng(seed);
            let mut counts = vec![0u64; BACKENDS];
            // Every live request holds the backend it reserved, in order.
            let mut held: Vec<usize> = Vec::new();
            for _ in 0..400 {
                let roll = rng.next();
                let index = (roll % BACKENDS as u64) as usize;
                match roll % 3 {
                    0 => {
                        if inflight::reserve(&mut counts, index) {
                            held.push(index);
                        }
                    }
                    1 => {
                        let to = (rng.next() % BACKENDS as u64) as usize;
                        let before = counts.clone();
                        if inflight::move_to(&mut counts, index, to) {
                            let slot = held.iter().position(|&b| b == index).expect("held");
                            held[slot] = to;
                        } else {
                            assert_eq!(counts, before);
                        }
                    }
                    _ => {
                        if inflight::release(&mut counts, index) {
                            let slot = held.iter().position(|&b| b == index).expect("held");
                            held.swap_remove(slot);
                        }
                    }
                }
                assert_eq!(
                    counts.iter().map(|c| *c as usize).sum::<usize>(),
                    held.len(),
                    "seed {seed}"
                );
            }
            for backend in held {
                assert!(inflight::release(&mut counts, backend));
            }
            assert_eq!(counts, vec![0u64; BACKENDS], "seed {seed}");
        }
    }
}
