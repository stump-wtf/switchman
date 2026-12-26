# Design: Protocol Adapters

## Context

switchman proxies OpenAI-compatible traffic to local model servers (vLLM, Ollama, llama.cpp) and must also understand MCP and A2A. More protocols will follow, so [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) makes protocol inspection and management a pluggable framework: one adapter interface over one shared HTTP transport.

The adapters' output feeds the request view consumed by policy and routing ([SPEC-0001](../request-routing/spec.md)) and the commit point of the failover state machine ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-first-content-byte.md)). The stack is `tokio` + `axum`, hand-written `serde` types for `/v1/chat`, `rmcp` for MCP (implements revision `2026-07-28`, compatible with `2025-11-25`) and the official `a2aproject/a2a-rs` crates for A2A (`a2a-lf` 0.4.x core types, `a2a-client-lf` 0.3.x client). None of this is implemented yet.

## Goals / Non-Goals

### Goals

- Add a protocol by adding one adapter, with no change to the core, routers, policy, classifiers or tracing.
- Solve HTTP once: versions, authentication, limits, timeouts and cancellation are the same for every protocol.
- Parse `/v1/chat/completions` into a request view: model, stream flag, message roles and count, tool definitions, prompt token estimate.
- Classify SSE frames (content deltas, tool-call deltas, role-only, keepalive, usage, error, end marker) precisely enough to drive the commit point.
- Record exact backend-reported token usage when present.
- Harvest MCP tool listings and A2A agent-card skills as routing capability constraints.
- Forward unknown request fields unchanged so backend-specific knobs keep working.

### Non-Goals

- Serving MCP or A2A to clients; switchman is an MCP client and an A2A client, not a server for either protocol. The framework leaves room for it: the two adapters would gain a traffic half.
- Transports other than HTTP, and adapters loaded at run time.
- A full OpenAI API surface: only `/v1/chat/completions` and `/healthz` in this capability.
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
    fn read_request(&self, head: &Head, body: &[u8])
        -> Result<(RequestView, Content), ProtocolError>;
    fn read_frame(&self, frame: &[u8]) -> (FrameEffect, Option<Usage>);
    fn rewrite(&self, body: &[u8], edit: &Edit) -> Result<Vec<u8>, ProtocolError>;
    fn error_body(&self, failure: &Failure) -> Vec<u8>;
}

trait Management: Send + Sync {
    fn discover<'a>(&'a self, backend: &'a Backend, http: &'a SharedClient)
        -> BoxFuture<'a, Result<Capabilities, ProtocolError>>;
}

