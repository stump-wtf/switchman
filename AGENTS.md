# AGENTS.md

switchman is a lightweight LLM router for homelab users running local,
open-source models (vLLM, Ollama, llama.cpp): one binary, a small TOML file,
no database, no admin console. It routes `/v1/chat`, MCP and A2A traffic to
backends with a CEL policy layer and an OpenTelemetry trace of every decision.

## Crate map

- `crates/switchman-core`: the decision core. Routing, policy evaluation, the
  failover state machine.
- `crates/switchman`: the shell. The binary: `tokio` + `axum` HTTP and SSE,
  classifiers, protocol clients, configuration, tracing.

## The core boundary (ADR-0001)

All decisions live in `switchman-core`. It is pure, synchronous and does no I/O:
no `tokio`, no network, no clock, no trait objects returning futures. Anything
time- or world-dependent (a health and latency snapshot, a clock reading, labels)
is passed in by value. The binary is a thin adapter that reads bytes, calls the
core and writes bytes. Classifiers are the exception by design: they are async
and live in the binary.

## Build and check

- `make build`: build the workspace, locked.
- `make lint`: `cargo fmt --check` and `clippy` with warnings denied.
- `make test`: `cargo test`, locked.
- `make check`: lint and test together. Run it before committing; a clippy warning
  fails the build.
- `make verify`: the Verus proofs of `switchman-core`. It needs the pinned Verus
  release, which the `Makefile` names. Run it after any change to the core.

CI runs `make lint` and `make test` in the `rust:1.96` image, plus gitleaks and an
advisory `make verify`.

A proof is only as strong as its postcondition. When you change a lemma, break the
transition it protects and confirm that `make verify` fails.

## Decisions and specs

- Architecture Decision Records: `docs/adrs/ADR-XXXX-title.md` (MADR format).
- Specifications: `docs/openspec/specs/<capability>/spec.md` and `design.md`.
- Read the relevant ADR before changing behaviour it governs. Do not relitigate a
  decision in code; propose a new ADR that supersedes it.
- ADR frontmatter edges are forward only (`extends`, `supersedes`, `governs`).

## Governing comments

Every piece of code that implements a decision or requirement carries a
`Governing:` comment naming the ADR and the requirement:

```rust
// Governing: ADR-0002, SPEC-0001 REQ "Commit on first content byte"
```

Add one when you implement a requirement, and keep it accurate when you move or
split the code. Update the comment, not just the code, when a requirement changes.

## Documents

Everything committed is public. Link only public URLs (`github.com`, `docs.rs`,
`crates.io`, vendor sites). Lead with the answer; no padding; no TODOs or
placeholder sections.
