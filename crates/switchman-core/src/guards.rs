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
///
/// Every attempt carries a trial id. An attempt admitted by a closed breaker
/// has `NO_TRIAL`; a trial admitted at or after the deadline, or from a
/// half-open breaker with no trial running, gets the breaker's `next_trial`,
/// and the breaker raises `next_trial`. Only the half-open trial's own result
/// or cancellation, reported with its id, changes a half-open breaker. A
/// report with any other id is a no-op that returns the state unchanged, so a
/// late cancellation from an attempt that is not the trial cannot free the
/// slot for a second concurrent trial. Ids are unique up to `u64::MAX` trials.
pub mod breaker {
    // Only the specs and proofs need the prelude, and they are erased in a
    // normal build.
    #[cfg(verus_only)]
    use super::*;

    /// The trial id of an attempt that is not a half-open trial. Trial ids
    /// start at 1, so it never names a trial.
    pub const NO_TRIAL: u64 = 0;

    /// The state of one backend's circuit breaker. `next_trial` is the id the
    /// next admitted trial gets.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Breaker {
        Closed { failures: u32, next_trial: u64 },
        Open { until: u64, next_trial: u64 },
        HalfOpen { trial_in_flight: bool, trial_id: u64, next_trial: u64 },
    }

    /// A new breaker: closed, with no failures and trial id 1 next.
    pub closed spec fn new() -> Breaker {
        Breaker::Closed { failures: 0, next_trial: 1 }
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

    /// The id the next admitted trial gets. Every variant carries it, so it
    /// is read by a function rather than `->`.
    pub open spec fn next_trial_of(state: Breaker) -> u64 {
        match state {
            Breaker::Closed { failures: _, next_trial } => next_trial,
            Breaker::Open { until: _, next_trial } => next_trial,
            Breaker::HalfOpen { trial_in_flight: _, trial_id: _, next_trial } => next_trial,
        }
    }

    /// Trial ids are sound: the next one is at least 1, so it never equals
    /// `NO_TRIAL`, and the current trial got an id below it.
    pub open spec fn sound_ids(state: Breaker) -> bool {
        next_trial_of(state) >= 1
            && (state is HalfOpen ==> (state->trial_id < next_trial_of(state)))
    }

    /// The deadline of a failure reported at `now`: `now + open_millis` when
    /// that fits in a `u64`, and `u64::MAX` otherwise.
    pub open spec fn deadline(now: u64, open_millis: u64) -> u64 {
        if now + open_millis <= u64::MAX as int {
            (now + open_millis) as u64
        } else {
            u64::MAX
        }
    }

    /// Whether an attempt may start now, and the breaker to store if it may,
    /// with the trial id to report its result with. `Some((state, id))` means
    /// go ahead, store `state` and remember `id`; `None` means the attempt is
    /// refused with reason `circuit_open`. A closed breaker admits every
    /// attempt with `NO_TRIAL`. An open one admits none before its deadline
    /// and one trial afterwards. A half-open one admits nothing while its
    /// trial runs and one more trial once the slot is free.
    pub open spec fn admit_spec(state: Breaker, now: u64) -> Option<(Breaker, u64)> {
        let n = next_trial_of(state);
        let after = if n < u64::MAX { (n + 1) as u64 } else { u64::MAX };
        match state {
            Breaker::Closed { failures, next_trial } => Some((Breaker::Closed {
                failures,
                next_trial,
            }, NO_TRIAL)),
            Breaker::Open { until, next_trial } => {
                if now >= until {
                    Some((Breaker::HalfOpen { trial_in_flight: true, trial_id: n, next_trial: after }, n))
                } else {
                    None
                }
            },
            Breaker::HalfOpen { trial_in_flight: _, trial_id, next_trial } => {
                if state->trial_in_flight {
                    None
                } else {
                    Some((Breaker::HalfOpen { trial_in_flight: true, trial_id: n, next_trial: after }, n))
                }
            },
        }
    }

    /// Exec twin of `admit_spec`.
    pub fn admit(state: &Breaker, now: u64) -> (next: Option<(Breaker, u64)>)
        ensures
            next == admit_spec(*state, now),
    {
        match *state {
            Breaker::Closed { failures, next_trial } => Some((Breaker::Closed {
                failures,
                next_trial,
            }, NO_TRIAL)),
            Breaker::Open { until, next_trial } => {
                if now >= until {
                    Some((Breaker::HalfOpen {
                        trial_in_flight: true,
                        trial_id: next_trial,
                        next_trial: if next_trial < u64::MAX { next_trial + 1 } else { u64::MAX },
                    }, next_trial))
                } else {
                    None
                }
            },
            Breaker::HalfOpen { trial_in_flight: false, trial_id: _, next_trial } => Some((Breaker::HalfOpen {
                trial_in_flight: true,
                trial_id: next_trial,
                next_trial: if next_trial < u64::MAX { next_trial + 1 } else { u64::MAX },
            }, next_trial)),
            Breaker::HalfOpen { trial_in_flight: true, trial_id: _, next_trial: _ } => None,
        }
    }
    /// The id the breaker's current half-open trial reports with, or
    /// `NO_TRIAL` when no trial is running.
    pub open spec fn own_id(state: Breaker) -> u64 {
        if state is HalfOpen && state->trial_in_flight {
            state->trial_id
        } else {
            NO_TRIAL
        }
    }

    /// The result of a failed attempt with trial id `id`. From closed, the
    /// failure count rises until it reaches `settings.failures`, then the
    /// breaker opens. A half-open trial's own failure opens the breaker again;
    /// a failure with any other id changes nothing. An already open breaker is
    /// left alone with the same deadline: the failure belongs to an earlier
    /// attempt. The deadline is `deadline(now, settings.open_millis)`.
    pub open spec fn on_failure_spec(state: Breaker, settings: Settings, now: u64, id: u64) -> Breaker {
        let until = deadline(now, settings.open_millis);
        match state {
            Breaker::Closed { failures, next_trial } => {
                if failures as int + 1 >= settings.failures as int {
                    Breaker::Open { until, next_trial }
                } else {
                    Breaker::Closed { failures: (failures + 1) as u32, next_trial }
                }
            },
            Breaker::HalfOpen { trial_in_flight: true, trial_id, next_trial } if id == trial_id => Breaker::Open {
                until,
                next_trial,
            },
            s => s,
        }
    }

    /// Exec twin of `on_failure_spec`.
    pub fn on_failure(state: &Breaker, settings: Settings, now: u64, id: u64) -> (next: Breaker)
        ensures
            next == on_failure_spec(*state, settings, now, id),
    {
        let until = now.saturating_add(settings.open_millis);
        match *state {
            Breaker::Closed { failures, next_trial } => {
                if failures.saturating_add(1) >= settings.failures {
                    Breaker::Open { until, next_trial }
                } else {
                    Breaker::Closed { failures: failures + 1, next_trial }
                }
            },
            Breaker::HalfOpen { trial_in_flight: true, trial_id, next_trial } if id == trial_id => Breaker::Open {
                until,
                next_trial,
            },
            s => s,
        }
    }

    /// The result of a successful attempt with trial id `id`. A closed breaker
    /// forgets its failures. A half-open trial's own success closes the
    /// breaker; a success with any other id leaves a half-open breaker as it
    /// is. A success that arrives while the breaker is still open, before its
    /// deadline, is ignored and the breaker stays open with the same deadline;
    /// once the deadline has passed it closes the breaker.
    pub open spec fn on_success_spec(state: Breaker, now: u64, id: u64) -> (next: Breaker) {
        match state {
            Breaker::Closed { failures: _, next_trial } => Breaker::Closed { failures: 0, next_trial },
            Breaker::HalfOpen { trial_in_flight: true, trial_id, next_trial } if id == trial_id => Breaker::Closed {
                failures: 0,
                next_trial,
            },
            Breaker::Open { until, next_trial } => {
                if now >= until {
                    Breaker::Closed { failures: 0, next_trial }
                } else {
                    Breaker::Open { until, next_trial }
                }
            },
            s => s,
        }
    }

    /// Exec twin of `on_success_spec`.
    pub fn on_success(state: &Breaker, now: u64, id: u64) -> (next: Breaker)
        ensures
            next == on_success_spec(*state, now, id),
    {
        match *state {
            Breaker::Closed { failures: _, next_trial } => Breaker::Closed { failures: 0, next_trial },
            Breaker::HalfOpen { trial_in_flight: true, trial_id, next_trial } if id == trial_id => Breaker::Closed {
                failures: 0,
                next_trial,
            },
            Breaker::Open { until, next_trial } => {
                if now >= until {
                    Breaker::Closed { failures: 0, next_trial }
                } else {
                    Breaker::Open { until, next_trial }
                }
            },
            s => s,
        }
    }

    /// A trial attempt with id `id` was cancelled by the client. It counts as
    /// neither a success nor a failure, so the breaker stays half-open, keeps
    /// its trial id, and lets one more trial through. A cancellation with any
    /// other id, or for a breaker that is not half-open with its trial
    /// running, is a no-op that returns the state unchanged.
    pub open spec fn on_cancel_spec(state: Breaker, id: u64) -> (next: Breaker) {
        match state {
            Breaker::HalfOpen { trial_in_flight: true, trial_id, next_trial } if id == trial_id => Breaker::HalfOpen {
                trial_in_flight: false,
                trial_id,
                next_trial,
            },
            s => s,
        }
    }

    /// Exec twin of `on_cancel_spec`.
    pub fn on_cancel(state: &Breaker, id: u64) -> (next: Breaker)
        ensures
            next == on_cancel_spec(*state, id),
    {
        match *state {
            Breaker::HalfOpen { trial_in_flight: true, trial_id, next_trial } if id == trial_id => Breaker::HalfOpen {
                trial_in_flight: false,
                trial_id,
                next_trial,
            },
            s => s,
        }
    }

    /// A closed breaker holds fewer failures than it takes to open it.
    pub open spec fn sound(state: Breaker, settings: Settings) -> bool {
        match state {
            Breaker::Closed { failures, next_trial: _ } => failures < settings.failures,
            _ => true,
        }
    }

    /// A failure applied to a sound breaker leaves a sound breaker, so the
    /// failure count never reaches the threshold while closed.
    pub proof fn lemma_failure_keeps_sound(state: Breaker, settings: Settings, now: u64, id: u64)
        requires
            wf(settings),
            sound(state, settings),
        ensures
            sound(on_failure_spec(state, settings, now, id), settings),
    {
        match state {
            Breaker::Closed { failures, next_trial: _ } => {
                if !(failures as int + 1 >= settings.failures as int) {
                    assert(failures as int + 1 < settings.failures as int);
                }
            },
            _ => {}
        }
    }

    /// An opened breaker refuses every attempt until its deadline and admits
    /// exactly one trial at it, whose id is the breaker's `next_trial`.
    pub proof fn lemma_open_refuses_until_deadline(state: Breaker, settings: Settings, now: u64)
        requires
            wf(settings),
            settings.open_millis >= 1,
            next_trial_of(state) < u64::MAX,
            (state is HalfOpen && state->trial_in_flight)
                || (state is Closed && state->failures + 1 >= settings.failures),
        ensures
            (on_failure_spec(state, settings, now, own_id(state))) is Open
                && admit_spec(
                    on_failure_spec(state, settings, now, own_id(state)),
                    ((on_failure_spec(state, settings, now, own_id(state))->until) as int - 1) as u64,
                ) is None
                && admit_spec(
                    on_failure_spec(state, settings, now, own_id(state)),
                    on_failure_spec(state, settings, now, own_id(state))->until,
                ) == Some((
                    Breaker::HalfOpen {
                        trial_in_flight: true,
                        trial_id: next_trial_of(state),
                        next_trial: (next_trial_of(state) + 1) as u64,
                    },
                    next_trial_of(state),
                )),
    {
        let opened = on_failure_spec(state, settings, now, own_id(state));
        assert(opened is Open);
        assert(next_trial_of(opened) == next_trial_of(state));
        if settings.open_millis <= u64::MAX as int - now as int {
            assert((opened->until) as int == now as int + settings.open_millis as int);
        } else {
            assert(opened->until == u64::MAX);
        }
        assert(opened->until >= 1);
    }

    /// A half-open breaker admits no second trial while the first runs. Only
    /// a cancellation with the trial's own id gives the slot back, after
    /// which exactly one more trial is admitted with a fresh id.
    pub proof fn lemma_half_open_admits_one_trial(now: u64, k: u64, n: u64)
        requires
            n < u64::MAX,
        ensures
            admit_spec(Breaker::HalfOpen { trial_in_flight: true, trial_id: k, next_trial: n }, now) is None,
            on_cancel_spec(Breaker::HalfOpen { trial_in_flight: true, trial_id: k, next_trial: n }, k)
                == (Breaker::HalfOpen { trial_in_flight: false, trial_id: k, next_trial: n }),
            admit_spec(
                on_cancel_spec(Breaker::HalfOpen { trial_in_flight: true, trial_id: k, next_trial: n }, k),
                now,
            ) == Some((
                Breaker::HalfOpen { trial_in_flight: true, trial_id: n, next_trial: (n + 1) as u64 },
                n,
            )),
            admit_spec(Breaker::HalfOpen { trial_in_flight: true, trial_id: k, next_trial: n }, now) is None,
    {
    }

    /// A result or cancellation with a stale id, one other than the id of the
    /// trial in flight, leaves a half-open breaker exactly unchanged. So
    /// while trial `k` runs no second trial is admitted: only `k` itself can
    /// free the slot.
    pub proof fn lemma_stale_id_is_noop(state: Breaker, settings: Settings, now: u64, id: u64)
        requires
            state is HalfOpen,
            state->trial_in_flight,
            id != state->trial_id,
        ensures
            on_failure_spec(state, settings, now, id) == state,
            on_success_spec(state, now, id) == state,
            on_cancel_spec(state, id) == state,
            admit_spec(on_cancel_spec(state, id), now) is None,
    {
    }

    /// A success leaves a closed breaker closed with no failures, and a
    /// half-open breaker whose trial reports it closed with no failures. An
    /// open breaker before its deadline ignores it and stays open with the
    /// same deadline; at or after the deadline the success closes it.
    pub proof fn lemma_success_closes(state: Breaker, now: u64, id: u64)
        ensures
            state is Closed
                ==> on_success_spec(state, now, id) == (Breaker::Closed {
                    failures: 0,
                    next_trial: next_trial_of(state),
                }),
            state is HalfOpen && state->trial_in_flight && id == state->trial_id
                ==> on_success_spec(state, now, id) == (Breaker::Closed {
                    failures: 0,
                    next_trial: next_trial_of(state),
                }),
            state is Open && now < state->until ==> on_success_spec(state, now, id) == state,
            state is Open && now >= state->until
                ==> on_success_spec(state, now, id) == (Breaker::Closed {
                    failures: 0,
                    next_trial: next_trial_of(state),
                }),
    {
    }

    /// A trial that fails opens the breaker again; a trial that succeeds
    /// closes it.
    pub proof fn lemma_trial_outcomes(settings: Settings, now: u64, k: u64, n: u64)
        requires
            wf(settings),
        ensures
            on_failure_spec(Breaker::HalfOpen { trial_in_flight: true, trial_id: k, next_trial: n }, settings, now, k)
                is Open,
            on_success_spec(Breaker::HalfOpen { trial_in_flight: true, trial_id: k, next_trial: n }, now, k)
                == (Breaker::Closed { failures: 0, next_trial: n }),
    {
    }

    /// `n` failures in a row on a breaker, all reported at `now` by attempts
    /// that are not trials.
    pub open spec fn fail_n(state: Breaker, settings: Settings, now: u64, n: nat) -> Breaker
        decreases n,
    {
        if n == 0 {
            state
        } else {
            on_failure_spec(fail_n(state, settings, now, (n - 1) as nat), settings, now, NO_TRIAL)
        }
    }

    /// Fewer than `settings.failures` failures leave a closed breaker that
    /// counts exactly them.
    pub proof fn lemma_failures_below_threshold(settings: Settings, now: u64, n: nat)
        requires
            wf(settings),
            n < settings.failures,
        ensures
            fail_n(new(), settings, now, n) == (Breaker::Closed {
                failures: n as u32,
                next_trial: 1,
            }),
        decreases n,
    {
        if n > 0 {
            lemma_failures_below_threshold(settings, now, (n - 1) as nat);
            assert(fail_n(new(), settings, now, (n - 1) as nat) == (Breaker::Closed {
                failures: (n - 1) as u32,
                next_trial: 1,
            }));
            assert(fail_n(new(), settings, now, n) == on_failure_spec(
                Breaker::Closed { failures: (n - 1) as u32, next_trial: 1 },
                settings,
                now,
                NO_TRIAL,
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
            Breaker::Closed { failures: (n - 1) as u32, next_trial: 1 },
            settings,
            now,
            NO_TRIAL,
        ));
    }

    /// An open breaker stays open however many late failures reach it, and
    /// they leave its deadline exactly as it was.
    pub proof fn lemma_open_stays_open(state: Breaker, settings: Settings, now: u64, n: nat)
        requires
            state is Open,
        ensures
            fail_n(state, settings, now, n) is Open,
            fail_n(state, settings, now, n)->until == state->until,
        decreases n,
    {
        if n > 0 {
            lemma_open_stays_open(state, settings, now, (n - 1) as nat);
            assert(fail_n(state, settings, now, (n - 1) as nat)->until == state->until);
        }
    }

    /// Proof test: the scenario of the requirement, end to end with time
    /// passed in.
    #[cfg(verus_only)]
    #[test]
    proof fn proof_test_opens_then_one_trial() {
        let settings = Settings { failures: 3, open_millis: 30_000 };
        let mut s = new();
        assert(admit_spec(s, 1_000) == Some((s, NO_TRIAL)));
        s = fail_n(s, settings, 1_000, 2);
        assert(s == (Breaker::Closed { failures: 2, next_trial: 1 }));
        assert(admit_spec(s, 1_001) == Some((s, NO_TRIAL)));
        s = on_failure_spec(s, settings, 1_002, NO_TRIAL);
        assert(s == (Breaker::Open { until: 31_002, next_trial: 1 }));
        lemma_open_stays_open(s, settings, 1_003, 5);
        assert(fail_n(s, settings, 1_003, 5) == s);
        lemma_open_refuses_until_deadline(Breaker::Closed { failures: 2, next_trial: 1 }, settings, 1_002);
        assert(admit_spec(s, 31_001) is None);
        let (s, k) = admit_spec(s, 31_002).unwrap();
        assert(s == (Breaker::HalfOpen { trial_in_flight: true, trial_id: 1, next_trial: 2 }));
        assert(k == 1);
        lemma_half_open_admits_one_trial(31_003, 1, 2);
        lemma_stale_id_is_noop(s, settings, 31_003, 7);
        assert(on_cancel_spec(s, 7) == s);
        assert(admit_spec(s, 31_003) is None);
        s = on_cancel_spec(s, k);
        assert(s == (Breaker::HalfOpen { trial_in_flight: false, trial_id: 1, next_trial: 2 }));
        let (s, k) = admit_spec(s, 31_004).unwrap();
        assert(s == (Breaker::HalfOpen { trial_in_flight: true, trial_id: 2, next_trial: 3 }));
        s = on_failure_spec(s, settings, 31_005, k);
        assert(s == (Breaker::Open { until: 61_005, next_trial: 3 }));
        let (s, k) = admit_spec(s, 61_005).unwrap();
        s = on_success_spec(s, 61_006, k);
        assert(s == (Breaker::Closed { failures: 0, next_trial: 4 }));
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
impl breaker::Breaker {
    fn trial_in_flight(&self) -> bool {
        match self {
            breaker::Breaker::HalfOpen {
                trial_in_flight, ..
            } => *trial_in_flight,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::breaker::{Breaker, NO_TRIAL, Settings};
    use super::inflight;

    const T0: u64 = 1_700_000_000_000;
    const SECONDS: u64 = 30_000;

    /// A new breaker as the shell stores it.
    fn fresh() -> Breaker {
        Breaker::Closed {
            failures: 0,
            next_trial: 1,
        }
    }

    fn settings() -> Settings {
        Settings {
            failures: 3,
            open_millis: SECONDS,
        }
    }

    /// Drive the breaker the way the shell will: `admit` before an attempt,
    /// then report the result. A closed breaker admits every attempt and
    /// opens after `settings.failures` failures, so one more round than that
    /// is enough; if the breaker has not opened by then the breaker is broken
    /// and this fails instead of looping forever.
    fn fail_until_open(settings: Settings, now: u64) -> Breaker {
        let rounds = settings.failures as usize;
        let mut state = fresh();
        for _ in 0..rounds {
            assert!(
                super::breaker::admit(&state, now).is_some(),
                "a closed breaker admits every attempt"
            );
            state = super::breaker::on_failure(&state, settings, now, NO_TRIAL);
        }
        assert!(
            matches!(state, Breaker::Open { .. }),
            "{rounds} failures must open a breaker that opens at {}",
            settings.failures
        );
        state
    }

    #[test]
    fn three_failures_in_a_row_open_for_the_open_time() {
        let s = settings();
        let mut state = fresh();
        state = super::breaker::on_failure(&state, s, T0, NO_TRIAL);
        assert_eq!(
            state,
            Breaker::Closed {
                failures: 1,
                next_trial: 1
            }
        );
        state = super::breaker::on_failure(&state, s, T0, NO_TRIAL);
        assert_eq!(
            super::breaker::admit(&state, T0),
            Some((
                Breaker::Closed {
                    failures: 2,
                    next_trial: 1
                },
                NO_TRIAL
            ))
        );
        state = super::breaker::on_failure(&state, s, T0, NO_TRIAL);
        assert_eq!(
            state,
            Breaker::Open {
                until: T0 + SECONDS,
                next_trial: 1
            }
        );
        assert_eq!(super::breaker::admit(&state, T0 + SECONDS - 1), None);
        assert_eq!(super::breaker::admit(&state, T0 + SECONDS - 1), None);
    }

    #[test]
    fn a_success_closes_and_forgets_earlier_failures() {
        let s = settings();
        let state = Breaker::Closed {
            failures: 2,
            next_trial: 1,
        };
        assert_eq!(super::breaker::on_success(&state, T0, NO_TRIAL), fresh());
        // So the next failure is the first again.
        assert_eq!(
            fail_until_open(s, T0),
            Breaker::Open {
                until: T0 + SECONDS,
                next_trial: 1
            }
        );
    }

    #[test]
    fn a_late_failure_does_not_extend_the_open_time() {
        let s = settings();
        let open = fail_until_open(s, T0);
        let mut state = open;
        for i in 1..=5u64 {
            state = super::breaker::on_failure(&state, s, T0 + i * 1_000, NO_TRIAL);
            assert_eq!(state, open, "a late failure must not move the deadline");
            assert_eq!(super::breaker::admit(&state, T0 + i * 1_000), None);
        }
    }

    #[test]
    fn a_success_while_open_before_the_deadline_is_ignored() {
        let s = settings();
        let open = fail_until_open(s, T0);
        // From an attempt started before the breaker opened, and from a
        // cancelled earlier trial: neither cuts the open time short.
        assert_eq!(super::breaker::on_success(&open, T0 + 1, NO_TRIAL), open);
        assert_eq!(
            super::breaker::on_success(&open, T0 + SECONDS - 1, 99),
            open
        );
        assert_eq!(super::breaker::admit(&open, T0 + SECONDS - 1), None);
        // At the deadline, and after it, the same success closes it.
        assert_eq!(
            super::breaker::on_success(&open, T0 + SECONDS, NO_TRIAL),
            fresh()
        );
        assert_eq!(
            super::breaker::on_success(&open, T0 + 2 * SECONDS, NO_TRIAL),
            fresh()
        );
    }

    #[test]
    fn after_the_open_time_exactly_one_trial_is_let_through() {
        let s = settings();
        let open = Breaker::Open {
            until: T0 + SECONDS,
            next_trial: 1,
        };
        let (trial, id) = super::breaker::admit(&open, T0 + SECONDS).expect("one trial is due");
        assert_eq!(id, 1);
        assert_eq!(
            trial,
            Breaker::HalfOpen {
                trial_in_flight: true,
                trial_id: 1,
                next_trial: 2
            }
        );
        assert_eq!(super::breaker::admit(&trial, T0 + SECONDS + 1), None);
        assert_eq!(super::breaker::admit(&trial, T0 + SECONDS + 2), None);
        // A failed trial opens it again.
        let reopened = super::breaker::on_failure(&trial, s, T0 + SECONDS + 1, id);
        assert_eq!(
            reopened,
            Breaker::Open {
                until: T0 + 2 * SECONDS + 1,
                next_trial: 2
            }
        );
        assert_eq!(super::breaker::admit(&reopened, T0 + 2 * SECONDS), None);
        // A successful trial closes it.
        let (trial, id) = super::breaker::admit(&reopened, T0 + 2 * SECONDS + 1).unwrap();
        assert_eq!(id, 2);
        assert_eq!(
            super::breaker::on_success(&trial, T0 + 2 * SECONDS + 2, id),
            Breaker::Closed {
                failures: 0,
                next_trial: 3
            }
        );
    }

    #[test]
    fn a_cancelled_trial_lets_another_through() {
        let trial = Breaker::HalfOpen {
            trial_in_flight: true,
            trial_id: 4,
            next_trial: 5,
        };
        let after_cancel = Breaker::HalfOpen {
            trial_in_flight: false,
            trial_id: 4,
            next_trial: 5,
        };
        assert_eq!(super::breaker::on_cancel(&trial, 4), after_cancel);
        for i in 1..=5u64 {
            let (next, id) = super::breaker::admit(&after_cancel, T0 + SECONDS + i)
                .expect("another trial is due");
            assert_eq!(id, 5);
            assert_eq!(
                next,
                Breaker::HalfOpen {
                    trial_in_flight: true,
                    trial_id: 5,
                    next_trial: 6
                }
            );
            let given_back = Breaker::HalfOpen {
                trial_in_flight: false,
                trial_id: 5,
                next_trial: 6,
            };
            // Cancelling is not a failure: the breaker never opens.
            assert_eq!(super::breaker::on_cancel(&next, 5), given_back);
        }
        // Nothing else is half-open, so a cancel elsewhere changes nothing.
        let open = Breaker::Open {
            until: T0,
            next_trial: 1,
        };
        assert_eq!(super::breaker::on_cancel(&open, 1), open);
    }
    #[test]
    fn a_stale_report_cannot_free_the_trial_slot() {
        let s = settings();
        let open = Breaker::Open {
            until: T0,
            next_trial: 7,
        };
        let (trial, id) = super::breaker::admit(&open, T0).expect("one trial is due");
        assert_eq!(id, 7);
        // A late cancellation or result from an attempt that is not the
        // trial: the closed attempts' `NO_TRIAL`, an earlier trial's id, or
        // an id never issued. Each is a no-op and no second trial is let in.
        for stale in [NO_TRIAL, 6, 8, u64::MAX] {
            assert_eq!(super::breaker::on_cancel(&trial, stale), trial);
            assert_eq!(super::breaker::on_failure(&trial, s, T0 + 1, stale), trial);
            assert_eq!(super::breaker::on_success(&trial, T0 + 1, stale), trial);
            assert_eq!(super::breaker::admit(&trial, T0 + 1), None);
        }
        // Only the trial's own report counts.
        assert!(!super::breaker::on_cancel(&trial, id).trial_in_flight());
        assert_eq!(
            super::breaker::on_success(&trial, T0 + 1, id),
            Breaker::Closed {
                failures: 0,
                next_trial: 8
            }
        );
        // A report sent twice for a finished trial is stale too.
        let done = Breaker::HalfOpen {
            trial_in_flight: false,
            trial_id: id,
            next_trial: 8,
        };
        assert_eq!(super::breaker::on_cancel(&done, id), done);
        assert_eq!(super::breaker::on_success(&done, T0 + 1, id), done);
    }

    #[test]
    fn eight_requests_for_four_idle_backends_give_two_each() {
        let mut counts = vec![0u64; 4];
        for _ in 0..8 {
            // Least in flight, ties to the lowest index: the router's choice
            // among equals is applied through `reserve` alone.
            // Which backend is chosen is #23's concern; this test covers the
            // `reserve` arithmetic only.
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
