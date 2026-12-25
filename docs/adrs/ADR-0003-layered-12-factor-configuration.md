---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
---

# ADR-0003: Layered 12-factor configuration with clap and figment

## Context and Problem Statement

switchman is "one binary and a small config file": no database, no admin console,
deployed by dropping a binary and a TOML file on a host or in a container. How
does configuration get into the process, in a way that works for a file on a
homelab host and for environment variables in a compose file, and fails loudly on
a mistake rather than silently ignoring it?

## Decision Drivers

* No state store: configuration is input, not data the application owns.
* Containers set environment variables; bare-metal users edit a file; both must
  work at once with predictable precedence.
* A typo must stop startup, not fall back to a default.
* Already implemented on `main`; the ADR records the design, it does not propose
  a rewrite.

## Considered Options

* `clap` + `figment`: separate CLI parsing and layered loading
* One config crate (for example `config-rs`) doing both
* A single hand-rolled loader
* A mutating admin API backed by a config store

## Decision Outcome

Chosen option: "`clap` + `figment`", because layering and CLI parsing are
different problems with good, small libraries, and figment reports which layer
and key produced an error.

### Layers

In order of increasing precedence, later layers override earlier ones:

1. **Built-in defaults**: `listen = "127.0.0.1:8080"`,
   `otel.endpoint = "http://127.0.0.1:4317"`.
2. **Optional TOML file**, named by `--config FILE` or `SWITCHMAN_CONFIG`. When
   a path is named the file must exist; a missing file is a startup error.
3. **Environment**: prefix `SWITCHMAN_`, `__` for nesting, so
   `SWITCHMAN_OTEL__ENDPOINT` sets `otel.endpoint`.
4. **Flags**: today the only flag that affects configuration is `--config`,
   which selects the file layer. A `--check-config` flag resolves the
   configuration, prints it as TOML and exits.

Every struct uses `#[serde(deny_unknown_fields)]`, so an unknown key in the file
or the environment fails at startup. `SWITCHMAN_CONFIG` sits inside the prefix
but names no setting, so the environment provider filters it out.

Changes apply on restart. There is no config database and no mutating admin API.

### Consequences

* Good, because precedence is explicit in one function and one order.
* Good, because an unknown key is an error in every layer.
* Good, because `--check-config` shows exactly what a deployment will run with.
* Bad, because figment's error type is boxed and its messages are its own.
* Bad, because every change needs a restart; there is no live tuning.
* Neutral, because deep nesting through `__` gets ugly for keys more than two
  levels down; the config is kept shallow.

### Confirmation

* Unit tests in `crates/switchman/src/config.rs` cover: defaults alone,
  environment overriding defaults, a nested variable setting a section,
  `SWITCHMAN_CONFIG` not being a setting, and a named missing file being an
  error.
* SPEC-0006 (configuration) adds a test for an unknown key in the file and in
  the environment.

## Pros and Cons of the Options

### `clap` + `figment`

[clap](https://crates.io/crates/clap) 4 with derive parses flags;
[figment](https://crates.io/crates/figment) 0.10 merges providers (`Serialized`
defaults, `Toml::file_exact`, `Env::prefixed(..).split(..)`) and extracts into
`serde` structs. This is what `config.rs` does.

* Good, because each layer is one provider and the merge order is the precedence.
* Good, because errors name the file, key and value that failed.
* Good, because clap handles help text and `--config`'s environment fallback.
* Bad, because two crates and two mental models for "configuration".
* Bad, because a flag cannot yet override an individual setting; only `--config`
  participates.

### One config crate doing both

[`config-rs`](https://crates.io/crates/config) builds a layered configuration
from files and environment.

* Good, because one dependency and one API.
* Good, because it supports more file formats than TOML.
* Bad, because it does not parse a command line, so clap is needed anyway.
* Neutral, because a file source is required unless it is marked
  `required(false)`, so "must exist when named" works there too.
* Neutral, because each value records the origin it came from, so it can also say
  which layer set a key. It has no advantage over figment that would justify
  replacing working code.

### A single hand-rolled loader

Read a file with `toml`, walk the environment, apply overrides in code.

* Good, because no dependencies beyond `toml` and `serde`.
* Bad, because nesting, type errors and "which layer set this" all become custom
  code to test and maintain.
* Bad, because the home-grown parts would be unverified shell code under ADR-0001.

### A mutating admin API with a store

Endpoints that write backends or policy to a file or embedded database.

* Good, because tuning without a restart is convenient.
* Bad, because it contradicts "no database, no admin console" and adds an
  authenticated write surface to a network-facing binary.
* Bad, because stored state drifts from the file in version control, and a
  restart could revert or conflict with it.

## Architecture Diagram

```mermaid
flowchart LR
    D["Built-in defaults<br/>Serialized::defaults"] --> M{Figment merge}
    F["TOML file (optional, must exist when named)<br/>Toml::file_exact"] --> M
    E["Environment<br/>Env::prefixed SWITCHMAN_ , split __<br/>filter: not CONFIG"] --> M
    M --> X["extract into Config<br/>deny_unknown_fields"]
    L["clap: --config FILE (env SWITCHMAN_CONFIG)"] -. selects .-> F
    L --> C{"--check-config?"}
    X --> C
    C -- yes --> P["print TOML, exit 0"]
    C -- no --> R["run server"]
    X -. error .-> ERR["print error, exit 1"]
```

## More Information

* Implementation: `crates/switchman/src/config.rs` and `main.rs` on `main`.
* SPEC-0006 (configuration) specifies the requirements; its backend quality
  requirements cover the fail-fast behaviour.
* [figment documentation](https://docs.rs/figment)
