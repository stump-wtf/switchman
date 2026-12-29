---
status: draft
date: 2026-12-25
implements: [ADR-0008, ADR-0010]
requires: [SPEC-0001]
---

# SPEC-0005: Protocol Adapters

## Graph Edges

- **Implements:** [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) — pluggable protocol adapters over one HTTP transport
- **Implements:** [ADR-0010](../../../adrs/ADR-0010-agentgateway-behind-switchman-before-takeover.md) — put agentgateway behind switchman for A2A before taking it over
- **Requires:** [SPEC-0001](../request-routing/spec.md) — request-routing, which consumes the parsed request view and capability constraints

## Overview

switchman inspects and manages protocols through a pluggable framework ([ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md)). Every protocol is an **adapter** behind one interface, and every adapter runs over one shared HTTP transport, HTTP/1.1 or HTTP/2. The first three adapters all carry client traffic and are built in this order: OpenAI-compatible `/v1/chat/completions`, A2A, MCP.

An adapter turns its protocol into neutral terms. Requests become the content-free request view that policy and routing consume ([SPEC-0001](../request-routing/spec.md)). Responses become effects that say when an attempt commits, fails or ends ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md)). A backend's MCP tool listing becomes a capability constraint on MCP tool calls, not a mere label, and an A2A task stays with the agent that created it.

## Requirements

### Requirement: Protocol Adapter Framework

switchman MUST reach every protocol through one adapter interface. An adapter is compiled in, registered in the binary by name, and implements one or both halves:

