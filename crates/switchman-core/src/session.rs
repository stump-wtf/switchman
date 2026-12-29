//! Session Pinning: the soft pin of ADR-0009, as a pure function.
//!
//! A router runs first and knows nothing of sessions. `apply_pin` then takes
//! the router's ordered list, the backend the session is pinned to, the
//! snapshot the router was given and `session.spill_in_flight`, and reorders
//! the list:
//!
//! | Case                                       | Result                         | Outcome       |
//! |--------------------------------------------|--------------------------------|---------------|
//! | No pin                                     | list unchanged                 | `New`         |
//! | Pinned backend is not in the list          | list unchanged                 | `Unavailable` |
//! | Pinned backend is `spill_in_flight` busier | pinned backend moves to end    | `Spilled`     |
//! | Otherwise                                  | pinned backend first, `session` | `Kept`       |
//!
//! A pin is a preference, never a filter: the result always offers exactly
//! the backends the router offered, so a pin can neither add a backend the
//! eligibility step left out nor fail a request.
//!
//! Total: no preconditions and no panic. A backend the snapshot does not
//! know counts as idle.
//!
//! Governing: ADR-0009, SPEC-0001 REQ "Session Pinning".
//!
//! @joestump 12/28/2026 - Added with the pin rule and its proofs, for #16.
//! @joestump-agent 12/29/2026 - The proof tests are now verified. The one
//!   there was carried `#[test]`, which rustc drops outside a test build, so
//!   `make verify` never compiled it: it asserted that a difference of 5 is
//!   kept at a threshold of 5, and passed an `Option` where two lemmas take a
//!   backend. Split into one proof per outcome.
use vstd::prelude::*;

/// The backends as the router was given them, one per configured backend, in
/// configuration order. A candidate names its row by `BackendId::index`.
pub type Snapshot = [crate::routing::BackendSnapshot];

verus! {

use crate::failover::{BackendId, Candidate};
// Only the specs and proofs need the prelude, and they are erased in a
// normal build.
#[cfg(verus_only)]
use crate::routing::BackendSnapshot;

/// The reason a kept candidate carries.
pub const SESSION_REASON: &str = "session";

/// What the pin did to the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinOutcome {
    /// The session has no pin yet; the list stands.
    New,
    /// The pinned backend moved to the front.
    Kept,
    /// The pinned backend was too busy and moved to the end.
    Spilled,
    /// The pinned backend is not among the candidates; the list stands.
    Unavailable,
}

/// The backend ids of a candidate list, in order.
pub open spec fn ids_of(candidates: Seq<Candidate>) -> Seq<BackendId>
    decreases candidates.len(),
{
    if candidates.len() == 0 {
        Seq::empty()
    } else {
        ids_of(candidates.remove(candidates.len() - 1)).insert(
            candidates.len() - 1,
            candidates[candidates.len() - 1].backend,
        )
    }
}

/// `ids_of` has one entry per candidate.
pub proof fn lemma_ids_len(candidates: Seq<Candidate>)
    ensures
        ids_of(candidates).len() == candidates.len(),
    decreases candidates.len(),
{
    if candidates.len() > 0 {
        let rest = candidates.remove(candidates.len() - 1);
        lemma_ids_len(rest);
        candidates.remove_ensures(candidates.len() - 1);
        ids_of(rest).insert_ensures(rest.len() as int, candidates[candidates.len() - 1].backend);
    }
}

/// The `k`-th id is the backend of the `k`-th candidate.
pub proof fn lemma_ids_index(candidates: Seq<Candidate>, k: int)
    requires
        0 <= k < candidates.len(),
    ensures
        ids_of(candidates)[k] == candidates[k].backend,
    decreases candidates.len(),
{
    let rest = candidates.remove(candidates.len() - 1);
    lemma_ids_len(rest);
    candidates.remove_ensures(candidates.len() - 1);
    ids_of(rest).insert_ensures(rest.len() as int, candidates[candidates.len() - 1].backend);
    if k < candidates.len() - 1 {
        lemma_ids_index(rest, k);
    }
}

/// Removing a candidate removes its id.
pub proof fn lemma_ids_remove(candidates: Seq<Candidate>, p: int)
    requires
        0 <= p < candidates.len(),
    ensures
        ids_of(candidates.remove(p)) == ids_of(candidates).remove(p),
{
    lemma_ids_len(candidates);
    lemma_ids_len(candidates.remove(p));
    candidates.remove_ensures(p);
    assert forall|k: int| 0 <= k < candidates.len() - 1 implies #[trigger] ids_of(
        candidates.remove(p),
    )[k]
        == ids_of(candidates).remove(p)[k] by {
        lemma_ids_index(candidates.remove(p), k);
        if k < p {
            lemma_ids_index(candidates, k);
        } else {
            lemma_ids_index(candidates, k + 1);
        }
    };
}

/// Inserting a candidate inserts its id at the same place.
pub proof fn lemma_ids_insert(candidates: Seq<Candidate>, i: int, added: Candidate)
    requires
        0 <= i <= candidates.len(),
    ensures
        ids_of(candidates.insert(i, added)) == ids_of(candidates).insert(i, added.backend),
{
    lemma_ids_len(candidates);
    lemma_ids_len(candidates.insert(i, added));
    candidates.insert_ensures(i, added);
    ids_of(candidates).insert_ensures(i, added.backend);
    assert forall|k: int| 0 <= k < candidates.len() + 1 implies #[trigger] ids_of(
        candidates.insert(i, added),
    )[k]
        == ids_of(candidates).insert(i, added.backend)[k] by {
        lemma_ids_index(candidates.insert(i, added), k);
        if k < i {
            lemma_ids_index(candidates, k);
        } else if k > i {
            lemma_ids_index(candidates, k - 1);
        }
    };
}

/// Requests in flight on a backend. A backend the snapshot does not know
/// counts as idle.
pub open spec fn load(snapshot: Seq<BackendSnapshot>, backend: BackendId) -> int {
    if backend.index < snapshot.len() {
        snapshot[backend.index as int].in_flight as int
    } else {
        0
    }
}

