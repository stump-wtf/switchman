# Design: Protocol Adapters

## Context

switchman proxies OpenAI-compatible traffic to local model servers (vLLM, Ollama, llama.cpp) and must also understand MCP and A2A. More protocols will follow, so [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) makes protocol inspection and management a pluggable framework: one adapter interface over one shared HTTP transport.

The adapters' output feeds the request view consumed by policy and routing ([SPEC-0001](../request-routing/spec.md)) and the commit point of the failover state machine ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md)). The stack is `tokio` + `axum`, hand-written `serde` types for `/v1/chat`, `rmcp` for MCP (implements revision `2026-07-28`, compatible with `2025-11-25`) and the official `a2aproject/a2a-rs` crates for A2A (`a2a-lf` 0.4.x core types, `a2a-client-lf` 0.3.x client). None of this is implemented yet.

## Goals / Non-Goals

### Goals

- Add a protocol by adding one adapter, with no change to the core, routers, policy, classifiers or tracing.
- Solve HTTP once: versions, authentication, limits, timeouts and cancellation are the same for every protocol.
- Parse `/v1/chat/completions` into a request view: model, stream flag, message roles and count, tool definitions, prompt token estimate.
- Classify SSE frames (content deltas, tool-call deltas, role-only, keepalive, usage, error, end marker) precisely enough to drive the commit point.
- Record exact backend-reported token usage when present.
- Carry A2A and MCP traffic from clients, with the same token, policy and trace as chat.
- Never run an agent's or a tool's work twice because of a retry.
- Use MCP tool listings as a routing constraint on MCP tool calls, and keep an A2A task with its owner.
- Forward unknown request fields unchanged so backend-specific knobs keep working.

### Non-Goals

- Being an MCP server or an agent. switchman forwards requests to backends that are; it does not merge several into one.
- Transports other than HTTP, and adapters loaded at run time.
- A full OpenAI API surface: only `/v1/chat/completions` and `GET /v1/models`.
- Tokenizer-accurate prompt estimation; the estimate is a heuristic, exact counts come from backend usage reports.

## Decisions

### One adapter interface with two halves

**Choice**: One trait per adapter, with an optional traffic half and an optional management half. This sketch compiles; names may change when it is implemented:

```rust
trait ProtocolAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn traffic(&self) -> Option<&dyn Traffic> { None }
    fn management(&self) -> Option<&dyn Management> { None }
}

trait Traffic: Send + Sync {
    fn routes(&self) -> Vec<Route>;
    fn read_request(&self, head: &Head, body: &[u8]) -> Result<Parsed, ProtocolError>;
    fn read_frame(&self, frame: &[u8]) -> Reading;
    fn read_body(&self, status: StatusCode, body: &[u8]) -> Reading;
    fn rewrite(&self, body: &[u8], edit: &Edit) -> Result<Vec<u8>, ProtocolError>;
    fn error_body(&self, failure: &Failure) -> Vec<u8>;
}

trait Management: Send + Sync {
    fn discover<'a>(&'a self, backend: &'a Backend, http: &'a SharedClient)
        -> BoxFuture<'a, Result<Capabilities, ProtocolError>>;
}

struct Parsed { view: RequestView, content: Content, safe_to_repeat: bool, owned_by: Vec<OwnerKey> }
struct Reading { effect: Effect, usage: Option<Usage>, owner_keys: Vec<OwnerKey> }
enum Effect { Commit, Answer, Fail, End, Neutral }
```

**Rationale**: The traffic half is synchronous and does no I/O, so it can be tested on recorded bytes. The management half is the only one that talks to a backend, and it is handed the client to do it with. An adapter can have one half only, as chat does today: it learns nothing from backends yet. The adapter reports owner keys, such as an A2A task ID, but the shell keeps the table, so adapters stay free of state. The shell translates the effects `Commit`, `Fail` and `End` to the state machine's events `Commit`, `UpstreamError` and `Completed`, and `Answer` to `Commit` followed by `Completed`. Two commits do not come from an effect: the shell reports one itself when it sends a request with `safe_to_repeat` false, and one at the first body byte of a successful response that is not streamed.
**Alternatives considered**:
- One flat trait: rejected, an adapter with one half would have to stub out the other.
- One handler per protocol without a trait: rejected, authentication, limits and cancellation would be written once per protocol, and protocol types would reach routing and policy.
- Plugins loaded at run time: rejected, for the same reasons as for routers ([ADR-0005](../../../adrs/ADR-0005-pluggable-routing-returns-ordered-candidates.md)).