- **Traffic**: declares the routes it serves (method and path), reads a request into the request view and the content for classifiers, says whether the request is safe to repeat and which task it belongs to, reads each frame of a streamed response and the body of any other, changes a field for a backend, and writes an error in the protocol's own format.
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
- To the backend, the shell MUST forward the client's headers except the hop-by-hop ones, `Host`, `Content-Length`, `Authorization`, `Cookie` and `Origin`. The bearer token that a client presents to switchman is therefore not forwarded. A backend's own credentials come from its configuration, the `api_key` of [SPEC-0006](../configuration/spec.md). The one exception is a backend with `forward_authorization`, below, under "A2A Through a Gateway".
- To the client, the shell MUST forward the backend's headers except the hop-by-hop ones, `Set-Cookie` and every `Access-Control-*` field. Some local servers answer with `Access-Control-Allow-Origin: *`, which would undo the `Origin` rule.
- A header is hop-by-hop when it is `Connection`, when `Connection` names it as a connection option, or when it is one of `Proxy-Connection`, `Keep-Alive`, `Proxy-Authenticate`, `Proxy-Authorization`, `TE`, `Trailer`, `Transfer-Encoding` and `Upgrade` ([RFC 9110, Section 7.6.1](https://www.rfc-editor.org/rfc/rfc9110.html#section-7.6.1) and the hop-by-hop list of [RFC 7230, Section 6.1](https://www.rfc-editor.org/rfc/rfc7230.html#section-6.1)).
- A request with an `Origin` header MUST be rejected with `403` unless that origin is allowed. None is allowed by default. Otherwise any web page the user opens could start agents and tools through a loopback proxy that has no token.
- A body in which a key that switchman reads appears twice MUST be rejected with `400`. Policy could otherwise judge one value while the backend uses the other.
- Transports other than HTTP, such as MCP's stdio transport and WebSocket, are out of scope.

#### Scenario: Controls apply to a new adapter

- **WHEN** a token is configured and a request without one arrives on a route that a newly added adapter declares
- **THEN** it is rejected before the adapter reads the body, with no code for this in the adapter

#### Scenario: Both HTTP versions

- **WHEN** the same request is sent once over HTTP/1.1 and once over HTTP/2
- **THEN** both reach the same adapter and produce the same request view

#### Scenario: Web page calls a local tool

- **WHEN** no token is configured and a page from `https://example.com` posts a tool call to `http://127.0.0.1:8080/mcp/home`
- **THEN** the request is rejected with `403` and no backend is contacted

#### Scenario: Tool name sent twice

- **WHEN** a tool call contains `"name": "get_weather"` and `"name": "delete_all"` in the same object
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

An adapter MUST return exactly one effect for each frame of a streamed response, and one for the body of an error response that is not streamed. With it come the token usage and the task and context IDs, if there are any:

| Effect | Meaning |
|--------|---------|
| commit | The first content for the client has arrived. Later commits change nothing |
| answer | The backend ended the response with an error of its own, such as a JSON-RPC error that rejects the request |
| fail | The backend failed |
| end | The response is complete |
| neutral | None of these |

Reading a frame or a body MUST be a pure function of the bytes and the HTTP status. The body of an error response MUST be read up to a size limit before the adapter is asked; one that is longer is a failure. From the body of a successful response that is not streamed the adapter only reads the usage and the IDs, because the first byte already commits.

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

- **WHEN** a client calls `GetTask`, and the agent answers with status `400` and a JSON-RPC error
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

### Requirement: MCP Tool Listing as Capability Constraint

The MCP adapter MUST list a backend's tools over Streamable HTTP using `rmcp` in the client role (`rmcp` implements MCP revision `2026-07-28` and is compatible with `2025-11-25`), and MUST expose the resulting tool names as a capability constraint that routing consumes: a backend known to lack the tool that a `tools/call` names is not eligible, whichever router is configured ([SPEC-0001](../request-routing/spec.md)). The constraint MUST apply to MCP tool calls only. The `tools` of a chat request are functions that the client runs, so they MUST NOT be compared with a listing. The tool listing MUST be fetched with a bounded timeout and cached per backend; a failed listing MUST NOT take the backend out of rotation by itself, but MUST be recorded so routing can account for it.

#### Scenario: Backend lists tools

- **WHEN** switchman connects to an MCP-capable backend and lists its tools
- **THEN** the backend's capability constraint contains the listed tool names, and a later call to one of those tools can route to the backend

#### Scenario: Listing fails

- **WHEN** the tool listing for a backend fails within its timeout
- **THEN** the failure is recorded, the backend stays eligible, and routing sees that its tool constraint is unknown rather than empty

#### Scenario: Chat request that defines tools

- **WHEN** a chat request defines the tool `bash` and no tool listing contains it
- **THEN** the chat backends stay eligible, and policy still sees `bash` in the request view

### Requirement: A2A Traffic

The A2A adapter MUST serve each configured agent under `/a2a/{agent}`. `{agent}` is a name the operator gives to one or more backends. Backends with the same agent name are interchangeable: a new message can go to any of them, and they are failover candidates for each other. The adapter uses the `a2a-lf` core types (0.4.x; the client crate `a2a-client-lf` is on 0.3.x and depends on the same `a2a-lf` 0.4.x types).

- `POST /a2a/{agent}` carries the JSON-RPC binding. The HTTP+JSON and gRPC bindings are not supported yet, and a backend that offers no JSON-RPC interface MUST be reported as a configuration error.
- `GET /a2a/{agent}/.well-known/agent-card.json` returns the card of one of the agent's backends with these changes: `supportedInterfaces` lists only switchman's own endpoint, `securitySchemes` and `securityRequirements` describe switchman's bearer token, and `signatures` is removed because it no longer matches. A backend with `forward_authorization` is the exception: its card passes through unchanged, under "A2A Through a Gateway".
- `SendMessage`, `SendStreamingMessage` and `CreateTaskPushNotificationConfig` are not safe to repeat and commit on sending ([SPEC-0001](../request-routing/spec.md)). All other methods are safe to repeat.
- A JSON-RPC error with an HTTP status below 500 is the agent's answer. It commits and reaches the client unchanged.
- The text parts of a message are the content for classifiers.
- A client that disconnects ends the stream, not the task. Push notifications go from the agent straight to the client's webhook and do not pass through switchman.

An A2A message does not name a skill. The client picks an agent by the skills in its card, so skills MUST NOT decide whether a backend is eligible.

#### Scenario: New message, first agent down

- **WHEN** backends `a` and `b` both serve agent `research`, `a` refuses connections and a client sends a new message to `/a2a/research`
- **THEN** `b` receives the message

#### Scenario: Agent fails after it received the message

- **WHEN** `a` accepted the message and then closes the connection without an answer
- **THEN** the client receives a JSON-RPC error and `b` is not contacted

#### Scenario: Agent card

- **WHEN** a client fetches the card of `research`
- **THEN** it lists the backend's skills, and its only interface points at switchman

### Requirement: Task Ownership

An A2A task or context exists only on the backend that created it. The adapter MUST report the task and context IDs it reads in requests and responses, and the shell MUST remember for each agent which backend they belong to.

- When the owner is known, it is the only eligible backend. When it is unavailable the request fails, and MUST NOT go to another backend.
- When a task ID is not known, the request goes to the agent's backend if there is only one. Otherwise the client receives `TaskNotFoundError`.
- When only a context ID is given and it is not known, the message is routed like a new one.
- `ListTasks` without a known context MUST fail with `UnsupportedOperationError` when the agent has several backends.

The table is held in memory, limited in size and age, and never written to disk. A restart forgets it.

#### Scenario: Follow-up message

- **WHEN** `b` created task `t1` and a client sends another message for `t1`
- **THEN** only `b` is a candidate, whatever the router prefers

#### Scenario: Restart with two backends

- **WHEN** switchman restarts and a client asks for task `t1` of an agent with two backends
- **THEN** the client receives `TaskNotFoundError` and no backend is contacted

#### Scenario: Restart with one backend

- **WHEN** switchman restarts and the agent has one backend
- **THEN** the request is forwarded and answered as before

### Requirement: A2A Through a Gateway

An A2A backend MAY be a gateway that already authenticates callers and routes to the agent, as agentgateway does for kagent ([ADR-0010](../../../adrs/ADR-0010-agentgateway-behind-switchman-before-takeover.md)). Such a backend is the agent's only candidate, so the requirements "A2A Traffic" and "Task Ownership" apply and nothing fails over, with the agent card the one exception: it keeps the gateway's own shape, as the bullet below states. switchman MUST NOT verify the caller's token itself, and MUST NOT take over the gateway's access rules; a later ADR decides when it does.

- The backend sets `forward_authorization = true` ([SPEC-0006](../configuration/spec.md)). The shell MUST forward the client's `Authorization` header to it unchanged, in place of the `api_key` rule of "Shared HTTP Transport".
- On a route whose backend forwards authorization, switchman MUST NOT check `auth.token`. The gateway refuses a caller it does not accept. The `Origin` rule and every other inbound control still apply.
- The shell MUST add `traceparent` to every attempt, so the agent's own spans join the request's trace when the gateway passes it on.
- `GET /a2a/{agent}/.well-known/agent-card.json` MUST be passed through unchanged, `supportedInterfaces`, `securitySchemes` and `signatures` included. The card names the gateway, so a client that follows it bypasses switchman; that is accepted.
- `api_key` and `forward_authorization` MUST NOT both be set on one backend. Startup MUST fail, naming the backend.
- A request to such a backend that carries no `Authorization` header MUST still be forwarded; the gateway's own `401` is the answer.

#### Scenario: Token reaches the gateway

- **WHEN** `research` forwards authorization and a client sends `POST /a2a/research` with an `Authorization` header and no switchman token
- **THEN** the gateway receives the request with the same `Authorization` header and a `traceparent` header, and no `x-session-id` value appears in any span

#### Scenario: Token stays with switchman elsewhere

- **WHEN** the same client sends the same header to a chat backend
- **THEN** the backend receives no `Authorization`

#### Scenario: Both credentials configured

- **WHEN** a backend sets `api_key` and `forward_authorization = true`
- **THEN** startup fails with an error that names the backend

#### Scenario: Gateway refuses the caller

- **WHEN** the gateway answers `401`
- **THEN** the client receives that response unchanged, and the attempt span records `error.type`

### Requirement: MCP Traffic

The MCP adapter MUST serve each configured MCP server under `POST /mcp/{server}`. `{server}` is a name the operator gives to one or more interchangeable backends. Requests are forwarded as received: tools are not renamed and the listings of different servers are not merged.

- The adapter carries MCP revision `2026-07-28`, which has no sessions. A request for another revision MUST be rejected with `UnsupportedProtocolVersionError`.
- The method and tool name MUST be read from the body. A request whose `Mcp-Method` or `Mcp-Name` header says something else MUST be rejected with `HeaderMismatch` before policy runs.
- A backend whose tool listing is known to lack the called tool is not eligible.
- `tools/call` is not safe to repeat and commits on sending, unless the backends' listing marks the tool with `readOnlyHint: true`. All other methods are safe to repeat.
- A JSON-RPC error with an HTTP status below 500, or a tool result with `isError`, is the server's answer. It commits and reaches the client unchanged.
- Tool arguments MUST NOT appear in the request view and are not given to classifiers.

#### Scenario: Tool call

- **WHEN** backends `a` and `b` both serve `home`, only `b` lists the tool `lights_off`, and a client calls it at `/mcp/home`
- **THEN** `b` receives the call and `a` is recorded as `missing_tool`

#### Scenario: Read-only tool fails over

- **WHEN** a tool is marked `readOnlyHint: true` and the first backend closes the connection before it answers
- **THEN** the call is sent to the next backend

#### Scenario: Header and body disagree

- **WHEN** a request has the header `Mcp-Name: get_weather` and calls `delete_all` in its body
- **THEN** it is rejected with `HeaderMismatch` and no backend is contacted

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
| GET | /v1/models | Required | The models the configuration serves. Answered from configuration, so no backend is contacted; same rule for the token |
| POST | /a2a/{agent} | Required | A2A messages and task requests, same rule for the token |
| GET | /a2a/{agent}/.well-known/agent-card.json | Required | The agent's card, same rule for the token |
| POST | /mcp/{server} | Required | MCP requests, same rule for the token |
| GET | /healthz | Public | Health check: required for load balancer and uptime probes, which cannot hold tokens; exposes only liveness, no configuration or content |

### Authentication

The token is the `auth.token` setting of [SPEC-0006](../configuration/spec.md). When it is configured, every request to a route that an adapter declares MUST present it (for example `Authorization: Bearer <token>`); a missing or wrong token MUST be rejected before routing. The exception is a route whose backend forwards authorization ("A2A Through a Gateway"): there the gateway authenticates the caller and switchman checks no token. When no token is configured, the proxy MUST refuse to start on a non-loopback address, so the open endpoint is reachable from the host alone. The authenticated identity, when one is established, feeds the request view (`switchman.auth.identity`).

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

All routes use token auth in a header, not cookies, so a cross-site form post cannot attach credentials. That does not protect a proxy without a token: a page in the user's browser can still send a request to a loopback address. The `Origin` rule of the shared transport closes this for every adapter, which matters most for A2A and MCP because their requests can start agents and tools.

### Redirect Validation

switchman performs no HTTP redirects with user-supplied URLs in this capability: upstream backends are operator-configured, not request-derived, and the response path streams backend frames through without rewriting locations. If a future capability adds redirects, the redirect target MUST be validated against the configured backend allowlist and open redirects MUST NOT be permitted.

## Implementation Notes

- The `/v1/chat` types are hand-written with `serde`; there is no alternative worth adopting beyond the official SDKs.
- MCP client support uses `rmcp` (https://crates.io/crates/rmcp, https://modelcontextprotocol.io).
- A2A support uses `a2a-lf` and `a2a-client-lf` from the official `a2aproject/a2a-rs` repository (https://crates.io/crates/a2a-lf, https://a2a-protocol.org).
