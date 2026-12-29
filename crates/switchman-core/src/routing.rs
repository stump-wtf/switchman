//! Routing: what a router may see of a request, which backends may serve it,
//! and the built-in routers.
//!
//! ADR-0005: a router is a pure, synchronous function of a request view and
//! a snapshot of the backends. It returns an ordered candidate list and never
//! decides to fail over, retry or commit; that belongs to `failover`.
//!
//! Both routers first leave out every backend that does not serve the
//! request's model or whose circuit breaker is open. `static_priority` keeps
//! configuration order. `least_in_flight` orders by in-flight count and
//! resolves ties in configuration order. Each result has the same length as
//! the eligible set, holds eligible backends only and names no backend twice,
//! so it is a permutation of that set.
//!
//! @joestump 12/28/2026 - Added with the request view, eligibility and the
//!   two built-in routers. Nothing here holds message text: `RequestView`
//!   carries counts and a token estimate, so it is safe to log.
use vstd::prelude::*;

verus! {

use crate::failover::{BackendId, Candidate};

/// What routing may know about a chat request. It never holds message text.
///
/// @joestump 12/28/2026 - Added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestView {
    /// The model as the client named it.
    pub model: String,
    /// Whether the client asked for a stream.
    pub stream: bool,
    /// How many messages the request holds.
    pub message_count: usize,
    /// How many tool definitions the request holds. They run on the client,
    /// so they never make a backend ineligible.
    pub tool_count: usize,
    /// The key of the session the request belongs to, when it names one.
    pub session_key: Option<String>,
    /// The shell's estimate of the prompt size, in tokens.
    pub estimated_prompt_tokens: usize,
}

/// The state of a backend's circuit breaker as the shell last saw it.
///
/// @joestump 12/28/2026 - Added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakerState {
    /// Attempts pass.
    Closed,
    /// One trial attempt may pass.
    HalfOpen,
    /// No attempt passes.
    Open,
}

/// What a router may know about one configured backend. It holds no secret
/// and no URL, and its position in the list is the configuration order.
///
/// @joestump 12/28/2026 - Added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendSnapshot {
    /// The backend's configured name.
    pub name: String,
    /// The models the backend serves, as clients name them.
    pub models: Vec<String>,
    /// False when the snapshot reports the backend unavailable.
    pub available: bool,
    /// Requests the backend has in flight.
    pub in_flight: usize,
    /// The circuit breaker.
    pub breaker: BreakerState,
}

/// Why a backend was left out. The string form is stable so that the trace
/// and the error body agree.
///
/// @joestump 12/28/2026 - Added. `Affinity`, `Policy` and `MissingTool`
///   are named by SPEC-0001; nothing produces them yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectionReason {
    /// The backend does not serve the request's model.
    NotServed,
    /// Another backend holds the task or context the request names.
    Affinity,
    /// Policy does not permit the backend.
    Policy,
    /// The snapshot reports the backend unavailable.
    Unavailable,
    /// The backend is known to lack the tool an MCP tool call names.
    MissingTool,
    /// The backend's context is shorter than the request's token estimate.
    ContextLength,
    /// The circuit breaker is open.
    BreakerOpen,
}

impl RejectionReason {
    /// The stable string form of the reason.
    pub fn as_str(self) -> &'static str {
        match self {
            RejectionReason::NotServed => "not_served",
            RejectionReason::Affinity => "affinity",
            RejectionReason::Policy => "policy",
            RejectionReason::Unavailable => "unavailable",
            RejectionReason::MissingTool => "missing_tool",
            RejectionReason::ContextLength => "context_length",
            RejectionReason::BreakerOpen => "breaker_open",
        }
    }
}

/// A backend left out of routing, with the reason.
///
/// @joestump 12/28/2026 - Added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub backend: crate::failover::BackendId,
    pub reason: RejectionReason,
}

/// True when `model` is among a backend's `models`, by the client's name.
///
/// @joestump 12/28/2026 - Added.
pub open spec fn serves_spec(models: Seq<String>, model: Seq<char>) -> bool {
    exists|j: int| 0 <= j < models.len() && #[trigger] models[j]@ == model
}

/// The executable twin of `serves_spec`. Its body is trusted: `Vec<String>`
/// has no specification Verus can unfold, so this one line links the two.
///
/// @joestump 12/28/2026 - Added.
#[verifier::external_body]
pub fn serves(models: &[String], model: &String) -> (found: bool)
    ensures
        found == serves_spec(models@, model@),
{
    models.contains(model)
}

/// The reason a backend is left out, or `None` when it is eligible. A
/// backend is eligible when it serves the request's model, is available and
/// its breaker is not open. A half-open breaker passes a trial attempt, so
/// it stays eligible.
///
/// @joestump 12/28/2026 - Added.
pub open spec fn rejection_reason(model: Seq<char>, backend: BackendSnapshot) -> Option<RejectionReason> {
    if !serves_spec(backend.models@, model) {
        Some(RejectionReason::NotServed)
    } else if !backend.available {
        Some(RejectionReason::Unavailable)
    } else if backend.breaker == BreakerState::Open {
        Some(RejectionReason::BreakerOpen)
    } else {
        None
    }
}

/// True when the backend may serve the request.
pub open spec fn is_eligible(model: Seq<char>, backend: BackendSnapshot) -> bool {
    rejection_reason(model, backend) == None
}

/// The eligible backends among the first `upto`, as indices in
/// configuration order.
pub open spec fn eligible_indices_spec(model: Seq<char>, backends: Seq<BackendSnapshot>, upto: int) -> Seq<int>
    decreases upto,
{
    if upto <= 0 {
        Seq::empty()
    } else {
        let before = eligible_indices_spec(model, backends, upto - 1);
        if is_eligible(model, backends[upto - 1]) {
            before.push(upto - 1)
        } else {
            before
        }
    }
}

/// The backends left out among the first `upto`, each with its reason.
///
/// @joestump 12/28/2026 - Added.
pub open spec fn rejections_spec(model: Seq<char>, backends: Seq<BackendSnapshot>, upto: int) -> Seq<Rejection>
    decreases upto,
{
    if upto <= 0 {
        Seq::empty()
    } else {
        let before = rejections_spec(model, backends, upto - 1);
        let reason = rejection_reason(model, backends[upto - 1]);
        if is_eligible(model, backends[upto - 1]) {
            before
        } else {
            before.push(Rejection {
                backend: BackendId { index: (upto - 1) as usize },
                reason: reason.unwrap(),
            })
        }
    }
}

