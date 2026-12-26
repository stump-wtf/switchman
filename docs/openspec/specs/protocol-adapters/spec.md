---
status: draft
date: 2026-12-25
implements: [ADR-0008]
requires: [SPEC-0001]
---

# SPEC-0005: Protocol Adapters

## Graph Edges

- **Implements:** [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) — pluggable protocol adapters over one HTTP transport
- **Requires:** [SPEC-0001](../request-routing/spec.md) — request-routing, which consumes the parsed request view and capability constraints

## Overview

switchman inspects and manages protocols through a pluggable framework ([ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md)). Every protocol is an **adapter** behind one interface, and every adapter runs over one shared HTTP transport, HTTP/1.1 or HTTP/2. The first three adapters are OpenAI-compatible `/v1/chat/completions`, MCP and A2A.

An adapter turns its protocol into neutral terms. Requests become the content-free request view that policy and routing consume ([SPEC-0001](../request-routing/spec.md)). Response frames become effects that say when the first content arrives ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-first-content-byte.md)). A backend's MCP tool listing and an A2A agent card's skills become capability constraints, not mere labels.

## Requirements

### Requirement: Protocol Adapter Framework

switchman MUST reach every protocol through one adapter interface. An adapter is compiled in, registered in the binary by name, and implements one or both halves:

- **Traffic**: declares the routes it serves (method and path), reads a request into the request view and the content for classifiers, reads each response frame, changes a field for a backend, and writes an error in the protocol's own format.
- **Management**: discovers what a backend can do, as capability constraints, and refreshes it. Discovery belongs to the backend and not to a request, so a client that disconnects MUST NOT cancel it.

The following rules apply to every adapter:

- The decision core, routers, policy, classifiers and tracing MUST NOT use a type from one protocol or its SDK. Adding an adapter MUST NOT require a change to any of them.
- An adapter MUST NOT choose a backend, retry, evaluate policy or decide to fail over.
- A request view field that a protocol does not have MUST be absent, never filled with an invented value.
- Two adapters that declare the same method and path MUST fail startup with an error that names both.

#### Scenario: A new protocol

- **WHEN** an adapter for a protocol unknown to the rest of the code is registered
- **THEN** its requests are classified, checked by policy, routed, failed over and traced without a change outside the adapter and its registration

#### Scenario: Two adapters claim one route

- **WHEN** two registered adapters both declare `POST /v1/chat/completions`
- **THEN** startup fails and the error names both adapters

#### Scenario: Adapter without the traffic half

- **WHEN** the MCP adapter implements only management and a client sends a request to `/mcp`
- **THEN** no adapter declares the route and the client receives `404`

### Requirement: Shared HTTP Transport

The shell MUST own HTTP once for all adapters: the listener, the bearer token, the body limit, the connection pool to the backends, timeouts, cancellation and `traceparent`. An adapter MUST NOT open a listener or a connection of its own. An SDK that needs an HTTP client MUST be given the shared one.

- The listener MUST accept HTTP/1.1 and HTTP/2 on the same port, with the same behaviour.
- Without TLS there is no version negotiation. A client uses HTTP/2 only if it starts with it ("prior knowledge"), and switchman MUST use HTTP/1.1 to an `http://` backend unless that backend is configured for HTTP/2.
- A reset HTTP/2 stream is a client disconnect for that request alone. Other requests on the same connection MUST continue.
- Transports other than HTTP, such as MCP's stdio transport and WebSocket, are out of scope.

#### Scenario: Controls apply to a new adapter

- **WHEN** a token is configured and a request without one arrives on a route that a newly added adapter declares
- **THEN** it is rejected before the adapter reads the body, with no code for this in the adapter

#### Scenario: Both HTTP versions

- **WHEN** the same request is sent once over HTTP/1.1 and once over HTTP/2
- **THEN** both reach the same adapter and produce the same request view

#### Scenario: One of two HTTP/2 streams is cancelled

- **WHEN** two requests share an HTTP/2 connection and the client resets the first
- **THEN** the upstream request of the first is cancelled and the second keeps streaming

### Requirement: Frame Effects

For each frame of a streamed response an adapter MUST return exactly one effect, and the token usage if the frame carries any:

| Effect | Meaning |
|--------|---------|
| commit | The first content for the client has arrived. Later commits change nothing |
| fail | The backend reported a failure |
| end | The response is complete |
| neutral | None of these |

The state machine MUST act on effects only, never on a frame. Reading a frame MUST be a pure function of the frame. A response that is not streamed commits on its first body byte ([SPEC-0001](../request-routing/spec.md)); there the adapter only reads the usage.

