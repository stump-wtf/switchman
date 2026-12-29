---
status: draft
date: 2026-12-25
implements: [ADR-0003, ADR-0010]
---

# SPEC-0006: Configuration

## Graph Edges

- **Implements:** [ADR-0003](../../../adrs/ADR-0003-layered-12-factor-configuration.md) — layered 12-factor configuration with clap and figment
- **Implements:** [ADR-0010](../../../adrs/ADR-0010-agentgateway-behind-switchman-before-takeover.md) — put agentgateway behind switchman for A2A before taking it over

## Overview

switchman configures itself the 12-factor way: one binary, one small TOML file, environment variables, flags. This spec describes the configuration system in `crates/switchman/src/config.rs` and `crates/switchman/src/main.rs` (clap derive + figment, TOML file), and fixes the rules every future setting must follow: layered precedence, strict keys, and restart-to-apply. Not all of it is implemented; [Current Behaviour Reference](#current-behaviour-reference) says what is. See [ADR-0003](../../../adrs/ADR-0003-layered-12-factor-configuration.md). There is no config database and no mutating admin API.

## Requirements

### Requirement: Layered Resolution Order

Configuration MUST resolve in this order of increasing precedence:

1. Built-in defaults
2. The optional TOML config file, when one is named
3. Environment variables with the `SWITCHMAN_` prefix, using `__` for nesting (for example `SWITCHMAN_OTEL__ENDPOINT` sets `otel.endpoint`)
4. Command-line flags. No flag for a single setting exists yet; the only flag that affects resolution is `--config`

A higher layer MUST override a lower one key by key, and layers MUST merge rather than replace: setting one key in a higher layer MUST NOT discard unrelated keys from lower layers. The implementation is figment: `Serialized::defaults(Config::with_defaults())`, merged with `Toml::file_exact(path)` when a path is given, merged with `Env::prefixed("SWITCHMAN_").split("__")`, then extracted.

#### Scenario: Defaults with no file and no environment

- **WHEN** switchman starts with no config file and no `SWITCHMAN_*` environment variables set
- **THEN** the resolved configuration equals the built-in defaults (`listen = "127.0.0.1:8080"`, `otel.endpoint = "http://127.0.0.1:4318"`)

#### Scenario: Environment overrides the file

- **WHEN** a TOML file sets `listen` and `SWITCHMAN_LISTEN` is also set
- **THEN** the environment value wins for `listen`, and keys set only in the file keep their file values

#### Scenario: Nested environment variable

- **WHEN** `SWITCHMAN_OTEL__ENDPOINT` is set to `http://otel:4318`
- **THEN** `otel.endpoint` resolves to that value and `listen` keeps its lower-layer value

### Requirement: Config File Naming and Existence

The config file MUST be nameable two ways: the `--config` flag (short form `-c`) or the `SWITCHMAN_CONFIG` environment variable, which clap reads as the flag's environment source. `SWITCHMAN_CONFIG` sits inside the `SWITCHMAN_` prefix but names no setting, so the environment provider MUST filter it out of the setting keys. When a file is named, it MUST exist: a named file that does not exist is a startup error (figment's `Toml::file_exact`), not a silent fallback to defaults. When no file is named, configuration comes from environment variables and defaults alone.

#### Scenario: Named file does not exist

- **WHEN** `--config /nonexistent/switchman.toml` is given and the file is missing
- **THEN** startup fails with an error naming the file, and the process exits non-zero

#### Scenario: No file named

- **WHEN** neither `--config` nor `SWITCHMAN_CONFIG` is set
- **THEN** resolution proceeds from defaults and environment variables without a file layer

#### Scenario: SWITCHMAN_CONFIG is not a setting

- **WHEN** `SWITCHMAN_CONFIG` is set to a path and no other variables are set
- **THEN** the file at that path is loaded, and `SWITCHMAN_CONFIG` itself does not appear as a configuration key

### Requirement: Unknown Keys Are Errors

Both the TOML file and the resolved structure MUST reject unknown keys: the `Config` and `Otel` structs carry `#[serde(deny_unknown_fields)]`, so a typo or a stale key fails at startup with an error instead of being ignored. This applies to every layer that feeds extraction, including environment variables. Every struct that the rest of this specification adds MUST do the same, including each `[[backends]]` entry and each of its `models`.

#### Scenario: Typo in the config file

