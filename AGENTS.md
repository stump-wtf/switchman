# AGENTS.md

switchman is a lightweight LLM router for homelab users running local,
open-source models (vLLM, Ollama, llama.cpp): one binary, a small TOML file,
no database, no admin console. It routes `/v1/chat`, MCP and A2A traffic to
backends with a CEL policy layer and an OpenTelemetry trace of every decision.

This file covers only what is specific to switchman. Project-wide agent rules
(forge, git workflow, PRs) live outside it.

**Status: pre-alpha.** What exists: layered configuration, a Verus-proved
failover state machine in the core, and a binary that serves health, readiness
and a Prometheus scrape with JSON logs, behind an accept loop that speaks
HTTP/1.1 and HTTP/2 and applies the inbound controls to every route an
adapter declares, and that proxies `POST /v1/chat/completions` to the
configured backends, failing over only before an attempt commits. CEL policy,
classification, session pinning and OpenTelemetry spans are unbuilt; the
README's "What it will do" list is intent beyond that, not behaviour.
`otel.endpoint` is a config setting nothing reads yet.

## Crate map

- `crates/switchman-core`: the decision core. Routing, policy evaluation, the
  failover state machine. Today it holds only the failover machine, and its
  single dependency is `vstd`.
- `crates/switchman`: the shell. The binary: `tokio` + `axum` HTTP and SSE,
  classifiers, protocol clients, configuration, tracing. Its files today: the
  CLI (`src/main.rs`), configuration (`src/config.rs`), logging and metrics
  (`src/observability.rs`), the router (`src/server.rs`), the inbound half of
  the shared transport (`src/transport.rs`): the accept loop with its header
  timeout and drain, the token, `Origin`, body limit and in-flight controls
  on the adapters' routes, the security headers, and the `Dispatch` the proxy
  handler implements; the outbound half (`src/upstream.rs`): the one pooled
  client to the backends; the routing state (`src/state.rs`): the in-flight
  counts and breakers behind one mutex, the atomic routing step and the
  reservation guard; and the proxy handler (`src/proxy.rs`), which drives the
  core's machine per request: an attempt runs inside the response future up
  to commit, held frames go first, and after commit the backend's bytes pass
  through unchanged.
  The protocol adapters (`src/adapters/`) hold the traffic half of one trait,
  the registry that refuses a route claimed twice, and contract tests that
  take any adapter with recorded traffic. The binary registers the chat
  adapter, `src/adapters/chat.rs`: the request half of
  `POST /v1/chat/completions`, read into the view and rewritten by exact
  field text (`adapters::TopFields`), with its response half in
  `src/adapters/sse.rs`: a byte-level splitter that gives back SSE frames in
  their original bytes whatever the chunk boundaries, and a pure classifier
  that reads one frame, and its HTTP status, into one of seven frame kinds
  with a fixed effect (only content and tool-call deltas commit) and reads
  usage exactly when the backend reported it.
  A real adapter calls `adapters::contract::check` with its own samples;
  `src/adapters/testing.rs` holds a test adapter for an invented protocol,
  a variant of it for requests that are not safe to repeat, and one broken
  adapter per rule.

Shared dependencies are declared once under `[workspace.dependencies]` in the
root `Cargo.toml` and pulled in by crates with `crate.workspace = true`.
Package metadata (version, edition, rust-version, license) is also
workspace-inherited; bump the version in one place. The workspace uses
resolver 3 and edition 2024. Requires Rust 1.96 or newer (pinned in
`rust-version` and in the CI image).

## The core boundary (ADR-0001)

All decisions live in `switchman-core`. It is pure, synchronous and does no I/O:
no `tokio`, no network, no clock, no trait objects returning futures. Anything
time- or world-dependent (a health and latency snapshot, a clock reading, labels)
is passed in by value. The binary is a thin adapter that reads bytes, calls the
core and writes bytes. Classifiers are the exception by design: they are async
and live in the binary. Any decision logic goes in `switchman-core`, with no
dependencies beyond `vstd`; anything that touches the outside world goes in
`switchman`. Instrumentation belongs in the shell: the core makes no `tracing`
or `metrics` calls and takes no such dependencies.

### The core is verified Rust

`crates/switchman-core/src/lib.rs` holds its code inside `verus! { ... }`, in
the `failover` module. Its shape:

- A normal build compiles the `exec` functions and erases the specs and proofs;
  `make verify` runs the verifier over the same source.
- `start` and `step` each have a `spec` twin (`start_spec`, `step_spec`); proofs
  are stated over the twins. Change one, change the other.
