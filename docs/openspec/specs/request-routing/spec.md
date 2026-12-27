---
status: draft
date: 2026-12-25
implements: [ADR-0002, ADR-0005, ADR-0009]
requires: [SPEC-0002, SPEC-0003]
---

# SPEC-0001: Request Routing

## Graph Edges

- **Implements:** [ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md): fail over only before commit
- **Implements:** [ADR-0005](../../../adrs/ADR-0005-pluggable-routing-returns-ordered-candidates.md): pluggable routing returns an ordered candidate list
- **Implements:** [ADR-0009](../../../adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin.md): keep a session on its backend with a soft pin
- **Requires:** [SPEC-0002](../policy-evaluation/spec.md): policy evaluation decides whether a request proceeds and which backends it may use
- **Requires:** [SPEC-0003](../classification/spec.md): classification produces the labels that routers and policy read

## Overview

Request routing turns one request, from any protocol adapter
([SPEC-0005](../protocol-adapters/spec.md)), into an attempt on one **backend**, and into a new attempt on another backend when the first fails early. The
steps run in this order: classification, policy, routing, attempts. Routing first narrows
the configured backends to the **eligible** ones, then a **router** orders those into
**candidates**; a session **pin** may then reorder that list (ADR-0009), and a state
machine works through it. Only the state machine
decides to fail over, so a router stays a pure function (ADR-0005) and "the committed
backend never changes" is enforceable (ADR-0002). The decision core holds the
eligibility rule, the router signature and the state machine; the shell owns HTTP, the
upstream connection, SSE parsing and clocks.

## Requirements

### Requirement: Eligible Backends

Before the router runs, the core SHALL leave out every configured backend that:

- does not serve the request's protocol, the agent or MCP server it names, or, for a chat request, the request's `model`, reason `not_served`; a chat backend serves a model when the model is in its `models` ([SPEC-0006](../configuration/spec.md));
- is not the backend that holds the task or context the request belongs to, reason `affinity`;
- policy does not permit ([SPEC-0002](../policy-evaluation/spec.md)), reason `policy`;
- the snapshot reports unavailable, reason `unavailable`;
- is known to lack the tool that an MCP tool call names, reason `missing_tool`;
- is known to have a context shorter than the request's token estimate, reason `context_length`.

This SHALL apply whichever router is configured, and the router SHALL receive only the
backends that remain. An unknown capability MUST NOT make a backend ineligible: an MCP
backend whose tool listing failed has unknown tools. Every backend left out SHALL be
recorded on the trace with its reason.

The tools that a chat request defines run on the client. They MUST NOT be compared with a
tool listing and MUST NOT make a backend ineligible.

