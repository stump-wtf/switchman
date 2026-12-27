# Design: Decision Tracing

## Context

switchman's four pillars start with OpenTelemetry traces of every decision ([ADR-0007](../../../adrs/ADR-0007-trace-every-decision-with-opentelemetry.md)). A homelab user running vLLM, Ollama or llama.cpp needs to answer, from one trace: which classifier labels were produced, what policy said, which candidates routing returned, which backend won, and where the request went next. The decision core (`switchman-core`) is pure and synchronous ([ADR-0001](../../../adrs/ADR-0001-pure-decision-core-verified-with-verus.md)), so it returns decision data as values; the async shell (`switchman`) turns those values into spans. The stack is `tracing` + `opentelemetry` + `opentelemetry-otlp`, with one subscriber feeding both logs and traces. Tracing configuration lives in `otel.endpoint` and `otel.enabled` per [SPEC-0006](../configuration/spec.md); spans leave as OTLP/JSON over HTTP.

## Goals / Non-Goals

### Goals

- One root span per inbound request, child spans per decision stage, so a single trace shows the whole decision path.
- Attributes that record candidates, winner, policy result and per-loser rejection reasons.
- W3C trace-context propagation to upstreams, with the upstream trace id recorded on the attempt span.
- Export as OTLP/JSON over HTTP to `{otel.endpoint}/v1/traces`, background, never on the request path.
- Record a session on the request span by its outcome and a hash of its value, never by the value.
- Tracing disableable without changing routing behavior.

### Non-Goals

- Metrics and logs beyond what the shared subscriber already provides.
- Sampling policies beyond what the OTLP pipeline and collector offer (head sampling is a collector concern).
- Proving telemetry code with Verus: the core stays pure, telemetry lives in the shell.

## Decisions

### Decision data flows as values, spans are built in the shell

**Choice**: `switchman-core` returns decision structs (candidates with reasons, policy outcome) and the shell's classifiers return labels; the shell maps both onto spans and attributes.
**Rationale**: The core has no I/O and no tokio, so it cannot open spans. Keeping the mapping in the shell keeps the core verifiable and lets the same core serve any telemetry backend.
**Alternatives considered**:
- Spans inside the core: rejected, the core must stay I/O-free for Verus.
- Logging decisions instead of spanning them: rejected, traces are the pillar; logs are a byproduct of the shared subscriber.

### Span tree: request → classification, policy, routing, attempts

**Choice**: One root span per request. Classification, policy evaluation and routing each get one child span. Every upstream attempt gets its own child span, numbered, including failed attempts before commit.
**Rationale**: Failover only happens before commit ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md)), so each attempt span matches one entry into `Attempting`, and the tree reads like the state machine: `Routing` → `Attempting(0)` → `Attempting(1)` → `Committed` → `Done`. A skipped candidate starts no attempt and gets no span; the request span records it with its reason.
**Alternatives considered**:
- One span for all attempts with events: rejected, per-attempt attributes (backend address, upstream trace id, usage) differ per attempt and belong on their own span.

### gen_ai.* names where they fit, switchman.* for router specifics

**Choice**: Reuse GenAI semantic-convention attribute names (`gen_ai.operation.name`, `gen_ai.request.model`, `gen_ai.request.stream`, `gen_ai.usage.input_tokens`, `gen_ai.response.time_to_first_chunk`, and so on) for anything the conventions already cover, and `switchman.*` for router-specific data (candidates, winner, rejection reasons, policy result, labels, commit point).
**Rationale**: Dashboards and collectors already understand the `gen_ai.*` family; inventing parallel names for the same concepts would fragment tooling. The conventions' span-name template (`{gen_ai.operation.name} {gen_ai.request.model}`) is adopted directly. A `gen_ai.*` name is used only with the meaning the conventions give it. Their inference span covers a whole logical call, automatic retries included, and that is the request span here. `gen_ai.response.time_to_first_chunk` therefore belongs on the request span, and the figure for one attempt has its own name, `switchman.attempt.time_to_first_chunk`. The second one shows how fast a backend is; the first shows how long the client waited.
**Alternatives considered**:
- Pure `switchman.*` namespace: rejected, loses interop with existing GenAI dashboards.
- Adopting the conventions wholesale including opt-in content attributes (`gen_ai.input.messages`): rejected for now, because switchman's rule is that attributes carry the request view and labels, not message text; whether to opt in per-deployment is an open question below.

### W3C trace context, propagated and recorded

**Choice**: The global text-map propagator is the W3C trace context propagator. Every upstream attempt sends `traceparent` derived from the attempt span. When the backend exposes its trace id, it is recorded on the attempt span (`switchman.upstream.trace_id`).
**Rationale**: vLLM honours an incoming `traceparent`, so a user can hop from the router trace into the backend trace with no extra tooling. Ollama does not emit traces today; there the attempt span is the end of the trace. Recording the upstream id makes the hop discoverable from the router side.
**Alternatives considered**:
- Baggage-only propagation: rejected, `traceparent` is the interop baseline.
- Correlation via request ids in logs: rejected as a primary mechanism; logs complement, not replace, traces.

### Export is background, failures never fail a request

