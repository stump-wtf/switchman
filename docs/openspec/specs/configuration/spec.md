---
status: draft
date: 2026-12-25
implements: [ADR-0003]
---

# SPEC-0006: Configuration

## Graph Edges

- **Implements:** [ADR-0003](../../../adrs/ADR-0003-layered-12-factor-configuration.md) — layered 12-factor configuration with clap and figment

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
- **THEN** the resolved configuration equals the built-in defaults (`listen = "127.0.0.1:8080"`, `otel.endpoint = "http://127.0.0.1:4317"`)

#### Scenario: Environment overrides the file

- **WHEN** a TOML file sets `listen` and `SWITCHMAN_LISTEN` is also set
- **THEN** the environment value wins for `listen`, and keys set only in the file keep their file values

#### Scenario: Nested environment variable

- **WHEN** `SWITCHMAN_OTEL__ENDPOINT` is set to `http://otel:4317`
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

Both the TOML file and the resolved structure MUST reject unknown keys: the `Config` and `Otel` structs carry `#[serde(deny_unknown_fields)]`, so a typo or a stale key fails at startup with an error instead of being ignored. This applies to every layer that feeds extraction, including environment variables.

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

The config file format MUST be TOML. The schema implemented today contains exactly these keys, with these built-in defaults:

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `listen` | string | `127.0.0.1:8080` | Socket address the router listens on |
| `otel.endpoint` | string | `http://127.0.0.1:4317` | OTLP endpoint for trace export (see [SPEC-0004](../decision-tracing/spec.md)) |

Environment variables mirror the schema: `SWITCHMAN_LISTEN` sets `listen`, `SWITCHMAN_OTEL__ENDPOINT` sets `otel.endpoint`.

#### Scenario: Minimal config file

- **WHEN** a TOML file contains only `listen = "0.0.0.0:9000"`
- **THEN** `listen` resolves to `0.0.0.0:9000` and `otel.endpoint` keeps its default

### Requirement: Keys for the HTTP Server

[SPEC-0001](../request-routing/spec.md) and [SPEC-0005](../protocol-adapters/spec.md) need two more settings. **Neither is implemented**: there is no HTTP server yet, and today both keys fail startup as unknown. The change that adds the server MUST add them under these names:

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `auth.token` | string, secret | unset | Static bearer token. While it is unset, the proxy starts only on a loopback address |
| `limits.request_body_bytes` | integer | `8388608` (8 MiB) | Largest accepted request body |

`auth.token` is a secret. `--check-config` MUST show whether it is set but print a placeholder instead of its value, and no error, log line or span MAY contain the value. A token made of digits only MUST be accepted from every layer.

#### Scenario: Token in the printed configuration

- **WHEN** `SWITCHMAN_AUTH__TOKEN` is set and `switchman --check-config` runs
- **THEN** the output shows that a token is configured and does not contain it

#### Scenario: Token made of digits

- **WHEN** `SWITCHMAN_AUTH__TOKEN` is set to a value of digits only
- **THEN** startup succeeds and the value is used as a string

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

- `crates/switchman/src/config.rs` defines `Config { listen, otel }` and `Otel { endpoint }`, both `#[serde(default, deny_unknown_fields)]`. `with_defaults()` supplies `127.0.0.1:8080` and `http://127.0.0.1:4317`.
- `load()` builds the figment chain for the first three layers: defaults, optional `Toml::file_exact`, `Env::prefixed("SWITCHMAN_").split("__")` with the `CONFIG` key filtered out.
- `crates/switchman/src/main.rs` defines the clap `Cli`: `--config`/`-c` with `env = "SWITCHMAN_CONFIG"`, and `--check-config`, which prints the resolved config as pretty TOML. The exit code is `ExitCode::SUCCESS` or `ExitCode::FAILURE`.

**Not implemented**

- The flag layer. There are no flags for single settings, so nothing overrides the environment.
- Serving. Without `--check-config` the binary resolves the configuration and exits `0`; it does not open `listen` or export to `otel.endpoint`. Holding the configuration for the process lifetime, and applying changes on restart, describe the future server.
- The keys `auth.token` and `limits.request_body_bytes`.
- Part of the Error Handling Standards. Errors name the layer and the key, but there are no sentinel error types, and errors are plain text on stderr, not structured fields.

**Tests**: unit tests in `config.rs` cover defaults, a minimal file, the environment overriding defaults and the file, nesting, unknown keys in the file and in the environment, the path variable not being a setting, constant agreement between `SWITCHMAN_CONFIG` and the prefix constants, and the missing-file error. `tests/check_config.rs` runs the binary for the `--check-config` scenarios.

## Implementation Notes

- Flags today affect resolution through `--config` (which selects the file layer); per-setting flags (for example a `--listen` flag) are not implemented yet and would sit at the top of the precedence order when added.
- The environment provider's filter is on the key after prefix stripping: `CONFIG` is removed, everything else under `SWITCHMAN_` is a candidate setting.
