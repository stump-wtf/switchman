# Design: Request Routing

## Context

[ADR-0005](../../../adrs/ADR-0005-pluggable-routing-returns-ordered-candidates.md) makes
a router a pure function returning ordered candidates;
[ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-first-content-byte.md) confines
failover to the time before the first content byte. [SPEC-0001](spec.md) specifies both
for the `/v1/chat/completions` proxy. Everything that decides lives in the pure,
synchronous decision core (ADR-0001); the async shell moves bytes and clocks.

Constraints: the core cannot be interrupted mid-computation, so timeouts arrive as
events; SSE is the core workload, so commit depends on what a frame means, not when it
arrives; labels come from [SPEC-0003](../classification/spec.md) and policy
([SPEC-0002](../policy-evaluation/spec.md)) may rewrite the candidate list.

## Goals / Non-Goals

### Goals

- One ordered candidate list per request, with reasons, from a pure router.
- A four-state machine whose transitions are pure and testable without a runtime.
- Commit exactly on the first content or tool-call delta.
- Failover, retry budget, circuit breaker and attempt timeout confined to `Attempting`.
- Errors after commit reach the client unchanged.

### Non-Goals

- Mid-stream failover, prefix continuation, response stitching (rejected in ADR-0002).
- Inferring a backend's cost weight automatically; the operator sets it.
- Per-client rate limiting, multi-user authentication.

## Decisions

### Router returns an owned ordered list

**Choice**: a router is a function from (request view, labels, health snapshot) to an
owned list of candidates, each a backend identifier plus a reason string.

**Rationale**: a finite, owned, ordered list is testable, serializable to a trace
attribute and rewritable by policy.

**Alternatives considered**:
- A future-returning trait: rejected, the core has no futures.
- A single winner plus a fallback function: rejected, it hides the failover order from
  policy and from the trace.
- An iterator pulled by the state machine: rejected, policy must see the whole list.

### Least-in-flight reserves in the same step as the snapshot

**Choice**: the shell keeps one in-flight count per backend. With the least-in-flight
router it takes a short lock, copies the counts, calls the router, adds one to the first
candidate and releases the lock. Policy runs afterwards. A guard value holds the
reservation and gives it back when dropped, so cancellation releases it too.

**Rationale**: the router is pure, so it cannot reserve. If the count only rises when the
attempt starts, every request routed in between reads the old value. Measured with 32
simultaneous requests over four equal backends and 2 ms between routing and the attempt:
counting at the start of the attempt sent all 32 to one backend, reserving with the
snapshot sent eight to each.

The router exists because the others do not spread load. With 16 overlapping requests
over four equal model servers, static priority and least-latency sent all 16 to the first
one (median time to first token 8.5 s and 9.1 s); least-in-flight sent four to each
(0.46 s).

**Alternatives considered**:
- Counting when the attempt starts: rejected, see the measurement above.
- Holding the lock through policy evaluation: rejected, one slow policy would stall every
  request.
- Asking the backend for its queue length: rejected for now; it needs a poller per server
  type, and the answer is stale by the time it is used.

### State machine is an enum and a pure step function

**Choice**: states `Routing`, `Attempting(n)`, `Committed(backend)`, `Done`. The core
maps (state, event, guard snapshot) to (state, effect). Events: candidates ready,
frame, attempt failed, timeout, client cancelled, completed. Effects: connect, forward,
respond with error, cancel.

**Rationale**: the committed-backend invariant becomes structural: no arm for a
`Committed` state yields connect. Verus can check the pure step function.

**Alternatives considered**:
- An async loop in the shell with the states as variables: rejected, the invariant
  would rest on discipline.
- Typestate on the stream type: rejected as the primary mechanism; the shell would
  carry two stream types and the policy rewrite point gets awkward.

### Frame meaning decides commit

**Choice**: the shell classifies each SSE frame as keepalive, role-only, content
delta, tool-call delta, usage, error or end marker. Reasoning text is a content delta.
Only content and tool-call deltas commit. Frames that arrive before commit are held,
then forwarded in order at commit or discarded on failover.

**Rationale**: OpenAI-compatible backends open with a role-only delta. Committing on
the first byte would pin the request to a backend that then dies on a keepalive;
committing on text only would delay commit for tool-call responses.

**Alternatives considered**:
- Forwarding role-only and keepalive frames immediately: rejected. It contradicts
  ADR-0002, shows the client a frame from an abandoned backend, and sends a `200`
  status that rules out an error response when every candidate fails.