**Choice**: Spans are batched and exported by a background OTLP pipeline. Export failures are logged with context and retried per the exporter's policy; they never alter the request outcome.
**Rationale**: A down collector must not turn a working router into a failing one. The homelab threat model is a flaky local collector, not a hostile network.
**Alternatives considered**:
- Synchronous export per span: rejected, adds latency to every request including the streaming path.

### OTLP/JSON over HTTP, and no other format

**Choice**: Spans are encoded as OTLP JSON and posted to `{otel.endpoint}/v1/traces`. There is no protobuf, no gRPC and no setting for the format. The default endpoint is `http://127.0.0.1:4318`, the OTLP/HTTP port; the gRPC port was the earlier default.
**Rationale**: The trace consumer reads OTLP/JSON over HTTP and nothing else, so a second format would be code that nothing can use. A format setting would be a setting with one valid answer: any other value would look right and deliver nothing, and the failure would be a collector that silently stays empty.
**Alternatives considered**:
- gRPC: rejected, it pulls a gRPC stack into the binary for a format nothing reads.
- Protobuf over HTTP: rejected, for the same reason.
- A setting for the format: rejected, see above.

### Disabling tracing changes nothing but telemetry

**Choice**: Tracing is controlled by configuration alone, by the boolean `otel.enabled` of [SPEC-0006](../configuration/spec.md), which defaults to `true`. With `otel.enabled = false` no exporter is installed and nothing is sent; `otel.endpoint` is then not used. Routing, policy and failover behave identically.
**Rationale**: Users who do not run a collector should pay nothing, in latency or in behavior. Keeping the decision path identical means "tracing off" is never a second code path for correctness. A switch of its own keeps "whether to send" apart from "where to send", so an endpoint can be configured before anything listens on it.
**Alternatives considered**:
- Disabling by setting `otel.endpoint` to the empty string: rejected, it overloads a location with a switch, and the default would have to say whether an empty string is allowed.
- Always exporting and tolerating the errors: rejected, a user without a collector would get an export failure in the log for every batch.

## Architecture

```mermaid
sequenceDiagram
    participant C as Client
    participant S as switchman shell
    participant K as "switchman-core (pure)"
    participant O as OTLP/JSON collector

    C->>S: POST /v1/chat/completions (traceparent received)
    S->>S: start request span
    S->>S: run classifiers(content), labels
    S->>S: classification span (labels)
    S->>K: evaluate_policy(view, labels)
    K-->>S: allow/deny/error + reason, permitted backends
    S->>S: policy span (result, reason)
    S->>K: route(view, labels, snapshot)
    K-->>S: ordered candidates + reasons, backends left out
    S->>S: routing span (candidates, rejections)
    loop each attempt until commit or exhaustion
        S->>S: attempt span n (backend, attempt number)
        Note over S: traceparent sent upstream
        S-->>C: forward the response once the attempt committed
    end
    S->>S: record winner on request span
    S-->>C: response completes
    S-)O: POST otel.endpoint/v1/traces, OTLP/JSON (background, failures logged)
```

The core call chain is synchronous and pure; span creation, attribute recording and propagation all happen in the shell around it.

## Risks / Trade-offs

- **Attribute volume on long candidate lists** → Cap the recorded candidate list at a configurable bound and record the truncation; the full list is visible in the routing span's events if needed.
- **GenAI conventions are still Development status** → Pin the attribute names in this spec so a conventions update is a deliberate change, not drift; revisit when the conventions stabilise.
- **Upstream trace ids are not uniform across backends** → Record when exposed, omit otherwise; do not synthesize one.
- **Export backpressure under load** → Batched pipeline with a bounded queue; drops are logged, never blocking the request path.
- **JSON is larger than protobuf** → Accepted for the volume of a homelab: the batch queue is bounded, and a drop is logged.

## Open Questions

- The OpenTelemetry GenAI semantic conventions were not checked for coverage of switchman's decision attributes. Whether they cover the router-specific data (candidates, winner, rejection reasons, policy result, commit point), or whether `switchman.*` names should replace parts of the `gen_ai.*` set, is unresolved. The conventions moved to their own repository (https://github.com/open-telemetry/semantic-conventions-genai) and are in Development status; a coverage audit against the current registry is needed before implementation freezes the attribute names. Every `gen_ai.*` name this specification uses was present in that registry on 2026-12-25; that says nothing about names it should use and does not. One case is known: the registry lists the usage and response attributes on the inference span, which is the request span here, while this specification records them per attempt. Copying the committed attempt's values to the request span would let existing dashboards find them.
- Whether to opt into the GenAI content attributes (`gen_ai.input.messages`, `gen_ai.output.messages`) per deployment, given switchman's rule that attributes carry the request view and labels rather than message text.
- Whether the request span should also carry `gen_ai.conversation.id` when a client supplies one, or whether that belongs to a future capability. Since [ADR-0009](../../../adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin.md) a session is recorded as `switchman.session.id`, a hash of the header's value; whether to repeat it under the GenAI name is not decided.
- Is a client-supplied `traceparent` continued or replaced by a new root? The spec asks for one root span per request, which continuing a client trace would break. [SPEC-0001](../request-routing/spec.md) defers the question here.
- Head sampling: rely entirely on the collector, or expose a sampler knob in `otel` config?
