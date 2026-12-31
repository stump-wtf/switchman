// Routing state: in-flight counts and circuit breakers
//
// The one piece of shared mutable state a proxied request touches: a count
// of reservations in flight and a circuit breaker, per backend, behind one
// `std::sync::Mutex`. Taking the snapshot, finding the eligible backends,
// running the router, applying the session pin and reserving the first
// candidate happen inside that one critical section, with no `.await`, so
// two requests that arrive together cannot both choose the same idle
// backend and miss another. The rules themselves are the pure functions of
// `switchman-core` (`routing`, `guards`, `session::apply_pin`); this file
// only locks around them and owns the reservation's lifetime.
//
// A reservation is a guard. Its `Drop` lowers the count and, unless the
// attempt reported a result, tells the breaker the attempt was cancelled.
// Completion, an error and a client disconnect all end in that drop.
//
// @joestump 12/29/2026 - Added for issue #23: the shared state, the atomic
//   routing step, the breaker reads before each attempt, and the
//   reservation guard.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use switchman_core::{
    failover::{BackendId, Candidate, Event, FailoverState, Outcome},
    guards::{
        self,
        breaker::{Breaker as CoreBreaker, Settings as BreakerSettings},
    },
    routing::{
        BackendSnapshot, BreakerState, RejectionReason, RequestView, least_in_flight,
        static_priority,
    },
    session::{self, PinOutcome},
};

use crate::config::{Backend, Breaker, Routing, Session};
use crate::session::{Key, Pin, enforce_limit, expire};

/// Retries are capped per candidate so a typo cannot turn into an
/// unbounded number of attempts on one backend.
const RETRY_CAP: usize = 8;