/// Facts about `eligible_indices_spec` that the routers rely on: it holds
/// eligible indices only, in strictly ascending order, and never more than
/// `upto` of them.
///
/// @joestump 12/28/2026 - Added.
pub proof fn lemma_eligible_indices(model: Seq<char>, backends: Seq<BackendSnapshot>, upto: int)
    requires
        0 <= upto,
        upto <= backends.len(),
    ensures
        eligible_indices_spec(model, backends, upto).len() <= upto,
        forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] eligible_indices_spec(model, backends, upto)[k] < upto,
        forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] is_eligible(model, backends[eligible_indices_spec(model, backends, upto)[k]]),
        forall|a: int, b: int| 0 <= a < b < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] eligible_indices_spec(model, backends, upto)[a] < #[trigger] eligible_indices_spec(model, backends, upto)[b],
    decreases upto,
{
    reveal_with_fuel(eligible_indices_spec, 2);
    if upto <= 0 {
    } else {
        lemma_eligible_indices(model, backends, upto - 1);
        assert(eligible_indices_spec(model, backends, upto)
            == if is_eligible(model, backends[upto - 1]) {
                eligible_indices_spec(model, backends, upto - 1).push(upto - 1)
            } else {
                eligible_indices_spec(model, backends, upto - 1)
            });
        // One branch at a time, with the sequence written out in full: a
        // bound name or a conditional would hide the pushed sequence from
        // the index axioms.
        if is_eligible(model, backends[upto - 1]) {
            assert(eligible_indices_spec(model, backends, upto) == eligible_indices_spec(model, backends, upto - 1).push(upto - 1));
            assert(eligible_indices_spec(model, backends, upto).len() == eligible_indices_spec(model, backends, upto - 1).len() + 1);
            assert(eligible_indices_spec(model, backends, upto)[eligible_indices_spec(model, backends, upto - 1).len() as int] == upto - 1);
            assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] eligible_indices_spec(model, backends, upto)[k] < upto) by {
                assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto - 1).len() ==> #[trigger] eligible_indices_spec(model, backends, upto - 1)[k] < upto - 1);
            };
            assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] is_eligible(
                model,
                backends[eligible_indices_spec(model, backends, upto)[k]],
            )) by {
                assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto - 1).len() ==> #[trigger] is_eligible(model, backends[eligible_indices_spec(model, backends, upto - 1)[k]]));
            };
            assert(forall|a: int, b: int| 0 <= a < b < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] eligible_indices_spec(model, backends, upto)[a] < #[trigger] eligible_indices_spec(model, backends, upto)[b]) by {
                assert(eligible_indices_spec(model, backends, upto - 1).len() <= upto - 1);
                assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto - 1).len() ==> #[trigger] eligible_indices_spec(model, backends, upto - 1)[k] < upto - 1);
                assert(forall|a: int, b: int| 0 <= a < b < eligible_indices_spec(model, backends, upto - 1).len() ==> #[trigger] eligible_indices_spec(model, backends, upto - 1)[a] < #[trigger] eligible_indices_spec(model, backends, upto - 1)[b]);
            };
        } else {
            assert(eligible_indices_spec(model, backends, upto) == eligible_indices_spec(model, backends, upto - 1));
            assert(eligible_indices_spec(model, backends, upto).len() == eligible_indices_spec(model, backends, upto - 1).len());
            assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] eligible_indices_spec(model, backends, upto)[k] < upto) by {
                assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto - 1).len() ==> #[trigger] eligible_indices_spec(model, backends, upto - 1)[k] < upto - 1);
            };
            assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] is_eligible(
                model,
                backends[eligible_indices_spec(model, backends, upto)[k]],
            )) by {
                assert(forall|k: int| 0 <= k < eligible_indices_spec(model, backends, upto - 1).len() ==> #[trigger] is_eligible(model, backends[eligible_indices_spec(model, backends, upto - 1)[k]]));
            };
            assert(forall|a: int, b: int| 0 <= a < b < eligible_indices_spec(model, backends, upto).len() ==> #[trigger] eligible_indices_spec(model, backends, upto)[a] < #[trigger] eligible_indices_spec(model, backends, upto)[b]) by {
                assert(forall|a: int, b: int| 0 <= a < b < eligible_indices_spec(model, backends, upto - 1).len() ==> #[trigger] eligible_indices_spec(model, backends, upto - 1)[a] < #[trigger] eligible_indices_spec(model, backends, upto - 1)[b]);
            };
        }
    }
}

