# Design: Configuration

## Context

switchman follows the 12-factor model: one binary, configuration in the environment and an optional TOML file ([ADR-0003](../../../adrs/ADR-0003-layered-12-factor-configuration.md)). The first three layers are implemented on `main`: `crates/switchman/src/config.rs` builds a figment chain (defaults, optional TOML file, environment) and `crates/switchman/src/main.rs` wires clap (`--config`/`-c`, `--check-config`). Flags for single settings and the server that would use the configuration do not exist yet. The keys for limits, routing, breakers, sessions, backends and the tracing switch are specified here and not implemented. The workspace pins `clap` 4 (derive, env), `figment` 0.10 (env, toml), `serde` 1 and `toml` 0.9. This design records why the chain looks the way it does and how future settings will extend it.

## Goals / Non-Goals

### Goals

- Four resolution layers with clear precedence: defaults, optional TOML file, `SWITCHMAN_` environment variables (`__` nesting), flags.
- Strict keys: unknown fields fail at startup, in every layer.
- `SWITCHMAN_CONFIG` names the file without becoming a setting of its own.
- `--check-config` resolves and prints the effective configuration as TOML for CI and container entrypoints.
- Restart-to-apply: no runtime mutation, no admin API, no database.

### Non-Goals

- Hot reload or file watching.
- Secret management beyond what the environment already provides.
- A configuration UI or persistence layer.

## Decisions

### figment as the resolver, one chain per process

**Choice**: Resolution is a single figment chain: `Serialized::defaults(Config::with_defaults())`, then `Toml::file_exact(path)` when a path is named, then `Env::prefixed("SWITCHMAN_").split("__")`, then `.extract()`.
**Rationale**: figment merges providers key by key, which is exactly the layered-override semantics required, and its error type carries enough context (layer, key) to make failures attributable. One chain means one place to reason about precedence.
**Alternatives considered**:
- Hand-rolled layering: rejected, re-implements merge semantics figment already has.
- `config` crate: rejected, figment's provider model maps cleanly onto defaults/file/env and it is already chosen in the brief.

### `Toml::file_exact` for named files, defaults when unnamed

**Choice**: When a config file is named (via `--config` or `SWITCHMAN_CONFIG`), figment's `Toml::file_exact` is used, so a missing file is a hard error. When no file is named, no TOML provider is added and configuration comes from environment and defaults.
**Rationale**: `file_exact` distinguishes "no file wanted" from "file wanted but missing", which the plain `Toml::file` provider blurs. An operator who points switchman at a config path expects a failure if it is not there, not silent default behaviour.
**Alternatives considered**:
- Optional-tolerant file loading: rejected, hides typos in the path at startup.

### Environment provider filters the path variable