- **WHEN** a TOML file contains `listn = "0.0.0.0:9000"` instead of `listen`
- **THEN** startup fails with an unknown-field error naming the key

### Requirement: --check-config Prints the Resolved Configuration

The `--check-config` flag MUST resolve the configuration through the full layering, print it as TOML (`toml::to_string_pretty`) to stdout, and exit. On success the process exits zero; on any resolution or rendering error it exits non-zero with the error on stderr (`switchman: invalid configuration` plus the figment error, or `switchman: could not render config`). This makes configuration validatable in CI and container entrypoints without starting the server.

#### Scenario: Valid configuration check

- **WHEN** `switchman --check-config` runs with a valid configuration
- **THEN** the resolved configuration is printed as TOML and the process exits zero

#### Scenario: Invalid configuration check

- **WHEN** `switchman --check-config` runs with an unknown key in the config file
- **THEN** the error is printed to stderr and the process exits non-zero

### Requirement: No Runtime Mutation, Restart Applies Changes

There MUST be no configuration database and no mutating admin API. Configuration is resolved once at startup and held for the process lifetime; applying a change means restarting the process. The implementation today resolves configuration in `main` before any serving begins; the server is not yet wired, so resolution is the whole of current startup.

#### Scenario: Changing the file requires a restart

- **WHEN** an operator edits the TOML file while switchman is running
- **THEN** the running process keeps its resolved configuration until it is restarted

### Requirement: File Format and Initial Keys