/// Leave out every backend that does not serve the request's model or may
/// not take an attempt. Returns the eligible backends as indices in
/// configuration order, and each backend left out with its reason. Total:
/// an empty backend list yields two empty lists.
// The loop indexes by position because its invariant speaks of positions.
#[allow(clippy::needless_range_loop)]
pub fn eligible(view: &RequestView, backends: &[BackendSnapshot]) -> (lists: (Vec<usize>, Vec<Rejection>))
    ensures
        lists.0@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int),
        lists.1@ == rejections_spec(view.model@, backends@, backends.len() as int),
{
    let mut eligible: Vec<usize> = Vec::new();
    let mut rejected: Vec<Rejection> = Vec::new();
    for i in 0..backends.len()
        invariant
            eligible@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, i as int),
            rejected@ == rejections_spec(view.model@, backends@, i as int),
    {
        let backend = &backends[i];
        let serves = serves(&backend.models, &view.model);
        let open = match backend.breaker {
            BreakerState::Open => true,
            BreakerState::Closed | BreakerState::HalfOpen => false,
        };
        let reason = if !serves {
            Some(RejectionReason::NotServed)
        } else if !backend.available {
            Some(RejectionReason::Unavailable)
        } else if open {
            Some(RejectionReason::BreakerOpen)
        } else {
            None
        };
        let ghost reason_opt = reason;
        if let Some(reason) = reason {
            let rejection = Rejection { backend: BackendId { index: i }, reason };
            let ghost before = rejected@;
            rejected.push(rejection);
            assert(rejected@ == rejections_spec(view.model@, backends@, (i + 1) as int)) by {
                assert(backend.models@ == backends@[i as int].models@);
                assert(backend.available == backends@[i as int].available);
                assert(backend.breaker == backends@[i as int].breaker);
                assert(serves_spec(backends@[i as int].models@, view.model@) == serves);
                assert(reason_opt
                    == if !serves {
                        Some(RejectionReason::NotServed)
                    } else if !backend.available {
                        Some(RejectionReason::Unavailable)
                    } else if open {
                        Some(RejectionReason::BreakerOpen)
                    } else {
                        None
                    });
                assert(reason_opt == Some(reason));
                assert(rejection_reason(view.model@, backends@[i as int]) == Some(reason));
                assert(is_eligible(view.model@, backends@[i as int]) == false);
                assert(rejected@ == before.push(rejection));
            };
        } else {
            let ghost before = eligible@;
            eligible.push(i);
            assert(eligible@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, (i + 1) as int)) by {
                assert(backend.models@ == backends@[i as int].models@);
                assert(backend.available == backends@[i as int].available);
                assert(backend.breaker == backends@[i as int].breaker);
                assert(serves_spec(backends@[i as int].models@, view.model@) == serves);
                assert(reason_opt
                    == if !serves {
                        Some(RejectionReason::NotServed)
                    } else if !backend.available {
                        Some(RejectionReason::Unavailable)
                    } else if open {
                        Some(RejectionReason::BreakerOpen)
                    } else {
                        None
                    });
                assert(reason_opt == None);
                assert(rejection_reason(view.model@, backends@[i as int]) == None);
                assert(is_eligible(view.model@, backends@[i as int]));
                assert(eligible@ == before.push(i));
                assert(eligible@.map(|_k, j: usize| j as int) == before.map(|_k, j: usize| j as int).push(i as int)) by {
                    before.lemma_push_map_commute(|j: usize| j as int, i);
                }
            };
        }
    }
    (eligible, rejected)
}

/// True when `a` comes before `b` for least-in-flight: fewer requests in
/// flight, or as many and earlier in configuration order.
pub open spec fn before(backends: Seq<BackendSnapshot>, a: usize, b: usize) -> bool {
    let x = backends[a as int].in_flight;
    let y = backends[b as int].in_flight;
    x < y || (x == y && a < b)
}

/// True when `a` does not come before `b`. A function, so that it can be a
/// trigger where `before` is negated.
pub open spec fn not_before(backends: Seq<BackendSnapshot>, a: usize, b: usize) -> bool {
    !before(backends, a, b)
}

/// `before` is transitive, and nothing comes before itself.
pub proof fn lemma_before_transitive(backends: Seq<BackendSnapshot>, a: usize, b: usize, c: usize)
    requires
        a < backends.len(),
        b < backends.len(),
        c < backends.len(),
        before(backends, a, b),
        before(backends, b, c),
    ensures
        before(backends, a, c),
        !before(backends, a, a),
{
    assert(backends[a as int].in_flight <= backends[b as int].in_flight);
    assert(backends[b as int].in_flight <= backends[c as int].in_flight);
}

/// A list sorted by `before` puts every earlier element before every later
/// one, not only its neighbour.
pub proof fn lemma_sorted_pairwise(backends: Seq<BackendSnapshot>, s: Seq<usize>, a: int, b: int)
    requires
        forall|k: int| 0 <= k < s.len() ==> #[trigger] s[k] < backends.len(),
        forall|k: int| 0 <= k && k + 1 < s.len() ==> #[trigger] before(backends, s[k], s[k + 1]),
        0 <= a < b < s.len(),
    ensures
        s[a] < backends.len(),
        s[b] < backends.len(),
        before(backends, s[a], s[b]),
    decreases b - a,
{
    if b == a + 1 {
        assert(before(backends, s[a], s[a + 1]));
    } else {
        assert(s[a] < backends.len());
        assert(s[b - 1] < backends.len());
        assert(s[b] < backends.len());
        lemma_sorted_pairwise(backends, s, a, b - 1);
        lemma_sorted_pairwise(backends, s, b - 1, b);
        lemma_before_transitive(backends, s[a], s[b - 1], s[b]);
    }
}

/// A list sorted by `before` puts every earlier element before every later
/// one, so it names no backend twice.
pub proof fn lemma_sorted_pairwise_all(backends: Seq<BackendSnapshot>, s: Seq<usize>)
    requires
        forall|k: int| 0 <= k < s.len() ==> #[trigger] s[k] < backends.len(),
        forall|k: int| 0 <= k && k + 1 < s.len() ==> #[trigger] before(backends, s[k], s[k + 1]),
    ensures
        forall|a: int, b: int| 0 <= a < b < s.len() ==> #[trigger] before(backends, s[a], s[b]),
        forall|a: int, b: int| 0 <= a < b < s.len() ==> s[a] != s[b],
{
    assert_forall_by(|a: int, b: int| {
        requires(0 <= a < b < s.len());
        ensures(before(backends, s[a], s[b]));
        if a + 1 < b {
            lemma_sorted_pairwise(backends, s, a, b);
        } else {
            assert(a + 1 == b);
            assert(before(backends, s[a], s[a + 1]));
            assert(before(backends, s[a], s[b]));
        }
    });
    assert_forall_by(|a: int, b: int| {
        requires(0 <= a < b < s.len());
        ensures(s[a] != s[b]);
        if a + 1 < b {
            lemma_sorted_pairwise(backends, s, a, b);
        }
        if s[a] == s[b] {
            // The same backend would come before itself, which `before`
            // never allows.
            lemma_before_transitive(backends, s[a], s[b], s[b]);
            assert(false);
        }
    });
}