When no backend remains, the candidate list is empty, and the request SHALL end in `Done`
with a terminal error that names each backend and its reason. No attempt is made. For a
chat request the client's error then depends on the reasons: `404` with code
`model_not_found` when no configured backend serves the `model`, and `503` with code
`no_eligible_backend` otherwise, in the form of
[Chat Errors in the OpenAI Form](#requirement-chat-errors-in-the-openai-form).

A chat request that names no `model` MUST be rejected with `400` before policy runs. No
backend is contacted.

#### Scenario: An idle backend that lacks the tool

- **WHEN** least-in-flight is configured, an MCP client calls a tool, `a` is idle but its tool listing lacks that tool, and `b` lists it and has two requests in flight
- **THEN** the candidate list is `[b]` and the trace records `a` with reason `missing_tool`

#### Scenario: A backend without a tool listing

- **WHEN** an MCP client calls a tool and the tool listing of `a` could not be fetched
- **THEN** `a` stays eligible

#### Scenario: A coding agent brings its own tools

- **WHEN** a chat request defines the tools `bash` and `read_file`, and no backend lists either
- **THEN** no backend is left out because of them

#### Scenario: A backend whose breaker is open

- **WHEN** `a` has no requests in flight because its circuit breaker is open, and `b` has three
- **THEN** the candidate list is `[b]` with every built-in router

#### Scenario: Request for a task on an unavailable backend

- **WHEN** a request names a task that `a` holds, `a` is unavailable and `b` serves the same agent
- **THEN** the request fails with `a` as `unavailable` and `b` as `affinity`, and `b` is not contacted

#### Scenario: No eligible backend

- **WHEN** policy permits only `a` and `a` is unavailable
- **THEN** the client receives one error response that lists `a` as `unavailable`, the other backends as `policy`, and no backend is contacted

#### Scenario: Model on one backend

- **WHEN** a chat request names `qwen`, `a` lists `qwen` in its `models` and `b` lists only other models
- **THEN** the candidate list is `[a]` and the trace records `b` with reason `not_served`

#### Scenario: Model on no backend

- **WHEN** a chat request names a `model` that no configured backend lists
- **THEN** the candidate list is empty, every backend is recorded as `not_served`, no backend is contacted, and the client receives `404` with code `model_not_found`

#### Scenario: Served but not eligible

- **WHEN** `a` and `b` list the request's model and the snapshot reports both unavailable
- **THEN** no backend is contacted, and the client receives `503` with code `no_eligible_backend`

#### Scenario: Request without a model

- **WHEN** a chat request body has no `model` field
- **THEN** it is rejected with `400` before policy runs, and no backend is contacted

### Requirement: Ordered Candidate List with Reasons

A router SHALL return an ordered list of candidates in preferred failover order. Each
candidate SHALL carry a backend identifier and a reason string recording why it was
chosen. A backend SHALL appear at most once. The list MAY be empty.

#### Scenario: Two viable backends

- **WHEN** the static priority router is configured with `a` before `b` and both are eligible
- **THEN** the list is `[a, b]` and each entry names the rule that selected it

### Requirement: Router as a Pure Function

A router SHALL be a pure, synchronous function of the request view, the labels and a
health snapshot passed by value. It MUST NOT perform I/O, read a clock, hold mutable
state or decide to fail over, retry or commit. Equal inputs SHALL produce an equal list.
For each configured backend the snapshot SHALL hold its availability, its latency
average, its in-flight count and what is known of its capabilities. The router's copy
holds only the eligible backends, so a router cannot offer any other.

#### Scenario: Deterministic output

- **WHEN** a router is called twice with equal request view, labels and snapshot
- **THEN** both calls return identical ordered lists

### Requirement: Built-in Routers

The binary SHALL ship five built-in routers, exactly one of which is used per request:

- **static priority**: candidates in configured order.
- **least-latency (EWMA)**: backends without observations first, then the others in ascending order of the exponentially weighted moving average of latency held in the snapshot. An observation is the time from the start of an attempt to its first content. An attempt without content is not observed, even if it committed.
- **least-in-flight**: candidates in ascending order of the in-flight count in the snapshot.
- **capability match**: backends known to have what the request needs first, then backends whose capability is unknown. What it needs is the context length and, for an MCP tool call, the tool.
- **cost-aware**: candidates in ascending order of the cost weight configured for each backend. The weight is whatever the operator assigns it to mean, such as VRAM occupied or tokens per second.

Every router SHALL resolve ties in static priority order. When no router is named, static
priority SHALL be used. The router is named by `routing.router`
([SPEC-0006](../configuration/spec.md)), which says which of the five names a
configuration may use: static priority and least-in-flight; the other three fail startup
as not implemented.

#### Scenario: Least-latency reorders

- **WHEN** `a` has an EWMA of 900 ms and `b` an EWMA of 120 ms
- **THEN** the least-latency router returns `[b, a]` with reasons citing the latencies

#### Scenario: Least-latency tries an unobserved backend

- **WHEN** `a` has an EWMA of 120 ms and `b` has no observations
- **THEN** the least-latency router returns `[b, a]` and the reason for `b` is `unobserved`

#### Scenario: Least-in-flight prefers the idle backend

- **WHEN** `a` has two requests in flight, `b` has none and `c` has none
- **THEN** the least-in-flight router returns `[b, c, a]` with reasons citing the counts

#### Scenario: Capability match prefers a known backend

- **WHEN** an MCP client calls a tool, the tool listing of `a` could not be fetched and `b` lists the tool
- **THEN** the capability match router returns `[b, a]`

#### Scenario: Cost-aware orders by weight

- **WHEN** `a` has cost weight 3 and `b` cost weight 1
- **THEN** the cost-aware router returns `[b, a]` with reasons citing the weights

### Requirement: Session Pinning

A **session** is named by the value of a request header. The headers that can name one are `session.headers` of [SPEC-0006](../configuration/spec.md), tried in order; the default is `["x-session-id"]`. The pin key is the request's `model` and the value of the header. A missing or empty value, or one longer than 256 bytes, means the request has no session, and nothing in this requirement applies to it.

A pin is a preference, never a filter ([ADR-0009](../../../adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin.md)). The router SHALL run first and MUST NOT read the pin table. A pure function in the core SHALL then reorder the router's list, from the pin table, the snapshot the router was given and `session.spill_in_flight`:

| Case | Result | Outcome |
|---|---|---|
| No pin for the key yet | list unchanged | `new` |
| Pinned backend is not in the list | list unchanged | `unavailable` |
| Pinned backend has at least `session.spill_in_flight` more requests in flight than the least busy candidate | pinned backend moves to the end | `spilled` |
| Otherwise | pinned backend moves to the front, with reason `session` | `kept` |

Applying a pin MUST NOT add a backend to the list, take one out or make a request fail. The outcome SHALL be recorded on the request span as `switchman.session.pin` ([SPEC-0004](../decision-tracing/spec.md)).

The pin SHALL be written when an attempt commits, to the backend that committed, so that after a failover or a spill a session stays where it landed. A pin SHALL expire `session.ttl_seconds` after its last use. The table SHALL hold at most `session.max_entries` pins and drop the least recently used. It SHALL live in memory; a restart loses it.

The raw header value MUST NOT appear in any log, span or error. Only its hash is recorded, as `switchman.session.id` ([SPEC-0004](../decision-tracing/spec.md)).

#### Scenario: A session stays on its backend

- **WHEN** a request has a session pinned to `b`, the static priority router returns `[a, b, c]`, `b` has one request in flight and `a` has none
- **THEN** the candidate list is `[b, a, c]`, the reason for `b` is `session`, and the outcome is `kept`

#### Scenario: First request of a session

- **WHEN** a request carries `x-session-id: abc` for a key that has no pin, the list is `[a, b]` and the attempt on `a` commits
- **THEN** the list stays `[a, b]`, the outcome is `new`, and the pin is written to `a` when `a` commits

#### Scenario: Pinned backend is not a candidate

- **WHEN** the session is pinned to `b`, `b` is left out because its circuit breaker is open, and the list is `[a, c]`
- **THEN** the list stays `[a, c]`, the outcome is `unavailable`, and `a` is tried first

#### Scenario: Pinned backend is far busier

- **WHEN** the session is pinned to `a`, `session.spill_in_flight` is 4, `a` has 5 requests in flight, `b` has 1 and the list is `[a, b]`
- **THEN** the candidate list is `[b, a]` and the outcome is `spilled`

#### Scenario: Pinned backend is a little busier

- **WHEN** the session is pinned to `a`, `session.spill_in_flight` is 4, `a` has 4 requests in flight, `b` has 1 and the list is `[a, b]`
- **THEN** the candidate list is `[a, b]` and the outcome is `kept`

#### Scenario: The pin follows a failover

- **WHEN** the session is pinned to `a`, `a` fails before commit and `b` commits
- **THEN** the pin is written to `b`, and the next request of the session is kept on `b`

#### Scenario: Another client's header

- **WHEN** `session.headers` is `["x-session-id", "conversation-id"]` and a request carries only `conversation-id`
- **THEN** the value of `conversation-id` names the session

#### Scenario: One pin per model

- **WHEN** two requests of one session name `qwen` and `llama`, and `qwen` is pinned to `a`
- **THEN** the `llama` request has no pin for its key and is routed as `new`

#### Scenario: No session

- **WHEN** a request carries none of the session headers, an empty one, or one with a value of 257 bytes
- **THEN** the router's list is used unchanged, and the request span carries neither session attribute

#### Scenario: Pin expires

- **WHEN** a pin is not used for `session.ttl_seconds`
- **THEN** it is dropped, and the next request of that session is routed as `new`

#### Scenario: Table is full

- **WHEN** the table holds `session.max_entries` pins and a request commits for a key that has no pin
- **THEN** the least recently used pin is dropped and the new pin is written

#### Scenario: Restart

- **WHEN** switchman restarts
- **THEN** the table is empty and the next request of every session is routed as `new`

#### Scenario: Session value stays private

- **WHEN** a request has the session value `s3cr3t` and fails on every candidate
- **THEN** the error response, the log and the spans do not contain `s3cr3t`, and the request span records `switchman.session.id` `4e738ca5563c06cf`

### Requirement: In-Flight Accounting

A backend's in-flight count SHALL be the number of requests that hold a reservation on
it. When least-in-flight is the configured router, taking the snapshot, finding the
eligible backends, calling the router, applying the session pin and reserving the first
candidate SHALL be one atomic step with respect to other requests. Classification, policy evaluation and I/O
MUST NOT run inside that step; the first two are finished before it starts.

A request SHALL hold at most one reservation. The reservation SHALL move when the state
machine moves to another candidate. It SHALL be released when the request ends for any
reason: completion, error or client disconnect.

#### Scenario: Simultaneous arrivals

- **WHEN** eight requests arrive at the same instant for four idle, equal, eligible backends
- **THEN** each backend receives two of them

#### Scenario: Simultaneous arrivals under a policy

- **WHEN** eight requests arrive at the same instant and policy permits only `b` and `c` of four idle, equal backends
- **THEN** `b` and `c` receive four each

#### Scenario: Client disconnects

- **WHEN** a client disconnects while its request is in `Committed(a)`
- **THEN** the in-flight count of `a` drops by one

#### Scenario: Failover moves the reservation

- **WHEN** the attempt on `a` fails before commit and the machine moves to `b`
- **THEN** the count of `a` drops by one and the count of `b` rises by one before `b` is contacted

### Requirement: Routing States

The state machine SHALL have exactly four states: `Routing`, `Attempting(n)`,
`Committed(backend)` and `Done`, where `n` indexes the candidate list. A request is in
`Routing` until its candidates are known. The core's `start` function SHALL then return the
next state: `Attempting(0)`, or `Done` when the candidate list is empty. No event is accepted
in `Routing` or in `Done`, which is terminal. Every later transition SHALL be a pure function from
(state, event) to the next state, and the shell SHALL derive what to do from the state it
lands in. A retry of the same candidate stays in `Attempting(n)` and is a new attempt.

A client disconnect is not an event. The shell SHALL cancel the upstream request, release
the reservation and stop driving the machine, so no further candidate can be tried.

#### Scenario: Happy path

- **WHEN** the router returns `[a, b]` and `a` produces a content delta
- **THEN** the states are `Routing`, `Attempting(0)`, `Committed(a)`, `Done`

### Requirement: Failover Only in Attempting

The machine MUST move to the next candidate, or give up, only from `Attempting(n)`.
From `Committed` and `Done` it MUST NOT change the backend for any event, including an
upstream error or a timeout.

#### Scenario: Failure before commit

- **WHEN** the machine is in `Attempting(0)` with no retries left, the upstream resets before commit, and `b` then succeeds
- **THEN** the next states are `Attempting(1)`, `Committed(b)`, `Done`

#### Scenario: Failure after commit

- **WHEN** the machine is in `Committed(a)` and the upstream resets mid-stream
- **THEN** the state goes to `Done`, the backend stays `a` and no other candidate is contacted

### Requirement: Commit Event

After commit no other backend may serve the request (ADR-0002). The shell SHALL report
commit to the core as the event `Commit`, for exactly these causes:

- **content**: the first content arrives, see [Commit on First Content](#requirement-commit-on-first-content);
- **answer**: the backend answers with an error of its own, see [Commit on an Error Answer](#requirement-commit-on-an-error-answer);
- **sending**: a request that is not safe to repeat is sent, see [Commit on Sending When Not Safe to Repeat](#requirement-commit-on-sending-when-not-safe-to-repeat).

The core SHALL treat all three alike. The first one commits; a later one MUST NOT change the
state. The cause of the commit SHALL be recorded on the trace.

#### Scenario: Content after a commit on sending

- **WHEN** a tool call committed to `a` when it was sent, and the first content of the response then arrives
- **THEN** the state stays `Committed(a)` and the trace gives `sending` as the cause

### Requirement: Commit on First Content

The machine SHALL commit on the first content delta or tool-call delta. A reasoning
delta is a content delta. A role-only frame and a keepalive frame MUST NOT commit. For
a successful response that is not streamed the machine SHALL commit on the first response
body byte.

The shell MUST NOT send the client any byte before commit. It SHALL hold pre-commit
frames, forward them in order at commit and discard them on failover (ADR-0002).

#### Scenario: Role-only frame

- **WHEN** the upstream sends a role-only frame and then a content delta
- **THEN** the machine stays in `Attempting(n)` after the first frame and commits on the second

#### Scenario: Role-only frame from an abandoned backend

- **WHEN** `a` sends a role-only frame and resets, and `b` then sends a role-only frame and a content delta
- **THEN** the client receives one role-only frame, the one from `b`

#### Scenario: Reasoning delta

- **WHEN** the first non-role delta carries reasoning text and no answer text
- **THEN** the machine commits on that frame

#### Scenario: Response without content

- **WHEN** the upstream finishes the stream normally without any content or tool-call delta
- **THEN** the request ends in `Done`, completed by that backend, and the held frames are forwarded

#### Scenario: Keepalive then failure

- **WHEN** the upstream sends a keepalive frame and then closes the connection
- **THEN** no commit happened and the machine fails over

#### Scenario: Tool-call delta

- **WHEN** the first non-role delta carries a tool call
- **THEN** the machine commits on that frame

### Requirement: Commit on an Error Answer

An upstream error status or error frame received before commit SHALL be an attempt failure,
unless the adapter reads it as the backend's own answer, such as a JSON-RPC error that
rejects the request. For a chat request, `400`, `413` and `422` are the backend's answer
and every other non-`2xx` status is a failure ([SPEC-0005](../protocol-adapters/spec.md),
"Chat Error Statuses"). An answer SHALL commit the attempt and reach the client unchanged.

#### Scenario: Agent rejects the request

- **WHEN** a client asks agent backend `a` for a task, `a` answers with status `400` and a JSON-RPC error that the adapter reads as an answer, and `b` is the next candidate
- **THEN** the machine commits to `a`, the client receives that error and `b` is not contacted

#### Scenario: Chat backend rejects the request

- **WHEN** `a` answers a chat request with status `400`, `413` or `422`, and `b` is the next candidate
- **THEN** the machine commits to `a`, the client receives that response unchanged and `b` is not contacted

#### Scenario: Backend is overloaded

- **WHEN** `a` answers a chat request with status `503`
- **THEN** the attempt on `a` failed before commit and the machine fails over

### Requirement: Commit on Sending When Not Safe to Repeat

The adapter says for each request whether it is safe to repeat. A request that is not, such
as an A2A message or an MCP tool call, may already have had its effect when the connection
breaks. For such a request the shell SHALL commit the attempt when it starts to send the
request on an established connection, before the first byte is sent. A backend that cannot be
connected to is an attempt failure as usual.

After this commit nothing is held back, every failure goes to the client, and the request
MUST NOT be sent again, to any backend. When the backend fails before it has answered, the
client SHALL receive an error in its protocol's format.

#### Scenario: Tool server dies while the tool runs

- **WHEN** a tool call that is not safe to repeat was sent to `a`, `a` closes the connection without an answer, `b` is the next candidate and retries are left
- **THEN** the client receives an error, `b` is not contacted, and the tool was started once

#### Scenario: Tool server refuses the connection

- **WHEN** the same call finds that `a` refuses the connection
- **THEN** the attempt on `a` failed before commit and the call is sent to `b`

### Requirement: Committed Backend Never Changes

Once `Committed(backend)`, every byte forwarded to the client SHALL originate from that
backend until `Done`. The machine MUST NOT stitch output from two backends.

#### Scenario: Single origin

- **WHEN** a request committed to `a` completes
- **THEN** all response bytes came from `a` and the trace records one committed backend

### Requirement: Exhausted Candidates Yields a Terminal Error

When the last candidate fails before commit with no retries left, or is skipped, the
request SHALL end in `Done` with a terminal error. The error SHALL be a distinct variant
carrying each attempt's failure reason and each skip reason, and the client SHALL receive
one error response. No response body byte MAY have been sent, because failover is
impossible after commit. For a chat request the response MUST be `502` with code
`candidates_exhausted`, in the form of
[Chat Errors in the OpenAI Form](#requirement-chat-errors-in-the-openai-form).

#### Scenario: All candidates fail

- **WHEN** every candidate fails before commit
- **THEN** the client gets an error response listing each backend tried and why it failed

#### Scenario: Every chat candidate fails

- **WHEN** every candidate of a chat request fails before commit, or is skipped
- **THEN** the client receives `502` with code `candidates_exhausted`, and the trace lists each backend and why it failed

### Requirement: Chat Errors in the OpenAI Form

An error that switchman writes for a chat request, as opposed to a backend's answer that it passes through, MUST have a JSON body of one object, `{"error": {"message", "type", "param", "code"}}`: a human-readable `message`, a machine-readable `type`, the offending `param` or `null`, and a `code`. The status and the code MUST follow this table:

| Case | Status | `code` |
|---|---|---|
| No configured backend serves the request's `model` | `404` | `model_not_found` |
| Backends serve the `model` and none is eligible | `503` | `no_eligible_backend` |
| Every candidate failed or was skipped | `502` | `candidates_exhausted` |
| The global in-flight cap is reached | `503` | `overloaded` |

A request that names no `model` MUST be rejected with `400` in the same form.

#### Scenario: Model that nobody serves

- **WHEN** a chat request names a `model` that no configured backend lists
- **THEN** the client receives `404` with a body whose `error` object has `code` `model_not_found`

#### Scenario: Served, but nothing eligible

- **WHEN** two backends list the request's `model` and neither is eligible
- **THEN** the client receives `503` with `code` `no_eligible_backend`, and no backend is contacted

#### Scenario: Every candidate fails

- **WHEN** every candidate of a chat request fails before commit
- **THEN** the client receives `502` with `code` `candidates_exhausted`

#### Scenario: Cap reached

- **WHEN** `limits.in_flight` proxied requests are in flight and a chat request arrives
- **THEN** the client receives `503` with `code` `overloaded`, and no backend is contacted for it

#### Scenario: Request without a model

- **WHEN** a chat request body has no `model` field
- **THEN** the client receives `400` in this form

### Requirement: Attempt-Scoped Guards

Three guards SHALL act on attempts, and only before commit. Their settings are the `routing.*` and `breaker.*` keys of [SPEC-0006](../configuration/spec.md):

- **Retry budget**: `routing.retries_per_candidate` retries per candidate, none by default. A failed attempt SHALL
  be repeated on the same candidate while retries are left; the next candidate SHALL start
  with a full budget. A request therefore makes at most candidates × (retries + 1)
  attempts, and there is no separate budget per request.
- **Circuit breaker**: read once for eligibility, and again each time an attempt would
  start, because it can open while an earlier attempt is running. A candidate whose breaker
  is open at that point MUST be skipped with reason `circuit_open`, whatever retries it has
  left. A skip MUST NOT count as an attempt. A backend's breaker opens after `breaker.failures` attempts in a row on it have failed, three by default, and stays open for `breaker.open_seconds`, 30 by default; then one trial attempt is let through.
- **Connect timeout and attempt timeout**: `routing.connect_timeout_seconds`, 5 seconds by default, bounds the connection to a backend, and a connection that is not made within it is a failed attempt. `routing.attempt_timeout_seconds`, 600 seconds by default, bounds an attempt before commit, and an attempt that exceeds it is a failed attempt. The attempt timeout MUST be long enough to cover a whole generation, because a response that is not streamed commits on its first byte. After commit the
  timeout MUST NOT end the request.

#### Scenario: Breaker opens while the request waits

- **WHEN** the candidates are `[a, b, c]`, the attempt on `a` fails, and the breaker of `b` opened after the request was routed
- **THEN** `b` is skipped with reason `circuit_open` and `c` is tried

#### Scenario: Each candidate has its own retries

- **WHEN** retries per candidate is 1, the candidates are `[a, b]` and `a` fails twice before commit
- **THEN** the third attempt goes to `b`, which can also be retried once

#### Scenario: Attempt limit

- **WHEN** retries per candidate is 1, the candidates are `[a, b]` and every attempt fails before commit
- **THEN** four attempts are made and the machine goes to `Done` with the terminal error

#### Scenario: Breaker opens after three failures

- **WHEN** `breaker.failures` is 3 and three attempts on `a` in a row fail before commit
- **THEN** the breaker of `a` opens, and the next request leaves `a` out of its candidates with reason `unavailable`

#### Scenario: Trial attempt

- **WHEN** the breaker of `a` has been open for `breaker.open_seconds`
- **THEN** one attempt on `a` is let through

#### Scenario: Timeout after commit

- **WHEN** an attempt on `a` commits and then runs for longer than `routing.attempt_timeout_seconds`
- **THEN** the request goes on and is not ended by the timeout

### Requirement: Errors After Commit Pass Through Unchanged

An error observed after commit (an error frame, a truncated stream) SHALL reach the
client as received. The shell MAY close the client connection when the upstream does.
The error MUST be recorded on the trace.

#### Scenario: Mid-stream error frame

- **WHEN** the committed backend emits an SSE error frame
- **THEN** the frame reaches the client unchanged and the trace records the failure

### Requirement: HTTP Endpoint Surface

The shell SHALL expose `/healthz` and the routes that the registered protocol adapters
declare ([SPEC-0005](../protocol-adapters/spec.md)). Other paths MUST return `404` without
contacting a backend. `/metrics` is not defined here.

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| POST | /v1/chat/completions | Required | OpenAI-compatible proxy, streaming and non-streaming |
| GET | /v1/models | Required | The models the configured backends serve. Answered from configuration, so no backend is contacted |
| POST | /a2a/{agent} | Required | A2A, JSON-RPC binding |
| GET | /a2a/{agent}/.well-known/agent-card.json | Required | The agent's card |
| POST | /mcp/{server} | Required | MCP, Streamable HTTP |
| GET | /healthz | Public | Process liveness; contacts no backend |

`GET /v1/models` is a route of the chat adapter. It MUST require the token exactly as
`/v1/chat/completions` does, and it MUST be answered from the `models` of the
`[[backends]]` tables ([SPEC-0006](../configuration/spec.md)) without contacting a backend.

#### Scenario: Models listed from configuration

- **WHEN** `gpu-0` serves `qwen` and `gpu-1` serves `qwen` and `llama`, and a client sends `GET /v1/models`
- **THEN** the response lists `qwen` and `llama`, and no backend is contacted

#### Scenario: Models without the token

- **WHEN** a token is configured and a client sends `GET /v1/models` without it
- **THEN** the response is `401`, as it is for `/v1/chat/completions`

#### Scenario: Unknown path

- **WHEN** a client requests `/v1/completions`, or `/a2a/x` when no backend serves an agent `x`
- **THEN** the proxy responds `404`

### Requirement: Error Handling Standards

Errors MUST be wrapped with context at each layer boundary ("attempt on `a`: upstream closed before commit"). Sentinel error variants MUST exist for model not found, no eligible backend, candidates exhausted, in-flight cap reached, policy denied, upstream error after commit and client cancelled. Errors MUST NOT be swallowed silently: each MUST be returned, recorded on the trace, or handled with a documented reason. Error reporting MUST use structured fields.

#### Scenario: Wrapped attempt error

- **WHEN** an upstream connection fails
- **THEN** the error names the backend, the attempt index and the underlying I/O error

### Requirement: Concurrency Safety

Cancellation MUST propagate to every task started for a request, and no task MAY outlive its request. Shared mutable state (EWMA statistics, in-flight counts, breakers) MUST sit behind a synchronization primitive or be owned by one task, and every rule for changing it MUST be a pure function in the core. Tests MUST drive the pure state machine directly; the project runs no race detector, so shell concurrency tests MUST cover cancellation explicitly.

#### Scenario: Client disconnect before commit

- **WHEN** the client closes the connection in `Attempting(0)`
- **THEN** the attempt is cancelled, no further candidate is tried and the trace records `client_cancelled`

## Security Requirements

This is a single-user homelab proxy. The controls are sized for that: anyone who can
reach the bind address has already crossed the network boundary.

### Authentication

All endpoints MUST require authentication by default. The proxy SHALL support one
optional static bearer token, checked in the `Authorization: Bearer` header; a missing
or wrong token MUST receive `401` before the body is read. The token is the `auth.token`
setting of [SPEC-0006](../configuration/spec.md).

| Endpoint | Auth | Justification |
|----------|------|---------------|
| Every route of a protocol adapter | Required when a token is configured; otherwise loopback-only | Spends local compute, reaches backends, and can start agents and tools |
| GET /healthz | Public | Liveness probe; returns only `ok`, contacts no backend |

When no token is configured the proxy MUST refuse to start on a non-loopback bind
address.

#### Scenario: LAN bind without a token

- **WHEN** the configuration binds `0.0.0.0` and sets no token
- **THEN** startup fails with a configuration error

### Rate Limiting

There is no per-client rate limiting; the single user is the client. The proxy MUST
enforce a global cap on in-flight proxied requests, `limits.in_flight`
([SPEC-0006](../configuration/spec.md)), 256 by default: a proxied request that arrives
while `limits.in_flight` proxied requests are in flight MUST receive `503` with code
`overloaded`, for a chat request in the form of
[Chat Errors in the OpenAI Form](#requirement-chat-errors-in-the-openai-form), before any
backend is contacted. `/healthz` and `/v1/models` reach no backend and MUST NOT count
towards the cap. The proxy MUST also enforce the attempt timeout above.

#### Scenario: Cap reached

- **WHEN** `limits.in_flight` is 256, 256 proxied requests are in flight and a chat request arrives
- **THEN** it receives `503` with code `overloaded`, no backend is contacted for it, and a request to `/healthz` is still answered

### Security Headers

All HTTP responses MUST include:

- `Content-Security-Policy`: `default-src 'none'`
- `X-Frame-Options`: DENY
- `X-Content-Type-Options`: nosniff
- `Referrer-Policy`: no-referrer

### Request Body Size Limits

Every route that accepts a body MUST reject bodies over a configured limit with `413`, reading no more than the limit plus one byte and parsing nothing. The limit is the `limits.request_body_bytes` setting of [SPEC-0006](../configuration/spec.md). Default: 8 MiB, large enough for long local-model contexts.

### CSRF Protection

The proxy sets no cookies, and a browser does not attach the bearer token on its own. Without a token, though, any web page the user opens can send a request to a loopback address, and that request could start a tool. The proxy MUST therefore reject requests with an `Origin` header it does not allow ([SPEC-0005](../protocol-adapters/spec.md)).

### Redirect Validation

The proxy MUST NOT follow backend redirects. A `3xx` upstream status before commit is an attempt failure. Client requests are never redirected.
