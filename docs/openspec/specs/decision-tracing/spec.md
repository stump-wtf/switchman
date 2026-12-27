---
status: draft
date: 2026-12-25
implements: [ADR-0007]
---

# SPEC-0004: Decision Tracing

## Graph Edges

- **Implements:** [ADR-0007](../../../adrs/ADR-0007-trace-every-decision-with-opentelemetry.md) — trace every decision with OpenTelemetry

## Overview

switchman makes four kinds of decision per request: classification, policy evaluation, routing, and upstream selection with failover. This spec turns every one of them into OpenTelemetry telemetry: a span per request, child spans per decision stage, attributes that record what was decided and why, and trace-context propagation so a user can jump from the router's trace into the trace of the vLLM or Ollama instance that actually served the request. See [ADR-0007](../../../adrs/ADR-0007-trace-every-decision-with-opentelemetry.md). The decision core itself stays pure and synchronous ([ADR-0001](../../../adrs/ADR-0001-pure-decision-core-verified-with-verus.md)); all telemetry lives in the async shell.

## Requirements

### Requirement: One Request Span Per Inbound Request

Every inbound HTTP request MUST produce exactly one root span. The span name SHOULD follow the GenAI span-name template `{gen_ai.operation.name} {gen_ai.request.model}` (for example `chat qwen2.5-coder-32b`), falling back to `{gen_ai.operation.name}` when the model is not yet known. For the other protocols it SHOULD follow their conventions: `{a2a.method.name}` for A2A (for example `SendMessage`), and `{mcp.method.name} {gen_ai.tool.name}` for an MCP tool call (for example `tools/call get_weather`), or `{mcp.method.name}` for other MCP requests. The request span MUST start before the first decision and MUST end after the response stream completes or the request fails.

#### Scenario: Streaming chat request

- **WHEN** a client sends `POST /v1/chat/completions` with `"stream": true`
- **THEN** exactly one request span is created, and it ends only after the SSE stream from the winning backend completes, fails, or is closed by the client

#### Scenario: MCP tool call

- **WHEN** a client calls the tool `get_weather` at `/mcp/home`
- **THEN** the request span is named `tools/call get_weather` and its arguments appear on no span

#### Scenario: Request with no model in the body

- **WHEN** a request arrives without a usable model field
- **THEN** the request span is still created, named `{gen_ai.operation.name}`

### Requirement: Child Spans for Each Decision Stage

Each inbound request span MUST have child spans for the stages that ran, in this order when they run: classification, policy evaluation, routing, and one child span per upstream attempt. A request that makes three attempts MUST produce three attempt spans under the same request span, whether they went to three candidates or included a retry.

#### Scenario: Failover across candidates

- **WHEN** routing returns candidates `[vllm-main, ollama-fallback]` and the first attempt fails before commit
- **THEN** the request span has two attempt spans as children, one per attempt, both nested under the same request span

### Requirement: Decision Attributes

