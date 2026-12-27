# Design: Request Routing

## Context

[ADR-0005](../../../adrs/ADR-0005-pluggable-routing-returns-ordered-candidates.md) makes
a router a pure function returning ordered candidates;
[ADR-0009](../../../adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin.md) lets
a session pin reorder that list;
[ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md) confines
failover to the time before commit. [SPEC-0001](spec.md) specifies all three
for every protocol adapter. Everything that decides lives in the pure,
synchronous decision core (ADR-0001); the async shell moves bytes and clocks.

Constraints: the core cannot be interrupted mid-computation, so timeouts arrive as
events; SSE is the core workload, so commit depends on what a frame means, not when it
arrives; labels come from [SPEC-0003](../classification/spec.md) and policy
([SPEC-0002](../policy-evaluation/spec.md)) decides which backends a request may use.

## Goals / Non-Goals

### Goals

- One ordered candidate list per request, with reasons, from a pure router.
- Keep a session on the backend that holds its prompt cache, without letting the pin
  override the router when that backend is much busier or fail a request.
- A four-state machine whose transitions are pure and testable without a runtime.
- Commit exactly when the first content arrives, the backend answers with an error of its
  own, or a request that is not safe to repeat is sent.
- Eligibility decided once, before any router runs, so no router can offer a backend that
  cannot serve the request.
- Failover, retries and attempt timeout confined to `Attempting`.
- Errors after commit reach the client unchanged.

### Non-Goals

- Mid-stream failover, prefix continuation, response stitching (rejected in ADR-0002).
- Inferring a backend's cost weight automatically; the operator sets it.
- Per-client rate limiting, multi-user authentication.

## Decisions

### Router returns an owned ordered list

**Choice**: a router is a function from (request view, labels, health snapshot) to an
owned list of candidates, each a backend identifier plus a reason string.

**Rationale**: a finite, owned, ordered list is testable and serializable to a trace
attribute.

**Alternatives considered**:
- A future-returning trait: rejected, the core has no futures.
- A single winner plus a fallback function: rejected, it hides the failover order from the
  trace.
- An iterator pulled by the state machine: rejected, the trace records the whole list.

### Eligibility is decided before any router runs

**Choice**: one pure function in the core takes the configured backends, the ones policy
permits, the request view and the snapshot, and returns the eligible backends plus a
reason for each one left out. The router then gets a snapshot of the eligible ones only.

**Rationale**: exactly one router runs per request. A capability check inside the
capability match router would be missing from the other four, while
[ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) says an MCP
backend that lacks the called tool is never a candidate. The same holds for availability,
and for the model: a chat backend that does not list the request's `model` can never serve
it, so a request for a model nobody serves fails once, with `model_not_found`, instead of
spending an attempt on every backend.
Giving the router only eligible backends makes the rule structural.

Policy has to come first for balancing to work. In a model of 32 simultaneous requests
over four equal backends, with a policy that permits two of them, least-in-flight gave
those two 16 requests each when policy ran before it. When policy edited the routed list
afterwards the split was 24 and 8, because every request that had picked a forbidden
backend moved to the same next one.

**Alternatives considered**:
- Policy edits the routed list: rejected, see the measurement above and
  [SPEC-0002](../policy-evaluation/design.md).
- Treating an unknown capability as missing: rejected. One failed listing would take an MCP
  backend out for every tool call.
- Comparing the tools of a chat request with tool listings: rejected. The client runs the
  tools it defines, while a listing names tools the backend's server runs. A coding agent
  that sends its own tools would be refused by every backend that has a listing.
- Letting each router check: rejected, five copies of the same rule.

### Least-latency tries unobserved backends first

**Choice**: a backend without a latency average goes to the front, in static priority
order. The average is set and updated by the time from the start of an attempt to its first
content. Commit is not the measure: a tool call commits when it is sent, long before the
backend has shown how fast it is.

**Rationale**: every backend has to be tried once before latencies can be compared. In a
model of seven bursts over four backends, placing unobserved ones at the median sent all
seven to the first backend, although it was the slowest: with one observation the median
is that observation, so all four tie, and the tie goes to the first backend again. Placing
them first tried each backend once and then stayed on the fastest.

**Alternatives considered**:
- Placing them at the median: rejected, see above.
- Placing them last: rejected, they would only be tried after a failure.
- Trying one at random: rejected, a router is a pure function.

### Least-in-flight reserves in the same step as the snapshot

**Choice**: the shell keeps one in-flight count per backend. With the least-in-flight
router it takes a short lock, copies the counts, finds the eligible backends, calls the
router, applies the session pin, adds one to the first candidate and releases the lock. Policy has already run. A
guard value holds the reservation and gives it back when dropped, so cancellation
releases it too.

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
- Asking the backend for its queue length: rejected for now; it needs a poller per server
  type, and the answer is stale by the time it is used.

### A session pin reorders the router's list

**Choice**: after the router returns its list, a pure function in the core moves the
session's pinned backend to the front, or to the end when it has at least
`session.spill_in_flight` more requests in flight than the least busy candidate. The pin
is written when an attempt commits. The table is in memory, bounded in size and age.