The config file format MUST be TOML. The schema MUST contain exactly the keys below, each with the built-in default shown. The code on `main` implements a subset of them today; [Current Behaviour Reference](#current-behaviour-reference) says which.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `listen` | string | `127.0.0.1:8080` | Socket address the router listens on |
| `auth.token` | string, secret | unset | Static bearer token; see [Keys for the HTTP Server](#requirement-keys-for-the-http-server) |
| `limits.request_body_bytes` | integer | `8388608` (8 MiB) | Largest accepted request body; see [Keys for the HTTP Server](#requirement-keys-for-the-http-server) |
| `limits.in_flight` | integer | `256` | Global cap on in-flight proxied requests; see [Keys for the HTTP Server](#requirement-keys-for-the-http-server) |
| `routing.router` | string | `static-priority` | Built-in router, `static-priority` or `least-in-flight`; see [Keys for Routing](#requirement-keys-for-routing) |
| `routing.retries_per_candidate` | integer | `0` | Retries of one candidate before the next one |
| `routing.connect_timeout_seconds` | integer | `5` | Time allowed to connect to a backend |
| `routing.attempt_timeout_seconds` | integer | `600` | Time allowed for an attempt before commit |
| `breaker.failures` | integer | `3` | Consecutive failed attempts that open a backend's circuit breaker |
| `breaker.open_seconds` | integer | `30` | Time a breaker stays open before one trial attempt is let through |
| `session.headers` | array of strings | `["x-session-id"]` | Request headers that name a session, tried in order |
| `session.ttl_seconds` | integer | `3600` | Time after its last use at which a pin expires |
| `session.max_entries` | integer | `10000` | Most pins the table holds |
| `session.spill_in_flight` | integer | `4` | Difference in requests in flight at which a pinned backend spills |
| `otel.enabled` | boolean | `true` | Whether spans are created and exported; see [Keys for Tracing](#requirement-keys-for-tracing) |
| `otel.endpoint` | string | `http://127.0.0.1:4318` | OTLP/JSON collector; spans go to `{otel.endpoint}/v1/traces` (see [SPEC-0004](../decision-tracing/spec.md)) |
| `otel.span_filter` | string | `switchman=info` | Which spans are exported, as `RUST_LOG` style directives. `info` and above from switchman's own targets by default; a bare level such as `trace` exports every span, dependencies included. Independent of `log.level` and `RUST_LOG` |
| `log.level` | string | `info` | Most detailed level logged: `error`, `warn`, `info`, `debug` or `trace`. `RUST_LOG` overrides it |
| `metrics.enabled` | boolean | `true` | Whether metrics are recorded and served |
| `metrics.path` | string | `/metrics` | Path of the Prometheus scrape: a plain path that no health endpoint uses |
| `backends` | array of tables | empty | The backends; see [Backends](#requirement-backends) |

Environment variables mirror the schema, with `__` for nesting: `SWITCHMAN_LISTEN` sets `listen`, `SWITCHMAN_OTEL__ENDPOINT` sets `otel.endpoint`, `SWITCHMAN_ROUTING__ROUTER` sets `routing.router`. How a `[[backends]]` entry is set from the environment is an open question in [design.md](design.md).

#### Scenario: Minimal config file

- **WHEN** a TOML file contains only `listen = "0.0.0.0:9000"`
- **THEN** `listen` resolves to `0.0.0.0:9000` and `otel.endpoint` keeps its default

### Requirement: Keys for the HTTP Server

[SPEC-0001](../request-routing/spec.md) and [SPEC-0005](../protocol-adapters/spec.md) need three more settings. **None is implemented**: the server answers only health and metrics requests, and today all three keys fail startup as unknown. They MUST be added under these names:

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `auth.token` | string, secret | unset | Static bearer token. While it is unset, the proxy starts only on a loopback address |
| `limits.request_body_bytes` | integer | `8388608` (8 MiB) | Largest accepted request body |
| `limits.in_flight` | integer | `256` | Global cap on in-flight proxied requests |

`auth.token` is a secret. `--check-config` MUST show whether it is set but print a placeholder instead of its value, and no error, log line or span MAY contain the value. A token made of digits only MUST be accepted from every layer, and a token shaped like a float — one carrying a decimal point — MUST be kept as the string the proxy sends.

`limits.in_flight` is the cap that the Rate Limiting section of [SPEC-0001](../request-routing/spec.md) requires: a proxied request that arrives while `limits.in_flight` proxied requests are in flight MUST receive `503` with code `overloaded`, before any backend is contacted. `/healthz` and `/v1/models` reach no backend and MUST NOT count towards it.

#### Scenario: Token in the printed configuration

- **WHEN** `SWITCHMAN_AUTH__TOKEN` is set and `switchman --check-config` runs
- **THEN** the output shows that a token is configured and does not contain it

#### Scenario: Token made of digits

- **WHEN** `SWITCHMAN_AUTH__TOKEN` is set to a value of digits only
- **THEN** startup succeeds and the value is used as a string

#### Scenario: In-flight cap

- **WHEN** `limits.in_flight` proxied requests are in flight and another proxied request arrives
- **THEN** it receives `503` with code `overloaded`, and no backend is contacted for it

### Requirement: Keys for Routing

`routing.router` names the built-in router of [SPEC-0001](../request-routing/spec.md). It MUST accept `static-priority` and `least-in-flight`. The other three router names of that specification, `least-latency`, `capability-match` and `cost-aware`, MUST fail startup with an error that says they are not implemented. Any other value MUST fail startup as an unknown value. `static-priority` MUST order the backends as `[[backends]]` lists them.

`routing.retries_per_candidate` is the retry budget of the requirement "Attempt-Scoped Guards" in [SPEC-0001](../request-routing/spec.md). `routing.connect_timeout_seconds` bounds the connection to a backend, and `routing.attempt_timeout_seconds` bounds an attempt before commit. The attempt timeout MUST be read to cover a whole generation, because a response that is not streamed commits on its first byte and nothing can fail over after that.

#### Scenario: Router that is not implemented

- **WHEN** `routing.router = "least-latency"` is configured
- **THEN** startup fails with an error that says `least-latency` is not implemented

#### Scenario: Unknown router

- **WHEN** `routing.router = "round-robin"` is configured
- **THEN** startup fails with an error that names the key and the value

#### Scenario: Routing defaults

- **WHEN** no key under `routing` is set
- **THEN** static priority is used, with no retries, a connect timeout of 5 seconds and an attempt timeout of 600 seconds

### Requirement: Keys for the Circuit Breaker

`breaker.failures` is the number of attempts in a row that have to fail on a backend before its circuit breaker opens, and `breaker.open_seconds` is how long the breaker then stays open before one trial attempt is let through ([SPEC-0001](../request-routing/spec.md), "Attempt-Scoped Guards").

#### Scenario: Breaker opens after three failures

- **WHEN** `breaker.failures` is 3 and three attempts on `a` in a row fail
- **THEN** the breaker of `a` opens

#### Scenario: Trial after the open time

- **WHEN** the breaker of `a` has been open for `breaker.open_seconds`
- **THEN** exactly one trial attempt on `a` is let through

### Requirement: Keys for Session Pinning

`session.headers` lists the request headers that can name a session, tried in order ([SPEC-0001](../request-routing/spec.md), "Session Pinning"). A client that sends another header is added by configuration, not by code. `session.ttl_seconds`, `session.max_entries` and `session.spill_in_flight` are the expiry, the size of the pin table and the spill threshold of that requirement.

#### Scenario: Another client's header

- **WHEN** `session.headers = ["x-session-id", "conversation-id"]` is configured and a request carries `conversation-id` and not `x-session-id`
- **THEN** that value names the session

#### Scenario: Session defaults

- **WHEN** no key under `session` is set
- **THEN** the session header is `x-session-id`, a pin expires 3600 seconds after its last use, the table holds 10000 pins, and a pinned backend spills at a difference of 4 requests in flight

### Requirement: Backends

A backend MUST be configured as one `[[backends]]` table with these keys:

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `name` | string | required | Unique among the backends. The order of the tables is the static priority order |
| `url` | string | required | Base URL of the backend. For a chat backend `/chat/completions` is appended |
| `api_key` | string, secret | unset | The backend's own key, sent to the backend in place of the client's token |
| `models` | array of tables | required | The models the backend serves. A chat backend without models fails startup; an A2A backend named by `agent` needs none |
| `agent` | string | unset | The A2A agent this backend serves, and the `{agent}` of its `/a2a/{agent}` route. Unset means a chat backend ([ADR-0010](../../../adrs/ADR-0010-agentgateway-behind-switchman-before-takeover.md)) |
| `forward_authorization` | boolean | `false` | Forward the client's `Authorization` header to the backend instead of an `api_key`. Allowed only with `agent`, and not with `api_key` |

Each entry of `models` has `name`, the model as clients name it (required); `upstream`, the name the backend knows it by (defaults to `name`); and `context_length`, optional.

```toml
[[backends]]
name = "gpu-0"                      # unique; order is static priority
url = "http://127.0.0.1:8001/v1"    # "/chat/completions" is appended
api_key = "..."                     # optional, secret, masked like auth.token
models = [{ name = "qwen", upstream = "qwen-35b", context_length = 131072 }]
# `upstream` defaults to `name`; `context_length` is optional

[[backends]]
name = "research"                         # an A2A agent through agentgateway
url = "https://a2a.stump.rocks/agents/kagent/research"  # the gateway at its <namespace>/<name> path, not the agent's own service
agent = "research"                         # serves /a2a/research
forward_authorization = true               # the gateway checks the caller's token
```

Startup MUST fail on a duplicate backend name, a `url` that is not a valid URL, a chat backend without `models`, `forward_authorization` on a backend without `agent`, or `api_key` and `forward_authorization` on one backend, naming the backend and the fault. An empty `[[backends]]` list MUST be accepted. `api_key` is a secret and MUST be masked like `auth.token`: `--check-config` shows whether it is set and prints a placeholder, and no error, log line or span MAY contain the value.

How an MCP server names itself in a backend is not decided yet; see the Open Questions of [design.md](design.md). An A2A agent is named by `agent`.

#### Scenario: Duplicate name

- **WHEN** two `[[backends]]` tables have `name = "gpu-0"`
- **THEN** startup fails with an error that names `gpu-0` and says the name is duplicated

#### Scenario: Invalid URL

- **WHEN** a backend has `url = "not a url"`
- **THEN** startup fails with an error that names the backend and the URL

#### Scenario: Backend without models

- **WHEN** a chat backend has no `models`
- **THEN** startup fails with an error that names the backend

#### Scenario: Forwarded authorization without an agent

- **WHEN** a backend sets `forward_authorization = true` and no `agent`
- **THEN** startup fails with an error that names the backend

#### Scenario: Both credentials

- **WHEN** a backend sets `api_key` and `forward_authorization = true`
- **THEN** startup fails with an error that names the backend

#### Scenario: No backends

- **WHEN** the configuration has no `[[backends]]` table
- **THEN** startup succeeds, and a chat request receives `404` with code `model_not_found`

#### Scenario: Backend key is masked

- **WHEN** a backend has `api_key` set and `switchman --check-config` runs
- **THEN** the output shows that the backend has a key and does not contain the key

### Requirement: Keys for Tracing

`otel.enabled` MUST be the switch that [SPEC-0004](../decision-tracing/spec.md) requires. When it is `false`, no exporter MUST be installed and nothing MUST be sent to `otel.endpoint`, whatever `otel.endpoint` says. When it is `true`, spans MUST be exported as OTLP in JSON to `{otel.endpoint}/v1/traces`.

#### Scenario: Tracing switched off

- **WHEN** `otel.enabled = false` is configured and requests complete
- **THEN** nothing is sent to `otel.endpoint`, and the requests are routed as with tracing on

#### Scenario: Tracing defaults

- **WHEN** no key under `otel` is set and a request completes
- **THEN** the request's spans are posted as JSON to `http://127.0.0.1:4318/v1/traces`

### Requirement: Error Handling Standards

All error-producing operations MUST follow structured error handling:

- Errors MUST be wrapped with contextual information at each layer boundary (for example "failed to load config file: /etc/switchman.toml: unknown field `listn`")
- Sentinel errors MUST be defined for domain-specific failure modes that callers need to distinguish programmatically (missing file, unknown key, render failure)
- Silent error swallowing MUST NOT occur: every error MUST be either returned to the caller, logged with sufficient context, or explicitly handled with a documented reason for suppression
- Structured logging MUST be used for error reporting (key-value pairs, not string interpolation)

#### Scenario: Layer failure is attributable

- **WHEN** resolution fails inside the TOML layer
- **THEN** the error names the file and the failing key, so the operator knows which layer to fix

## Current Behaviour Reference

This is what the code on `main` does. Anything else in this specification is a requirement for code that is still to be written.

**Implemented**

- `crates/switchman/src/config.rs` defines `Config { listen, auth, limits, routing, breaker, session, otel, log, metrics, backends }` and the section structs, all `#[serde(default, deny_unknown_fields)]` (`Backend` and `Model` require their keys). `Otel` defaults to `enabled = true`, `http://127.0.0.1:4318` and `span_filter = "switchman=info"`. `Secret` wraps `auth.token` and a backend's `api_key`; its `Debug` and `Serialize` print a placeholder.
- `validate` rejects an unknown `log.level`, an `otel.span_filter` that is empty or does not parse as filter directives, an unusable `metrics.path`, a zero where only a positive value works, a router that is not built or unknown, an empty `session.headers`, and each fault of the Backends requirement. A backend's error names it as `backends[<name>]`.
- `load()` builds the figment chain for the first three layers: defaults, optional `Toml::file_exact`, `Env::prefixed("SWITCHMAN_").split("__")` with the `CONFIG` key filtered out.
- `crates/switchman/src/main.rs` defines the clap `Cli`: `--config`/`-c` with `env = "SWITCHMAN_CONFIG"`, and `--check-config`, which prints the resolved config as pretty TOML. The exit code is `ExitCode::SUCCESS` or `ExitCode::FAILURE`.
- `docs/switchman.example.toml` is a complete configuration that a unit test loads.

**Not implemented**

- The flag layer. There are no flags for single settings, so nothing overrides the environment.
- Proxying and trace export. The binary serves health and metrics on `listen` until SIGINT or SIGTERM and answers 404 to everything else. Nothing reads `otel.*`, `auth.*`, `limits.*`, `routing.*`, `breaker.*`, `session.*` or `backends` yet.
- `[[backends]]` from the environment. See the Open Questions of [design.md](design.md).
- Part of the Error Handling Standards. Errors name the key, and a backend's error names the backend, but there are no sentinel error types, and errors are plain text on stderr, not structured fields.

**Tests**: unit tests in `config.rs` cover the defaults of every section against this specification, every section set from the environment, a token of digits kept as a string, a token of a float shape kept as the string the proxy sends, secrets absent from the rendered TOML, the `Debug` output and an error, the example file, each backend fault naming its backend, unknown keys inside a backend and a model, and the earlier cases: a minimal file, the environment overriding defaults and the file, nesting, unknown keys in the file and in the environment, the path variable not being a setting, constant agreement between `SWITCHMAN_CONFIG` and the prefix constants, and the missing-file error. `tests/check_config.rs` runs the binary for the `--check-config` scenarios.

## Implementation Notes

- Flags today affect resolution through `--config` (which selects the file layer); per-setting flags (for example a `--listen` flag) are not implemented yet and would sit at the top of the precedence order when added.
- The environment provider's filter is on the key after prefix stripping: `CONFIG` is removed, everything else under `SWITCHMAN_` is a candidate setting.