#### Scenario: Neutral frames before content

- **WHEN** an adapter returns neutral, neutral and then commit
- **THEN** the attempt commits on the third frame and the first two are forwarded before it

### Requirement: Adapter Contract Tests

One set of tests MUST run against every registered adapter. It MUST check that the request view holds no content, that no frame before the first content commits, that errors are in the protocol's own format, and that the adapter makes no connection outside the shared transport. The tests MUST also register an adapter for an invented protocol and send requests through it from end to end.

#### Scenario: Content leaks into the request view

- **WHEN** an adapter copies message text into a request view field
- **THEN** the contract tests fail and name the adapter

### Requirement: Chat Completions Request Parsing

The `/v1/chat/completions` adapter MUST parse the request body into a request view containing: the `model` field, the `stream` flag, the message roles and message count, the tool definitions, and an estimated prompt token count. The estimate MUST be computed in the shell before routing; the exact token counts, when a backend reports them, are recorded on the attempt span per [SPEC-0004](../decision-tracing/spec.md).

#### Scenario: Full parse

- **WHEN** a request body contains `model`, `stream: true`, three messages (one system, two user) and two tool definitions
- **THEN** the request view records the model, the streaming flag, the role census `system:1,user:2`, the message count 3, both tool names, and a positive prompt token estimate

#### Scenario: Non-streaming request

- **WHEN** a request body omits the `stream` field
- **THEN** the request view records `stream` as false

### Requirement: SSE Response Parsing

The chat adapter's SSE parser MUST classify each frame as exactly one of seven kinds, each with a fixed effect:

- **content delta** (commit): a delta carrying non-empty text (`content`) or reasoning text (`reasoning_content` or `reasoning`)
- **tool-call delta** (commit): a delta carrying tool calls or tool-call argument fragments
- **role-only frame** (neutral): a delta carrying only a role, an empty string or other metadata such as `finish_reason`
- **keepalive frame** (neutral): an SSE comment line or empty-data frame used to hold the connection open
- **usage chunk** (neutral): a frame carrying a `usage` object and no delta
- **error frame** (fail): a frame carrying an `error` object, or one that does not parse
- **end marker** (end): `data: [DONE]`

A frame that carries both a delta and `usage` is classified by its delta, and its usage is still recorded. A content delta or a tool-call delta commits the attempt per [ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-first-content-byte.md); no other kind does. Before commit an error frame is an attempt failure; after commit it passes through unchanged.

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

### Requirement: MCP Tool Listing as Capability Constraint

The MCP adapter MUST list a backend's tools over Streamable HTTP using `rmcp` in the client role (`rmcp` implements MCP revision `2026-07-28` and is compatible with `2025-11-25`), and MUST expose the resulting tool names as a capability constraint that routing consumes: a backend known to lack a tool the request defines is not eligible, whichever router is configured ([SPEC-0001](../request-routing/spec.md)). A backend with no MCP server configured has no listing; its tool constraint is unknown, never empty, and it stays eligible. The tool listing MUST be fetched with a bounded timeout and cached per backend; a failed listing MUST NOT take the backend out of rotation by itself, but MUST be recorded so routing can account for it.

#### Scenario: Backend lists tools

- **WHEN** switchman connects to an MCP-capable backend and lists its tools
- **THEN** the backend's capability constraint contains the listed tool names, and a later request defining those tools can route to the backend

#### Scenario: Listing fails

- **WHEN** the tool listing for a backend fails within its timeout
- **THEN** the failure is recorded, the backend stays eligible, and routing sees that its tool constraint is unknown rather than empty

#### Scenario: Backend without an MCP server

- **WHEN** a request defines a tool and a backend is a plain model server with no MCP server configured
- **THEN** its tool constraint is unknown and the backend stays eligible

### Requirement: A2A Agent Card Skills as Capability Constraint

The A2A adapter MUST read an agent's card using the `a2a-lf` core types (0.4.x; the client crate `a2a-client-lf` is on 0.3.x and depends on the same `a2a-lf` 0.4.x types) and MUST expose the card's declared skills as a capability constraint in the same shape as MCP tool listings, so routing can treat both uniformly. It uses A2A's JSON-RPC and HTTP+JSON bindings; the gRPC binding is not supported yet.

#### Scenario: Agent card parsed

- **WHEN** switchman reads an A2A agent card declaring skills `summarize` and `translate`
- **THEN** the agent's capability constraint contains both skills, and routing can match a request against them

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
- Sentinel errors MUST be defined for domain-specific failure modes that callers need to distinguish programmatically (oversized body, malformed frame, listing timeout)
- Silent error swallowing MUST NOT occur: every error MUST be either returned to the caller, logged with sufficient context, or explicitly handled with a documented reason for suppression
- Structured logging MUST be used for error reporting (key-value pairs, not string interpolation)