/// The least load among the first `upto` backends. Zero for none.
pub open spec fn least_load(backends: Seq<BackendId>, snapshot: Seq<BackendSnapshot>, upto: int) -> int
    decreases upto,
{
    if upto <= 0 || backends.len() == 0 {
        0
    } else if upto == 1 {
        load(snapshot, backends[0])
    } else {
        let before = least_load(backends, snapshot, upto - 1);
        let here = load(snapshot, backends[upto - 1]);
        if here < before {
            here
        } else {
            before
        }
    }
}

/// The least load among all the backends of the list.
pub open spec fn least_busy(backends: Seq<BackendId>, snapshot: Seq<BackendSnapshot>) -> int {
    least_load(backends, snapshot, backends.len() as int)
}

/// The position of the first entry equal to `backend` among the first
/// `upto`, or -1 when there is none.
pub open spec fn position(backends: Seq<BackendId>, backend: BackendId, upto: int) -> int
    decreases upto,
{
    if upto <= 0 {
        -1
    } else {
        let before = position(backends, backend, upto - 1);
        if before >= 0 {
            before
        } else if backends[upto - 1] == backend {
            upto - 1
        } else {
            -1
        }
    }
}

/// The position of `backend` in the whole list, or -1.
pub open spec fn found(backends: Seq<BackendId>, backend: BackendId) -> int {
    position(backends, backend, backends.len() as int)
}

/// `position` is -1 or an index below `upto`.
pub proof fn lemma_position_bounded(backends: Seq<BackendId>, backend: BackendId, upto: int)
    requires
        0 <= upto,
    ensures
        -1 <= position(backends, backend, upto) < upto,
    decreases upto,
{
    if upto <= 0 {
    } else {
        lemma_position_bounded(backends, backend, upto - 1);
        reveal_with_fuel(position, 2);
    }
}

/// A position that is found is in range and names the backend.
pub proof fn lemma_position_hit(backends: Seq<BackendId>, backend: BackendId, upto: int)
    requires
        0 <= upto,
    ensures
        position(backends, backend, upto) >= 0 ==> 0 <= position(backends, backend, upto) < upto
            && backends[position(backends, backend, upto)] == backend,
    decreases upto,
{
    if upto <= 0 {
    } else {
        lemma_position_hit(backends, backend, upto - 1);
        reveal_with_fuel(position, 2);
    }
}

/// Whether the backend at `p` has at least `spill_in_flight` more requests in
/// flight than the least busy backend of the list.
pub open spec fn spills(
    backends: Seq<BackendId>,
    snapshot: Seq<BackendSnapshot>,
    p: int,
    spill_in_flight: usize,
) -> bool {
    load(snapshot, backends[p]) - least_busy(backends, snapshot) >= spill_in_flight as int
}

/// What the pin does with the list.
pub open spec fn outcome_spec(
    backends: Seq<BackendId>,
    pinned: Option<BackendId>,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
) -> PinOutcome {
    match pinned {
        None => PinOutcome::New,
        Some(backend) => {
            let p = found(backends, backend);
            if p < 0 {
                PinOutcome::Unavailable
            } else if spills(backends, snapshot, p, spill_in_flight) {
                PinOutcome::Spilled
            } else {
                PinOutcome::Kept
            }
        },
    }
}

/// The list with the entry at `p` moved to the end (`spilled`) or to the
/// front.
pub open spec fn reordered(backends: Seq<BackendId>, p: int, spilled: bool) -> Seq<BackendId> {
    let rest = backends.remove(p);
    if spilled {
        rest.insert(rest.len() as int, backends[p])
    } else {
        rest.insert(0, backends[p])
    }
}

/// The reordered list, as backend ids in order.
pub open spec fn reorder_spec(
    backends: Seq<BackendId>,
    pinned: Option<BackendId>,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
) -> Seq<BackendId> {
    let p = match pinned {
        Some(backend) => found(backends, backend),
        None => -1,
    };
    if p < 0 {
        backends
    } else {
        reordered(backends, p, spills(backends, snapshot, p, spill_in_flight))
    }
}

/// Where the `k`-th entry of the result came from, when the entry at `p` of
/// a list of length `len` was moved.
pub open spec fn moved_from(p: int, spilled: bool, k: int, len: int) -> int {
    if spilled {
        if k == len - 1 {
            p
        } else if k < p {
            k
        } else {
            k + 1
        }
    } else if k == 0 {
        p
    } else if k <= p {
        k - 1
    } else {
        k
    }
}

