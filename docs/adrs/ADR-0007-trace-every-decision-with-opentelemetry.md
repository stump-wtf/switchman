---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
related: [ADR-0005]
---

# ADR-0007: Trace every decision with OpenTelemetry

## Context and Problem Statement

Switchman sits between a client and backends like vLLM or Ollama, and when a request goes
to the wrong backend or fails over, the user needs to see why. The project's first pillar
is OpenTelemetry traces of every decision. The question is what shape those traces take:
which spans exist, what attributes record the decision, and how the router trace connects
to the upstream server's own trace.

## Decision Drivers

* The stack is decided: `tracing` + `opentelemetry` + `opentelemetry-otlp`, with one
  subscriber feeding logs and traces.
* A decision has distinct phases (classification, policy evaluation, upstream attempts)
  that happen at different times and can fail independently; a flat log line cannot show
  that structure.
* Some backends expose their own traces: vLLM exports OpenTelemetry and honours an
  incoming `traceparent`, Ollama does neither today. Where there is a backend trace, a
  user debugging a slow response wants to jump to it from the router's view.
* Tracing must not change behavior: the decision core stays pure and synchronous, so it
  emits data the shell records, rather than owning exporters.

## Considered Options

* OpenTelemetry traces with `traceparent` propagated upstream
* Structured logs only
* Prometheus metrics only
* Tracing as an optional plugin

## Decision Outcome

Chosen option: "OpenTelemetry traces with `traceparent` propagated upstream", because a
trace is the only option that shows the structure of a decision (phases, attempts,
losers) and links the router to the upstream server in one view.

Spans for each request:

* `request`: the top-level span for the whole request lifecycle.
* `classification`: the classifier run(s) that produced labels.
* `policy`: CEL policy evaluation, including the deadline-bounded run.
* `routing`: the router call that produced the ordered candidate list.
* `attempt`: one try of one candidate, per attempt the state machine makes.

Attributes recorded for a decision:

* candidates: the ordered candidate list the routers returned
* winner: the backend that committed, and what made it commit: content, an error answer of
  its own, or the sending of a request that is not safe to repeat (ADR-0002)
* policy result: allow, deny (with reason) or error
* why each loser lost: the reason attached to each candidate, and for failed attempts in
  `Attempting`, what ended them (backend error, circuit breaker, retry budget, timeout)
* why a backend was never a candidate: not permitted by policy, unavailable, lacking
  the context length the request needs or the tool an MCP call names, or not serving
  the request's model
* the upstream trace id: read from the upstream response and recorded on the attempt
  span when there is one, so a user can jump from the router trace to the backend's

Context propagation: the shell sends `traceparent` upstream on every attempt, per the
W3C trace context carried in the request headers. If the upstream honors it, the backend
joins the same trace; if it returns its own trace id, that id is recorded as an attribute
instead.

Export: spans leave as OTLP in JSON, posted over HTTP to `{otel.endpoint}/v1/traces`, and
in no other format. There is no protobuf, no gRPC and no setting for the format. The
default endpoint is `http://127.0.0.1:4318`, the OTLP/HTTP port. `otel.enabled = false`
installs no exporter (ADR-0003).

The session: a request that names one gets two more attributes on its request span
(ADR-0009). `switchman.session.pin` is what the pin did: `new`, `kept`, `spilled` or
`unavailable`. `switchman.session.id` is the first 16 hex digits of the SHA-256 of the
session header's value; the value itself is recorded nowhere. switchman never sets
`lattice.eval.task_outcome`: it cannot know whether the task succeeded.

Why not the alternatives: structured logs lose parent-child structure and the link to
upstream traces; Prometheus metrics aggregate away the per-request detail a user needs to
debug one decision; an optional-plugin tracing layer means the default install (the
common case for a homelab tool) gets no traces, defeating the first pillar.

### Consequences

* Good, because every decision is inspectable after the fact, not just during it.
* Good, because the router trace and the backend trace connect, so end-to-end latency is
  visible in one place.