### One path per agent and per MCP server

**Choice**: `/a2a/{agent}` and `/mcp/{server}`, where the operator gives the name. Backends that share a name are replicas and failover candidates for each other.
**Rationale**: The client has to say which agent it wants, and an A2A message has no field for it: skills appear only in agent cards. For MCP, the specification leaves tool names unique only within one server and advises proxies that merge servers to rename tools. With a path each, every request is forwarded as sent, and resources and prompts work without extra code.
**Alternatives considered**:
- One merged A2A endpoint that picks an agent by skill: rejected, nothing in the request names the skill.
- One merged MCP endpoint: rejected for now. It is convenient for clients, but needs renaming and merged listings. It can be added later as another route.

### Requests that act commit when they are sent

**Choice**: The adapter marks each request as safe to repeat or not. One that is not commits when sending starts ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-commit.md)).
**Rationale**: A2A says that agents MAY detect a repeated message, so switchman cannot rely on it. For MCP the listing can mark a tool as read-only, and only then is a repeated call harmless. `idempotentHint` is not enough: it speaks of calling the same server again, while failover calls another one.
**Alternatives considered**:
- Treating them like chat: rejected, with one retry a tool that fails after its work would run up to three times on two backends.
- Asking the operator to mark each tool: rejected for now, the listing already carries the hint and unmarked tools are treated as unsafe.

### Task ownership lives in memory

**Choice**: The shell keeps a limited table from task and context ID to backend, filled from responses.
**Rationale**: switchman has no database, and IDs stay as the agent issued them.
**Alternatives considered**:
- Writing the backend's name into the IDs: rejected. It would survive a restart, but push notifications go from the agent straight to the client and would carry the original ID.
- Asking every backend who has the task: possible after a restart, since `GetTask` only reads. Left open.
- A file or database: rejected, switchman has none.

### agentgateway is the A2A backend until switchman can take over

**Choice**: An A2A backend is agentgateway, one per agent, with `forward_authorization = true`; the caller's token passes through and switchman checks none ([ADR-0010](../../../adrs/ADR-0010-agentgateway-behind-switchman-before-takeover.md)).
**Rationale**: The agents are kagent agents reached only through agentgateway, which authenticates callers and enforces per-group access. That is security code, and the shell is not verified (ADR-0001). Passing the token through puts every A2A request in a trace without moving a security decision into switchman.
**Alternatives considered**:
- Each kagent agent as a backend, switchman taking over token verification, the access map and the agent cards: rejected for now, and reserved for a superseding ADR once the conditions ADR-0010 lists are built.
- No A2A in switchman: rejected, the MVP needs A2A traces in Lattice.

### One HTTP transport, both versions

**Choice**: `axum` serves HTTP/1.1 and HTTP/2 on one port, and one `reqwest` client holds the connection pool to the backends. Adapters receive that client and never build one.
**Rationale**: Both SDKs accept a ready-made client: a test program that hands one `reqwest` 0.13 client to `rmcp` 3.17.0 and to both bindings of `a2a-client-lf` 0.3.1 compiles. A second test ran `axum` 0.8.9 without TLS: one port served both versions, and cancelling one of two HTTP/2 streams on a connection stopped only that request.
**Alternatives considered**:
- Each SDK with its own client: rejected, it makes separate pools, timeouts and TLS settings, and a request could bypass the limits.
- HTTP/1.1 only: rejected, gRPC-based protocols such as A2A's gRPC binding need HTTP/2.

### Headers are forwarded by exclusion

**Choice**: The transport forwards every header of a request to its backend except the hop-by-hop fields, `Host`, `Content-Length`, `Authorization`, `Cookie` and `Origin`; and every header of a response to its client except the hop-by-hop fields, `Set-Cookie` and `Access-Control-*`. Hop-by-hop means `Connection`, every field that `Connection` names, and the fields that apply to one connection or one hop only: `Proxy-Connection`, `Keep-Alive`, `Proxy-Authenticate`, `Proxy-Authorization`, `TE`, `Trailer`, `Transfer-Encoding` and `Upgrade`.
**Rationale**: Local model servers have vendor headers, and new ones appear with every release, so an allow list would be out of date before it was written and each new header would need a switchman release. The exclusions are the ones a proxy has to make. The client's credentials and cookies belong to switchman. `Origin` is what switchman's own CSRF rule reads, and a backend's CORS answer would undo it: `Access-Control-Allow-Origin: *` from a local server would tell a browser that any page may call switchman. The hop-by-hop fields describe one connection, and switchman ends the connection on both sides.
**Alternatives considered**:
- An allow list of forwarded headers: rejected, it drops vendor headers and needs a release for each new one.
- Forwarding `Authorization` when a backend has no `api_key`: rejected, a client's token would reach a backend and hand it the credential that opens switchman.