/// Reorders the router's candidates for a session. Never adds or removes one.
// The loops index by position because their invariants speak of positions.
#[allow(clippy::needless_range_loop)]
pub fn apply_pin(
    candidates: Vec<Candidate>,
    pinned: Option<BackendId>,
    snapshot: &Snapshot,
    spill_in_flight: usize,
) -> (result: (Vec<Candidate>, PinOutcome))
    ensures
        result.1 == outcome_spec(ids_of(candidates@), pinned, snapshot@, spill_in_flight),
        result.0@.len() == candidates@.len(),
        forall|k: int|
            0 <= k < result.0@.len() ==> #[trigger] result.0@[k].backend
                == reorder_spec(ids_of(candidates@), pinned, snapshot@, spill_in_flight)[k],
        (result.1 == PinOutcome::New || result.1 == PinOutcome::Unavailable) ==> result.0@ == candidates@,
        result.1 == PinOutcome::Kept
            ==> (result.0@[0].reason@ == SESSION_REASON@
                && (forall|k: int| 1 <= k < result.0@.len() ==> #[trigger] result.0@[k] == candidates@[moved_from(found(ids_of(candidates@), pinned.unwrap_or(BackendId { index: 0 })), false, k, result.0@.len() as int)])),
        result.1 == PinOutcome::Spilled
            ==> ((forall|k: int| 0 <= k < result.0@.len() - 1 ==> #[trigger] result.0@[k] == candidates@[moved_from(found(ids_of(candidates@), pinned.unwrap_or(BackendId { index: 0 })), true, k, result.0@.len() as int)])
                && result.0@[result.0@.len() - 1] == candidates@[found(ids_of(candidates@), pinned.unwrap_or(BackendId { index: 0 }))]),
{
    let ghost input = candidates@;
    proof {lemma_ids_len(input);}
    let backend = match pinned {
        None => {
            proof {
                assert(reorder_spec(ids_of(input), pinned, snapshot@, spill_in_flight) == ids_of(input)) by {
                    reveal(reorder_spec);
                }
                assert forall|k: int| 0 <= k < input.len() implies #[trigger] input[k].backend
                    == ids_of(input)[k] by {
                    lemma_ids_index(input, k);
                }
            }
            return (candidates, PinOutcome::New);
        }
        Some(backend) => backend,
    };
    let mut p = 0usize;
    while p < candidates.len() && candidates[p].backend.index != backend.index
        invariant
            candidates@ == input,
            ids_of(input).len() == input.len(),
            p <= candidates.len(),
            position(ids_of(input), backend, p as int) == -1,
        decreases candidates.len() - p,
    {
        proof {
            lemma_ids_index(input, p as int);
            assert(input[p as int].backend != backend);
        }
        assert(position(ids_of(input), backend, (p + 1) as int) == -1) by {
            reveal_with_fuel(position, 2);
        };
        p += 1;
    }
    if p == candidates.len() {
        assert(position(ids_of(input), backend, ids_of(input).len() as int) == -1) by {
            reveal_with_fuel(position, 2);
        };
        assert(pinned.unwrap_or(BackendId { index: 0 }) == backend);
        proof {
            assert(reorder_spec(ids_of(input), pinned, snapshot@, spill_in_flight) == ids_of(input)) by {
                reveal(reorder_spec);
                reveal(found);
            }
            assert forall|k: int| 0 <= k < input.len() implies #[trigger] input[k].backend == ids_of(input)[k] by {
                lemma_ids_index(input, k);
            }
        }
        return (candidates, PinOutcome::Unavailable);
    }
    proof {lemma_ids_index(input, (p as int));}
    assert(ids_of(input)[(p as int)] == backend) by {
        lemma_position_hit(ids_of(input), backend, (p as int) + 1);
    }
    assert(position(ids_of(input), backend, (p as int) + 1) == (p as int)) by {
        reveal_with_fuel(position, 2);
    };
    // No later entry hides the first match.
    let mut q = p + 1;
    while q < candidates.len()
        invariant
            candidates@ == input,
            ids_of(input).len() == input.len(),
            (p as int) + 1 <= q <= candidates.len(),
            position(ids_of(input), backend, q as int) == (p as int),
        decreases candidates.len() - q,
    {
        proof {
            lemma_ids_index(input, q as int);
            let before = position(ids_of(input), backend, q as int);
            assert(before == (p as int));
            assert(0 <= before);
            reveal_with_fuel(position, 2);
            assert(position(ids_of(input), backend, (q + 1) as int) == before);
        }
        q += 1;
    }
    assert(position(ids_of(input), backend, ids_of(input).len() as int) == (p as int)) by {
        reveal_with_fuel(position, 2);
    };
    assert(pinned.unwrap_or(BackendId { index: 0 }) == backend);
    // The least busy backend, seeded from the first candidate.
    let first_index = candidates[0].backend.index;
    let mut least = if first_index < snapshot.len() { snapshot[first_index].in_flight } else { 0 };
    assert(least_load(ids_of(input), snapshot@, 1) == least as int) by {
        lemma_ids_index(input, 0);
        assert(load(snapshot@, ids_of(input)[0int]) == least as int);
    };
    for k in 1..candidates.len()
        invariant
            candidates@ == input,
            ids_of(input).len() == input.len(),
            1 <= k <= candidates.len(),
            least_load(ids_of(input), snapshot@, k as int) == least as int,
    {
        let index = candidates[k].backend.index;
        let here = if index < snapshot.len() { snapshot[index].in_flight } else { 0 };
        if here < least {
            least = here;
        }
        assert(least_load(ids_of(input), snapshot@, (k + 1) as int) == least as int) by {
            assert(ids_of(input).len() == input.len());
            assert(candidates@ == input);
            assert(0 <= (k as int) && (k as int) < input.len());
            lemma_ids_index(input, k as int);
            assert(ids_of(input)[k as int] == input[k as int].backend);
            assert(ids_of(input)[k as int] == candidates@[k as int].backend);
            assert(load(snapshot@, ids_of(input)[k as int]) == here as int);
        };
    }
    assert(least_busy(ids_of(input), snapshot@) == least as int);
    let pinned_index = candidates[p].backend.index;
    let busy = if pinned_index < snapshot.len() { snapshot[pinned_index].in_flight } else { 0 };
    let spill = (busy as i128) - (least as i128) >= spill_in_flight as i128;
    assert(spill == spills(ids_of(input), snapshot@, (p as int), spill_in_flight)) by {
        assert(load(snapshot@, ids_of(input)[(p as int)]) == busy as int);
    };
    let mut list = candidates;
    let mut moved = list.remove(p);
    assert(list@ == input.remove((p as int)));
    assert(ids_of(input.remove((p as int))) == ids_of(input).remove((p as int))) by {
        lemma_ids_remove(input, (p as int));
    }
    assert(moved == input[(p as int)]);
    assert(reorder_spec(ids_of(input), Some(backend), snapshot@, spill_in_flight)
        == reordered(ids_of(input), (p as int), spill)) by {
        reveal(reorder_spec);
    };
    if spill {
        list.insert(list.len(), moved);
        assert(ids_of(list@) == ids_of(input).remove((p as int)).insert(ids_of(input).remove((p as int)).len() as int, ids_of(input)[(p as int)])) by {
            lemma_ids_insert(input.remove((p as int)), input.remove((p as int)).len() as int, moved);
        };
        assert(reordered(ids_of(input), (p as int), true)
            == ids_of(input).remove((p as int)).insert(ids_of(input).remove((p as int)).len() as int, ids_of(input)[(p as int)]));
        assert forall|k: int| 0 <= k < list@.len() implies #[trigger] list@[k].backend
            == ids_of(list@)[k] by {
            lemma_ids_index(list@, k);
        };
        proof {
            lemma_ids_len(list@);
        }
        (list, PinOutcome::Spilled)
    } else {
        moved.reason = SESSION_REASON.to_string();
        assert(moved.reason@ == SESSION_REASON@);
        list.insert(0, moved);
        assert(ids_of(list@) == ids_of(input).remove((p as int)).insert(0, ids_of(input)[(p as int)])) by {
            lemma_ids_insert(input.remove((p as int)), 0, moved);
        };
        assert(reordered(ids_of(input), (p as int), false) == ids_of(input).remove((p as int)).insert(0, ids_of(input)[(p as int)]));
        assert forall|k: int| 0 <= k < list@.len() implies #[trigger] list@[k].backend
            == ids_of(list@)[k] by {
            lemma_ids_index(list@, k);
        };
        proof {
            lemma_ids_len(list@);
        }
        (list, PinOutcome::Kept)
    }
}

/// The result of a kept or a spilled pin, entry by entry.
pub proof fn lemma_moved_result(backends: Seq<BackendId>, p: int, spilled: bool)
    requires
        0 <= p < backends.len(),
    ensures
        reordered(backends, p, spilled).len() == backends.len(),
        forall|k: int|
            0 <= k < reordered(backends, p, spilled).len() ==> #[trigger] reordered(backends, p, spilled)[k]
                == backends[moved_from(p, spilled, k, backends.len() as int)],
        (spilled ==> reordered(backends, p, spilled)[backends.len() as int - 1] == backends[p])
            && (!spilled ==> reordered(backends, p, spilled)[0] == backends[p]),
{
    backends.remove_ensures(p);
    let rest = backends.remove(p);
    let out = reordered(backends, p, spilled);
    let len = backends.len() as int;
    if spilled {
        rest.insert_ensures(rest.len() as int, backends[p]);
        assert forall|k: int| 0 <= k < out.len() implies #[trigger] out[k]
            == backends[moved_from(p, true, k, len)] by {
            if k == len - 1 {
                assert(out[k] == backends[p]);
            } else {
                assert(out[k] == rest[k]);
                if k < p {
                    assert(rest[k] == backends[k]);
                } else {
                    assert(rest[k] == backends[k + 1]);
                }
            }
        };
    } else {
        rest.insert_ensures(0, backends[p]);
        assert forall|k: int| 0 <= k < out.len() implies #[trigger] out[k]
            == backends[moved_from(p, false, k, len)] by {
            if k == 0 {
                assert(out[0] == backends[p]);
            } else {
                assert(out[k] == rest[k - 1]);
                if k - 1 < p {
                    assert(rest[k - 1] == backends[k - 1]);
                } else {
                    assert(rest[k - 1] == backends[k]);
                }
            }
        };
    }
}

/// Two entries of the result come from two different entries of the input.
pub proof fn lemma_moved_from_injective(p: int, spilled: bool, len: int, a: int, b: int)
    requires
        0 <= p < len,
        0 <= a < b < len,
    ensures
        moved_from(p, spilled, a, len) != moved_from(p, spilled, b, len),
{
    if spilled {
        if a < p {
            assert(moved_from(p, true, a, len) == a);
            if b == len - 1 {
                assert(p > a);
            } else if b < p {
                assert(moved_from(p, true, b, len) == b);
            } else {
                assert(moved_from(p, true, b, len) == b + 1);
            }
        } else {
            assert(a < len - 1);
            assert(moved_from(p, true, a, len) == a + 1);
            if b == len - 1 {
                assert(p <= a);
            } else {
                assert(moved_from(p, true, b, len) == b + 1);
            }
        }
    } else {
        if a == 0 {
            assert(moved_from(p, false, a, len) == p);
            if b <= p {
                assert(b - 1 < p);
            } else {
                assert(moved_from(p, false, b, len) == b && b > p);
            }
        } else if a <= p {
            assert(moved_from(p, false, a, len) == a - 1);
            if b <= p {
                assert(b - 1 != a - 1);
            } else {
                assert(b > p >= a);
            }
        } else {
            assert(moved_from(p, false, a, len) == a);
            assert(moved_from(p, false, b, len) == b);
        }
    }
}

/// The index of `backend` in the list, when it is in the list.
pub open spec fn index_of(backends: Seq<BackendId>, backend: BackendId) -> int {
    found(backends, backend)
}

/// A pin never adds or removes a backend: the result has the length of the
/// router's list and every entry of it is an entry of the input.
pub proof fn lemma_pin_never_adds(
    backends: Seq<BackendId>,
    pinned: Option<BackendId>,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
)
    ensures
        reorder_spec(backends, pinned, snapshot, spill_in_flight).len() == backends.len(),
        forall|k: int|
            0 <= k < reorder_spec(backends, pinned, snapshot, spill_in_flight).len() ==> exists|j: int| 0 <= j
                < backends.len()
                && #[trigger] reorder_spec(backends, pinned, snapshot, spill_in_flight)[k] == backends[j],
{
    match pinned {
        None => {
        assert forall|k: int| 0 <= k < reorder_spec(backends, None, snapshot, spill_in_flight).len() implies
            exists|j: int| 0 <= j < backends.len() && #[trigger] reorder_spec(backends, None, snapshot, spill_in_flight)[k] == backends[j] by {
            reveal(reorder_spec);
            assert(reorder_spec(backends, None, snapshot, spill_in_flight)[k] == backends[k]);
        };
        }
        Some(backend) => {
            if found(backends, backend) < 0 {
        assert forall|k: int| 0 <= k < reorder_spec(backends, Some(backend), snapshot, spill_in_flight).len() implies
            exists|j: int| 0 <= j < backends.len() && #[trigger] reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k] == backends[j] by {
            reveal(reorder_spec);
            assert(reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k] == backends[k]);
        };
            } else {
                lemma_position_bounded(backends, backend, backends.len() as int);
                assert(0 <= found(backends, backend) < backends.len());
                lemma_moved_result(backends, found(backends, backend), spills(backends, snapshot, found(backends, backend), spill_in_flight));
                let len = backends.len() as int;
        assert forall|k: int| 0 <= k < reorder_spec(backends, Some(backend), snapshot, spill_in_flight).len() implies
            exists|j: int| 0 <= j < backends.len() && #[trigger] reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k] == backends[j] by {
            reveal(reorder_spec);
            let j = moved_from(found(backends, backend), spills(backends, snapshot, found(backends, backend), spill_in_flight), k, len);
            assert(0 <= j < len);
            assert(reordered(backends, found(backends, backend), spills(backends, snapshot, found(backends, backend), spill_in_flight))[k] == reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k]);
            assert(reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k] == backends[j]);
        };
            }
        }
    }
}