/// The static priority router: the eligible backends in configuration order,
/// each naming the rule that selected it. The result is the eligible set
/// itself, so it is a permutation of it by construction.
// The loops index by position because their invariants speak of positions.
#[allow(clippy::needless_range_loop)]
pub fn static_priority(view: &RequestView, backends: &[BackendSnapshot]) -> (out: Vec<Candidate>)
    ensures
        out@.map(|_k, c: Candidate| c.backend.index as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int),
        out@.len() == eligible_indices_spec(view.model@, backends@, backends.len() as int).len(),
        forall|k: int|
            0 <= k < out@.len() ==> #[trigger] out@[k].backend.index < backends.len()
                && #[trigger] is_eligible(view.model@, backends@[out@[k].backend.index as int]),
        forall|a: int, b: int| 0 <= a < b < out@.len() ==> #[trigger] out@[a].backend.index < #[trigger] out@[b].backend.index,
{
    let (ok, _rejected) = eligible(view, backends);
    proof {
        assert(ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
    }
    let mut out: Vec<Candidate> = Vec::new();
    for k in 0..ok.len()
        invariant
            out@.len() == k as int,
            ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int),
            forall|j: int| 0 <= j < out@.len() ==> #[trigger] out@[j].backend.index as int == ok@[j] as int,
    {
        let candidate = Candidate {
            backend: BackendId { index: ok[k] },
            reason: "static priority: configuration order".to_string(),
        };
        out.push(candidate);
        assert(out@.len() == (k + 1) as int);
        assert(out@[k as int].backend.index as int == ok@[k as int] as int);
    }
    proof {
        lemma_eligible_indices(view.model@, backends@, backends.len() as int);
        // The two mapped lists agree element by element, so they are equal.
        assert(out@.map(|_k, c: Candidate| c.backend.index as int) =~= ok@.map(|_k, i: usize| i as int)) by {
            assert(out@.map(|_k, c: Candidate| c.backend.index as int) == Seq::new(out@.len(), |i: int| out@[i].backend.index as int));
            assert(ok@.map(|_k, i: usize| i as int) == Seq::new(ok@.len(), |i: int| ok@[i] as int));
            assert_forall_by(|j: int| {
                requires(0 <= j < out@.len());
                ensures(
                    #[trigger] out@[j].backend.index as int == ok@[j] as int
                        && out@.map(|_k, c: Candidate| c.backend.index as int)[j]
                            == ok@.map(|_k, i: usize| i as int)[j],
                );
                assert(Seq::new(out@.len(), |i: int| out@[i].backend.index as int)[j] == out@[j].backend.index as int);
                assert(Seq::new(ok@.len(), |i: int| ok@[i] as int)[j] == ok@[j] as int);
            });
        };
        vstd::seq::lemma_seq_ext_equal(out@.map(|_k, c: Candidate| c.backend.index as int), ok@.map(|_k, i: usize| i as int));
        assert(out@.map(|_k, c: Candidate| c.backend.index as int) == ok@.map(|_k, i: usize| i as int));
        assert(out@.len() == ok@.len());
        assert_forall_by(|k: int| {
            requires(0 <= k < out@.len());
            ensures(out@[k].backend.index < backends.len() && is_eligible(view.model@, backends@[out@[k].backend.index as int]));
            assert(out@[k].backend.index as int == ok@[k] as int);
            assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[k] == ok@[k] as int) by {
                assert(ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
                assert(Seq::new(ok@.len(), |i: int| ok@[i] as int)[k] == ok@[k] as int);
            };
            assert((out@[k].backend.index as int) < backends.len() as int);
        });
        assert_forall_by(|a: int, b: int| {
            requires(0 <= a < b < out@.len());
            ensures(out@[a].backend.index < out@[b].backend.index);
            assert(out@[a].backend.index as int == ok@[a] as int);
            assert(out@[b].backend.index as int == ok@[b] as int);
            assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[a] == ok@[a] as int) by {
                assert(ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
                assert(Seq::new(ok@.len(), |i: int| ok@[i] as int)[a] == ok@[a] as int);
            };
            assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[b] == ok@[b] as int) by {
                assert(ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
                assert(Seq::new(ok@.len(), |i: int| ok@[i] as int)[b] == ok@[b] as int);
            };
        });
    }
    out
}

/// `before` is a strict total order on distinct backends: one of two
/// different backends comes before the other.
pub proof fn lemma_before_total(backends: Seq<BackendSnapshot>, a: usize, b: usize)
    requires
        a < backends.len(),
        b < backends.len(),
        a != b,
    ensures
        before(backends, a, b) || before(backends, b, a),
{
    if backends[a as int].in_flight == backends[b as int].in_flight {
        assert(a < b || b < a);
    }
}

/// An inserted element: `s` is `previous` with `i` at `p`. Says where every
/// element of `s` comes from.
pub proof fn lemma_inserted(previous: Seq<usize>, p: int, i: usize, s: Seq<usize>)
    requires
        0 <= p <= previous.len(),
        s == previous.take(p).push(i).add(previous.skip(p)),
    ensures
        s.len() == previous.len() + 1,
        s[p] == i,
        forall|q: int| 0 <= q < p ==> #[trigger] s[q] == previous[q],
        forall|q: int| p < q < s.len() ==> #[trigger] s[q] == previous[q - 1],
{
    vstd::seq_lib::lemma_seq_take_len(previous, p);
    vstd::seq_lib::lemma_seq_skip_len(previous, p);
    assert_forall_by(|q: int| {
        requires(0 <= q < p);
        ensures(s[q] == previous[q]);
        vstd::seq_lib::lemma_seq_take_index(previous, p, q);
    });
    assert_forall_by(|q: int| {
        requires(p < q < s.len());
        ensures(s[q] == previous[q - 1]);
        vstd::seq_lib::lemma_seq_skip_index(previous, p, q - 1);
    });
}

