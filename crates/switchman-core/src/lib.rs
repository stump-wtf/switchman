//! Switchman's decision core.
//!
//! Everything that decides where a request goes lives here: classification
//! results, policy evaluation, candidate ordering and the failover state
//! machine. The crate is pure and synchronous on purpose. It takes no
//! `tokio`, no network and no filesystem, so its functions can be proved
//! with Verus and shared with a model checker. The async binary in
//! `switchman` is a thin adapter that reads bytes, calls this crate and
//! writes bytes.
//!
//! The code lives inside `verus! { ... }`. A normal `cargo build` compiles
//! the `exec` functions and erases the specs and proofs; `make verify` runs
//! the Verus verifier over the same source.
//!
//! @joestump-agent 12/25/2026 - Added with the Verus proofs. The proofs live
//!   in `failover` next to the code they prove, not in a separate crate, so
//!   the binary cannot drift onto an unverified copy.
use vstd::prelude::*;

verus! {

/// Failover State Machine
///
/// The state machine from ADR-0002: fail over only before the first content
/// byte. A request starts in `Routing`, moves to `Attempting` the first
/// candidate, and may move to the next candidate (or give up) only while
/// attempting. The first content delta commits the backend; after that the
/// backend never changes and upstream errors pass through to the client.
///
/// `start` and `step` are total: no preconditions and no panic, so the
/// unverified shell can call them with whatever it has. An event the state
/// does not allow yields `None` rather than a changed state. A well-formed
/// state (see `wf`) always accepts an event; `Routing` and `Done` accept
/// none. Each `exec` function is specified by a `spec` twin, and every proof
/// is stated over the twins.
///
/// @joestump-agent 12/25/2026 - `BackendId` is an index into the candidate
///   list rather than a copied string: equality is then structural and the
///   solver does not need string axioms.
///
/// @joestump-agent 12/25/2026 - Strengthened the theorems after mutation testing.
///   Five broken machines still verified, because the old lemmas let `Done`
///   name any backend and bounded attempts for one `UpstreamError` step
///   only. `lemma_request_keeps_its_backend` and
///   `lemma_request_attempts_bounded` now cover a whole request from
///   `start`. Also corrected the entry above: `BackendId` indexes the
///   configured backends, not the candidate list.
pub mod failover {
    // Only the specs and proofs need the prelude, and they are erased in a
    // normal build.
    #[cfg(verus_only)]
    use super::*;

    /// Identifies one backend by its index into the configured backend list.
    /// This is not its position among the candidates: a router may offer
    /// backend 2 first, so always read it through `Candidate::backend`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct BackendId {
        pub index: usize,
    }

    /// A backend offered to the state machine, with the reason it was chosen.
    pub struct Candidate {
        pub backend: BackendId,
        pub reason: String,
    }

    /// What the shell observed on the current attempt.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Event {
        /// The upstream failed before any content byte was forwarded.
        UpstreamError,
        /// The first content or tool-call delta arrived. Role-only and
        /// keepalive frames are not this event.
        FirstContent,
        /// The upstream finished the response.
        Completed,
    }

    /// How a request ended.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Outcome {
        /// Every candidate failed within its retry budget.
        Exhausted,
        /// The committed backend finished the response.
        Completed { backend: BackendId },
        /// The committed backend failed mid-stream. The error goes to the
        /// client unchanged because failover after commit is not allowed.
        Errored { backend: BackendId },
    }

    /// The four states of the failover machine.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FailoverState {
        /// No attempt has started.
        Routing,
        /// Trying candidate `index`; `remaining_retries` counts the retries
        /// left for this candidate before moving on to the next.
        Attempting { index: usize, remaining_retries: usize },
        /// The first content byte was forwarded from `backend`.
        Committed { backend: BackendId },
        /// Terminal.
        Done { outcome: Outcome },
    }

    /// A state the machine can be in for this candidate list: an attempt
    /// points at a real candidate and has not spent more retries than
    /// allowed.
    pub open spec fn wf(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState) -> bool {
        match state {
            FailoverState::Routing => true,
            FailoverState::Attempting { index, remaining_retries } => index < candidates.len()
                && remaining_retries <= retries_per_candidate,
            FailoverState::Committed { backend } => true,
            FailoverState::Done { outcome } => true,
        }
    }

    /// The state a request starts in. An empty candidate list is exhausted
    /// immediately instead of being a precondition the shell has to uphold.
    pub open spec fn start_spec(candidates: Seq<Candidate>, retries_per_candidate: usize) -> FailoverState {
        if candidates.len() == 0 {
            FailoverState::Done { outcome: Outcome::Exhausted }
        } else {
            FailoverState::Attempting { index: 0, remaining_retries: retries_per_candidate }
        }
    }

    /// One transition. `None` means the event is not legal in this state
    /// (`Routing`, `Done`, or an attempt whose index is out of bounds) and
    /// the state stays as it is.
    pub open spec fn step_spec(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, event: Event) -> Option<FailoverState> {
        match state {
            FailoverState::Routing => None,
            FailoverState::Attempting { index, remaining_retries } => {
                if index >= candidates.len() {
                    None
                } else {
                    match event {
                        Event::UpstreamError => {
                            if remaining_retries > 0 {
                                Some(FailoverState::Attempting {
                                    index,
                                    remaining_retries: (remaining_retries - 1) as usize,
                                })
                            } else if index + 1 < candidates.len() {
                                Some(FailoverState::Attempting {
                                    index: (index + 1) as usize,
                                    remaining_retries: retries_per_candidate,
                                })
                            } else {
                                Some(FailoverState::Done { outcome: Outcome::Exhausted })
                            }
                        }
                        Event::FirstContent => Some(FailoverState::Committed {
                            backend: candidates[index as int].backend,
                        }),
                        Event::Completed => Some(FailoverState::Done {
                            outcome: Outcome::Completed { backend: candidates[index as int].backend },
                        }),
                    }
                }
            }
            FailoverState::Committed { backend } => match event {
                // Failover after commit is forbidden, so the error passes
                // through and the request ends.
                Event::UpstreamError => Some(FailoverState::Done {
                    outcome: Outcome::Errored { backend },
                }),
                Event::FirstContent => Some(state),
                Event::Completed => Some(FailoverState::Done {
                    outcome: Outcome::Completed { backend },
                }),
            },
            FailoverState::Done { outcome } => None,
        }
    }

    /// Run a sequence of events from `start`, skipping events the state
    /// does not allow.
    pub open spec fn run(candidates: Seq<Candidate>, retries_per_candidate: usize, start: FailoverState, events: Seq<Event>) -> FailoverState
        decreases events.len(),
    {
        if events.len() == 0 {
            start
        } else {
            let next = step_spec(candidates, retries_per_candidate, start, events[0]);
            let state = match next {
                Some(next) => next,
                None => start,
            };
            run(candidates, retries_per_candidate, state, events.skip(1))
        }
    }

    /// Attempts that failed before the current one in an `Attempting` state,
    /// so the current attempt is number `attempts_made + 1`. It is 0 for the
    /// other states, where it is not meaningful.
    pub open spec fn attempts_made(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState) -> int {
        match state {
            FailoverState::Attempting { index, remaining_retries } => index as int * (retries_per_candidate as int + 1)
                + (retries_per_candidate as int - remaining_retries as int),
            _ => 0,
        }
    }

    /// The most attempts any request can start: one try plus `retries`
    /// retries for each candidate.
    pub open spec fn attempt_limit(candidates: Seq<Candidate>, retries_per_candidate: usize) -> int {
        candidates.len() as int * (retries_per_candidate as int + 1)
    }

    /// True while the request is committed to `backend`, and after it ended
    /// with an outcome that names `backend`. `Exhausted` names no backend, so
    /// it does not count: a committed request cannot end that way.
    pub open spec fn served_by(state: FailoverState, backend: BackendId) -> bool {
        match state {
            FailoverState::Committed { backend: b } => b == backend,
            FailoverState::Done { outcome: Outcome::Completed { backend: b } } => b == backend,
            FailoverState::Done { outcome: Outcome::Errored { backend: b } } => b == backend,
            _ => false,
        }
    }

    /// How many attempts a sequence of events starts from `state`, not
    /// counting one already under way. Every step that lands in `Attempting`
    /// is one new upstream attempt.
    pub open spec fn attempts_started(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, events: Seq<Event>) -> int
        decreases events.len(),
    {
        if events.len() == 0 {
            0
        } else {
            let next = step_spec(candidates, retries_per_candidate, state, events[0]);
            let entered: int = match next {
                Some(FailoverState::Attempting { .. }) => 1,
                _ => 0,
            };
            let state = match next {
                Some(next) => next,
                None => state,
            };
            entered + attempts_started(candidates, retries_per_candidate, state, events.skip(1))
        }
    }

    /// Enter the first attempt. Total: an empty candidate list ends
    /// exhausted.
    pub fn start(candidates: &[Candidate], retries_per_candidate: usize) -> (state: FailoverState)
        ensures
            state == start_spec(candidates@, retries_per_candidate),
            wf(candidates@, retries_per_candidate, state),
    {
        if candidates.is_empty() {
            FailoverState::Done { outcome: Outcome::Exhausted }
        } else {
            FailoverState::Attempting { index: 0, remaining_retries: retries_per_candidate }
        }
    }

    /// Advance the machine by one event. Total: no preconditions, no panic.
    /// An event the state does not allow yields `None`.
    pub fn step(candidates: &[Candidate], retries_per_candidate: usize, state: &FailoverState, event: Event) -> (next: Option<FailoverState>)
        ensures
            next == step_spec(candidates@, retries_per_candidate, *state, event),
            matches!(next, Some(_)) ==> *state !is Routing && *state !is Done,
            *state !is Routing
                && *state !is Done
                && wf(candidates@, retries_per_candidate, *state) ==> matches!(next, Some(_)),
            matches!(next, Some(_)) ==> wf(candidates@, retries_per_candidate, *state) ==> wf(
                candidates@,
                retries_per_candidate,
                next.unwrap(),
            ),
    {
        match *state {
            FailoverState::Routing => None,
            FailoverState::Attempting { index, remaining_retries } => {
                if index >= candidates.len() {
                    None
                } else {
                    let backend = BackendId { index: candidates[index].backend.index };
                    match event {
                        Event::UpstreamError => {
                            if remaining_retries > 0 {
                                Some(FailoverState::Attempting {
                                    index,
                                    remaining_retries: remaining_retries - 1,
                                })
                            } else if index + 1 < candidates.len() {
                                Some(FailoverState::Attempting {
                                    index: index + 1,
                                    remaining_retries: retries_per_candidate,
                                })
                            } else {
                                Some(FailoverState::Done { outcome: Outcome::Exhausted })
                            }
                        }
                        Event::FirstContent => Some(FailoverState::Committed { backend }),
                        Event::Completed => Some(FailoverState::Done {
                            outcome: Outcome::Completed { backend },
                        }),
                    }
                }
            }
            FailoverState::Committed { backend } => match event {
                Event::UpstreamError => Some(FailoverState::Done { outcome: Outcome::Errored { backend } }),
                Event::FirstContent => Some(*state),
                Event::Completed => Some(FailoverState::Done { outcome: Outcome::Completed { backend } }),
            },
            FailoverState::Done { .. } => None,
        }
    }

    /// The smaller of two numbers.
    pub open spec fn min_usize(a: usize, b: usize) -> usize {
        if a < b { a } else { b }
    }

    /// Cap a configured retry count at `cap` so a typo cannot turn into an
    /// unbounded number of upstream attempts.
    pub fn clamp_retries(requested: usize, cap: usize) -> (retries: usize)
        ensures
            retries == min_usize(requested, cap),
            retries <= cap,
            requested <= cap ==> retries == requested,
    {
        if requested < cap { requested } else { cap }
    }

    /// Every event is legal in a well-formed, non-terminal state.
    pub proof fn lemma_step_total(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, event: Event)
        requires
            wf(candidates, retries_per_candidate, state),
            state !is Routing,
            state !is Done,
        ensures
            matches!(step_spec(candidates, retries_per_candidate, state, event), Some(_)),
    {
        match state {
            FailoverState::Attempting { index, remaining_retries } => {
                assert(index < candidates.len());
                assert(index + 1 <= candidates.len());
            }
            _ => {},
        }
    }

    /// A transition from a well-formed state lands in a well-formed state,
    /// so the attempt index stays in bounds of the candidate list.
    pub proof fn lemma_step_wf(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, event: Event, next: FailoverState)
        requires
            wf(candidates, retries_per_candidate, state),
            step_spec(candidates, retries_per_candidate, state, event) == Some(next),
        ensures
            wf(candidates, retries_per_candidate, next),
            next is Attempting ==> next->index < candidates.len(),
    {
    }

    /// Taking `i` elements and then skipping the first one gives the same
    /// sequence as skipping first and taking `i - 1`. Spelled out because
    /// the solver does not find it on its own.
    proof fn lemma_take_then_skip_is_skip_then_take(events: Seq<Event>, i: int)
        requires
            1 <= i <= events.len(),
        ensures
            events.take(i).skip(1) =~= events.skip(1).take(i - 1),
    {
        let lhs = events.take(i).skip(1);
        let rhs = events.skip(1).take(i - 1);
        assert(lhs.len() == i - 1 && rhs.len() == i - 1);
        assert forall|j: int| 0 <= j < i - 1 implies lhs[j] == rhs[j] by {
            assert(lhs[j] == events.take(i)[j + 1]);
            assert(rhs[j] == events.skip(1)[j]);
        };
    }

    /// One step of `run` for a non-empty event sequence: the first event
    /// either moves the state or is skipped.
    proof fn lemma_run_step(candidates: Seq<Candidate>, retries_per_candidate: usize, start: FailoverState, events: Seq<Event>)
        requires
            events.len() > 0,
        ensures
            run(candidates, retries_per_candidate, start, events) == run(
                candidates,
                retries_per_candidate,
                match step_spec(candidates, retries_per_candidate, start, events[0]) {
                    Some(next) => next,
                    None => start,
                },
                events.skip(1),
            ),
    {
        assert(events.skip(1).len() == events.len() - 1);
    }

    /// Every state reachable from a well-formed one is well-formed.
    pub proof fn lemma_run_wf(candidates: Seq<Candidate>, retries_per_candidate: usize, start: FailoverState, events: Seq<Event>)
        requires
            wf(candidates, retries_per_candidate, start),
        ensures
            forall|i: int| 0 <= i <= events.len() ==> #[trigger] wf(
                candidates,
                retries_per_candidate,
                run(candidates, retries_per_candidate, start, events.take(i)),
            ),
        decreases events.len(),
    {
        if events.len() == 0 {
            assert(events.take(0) =~= Seq::empty());
        } else {
            lemma_run_step(candidates, retries_per_candidate, start, events);
            let next = step_spec(candidates, retries_per_candidate, start, events[0]);
            let state = match next {
                Some(next) => {
                    lemma_step_wf(candidates, retries_per_candidate, start, events[0], next);
                    next
                }
                None => start,
            };
            assert(wf(candidates, retries_per_candidate, state));
            lemma_run_wf(candidates, retries_per_candidate, state, events.skip(1));
            assert forall|i: int| #![auto] 1 <= i <= events.len()
                implies wf(candidates, retries_per_candidate, run(candidates, retries_per_candidate, start, events.take(i))) by {
                let prefix = events.take(i);
                assert(prefix.len() == i);
                assert(prefix[0] == events[0]);
                lemma_run_step(candidates, retries_per_candidate, start, prefix);
                lemma_take_then_skip_is_skip_then_take(events, i);
            };
        }
    }

    /// One step cannot change a committed backend. It can only end the
    /// request, and the outcome then names that same backend.
    pub proof fn lemma_committed_stable_step(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, event: Event, next: FailoverState, backend: BackendId)
        requires
            served_by(state, backend),
            step_spec(candidates, retries_per_candidate, state, event) == Some(next),
        ensures
            served_by(next, backend),
    {
    }

    /// No event leaves `Done`. In particular an exhausted request stays
    /// exhausted.
    pub proof fn lemma_done_is_terminal(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, event: Event)
        requires
            state is Done,
        ensures
            step_spec(candidates, retries_per_candidate, state, event) =~= None,
    {
    }

    /// The invariant of ADR-0002 over a whole event sequence: once the
    /// request has committed to `backend`, after any number of further
    /// events it is still committed to that same backend, or it ended with an
    /// outcome that names it.
    pub proof fn lemma_committed_stable_run(candidates: Seq<Candidate>, retries_per_candidate: usize, start: FailoverState, events: Seq<Event>, backend: BackendId)
        requires
            served_by(start, backend),
        ensures
            forall|i: int| 0 <= i <= events.len() ==> #[trigger] served_by(
                run(candidates, retries_per_candidate, start, events.take(i)),
                backend,
            ),
        decreases events.len(),
    {
        if events.len() == 0 {
            assert(events.take(0) =~= Seq::empty());
        } else {
            lemma_run_step(candidates, retries_per_candidate, start, events);
            let next = step_spec(candidates, retries_per_candidate, start, events[0]);
            let state = match next {
                Some(next) => {
                    lemma_committed_stable_step(candidates, retries_per_candidate, start, events[0], next, backend);
                    next
                }
                None => start,
            };
            assert(served_by(state, backend));
            lemma_committed_stable_run(candidates, retries_per_candidate, state, events.skip(1), backend);
            assert forall|i: int| #![auto] 1 <= i <= events.len()
                implies served_by(run(candidates, retries_per_candidate, start, events.take(i)), backend) by {
                let prefix = events.take(i);
                assert(prefix.len() == i);
                assert(prefix[0] == events[0]);
                lemma_run_step(candidates, retries_per_candidate, start, prefix);
                lemma_take_then_skip_is_skip_then_take(events, i);
            };
        }
    }

    /// A request starts on the first candidate with its full retry budget, or
    /// ends exhausted when there is none. It never starts committed.
    pub proof fn lemma_start_enters_first_attempt(candidates: Seq<Candidate>, retries_per_candidate: usize)
        ensures
            candidates.len() > 0 ==> start_spec(candidates, retries_per_candidate) == (FailoverState::Attempting {
                index: 0,
                remaining_retries: retries_per_candidate,
            }),
            candidates.len() == 0 ==> start_spec(candidates, retries_per_candidate) == (FailoverState::Done {
                outcome: Outcome::Exhausted,
            }),
    {
    }

    /// Content and completion belong to the candidate being attempted: no
    /// other backend can be committed to or credited with the response.
    pub proof fn lemma_attempt_serves_its_own_candidate(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, event: Event, next: FailoverState)
        requires
            state is Attempting,
            event is FirstContent || event is Completed,
            step_spec(candidates, retries_per_candidate, state, event) == Some(next),
        ensures
            state->index < candidates.len(),
            served_by(next, candidates[state->index as int].backend),
            event is FirstContent ==> next is Committed,
            event is Completed ==> next is Done,
    {
    }

    /// Running all events is running the first `i` and then the rest.
    proof fn lemma_run_split(candidates: Seq<Candidate>, retries_per_candidate: usize, start: FailoverState, events: Seq<Event>, i: int)
        requires
            0 <= i <= events.len(),
        ensures
            run(candidates, retries_per_candidate, start, events) == run(
                candidates,
                retries_per_candidate,
                run(candidates, retries_per_candidate, start, events.take(i)),
                events.skip(i),
            ),
        decreases i,
    {
        if i == 0 {
            assert(events.skip(0) =~= events);
        } else {
            let state = match step_spec(candidates, retries_per_candidate, start, events[0]) {
                Some(next) => next,
                None => start,
            };
            let prefix = events.take(i);
            assert(prefix[0] == events[0]);
            lemma_run_step(candidates, retries_per_candidate, start, events);
            lemma_run_step(candidates, retries_per_candidate, start, prefix);
            lemma_take_then_skip_is_skip_then_take(events, i);
            lemma_run_split(candidates, retries_per_candidate, state, events.skip(1), i - 1);
            assert(events.skip(1).skip(i - 1) =~= events.skip(i));
        }
    }

    /// The invariant of ADR-0002 for a whole request. If the request is
    /// committed to `backend` after `i` events, then at every later point `j`
    /// it is still served by `backend`.
    pub proof fn lemma_request_keeps_its_backend(candidates: Seq<Candidate>, retries_per_candidate: usize, events: Seq<Event>, i: int, j: int, backend: BackendId)
        requires
            0 <= i <= j <= events.len(),
            run(candidates, retries_per_candidate, start_spec(candidates, retries_per_candidate), events.take(i))
                == (FailoverState::Committed { backend }),
        ensures
            served_by(
                run(candidates, retries_per_candidate, start_spec(candidates, retries_per_candidate), events.take(j)),
                backend,
            ),
    {
        let start = start_spec(candidates, retries_per_candidate);
        let committed = FailoverState::Committed { backend };
        let prefix = events.take(j);
        let rest = prefix.skip(i);
        assert(prefix.take(i) =~= events.take(i));
        lemma_run_split(candidates, retries_per_candidate, start, prefix, i);
        lemma_committed_stable_run(candidates, retries_per_candidate, committed, rest, backend);
        assert(rest.take(rest.len() as int) =~= rest);
        assert(served_by(run(candidates, retries_per_candidate, committed, rest.take(rest.len() as int)), backend));
    }

    /// A failed attempt either spends one retry of the same candidate or
    /// moves on to the next candidate. The retry counter only ever goes
    /// down and never wraps.
    pub proof fn lemma_retry_budget_decreases(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, next: FailoverState)
        requires
            wf(candidates, retries_per_candidate, state),
            // True for every `Vec`; a spec-level `Seq` has no such bound and
            // the next index would not fit a `usize`.
            candidates.len() <= usize::MAX as int,
            state is Attempting,
            step_spec(candidates, retries_per_candidate, state, Event::UpstreamError) == Some(next),
        ensures
            next !is Routing && next !is Committed,
            next is Done ==> next->outcome is Exhausted,
            next is Attempting ==> state->remaining_retries as int > 0
                && next->index == state->index
                && next->remaining_retries as int == state->remaining_retries as int - 1
                || next->index as int == state->index as int + 1
                && next->remaining_retries as int == retries_per_candidate as int,
    {
        let index = state->index as int;
        let remaining = state->remaining_retries as int;
        let n = candidates.len() as int;
        let retries = retries_per_candidate as int;
        assert(index < n);
        assert(0 <= remaining <= retries);
        let next_index = index + 1;
        assert(next_index <= n);
        let step = step_spec(candidates, retries_per_candidate, state, Event::UpstreamError);
        assert(step == if remaining > 0 {
            Some(FailoverState::Attempting { index: state->index, remaining_retries: (remaining - 1) as usize })
        } else if next_index < n {
            Some(FailoverState::Attempting { index: next_index as usize, remaining_retries: retries as usize })
        } else {
            Some(FailoverState::Done { outcome: Outcome::Exhausted })
        });
        assert(step == Some(next));
        assert(state->index as int + 1 == next_index);
        if remaining > 0 {
            assert(0 <= remaining - 1 <= retries);
            assert(((remaining - 1) as usize) as int == remaining - 1);
            assert(next == FailoverState::Attempting { index: state->index, remaining_retries: (remaining - 1) as usize });
            assert(next->remaining_retries as int == remaining - 1);
        } else if next_index < n {
            assert(next_index <= n && n <= usize::MAX as int && (next_index as usize) as int == next_index);
            assert(retries_per_candidate as int == retries);
            assert(next == FailoverState::Attempting { index: next_index as usize, remaining_retries: retries_per_candidate });
            assert(next->index as int == next_index);
            assert(next->remaining_retries as int == retries);
        } else {
            assert(next == FailoverState::Done { outcome: Outcome::Exhausted });
        }
    }

    /// No well-formed attempt can reach the attempt limit.
    pub proof fn lemma_attempts_within_limit(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState)
        requires
            wf(candidates, retries_per_candidate, state),
            state is Attempting,
        ensures
            attempts_made(candidates, retries_per_candidate, state) < attempt_limit(candidates, retries_per_candidate),
    {
        use vstd::arithmetic::mul::{lemma_mul_basics, lemma_mul_inequality, lemma_mul_is_distributive_add_other_way};
        let index = state->index as int;
        let per_candidate = retries_per_candidate as int + 1;
        let spent = retries_per_candidate as int - state->remaining_retries as int;
        let n = candidates.len() as int;
        assert(index < n);
        assert(0 <= spent <= per_candidate - 1);
        assert(attempts_made(candidates, retries_per_candidate, state) == index * per_candidate + spent);
        assert(attempt_limit(candidates, retries_per_candidate) == n * per_candidate);
        lemma_mul_is_distributive_add_other_way(per_candidate, index, 1);
        lemma_mul_basics(per_candidate);
        lemma_mul_inequality(index + 1, n, per_candidate);
        assert((index + 1) * per_candidate <= n * per_candidate);
        assert(index * per_candidate + spent <= index * per_candidate + per_candidate - 1);
        assert(index * per_candidate + spent < (index + 1) * per_candidate);
    }

    /// Each failed attempt starts a new attempt, so the count of attempts
    /// made grows and stays below candidates times (retries plus one).
    pub proof fn lemma_attempts_bounded(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, next: FailoverState)
        requires
            wf(candidates, retries_per_candidate, state),
            candidates.len() <= usize::MAX as int,
            state is Attempting,
            step_spec(candidates, retries_per_candidate, state, Event::UpstreamError) == Some(next),
        ensures
            next is Attempting ==> attempts_made(candidates, retries_per_candidate, state) < attempts_made(
                candidates,
                retries_per_candidate,
                next,
            ) < attempt_limit(candidates, retries_per_candidate),
    {
        use vstd::arithmetic::mul::{lemma_mul_basics, lemma_mul_is_distributive_add_other_way};
        let index = state->index as int;
        let per_candidate = retries_per_candidate as int + 1;
        let spent = retries_per_candidate as int - state->remaining_retries as int;
        let n = candidates.len() as int;
        assert(index < n);
        assert(index + 1 <= n);
        assert(attempts_made(candidates, retries_per_candidate, state) == index * per_candidate + spent);
        if next is Attempting {
            lemma_attempts_within_limit(candidates, retries_per_candidate, next);
            lemma_retry_budget_decreases(candidates, retries_per_candidate, state, next);
            if state->remaining_retries > 0 {
                assert(next->index as int == index);
                assert(next->remaining_retries as int == state->remaining_retries as int - 1);
                assert(attempts_made(candidates, retries_per_candidate, next) == index * per_candidate + spent + 1);
            } else {
                assert(spent == per_candidate - 1);
                assert(next->index as int == index + 1);
                assert(next->remaining_retries as int == retries_per_candidate as int);
                assert(attempts_made(candidates, retries_per_candidate, next) == (index + 1) * per_candidate);
                lemma_mul_is_distributive_add_other_way(per_candidate, index, 1);
                lemma_mul_basics(per_candidate);
                assert((index + 1) * per_candidate == index * per_candidate + per_candidate);
            };
        }
    }

    /// From any well-formed state, the attempts still to be started fit in
    /// what is left of the limit, whatever events arrive.
    proof fn lemma_attempts_started_bounded(candidates: Seq<Candidate>, retries_per_candidate: usize, state: FailoverState, events: Seq<Event>)
        requires
            wf(candidates, retries_per_candidate, state),
            candidates.len() <= usize::MAX as int,
        ensures
            state is Attempting ==> attempts_made(candidates, retries_per_candidate, state) + 1 + attempts_started(
                candidates,
                retries_per_candidate,
                state,
                events,
            ) <= attempt_limit(candidates, retries_per_candidate),
            state !is Attempting ==> attempts_started(candidates, retries_per_candidate, state, events) == 0,
        decreases events.len(),
    {
        if state is Attempting {
            lemma_attempts_within_limit(candidates, retries_per_candidate, state);
        }
        if events.len() > 0 {
            let event = events[0];
            match step_spec(candidates, retries_per_candidate, state, event) {
                Some(next) => {
                    lemma_step_wf(candidates, retries_per_candidate, state, event, next);
                    lemma_attempts_started_bounded(candidates, retries_per_candidate, next, events.skip(1));
                    if next is Attempting {
                        assert(state is Attempting && event is UpstreamError);
                        lemma_attempts_bounded(candidates, retries_per_candidate, state, next);
                    }
                }
                None => {
                    lemma_attempts_started_bounded(candidates, retries_per_candidate, state, events.skip(1));
                }
            }
        }
    }

    /// The bound for a whole request: whatever events arrive, the first
    /// attempt plus every later one is at most candidates times (retries
    /// plus one).
    pub proof fn lemma_request_attempts_bounded(candidates: Seq<Candidate>, retries_per_candidate: usize, events: Seq<Event>)
        requires
            candidates.len() <= usize::MAX as int,
        ensures
            ({
                let start = start_spec(candidates, retries_per_candidate);
                let first: int = if start is Attempting { 1 } else { 0 };
                first + attempts_started(candidates, retries_per_candidate, start, events) <= attempt_limit(
                    candidates,
                    retries_per_candidate,
                )
            }),
    {
        let start = start_spec(candidates, retries_per_candidate);
        lemma_attempts_started_bounded(candidates, retries_per_candidate, start, events);
        if start is Attempting {
            assert(attempts_made(candidates, retries_per_candidate, start) == 0) by {
                vstd::arithmetic::mul::lemma_mul_basics(retries_per_candidate as int + 1);
            };
        } else {
            assert(candidates.len() == 0);
            vstd::arithmetic::mul::lemma_mul_basics(retries_per_candidate as int + 1);
        }
    }

    /// Clamping the retry count can only shrink the attempt limit.
    pub proof fn lemma_clamp_retries_shrinks_limit(candidates: Seq<Candidate>, requested: usize, cap: usize)
        ensures
            attempt_limit(candidates, min_usize(requested, cap)) <= attempt_limit(candidates, cap),
    {
        let clamped = min_usize(requested, cap) as int;
        let n = candidates.len() as int;
        assert(clamped <= cap as int);
        vstd::arithmetic::mul::lemma_mul_inequality(clamped + 1, cap as int + 1, n);
        assert(attempt_limit(candidates, min_usize(requested, cap)) == n * (clamped + 1));
        assert(attempt_limit(candidates, cap) == n * (cap as int + 1));
    }

} // verus! (mod failover)

} // verus!

