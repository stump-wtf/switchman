---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
extends: [ADR-0001]
---

# ADR-0002: Fail over only before commit

## Context and Problem Statement

A client request is offered to several backends in order. When an attempt fails,
should switchman try the next backend? Before anything has reached the client the
answer is clearly yes. Once a streamed response is under way, a retry means either
discarding what the client already has or joining two backends' outputs into one
message. Where is the line, and what may happen on each side of it?

## Decision Drivers

* A response the client received must be one backend's response, unmodified.
* Duplicate tool calls or a truncated prefix are worse than a visible error.
* A request that is not safe to repeat must not run twice because switchman tried
  again.
* Local backends fail often enough (model loading, OOM) that failover before any
  output is essential.
* The rule must be simple enough to state as an invariant in the decision core.

## Considered Options

* Fail over only before commit
* Fail over anywhere, with stream stitching
* Retry at tool-call boundaries with prefix continuation
* No failover

## Decision Outcome

Chosen option: "Fail over only before commit", because it is the
only option whose correctness a client can rely on without the router rewriting
the message.

### States

The request's upstream progress is one of four states:

* `Routing`: the candidates are not known yet. When they are, the request moves to
  `Attempting` the first one, or to `Done` if there is none.
* `Attempting(n)`: trying candidate `n`; nothing forwarded to the client.
* `Committed(backend)`: only `backend` may serve the request from here on.
* `Done`: the response is finished or the request has failed.

Failover (move to the next candidate, or give up) is legal only in `Attempting`.
The retry budget, the circuit breaker and the per-attempt timeout can end or skip an
attempt only in `Attempting`:

* The retry budget is a number of retries per candidate. A failed attempt is repeated
  on the same candidate while retries are left, then the next candidate starts with a
  full budget, so a request makes at most candidates x (retries + 1) attempts.
* A candidate whose breaker is open when its attempt would start is skipped.
  Routers see the breaker earlier too, as availability in the health snapshot
  (ADR-0005).
* The timeout turns a silent attempt into a failed one.

### Invariant

Once a request is `Committed(backend)`, the backend that produces the bytes
forwarded to the client never changes, for the rest of the request. Any error
after commit, from the backend or the network, is passed through to the client
(the SSE stream ends with an error event, or the connection drops); the router
starts no new attempt and selects no new candidate.

### Commit

Commit is the moment after which no other backend may serve the request. It has three
causes, and whichever comes first commits:

| Cause | When | Why no other backend may follow |
|---|---|---|
| Content | The first content or tool-call delta arrives, or the first body byte of a successful response that is not streamed | The client must get one backend's response |
| Answer | The backend answers with an error of its own, such as a `400` that rejects an invalid request | The request has been answered |
| Sending | switchman starts to send a request that is not safe to repeat | The backend may already act on it |

The core sees all three as one event, `Commit`. States, transitions and proofs do not depend
on the cause. The protocol adapter says what a request, a frame or an error response means
(ADR-0008), and the cause is recorded on the trace (ADR-0007).

### Content

Content means a **content delta or tool-call delta**, not the first SSE frame. A reasoning
delta (`reasoning_content` or `reasoning`) is a content delta: reasoning models send it
before any answer text, and a client that has seen one backend's reasoning must not get
another backend's answer. Role-only frames and keepalive frames do not commit.

Nothing reaches the client before commit. Pre-commit frames are held, released in
order at commit and discarded on failover. The client therefore never receives a
role frame from a backend that is then abandoned, and a request that exhausts its
candidates can still return an HTTP error status.

### Requests that are not safe to repeat

A chat completion is safe to repeat: the model only produces text, and the tools a
request defines are run by the client, so sending it twice has no effect beyond the
response. The chat adapter therefore marks every request as safe to repeat (ADR-0008),
and chat commits on content or on the backend's own error answer, never on sending.

Commit on sending exists for a request that an adapter marks as not safe to repeat.
For such a request switchman commits when it starts to send on an established
connection. A backend that cannot be connected to is still passed over. Every later
failure goes to the client, which alone can decide whether to try again.

### Consequences

* Good, because the invariant is one sentence and checkable in the core.
* Good, because a client can treat the stream as coming from exactly one model.
* Bad, because a backend that dies mid-stream yields a broken response instead
  of a transparent retry.
* Bad, because the client sees no bytes, not even keepalives, until the first
  content delta. Its idle timeout has to cover model loading and a long prefill.
* Neutral, because role and keepalive frames are still parsed; the protocol
  adapter must classify frames (ADR-0008).

### Confirmation

* The state machine in `switchman-core` is a pure function from (state, event) to the
  next state and carries a Verus specification that no event sequence takes
  `Committed(b)` to `Attempting(n)` or `Committed(b')`, and that the outcome of a
  committed request names `b`.
* SPEC-0001 requires a test for each transition in the diagram below, including
  "error after commit passes through".

## Pros and Cons of the Options

### Fail over only before commit

* Good, because the output is always one backend's, byte for byte.
* Good, because the retry budget and breaker are consulted in one place.
* Bad, because long generations lose the work done before a mid-stream failure.

### Fail over anywhere, with stitching

On a mid-stream failure, open a stream to the next backend, feed it the partial
output as context and append its reply.

* Good, because a flaky backend does not fail a long request.
* Bad, because the continuation depends on the second backend accepting a
  partial assistant message, which differs between vLLM, Ollama and llama.cpp.
* Bad, because token counts and usage from two backends must be combined, and
  cost reporting (ADR-0007) becomes an estimate.
* Bad, because tool-call arguments split across backends cannot be joined safely.
* Bad, because the maintainer tried this direction and withdrew it: each caveat
  needs a special case.

### Retry at tool-call boundaries with prefix continuation

Commit per tool call; between tool calls, retry the remainder.

* Good, because tool-call boundaries are natural cut points.
* Bad, because plain text answers have no such boundary, so most traffic gets no
  benefit.
* Bad, because the second backend must reproduce the prefix exactly or the client
  sees a contradiction.
* Bad, because it still requires prefix continuation and its compatibility
  problems.

### No failover

* Good, because there is no state machine at all.
* Bad, because a single loaded or crashed model makes the router useless until
  someone changes the config, which defeats the purpose of a router.

## Architecture Diagram

```mermaid
stateDiagram-v2
    [*] --> Routing
    Routing --> Attempting: candidates ordered, first candidate
    Routing --> Done: no candidate
    Attempting --> Attempting: failure or timeout before commit, retry or next candidate
    Attempting --> Attempting: breaker open, skip to next candidate
    Attempting --> Committed: first content, the backend's own error answer,<br/>or sending starts and the request is not safe to repeat
    Attempting --> Done: last candidate out of retries or skipped
    Attempting --> Done: upstream finished without any content
    Committed --> Done: stream finished
    Committed --> Done: error passes through to client
    Done --> [*]
```

## More Information

* The state machine lives in the decision core defined by ADR-0001; the shell
  feeds it events (`Commit`, `UpstreamError`, `Completed`, `Skipped`) and acts on the
  state it lands in (connect, forward, end).
* ADR-0005: routers return the ordered candidate list this state machine consumes.
* ADR-0007: each attempt is a span, and the reason each candidate was abandoned
  is a span attribute.
* SPEC-0001 (request-routing) specifies the requirements.