/// The least-in-flight router: eligible backends in ascending order of
/// in-flight count, ties in configuration order. Each reason cites the count.
///
/// The result is a permutation of the eligible set, stated as three facts:
/// it has one entry per eligible backend, every entry is eligible, and no
/// backend appears twice. The last follows from the order, because `before`
/// is irreflexive.
// The loops index by position because their invariants speak of positions.
#[allow(clippy::needless_range_loop)]
pub fn least_in_flight(view: &RequestView, backends: &[BackendSnapshot]) -> (out: Vec<Candidate>)
    ensures
        out@.len() == eligible_indices_spec(view.model@, backends@, backends.len() as int).len(),
        forall|k: int| 0 <= k < out@.len() ==> #[trigger] out@[k].backend.index < backends.len() && #[trigger] is_eligible(view.model@, backends@[out@[k].backend.index as int]),
        forall|k: int| 0 <= k && k + 1 < out@.len() ==> #[trigger] before(
            backends@,
            out@[k].backend.index,
            out@[k + 1].backend.index,
        ),
        forall|a: int, b: int| 0 <= a < b < out@.len() ==> #[trigger] out@[a].backend.index != #[trigger] out@[b].backend.index,
        forall|a: int, b: int| 0 <= a < b < out@.len() ==> #[trigger] before(
            backends@,
            out@[a].backend.index,
            out@[b].backend.index,
        ),
{
    let (ok, _rejected) = eligible(view, backends);
    proof {
        lemma_eligible_indices(view.model@, backends@, backends.len() as int);
        assert(ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
        assert(ok@.len() == eligible_indices_spec(view.model@, backends@, backends.len() as int).len());
        assert(ok@.len() == eligible_indices_spec(view.model@, backends@, backends.len() as int).len());
        assert(forall|q: int| 0 <= q < ok@.len() ==> #[trigger] ok@[q] < backends.len()) by {
            assert_forall_by(|q: int| {
                requires(0 <= q < ok@.len());
                ensures(ok@[q] < backends.len());
                assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[q] == ok@[q] as int) by {
                    assert(ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
                    assert(ok@.map(|_k, i: usize| i as int) == Seq::new(ok@.len(), |r: int| ok@[r] as int));
                    assert(Seq::new(ok@.len(), |r: int| ok@[r] as int)[q] == ok@[q] as int);
                }
            });
        }
    }
    let mut sorted: Vec<usize> = Vec::new();
    for i in 0..ok.len()
        invariant
            sorted@.len() == i as int,
            ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int),
            forall|q: int| 0 <= q < ok@.len() ==> #[trigger] ok@[q] < backends.len(),
            forall|q: int| 0 <= q < sorted@.len() ==> #[trigger] sorted@[q] < ok@.len(),
            forall|q: int| 0 <= q < sorted@.len() ==> sorted@[q] < i,
            forall|q: int| 0 <= q < sorted@.len() ==> #[trigger] ok@[sorted@[q] as int] < backends.len(),
            forall|q: int| 0 <= q && q + 1 < sorted@.len() ==> #[trigger] before(
                backends@,
                ok@[sorted@[q] as int],
                ok@[sorted@[q + 1] as int],
            ),
    {
        // Find the first position whose element `i` comes before.
        assert(ok@[i as int] < backends.len());
        let target = ok[i];
        assert(target == ok@[i as int]);
        let mut p: usize = 0;
        let mut found = false;
        while p < sorted.len() && !found
            invariant
                p <= sorted.len(),
                sorted@.len() == i as int,
                target == ok@[i as int],
                i < ok@.len(),
                ok@[i as int] < backends.len(),
                forall|q: int| 0 <= q < sorted@.len() ==> #[trigger] sorted@[q] < ok@.len(),
                forall|q: int| 0 <= q < sorted@.len() ==> #[trigger] ok@[sorted@[q] as int] < backends.len(),
                !found
                    || (p < sorted.len() && before(
                        backends@,
                        ok@[i as int],
                        ok@[sorted@[p as int] as int],
                    )),
                forall|q: int| 0 <= q < p ==> #[trigger] not_before(
                    backends@,
                    ok@[i as int],
                    ok@[sorted@[q] as int],
                ),
            decreases (if found { 0int } else { sorted@.len() - p }),
        {
            assert(sorted@[p as int] < ok@.len());
            assert(target < backends.len());
            let other = ok[sorted[p]];
            let comes_before = backends[target].in_flight < backends[other].in_flight
                || (backends[target].in_flight == backends[other].in_flight && target < other);
            if comes_before {
                assert(before(backends@, ok@[i as int], ok@[sorted@[p as int] as int]));
                found = true;
            } else {
                assert(not_before(backends@, ok@[i as int], ok@[sorted@[p as int] as int]));
                p += 1;
            }
        }
        // What the search learned: every skipped element comes before `i`,
        // and `i` comes before the first one it did not skip.
        assert(forall|q: int| 0 <= q < p ==> #[trigger] not_before(backends@, ok@[i as int], ok@[sorted@[q] as int]));
        assert(found ==> before(backends@, ok@[i as int], ok@[sorted@[p as int] as int]));
        if p < sorted.len() {
            assert(found);
            assert(before(backends@, ok@[i as int], ok@[sorted@[p as int] as int]));
        }
        let ghost previous = sorted@;
        let mut tail = sorted.split_off(p);
        let ghost tail_view = tail@;
        sorted.push(i);
        sorted.append(&mut tail);
        assert(sorted@ == previous.take(p as int).push(i).add(previous.skip(p as int))) by {
            assert(tail_view == previous.skip(p as int));
        }
        // Values: every element is at most `i`, and in range.
        assert(sorted@.len() == (i + 1) as int);
        assert(forall|q: int| 0 <= q < sorted@.len() ==> sorted@[q] < i + 1) by {
            lemma_inserted(previous, p as int, i, sorted@);
            assert(forall|q: int| 0 <= q < previous.len() ==> #[trigger] previous[q] < i);
        }
        assert(forall|q: int| 0 <= q < sorted@.len() ==> #[trigger] ok@[sorted@[q] as int] < backends.len()) by {
            lemma_inserted(previous, p as int, i, sorted@);
            assert(forall|q: int| 0 <= q < previous.len() ==> #[trigger] ok@[previous[q] as int] < backends.len());
            assert(ok@[i as int] < backends.len());
        }
        // The order of the old list, read through `previous`.
        proof {
        lemma_inserted(previous, p as int, i, sorted@);
        assert(previous.len() == sorted@.len() - 1);
        assert(forall|r: int| 0 <= r && r + 1 < previous.len() ==> #[trigger] before(
            backends@,
            ok@[previous[r] as int],
            ok@[previous[r + 1] as int],
        ));
        assert(forall|q: int| 0 <= q && q + 1 < p ==> #[trigger] before(
            backends@,
            ok@[previous[q] as int],
            ok@[previous[q + 1] as int],
        ));
        assert(forall|q: int| p < q && q + 1 < sorted@.len() ==> #[trigger] before(
            backends@,
            ok@[previous[q - 1] as int],
            ok@[previous[q] as int],
        )) by {
            assert_forall_by(|q: int| {
                requires(p < q && q + 1 < sorted@.len() && #[trigger] previous[q] == sorted@[q + 1]);
                ensures(before(
                    backends@,
                    ok@[previous[q - 1] as int],
                    ok@[previous[q] as int],
                ));
                assert(q - 1 >= 0);
                assert((q - 1) + 1 < previous.len());
                assert(previous[(q - 1) + 1] == previous[q]);
                assert(before(
                    backends@,
                    ok@[previous[q - 1] as int],
                    ok@[previous[(q - 1) + 1] as int],
                ));
            });
        }
        }
        // The order still holds across the inserted element.
        assert(forall|q: int| 0 <= q && q + 1 < sorted@.len() ==> #[trigger] before(
            backends@,
            ok@[sorted@[q] as int],
            ok@[sorted@[q + 1] as int],
        )) by {
            lemma_inserted(previous, p as int, i, sorted@);
            // Neighbours that both come from the old list keep their order.
            assert(forall|q: int| 0 <= q && q + 1 < p ==> #[trigger] sorted@[q] == previous[q]);
            assert(forall|q: int| 0 <= q && q + 1 < p ==> #[trigger] sorted@[q + 1] == previous[q + 1]);
            assert(forall|q: int| p < q && q + 1 < sorted@.len() ==> #[trigger] sorted@[q] == previous[q - 1]);
            assert(forall|q: int| p < q && q + 1 < sorted@.len() ==> #[trigger] sorted@[q + 1] == previous[q]);
            assert(forall|q: int| 0 <= q && q + 1 < p ==> #[trigger] before(
                backends@,
                ok@[previous[q] as int],
                ok@[previous[q + 1] as int],
            ));
            assert(forall|q: int| p < q && q + 1 < sorted@.len() ==> #[trigger] before(
                backends@,
                ok@[previous[q - 1] as int],
                ok@[previous[q] as int],
            ));
            if 0 < p && p < sorted@.len() {
                // The last skipped element comes before `i`.
                assert(ok@[previous[(p - 1) as int] as int] < backends.len());
                assert(ok@[previous[(p - 1) as int] as int] != ok@[i as int]) by {
                    assert(previous[(p - 1) as int] < i);
                    assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[previous[(p - 1) as int] as int] == ok@[previous[(p - 1) as int] as int]) by {
                        assert(ok@.map(|_k, j: usize| j as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
                        assert(ok@.map(|_k, j: usize| j as int) == Seq::new(ok@.len(), |r: int| ok@[r] as int));
                        assert(Seq::new(ok@.len(), |r: int| ok@[r] as int)[previous[(p - 1) as int] as int] == ok@[previous[(p - 1) as int] as int]);
                    }
                    assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[i as int] == ok@[i as int]) by {
                        assert(ok@.map(|_k, j: usize| j as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
                        assert(ok@.map(|_k, j: usize| j as int) == Seq::new(ok@.len(), |r: int| ok@[r] as int));
                        assert(Seq::new(ok@.len(), |r: int| ok@[r] as int)[i as int] == ok@[i as int]);
                    }
                    lemma_eligible_indices(view.model@, backends@, backends.len() as int);
                }
                assert(not_before(backends@, ok@[i as int], ok@[previous[(p - 1) as int] as int]));
                lemma_before_total(backends@, ok@[i as int], ok@[previous[(p - 1) as int] as int]);
                assert(before(backends@, ok@[previous[(p - 1) as int] as int], ok@[i as int]));
            }
            if p + 1 < sorted@.len() {
                // The first element not skipped: `i` comes before it.
                assert(found);
                assert(before(backends@, ok@[i as int], ok@[previous[p as int] as int]));
            }
        }
    }
    proof {
        lemma_eligible_indices(view.model@, backends@, backends.len() as int);
        assert(sorted@.len() == ok@.len());
    }
    let mut out: Vec<Candidate> = Vec::new();
    for k in 0..sorted.len()
        invariant
            out@.len() == k as int,
            sorted@.len() == ok@.len(),
            ok@.map(|_k, i: usize| i as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int),
            forall|j: int| 0 <= j < out@.len() ==> out@[j].backend.index == ok@[sorted@[j] as int],
            forall|j: int| 0 <= j < out@.len() ==> #[trigger] is_eligible(
                view.model@,
                backends@[eligible_indices_spec(view.model@, backends@, backends.len() as int)[sorted@[j] as int]],
            ),
            forall|q: int| 0 <= q < sorted@.len() ==> sorted@[q] < ok@.len(),
            forall|q: int| 0 <= q < sorted@.len() ==> #[trigger] ok@[sorted@[q] as int] < backends.len(),
            forall|q: int| 0 <= q && q + 1 < sorted@.len() ==> #[trigger] before(
                backends@,
                ok@[sorted@[q] as int],
                ok@[sorted@[q + 1] as int],
            ),
    {
        let index = ok[sorted[k]];
        proof {
            lemma_eligible_indices(view.model@, backends@, backends.len() as int);
        }
        assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[sorted@[k as int] as int] == ok@[sorted@[k as int] as int]) by {
            assert(ok@.map(|_k, j: usize| j as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
            assert(ok@.map(|_k, j: usize| j as int) == Seq::new(ok@.len(), |r: int| ok@[r] as int));
            assert(Seq::new(ok@.len(), |r: int| ok@[r] as int)[sorted@[k as int] as int] == ok@[sorted@[k as int] as int]);
        }
        assert(is_eligible(
            view.model@,
            backends@[eligible_indices_spec(view.model@, backends@, backends.len() as int)[sorted@[k as int] as int]],
        ));
        let count = backends[index].in_flight;
        out.push(Candidate {
            backend: BackendId { index },
            reason: format!("least-in-flight: {count} in flight"),
        });
        assert(out@[k as int].backend.index == ok@[sorted@[k as int] as int]);
    }
    assert(forall|k: int| 0 <= k && k + 1 < out@.len() ==> #[trigger] before(
        backends@,
        out@[k].backend.index,
        out@[k + 1].backend.index,
    )) by {
    assert(out@.len() == sorted@.len());
        assert_forall_by(|k: int| {
            requires(
                0 <= k
                    && k + 1 < out@.len()
                    && #[trigger] out@[k].backend.index == out@[k].backend.index
            );
            ensures(out@[k].backend.index == ok@[sorted@[k] as int]);
        });
        assert_forall_by(|k: int| {
            requires(
                0 <= k
                    && k + 1 < out@.len()
                    && #[trigger] out@[k].backend.index == out@[k].backend.index
            );
            ensures(out@[k + 1].backend.index == ok@[sorted@[k + 1] as int]);
        });
    }
    proof {
        let ghost idx = out@.map(|_k, c: Candidate| c.backend.index);
        assert(idx == Seq::new(out@.len(), |k: int| out@[k].backend.index)) by {
            assert(idx.len() == out@.len());
        }
        // Every index is in range, and neighbours keep their order.
        assert(forall|k: int| 0 <= k < out@.len() ==> #[trigger] idx[k] < backends.len()) by {
            assert(forall|k: int| 0 <= k < out@.len() ==> out@[k].backend.index == ok@[sorted@[k] as int]);
            assert(forall|k: int| 0 <= k < sorted@.len() ==> #[trigger] ok@[sorted@[k] as int] < backends.len());
            assert_forall_by(|k: int| {
                requires(0 <= k < out@.len());
                ensures(idx[k] < backends.len());
                assert(idx[k] == out@[k].backend.index);
                assert(out@[k].backend.index == ok@[sorted@[k] as int]);
            });
        }
        assert(forall|k: int| 0 <= k && k + 1 < out@.len() ==> #[trigger] before(
            backends@,
            idx[k],
            idx[k + 1],
        )) by {
            assert(forall|k: int| 0 <= k && k + 1 < out@.len() ==> #[trigger] before(
                backends@,
                out@[k].backend.index,
                out@[k + 1].backend.index,
            ));
            assert_forall_by(|k: int| {
                requires(0 <= k && k + 1 < out@.len() && #[trigger] idx[k + 1] == out@[k + 1].backend.index);
                ensures(before(backends@, idx[k], idx[k + 1]));
                assert(idx[k] == out@[k].backend.index);
                assert(idx[k + 1] == out@[k + 1].backend.index);
            });
        }
        lemma_sorted_pairwise_all(backends@, idx);
        assert(forall|a: int, b: int| 0 <= a < b < out@.len() ==> #[trigger] idx[a] != #[trigger] idx[b]);
        assert(forall|a: int, b: int| 0 <= a < b < out@.len() ==> #[trigger] before(
            backends@,
            idx[a],
            idx[b],
        ));
        assert(forall|a: int, b: int| 0 <= a < b < out@.len() ==> #[trigger] out@[a].backend.index != #[trigger] out@[b].backend.index) by {
            assert_forall_by(|a: int, b: int| {
                requires(0 <= a < b < out@.len());
                ensures(out@[a].backend.index != out@[b].backend.index);
                assert(idx[a] == out@[a].backend.index);
                assert(idx[b] == out@[b].backend.index);
            });
        }
        assert(forall|a: int, b: int| 0 <= a < b < out@.len() ==> #[trigger] before(
            backends@,
            out@[a].backend.index,
            out@[b].backend.index,
        )) by {
            assert_forall_by(|a: int, b: int| {
                requires(0 <= a < b < out@.len());
                ensures(before(
                    backends@,
                    out@[a].backend.index,
                    out@[b].backend.index,
                ));
                assert(idx[a] == out@[a].backend.index);
                assert(idx[b] == out@[b].backend.index);
            });
        }
        // Every entry is an eligible backend in range.
        lemma_eligible_indices(view.model@, backends@, backends.len() as int);
        assert(forall|j: int| 0 <= j < out@.len() ==> #[trigger] ok@[sorted@[j] as int] < backends.len());
        assert(forall|j: int| 0 <= j < out@.len() ==> #[trigger] is_eligible(
                view.model@,
                backends@[eligible_indices_spec(view.model@, backends@, backends.len() as int)[sorted@[j] as int]],
            ));
            assert_forall_by(|k: int| {
                requires(0 <= k < out@.len());
                ensures(out@[k].backend.index < backends.len()
                    && is_eligible(view.model@, backends@[out@[k].backend.index as int]));
                assert(out@[k].backend.index == ok@[sorted@[k] as int]);
                assert(eligible_indices_spec(view.model@, backends@, backends.len() as int)[sorted@[k] as int] == ok@[sorted@[k] as int]) by {
                    assert(ok@.map(|_k, j: usize| j as int) == eligible_indices_spec(view.model@, backends@, backends.len() as int));
                    assert(ok@.map(|_k, j: usize| j as int) == Seq::new(ok@.len(), |r: int| ok@[r] as int));
                    assert(Seq::new(ok@.len(), |r: int| ok@[r] as int)[sorted@[k] as int] == ok@[sorted@[k] as int]);
                }
                assert(out@[k].backend.index == eligible_indices_spec(view.model@, backends@, backends.len() as int)[sorted@[k] as int]);
                assert(is_eligible(
                    view.model@,
                    backends@[out@[k].backend.index as int],
                ));
            });
    }
    out
}
}