- `start` and `step` are total: no preconditions and no panic. An illegal event
  returns `None` and leaves the state unchanged. Keep that property when
  editing; it is a proved theorem.
- `BackendId` is an index into the configured backends, not a position in the
  candidate list, and deliberately not a string (structural equality helps the
  solver). Read it through `Candidate::backend`.
- Specs and proofs need the prelude only under `#[cfg(verus_only)]`; keep that
  cfg on such imports or a normal build warns.
- `mod tests` sits outside `verus!` and drives only the `exec` functions.

## Build and check

```sh
make build   # cargo build --workspace --locked
make lint    # cargo fmt --all --check, then clippy with -D warnings
make test    # cargo test --workspace --locked
make check   # lint and test together; run it before every push
make verify  # the Verus proofs of switchman-core
make image   # docker build -t switchman:dev, a local image only
cargo run -p switchman --                    # serve on 127.0.0.1:8080
cargo run -p switchman -- --check-config     # print the resolved config as TOML
```

- A clippy warning fails the build. clippy runs with `--all-targets -D
  warnings`, so warnings in tests and doc comments fail it too.
- Every cargo command in the Makefile uses `--locked`: after changing a
  dependency, commit the updated `Cargo.lock` or CI fails.
- `make verify` proves the failover state machine in `switchman-core`. It needs
  the pinned Verus release, which the `Makefile` names, on `PATH` and toolchain
  1.100.1, a separate toolchain, so it is not part of `check`. `vstd` in
  `Cargo.toml` is pinned to that same release: bump both together. Run it after
  any change to the core. Without Verus, `cargo build` still compiles the core,
  because a normal build erases specs and proofs.

A proof is only as strong as its postcondition. When you change a lemma, break
the transition it protects and confirm that `make verify` fails.

CI runs `make lint` and `make test` in the `rust:1.96` image, plus gitleaks and
an advisory `make verify`. Gitea Actions at `.gitea/workflows/ci.yaml` runs on
pushes to `main` and on pull requests.

- The Rust jobs run in a container that has no `actions/checkout`, so checkout
  is a plain `git fetch`. The image does not ship `rustfmt` or `clippy`; the
  lint job installs them with `rustup component add`.
- The checkout fetches anonymously, which works only while the repository is
  public.
- The `verify` job is advisory: branch protection does not require it.
- The `image` job builds and scans the Dockerfile on every run and publishes
  `latest` and `sha-<commit>` for `linux/amd64` only, from `main`
  only, with the organisation's `REGISTRY_TOKEN`; `make image` stays local.
- If you change the `Makefile` targets, CI picks them up unchanged; there is
  no separate CI command list to keep in sync.

## Configuration

Layered, each layer overriding the previous: built-in defaults, then an
optional TOML file, then environment variables. Flags currently only select
the config path.

- File path comes from `--config`/`-c`, which reads the `SWITCHMAN_CONFIG`
  environment variable through clap. A file named explicitly must exist
  (`Toml::file_exact`); there is no default file location.
- Environment keys are `SWITCHMAN_<KEY>` for top-level settings and
  `SWITCHMAN_<SECTION>__<KEY>` (double underscore) for nested ones, e.g.
  `SWITCHMAN_OTEL__ENDPOINT`.
- `SWITCHMAN_CONFIG` sits inside the `SWITCHMAN_` prefix but names no setting,
  so `config::load` filters it out of the environment provider. When adding a
  new env-read flag, extend that filter the same way.
- Every config struct derives `Serialize` and uses
  `#[serde(default, deny_unknown_fields)]`, so an unknown key or a misspelled
  environment variable fails at startup. Add new settings as fields on the
  relevant struct with a doc comment; do not add a catch-all map. A new section
  needs its struct, its `Default`, and an entry in `Config::with_defaults()`.
- Defaults live in `Config::with_defaults()`, not in `Default`. Keep that
  function and the doc comments accurate, since `--check-config` prints the
  result.
- Settings that parse but cannot be used are rejected in `validate`, so
  `--check-config` catches them too: an unknown `log.level`, an unusable
  `metrics.path`, a zero where only a positive value works, a router that is
  not built, and a backend that is duplicated, has a bad URL, has no model,
  or sets `forward_authorization` without `agent` or beside `api_key`. A
  backend's error names it, as `backends[<name>]: ...`.
- `Secret` wraps `auth.token` and a backend's `api_key`. Its `Debug` and
  `Serialize` print `SECRET_PLACEHOLDER`, and its `Deserialize` takes a
  string, a number or a boolean because figment reads an environment value of
  digits as a number. Its field is private: add an accessor where the value is
  first sent.