/// A pin never removes a backend: every entry of the router's list is still
/// offered by the result.
pub proof fn lemma_pin_never_removes(
    backends: Seq<BackendId>,
    pinned: Option<BackendId>,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
)
    ensures
        forall|j: int|
            0 <= j < backends.len() ==> exists|k: int| 0 <= k
                < reorder_spec(backends, pinned, snapshot, spill_in_flight).len()
                && #[trigger] reorder_spec(backends, pinned, snapshot, spill_in_flight)[k] == #[trigger] backends[j],
{
    match pinned {
        None => {
        assert forall|j: int| 0 <= j < backends.len() implies
            exists|k: int| 0 <= k < reorder_spec(backends, None, snapshot, spill_in_flight).len() && #[trigger] reorder_spec(backends, None, snapshot, spill_in_flight)[k] == #[trigger] backends[j] by {
            reveal(reorder_spec);
            assert(reorder_spec(backends, None, snapshot, spill_in_flight)[j] == backends[j]);
        };
        }
        Some(backend) => {
            if found(backends, backend) < 0 {
        assert forall|j: int| 0 <= j < backends.len() implies
            exists|k: int| 0 <= k < reorder_spec(backends, Some(backend), snapshot, spill_in_flight).len() && #[trigger] reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k] == #[trigger] backends[j] by {
            reveal(reorder_spec);
            assert(reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[j] == backends[j]);
        };
            } else {
                lemma_position_bounded(backends, backend, backends.len() as int);
                assert(0 <= found(backends, backend) < backends.len());
                lemma_moved_result(backends, found(backends, backend), spills(backends, snapshot, found(backends, backend), spill_in_flight));
                let len = backends.len() as int;
        assert forall|j: int| 0 <= j < backends.len() implies
            exists|k: int| 0 <= k < reorder_spec(backends, Some(backend), snapshot, spill_in_flight).len() && #[trigger] reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k] == #[trigger] backends[j] by {
            reveal(reorder_spec);
            let k = if spills(backends, snapshot, found(backends, backend), spill_in_flight) {
                if j == found(backends, backend) {
                    len - 1
                } else if j < found(backends, backend) {
                    j
                } else {
                    j - 1
                }
            } else if j == found(backends, backend) {
                0
            } else if j < found(backends, backend) {
                j + 1
            } else {
                j
            };
            assert(0 <= k < len);
            assert(moved_from(found(backends, backend), spills(backends, snapshot, found(backends, backend), spill_in_flight), k, len) == j);
            assert(reordered(backends, found(backends, backend), spills(backends, snapshot, found(backends, backend), spill_in_flight))[k] == reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k]);
            assert(reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[k] == backends[j]);
        };
            }
        }
    }
}