### Hand-written serde types for /v1/chat

**Choice**: Model the `/v1/chat/completions` request and SSE frames with hand-written `serde` structs, with unknown fields preserved (additive parsing).
**Rationale**: The protocol is stable and small at the surface switchman needs. Additive parsing means a vendor-specific field in the body reaches the backend unchanged, so new OpenAI-compatible knobs do not require a switchman release.
**Alternatives considered**:
- Code generation from an OpenAPI spec: rejected, adds a build step for a small surface.
- Fully typed with strict unknown-field rejection: rejected, breaks forward compatibility with backends that add fields.

### Seven SSE frame kinds, commit on content deltas only

**Choice**: Classify every SSE frame as content delta, tool-call delta, role-only frame, keepalive frame, usage chunk, error frame or end marker. Content and tool-call deltas commit the attempt; the other kinds do not, and frames that arrive before commit are held rather than sent to the client. Reasoning text counts as content: reasoning models send it first, and both a Qwen and a Mistral model were observed doing so.
**Rationale**: This mirrors the failover invariant directly: failover is legal only before commit, and role-only or keepalive frames are not content. Keeping the classification in one place makes the commit point testable as a pure function.
**Alternatives considered**:
- Commit on the first frame of any kind: rejected, role-only frames arrive before content on most backends and would commit too early.
- Commit on HTTP headers: rejected, headers say nothing about whether the backend will stream content.

### Chat errors are split by status into answer and fail

**Choice**: The chat adapter reads `400`, `413` and `422` from a backend as its answer, which commits the attempt, and every other non-`2xx` status, `3xx` included, as a failure, which fails over.
**Rationale**: These three say that the request is wrong, and what is wrong with it is wrong everywhere: the same body sent to another backend is rejected the same way, and each retry would charge a failure to that backend's breaker until every backend is open. The others say something about the backend or the moment: a key that is not accepted there (`401`), a model it does not have under that name (`404`), no capacity (`429`, `503`), a fault (`5xx`). Another backend may answer.
**Alternatives considered**:
- Every non-`2xx` status fails: rejected, a request that is too large would be sent to every backend in turn and would open every breaker.
- `404` as an answer: rejected, a backend answers `404` for a model name it does not know, and the next backend may serve it.
- `401` as an answer: rejected, one backend's key can be wrong while the others' are right.

### Capability constraints, not labels, for tools

**Choice**: An MCP backend's tool listing is exposed as a capability constraint: structured data routing matches against, alongside health and latency snapshots.
**Rationale**: A call to a tool that a backend does not have must not go to that backend, which is a routing decision, not a classification label. Constraints feed the eligibility step of [SPEC-0001](../request-routing/spec.md), which runs before every router.
**Alternatives considered**:
- Applying listings to chat requests: rejected, the tools in a chat request run on the client. The model only asks for them, so a listing does not say whether the backend can serve the request.
- Labels only: rejected, labels are advisory and would let routing pick a backend that structurally cannot serve the request.
- Fetching listings per request: rejected, latency on the request path; listings are fetched with a bounded timeout and cached per backend.

### Prompt token estimate is a shell-side heuristic

**Choice**: The shell estimates prompt tokens from the parsed request view before routing; exact counts come from backend usage reports (`usage` chunks or non-streaming `usage` objects) and are recorded on the attempt span.
**Rationale**: Routing needs a token figure before any backend is contacted, and a heuristic (for example chars-per-token over the serialised messages) is good enough for cost-aware and capacity routing. Backends that report exact usage give exact numbers; switchman never synthesizes them.
**Alternatives considered**:
- Running a real tokenizer in the shell: rejected for now, adds model-specific tokenizer dependencies; revisit if estimates prove too coarse.

### Unknown fields keep their exact text

