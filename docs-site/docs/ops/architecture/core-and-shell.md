---
sidebar_position: 2
title: Core and shell
---

# Core and shell

Every decision switchman makes lives in `switchman-core`, a crate that is
pure, synchronous and does no I/O, and whose only dependency is Verus's
`vstd`. Everything that touches the outside world lives in the `switchman`
binary crate, built on `tokio` and `axum`. The binary reads bytes, calls the
core with plain values and writes bytes. This is
[ADR-0001](/architecture/adrs/ADR-0001-pure-decision-core-verified-with-verus).

## Why the split

Routing, policy and failover mistakes are silent: a request sent to the
wrong backend, or a stream duplicated by a failover at the wrong moment,
looks like a normal response. No deductive verifier checks `async` Rust on
`tokio`, so ADR-0001 moves every rule that matters out of the async code and
into functions a verifier can prove, and keeps the async shell thin enough to
review by eye.

One tool covers the core: [Verus](https://github.com/verus-lang/verus). The
ADR considered a tool per layer (Verus, Kani, Loom, Stateright), Lean 4, and
design-only models in TLA+ or Stateright, and rejected them for the extra
toolchains, the unverified seams between tools, or proving a model instead of
the binary's actual code.

## The rules of the boundary

| `switchman-core` | `switchman` |
|---|---|
| Pure, synchronous functions | `tokio` runtime, `axum` router, `hyper` listener |
| No network, no filesystem, no clock, no randomness | All I/O: sockets, the upstream HTTP client, signals |
| Time, load and breaker state arrive as arguments (a snapshot passed by value, a millisecond timestamp) | Reads the clock and builds the snapshot |
| No `tracing` or `metrics` calls | All logging, metrics and spans |
| One dependency: `vstd` | Every other dependency |
| Code inside `verus! { ... }`, with specs and proofs | Unverified, held to "thin" by review |
| Every function is total: no preconditions, no panics | Calls the core with whatever it has |

Classifiers are the deliberate exception: they are async, so when they are
built they will live in the shell and hand the core their labels.

The cost, as the ADR records it: everything the core needs has to be passed
in as a value, which makes its signatures wider, and anything inherently
concurrent is forced into the shell.

## Crate map

The workspace has two crates. Shared dependencies are declared once under
`[workspace.dependencies]` in the root `Cargo.toml`; the workspace uses
edition 2024, resolver 3, and Rust 1.96 or newer.

### `crates/switchman-core`: the decision core

| File | Holds | Proved |
|---|---|---|
| [`lib.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman-core/src/lib.rs) | The `failover` module: the state machine of ADR-0002 (`Routing`, `Attempting`, `Committed`, `Done`), its events, and `clamp_retries` | Yes |
| [`routing.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman-core/src/routing.rs) | `RequestView` (what routing may know of a request, never its text), `BackendSnapshot`, eligibility and rejection reasons, the `static_priority` and `least_in_flight` routers | Yes |
| [`guards.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman-core/src/guards.rs) | The circuit breaker transitions and the in-flight reservation counts | Yes |
| [`session.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman-core/src/session.rs) | `apply_pin`, the soft session pin of ADR-0009 | Yes |

### `crates/switchman`: the shell

| File | Holds |
|---|---|
| [`main.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/main.rs) | The CLI (`--config`/`-c`, `--check-config`), the startup order, the non-loopback refusal, the runtime and signal handling |
| [`config.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/config.rs) | Every configuration struct, the defaults, validation, and the `Secret` type |
| [`observability.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/observability.rs) | JSON logs, the Prometheus recorder, process gauges, the two independent filters |
| [`tracing.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/tracing.rs) | The OTLP/JSON span exporter, its rate-limited warnings and the bounded flush at shutdown |
| [`server.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/server.rs) | The router: health, readiness, metrics, the request log and metrics middleware |
| [`transport.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/transport.rs) | The inbound half: the accept loop (HTTP/1.1 and h2c, header timeout, drain), the token, `Origin`, in-flight and body-limit controls, the security headers |
| [`upstream.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/upstream.rs) | The outbound half: one pooled client to the backends, header forwarding by exclusion, the backend's `api_key` |
| [`state.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/state.rs) | The shared routing state behind one mutex: in-flight counts, breakers, the pin table, the atomic routing step and the reservation guard |
| [`session.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/session.rs) | The pin table's key, expiry and size rules |
| [`proxy.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/proxy.rs) | The handler that drives the failover machine per request: attempts, held frames, the pass-through tail after commit, terminal errors, spans |
| [`adapters/`](https://github.com/stump-wtf/switchman/tree/main/crates/switchman/src/adapters) | The protocol adapter trait and registry; `chat.rs` (the request half of `POST /v1/chat/completions`), `sse.rs` (the SSE splitter and frame classifier), `contract.rs` (the contract every adapter must pass) |

## Where a piece of logic goes

The rule from the project's `AGENTS.md`: any decision logic goes in
`switchman-core`, with no dependencies beyond `vstd`; anything that touches
the outside world goes in `switchman`.

| Logic | Side | Because |
|---|---|---|
| Which backends may serve a model | core | A decision over a snapshot |
| Ordering candidates | core | A decision; routers are pure functions (ADR-0005) |
| When to fail over, when to stop | core | The failover machine |
| Breaker open, half-open, closed | core | A pure function of events and a timestamp |
| Keeping, spilling or dropping a session pin | core | A pure reorder of the router's list |
| Reading the clock, taking the lock | shell | World-dependent |
| Classifying a frame as content, neutral, error or end | shell (the adapter) | It parses protocol bytes; its effects feed the core's events |
| Sending, timing out, reading a stream | shell | I/O |
| Logs, metrics, spans | shell | Instrumentation never enters the core |

### How the shell uses the core without racing

The core's functions are pure, so atomicity is the shell's job.
`state.rs` takes one `std::sync::Mutex` and, without an `.await` inside it,
takes the snapshot, computes eligibility, runs the router, applies the
session pin and reserves the first candidate. The reservation is taken in
that critical section, so the next request's snapshot already counts it:
under `least-in-flight` it prefers another eligible backend over the one
just taken. `static-priority` orders by configuration alone, so it does
stack requests on the first eligible backend.

A reservation is a guard: its `Drop` lowers the backend's in-flight count
and, unless the attempt reported a result, tells the breaker the attempt was
cancelled. Completion, an error and a client disconnect all end there.

### How the shell drives the machine

The proxy never decides to fail over. It makes an attempt, turns what it saw
into a core `Event`, calls `step`, and acts on the new state:

| Shell observes | Event | Machine goes to |
|---|---|---|
| The first content or tool-call delta | `Commit` | `Committed`: this backend only, from now on |
| A `400`, `413` or `422` answer | `Commit`, `Completed` | `Done`: the answer goes to the client unchanged |
| Any other failure before commit | `UpstreamError` | The same candidate (retry budget left), the next one, or `Done(Exhausted)` |
| The candidate's breaker opened after routing | `Skipped` | The next candidate, or `Done(Exhausted)` |
| The response ended | `Completed` | `Done(Completed)` |
| The stream broke after commit | `UpstreamError` (in the machine's model; the shell just ends the response) | `Done(Errored)`: the error passes through, no failover |

Frames that arrive before commit but carry no content, such as a role-only
delta or a keepalive, are held and sent first once the attempt commits, so a
failover never leaks a partial answer from the failed backend.