/// A list that names no backend twice still names none after the pin: with
/// the two lemmas above, the result is a permutation of the router's list.
pub proof fn lemma_pin_keeps_backends_distinct(
    backends: Seq<BackendId>,
    pinned: Option<BackendId>,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
)
    requires
        forall|a: int, b: int| 0 <= a < b < backends.len() ==> #[trigger] backends[a] != #[trigger] backends[b],
    ensures
        forall|a: int, b: int| 0 <= a < b < backends.len() ==> #[trigger] reorder_spec(backends, pinned, snapshot, spill_in_flight)[a]
            != #[trigger] reorder_spec(backends, pinned, snapshot, spill_in_flight)[b],
{
    let out = reorder_spec(backends, pinned, snapshot, spill_in_flight);
    let p = match pinned {
        Some(backend) => found(backends, backend),
        None => -1,
    };
    if p < 0 {
        assert(out =~= backends);
    } else {
        lemma_position_bounded(backends, pinned.unwrap(), backends.len() as int);
        assert(0 <= p < backends.len());
        let spilled = spills(backends, snapshot, p, spill_in_flight);
        assert(out == reordered(backends, p, spilled)) by {
            reveal(reorder_spec);
        }
        lemma_moved_result(backends, p, spilled);
        let len = backends.len() as int;
        assert forall|a: int, b: int| 0 <= a < b < out.len() implies #[trigger] out[a] != #[trigger] out[b] by {
            if out[a] == out[b] {
                lemma_moved_from_injective(p, spilled, len, a, b);
                let ja = moved_from(p, spilled, a, len);
                let jb = moved_from(p, spilled, b, len);
                assert(candidates_distinct(backends, ja, jb) ==> backends[ja] != backends[jb]);
                if ja < jb {
                    assert(false);
                } else {
                    assert(jb < ja);
                    assert(false);
                }
            }
        };
    }
}

/// Whether `a` and `b` are two different positions in range.
pub open spec fn candidates_distinct(backends: Seq<BackendId>, a: int, b: int) -> bool {
    0 <= a < b < backends.len()
}