#### Scenario: Malformed frame

- **WHEN** an SSE frame fails to parse as JSON
- **THEN** the error is wrapped with the frame kind and backend context, logged, and the stream handling decides whether to pass it through or end the attempt

### Requirement: Concurrency Safety

All concurrent operations MUST follow safe concurrency patterns:

- Context propagation MUST be used for cancellation and timeout signaling across all concurrent boundaries (parent tasks, worker pools, background jobs), including the MCP tool-listing timeout
- Worker lifecycle MUST be explicitly managed: background listing and cache-refresh tasks MUST have clean startup and graceful shutdown sequences
- Race safety MUST be ensured: shared mutable state (per-backend capability caches) MUST be protected by appropriate synchronization primitives or eliminated via message passing
- Rules for changing shared state MUST be pure functions, tested directly; the project runs no race detector, so concurrency tests MUST cover cancellation explicitly (as in [SPEC-0001](../request-routing/spec.md))

#### Scenario: Cancellation during listing

- **WHEN** switchman shuts down while a backend's tool listing is in flight
- **THEN** the listing task observes cancellation through context propagation and stops without leaking the connection

## Security Requirements

switchman is a loopback-or-LAN homelab proxy: it listens on `127.0.0.1:8080` by default and is meant to sit behind the user's own network edge, not the public internet. The HTTP surface and its controls are specified in [SPEC-0001](../request-routing/spec.md); this section restates them for the adapters and MUST NOT differ.

### Endpoints

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| POST | /v1/chat/completions | Required | Chat completions proxy. Auth is required whenever a token is configured; without a token the proxy only starts on a loopback address, where the endpoint is open |
| GET | /healthz | Public | Health check: required for load balancer and uptime probes, which cannot hold tokens; exposes only liveness, no configuration or content |

### Authentication

The token is the `auth.token` setting of [SPEC-0006](../configuration/spec.md). When it is configured, every request to a route that an adapter declares, today `/v1/chat/completions`, MUST present it (for example `Authorization: Bearer <token>`); a missing or wrong token MUST be rejected before routing. When no token is configured, the proxy MUST refuse to start on a non-loopback address, so the open endpoint is reachable from the host alone. The authenticated identity, when one is established, feeds the request view (`switchman.auth.identity`).

### Rate Limiting

No per-client rate limiting in this capability. Justification: a homelab proxy serves a known small set of clients on a trusted LAN. The global cap on in-flight requests (`503` when exceeded) and the attempt timeout from SPEC-0001 bound the load, with the body size limit below. Operators who need per-client limits should put the router behind their existing edge proxy.

### Security Headers

All HTTP responses MUST include the following security headers:

- `Content-Security-Policy`: `default-src 'none'`, because switchman serves no HTML
- `X-Frame-Options`: `DENY`
- `X-Content-Type-Options`: `nosniff`
- `Referrer-Policy`: `no-referrer`

### Request Body Size Limits

All endpoints that accept request bodies MUST enforce size limits. Default limit: 8 MiB, set by SPEC-0001; the limit is configurable (`limits.request_body_bytes`), and base64 attachments may need a higher one. Bodies over the limit are rejected with 413 before parsing, bounding memory allocation per request.

### CSRF Protection

State-changing endpoints (POST `/v1/chat/completions`) use token auth in a header, not cookies, so the classic cookie-based CSRF vector does not apply: a cross-site form post cannot attach an `Authorization` header, and switchman sets no session cookies. When no token is configured, CSRF protection is delegated to network placement (loopback only); this is an accepted trade-off for the homelab posture and is revisited if switchman grows cookie-based auth.

### Redirect Validation

switchman performs no HTTP redirects with user-supplied URLs in this capability: upstream backends are operator-configured, not request-derived, and the response path streams backend frames through without rewriting locations. If a future capability adds redirects (for example an A2A registry hop), the redirect target MUST be validated against the configured backend allowlist and open redirects MUST NOT be permitted.

## Implementation Notes

- The `/v1/chat` types are hand-written with `serde`; there is no alternative worth adopting beyond the official SDKs.
- MCP client support uses `rmcp` (https://crates.io/crates/rmcp, https://modelcontextprotocol.io).
- A2A support uses `a2a-lf` and `a2a-client-lf` from the official `a2aproject/a2a-rs` repository (https://crates.io/crates/a2a-lf, https://a2a-protocol.org).
