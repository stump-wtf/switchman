---
status: draft
date: 2026-12-25
implements: [ADR-0008]
requires: [SPEC-0001]
---

# SPEC-0005: Protocol Adapters

## Graph Edges

- **Implements:** [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat.md) — pluggable protocol adapters over one HTTP transport
- **Requires:** [SPEC-0001](../request-routing/spec.md) — request-routing, which consumes the parsed request view and capability constraints

## Overview

switchman inspects and manages protocols through a pluggable framework ([ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat.md)). Every protocol is an **adapter** behind one interface, and every adapter runs over one shared HTTP transport, HTTP/1.1 or HTTP/2. The first adapter carries client traffic: OpenAI-compatible `/v1/chat/completions`.

An adapter turns its protocol into neutral terms. Requests become the content-free request view that policy and routing consume ([SPEC-0001](../request-routing/spec.md)). Responses become effects that say when an attempt commits, fails or ends ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md)).

## Requirements

### Requirement: Protocol Adapter Framework

switchman MUST reach every protocol through one adapter interface. An adapter is compiled in, registered in the binary by name, and implements one or both halves:

- **Traffic**: declares the routes it serves (method and path), reads a request into the request view and the content for classifiers, says whether the request is safe to repeat, reads each frame of a streamed response and the body of any other, changes a field for a backend, and writes an error in the protocol's own format.
- **Management**: discovers what a backend can do, as capability constraints, and refreshes it. Discovery belongs to the backend and not to a request, so a client that disconnects MUST NOT cancel it.

The following rules apply to every adapter:

- The decision core, routers, policy, classifiers and tracing MUST NOT use a type from one protocol or its SDK. Adding an adapter MUST NOT require a change to any of them.
- An adapter MUST NOT choose a backend, retry, evaluate policy or decide to fail over.
- A request view field that a protocol does not have MUST be absent, never filled with an invented value.
- Two adapters that declare the same method and path MUST fail startup with an error that names both.
- For the chat adapter, an error that switchman writes itself MUST be in OpenAI's error form, with the status and code that [SPEC-0001](../request-routing/spec.md) fixes for its case.

#### Scenario: A new protocol

- **WHEN** an adapter for a protocol unknown to the rest of the code is registered
- **THEN** its requests are classified, checked by policy, routed, failed over and traced without a change outside the adapter and its registration

#### Scenario: Two adapters claim one route

- **WHEN** two registered adapters both declare `POST /v1/chat/completions`
- **THEN** startup fails and the error names both adapters

#### Scenario: Adapter without the traffic half

- **WHEN** an adapter implements only management
- **THEN** it declares no route, and a request for its protocol receives `404`

#### Scenario: Chat error in the chat form

- **WHEN** a chat request names a `model` that no backend lists
- **THEN** the client receives status `404` and a JSON body whose `error` object has the fields `message`, `type`, `param` and `code`, with `code` `model_not_found`

### Requirement: Shared HTTP Transport

The shell MUST own HTTP once for all adapters: the listener, the bearer token, the body limit, the connection pool to the backends, timeouts, cancellation and `traceparent`. An adapter MUST NOT open a listener or a connection of its own. An SDK that needs an HTTP client MUST be given the shared one.