* Good, because one subscriber feeds both logs and traces, keeping the observability
  setup small.
* Bad, because span attributes grow with every new routing or policy input, and a stale
  attribute list quietly loses information.
* Bad, because OTLP export adds a network dependency; when the collector is down, traces
  are lost (logging still works through the same subscriber).
* Bad, because JSON is larger on the wire than protobuf. Accepted: a homelab sends few
  spans, and the batch queue is bounded.
* Good, because a user has nothing to choose: one format, one path, and one switch,
  `otel.enabled`, turns the whole thing off.

### Confirmation

Confirmed by SPEC-0004 (decision-tracing). Tests assert that a request produces the five
span kinds, that the decision attributes (candidates, winner, policy result, loser
reasons) are present, and that `traceparent` is sent upstream on every attempt. For a
request with a session they assert that `switchman.session.pin` and
`switchman.session.id` are on the request span and the raw value on no span; for one
without a session, that neither attribute is. An export test asserts that a batch
arrives as JSON at `{otel.endpoint}/v1/traces`, and that `otel.enabled = false` sends
nothing.

## Pros and Cons of the Options

### OpenTelemetry traces with `traceparent` propagated upstream

Spans per request, classification, policy evaluation and upstream attempt; decision
recorded as span attributes; upstream trace id recorded.

* Good, because traces model a decision as a tree: request contains phases, attempts
  contain retries, and the structure matches how the state machine actually runs.
* Good, because `traceparent` propagation and the recorded upstream trace id give a
  one-click path from router to backend.
* Good, because `tracing` + `opentelemetry` + `opentelemetry-otlp` is the decided stack;
  no second observability system is needed.
* Bad, because it requires a collector endpoint to be useful end to end (configurable
  via `SWITCHMAN_OTEL__ENDPOINT`, switched off by `SWITCHMAN_OTEL__ENABLED=false`).

### Structured logs only

One structured log line per decision.

* Good, because the simplest possible setup: no collector, no spans.
* Bad, because a log line flattens the request/classification/policy/attempt structure
  and cannot link to an upstream trace.
* Bad, because correlating multiple attempts of one request falls back on grep.

### Prometheus metrics only

Counters and histograms per backend and outcome.

* Good, because dashboards and alerting come for free.
* Bad, because metrics aggregate: they show that failovers rose, not why one request
  failed over.
* Bad, because there is no per-request trace id to join with the backend's view.

### Tracing as an optional plugin

Tracing behind a feature flag or plugin registration, off by default.

* Good, because builds can shrink and users who never want traces pay nothing.
* Bad, because the default install then has no decision history, which contradicts the
  first pillar.
* Bad, because a plugin boundary adds an ABI and a load-time failure mode for something
  the binary should always do.

## Architecture Diagram

```mermaid
sequenceDiagram
    participant C as client
    participant S as switchman shell
    participant O as OTLP/JSON collector
    participant B as backend (vLLM/Ollama)
    C->>S: request
    Note over S: span: request
    S->>S: span: classification (labels)
    S->>S: span: policy (allow/deny/error)
    S->>S: span: routing (ordered candidates)
    loop per attempt in Attempting
        S->>B: request with traceparent
        Note over S: span: attempt (candidates,<br/>why each loser lost)
        B-->>S: response / SSE, upstream trace id
        Note over S: record upstream trace id
    end
    S-->>C: response of the backend that committed
    S->>O: POST otel.endpoint/v1/traces as OTLP/JSON
```

## More Information

* ADR-0005: pluggable routing returns an ordered candidate list (the candidates and
  loser reasons recorded here come from it).
* ADR-0003: layered configuration (`SWITCHMAN_OTEL__ENDPOINT` sets the collector,
  `SWITCHMAN_OTEL__ENABLED=false` switches export off).
* ADR-0009: keep a session on its backend with a soft pin (the two session attributes).
* SPEC-0004 implements this decision; SPEC-0006 names the `otel.*` keys.
* OpenTelemetry: https://opentelemetry.io