/// The state every proxied request shares. Cheap to clone through an
/// `Arc`; the backends and the settings never change after startup.
pub struct Shared {
    /// The configured backends, in configuration order. A `BackendId` is an
    /// index into this list.
    pub backends: Vec<Backend>,
    retries: usize,
    breaker: BreakerSettings,
    spill_in_flight: usize,
    /// The request headers that can name a session, tried in order. The
    /// first one a request carries with a usable value names its session.
    // Governing: SPEC-0001 REQ "Session Pinning"
    pub session_headers: Vec<String>,
    /// How long a pin lives after its last use, in millis.
    // Governing: SPEC-0001 REQ "Session Pinning"
    ttl_millis: u64,
    /// Most pins the table holds before the least recently used is dropped.
    // Governing: SPEC-0001 REQ "Session Pinning"
    max_entries: usize,
    /// What the core's `least_in_flight` and `static_priority` are asked
    /// for, by the configured name.
    router: Router,
    inner: Mutex<Inner>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Router {
    StaticPriority,
    LeastInFlight,
}

struct Inner {
    /// Reservations held, one count per backend.
    in_flight: Vec<u64>,
    /// One breaker per backend.
    breakers: Vec<CoreBreaker>,
    /// The session pin table, keyed by (model, session header value).
    // Governing: SPEC-0001 REQ "Session Pinning"
    pins: HashMap<Key, Pin>,
    /// A monotonic counter that orders pins by recency for the drop.
    next_order: u64,
}

impl Shared {
    /// The state for a configuration. Every count starts at zero and every
    /// breaker closed.
    pub fn new(
        backends: Vec<Backend>,
        routing: &Routing,
        breaker: &Breaker,
        session: &Session,
    ) -> Self {
        let router = if routing.router == "least-in-flight" {
            Router::LeastInFlight
        } else {
            Router::StaticPriority
        };
        Self {
            backends,
            retries: switchman_core::failover::clamp_retries(
                routing.retries_per_candidate as usize,
                RETRY_CAP,
            ),
            breaker: BreakerSettings {
                failures: breaker.failures.max(1),
                open_millis: breaker.open_seconds.saturating_mul(1000),
            },
            spill_in_flight: session.spill_in_flight as usize,
            session_headers: session.headers.clone(),
            ttl_millis: session.ttl_seconds.saturating_mul(1000),
            max_entries: session.max_entries,
            router,
            inner: Mutex::new(Inner {
                in_flight: Vec::new(),
                breakers: Vec::new(),
                pins: HashMap::new(),
                next_order: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic in another request's critical section must not take the
        // proxy down with it: the section holds no invariant a panic could
        // half-apply that the next lock cannot carry on from.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sized(inner: &mut Inner, len: usize) {
        if inner.in_flight.len() != len {
            inner.in_flight = vec![0; len];
            inner.breakers = vec![
                CoreBreaker::Closed {
                    failures: 0,
                    next_trial: 1
                };
                len
            ];
        }
    }

    /// The snapshot, one entry per backend, in configuration order.
    fn snapshot(inner: &Inner, backends: &[Backend], now: u64) -> Vec<BackendSnapshot> {
        backends
            .iter()
            .enumerate()
            .map(|(index, backend)| BackendSnapshot {
                name: backend.name.clone(),
                models: backend.models.iter().map(|m| m.name.clone()).collect(),
                // No health probe exists yet; every configured backend is
                // taken as available and its breaker says the rest.
                available: true,
                in_flight: usize::try_from(inner.in_flight[index]).unwrap_or(usize::MAX),
                breaker: match inner.breakers[index] {
                    CoreBreaker::Closed { .. } => BreakerState::Closed,
                    CoreBreaker::HalfOpen { .. } => BreakerState::HalfOpen,
                    CoreBreaker::Open { until, .. } if now >= until => BreakerState::HalfOpen,
                    CoreBreaker::Open { .. } => BreakerState::Open,
                },
            })
            .collect()
    }

    /// The one atomic step: snapshot, eligibility, router, session pin and
    /// the reservation of the first candidate, under the lock and without
    /// an `.await`. A candidate whose breaker is open when its attempt is
    /// due is skipped here too, because the machine is stepped with
    /// `Skipped` until one admits an attempt or the list is used up.
    // Governing: SPEC-0001 REQ "In-Flight Accounting", REQ "Attempt-Scoped Guards", REQ "Eligible Backends"
    pub fn route(self: &Arc<Self>, view: &RequestView, now: u64) -> Routed {
        let mut inner = self.lock();
        Self::sized(&mut inner, self.backends.len());
        let snapshot = Self::snapshot(&inner, &self.backends, now);
        let (candidates, rejected) = match self.router {
            Router::StaticPriority => {
                let out = static_priority(view, &snapshot);
                let (_, rejected) = switchman_core::routing::eligible(view, &snapshot);
                (out, rejected)
            }
            Router::LeastInFlight => {
                let out = least_in_flight(view, &snapshot);
                let (_, rejected) = switchman_core::routing::eligible(view, &snapshot);
                (out, rejected)
            }
        };
        // Governing: SPEC-0001 REQ "Session Pinning"
        //
        // @joestump-agent 12/30/2026 - The pin table lives here, inside the
        //   one critical section. A session that names one of the configured
        //   headers is pinned to the backend that last served it: the table
        //   is expired and bounded, the pin is looked up, and the router's
        //   list is reordered to prefer it. A request without a session key
        //   stands on the router's list.
        expire(&mut inner.pins, now, self.ttl_millis);
        enforce_limit(&mut inner.pins, self.max_entries);
        let pinned = view
            .session_key
            .as_ref()
            .and_then(|key| {
                inner
                    .pins
                    .get(&(view.model.clone(), key.clone()))
                    .map(|pin| BackendId { index: pin.backend })
            });
        let (candidates, pin) =
            session::apply_pin(candidates, pinned, &snapshot, self.spill_in_flight);
        let rejections = rejected
            .into_iter()
            .map(|r| (snapshot[r.backend.index].name.clone(), r.reason))
            .collect();
        let mut machine = Machine::new(candidates, self.retries);
        let mut skipped = Vec::new();
        let mut reservation = None;
        while let FailoverState::Attempting { .. } = machine.state {
            let index = machine.backend_index().unwrap_or(0);
            let admitted = guards::breaker::admit(&inner.breakers[index], now);
            let Some((breaker, trial)) = admitted else {
                machine.step(Event::Skipped);
                skipped.push((self.backends[index].name.clone(), "circuit_open"));
                continue;
            };
            inner.breakers[index] = breaker;
            guards::inflight::reserve(&mut inner.in_flight, index);
            reservation = Some(Reservation {
                shared: Arc::clone(self),
                index,
                trial,
                settled: false,
                released: false,
            });
            break;
        }
        Routed {
            machine,
            reservation,
            rejections,
            skipped,
            pin,
        }
    }

    /// Reads the breaker of the candidate the machine has moved to and
    /// moves the reservation onto it, in one critical section, so the count
    /// of the old backend drops and the one of the new rises before the new
    /// backend is contacted. The attempt that just ended has already
    /// reported its result. A candidate whose breaker opened meanwhile is
    /// skipped, with the reason recorded.
    // Governing: SPEC-0001 REQ "In-Flight Accounting", REQ "Attempt-Scoped Guards"
    pub fn admit_current(
        self: &Arc<Self>,
        machine: &mut Machine,
        reservation: &mut Option<Reservation>,
        skipped: &mut Vec<(String, &'static str)>,
        now: u64,
    ) {
        let mut inner = self.lock();
        if let Some(mut old) = reservation.take() {
            old.release_count(&mut inner);
        }
        while let FailoverState::Attempting { .. } = machine.state {
            let Some(index) = machine.backend_index() else {
                break;
            };
            let Some((breaker, trial)) = guards::breaker::admit(&inner.breakers[index], now) else {
                machine.step(Event::Skipped);
                skipped.push((self.backends[index].name.clone(), "circuit_open"));
                continue;
            };
            inner.breakers[index] = breaker;
            guards::inflight::reserve(&mut inner.in_flight, index);
            *reservation = Some(Reservation {
                shared: Arc::clone(self),
                index,
                trial,
                settled: false,
                released: false,
            });
            break;
        }
    }

    /// Reports the result of the attempt a reservation holds: a failure
    /// counts towards the breaker, a success closes it, and the count is
    /// left alone until the request ends.
    // Governing: SPEC-0001 REQ "Attempt-Scoped Guards"
    pub fn report(&self, reservation: &mut Reservation, result: AttemptResult) {
        let now = now_millis();
        let mut inner = self.lock();
        reservation.settle(&mut inner, result, now, self.breaker);
    }

    /// Records or refreshes the pin of a session to the backend that served
    /// it, inside the one critical section. The order counter is bumped so
    /// the least-recently-used drop is deterministic even when two pins
    /// share a last-use millisecond.
    // Governing: SPEC-0001 REQ "Session Pinning"
    //
    // @joestump-agent 12/30/2026 - Added for issue #25.
    pub fn record_pin(&self, key: Key, backend: usize, now: u64) {
        let mut inner = self.lock();
        expire(&mut inner.pins, now, self.ttl_millis);
        inner.next_order = inner.next_order.saturating_add(1);
        let order = inner.next_order;
        inner.pins.insert(
            key,
            Pin {
                backend,
                last_used: now,
                order,
            },
        );
        enforce_limit(&mut inner.pins, self.max_entries);
    }

    /// The reservations held per backend, for a test that checks every
    /// request has let go of its backend.
    #[cfg(test)]
    pub fn in_flight(&self) -> Vec<u64> {
        self.lock().in_flight.clone()
    }
}

/// How an attempt ended, for the breaker. A request that committed counts
/// as a success whatever happens to its stream afterwards: the backend
/// answered. One that failed before commit counts as a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptResult {
    Succeeded,
    Failed,
}

/// A reservation on one backend. Dropping it lowers the backend's count
/// and, if no result was reported, tells the breaker the attempt was
/// cancelled, which is neither a success nor a failure.
pub struct Reservation {
    shared: Arc<Shared>,
    index: usize,
    trial: u64,
    settled: bool,
    /// False once the count was let go by hand, as when the reservation
    /// moves to another backend under the lock. `Drop` then has nothing
    /// left to do but go.
    released: bool,
}

impl Reservation {
    /// Lets the count go under a lock the caller holds. The reservation
    /// must not be used for anything but dropping afterwards.
    fn release_count(&mut self, inner: &mut Inner) {
        guards::inflight::release(&mut inner.in_flight, self.index);
        self.released = true;
    }

    fn settle(
        &mut self,
        inner: &mut Inner,
        result: AttemptResult,
        now: u64,
        settings: BreakerSettings,
    ) {
        inner.breakers[self.index] = match result {
            AttemptResult::Failed => {
                guards::breaker::on_failure(&inner.breakers[self.index], settings, now, self.trial)
            }
            AttemptResult::Succeeded => {
                guards::breaker::on_success(&inner.breakers[self.index], now, self.trial)
            }
        };
        self.settled = true;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Released by hand under a lock this drop must not take again.
        if self.released {
            return;
        }
        let mut inner = self.shared.lock();
        if !self.settled {
            let breaker = &mut inner.breakers[self.index];
            *breaker = guards::breaker::on_cancel(breaker, self.trial);
        }
        guards::inflight::release(&mut inner.in_flight, self.index);
    }
}

/// What `Shared::route` hands a request: its machine, the reservation on
/// the first candidate (none when the list was used up by skips) and what
/// routing left out, for the trace and the terminal error.
pub struct Routed {
    pub machine: Machine,
    pub reservation: Option<Reservation>,
    /// Backends the router never saw, with the reason.
    pub rejections: Vec<(String, RejectionReason)>,
    /// Candidates skipped after routing, with the reason.
    pub skipped: Vec<(String, &'static str)>,
    /// What the session pin did.
    pub pin: PinOutcome,
}

/// One request's failover machine: its candidate list, the retry budget
/// and the state. Every transition goes through `step`, the core's pure
/// function; the shell derives what to do from the state it lands in.
// Governing: ADR-0002, SPEC-0001 REQ "Routing States"
pub struct Machine {
    pub candidates: Vec<Candidate>,
    retries: usize,
    pub state: FailoverState,
}

impl Machine {
    fn new(candidates: Vec<Candidate>, retries: usize) -> Self {
        let state = switchman_core::failover::start(&candidates, retries);
        Self {
            candidates,
            retries,
            state,
        }
    }

    /// Reports an event. `None` when the state does not allow it, and then
    /// the state is unchanged.
    pub fn step(&mut self, event: Event) -> Option<FailoverState> {
        let next =
            switchman_core::failover::step(&self.candidates, self.retries, &self.state, event);
        if let Some(next) = next {
            self.state = next;
        }
        next
    }

    /// The index into the configured backends of the candidate being
    /// attempted, or committed to.
    pub fn backend_index(&self) -> Option<usize> {
        match self.state {
            FailoverState::Attempting { index, .. } => {
                self.candidates.get(index).map(|c| c.backend.index)
            }
            FailoverState::Committed { backend } => Some(backend.index),
            FailoverState::Done {
                outcome: Outcome::Completed { backend } | Outcome::Errored { backend },
            } => Some(backend.index),
            FailoverState::Routing | FailoverState::Done { .. } => None,
        }
    }

    /// The candidate names in order, for a log line.
    pub fn candidate_names<'a>(&self, backends: &'a [Backend]) -> Vec<&'a str> {
        self.candidates
            .iter()
            .map(|c| backends[c.backend.index].name.as_str())
            .collect()
    }
}

/// Milliseconds since the epoch, the clock the breaker reads. Taken inside
/// the critical section; it is not an `.await`.
pub fn now_millis() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}