/// Tests for the two routers and eligibility. They drive only the exec
/// functions.
///
/// @joestump 12/28/2026 - Added.
#[cfg(test)]
mod tests {
    use super::{
        BackendSnapshot, BreakerState, Candidate, Rejection, RejectionReason, RequestView,
        eligible, least_in_flight, static_priority,
    };
    use crate::failover::BackendId;

    fn backend(
        name: &str,
        models: &[&str],
        in_flight: usize,
        breaker: BreakerState,
    ) -> BackendSnapshot {
        BackendSnapshot {
            name: name.to_string(),
            models: models.iter().map(|m| m.to_string()).collect(),
            available: true,
            in_flight,
            breaker,
        }
    }

    fn view(model: &str) -> RequestView {
        RequestView {
            model: model.to_string(),
            stream: false,
            message_count: 3,
            tool_count: 1,
            session_key: Some("s1".to_string()),
            estimated_prompt_tokens: 120,
        }
    }

    fn indices(out: &[Candidate]) -> Vec<usize> {
        out.iter().map(|c| c.backend.index).collect()
    }

    #[test]
    fn no_backend_serves_the_model() {
        let backends = vec![backend("a", &["qwen"], 0, BreakerState::Closed)];
        let (ok, rejected) = eligible(&view("gpt"), &backends);
        assert_eq!(ok, vec![]);
        assert_eq!(
            rejected,
            vec![Rejection {
                backend: BackendId { index: 0 },
                reason: RejectionReason::NotServed
            }]
        );
        assert_eq!(static_priority(&view("gpt"), &backends).len(), 0);
        assert_eq!(least_in_flight(&view("gpt"), &backends).len(), 0);
    }

