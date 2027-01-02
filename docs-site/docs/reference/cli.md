---
sidebar_position: 3
title: Command line
description: switchman's flags, environment, exit codes, output streams and signals.
---

# Command line

```text
switchman [--config FILE] [--check-config]
switchman --version
switchman --help
```

switchman has no subcommands. Without `--check-config` it loads its
configuration, binds `listen` and serves until SIGINT or SIGTERM. Source:
[`crates/switchman/src/main.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/main.rs).

## Flags

| Flag | Environment | What it does |
|---|---|---|
| `-c`, `--config <FILE>` | `SWITCHMAN_CONFIG` | Path to a TOML config file. Without either, configuration comes from defaults and `SWITCHMAN_*` variables alone. The flag wins over the variable. A named file that does not exist is an error. |
| `--check-config` | | Resolve the configuration, print it to stdout as TOML with secrets masked, and exit. Nothing is bound and nothing is contacted. |
| `-h`, `--help` | | Print help and exit `0`. |
| `-V`, `--version` | | Print `switchman <version>` and exit `0`. |

`switchman --help` prints:

```text
Lightweight LLM router for local open-source models

Usage: switchman [OPTIONS]

Options:
  -c, --config <FILE>  Path to a TOML config file. Without it, configuration comes from environment variables and defaults alone [env: SWITCHMAN_CONFIG=]
      --check-config   Resolve the configuration, print it as TOML and exit
  -h, --help           Print help
  -V, --version        Print version
```

Every configuration key can also be set from the environment; see
[Configuration](./configuration.mdx).

## `--check-config`

Use it to validate a file or an environment before a deploy, or to see what
the three layers resolve to.

```sh
switchman --config switchman.toml --check-config
```

| Result | stdout | stderr | Exit |
|---|---|---|---|
| Valid | The whole resolved configuration as TOML | nothing | `0` |
| Invalid (unknown key, wrong type, failed validation, missing named file) | nothing | `switchman: invalid configuration` and the reason, naming the key or `backends[<name>]` | `1` |

- Secrets print as `token = "<set>"` and `api_key = "<set>"`; their values
  never appear. An empty `auth.token` is no token, and no `token =` line is
  printed.
- A non-loopback `listen` with no `auth.token` still prints and exits `0`.
  The loopback rule is enforced by the server when it starts, not by
  configuration.

```text
$ SWITCHMAN_LIMITS__IN_FLIGHT=0 switchman --check-config
switchman: invalid configuration
limits.in_flight: must be at least 1
```

```text
$ switchman --config /nonexistent/switchman.toml --check-config
switchman: invalid configuration
No such file or directory (os error 2)
 in /nonexistent/switchman.toml TOML file
```

These behaviours are pinned by
[`crates/switchman/tests/check_config.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/tests/check_config.rs).

## Exit codes

| Code | When |
|---|---|
| `0` | `--check-config` with a valid configuration; `--help`; `--version`; a clean shutdown after SIGINT or SIGTERM |
| `1` | Invalid configuration; a non-loopback `listen` without `auth.token`; logging, the metrics recorder, the async runtime or the upstream client could not be set up; the listener could not bind |
| `2` | An unknown flag or a flag without its value (reported by the argument parser) |

## Output streams

| Stream | What goes there |
|---|---|
| stderr | Plain-text startup errors before logging is up: `switchman: invalid configuration ...`, `switchman: refusing to serve: ...`, `switchman: could not start logging: ...`, and `switchman: ...; serving without traces` when the span exporter cannot be built |
| stdout | `--check-config` output; once running, every log line, as JSON, one object per line |

A log line has `timestamp`, `level`, `message`, `target` and `line_number`,
with the event's own fields flattened beside them:

```json
{"timestamp":"2027-01-02T04:03:52.761548Z","level":"INFO","message":"listening","listen":"127.0.0.1:8080","target":"switchman","line_number":162}
{"timestamp":"2027-01-02T04:03:54.761548Z","level":"INFO","message":"request","method":"GET","path":"/healthz","status":"200","duration_ms":0.018709,"target":"switchman::server","line_number":82}
```

Every HTTP request gets one `request` line. `path` is the route pattern, or
`unmatched` for a path no route serves; `method` is one of the standard
methods or `other`. No line carries a message's content, a token or a
backend key.

## `RUST_LOG`

`RUST_LOG` overrides `log.level` for the logs when it is set and parses. It
takes per-crate directives:

```sh
RUST_LOG=switchman=debug,hyper=info switchman --config switchman.toml
```

A `RUST_LOG` that does not parse is ignored and `log.level` applies.
`RUST_LOG` never changes which spans are exported; that is
`otel.span_filter`.

## Signals and shutdown

| Signal | Effect |
|---|---|
| SIGINT (Ctrl-C) | Graceful shutdown |
| SIGTERM (`docker stop`, `systemctl stop`) | Graceful shutdown |

On either signal switchman logs `shutting down` with the signal's name,
stops accepting connections and gives open connections **8 seconds** to
finish. It then flushes pending spans for at most **3 seconds** and exits
`0`. The worst case, about 11 seconds, is one more than Docker's default
10-second stop timeout; give the container a 15-second grace period (see
[Health checks](../ops/health-checks.md#graceful-shutdown)). A connection
still open at the 8-second deadline is logged as a warning and closed.

One fixed timeout applies to every HTTP/1.1 connection: a client has
**10 seconds** to send its request headers, which also bounds an idle
HTTP/1.1 keep-alive connection. An h2c connection has no header timeout: it
stays open until the client closes it or switchman drains it at shutdown.

Shutdown is covered by
[`crates/switchman/tests/shutdown.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/tests/shutdown.rs).

## Building the binary

switchman is built from source. It needs Rust 1.96 or newer.

```sh
git clone https://github.com/stump-wtf/switchman
cd switchman
cargo build --release --locked -p switchman
./target/release/switchman --version
```

Or build the container image, which runs as a non-root user, listens on
`0.0.0.0:8080` and therefore needs `SWITCHMAN_AUTH__TOKEN`:

```sh
docker build --platform linux/amd64 -t switchman .
```

`make image` runs the same build and tags the image `switchman:dev`.

```sh
docker run --rm -p 8080:8080 \
  -e SWITCHMAN_AUTH__TOKEN="$(openssl rand -hex 32)" \
  -v "$PWD/switchman.toml:/etc/switchman/switchman.toml:ro" \
  -e SWITCHMAN_CONFIG=/etc/switchman/switchman.toml \
  switchman
```
