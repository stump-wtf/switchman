# AGENTS.md

Guidance for agents working in this repository. Project-wide agent rules (forge, git workflow, PRs) live outside this file; this covers only what is specific to switchman.

## Status

Pre-alpha. What exists: layered configuration, a Verus-proved failover state machine in the core, and a binary that serves health, readiness and a Prometheus scrape with JSON logs. The proxy, CEL policy, classification and OpenTelemetry export are unbuilt; the README's "What it will do" list is intent, not behaviour. `otel.endpoint` is a config setting nothing reads yet.

## Commands

```sh
make check   # lint then test; run before every push
make lint    # cargo fmt --all --check, then clippy with -D warnings
make test    # cargo test --workspace --locked
make build   # cargo build --workspace --locked
make verify  # Verus proofs; separate toolchain, not part of make check
make image   # docker build -t switchman:dev
cargo run -p switchman --                      # serve on 127.0.0.1:8080
cargo run -p switchman -- --check-config                 # print resolved config as TOML
SWITCHMAN_LISTEN=0.0.0.0:8080 cargo run -p switchman -- --check-config
```

- `make verify` needs Verus release `0.2026.12.20.7c69201` on `PATH` and toolchain 1.100.1 (see the Makefile header). `vstd` in `Cargo.toml` is pinned to that same release: bump both together. Without Verus, `cargo build` still compiles the core, because a normal build erases specs and proofs.
- Every cargo command in the Makefile uses `--locked`: after changing a dependency, commit the updated `Cargo.lock` or CI fails.
- clippy runs with `--all-targets -D warnings`, so warnings in tests and doc comments fail the build.
- Requires Rust 1.96 or newer (pinned in `rust-version` and in the CI image).

## Architecture

A Cargo workspace with two crates and a hard boundary between them:

| Crate | Role |
|---|---|
| `crates/switchman-core` | The decision core: so far only the failover state machine. Pure and synchronous: no I/O, no async, no `tokio`, no network or filesystem. Its single dependency is `vstd`. |
| `crates/switchman` | The binary: CLI (`src/main.rs`), configuration (`src/config.rs`), logging and metrics (`src/observability.rs`), the axum listener (`src/server.rs`), and later the proxy. A thin adapter that reads bytes, calls the core, writes bytes. |

Rules that follow from the boundary:

- Any decision logic goes in `switchman-core`, with no dependencies beyond `vstd`. Anything that touches the outside world goes in `switchman`.
- New shared dependencies are declared once under `[workspace.dependencies]` in the root `Cargo.toml` and pulled in by crates with `crate = "crate.workspace = true"`. Package metadata (version, edition, rust-version, license) is also workspace-inherited; bump the version in one place.
- The workspace uses resolver 3 and edition 2024.

## The core is verified Rust

`crates/switchman-core/src/lib.rs` lives entirely inside `verus! { ... }`. Its shape:

- Each `exec` function has a `spec` twin (`start` / `start_spec`, `step` / `step_spec`); proofs are stated over the twins. Change one, change the other.
- `start` and `step` are total: no preconditions and no panic. An illegal event returns `None` and leaves the state unchanged. Keep that property when editing; it is a proved theorem.
- `BackendId` is an index into the configured backends, not a position in the candidate list, and deliberately not a string (structural equality helps the solver). Read it through `Candidate::backend`.
- Specs and proofs need the prelude only under `#[cfg(verus_only)]`; keep that cfg on such imports or a normal build warns.
- `mod tests` sits inside `verus!` and drives only the `exec` functions.
- Instrumentation belongs in the shell. The core makes no `tracing` or `metrics` calls and takes no such dependencies.

## Configuration

Layered, each layer overriding the previous: built-in defaults, then an optional TOML file, then environment variables. Flags currently only select the config path.

- File path comes from `--config`/`-c`, which reads the `SWITCHMAN_CONFIG` environment variable through clap. A file named explicitly must exist (`Toml::file_exact`); there is no default file location.
- Environment keys are `SWITCHMAN_<KEY>` for top-level settings and `SWITCHMAN_<SECTION>__<KEY>` (double underscore) for nested ones, e.g. `SWITCHMAN_OTEL__ENDPOINT`.
- `SWITCHMAN_CONFIG` sits inside the `SWITCHMAN_` prefix but names no setting, so `config::load` filters it out of the environment provider. When adding a new env-read flag, extend that filter the same way.
- Every config struct derives `Serialize` and uses `#[serde(default, deny_unknown_fields)]`, so an unknown key or a misspelled environment variable fails at startup. Add new settings as fields on the relevant struct with a doc comment; do not add a catch-all map. A new section needs its struct, its `Default`, and an entry in `Config::with_defaults()`.
- Settings that parse but cannot be used (for now `log.level`, `metrics.path`) are rejected in `validate`, so `--check-config` catches them too.
- `load` returns `Box<figment::Error>` on purpose: `figment::Error` is large enough that clippy rejects it unboxed.
- `--check-config` must print only TOML on stdout. Anything that logs starts after that early return.
- Defaults live in `Config::with_defaults()`, not in `Default`. Keep that function and the doc comments accurate, since `--check-config` prints the result.

## Testing

- Tests are inline `#[cfg(test)]` modules in the file under test; there is no `tests/` directory yet.
- The process environment is global to the test binary, so tests that read or write `SWITCHMAN_*` take the module-level `ENV` mutex and carry a `SAFETY` comment on each `unsafe` env call. Follow that pattern for any new env-dependent test, and remove the variable before asserting.
- The metrics recorder is global, so server tests share one handle through the `OnceLock` in `server::tests::handle`, built by `observability::builder()` so they scrape the same settings as the binary.
- Router tests drive the `Router` with `tower::ServiceExt::oneshot`; no socket is opened.
- Log output is not asserted anywhere; verify formatting by running the binary.

## Observability

- Logs: `tracing` with `tracing-subscriber`'s JSON layer, flattened fields, to stdout. `RUST_LOG` overrides `log.level` and is not a config setting.
- Metrics: the `metrics` facade with `metrics-exporter-prometheus`, rendered by `GET /metrics` on the main listener. All application metrics are named `switchman.*` (dots become underscores on scrape). Record with the macros from the `metrics` crate.
- Request metrics and logs live in one axum middleware (`server::record`), labelled by `MatchedPath`, falling back to the literal `unmatched`. Never label by the raw URL.
- The exporter's upkeep task (`observability::spawn_upkeep`) also refreshes `process_*` gauges; it runs only when metrics are enabled.
- The runtime is built by hand in `main` (`tokio::runtime::Builder`), not `#[tokio::main]`, so `--check-config` can return before any async setup.
- Signal handling is Unix-only (`tokio::signal::ctrl_c`, which covers SIGINT and SIGTERM).

## CI

Gitea Actions at `.gitea/workflows/ci.yaml` runs `make lint`, `make test` and a gitleaks scan on pushes to `main` and on pull requests.

- The Rust jobs run in a `rust:1.96` container that has no `actions/checkout`, so checkout is a plain `git fetch`. The image does not ship `rustfmt` or `clippy`; the lint job installs them with `rustup component add`.
- The checkout fetches anonymously, which works only while the repository is public.
- The `verify` job is advisory: branch protection does not require it.
- The Dockerfile is not built or pushed by CI; `make image` is local only.
- If you change the `Makefile` targets, CI picks them up unchanged; there is no separate CI command list to keep in sync.

## Comment style

Block comments and file headers use the house format seen at the top of `ci.yaml`: a header, a short explanation, then a dated, signed changelog (`@joestump-agent 12/25/2026 - ...`), with no ASCII banners or divider lines.
