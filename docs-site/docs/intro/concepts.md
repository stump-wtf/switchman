---
sidebar_position: 3
title: Concepts
description: The vocabulary and the mental model behind switchman's routing and failover.
---

# Concepts

switchman does one thing per request: it turns the client's chat request into
an ordered list of backends to try, tries them in order, and stops switching
the moment the answer begins. Everything below is vocabulary for the pieces of
that sentence.

## The path of a request

```mermaid
flowchart TD
    C([Client]) -->|"POST /v1/chat/completions"| T
    subgraph Transport["Transport (inbound controls)"]
        T[Bearer token] -->|ok| O[Origin rule]
        O -->|ok| F[In-flight cap]
        F -->|ok| L[Body size limit]
    end
    T -->|401| C
    O -->|403| C
    F -->|503| C
    L -->|413| C
    L --> A["Chat adapter<br/>reads the request view"]
    A -->|400| C
    A --> R
    subgraph Routing["Routing (one atomic step)"]
        R[Eligibility:<br/>serves the model? breaker open?] --> RT[Router orders the candidates]
        RT --> P[Session pin reorders]
        P --> RES[Reserve the first candidate]
    end
    RES --> AT[Attempt on a backend]
    AT -->|"content delta,<br/>tool-call delta,<br/>or first body byte"| CM{{Commit}}
    AT -->|"connect error, timeout,<br/>non-success status,<br/>error frame"| NX{Another attempt<br/>or candidate?}
    NX -->|yes| AT
    NX -->|no| TE["Terminal error<br/>404 / 502 / 503"]
    TE --> C
    CM --> PT["Pass through:<br/>held frames, then the backend's bytes unchanged"]
    PT --> C
```

1. **Transport.** The inbound controls run on every proxied route, in this
   order, before the adapter sees anything: bearer token (`401`), `Origin`
   header (`403`), the global in-flight cap (`503`, with `Retry-After: 1`) and
   the body size limit (`413`).
2. **Adapter.** The chat adapter parses the body into a *request view* and
   refuses a body it cannot read (`400`).
3. **Routing.** Under one lock, switchman filters the backends to the eligible
   ones, asks the configured router to order them, applies the session pin and
   reserves the first candidate.
4. **Attempts.** It sends the request to the candidate. Before commit, a
   failure moves on to the next attempt. If nothing is left, the client gets
   one terminal error naming every backend and why it was not used.
5. **Commit and pass-through.** The first real content commits the attempt.
   From then on the backend's bytes go to the client as they come, and
   nothing switches backends again.

## Vocabulary

| Term | Meaning |
|---|---|
| **Backend** | One model server, a `[[backends]]` table: a unique `name`, a base `url`, an optional `api_key` and the `models` it serves. The order of the tables is the static priority order. |
| **Model** | An entry in a backend's `models`. `name` is what clients send; `upstream` is what the backend is sent, when it differs. |
| **Request view** | What routing may know about a request: the model, whether it streams, message and tool counts, the session key and an estimate of the prompt size in tokens. It never holds message text. |
| **Eligible** | A backend that serves the request's model and whose circuit breaker is not open. The others are *rejected*, each with a reason (`not_served`, `breaker_open`). |
| **Router** | The function that orders the eligible backends. `static-priority` keeps configuration order; `least-in-flight` puts the backend with the fewest requests in flight first, ties in configuration order. Set with `routing.router`. |
| **Candidate** | One entry of the router's ordered list: a backend plus the reason it was chosen. The list is the failover order. |
| **Attempt** | One request sent to one candidate. A candidate gets `1 + routing.retries_per_candidate` attempts (retries capped at 8) before switchman moves to the next. |
| **Commit point** | The moment the answer begins: a content or tool-call delta in a stream, the first byte of a successful body that is not streamed, or a `400`, `413` or `422` from the backend. |
| **Fail over before commit** | A failed attempt moves to the next attempt only while nothing has committed. After commit, errors pass through as the backend sent them. |
| **Held frames** | Stream frames that carry no content (the role-only first delta, keepalives, a usage chunk). They are held during the attempt and become the client's first bytes after commit, so a failover never leaks a frame from the backend that lost. |
| **Terminal error** | The one error a client gets when no attempt committed, in OpenAI's error shape, naming each backend and why. |
| **Circuit breaker** | Per-backend state. `Closed` counts consecutive failed attempts; at `breaker.failures` it goes `Open` for `breaker.open_seconds`; then `HalfOpen` lets one trial attempt through, which closes it on success or reopens it on failure. |
| **In-flight count** | Per-backend count of requests holding a reservation on it. `least-in-flight` and the session spill rule read it. |
| **Reservation** | The claim a request holds on the backend it is attempting. It moves to the next candidate on failover and is released when the response ends or the client disconnects. |
| **In-flight cap** | `limits.in_flight`: requests switchman as a whole accepts at once. Distinct from the per-backend counts. |
| **Session** | A conversation a client names with a header, `x-session-id` by default (`session.headers`). |
| **Soft session pin** | A remembered (model, session) → backend mapping that moves that backend to the front of the candidate list. A preference, never a filter. |
| **Adapter** | The component that knows one protocol: which routes it declares, how to read a request and its answer, and how to write an error. The chat adapter is the only one today. |
| **Core and shell** | `switchman-core` makes the decisions as pure functions proved with Verus; the `switchman` binary does the I/O and feeds events to the core. |