**Choice**: An unchanged body is forwarded as the received bytes. To change a field, the adapter reads the body's top level as a map from field name to raw JSON text (`serde_json`'s `RawValue`), replaces that one entry and writes the map back. Field order and whitespace at the top level may change; no value does.
**Rationale**: Homelab users run vendor builds with vendor knobs; dropping or altering an unknown field would silently change backend behaviour. Parsing unknown fields into ordinary JSON values is not enough: in a test with `serde_json`, the integer `12345678901234567890123` came back as `1.2345678901234568e+22` and `1e-2` as `0.01`. As raw text both came back unchanged.
**Alternatives considered**:
- Always forwarding the received bytes: rejected, a backend may need another `model` name.
- Letting a repeated key pass: rejected. The map silently keeps the last value, while a backend may use the first, so policy and backend could see different tool names. Typed `serde` structs refuse a repeated field; the map needs its own check.
- `#[serde(flatten)]` with a map of raw values: does not work, `serde` refuses to read raw values through `flatten`. The typed structs therefore read the known fields from the map instead.
- Editing the received bytes in place: rejected for now. It would also keep field order, but needs a parser that reports positions.

## Architecture

```mermaid
flowchart LR
    C[Client] <-->|HTTP/1.1 or HTTP/2| T[shared HTTP transport]
    T <-->|HTTP/1.1 or HTTP/2| B[backends: model servers, MCP servers, agents]
    T <--> A
    T <--> M
    T <--> AA
    subgraph FW[adapter framework]
        A["chat adapter"]
        AA["A2A adapter, a2a-lf"]
        M["MCP adapter, rmcp"]
    end
    A -->|request view| R[policy and routing]
    A -.->|GET /v1/models, answered from configuration| C
    AA -->|request view, agent| R
    M -->|request view, server, tool| R
    AA -->|task and context IDs| OWN[task ownership, in memory]
    OWN -->|only eligible backend| R
    M -->|tool listing, cached| CAP[capability constraints]
    CAP --> R
    A -->|effects, usage| SM[failover state machine]
    AA -->|effects| SM
    M -->|effects| SM
    R -->|ordered candidates| SM
    SM -->|start or cancel an attempt| T
```

The transport carries bytes for every adapter. Each adapter turns requests into a request view and backend frames into effects. The A2A and MCP adapters also read agent cards and tool listings from the backends, outside any request. Everything past the framework is protocol-neutral.

## Risks / Trade-offs

- **The interface is designed before any adapter exists** → A2A is built second and is its first real test. The invented protocol in the contract tests catches chat-specific assumptions earlier.
- **A failed agent or tool call reaches the client more often than a failed chat request** → Intended. The client decides whether to try again.
- **A tool may be marked read-only and not be** → The hint comes from a backend the operator configured, so it is trusted. A wrong hint can run a tool twice.
- **SDKs can drift apart on `reqwest`** → One client can be shared only while both SDKs use the same major version. A split shows up as a compile error, not at run time.
- **HTTP/2 puts many requests on one connection** → Losing it fails several attempts at once. The circuit breaker should count that as one failure.
- **SSE dialects differ across backends** → The parser classifies by frame shape (delta content, tool calls, comments, usage object), not by backend; each backend's dialect is exercised in tests against the real server where feasible.
- **`a2a-lf` (0.4.x) and `a2a-client-lf` (0.3.x) are on different minors** → They share core types today, since the client depends on `a2a-lf ^0.4.4`. Upgrade them together so a new `a2a-lf` minor does not split the types.
- **Stale capability caches** → Listings are cached per backend with a refresh path; a failed refresh keeps the last known listing and records the failure, so routing sees staleness explicitly.
- **Large bodies (base64 attachments)** → The 8 MiB default bound plus streaming parse; memory is bounded per request.
- **A `400` that is about the backend** → A backend may answer `400` for a prompt that is too long for it, which another backend could serve. It is still an answer, so no other backend is tried. Eligibility leaves out backends known to be too short before routing, which covers the case the configuration knows.

## Open Questions

- How an agent card gets switchman's address when it runs behind a TLS proxy. It probably needs a setting for the public URL.
- Whether to find a task's owner after a restart by asking every backend with `GetTask`.
- Whether to carry MCP revision `2025-11-25`, whose sessions would need the same ownership table keyed by `Mcp-Session-Id`, and A2A's HTTP+JSON binding.
- Which built-in heuristic to use for the prompt token estimate (chars-per-token, tokeniser-lite, or per-backend calibration), and whether to expose it as configuration.
- Whether MCP listings should be refreshed on a timer, on backend health changes, or only at startup. Until a refresh, a tool that a server has added since its last listing is refused as `missing_tool`, even though the server's own answer to `tools/list` already shows it to the client.
- Whether `/v1/chat/completions` should accept a `stream_options`-style usage request knob from clients, or always ask backends for usage.