    #[test]
    fn an_open_breaker_leaves_only_the_busy_backend() {
        let backends = vec![
            backend("a", &["qwen"], 0, BreakerState::Open),
            backend("b", &["qwen"], 3, BreakerState::Closed),
        ];
        assert_eq!(
            eligible(&view("qwen"), &backends).1,
            vec![Rejection {
                backend: BackendId { index: 0 },
                reason: RejectionReason::BreakerOpen,
            }]
        );
        assert_eq!(indices(&static_priority(&view("qwen"), &backends)), vec![1]);
        assert_eq!(indices(&least_in_flight(&view("qwen"), &backends)), vec![1]);
    }

    #[test]
    fn a_half_open_breaker_stays_eligible_for_a_trial_attempt() {
        let backends = vec![backend("a", &["qwen"], 0, BreakerState::HalfOpen)];
        assert_eq!(indices(&static_priority(&view("qwen"), &backends)), vec![0]);
    }

    #[test]
    fn static_priority_keeps_configuration_order_and_names_the_rule() {
        let backends = vec![
            backend("a", &["qwen"], 2, BreakerState::Closed),
            backend("b", &["qwen"], 0, BreakerState::Closed),
        ];
        let out = static_priority(&view("qwen"), &backends);
        assert_eq!(indices(&out), vec![0, 1]);
        assert!(out.iter().all(|c| c.reason.contains("static priority")));
    }