/// A kept pin puts the pinned backend first; a spilled one puts it last.
pub proof fn lemma_pin_moves_the_pinned_backend(
    backends: Seq<BackendId>,
    backend: BackendId,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
)
    requires
        found(backends, backend) >= 0,
    ensures
        outcome_spec(backends, Some(backend), snapshot, spill_in_flight) != PinOutcome::Unavailable,
        outcome_spec(backends, Some(backend), snapshot, spill_in_flight) != PinOutcome::New,
        outcome_spec(backends, Some(backend), snapshot, spill_in_flight) == PinOutcome::Kept
            ==> reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[0] == backend,
        outcome_spec(backends, Some(backend), snapshot, spill_in_flight) == PinOutcome::Spilled
            ==> reorder_spec(backends, Some(backend), snapshot, spill_in_flight)[backends.len() as int - 1]
                == backends[found(backends, backend)],
{
    lemma_position_bounded(backends, backend, backends.len() as int);
    let p = found(backends, backend);
    assert(0 <= p < backends.len());
    let spilled = spills(backends, snapshot, p, spill_in_flight);
    assert(backends[p] == backend) by {
        lemma_position_hit(backends, backend, backends.len() as int);
    }
    let out = reorder_spec(backends, Some(backend), snapshot, spill_in_flight);
    assert(out == reordered(backends, p, spilled)) by {
        reveal(reorder_spec);
    }
    lemma_moved_result(backends, p, spilled);
}

/// A backend not in the list leaves it alone, whatever the snapshot says.
pub proof fn lemma_pin_absent_is_unavailable(
    backends: Seq<BackendId>,
    backend: BackendId,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
)
    requires
        found(backends, backend) < 0,
    ensures
        outcome_spec(backends, Some(backend), snapshot, spill_in_flight) == PinOutcome::Unavailable,
        reorder_spec(backends, Some(backend), snapshot, spill_in_flight) =~= backends,
{
}

/// A backend at least `spill_in_flight` busier than the least busy backend
/// spills; one that is not, is kept. Both sides of the threshold.
pub proof fn lemma_threshold(
    backends: Seq<BackendId>,
    backend: BackendId,
    snapshot: Seq<BackendSnapshot>,
    spill_in_flight: usize,
)
    requires
        found(backends, backend) >= 0,
    ensures
        (load(snapshot, backends[found(backends, backend)]) - least_busy(backends, snapshot)
            >= spill_in_flight as int)
            ==> outcome_spec(backends, Some(backend), snapshot, spill_in_flight) == PinOutcome::Spilled,
        (load(snapshot, backends[found(backends, backend)]) - least_busy(backends, snapshot)
            < spill_in_flight as int)
            ==> outcome_spec(backends, Some(backend), snapshot, spill_in_flight) == PinOutcome::Kept,
{
}

/// Proof tests: the rules over fixed lists, for every snapshot with 0, 1 and 5
/// requests in flight on backends 0, 1 and 2. There is one proof per outcome,
/// and each unfolds the recursive specs only where it evaluates them: as one
/// proof with the fuel raised throughout, the solver ran out of its limit.
///
/// None is a `#[test]`: rustc drops a `#[test]` item outside a test build, and
/// `cargo verus verify` is not one, so the proof would never be checked.
#[cfg(verus_only)]
pub proof fn proof_test_kept(loads: Seq<BackendSnapshot>)
    requires
        loads.len() == 3,
        loads[0].in_flight == 0,
        loads[1].in_flight == 1,
        loads[2].in_flight == 5,
{
    let a = BackendId { index: 0 };
    let b = BackendId { index: 1 };
    let c = BackendId { index: 2 };
    let list = seq![a, b, c];
    assert(found(list, b) == 1) by {
        reveal_with_fuel(position, 5);
    }
    assert(least_busy(list, loads) == 0) by {
        reveal_with_fuel(least_load, 4);
    }
    // `b` is one busier than `a`: kept, first, the rest in order.
    assert(outcome_spec(list, Some(b), loads, 4) == PinOutcome::Kept);
    lemma_moved_result(list, 1, false);
    let out = reorder_spec(list, Some(b), loads, 4);
    assert(out == reordered(list, 1, false));
    assert(out.len() == 3 && out[0] == b && out[1] == a && out[2] == c);
    lemma_pin_moves_the_pinned_backend(list, b, loads, 4);
    lemma_threshold(list, b, loads, 4);
    // A list of one keeps its only backend.
    let one = seq![a];
    assert(found(one, a) == 0) by {
        reveal_with_fuel(position, 3);
    }
    assert(least_busy(one, loads) == 0) by {
        reveal_with_fuel(least_load, 2);
    }
    assert(outcome_spec(one, Some(a), loads, 4) == PinOutcome::Kept);
    lemma_pin_moves_the_pinned_backend(one, a, loads, 4);
}

/// Proof test: a pinned backend far busier than the least busy one spills.
#[cfg(verus_only)]
pub proof fn proof_test_spilled(loads: Seq<BackendSnapshot>)
    requires
        loads.len() == 3,
        loads[0].in_flight == 0,
        loads[1].in_flight == 1,
        loads[2].in_flight == 5,
{
    let a = BackendId { index: 0 };
    let b = BackendId { index: 1 };
    let c = BackendId { index: 2 };
    // `c` has 5 more in flight than `a`, so it moves to the end.
    let rev = seq![c, b, a];
    assert(found(rev, c) == 0) by {
        reveal_with_fuel(position, 5);
    }
    assert(least_busy(rev, loads) == 0) by {
        reveal_with_fuel(least_load, 4);
    }
    assert(outcome_spec(rev, Some(c), loads, 4) == PinOutcome::Spilled);
    lemma_moved_result(rev, 0, true);
    assert(reorder_spec(rev, Some(c), loads, 4) == reordered(rev, 0, true));
    assert(reorder_spec(rev, Some(c), loads, 4) =~= seq![b, a, c]);
    lemma_pin_moves_the_pinned_backend(rev, c, loads, 4);
    lemma_threshold(rev, c, loads, 4);
}