## Routing

Eligibility runs first, then the router, then the pin. All of it, plus the
reservation of the first candidate, happens inside one critical section, so
a request that arrives next already counts the first one's reservation in
its snapshot: under `least-in-flight` it prefers another eligible backend
over the one just taken.

A backend is left out when:

| Reason | When |
|---|---|
| `not_served` | None of its `models` has the request's `model` as `name`. |
| `breaker_open` | Its circuit breaker is open and the open period has not passed. |

If no backend serves the model at all, the request ends with
`404 model_not_found` and no backend is contacted. If some serve it but none
is eligible, it ends with `503 no_eligible_backend`.

Backends are not health-probed: every configured backend counts as available,
and the circuit breaker is what takes a failing one out. The reasons `policy`,
`unavailable` and `context_length` exist in the core for the checks that are
specified but not built.

## Attempts and the commit point

The rule from [ADR-0002](/architecture/adrs/ADR-0002-fail-over-only-before-commit)
is simple: **switchman may switch backends only until the client has been sent
something it would notice.** Before commit, the client has received no status,
no headers and no bytes, so another backend can still answer cleanly. After
commit, switching would splice two answers together, so it never happens.

How a streamed (SSE) answer is read, frame by frame:

| Frame kind | Example | Effect |
|---|---|---|
| Content delta | `delta.content` with text, reasoning text included | **Commits** |
| Tool-call delta | `delta.tool_calls` | **Commits** |
| Role only | `delta: {"role":"assistant"}`, an empty string, `finish_reason` | Neutral, held |
| Keepalive | An SSE comment line, a frame with no data | Neutral, held |
| Usage chunk | A `usage` object and no delta | Neutral, held |
| Error | An `error` object, or a frame that does not parse | **Fails** the attempt |
| End | `data: [DONE]` | Ends the response |

How the status is read, before any frame or body:

| Backend status | Effect |
|---|---|
| `2xx` | Read the stream or body as above. A body that is not streamed commits on its first byte. |
| `400`, `413`, `422` | The request is wrong everywhere. Commits, and reaches the client unchanged. |
| Anything else (`3xx`, `401`, `404`, `429`, `5xx`, ...) | Says something about this backend. Fails the attempt, which fails over. Redirects are never followed. |

An attempt also fails on a refused or timed-out connection
(`routing.connect_timeout_seconds`), a connection that breaks before commit, or
no commit within `routing.attempt_timeout_seconds`. Once a stream has
committed, it has no time limit. An answer that is not streamed is read
whole before any of it is sent, and that read stays inside the attempt
timeout: a body still arriving when it fires fails over, and the client
receives the body in one piece; a streamed answer is forwarded frame by
frame.

After commit, a backend that sends an error frame or drops the connection ends
the client's response as it is. switchman adds nothing of its own: the client
sees exactly what the backend sent.

A client that disconnects before commit cancels the attempt, and no further
candidate is tried.

## Circuit breaker

Each backend has one breaker, shared by every request:

```mermaid
stateDiagram-v2
    [*] --> Closed
    Closed --> Closed: attempt succeeds (count resets)
    Closed --> Open: breaker.failures failed attempts in a row
    Open --> HalfOpen: breaker.open_seconds pass, one trial admitted
    HalfOpen --> Closed: trial succeeds
    HalfOpen --> Open: trial fails
    HalfOpen --> HalfOpen: trial cancelled by the client (slot given back)
```