#[cfg(test)]
mod tests {
    use super::failover::{BackendId, Event, FailoverState, Outcome};

    fn candidates(n: usize) -> Vec<super::failover::Candidate> {
        (0..n)
            .map(|i| super::failover::Candidate {
                backend: BackendId { index: i },
                reason: format!("candidate {i}"),
            })
            .collect()
    }

    #[test]
    fn no_candidates_is_exhausted() {
        assert_eq!(
            super::failover::start(&candidates(0), 1),
            FailoverState::Done {
                outcome: Outcome::Exhausted
            }
        );
    }

    #[test]
    fn errors_spend_retries_then_move_on_then_exhaust() {
        let cands = candidates(2);
        let step = |s: &FailoverState, e: Event| {
            super::failover::step(&cands, 1, s, e).expect("event should be legal")
        };
        let s = super::failover::start(&cands, 1);
        assert_eq!(
            s,
            FailoverState::Attempting {
                index: 0,
                remaining_retries: 1
            }
        );
        let s = step(&s, Event::UpstreamError);
        assert_eq!(
            s,
            FailoverState::Attempting {
                index: 0,
                remaining_retries: 0
            }
        );
        let s = step(&s, Event::UpstreamError);
        assert_eq!(
            s,
            FailoverState::Attempting {
                index: 1,
                remaining_retries: 1
            }
        );
        let s = step(&s, Event::UpstreamError);
        let s = step(&s, Event::UpstreamError);
        assert_eq!(
            s,
            FailoverState::Done {
                outcome: Outcome::Exhausted
            }
        );
        assert_eq!(
            super::failover::step(&cands, 1, &s, Event::UpstreamError),
            None
        );
    }