**Choice**: `Env::prefixed("SWITCHMAN_").split("__")` runs with `.filter(|key| key != "CONFIG")`, so `SWITCHMAN_CONFIG` feeds the CLI (clap reads it as the flag's env source) but never appears as a setting. A test asserts the two constants agree: `CONFIG_PATH_ENV == format!("{ENV_PREFIX}{CONFIG_PATH_KEY}")`.
**Rationale**: The variable lives inside the prefix by naming convention, but it names a file, not a value. Without the filter it would leak into extraction as a bogus key.
**Alternatives considered**:
- A different prefix for the path variable (for example `SWITCHMAN_CONFIG_FILE` outside the settings namespace): rejected, the brief fixes `SWITCHMAN_CONFIG`, and the filter is one line.

### `deny_unknown_fields` on every struct

**Choice**: `Config` and `Otel` both carry `#[serde(deny_unknown_fields)]` (and `#[serde(default)]` so partial layers still extract). Unknown keys in the TOML file, or in environment variables that map to struct fields, fail at startup.
**Rationale**: Homelab users edit small files by hand; a typo like `listn` should fail loudly at startup rather than silently do nothing. Strictness also makes `--check-config` a real validator.
**Alternatives considered**:
- Lenient parsing with warnings: rejected, warnings get ignored and the config drifts from intent.

### Flags sit above environment, today only via `--config`

**Choice**: The flag layer is the top of the precedence order. Today the only flag that affects resolution is `--config`, which selects the file layer; per-setting flags (for example `--listen`) are not implemented and would be merged above the environment layer when added.
**Rationale**: Keeps the current binary honest about what it does while leaving the precedence order fixed for the future. clap's `env` attribute already lets individual flags read `SWITCHMAN_*` variables, which is the mechanism per-setting flags will use.

### Restart applies changes

**Choice**: Configuration is resolved once at startup and held for the process lifetime. There is no reload, no admin API and no database.
**Rationale**: A restart is the simplest correct way to apply a change, and it matches the single-binary homelab shape. File watching adds edge cases (partial reads, mid-stream reloads) that are not worth it yet.

### Backends are an array of tables, in static priority order

**Choice**: `[[backends]]` holds one table per backend: `name`, `url`, an optional secret `api_key`, `models` as an array of `{ name, upstream, context_length }`, an optional `agent` naming the A2A agent the backend serves, and an optional `forward_authorization` that passes the client's `Authorization` header to the backend instead of an `api_key` ([ADR-0010](../../../adrs/ADR-0010-agentgateway-behind-switchman-before-takeover.md)). The order of the tables is the static priority order. Startup checks five things: names are unique, each `url` parses, each chat backend has at least one model, `forward_authorization` comes with an `agent`, and `api_key` and `forward_authorization` are not both set. An empty list is valid.
**Rationale**: A TOML array of tables keeps its order, which static priority needs; a map from name to backend (`[backends.gpu-0]`) does not promise one, so it would need a separate priority list. One model can be listed under the name clients use and the `upstream` name its backend knows, so a client keeps one model name across backends that store it differently. The checks are the mistakes a hand-edited file makes: a name typed twice, a URL without its scheme, a chat backend copied without its models, a forwarded credential on a backend that serves no agent, and both credentials on one backend. The empty list is valid so that a configuration can start with none and answer every chat request with `404` `model_not_found`.
**Alternatives considered**:
- A map from backend name to its fields: rejected, see above.
- Checking backends at the first request: rejected, a configuration mistake must stop startup ([ADR-0003](../../../adrs/ADR-0003-layered-12-factor-configuration.md)).
- Model names as a plain list of strings: rejected, a backend often knows a model by another name, and `context_length` is what eligibility reads.

## Architecture

```mermaid
flowchart TD
    D[built-in defaults<br/>listen=127.0.0.1:8080<br/>otel.endpoint=http://127.0.0.1:4318] --> F{figment chain}
    T[TOML file<br/>Toml::file_exact, when named] --> F
    E[environment<br/>SWITCHMAN_ prefix, __ nesting,<br/>CONFIG key filtered out] --> F
    L["flags<br/>--config selects the file layer,<br/>per-setting flags future"] --> F
    F -->|extract| C["Config struct<br/>deny_unknown_fields"]
    C -->|ok| P{"--check-config?"}
    C -->|error| X["stderr: invalid configuration<br/>exit non-zero"]
    P -->|yes| O[print resolved TOML<br/>exit zero]
    P -->|no| S[start the server<br/>not implemented, exits zero today]
```

The chain runs once in `main`; the resolved `Config` is the single source of truth for the process lifetime.

## Risks / Trade-offs

- **Environment variables are strings** → figment parses each value before extraction, so `SWITCHMAN_LISTEN=9000` is a number and fails with an extraction error. Anything that parses as a string is accepted: `SWITCHMAN_LISTEN=garbage` passes `--check-config` today, because `listen` is a plain string and nothing checks that it is a socket address.
- **A secret can leak through an error message** → figment prints the offending value in a type error, and an all-digit environment value arrives as a number. A token of digits would therefore fail startup and be printed. `auth.token` and a backend's `api_key` need one type that accepts a number as text and hides its value in `Debug`, `Display` and serialization.
- **Strict keys break on upgrade** → Adding a key is backwards compatible; removing or renaming one is a breaking change that `--check-config` in CI catches before deployment.
- **Process-global environment in tests** → The unit tests serialise access to `SWITCHMAN_*` variables with a mutex, since the environment is global to the test binary.

## Open Questions

- Extending the schema for policy and classifiers, including the policy and classifier deadlines, and for each backend its protocol and its MCP server name: how the `policy` and `classifiers` sections will look (nested tables? CEL expressions inline or in separate files?) is not decided, so that the extension can be designed against real behaviour rather than guessed. Routing, breakers, sessions, limits and the `[[backends]]` table are specified in this document.
- How a `[[backends]]` entry is set from the environment: an array of tables has no natural variable name, and the index form (`SWITCHMAN_BACKENDS__0__NAME`) is awkward to write and breaks when the tables are reordered.
- Whether per-setting flags (`--listen`, `--otel-endpoint`, ...) will be added, and which settings deserve them.
- Whether `--check-config` should also validate values semantically (for example that `otel.endpoint` parses as a URL) beyond figment's type extraction.
- Whether secrets (`auth.token` and a backend's `api_key`) may be set in the file, with file-permission guidance, or in the environment only.