**Rationale**: a backend keeps the prompt cache of the sessions it served, so a session
that moves pays a re-prefill of its whole history. Applying the pin after the router
keeps the router pure and unaware of sessions, and a pin that only reorders can neither
fail a request nor offer a backend that eligibility left out.
[ADR-0009](../../../adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin.md) has
the full argument.

**Alternatives considered**:
- A hard pin that makes the pinned backend the only eligible one: rejected, it ignores
  load and needs a second rule for a backend that is down. Task ownership keeps that
  shape because a task exists on one backend; a cache is only a hint.
- Consistent hashing over the backends: rejected, it says where a session should go, not
  where its cache is, and after a failover it would send every later turn back to be
  re-prefilled.
- No pinning: rejected, a session would move whenever the in-flight counts move, and
  after a failover nothing would remember where it was served.

### State machine is an enum and a pure step function

**Choice**: states `Routing`, `Attempting(n)`, `Committed(backend)`, `Done`, and two
functions in the core. A request is in `Routing` while the shell classifies it, evaluates
policy and routes. `start` ends that: it takes the candidates and the retries per candidate
and returns `Attempting(0)`, or `Done` when there are no candidates. `step` takes those plus
a state and an event and returns the next
state, or nothing when the state does not accept the event. The remaining retries are part
of `Attempting`. The events are:

| Event | Meaning |
|---|---|
| `UpstreamError` | The attempt failed: connection, timeout, error status or error frame. After commit, the stream broke |
| `Commit` | No other backend may serve the request: the first content arrived, the backend answered with an error of its own, or sending starts and the request is not safe to repeat |
| `Completed` | The upstream finished the response |
| `Skipped` | The breaker was open when the attempt would have started. Accepted only while attempting |

The shell acts on the state it lands in: `Attempting(n)` connects to candidate `n`,
`Committed` releases the held frames, `Done` ends the request. Role-only and keepalive
frames never reach the machine.

**Rationale**: the committed-backend invariant becomes structural: no arm for a
`Committed` state leads back to an attempt. The proofs in `switchman-core` cover whole
event sequences, not single steps.

**Alternatives considered**:
- An async loop in the shell with the states as variables: rejected, the invariant
  would rest on discipline.
- Typestate on the stream type: rejected as the primary mechanism; the shell would
  carry two stream types.
- An event for a client disconnect: rejected. The machine has nothing to decide once the
  client is gone, and a machine that is no longer driven cannot start an attempt.
- Returning an effect beside the state: rejected, it would repeat what the state says.

### One event for every cause of commit

**Choice**: the shell reports `Commit` for each of the three causes. The core does not learn
which one it was; the shell records the cause on the trace.

**Rationale**: what follows from a commit is the same in all three cases, so one event and
one set of proofs cover them. Repeating the event is harmless: in `Committed` it changes
nothing, so a request that committed when it was sent needs no special case when its content
arrives.

Sending counts as a commit because a retry could repeat the work. Driven through the core on
`main` with one retry, a backend that does the work
and then drops the connection ran it three times under the normal rule: twice itself and once
on the next backend. With commit on sending it ran once and the client got the error. A
backend that refuses the connection is failed over in both cases.

**Alternatives considered**:
- One event per cause: rejected, the core would have three events with the same transition.
- No failover at all for these requests: rejected, a stopped agent or tool server is the most
  common failure and nothing has been sent to it yet.
- Repeating after a `503` or `429`: open, see below. Neither proves that nothing was done.
- Relying on the backend to detect duplicates: rejected, A2A only says that agents may do so.

### Frame meaning decides commit

**Choice**: the shell classifies each SSE frame as keepalive, role-only, content
delta, tool-call delta, usage, error or end marker. Reasoning text is a content delta.
Of these, only content and tool-call deltas commit. Frames that arrive before commit are held,
then forwarded in order at commit or discarded on failover.

**Rationale**: OpenAI-compatible backends open with a role-only delta. Committing on
the first byte would pin the request to a backend that then dies on a keepalive;
committing on text only would delay commit for tool-call responses.

**Alternatives considered**:
- Forwarding role-only and keepalive frames immediately: rejected. It contradicts
  ADR-0002, shows the client a frame from an abandoned backend, and sends a `200`
  status that rules out an error response when every candidate fails.

### Retries are counted per candidate

**Choice**: one setting, retries per candidate. The machine carries the count and resets it
when it moves on.

**Rationale**: this is what the core does, and the proofs bound the attempts of a whole
request by candidates × (retries + 1). A bound per request follows from it, so a second
budget would add a setting and an outcome without limiting anything new.

**Alternatives considered**:
- One budget per request: rejected. A first candidate that keeps failing would spend the
  attempts the healthy ones need.

### The shell reports guards as events

**Choice**: the shell owns the breakers and the clock. It reads the breaker before each
attempt and reports an open one as `Skipped`; it reports a timeout as `UpstreamError`. It
updates the breakers when an attempt ends and the latency average when its first content
arrives, through pure rules in the core. Landing in `Committed` is not a success by itself:
a tool call commits before the backend has done anything.