- The listener MUST accept HTTP/1.1 and HTTP/2 on the same port, with the same behaviour.
- Without TLS there is no version negotiation. A client uses HTTP/2 only if it starts with it ("prior knowledge"), and switchman MUST use HTTP/1.1 to an `http://` backend unless that backend is configured for HTTP/2.
- A reset HTTP/2 stream is a client disconnect for that request alone. Other requests on the same connection MUST continue.
- To the backend, the shell MUST forward the client's headers except the hop-by-hop ones, `Host`, `Content-Length`, `Authorization`, `Cookie` and `Origin`. The bearer token that a client presents to switchman is therefore not forwarded. A backend's own credentials come from its configuration, the `api_key` of [SPEC-0006](../configuration/spec.md).
- To the client, the shell MUST forward the backend's headers except the hop-by-hop ones, `Set-Cookie` and every `Access-Control-*` field. Some local servers answer with `Access-Control-Allow-Origin: *`, which would undo the `Origin` rule.
- A header is hop-by-hop when it is `Connection`, when `Connection` names it as a connection option, or when it is one of `Proxy-Connection`, `Keep-Alive`, `Proxy-Authenticate`, `Proxy-Authorization`, `TE`, `Trailer`, `Transfer-Encoding` and `Upgrade` ([RFC 9110, Section 7.6.1](https://www.rfc-editor.org/rfc/rfc9110.html#section-7.6.1) and the hop-by-hop list of [RFC 7230, Section 6.1](https://www.rfc-editor.org/rfc/rfc7230.html#section-6.1)).
- A request with an `Origin` header MUST be rejected with `403` unless that origin is allowed. None is allowed by default. Otherwise any web page the user opens could send requests to the backends through a loopback proxy that has no token.
- A body in which a key that switchman reads appears twice MUST be rejected with `400`. Policy could otherwise judge one value while the backend uses the other.
- Transports other than HTTP are out of scope.

#### Scenario: Controls apply to a new adapter

- **WHEN** a token is configured and a request without one arrives on a route that a newly added adapter declares
- **THEN** it is rejected before the adapter reads the body, with no code for this in the adapter

#### Scenario: Both HTTP versions

- **WHEN** the same request is sent once over HTTP/1.1 and once over HTTP/2
- **THEN** both reach the same adapter and produce the same request view

#### Scenario: Web page calls a local tool

- **WHEN** no token is configured and a page from `https://example.com` posts a chat request to `http://127.0.0.1:8080/v1/chat/completions`
- **THEN** the request is rejected with `403` and no backend is contacted

#### Scenario: Tool name sent twice

- **WHEN** one object of a chat request's `tools` array contains `"name": "get_weather"` and `"name": "delete_all"`
- **THEN** the request is rejected with `400` before policy runs

#### Scenario: One of two HTTP/2 streams is cancelled

- **WHEN** two requests share an HTTP/2 connection and the client resets the first
- **THEN** the upstream request of the first is cancelled and the second keeps streaming

#### Scenario: Client's credentials stay with switchman

- **WHEN** a client sends `Authorization`, `Cookie`, `x-session-id` and `accept` with a chat request
- **THEN** the backend receives `x-session-id` and `accept`, and neither `Authorization` nor `Cookie`

#### Scenario: Backend's CORS answer is dropped

- **WHEN** a backend answers with `Access-Control-Allow-Origin: *` and `Set-Cookie`
- **THEN** the client receives neither field

#### Scenario: Connection fields are not forwarded

- **WHEN** a client sends `Connection: keep-alive` and `Keep-Alive: timeout=5`
- **THEN** the backend receives neither field

### Requirement: Response Effects

An adapter MUST return exactly one effect for each frame of a streamed response, and one for the body of an error response that is not streamed. With it comes the token usage, when there is any:

| Effect | Meaning |
|--------|---------|
| commit | The first content for the client has arrived. Later commits change nothing |
| answer | The backend ended the response with an error of its own, such as a `400` carrying the backend's OpenAI-style error body |
| fail | The backend failed |
| end | The response is complete |
| neutral | None of these |

Reading a frame or a body MUST be a pure function of the bytes and the HTTP status. The body of an error response MUST be read up to a size limit before the adapter is asked; one that is longer is a failure. From the body of a successful response that is not streamed the adapter only reads the usage, because the first byte already commits.

#### Scenario: Neutral frames before content

- **WHEN** an adapter returns neutral, neutral and then commit
- **THEN** the attempt commits on the third frame and the first two are forwarded before it

### Requirement: Chat Error Statuses

The chat adapter MUST read the non-`2xx` status of a backend's answer before commit by this table. An answer commits the attempt and reaches the client unchanged ([SPEC-0001](../request-routing/spec.md)). A fail is an attempt failure, and the machine fails over.

| Backend status | Effect | Why |
|---|---|---|
| `400`, `413`, `422` | answer | The request is wrong everywhere. Failing over would open the breaker of every backend |
| Any other non-`2xx`, including `3xx`, `401`, `404`, `429` and `5xx` | fail | Another backend may work |

#### Scenario: Request the backend refuses

- **WHEN** `a` answers a chat request with status `400`, `413` or `422`, and `b` is the next candidate
- **THEN** the adapter returns answer, the client receives that response unchanged and `b` is not contacted

#### Scenario: Status that belongs to the backend

- **WHEN** `a` answers a chat request with status `401`, `404`, `429` or `5xx`
- **THEN** the adapter returns fail, and the request goes to the next candidate

#### Scenario: Redirect

- **WHEN** `a` answers a chat request with status `302`
- **THEN** the adapter returns fail, the redirect is not followed, and the request goes to the next candidate

### Requirement: State Machine Events

The state machine MUST act on events only, never on a frame, a body or a protocol. The shell MUST report the events of [SPEC-0001](../request-routing/spec.md) as follows, for every adapter:

| Event | Reported when |
|-------|---------------|
| `Commit`, cause `sending` | The shell starts to send a request that the adapter marked as not safe to repeat |
| `Commit`, cause `content` | The effect is commit, or the first body byte of a successful response that is not streamed arrives |
| `Commit`, cause `answer`, then `Completed` | The effect is answer |
| `UpstreamError` | The effect is fail, the connection cannot be made or breaks, or the attempt times out before commit |
| `Completed` | The effect is end, or the body of a successful response that is not streamed ends |
| `Skipped` | The circuit breaker is open when an attempt is due |

#### Scenario: Error answer in a response that is not streamed

- **WHEN** a client sends a chat request without `stream`, and the backend answers with status `400` and its OpenAI-style error body
- **THEN** the adapter returns answer, the shell reports `Commit` and then `Completed`, and the error reaches the client unchanged

#### Scenario: Request that is not safe to repeat

- **WHEN** the adapter marks a request as not safe to repeat and the connection to the backend is established
- **THEN** the shell reports `Commit` before it sends the first byte, and asks the adapter only when the response arrives

### Requirement: Adapter Contract Tests

One set of tests MUST run against every registered adapter. It MUST check that the request view holds no content, that no frame commits before the first content or an error answer, that errors are in the protocol's own format, and that the adapter makes no connection outside the shared transport. The tests MUST also register an adapter for an invented protocol and send requests through it from end to end.

#### Scenario: Content leaks into the request view

- **WHEN** an adapter copies message text into a request view field
- **THEN** the contract tests fail and name the adapter

### Requirement: Chat Completions Request Parsing

The `/v1/chat/completions` adapter MUST parse the request body into a request view containing: the `model` field, the `stream` flag, the message roles and message count, the tool definitions, and an estimated prompt token count. The estimate MUST be computed in the shell before routing; the exact token counts, when a backend reports them, are recorded on the attempt span per [SPEC-0004](../decision-tracing/spec.md). A body without a `model` field MUST be rejected with `400` before policy runs, in OpenAI's error form as [SPEC-0001](../request-routing/spec.md) requires of chat errors. No backend is contacted.

#### Scenario: Full parse

- **WHEN** a request body contains `model`, `stream: true`, three messages (one system, two user) and two tool definitions
- **THEN** the request view records the model, the streaming flag, the role census `system:1,user:2`, the message count 3, both tool names, and a positive prompt token estimate

#### Scenario: Non-streaming request

- **WHEN** a request body omits the `stream` field
- **THEN** the request view records `stream` as false

#### Scenario: Request without a model

- **WHEN** a request body has messages but no `model` field
- **THEN** the client receives `400` in OpenAI's error form before policy runs, and no backend is contacted

### Requirement: SSE Response Parsing

The chat adapter's SSE parser MUST classify each frame as exactly one of seven kinds, each with a fixed effect:

- **content delta** (commit): a delta carrying non-empty text (`content`) or reasoning text (`reasoning_content` or `reasoning`)
- **tool-call delta** (commit): a delta carrying tool calls or tool-call argument fragments
- **role-only frame** (neutral): a delta carrying only a role, an empty string or other metadata such as `finish_reason`
- **keepalive frame** (neutral): an SSE comment line or empty-data frame used to hold the connection open
- **usage chunk** (neutral): a frame carrying a `usage` object and no delta
- **error frame** (fail): a frame carrying an `error` object, or one that does not parse
- **end marker** (end): `data: [DONE]`

A frame that carries both a delta and `usage` is classified by its delta, and its usage is still recorded. A content delta or a tool-call delta commits the attempt per [ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md); no other kind does. Before commit an error frame is an attempt failure; after commit it passes through unchanged.

#### Scenario: Role-only frame does not commit

- **WHEN** the first frame from a backend is a role-only frame (`delta` with `role: "assistant"` and an absent or empty `content`)
- **THEN** the frame is classified as role-only and the attempt stays in the `Attempting` state

#### Scenario: Content delta commits

- **WHEN** a subsequent frame carries a non-empty content delta
- **THEN** the frame is classified as a content delta and the attempt commits to its backend

#### Scenario: Keepalive frame

- **WHEN** a frame arrives as an SSE comment line (for example `: keepalive`)
- **THEN** the frame is classified as a keepalive frame and does not commit; it reaches the client only if the attempt has committed or later commits

#### Scenario: Reasoning delta commits

- **WHEN** the first non-role frame carries `reasoning_content` and no `content`
- **THEN** the frame is classified as a content delta and the attempt commits to its backend

#### Scenario: Error frame before content

- **WHEN** a backend answers `200`, sends a role-only frame and then a frame carrying an `error` object
- **THEN** the attempt fails, nothing has reached the client, and the state machine moves on

### Requirement: Usage Recorded Exactly When Present

When a backend reports token usage (a `usage` chunk in a streaming response, or a `usage` object in a non-streaming response), switchman MUST record the exact counts as reported: input tokens, output tokens, and any cached or reasoning token breakdowns the backend provides. When no usage is reported, switchman MUST rely on the prompt token estimate from the request view and MUST NOT synthesize exact counts.

#### Scenario: Streaming usage chunk

- **WHEN** a streaming response ends with a chunk carrying `usage` with prompt and completion token counts
- **THEN** the attempt span records those exact counts

#### Scenario: No usage reported

- **WHEN** a backend streams content and closes without a usage chunk
- **THEN** no exact usage is recorded, and the request view's estimate remains the only token figure

### Requirement: Request Body Size Limit

Every endpoint that accepts a request body MUST enforce a configured size limit. A body larger than the limit MUST be rejected with HTTP 413 before the body is parsed, and the rejection MUST NOT consume an upstream attempt. The limit is the `limits.request_body_bytes` setting of [SPEC-0006](../configuration/spec.md); see the Security Requirements section below.

#### Scenario: Oversized body

- **WHEN** a `POST /v1/chat/completions` body exceeds the configured limit
- **THEN** switchman responds 413 without opening an upstream connection

#### Scenario: Body within the limit

- **WHEN** a request body is within the configured limit
- **THEN** the body is parsed normally and routing proceeds

### Requirement: Unknown Fields Forwarded Unchanged

Fields in a request body that switchman does not recognise MUST reach the backend with their name and value unchanged, so new OpenAI-compatible fields work without a switchman release. Parsing MUST be additive: switchman reads the fields it needs for the request view and drops none.

- When switchman changes nothing in the body, it MUST forward the bytes it received.
- When it changes a field (for example `model`, for a backend that knows the model by another name), it MUST replace only that field. Every other top-level field MUST keep its value as the exact JSON text the client sent, nested content included. The order of the top-level fields and the whitespace between them MAY change.

#### Scenario: Unknown field passes through

- **WHEN** a request body contains a field switchman does not model (for example a vendor-specific `reasoning_effort` knob)
- **THEN** the field appears in the body forwarded to the winning backend, unchanged

#### Scenario: Body forwarded without changes

- **WHEN** switchman has no field to change for the chosen backend
- **THEN** the backend receives the same bytes the client sent

#### Scenario: Number in an unknown field

- **WHEN** a request contains `"seed": 12345678901234567890123` and switchman replaces `model`
- **THEN** the backend receives `12345678901234567890123`, not `1.2345678901234568e+22`

### Requirement: Error Handling Standards

All error-producing operations MUST follow structured error handling:

- Errors MUST be wrapped with contextual information at each layer boundary (for example "failed to parse SSE frame: invalid JSON: expected value at line 1 column 5")
- Sentinel errors MUST be defined for domain-specific failure modes that callers need to distinguish programmatically (oversized body, malformed frame)
- Silent error swallowing MUST NOT occur: every error MUST be either returned to the caller, logged with sufficient context, or explicitly handled with a documented reason for suppression
- Structured logging MUST be used for error reporting (key-value pairs, not string interpolation)

#### Scenario: Malformed frame

- **WHEN** an SSE frame fails to parse as JSON
- **THEN** the error is wrapped with the frame kind and backend context, logged, and the stream handling decides whether to pass it through or end the attempt

### Requirement: Concurrency Safety

All concurrent operations MUST follow safe concurrency patterns:

- Context propagation MUST be used for cancellation and timeout signaling across all concurrent boundaries (parent tasks, worker pools, background jobs)
- Worker lifecycle MUST be explicitly managed: background tasks MUST have clean startup and graceful shutdown sequences
- Race safety MUST be ensured: shared mutable state MUST be protected by appropriate synchronization primitives or eliminated via message passing
- Rules for changing shared state MUST be pure functions, tested directly; the project runs no race detector, so concurrency tests MUST cover cancellation explicitly (as in [SPEC-0001](../request-routing/spec.md))

## Security Requirements

switchman is a loopback-or-LAN homelab proxy: it listens on `127.0.0.1:8080` by default and is meant to sit behind the user's own network edge, not the public internet. The HTTP surface and its controls are specified in [SPEC-0001](../request-routing/spec.md); this section restates them for the adapters and MUST NOT differ.

### Endpoints

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| POST | /v1/chat/completions | Required | Chat completions proxy. Auth is required whenever a token is configured; without a token the proxy only starts on a loopback address, where the endpoint is open |
| GET | /v1/models | Required | The models the configuration serves. Answered from configuration, so no backend is contacted; same rule for the token |
| GET | /healthz | Public | Health check: required for load balancer and uptime probes, which cannot hold tokens; exposes only liveness, no configuration or content |

### Authentication

The token is the `auth.token` setting of [SPEC-0006](../configuration/spec.md). When it is configured, every request to a route that an adapter declares MUST present it (for example `Authorization: Bearer <token>`); a missing or wrong token MUST be rejected before routing. When no token is configured, the proxy MUST refuse to start on a non-loopback address, so the open endpoint is reachable from the host alone. The authenticated identity, when one is established, feeds the request view (`switchman.auth.identity`).

### Rate Limiting

No per-client rate limiting in this capability. Justification: a homelab proxy serves a known small set of clients on a trusted LAN. The global cap on in-flight requests (`limits.in_flight`, `503` when exceeded) and the attempt timeout from SPEC-0001 bound the load, with the body size limit below. Operators who need per-client limits should put the router behind their existing edge proxy.

### Security Headers

All HTTP responses MUST include the following security headers:

- `Content-Security-Policy`: `default-src 'none'`, because switchman serves no HTML
- `X-Frame-Options`: `DENY`
- `X-Content-Type-Options`: `nosniff`
- `Referrer-Policy`: `no-referrer`

### Request Body Size Limits

All endpoints that accept request bodies MUST enforce size limits. Default limit: 8 MiB, set by SPEC-0001; the limit is configurable (`limits.request_body_bytes`), and base64 attachments may need a higher one. Bodies over the limit are rejected with 413 before parsing, bounding memory allocation per request.

### CSRF Protection

All routes use token auth in a header, not cookies, so a cross-site form post cannot attach credentials. That does not protect a proxy without a token: a page in the user's browser can still send a request to a loopback address. The `Origin` rule of the shared transport closes this for every adapter.

### Redirect Validation

switchman performs no HTTP redirects with user-supplied URLs in this capability: upstream backends are operator-configured, not request-derived, and the response path streams backend frames through without rewriting locations. If a future capability adds redirects, the redirect target MUST be validated against the configured backend allowlist and open redirects MUST NOT be permitted.

## Implementation Notes

- The `/v1/chat` types are hand-written with `serde`; there is no alternative worth adopting beyond the official SDKs.