enum FrameEffect { Commit, Fail, End, Neutral }
```

**Rationale**: The traffic half is synchronous and does no I/O, so it can be tested on recorded bytes. The management half is the only one that talks to a backend, and it is handed the client to do it with. An adapter can start with one half, as MCP and A2A do. The shell translates `Commit`, `Fail` and `End` to the state machine's `FirstContent`, `UpstreamError` and `Completed`.
**Alternatives considered**:
- One flat trait: rejected, MCP and A2A would have to stub out every traffic method.
- One handler per protocol without a trait: rejected, authentication, limits and cancellation would be written once per protocol, and protocol types would reach routing and policy.
- Plugins loaded at run time: rejected, for the same reasons as for routers ([ADR-0005](../../../adrs/ADR-0005-pluggable-routing-returns-ordered-candidates.md)).

### One HTTP transport, both versions

**Choice**: `axum` serves HTTP/1.1 and HTTP/2 on one port, and one `reqwest` client holds the connection pool to the backends. Adapters receive that client and never build one.
**Rationale**: Both SDKs accept a ready-made client: a test program that hands one `reqwest` 0.13 client to `rmcp` 3.17.0 and to both bindings of `a2a-client-lf` 0.3.1 compiles. A second test ran `axum` 0.8.9 without TLS: one port served both versions, and cancelling one of two HTTP/2 streams on a connection stopped only that request.
**Alternatives considered**:
- Each SDK with its own client: rejected, it makes separate pools, timeouts and TLS settings, and a request could bypass the limits.
- HTTP/1.1 only: rejected, gRPC-based protocols such as A2A's gRPC binding need HTTP/2.

### Hand-written serde types for /v1/chat

**Choice**: Model the `/v1/chat/completions` request and SSE frames with hand-written `serde` structs, with unknown fields preserved (additive parsing).
**Rationale**: The protocol is stable and small at the surface switchman needs. Additive parsing means a vendor-specific field in the body reaches the backend unchanged, so new OpenAI-compatible knobs do not require a switchman release.
**Alternatives considered**:
- Code generation from an OpenAPI spec: rejected, adds a build step for a small surface.
- Fully typed with strict unknown-field rejection: rejected, breaks forward compatibility with backends that add fields.

### Seven SSE frame kinds, commit on content deltas only

**Choice**: Classify every SSE frame as content delta, tool-call delta, role-only frame, keepalive frame, usage chunk, error frame or end marker. Content and tool-call deltas commit the attempt; the other kinds do not, and frames that arrive before commit are held rather than sent to the client. Reasoning text counts as content: reasoning models send it first, and both a Qwen and a Mistral model were observed doing so.
**Rationale**: This mirrors the failover invariant directly: failover is legal only before the first content byte, and role-only or keepalive frames are not content. Keeping the classification in one place makes the commit point testable as a pure function.
**Alternatives considered**:
- Commit on the first frame of any kind: rejected, role-only frames arrive before content on most backends and would commit too early.
- Commit on HTTP headers: rejected, headers say nothing about whether the backend will stream content.

### Capability constraints, not labels, for tools and skills

**Choice**: An MCP backend's tool listing and an A2A agent card's declared skills are exposed as capability constraints: structured data routing matches against, alongside health and latency snapshots.
**Rationale**: A request that defines tools a backend cannot serve should be constrained away from that backend, which is a routing decision, not a classification label. Constraints feed the eligibility step of [SPEC-0001](../request-routing/spec.md), which runs before every router.
**Alternatives considered**:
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
        A["chat adapter: traffic"]
        M["MCP adapter: management, rmcp"]
        AA["A2A adapter: management, a2a-lf"]
    end
    A -->|request view| R[policy and routing]
    A -->|frame effects| SM[failover state machine]
    A -->|usage| U[usage recorder]
    M -->|tool listing, cached| CAP[capability constraints]
    AA -->|agent card skills, cached| CAP
    CAP --> R
    R -->|ordered candidates| SM
    SM -->|start or cancel an attempt| T
```

The transport carries bytes for every adapter. The chat adapter turns requests into a request view and backend frames into effects and usage; the MCP and A2A adapters discover capabilities out of band and hand them to routing as constraints. Everything past the framework is protocol-neutral.

## Risks / Trade-offs

- **The interface is designed with one traffic protocol** → The second one will show what is missing, most likely for long-running work such as A2A tasks. The invented protocol in the contract tests catches chat-specific assumptions early, but does not replace a real second protocol.
- **SDKs can drift apart on `reqwest`** → One client can be shared only while both SDKs use the same major version. A split shows up as a compile error, not at run time.
- **HTTP/2 puts many requests on one connection** → Losing it fails several attempts at once. The circuit breaker should count that as one failure.
- **SSE dialects differ across backends** → The parser classifies by frame shape (delta content, tool calls, comments, usage object), not by backend; each backend's dialect is exercised in tests against the real server where feasible.
- **`a2a-lf` (0.4.x) and `a2a-client-lf` (0.3.x) are on different minors** → They share core types today, since the client depends on `a2a-lf ^0.4.4`. Upgrade them together so a new `a2a-lf` minor does not split the types.
- **Stale capability caches** → Listings are cached per backend with a refresh path; a failed refresh keeps the last known listing and records the failure, so routing sees staleness explicitly.
- **Large bodies (base64 attachments)** → The 8 MiB default bound plus streaming parse; memory is bounded per request.

## Open Questions

- How a protocol that keeps working after the response ends, such as an A2A task that is polled later, stays with the backend that started it.
- Which built-in heuristic to use for the prompt token estimate (chars-per-token, tokeniser-lite, or per-backend calibration), and whether to expose it as configuration.
- Whether the A2A adapter should act as a registry (caching and serving agent cards beyond routing), which [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) leaves open.
- Whether MCP listings should be refreshed on a timer, on backend health changes, or only at startup.
- Whether `/v1/chat/completions` should accept a `stream_options`-style usage request knob from clients, or always ask backends for usage.