    #[test]
    fn first_content_commits_and_errors_pass_through() {
        let cands = candidates(2);
        let step = |s: &FailoverState, e: Event| {
            super::failover::step(&cands, 1, s, e).expect("event should be legal")
        };
        let s = super::failover::start(&cands, 1);
        let s = step(&s, Event::UpstreamError);
        let s = step(&s, Event::UpstreamError);
        assert_eq!(
            s,
            FailoverState::Attempting {
                index: 1,
                remaining_retries: 1
            }
        );
        let s = step(&s, Event::FirstContent);
        assert_eq!(
            s,
            FailoverState::Committed {
                backend: BackendId { index: 1 }
            }
        );
        let s = step(&s, Event::FirstContent);
        assert_eq!(
            s,
            FailoverState::Committed {
                backend: BackendId { index: 1 }
            }
        );
        let s = step(&s, Event::UpstreamError);
        assert_eq!(
            s,
            FailoverState::Done {
                outcome: Outcome::Errored {
                    backend: BackendId { index: 1 }
                }
            }
        );
    }

    #[test]
    fn routing_accepts_no_event_and_completion_commits_nothing() {
        let cands = candidates(2);
        assert_eq!(
            super::failover::step(&cands, 1, &FailoverState::Routing, Event::FirstContent),
            None
        );
        let s = super::failover::start(&cands, 1);
        let s =
            super::failover::step(&cands, 1, &s, Event::Completed).expect("event should be legal");
        assert_eq!(
            s,
            FailoverState::Done {
                outcome: Outcome::Completed {
                    backend: BackendId { index: 0 }
                }
            }
        );
    }

    #[test]
    fn commit_reports_the_backend_not_the_candidate_position() {
        // A router may put a later backend first, so the two differ.
        let cands: Vec<_> = [2, 0]
            .into_iter()
            .map(|index| super::failover::Candidate {
                backend: BackendId { index },
                reason: format!("backend {index}"),
            })
            .collect();
        let s = super::failover::start(&cands, 0);
        assert_eq!(
            super::failover::step(&cands, 0, &s, Event::FirstContent),
            Some(FailoverState::Committed {
                backend: BackendId { index: 2 }
            })
        );
        let s = super::failover::step(&cands, 0, &s, Event::UpstreamError)
            .expect("event should be legal");
        assert_eq!(
            super::failover::step(&cands, 0, &s, Event::Completed),
            Some(FailoverState::Done {
                outcome: Outcome::Completed {
                    backend: BackendId { index: 0 }
                }
            })
        );
    }

    #[test]
    fn clamp_retries_caps_the_request() {
        assert_eq!(super::failover::clamp_retries(0, 3), 0);
        assert_eq!(super::failover::clamp_retries(2, 3), 2);
        assert_eq!(super::failover::clamp_retries(3, 3), 3);
        assert_eq!(super::failover::clamp_retries(9, 3), 3);
    }
}