/// Proof test: the threshold is the difference itself.
#[cfg(verus_only)]
pub proof fn proof_test_threshold(loads: Seq<BackendSnapshot>)
    requires
        loads.len() == 3,
        loads[0].in_flight == 0,
        loads[1].in_flight == 1,
        loads[2].in_flight == 5,
{
    let a = BackendId { index: 0 };
    let b = BackendId { index: 1 };
    let c = BackendId { index: 2 };
    let list = seq![a, b, c];
    assert(found(list, c) == 2) by {
        reveal_with_fuel(position, 5);
    }
    assert(least_busy(list, loads) == 0) by {
        reveal_with_fuel(least_load, 4);
    }
    // `c` has 5 more in flight than `a`: it spills at 4 and at 5, and is
    // kept at 6.
    assert(outcome_spec(list, Some(c), loads, 4) == PinOutcome::Spilled);
    assert(outcome_spec(list, Some(c), loads, 5) == PinOutcome::Spilled);
    assert(outcome_spec(list, Some(c), loads, 6) == PinOutcome::Kept);
    lemma_moved_result(list, 2, false);
    assert(reorder_spec(list, Some(c), loads, 6) == reordered(list, 2, false));
    assert(reorder_spec(list, Some(c), loads, 6) =~= seq![c, a, b]);
    lemma_threshold(list, c, loads, 5);
    lemma_threshold(list, c, loads, 6);
}

/// Proof test: no pin, a backend the router left out, and an empty list.
#[cfg(verus_only)]
pub proof fn proof_test_new_and_unavailable(loads: Seq<BackendSnapshot>)
    requires
        loads.len() == 3,
        loads[0].in_flight == 0,
        loads[1].in_flight == 1,
        loads[2].in_flight == 5,
{
    let a = BackendId { index: 0 };
    let b = BackendId { index: 1 };
    let c = BackendId { index: 2 };
    let list = seq![a, b, c];
    assert(outcome_spec(list, None, loads, 4) == PinOutcome::New);
    assert(reorder_spec(list, None, loads, 4) =~= list);
    let two = seq![a, c];
    assert(found(two, b) == -1) by {
        reveal_with_fuel(position, 4);
    }
    assert(outcome_spec(two, Some(b), loads, 4) == PinOutcome::Unavailable);
    lemma_pin_absent_is_unavailable(two, b, loads, 4);
    assert(reorder_spec(two, Some(b), loads, 4) =~= two);
    let none = Seq::<BackendId>::empty();
    assert(found(none, a) == -1);
    assert(outcome_spec(none, Some(a), loads, 4) == PinOutcome::Unavailable);
}

/// Proof test: the lemmas that make the result a permutation apply to a list
/// that names no backend twice, whatever the pin does.
#[cfg(verus_only)]
pub proof fn proof_test_same_backends(loads: Seq<BackendSnapshot>)
    requires
        loads.len() == 3,
        loads[0].in_flight == 0,
        loads[1].in_flight == 1,
        loads[2].in_flight == 5,
{
    let a = BackendId { index: 0 };
    let b = BackendId { index: 1 };
    let c = BackendId { index: 2 };
    let list = seq![a, b, c];
    assert(list.len() == 3 && list[0] == a && list[1] == b && list[2] == c);
    assert(forall|i: int, j: int|
        0 <= i < j < list.len() ==> #[trigger] list[i] != #[trigger] list[j]);
    lemma_pin_never_adds(list, Some(b), loads, 4);
    lemma_pin_never_removes(list, Some(b), loads, 4);
    lemma_pin_keeps_backends_distinct(list, Some(b), loads, 4);
    lemma_pin_keeps_backends_distinct(list, Some(c), loads, 4);
    lemma_pin_keeps_backends_distinct(list, None, loads, 4);
}

} // verus!

#[cfg(test)]
mod tests {
    use super::{PinOutcome, SESSION_REASON, apply_pin};
    use crate::failover::{BackendId, Candidate};
    use crate::routing::{BackendSnapshot, BreakerState};

    /// A candidate for backend `index`.
    fn candidate(index: usize) -> Candidate {
        Candidate {
            backend: BackendId { index },
            reason: format!("router {index}"),
        }
    }

    /// A snapshot with the given in-flight counts, all available.
    fn snapshot(in_flight: &[usize]) -> Vec<BackendSnapshot> {
        in_flight
            .iter()
            .enumerate()
            .map(|(index, &count)| BackendSnapshot {
                name: format!("backend {index}"),
                models: vec![],
                available: true,
                in_flight: count,
                breaker: BreakerState::Closed,
            })
            .collect()
    }

    /// The backend indexes of a candidate list, in order.
    fn order(list: &[Candidate]) -> Vec<usize> {
        list.iter().map(|c| c.backend.index).collect()
    }

    /// The backends of a list, sorted, to compare sets.
    fn backends(list: &[Candidate]) -> Vec<usize> {
        let mut found = order(list);
        found.sort_unstable();
        found
    }

    #[test]
    fn a_session_stays_on_its_backend() {
        let (out, outcome) = apply_pin(
            vec![candidate(0), candidate(1), candidate(2)],
            Some(BackendId { index: 1 }),
            &snapshot(&[0, 1, 0])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::Kept);
        assert_eq!(order(&out), vec![1, 0, 2]);
        assert_eq!(out[0].reason, SESSION_REASON);
        // The other reasons are the router's.
        assert_eq!(out[1].reason, "router 0");
        assert_eq!(out[2].reason, "router 2");
    }

    #[test]
    fn the_first_request_of_a_session_changes_nothing() {
        let (out, outcome) = apply_pin(
            vec![candidate(0), candidate(1)],
            None,
            &snapshot(&[0, 1])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::New);
        assert_eq!(order(&out), vec![0, 1]);
        assert_eq!(out[0].reason, "router 0");
    }

    #[test]
    fn a_pinned_backend_that_is_not_a_candidate_changes_nothing() {
        // `b` is left out because its breaker is open, so the router's list
        // holds `a` and `c` only.
        let (out, outcome) = apply_pin(
            vec![candidate(0), candidate(2)],
            Some(BackendId { index: 1 }),
            &snapshot(&[0, 9, 0])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::Unavailable);
        assert_eq!(order(&out), vec![0, 2]);
        assert_eq!(out[0].reason, "router 0");
    }