**Rationale**: the shell owns shared state and the clock; the core owns the rules. No
lock is held while deciding, except the short one that least-in-flight needs to route and
reserve in one step.

### Terminal error is a sentinel variant

**Choice**: `CandidatesExhausted { attempts }`, beside `ModelNotFound`, `NoEligibleBackend { reasons }`,
`Overloaded`, `PolicyDenied`, `UpstreamAfterCommit` and `ClientCancelled`. For a chat request each one that reaches the client is written in OpenAI's error form, with the status and code of the requirement "Chat Errors in the OpenAI Form" in [SPEC-0001](spec.md).

**Rationale**: clients and traces must tell "nobody answered" from "policy said no",
and the failover record is what [SPEC-0004](../decision-tracing/spec.md) exports. The
four chat cases are kept apart because they mean different things to a client: `404`
says the model name is wrong everywhere, `503 no_eligible_backend` says the backends
that serve it are all ineligible, `502` says they were tried and failed, and `503
overloaded` says switchman itself is full.

**Alternatives considered**:
- A generic upstream error: rejected, it loses the per-attempt reasons.

## Architecture

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Shell (axum)
    participant P as Policy (SPEC-0002)
    participant M as Core routing and state machine
    participant B1 as Backend a
    participant B2 as Backend b

    C->>S: POST /v1/chat/completions
    S->>S: auth, body limit, request view, classify
    S->>P: evaluate(view, labels)
    P-->>S: allow + permitted backends
    S->>M: route(view, labels, permitted, snapshot)
    M-->>S: eligible backends in order: a, b
    S->>M: apply the session pin, if the request has one (ADR-0009)
    M-->>S: the same backends, reordered or unchanged
    Note over S,M: the request is in Routing until here
    S->>M: start(candidates, retries = 0)
    M-->>S: Attempting(0)
    S->>B1: request
    B1-->>S: role-only frame (held), then reset
    S->>M: step(UpstreamError)
    M-->>S: Attempting(1)
    S->>S: discard frames held from a
    S->>B2: request
    B2-->>S: content delta
    S->>M: step(Commit)
    M-->>S: Committed(b)
    S->>C: frames until Done
```

1. **Shell, before routing**: authentication, body limit, parse into the content-free
   request view, run classifiers.
2. **Policy** (core, pure): allow or deny, and the backends the request may use.
3. **Routing** (core, pure): find the eligible backends, let the router order them, then let
   a session pin reorder them ([ADR-0009](../../../adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin.md)).
4. **State machine** (core, pure): walk the list.
5. **Shell, upstream**: check the breaker, connect, classify frames, forward, record the outcome.
   After commit it is a byte pipe that still parses frames, for tracing only.

Non-streaming responses take the same path: nothing is forwarded until the first
body byte, and an error status before that is an attempt failure.

## Risks / Trade-offs

- **Commit followed by upstream failure**: the client gets a truncated stream. Accepted per ADR-0002; the failure is traced and passed through.
- **Silence before commit**: the client sees no bytes while a model loads or a long prompt is prefilled, so its idle timeout must allow for that. Accepted per ADR-0002.
- **Stale EWMA snapshot**: a router may prefer a backend that just slowed down. Mitigation: the snapshot is refreshed per request and the attempt timeout bounds the cost.
- **In-flight counts see only this proxy**: requests that reach a backend by another path are not counted, so a backend shared with other clients looks idler than it is. Accepted.
- **A backend that fails fast looks idle, and unobserved**: its count stays near zero and it never gets a latency average, so least-in-flight and least-latency both try it first every time. In a test with one such backend and no circuit breaker, every request needed a failover. Mitigation: a backend whose breaker is open is not eligible.
- **Least-latency does not revisit a slow backend**: an average moves only when the backend is used, so one slow first answer (a model load) can keep it last until the others slow down. Accepted; least-in-flight does not have this problem.
- **The token estimate is rough**: a request close to a backend's context length can be left out although it would fit. Accepted; the trace shows `context_length` as the reason.
- **The core cannot tell a due attempt from a running one**: it would accept `Skipped` in both cases. The shell must report a skip only instead of an attempt, never during one.
- **Loopback-only without a token**: LAN users must set a token. Accepted.
- **A session waits for a busy backend**: below `session.spill_in_flight` the pinned backend stays first even when it is busier than another, so the request waits for its cache. Accepted; from the threshold on the pin spills and the session is re-prefilled once.

## Migration Plan

Greenfield; nothing to migrate.

## Open Questions

- Should there be a time limit for the first response to a request that committed when it was sent? A tool server that accepts the call and never answers holds the request until the client gives up. A limit could only return an error, not fail over.
- Should a `503` or `429` to a request that is not safe to repeat allow failover? Usually the backend did nothing, but the status does not prove it. Today it goes to the client.
- Whether an A2A or MCP request can have a session: the pin key names the request's `model`, which those requests do not have, so a request without one has no key to look up.
- What should a cost weight represent by default for local backends, which have no monetary price? The operator sets it today; the OpenTelemetry attempt traces may later suggest it.
- Is a client-supplied `traceparent` trusted or always replaced? Belongs to [SPEC-0004](../decision-tracing/spec.md).