The decision MUST be recorded as span attributes: the ordered candidate list, the winner, the policy result, the backends policy permitted when it limited them, and the reason each other backend lost or was never a candidate ([SPEC-0001](../request-routing/spec.md)). The winner is the backend that committed ([ADR-0007](../../../adrs/ADR-0007-trace-every-decision-with-opentelemetry.md)), not the first candidate, so it is recorded on the request span once known and left out when no backend committed. Concrete attribute names are listed in [Attribute Names](#attribute-names). Attributes MUST be set at span creation time when they are known, so sampling decisions can use them.

A request that has a session, as session pinning in [SPEC-0001](../request-routing/spec.md) defines it, MUST also carry two attributes on its request span: `switchman.session.pin`, the outcome of the pin (`new`, `kept`, `spilled` or `unavailable`), and `switchman.session.id`, the first 16 hex digits of the SHA-256 of the session header's value. Both MUST be absent when the request has no session.

No span MUST carry `lattice.eval.task_outcome`. switchman cannot know whether the task succeeded, so it leaves that attribute to whoever can.

#### Scenario: Candidate list and rejection reasons

- **WHEN** `vllm-main` and `ollama-fallback` are configured, and `ollama-fallback` is not eligible because its context is shorter than the request's token estimate
- **THEN** the routing span records the candidate list `[vllm-main]` and the rejection reason `context_length` for `ollama-fallback`, and the request span records `vllm-main` as the winner once it commits

#### Scenario: Tool call that fails after it was sent

- **WHEN** an MCP tool call that is not safe to repeat is sent to `a`, and `a` closes the connection without an answer
- **THEN** the only attempt span has `switchman.committed` true, `switchman.commit.cause` `sending` and an `error.type`, and the winner is `a`

#### Scenario: Winner after a failover

- **WHEN** routing returns `[vllm-main, ollama-fallback]`, `vllm-main` fails before commit and `ollama-fallback` commits
- **THEN** the request span records `ollama-fallback` as the winner

#### Scenario: Policy deny

- **WHEN** policy evaluation denies the request
- **THEN** the policy span records the deny result and the policy's reason, and the request span records the same policy result

#### Scenario: Session kept on its backend

- **WHEN** a request has a session whose pinned backend stays first, and the value of its session header is `session-1`
- **THEN** the request span records `switchman.session.pin` `kept` and `switchman.session.id` `84097828fc31a8c8`

#### Scenario: Request without a session

- **WHEN** a request carries none of the headers that name a session
- **THEN** the request span carries neither `switchman.session.pin` nor `switchman.session.id`

#### Scenario: Task outcome is left to others

- **WHEN** a request ends, whatever its outcome
- **THEN** no span carries `lattice.eval.task_outcome`

### Requirement: Time to First Chunk

For a streaming request the request span SHALL record `gen_ai.response.time_to_first_chunk`: the seconds from the start of the request span to the first content or tool-call delta, including failed attempts, retries and the time between them. The GenAI conventions define the attribute that way, for the whole logical operation, so it MUST NOT be used for a single attempt.

Each attempt span SHALL record `switchman.attempt.time_to_first_chunk`: the seconds from the start of that attempt to its first content or tool-call delta. Neither attribute SHALL be set when no such delta arrived.

#### Scenario: First chunk after a failover

- **WHEN** the attempt on `vllm-main` fails after 2.0 s without a content delta, and `ollama-fallback` sends its first content delta 0.5 s after its own attempt starts
- **THEN** the request span records at least 2.5 s, the second attempt span records 0.5 s, and the first attempt span records no value

### Requirement: Upstream Trace Context Propagation

switchman MUST propagate `traceparent` to the upstream backend on every attempt using the W3C trace context propagator, and MUST record the upstream's trace id on the attempt span when the backend exposes one. This lets a user jump from the router trace to the backend's own trace for the same request, when the backend emits one (vLLM does; Ollama does not today).

#### Scenario: Propagation to a vLLM backend

- **WHEN** switchman opens an upstream connection to a vLLM backend
- **THEN** the outbound request carries a `traceparent` header derived from the current attempt span's context

#### Scenario: Upstream trace id recorded

- **WHEN** the upstream responds in a way that exposes its trace id
- **THEN** the attempt span records that trace id, so the router trace links to the backend trace

### Requirement: OTLP Export to the Configured Endpoint

Spans MUST be exported as OTLP in JSON, posted over HTTP to `{otel.endpoint}/v1/traces`, where `otel.endpoint` is named by [SPEC-0006](../configuration/spec.md) and defaults to `http://127.0.0.1:4318`. This is the only format: switchman MUST NOT export protobuf or gRPC, and MUST offer no setting for the format. The W3C trace context propagator MUST be the global text-map propagator. Export runs in the background; span export MUST NOT block the request path, and export failures MUST NOT fail a request: a request's outcome is decided by routing and the backend alone.

#### Scenario: Endpoint configured

- **WHEN** `otel.endpoint` is set to a reachable OTLP endpoint and a request completes
- **THEN** the request trace is exported to that endpoint without adding synchronous latency to the request

#### Scenario: One format, one path

- **WHEN** a batch of spans is exported and `otel.endpoint` is `http://127.0.0.1:4318`
- **THEN** it is one HTTP `POST` to `http://127.0.0.1:4318/v1/traces` with content type `application/json`, and nothing else is sent to the collector

### Requirement: Tracing Can Be Disabled Without Affecting Routing

Tracing MUST be disableable through configuration alone, by the boolean `otel.enabled` of [SPEC-0006](../configuration/spec.md), which defaults to `true`. With `otel.enabled = false` switchman MUST install no exporter and MUST send nothing to `otel.endpoint`. When tracing is disabled, routing, policy evaluation and failover behavior MUST be identical to the enabled case: the same candidates, the same winner, the same commit point.

#### Scenario: Tracing disabled

- **WHEN** `otel.enabled = false` is set and two identical requests are sent
- **THEN** both requests are routed as in the enabled case, and no span leaves the process

#### Scenario: Tracing on by default

- **WHEN** no `otel` key is set and a request completes
- **THEN** its spans are exported to `http://127.0.0.1:4318/v1/traces`

### Requirement: No Message Content in Span Attributes

Span attributes MUST carry only the request view and the classifier labels. Raw message content MUST NOT appear in any span attribute. Classifier labels MAY be derived from content, but the content itself stays out of attributes. The raw value of a session header MUST NOT appear either, in an attribute or anywhere else switchman records: only its hash, `switchman.session.id`, is recorded.

#### Scenario: Content-free attributes

- **WHEN** a chat request with a long user message is traced
- **THEN** the spans record message roles, counts and the token estimate, plus classifier labels, but not the message text

#### Scenario: Session value stays out of the trace

- **WHEN** a request whose session header has the value `s3cr3t` is traced and fails on every candidate
- **THEN** no span, span event or log line holds `s3cr3t`, and the request span records `switchman.session.id` as `4e738ca5563c06cf`

### Requirement: Error Handling Standards

All error-producing operations MUST follow structured error handling:

- Errors MUST be wrapped with contextual information at each layer boundary (for example "failed to export trace batch: otlp endpoint unreachable: connection refused")
- Sentinel errors MUST be defined for domain-specific failure modes that callers need to distinguish programmatically
- Silent error swallowing MUST NOT occur: every error MUST be either returned to the caller, logged with sufficient context, or explicitly handled with a documented reason for suppression
- Structured logging MUST be used for error reporting (key-value pairs, not string interpolation)

#### Scenario: Export failure is logged

- **WHEN** the OTLP exporter fails to deliver a batch
- **THEN** the failure is logged with context (endpoint, batch size, cause) and does not surface as a request error

### Requirement: Concurrency Safety

All concurrent operations MUST follow safe concurrency patterns:

- Context propagation MUST be used for cancellation and timeout signaling across all concurrent boundaries (parent tasks, worker pools, background jobs)
- Worker lifecycle MUST be explicitly managed: all workers MUST have clean startup and graceful shutdown sequences, including flushing the span exporter on shutdown
- Race safety MUST be ensured: shared mutable state MUST be protected by appropriate synchronization primitives or eliminated via message passing
- Rules for changing shared state MUST be pure functions, tested directly; the project runs no race detector, so concurrency tests MUST cover cancellation explicitly (as in [SPEC-0001](../request-routing/spec.md))

#### Scenario: Exporter flush on shutdown

- **WHEN** switchman receives a shutdown signal
- **THEN** in-flight spans are flushed to the exporter before the process exits, and background export tasks shut down cleanly

## Attribute Names

`gen_ai.*` names follow the OpenTelemetry GenAI semantic conventions (status: Development, [opentelemetry.io](https://opentelemetry.io/docs/specs/semconv/gen-ai/)); `switchman.*` names are router-specific. Whether the GenAI conventions cover switchman's needs fully is an open question, recorded in [design.md](design.md).

**Request span**

| Attribute | Type | Notes |
|---|---|---|
| `gen_ai.operation.name` | string | `chat` for `/v1/chat/completions`, `execute_tool` for an MCP `tools/call`; absent for other MCP requests and for A2A |
| `a2a.method.name` | string | A2A only |
| `a2a.task.id` | string | A2A only, when the request or response has one |
| `mcp.method.name` | string | MCP only |
| `gen_ai.tool.name` | string | MCP `tools/call` only |
| `switchman.agent` | string | A2A only: the agent name from the path |
| `switchman.mcp.server` | string | MCP only: the server name from the path |
| `gen_ai.request.model` | string | Model from the request body |
| `gen_ai.request.stream` | boolean | Set when the request streams |
| `gen_ai.request.max_tokens` | int | When present in the request |
| `switchman.message.count` | int | Number of messages in the request |
| `switchman.message.roles` | string | Role census, e.g. `system:1,user:2,assistant:1` |
| `switchman.prompt.tokens` | int | Estimated prompt tokens (exact counts live on the attempt span) |
| `switchman.tool.names` | string[] | Tool names defined in the request |
| `switchman.auth.identity` | string | Authenticated identity, when one is established |
| `switchman.session.id` | string | First 16 hex digits of the SHA-256 of the session header's value; absent when the request has no session. The raw value is recorded nowhere |
| `gen_ai.response.time_to_first_chunk` | double | Seconds from the start of the request to the first content or tool-call delta, failed attempts included; streaming requests only |
| `switchman.winner` | string | Backend that committed; absent when none did |
| `switchman.session.pin` | string | What the session pin did ([ADR-0009](../../../adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin.md)): `new`, `kept`, `spilled` or `unavailable`; absent when the request has no session |
| `switchman.policy.result` | string | `allow`, `deny` or `error` |
| `switchman.candidate.skips` | any | Candidates passed over without an attempt after routing, with the reason, e.g. `[{"backend":"ollama-fallback","reason":"circuit_open"}]` |

**Classification span**

| Attribute | Type | Notes |
|---|---|---|
| `switchman.classifier` | string | Name of the classifier that ran |
| `switchman.labels` | string[] | Classifier labels, e.g. `topic=code`, `lang=rust` |

**Policy span**

| Attribute | Type | Notes |
|---|---|---|
| `switchman.policy.result` | string | `allow`, `deny` or `error` |
| `switchman.policy.reason` | string | Reason text when denied or in error |
| `switchman.policy.backends` | string[] | Backends policy permitted; absent when it did not limit them |

**Routing span**

| Attribute | Type | Notes |
|---|---|---|
| `switchman.candidates` | string[] | Ordered candidate backend names |
| `switchman.candidate.rejections` | any | Backends that were not eligible, with the reason, e.g. `[{"backend":"ollama-fallback","reason":"context_length"}]` |

**Attempt span (one per attempt)**

| Attribute | Type | Notes |
|---|---|---|
| `switchman.attempt.number` | int | 1-based attempt index; a retry of the same backend is a new attempt |
| `switchman.backend` | string | Backend name |
| `gen_ai.provider.name` | string | `openai` for OpenAI-compatible backends, `ollama` for Ollama, per the GenAI well-known values |
| `gen_ai.request.model` | string | Model requested of this backend |
| `server.address` / `server.port` | string / int | Backend endpoint behind any intermediary |
| `gen_ai.response.model` | string | Model name returned by the backend |
| `gen_ai.response.id` | string | Completion identifier from the backend |
| `gen_ai.response.finish_reasons` | string[] | Finish reasons, e.g. `["stop"]` |
| `gen_ai.usage.input_tokens` | int | Exact input tokens, when the backend reports them |
| `gen_ai.usage.output_tokens` | int | Exact output tokens, when the backend reports them |
| `switchman.attempt.time_to_first_chunk` | double | Seconds from the start of this attempt to its first content or tool-call delta; streaming requests only |
| `switchman.committed` | boolean | True once this attempt committed ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md)), whatever the cause |
| `switchman.commit.cause` | string | Why it committed: `content`, `answer` (an error of the backend's own) or `sending` (a request that is not safe to repeat); absent when it did not |
| `switchman.upstream.trace_id` | string | Upstream trace id, when exposed |
| `error.type` | string | Error class when the attempt ended in an error |
