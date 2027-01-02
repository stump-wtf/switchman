---
sidebar_position: 1
title: Architecture
---

# Architecture

switchman is two crates: a pure, synchronous **decision core** that holds
every rule about where a request goes, proved with Verus, and an async
**shell** that does all the I/O and calls the core with plain values. The
decisions behind that split, and everything else switchman does or will do,
are recorded as ADRs and specifications, rendered in full under
[ADRs and specifications](/architecture).

| Page | Covers |
|---|---|
| [Core and shell](./core-and-shell.md) | The crate boundary of ADR-0001, the crate map, and what lives on each side |
| [Verification](./verification.md) | How the Verus proofs are written and checked, `make verify`, and how to confirm a proof can fail |

## How a chat request flows

```mermaid
flowchart LR
  subgraph shell["switchman (shell: tokio + axum)"]
    t[transport: token, Origin, in-flight, body limit] --> a[chat adapter: read view]
    a --> s[state: lock, snapshot, reserve]
    s --> p[proxy: attempt, hold frames, pass through]
  end
  subgraph core["switchman-core (pure, verified)"]
    r[routing: eligibility, router]
    g[guards: breaker, reservations]
    pin[session: apply_pin]
    f[failover: start / step]
  end
  s --> r
  s --> g
  s --> pin
  p --> f
```

1. The transport applies the inbound controls and hands the body to the chat
   adapter, which reads a content-free view of it: model, stream flag,
   message and tool counts, a token estimate.
2. Inside one lock, the shell snapshots each backend, asks the core which are
   eligible and in what order, applies the session pin, and reserves the
   first candidate.
3. The proxy drives the core's failover machine: it makes an attempt,
   reports what it saw as an event (`UpstreamError`, `Commit`, `Completed`,
   `Skipped`), and does what the machine's new state says.
4. Once the machine is `Committed`, the backend's bytes pass to the client
   unchanged and no other backend may take over.

## The decisions

| ADR | Decision | Built today |
|---|---|---|
| [ADR-0001](/architecture/adrs/ADR-0001-pure-decision-core-verified-with-verus) | Pure decision core behind a thin async shell, verified with Verus | Yes |
| [ADR-0002](/architecture/adrs/ADR-0002-fail-over-only-before-commit) | Fail over only before commit | Yes |
| [ADR-0003](/architecture/adrs/ADR-0003-layered-12-factor-configuration) | Layered 12-factor configuration with clap and figment | Yes |
| [ADR-0004](/architecture/adrs/ADR-0004-cel-policy-over-labels-never-content) | CEL policy over labels and request metadata, never content | No |
| [ADR-0005](/architecture/adrs/ADR-0005-pluggable-routing-returns-ordered-candidates) | Pluggable routing returns an ordered candidate list | Yes: `static-priority` and `least-in-flight` |
| [ADR-0006](/architecture/adrs/ADR-0006-pluggable-classifiers-produce-labels) | Pluggable classifiers turn content into labels | No |
| [ADR-0007](/architecture/adrs/ADR-0007-trace-every-decision-with-opentelemetry) | Trace every decision with OpenTelemetry | Partly: request, routing and attempt spans; no policy or classifier spans |
| [ADR-0008](/architecture/adrs/ADR-0008-speak-the-internals-of-chat) | Speak the internals of chat through a pluggable adapter | Yes: the chat adapter |
| [ADR-0009](/architecture/adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin) | Keep a session on its backend with a soft pin | Yes |

## The specifications

Each capability has a spec (requirements, in RFC 2119 language) and a design
document (how and why).

| Spec | Capability | Spec | Design |
|---|---|---|---|
| SPEC-0001 | Request routing | [spec](/architecture/specs/request-routing/spec) | [design](/architecture/specs/request-routing/design) |
| SPEC-0002 | Policy evaluation | [spec](/architecture/specs/policy-evaluation/spec) | [design](/architecture/specs/policy-evaluation/design) |
| SPEC-0003 | Classification | [spec](/architecture/specs/classification/spec) | [design](/architecture/specs/classification/design) |
| SPEC-0004 | Decision tracing | [spec](/architecture/specs/decision-tracing/spec) | [design](/architecture/specs/decision-tracing/design) |
| SPEC-0005 | Protocol adapters | [spec](/architecture/specs/protocol-adapters/spec) | [design](/architecture/specs/protocol-adapters/design) |
| SPEC-0006 | Configuration | [spec](/architecture/specs/configuration/spec) | [design](/architecture/specs/configuration/design) |

Policy evaluation and classification are specified but not built. The code
cites the requirement it implements in a `Governing:` comment, such as
`// Governing: ADR-0002, SPEC-0001 REQ "Commit on First Content"`, so
searching the source for a requirement's name finds its implementation.