An attempt that committed counts as a success, whatever happens to its stream
afterwards: the backend answered. An attempt cancelled by a client disconnect
counts as neither. While a breaker is open, the backend is left out of routing
with `breaker_open`; a candidate whose breaker opens while an earlier candidate
is being tried is skipped with `circuit_open`.

## Sessions and the soft pin

A backend keeps the prompt cache of the sessions it served. Moving an agent's
session to another backend makes that backend re-process the whole history
before the first token. The soft pin
([ADR-0009](/architecture/adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin))
keeps a session where its cache is, without overriding routing or failover.

- The session key is the value of the first header in `session.headers` that
  the request carries with a value of 1 to 256 bytes. No such header, no pin.
- A pin is keyed by (model, session key), so one session using two models has
  two pins.
- The pin is written when an attempt commits, to the backend that committed.
- Pins expire `session.ttl_seconds` after their last use; past
  `session.max_entries`, the least recently used pin is dropped.

On each request the pin reorders the router's list and reports one outcome:

| Outcome | When | Effect on the candidate list |
|---|---|---|
| `new` | No pin for this (model, session), or no session key | Unchanged |
| `kept` | The pinned backend is a candidate | Moved to the front |
| `spilled` | The pinned backend has at least `session.spill_in_flight` more requests in flight than the least busy candidate | Moved to the end |
| `unavailable` | The pinned backend is not a candidate (rejected, breaker open) | Unchanged |

The pin never adds a backend that eligibility left out and never removes one,
so it cannot fail a request. Outcomes are counted in the
`switchman_session_pins_total` metric.

## Tracing

With `otel.enabled = true` (the default), switchman exports OTLP/JSON spans to
`{otel.endpoint}/v1/traces`. Each proxied request is one trace:

| Span | Holds |
|---|---|
| `request` (named `chat <model>`) | The requested model, stream flag, message count and role census, the prompt token estimate, tool names, the winning backend, and for a session a hash of its key (`switchman.session.id`, the first 16 hex digits of its SHA-256) and the pin outcome. |
| `routing` | The candidate list and each rejected backend with its reason. |
| `attempt` (one per attempt) | The attempt number, backend, model sent, server address and port, whether it committed and why, the error class of a failure, and token usage when the backend reported it. |

Every attempt carries a fresh W3C `traceparent` header, so a backend that
supports trace context joins the same trace. No span records message content,
the raw session value, a credential or a URL with credentials.

`otel.span_filter` (default `switchman=info`) decides which spans are
exported, independently of `log.level`. See the
[decision-tracing spec](/architecture/specs/decision-tracing/spec) for the
full attribute list.

## Planned: labels, classifiers and CEL policy

These are specified and not built. They are here so the vocabulary in the
specs reads naturally.

| Term | Meaning |
|---|---|
| **Classifier** | An async component in the shell that reads message content and emits labels ([ADR-0006](/architecture/adrs/ADR-0006-pluggable-classifiers-produce-labels), [spec](/architecture/specs/classification/spec)). |
| **Label** | A small, typed fact about a request, such as a topic or a language. Labels are the only thing the rest of switchman learns about content. |
| **CEL policy** | Rules in the [Common Expression Language](https://github.com/google/cel-spec) over request metadata and labels, never over content, that decide which backends a request may use ([ADR-0004](/architecture/adrs/ADR-0004-cel-policy-over-labels-never-content), [spec](/architecture/specs/policy-evaluation/spec)). A backend policy forbids will be rejected with `policy`. |

In the planned pipeline, classification and policy run before the routing
step, never inside it. Today every request is allowed.

## Further reading

- [Quickstart](./quickstart.md) to see all of this on a running binary.
- [Request routing spec](/architecture/specs/request-routing/spec) and its
  [design](/architecture/specs/request-routing/design).
- [Protocol adapters spec](/architecture/specs/protocol-adapters/spec), for
  the frame kinds and status table in full.
- [ADR-0005](/architecture/adrs/ADR-0005-pluggable-routing-returns-ordered-candidates),
  why routers return an ordered list.
- [ADR-0001](/architecture/adrs/ADR-0001-pure-decision-core-verified-with-verus),
  the pure core and what Verus proves about it.
