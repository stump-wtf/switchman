# switchman

A lightweight LLM router for people running local, open-source models in a
homelab. What LLDAP is to LDAP and PocketID are to Keycloak: one binary and a
small config file, no database, no admin console.

**Status: pre-alpha.** The repository currently holds the scaffold: a Cargo
workspace, layered configuration and CI. Routing, policy, classification and
tracing land in later changes.

## What it will do

- **Route** OpenAI-compatible `/v1/chat` requests across local backends such
  as vLLM, Ollama and llama.cpp, with routing algorithms as plugins.
- **Policy** written in CEL, evaluated over request metadata and classifier
  labels. Policy never reads message content.
- **Classify** requests through a pluggable classifier layer that turns
  content into labels.
- **Trace** every request, classification, policy decision and upstream
  attempt with OpenTelemetry.
- **Fail over** between backends only until the attempt commits: when the
  backend's answer begins, or as soon as a request that must not run twice is
  sent. After that errors pass through.
- **Understand** the protocols it proxies: `/v1/chat`, MCP (tool capability)
  and A2A (agent skills).

## Configuration

Configuration is layered, each layer overriding the one before it:

1. Built-in defaults.
2. An optional TOML file, given with `--config` or `SWITCHMAN_CONFIG`. A file
   you name explicitly must exist.
3. Environment variables: `SWITCHMAN_LISTEN`, and `SWITCHMAN_<SECTION>__<KEY>`
   for nested settings such as `SWITCHMAN_OTEL__ENDPOINT`.
4. Flags.

Unknown settings are rejected, so a typo fails at startup instead of being
silently ignored. The binary runs with no file at all:

```sh
switchman --check-config
SWITCHMAN_LISTEN=0.0.0.0:8080 switchman --check-config
```

## Layout

| Crate | Role |
|---|---|
| `switchman-core` | The decision core: pure, synchronous, no I/O. Written to be proved with Verus. |
| `switchman` | The binary: CLI, configuration, and later the async server that adapts to the core. |

## Development

Requires Rust 1.96 or newer.

```sh
make check   # lint and test
make lint    # cargo fmt --check and clippy with warnings denied
make test    # cargo test
make verify  # Verus proofs of the failover state machine (see the Makefile)
```

CI runs the same targets in a pinned `rust:1.96` image, plus a gitleaks scan.
The Verus job is advisory until branch protection requires it.

The decision core is verified with [Verus](https://github.com/verus-lang/verus).
Proved, for any sequence of events: `start` and `step` are total (no panic);
once a request commits to a backend it stays on it, and the outcome names that
same backend; a request only ever commits to the candidate it is attempting; an
attempt always points at a real candidate; the number of attempts is bounded by
candidates times (retries plus one); skipping a candidate moves on to the next
one with its full retry budget, counts as no attempt, and is refused once the
request has committed or finished; no event leaves a finished request. Not
proved: anything outside `switchman-core`, including the shell that feeds
events to the machine. In particular the shell must report a skip only instead
of an attempt, never during one.

## License

MIT
