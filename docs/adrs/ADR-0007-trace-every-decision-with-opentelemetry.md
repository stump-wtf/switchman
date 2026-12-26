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
* why a backend was never a candidate: not permitted by policy, unavailable, or lacking
  the context length the request needs or the tool an MCP call names
* the upstream trace id: read from the upstream response and recorded on the attempt
  span when there is one, so a user can jump from the router trace to the backend's

Context propagation: the shell sends `traceparent` upstream on every attempt, per the
W3C trace context carried in the request headers. If the upstream honors it, the backend
joins the same trace; if it returns its own trace id, that id is recorded as an attribute
instead.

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

### Confirmation

Confirmed by SPEC-0004 (decision-tracing). Tests assert that a request produces the five
span kinds, that the decision attributes (candidates, winner, policy result, loser
reasons) are present, and that `traceparent` is sent upstream on every attempt.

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
  via `SWITCHMAN_OTEL__ENDPOINT`).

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
    participant O as OTLP collector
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
    S->>O: export spans
```

## More Information

* ADR-0005: pluggable routing returns an ordered candidate list (the candidates and
  loser reasons recorded here come from it).
* ADR-0003: layered configuration (`SWITCHMAN_OTEL__ENDPOINT` sets the collector).
* SPEC-0004 implements this decision.
* OpenTelemetry: https://opentelemetry.io