### Guards are pure functions over a snapshot

**Choice**: breaker state, remaining budget and the attempt timeout are read into a
snapshot. The step function consults it only while attempting. Recordings that feed
the breaker and EWMA are returned as effects.

**Rationale**: the shell owns shared state and the clock; the core owns the rules. No
lock is held while deciding, except the short one that least-in-flight needs to route and
reserve in one step.

### Terminal error is a sentinel variant

**Choice**: `CandidatesExhausted { attempts }`, beside `BudgetExhausted`,
`PolicyDenied`, `UpstreamAfterCommit` and `ClientCancelled`.

**Rationale**: clients and traces must tell "nobody answered" from "policy said no",
and the failover record is what [SPEC-0004](../decision-tracing/spec.md) exports.

**Alternatives considered**:
- A generic upstream error: rejected, it loses the per-attempt reasons.

## Architecture

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Shell (axum)
    participant M as Core state machine
    participant P as Policy (SPEC-0002)
    participant B1 as Backend a
    participant B2 as Backend b

    C->>S: POST /v1/chat/completions
    S->>S: auth, body limit, request view, classify
    S->>M: candidates = router(view, labels, health)
    M-->>S: hand list to policy
    S->>P: evaluate(view, labels, candidates)
    P-->>S: allow + final candidates
    S->>M: final candidates
    M-->>S: Routing -> Attempting(0), connect a
    S->>B1: request
    B1-->>S: role-only frame, then reset
    S->>M: frame(role-only), attempt failed
    M-->>S: Attempting(1), connect b
    S->>B2: request
    B2-->>S: content delta
    S->>M: frame(content)
    M-->>S: Committed(b), forward
    S->>C: frames until Done
```

1. **Shell, before routing**: authentication, body limit, parse into the content-free
   request view, run classifiers.
2. **Router** (core, pure): ordered candidates with reasons.
3. **Policy**: allow, deny or rewrite the list.
4. **State machine** (core, pure): walk the list, consulting guards only while
   attempting.
5. **Shell, upstream**: connect, classify frames, forward, apply guard recordings.
   After commit it is a byte pipe that still parses frames, for tracing only.

Non-streaming responses take the same path: nothing is forwarded until the first
body byte, and an error status before that is an attempt failure.

## Risks / Trade-offs

- **Commit followed by upstream failure**: the client gets a truncated stream. Accepted per ADR-0002; the failure is traced and passed through.
- **Silence before commit**: the client sees no bytes while a model loads or a long prompt is prefilled, so its idle timeout must allow for that. Accepted per ADR-0002.
- **Stale EWMA snapshot**: a router may prefer a backend that just slowed down. Mitigation: the snapshot is refreshed per request and the attempt timeout bounds the cost.
- **In-flight counts see only this proxy**: requests that reach a backend by another path are not counted, so a backend shared with other clients looks idler than it is. Accepted.
- **A backend that fails fast looks idle**: its count stays near zero, so least-in-flight tries it first every time. In a test with one such backend and no circuit breaker, every request needed a failover. Mitigation: the router omits backends whose breaker is open.
- **Loopback-only without a token**: LAN users must set a token. Accepted.

## Migration Plan

Greenfield; nothing to migrate.

## Open Questions

- Can least-in-flight and capability match be combined? Exactly one router runs per request, so least-in-flight may put a backend first that does not serve the requested tools, while [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) says such a backend is never a candidate. Filtering by capability before any router runs would settle both.
- Where should least-latency place a backend without observations? At the median, as specified, it ties with the first backend observed and is never tried: three consecutive bursts all went to one backend of four. Placing unobserved backends first would fix that.
- Is the retry budget per request or per candidate? This specification has one budget and a `budget_exhausted` reason; the core machine counts retries per candidate and ends in `Exhausted`. The core also has no event yet for a skipped candidate or a client disconnect.
- Defaults for the attempt timeout, attempts per request and in-flight cap: the configuration specification ([SPEC-0006](../configuration/spec.md)) owns the keys; this specification fixes only that they exist.
- What should a cost weight represent by default for local backends, which have no monetary price? The operator sets it today; the OpenTelemetry attempt traces may later suggest it.
- Is a client-supplied `traceparent` trusted or always replaced? Belongs to [SPEC-0004](../decision-tracing/spec.md).
