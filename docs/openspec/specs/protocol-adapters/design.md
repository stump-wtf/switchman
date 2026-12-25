# Design: Protocol Adapters

## Context

switchman proxies OpenAI-compatible traffic to local model servers (vLLM, Ollama, llama.cpp) and must understand three protocols internally ([ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md)): `/v1/chat/completions`, MCP and A2A. The parsed result feeds the request view consumed by policy and routing ([SPEC-0001](../request-routing/spec.md)), and the SSE parser decides when the first content byte arrives, which is the commit point of the failover state machine ([ADR-0002](../../../adrs/ADR-0002-fail-over-only-before-first-content-byte.md)). The stack is `tokio` + `axum`, hand-written `serde` types for `/v1/chat`, `rmcp` for MCP (implements revision `2026-07-28`, compatible with `2025-11-25`) and the official `a2aproject/a2a-rs` crates for A2A (`a2a-lf` 0.4.x core types, `a2a-client-lf` 0.3.x client).

## Goals / Non-Goals

### Goals

- Parse `/v1/chat/completions` into a request view: model, stream flag, message roles and count, tool definitions, prompt token estimate.
- Classify SSE frames (content deltas, tool-call deltas, role-only, keepalive, usage, error, end marker) precisely enough to drive the commit point.
- Record exact backend-reported token usage when present.
- Harvest MCP tool listings and A2A agent-card skills as routing capability constraints.
- Forward unknown request fields unchanged so backend-specific knobs keep working.

### Non-Goals

- Serving MCP or A2A to clients; switchman is an MCP client and an A2A client, not a server for either protocol.
- A full OpenAI API surface: only `/v1/chat/completions` and `/healthz` in this capability.
- Tokenizer-accurate prompt estimation; the estimate is a heuristic, exact counts come from backend usage reports.

## Decisions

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
    C[Client] -->|POST /v1/chat/completions| A[chat adapter]
    A -->|request view| R[routing, SPEC-0001]
    A -->|SSE frames| P[SSE parser]
    P -->|content/tool-call delta commits| SM[failover state machine]
    P -->|usage chunk| U[usage recorder]
    M[MCP adapter, rmcp] -->|tool listing, cached| CAP[capability constraints]
    AA[A2A adapter, a2a-lf] -->|agent card skills| CAP
    CAP --> R
    R -->|ordered candidates| SM
    SM -->|attempt to winner| B[backend: vLLM / Ollama]
```

The chat adapter turns bytes into a request view; the SSE parser turns backend frames into commit decisions and usage; the MCP and A2A adapters harvest capabilities out-of-band and hand them to routing as constraints.

## Risks / Trade-offs

- **SSE dialects differ across backends** → The parser classifies by frame shape (delta content, tool calls, comments, usage object), not by backend; each backend's dialect is exercised in tests against the real server where feasible.
- **`a2a-lf` (0.4.x) and `a2a-client-lf` (0.3.x) are on different minors** → They share core types today, since the client depends on `a2a-lf ^0.4.4`. Upgrade them together so a new `a2a-lf` minor does not split the types.
- **Stale capability caches** → Listings are cached per backend with a refresh path; a failed refresh keeps the last known listing and records the failure, so routing sees staleness explicitly.
- **Large bodies (base64 attachments)** → The 8 MiB default bound plus streaming parse; memory is bounded per request.

## Open Questions

- Which built-in heuristic to use for the prompt token estimate (chars-per-token, tokeniser-lite, or per-backend calibration), and whether to expose it as configuration.
- Whether the A2A adapter should act as a registry (caching and serving agent cards beyond routing), which [ADR-0008](../../../adrs/ADR-0008-speak-the-internals-of-chat-mcp-and-a2a.md) leaves open.
- Whether MCP listings should be refreshed on a timer, on backend health changes, or only at startup.
- Whether `/v1/chat/completions` should accept a `stream_options`-style usage request knob from clients, or always ask backends for usage.