    #[test]
    fn least_in_flight_prefers_the_idle_backends_and_cites_the_counts() {
        let backends = vec![
            backend("a", &["qwen"], 2, BreakerState::Closed),
            backend("b", &["qwen"], 0, BreakerState::Closed),
            backend("c", &["qwen"], 0, BreakerState::Closed),
        ];
        let out = least_in_flight(&view("qwen"), &backends);
        assert_eq!(indices(&out), vec![1, 2, 0]);
        assert_eq!(out[0].reason, "least-in-flight: 0 in flight");
        assert_eq!(out[2].reason, "least-in-flight: 2 in flight");
    }

    #[test]
    fn least_in_flight_resolves_ties_in_configuration_order() {
        let backends = vec![
            backend("a", &["qwen"], 5, BreakerState::Closed),
            backend("b", &["qwen"], 5, BreakerState::Closed),
            backend("c", &["qwen"], 1, BreakerState::Closed),
            backend("d", &["qwen"], 5, BreakerState::Closed),
        ];
        assert_eq!(
            indices(&least_in_flight(&view("qwen"), &backends)),
            vec![2, 0, 1, 3]
        );
    }

    #[test]
    fn least_in_flight_skips_the_backends_that_do_not_serve_the_model() {
        let backends = vec![
            backend("a", &["qwen"], 9, BreakerState::Closed),
            backend("b", &["other"], 0, BreakerState::Closed),
            backend("c", &["qwen"], 4, BreakerState::Closed),
        ];
        let (ok, rejected) = eligible(&view("qwen"), &backends);
        assert_eq!(ok, vec![0, 2]);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].reason.as_str(), "not_served");
        assert_eq!(
            indices(&least_in_flight(&view("qwen"), &backends)),
            vec![2, 0]
        );
    }

    #[test]
    fn an_unavailable_backend_is_left_out() {
        let mut backends = vec![
            backend("a", &["qwen"], 0, BreakerState::Closed),
            backend("b", &["qwen"], 0, BreakerState::Closed),
        ];
        backends[0].available = false;
        let (ok, rejected) = eligible(&view("qwen"), &backends);
        assert_eq!(ok, vec![1]);
        assert_eq!(rejected[0].reason, RejectionReason::Unavailable);
    }

    #[test]
    fn equal_inputs_give_equal_lists() {
        let backends = vec![
            backend("a", &["qwen"], 2, BreakerState::Closed),
            backend("b", &["qwen"], 0, BreakerState::Closed),
            backend("c", &["qwen"], 0, BreakerState::Closed),
        ];
        let view = view("qwen");
        let reasons = |out: &[Candidate]| out.iter().map(|c| c.reason.clone()).collect::<Vec<_>>();
        assert_eq!(
            (
                indices(&static_priority(&view, &backends)),
                reasons(&static_priority(&view, &backends))
            ),
            (
                indices(&static_priority(&view, &backends)),
                reasons(&static_priority(&view, &backends))
            )
        );
        assert_eq!(
            (
                indices(&least_in_flight(&view, &backends)),
                reasons(&least_in_flight(&view, &backends))
            ),
            (
                indices(&least_in_flight(&view, &backends)),
                reasons(&least_in_flight(&view, &backends))
            )
        );
    }

    #[test]
    fn every_reason_has_a_stable_string_form() {
        assert_eq!(RejectionReason::NotServed.as_str(), "not_served");
        assert_eq!(RejectionReason::Affinity.as_str(), "affinity");
        assert_eq!(RejectionReason::Policy.as_str(), "policy");
        assert_eq!(RejectionReason::Unavailable.as_str(), "unavailable");
        assert_eq!(RejectionReason::MissingTool.as_str(), "missing_tool");
        assert_eq!(RejectionReason::ContextLength.as_str(), "context_length");
        assert_eq!(RejectionReason::BreakerOpen.as_str(), "breaker_open");
    }
}