    #[test]
    fn a_pinned_backend_far_busier_spills_to_the_end() {
        let (out, outcome) = apply_pin(
            vec![candidate(0), candidate(1)],
            Some(BackendId { index: 0 }),
            &snapshot(&[5, 1])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::Spilled);
        assert_eq!(order(&out), vec![1, 0]);
        // A spilled backend keeps the router's reason.
        assert_eq!(out[1].reason, "router 0");
    }

    #[test]
    fn a_spilled_backend_that_is_not_first_moves_to_the_end() {
        let (out, outcome) = apply_pin(
            vec![candidate(0), candidate(1), candidate(2)],
            Some(BackendId { index: 1 }),
            &snapshot(&[0, 9, 0])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::Spilled);
        assert_eq!(order(&out), vec![0, 2, 1]);
        assert_eq!(out[2].reason, "router 1");
    }

    #[test]
    fn a_pinned_backend_a_little_busier_is_kept() {
        let (out, outcome) = apply_pin(
            vec![candidate(1), candidate(0)],
            Some(BackendId { index: 0 }),
            &snapshot(&[4, 1])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::Kept);
        assert_eq!(order(&out), vec![0, 1]);
    }

    #[test]
    fn the_threshold_is_reached_at_exactly_four_more_in_flight() {
        let list = || vec![candidate(0), candidate(1)];
        let pin = Some(BackendId { index: 0 });
        // A difference of 3 is below the threshold: kept.
        let (out, outcome) = apply_pin(list(), pin, &snapshot(&[4, 1])[..], 4);
        assert_eq!(outcome, PinOutcome::Kept);
        assert_eq!(order(&out), vec![0, 1]);
        // A difference of 4 is the threshold: spilled.
        let (out, outcome) = apply_pin(list(), pin, &snapshot(&[5, 1])[..], 4);
        assert_eq!(outcome, PinOutcome::Spilled);
        assert_eq!(order(&out), vec![1, 0]);
        // The threshold counts from the least busy candidate, not the first.
        let (out, outcome) = apply_pin(
            vec![candidate(0), candidate(1), candidate(2)],
            pin,
            &snapshot(&[6, 3, 2])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::Spilled);
        assert_eq!(order(&out), vec![1, 2, 0]);
    }

    #[test]
    fn a_pin_that_is_already_in_place_stays_there() {
        // First already: kept, with the session reason.
        let (out, outcome) = apply_pin(
            vec![candidate(0), candidate(1)],
            Some(BackendId { index: 0 }),
            &snapshot(&[1, 1])[..],
            4,
        );
        assert_eq!(outcome, PinOutcome::Kept);
        assert_eq!(order(&out), vec![0, 1]);
        assert_eq!(out[0].reason, SESSION_REASON);
        // The only candidate: kept while it is within the threshold.
        let (out, outcome) = apply_pin(
            vec![candidate(3)],
            Some(BackendId { index: 3 }),
            &snapshot(&[0])[..],
            1,
        );
        assert_eq!(outcome, PinOutcome::Kept);
        assert_eq!(order(&out), vec![3]);
        // A threshold of zero reaches the one candidate too: it spills, and
        // being alone its place does not change.
        let (out, outcome) = apply_pin(
            vec![candidate(3)],
            Some(BackendId { index: 3 }),
            &snapshot(&[0])[..],
            0,
        );
        assert_eq!(outcome, PinOutcome::Spilled);
        assert_eq!(order(&out), vec![3]);
        // An empty list offers nothing to pin to.
        let (out, outcome) = apply_pin(vec![], Some(BackendId { index: 0 }), &[][..], 4);
        assert_eq!(outcome, PinOutcome::Unavailable);
        assert!(out.is_empty());
    }

    #[test]
    fn the_result_always_offers_the_same_backends() {
        let lists: Vec<Vec<usize>> = vec![
            vec![],
            vec![0],
            vec![0, 1],
            vec![1, 0],
            vec![0, 1, 2],
            vec![2, 1, 0],
            vec![1, 2, 3, 0],
        ];
        let mut kept = 0;
        for list in &lists {
            for pin in [None, Some(0), Some(1), Some(2), Some(3)] {
                for threshold in [0usize, 1, 2, 4, 9] {
                    for counts in [[0usize, 0, 0, 0], [5, 1, 3, 0], [0, 9, 0, 9]] {
                        let candidates: Vec<Candidate> =
                            list.iter().map(|&i| candidate(i)).collect();
                        let (out, outcome) = apply_pin(
                            candidates,
                            pin.map(|index| BackendId { index }),
                            &snapshot(&counts)[..],
                            threshold,
                        );
                        let mut offered = list.clone();
                        offered.sort_unstable();
                        assert_eq!(out.len(), list.len(), "{list:?} {pin:?} {threshold}");
                        assert_eq!(backends(&out), offered, "{list:?} {pin:?} {threshold}");
                        let pinned_known = pin.is_some_and(|index| list.contains(&index));
                        assert_eq!(
                            outcome != PinOutcome::Unavailable,
                            pin.is_none() || pinned_known,
                            "{list:?} {pin:?} {threshold}"
                        );
                        for c in &out {
                            assert!(list.contains(&c.backend.index));
                        }
                        if pinned_known {
                            let index = pin.unwrap();
                            match outcome {
                                PinOutcome::Kept => {
                                    kept += 1;
                                    assert_eq!(out[0].backend.index, index);
                                    assert_eq!(out[0].reason, SESSION_REASON);
                                }
                                PinOutcome::Spilled => {
                                    let last = out.len() - 1;
                                    assert_eq!(out[last].backend.index, index);
                                    assert_eq!(out[last].reason, format!("router {index}"));
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        // The sweep really exercised a kept and a spilled pin.
        assert!(kept > 100, "{kept}");
    }
}