- `docs/switchman.example.toml` is a complete configuration that a unit test
  loads. Add a key there when you add one to the spec.
- `load` returns `Box<figment::Error>` on purpose: `figment::Error` is large
  enough that clippy rejects it unboxed.
- `--check-config` must print only TOML on stdout. Anything that logs starts
  after that early return.

## Observability

- Logs: `tracing` with `tracing-subscriber`'s JSON layer, flattened fields, to
  stdout. `RUST_LOG` overrides `log.level` and is not a config setting.
- Spans: the OpenTelemetry layer is filtered on its own by `otel.span_filter`
  (`RUST_LOG` syntax, default `switchman=info`), validated in
  `config::validate`. Never add a global filter to the registry in
  `observability::stack`: it would let the log level switch the export off.
- No log line prints a URL as configured: a URL may carry a credential, so
  log scheme and host (`spans::endpoint_for_log`).
- Metrics: the `metrics` facade with `metrics-exporter-prometheus`, rendered by
  `GET /metrics` on the main listener. All application metrics are named
  `switchman.*` (dots become underscores on scrape). Record with the macros
  from the `metrics` crate.
- Request metrics and logs live in one axum middleware (`server::record`),
  labelled by `MatchedPath`, falling back to the literal `unmatched`, and by
  `method_label`, falling back to `other`. Never label by the raw URL or method.
- The exporter's upkeep task (`observability::spawn_upkeep`) also refreshes
  `process_*` gauges. Both it and the recorder exist only when metrics are
  enabled: a recorder nobody drains keeps every histogram sample.
- The runtime is built by hand in `main` (`tokio::runtime::Builder`), not
  `#[tokio::main]`, so `--check-config` can return before any async setup.
- Signal handling is Unix-only (`tokio::signal::unix`): `shutdown` in `main.rs`
  resolves on SIGINT or SIGTERM, and the `shutting down` line names the one
  that arrived. `docker stop` sends SIGTERM.

## Testing

- Unit tests are inline `#[cfg(test)]` modules in the file under test.
  `crates/switchman/tests/` holds integration tests that run the built binary
  (`env!("CARGO_BIN_EXE_switchman")`) with a cleared environment, for what is
  about the process rather than a function: the `--check-config` exit codes
  and streams, and shutdown on SIGINT or SIGTERM. A test that needs the server
  serving binds it to port 0 and reads the address from its `listening` line.
  The transport's own tests (`src/transport.rs`) start `transport::serve` on
  port 0 in-process instead, with the invented adapter and a test `Dispatch`,
  and talk to it with `reqwest` over HTTP/1.1 and over HTTP/2 prior knowledge.
- The process environment is global to the test binary, so tests that read or
  write `SWITCHMAN_*` take the module-level `ENV` mutex and carry a `SAFETY`
  comment on each `unsafe` env call. Follow that pattern for any new
  env-dependent test, and remove the variable before asserting.
- The metrics recorder is global, so server tests share one handle through the
  `OnceLock` in `server::tests::handle`, built by `observability::builder()` so
  they scrape the same settings as the binary.
- Router tests drive the `Router` with `tower::ServiceExt::oneshot`; no socket
  is opened.
- `tests/shutdown.rs` asserts two log lines (`listening` and `shutting
  down`); nothing else asserts log output, so verify other formatting by
  running the binary.

## Decisions and specs

- Architecture Decision Records: `docs/adrs/ADR-XXXX-title.md` (MADR format).
- Specifications: `docs/openspec/specs/<capability>/spec.md` and `design.md`.
- Read the relevant ADR before changing behaviour it governs. Do not relitigate
  a decision in code; propose a new ADR that supersedes it.
- ADR frontmatter edges are forward only (`extends`, `supersedes`, `governs`).

## Governing comments

Every piece of code that implements a decision or requirement carries a
`Governing:` comment naming the ADR and the requirement:

```rust
// Governing: ADR-0002, SPEC-0001 REQ "Commit on First Content"
```

Add one when you implement a requirement, and keep it accurate when you move or
split the code. Update the comment, not just the code, when a requirement changes.

## Comment style

Block comments and file headers use the house format seen at the top of
`ci.yaml`: a header, a short explanation, then a dated, signed changelog
(`@joestump-agent 12/25/2026 - ...`), with no ASCII banners or divider lines.

## Documents

Everything committed is public. Link only public URLs (`github.com`, `docs.rs`,
`crates.io`, vendor sites). Lead with the answer; no padding; no TODOs or
placeholder sections.
