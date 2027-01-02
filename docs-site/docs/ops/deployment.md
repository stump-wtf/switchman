---
sidebar_position: 2
title: Deployment
---

# Deployment

Build the image from a clone of the repository, then run it with a bearer
token and a mounted config file. There is no published image to pull for
public use: build your own.

```sh
git clone https://github.com/stump-wtf/switchman
cd switchman
make image                       # docker build --platform linux/amd64 -t switchman:dev .
docker run --rm -p 8080:8080 \
  -e SWITCHMAN_AUTH__TOKEN="$(openssl rand -hex 32)" \
  switchman:dev
```

That container serves, but with no backends every chat request answers
`404 model_not_found`. Add a config file with `[[backends]]` as shown
[below](#running-with-a-config-file).

## The image

The [`Dockerfile`](https://github.com/stump-wtf/switchman/blob/main/Dockerfile)
is a two-stage build:

| Property | Value |
|---|---|
| Builder | `rust:1.96-alpine`, compiling `-p switchman` for `x86_64-unknown-linux-musl` with `--release --locked` |
| Final base | `scratch`: no shell, no package manager, no libc |
| Contents | `/usr/local/bin/switchman` (a static binary) and `/etc/ssl/certs/ca-certificates.crt` (for `https://` backends) |
| User | `65532:65532`, unprivileged |
| Environment | `SWITCHMAN_LISTEN=0.0.0.0:8080` |
| Port | `8080` (`EXPOSE 8080`) |
| Entrypoint | `["/usr/local/bin/switchman"]`; arguments you pass to `docker run` go to the binary |
| Platform | `linux/amd64` only |
| `HEALTHCHECK` | none; see [Health checks](./health-checks.md) |

The image deliberately sets no `RUST_LOG`: `RUST_LOG` overrides `log.level`,
so setting it in the image would make `log.level` do nothing.

### Building

Either of these, from the repository root:

```sh
make image                                        # tags switchman:dev
make image IMAGE=switchman:local                  # choose the tag
docker build --platform linux/amd64 -t switchman .
```

`make image` is only a wrapper for the `docker build` line; it always names
`linux/amd64`.

### arm64 hosts

The image is `linux/amd64` only. On an arm64 machine (an Apple Silicon Mac, a
Raspberry Pi) the `--platform linux/amd64` build runs under emulation: it
works, but it is slow. Without `--platform`, the builder stage would be arm64
and fail looking for an `x86_64-linux-musl` C compiler, which is why
`make image` always passes it.

Running the amd64 image under Docker Desktop's QEMU emulation is not
supported: the binary can panic at startup while reading the process's
auxiliary vector for the process metrics. `--check-config` still runs there,
since it exits before metrics start. Deploy the image on an amd64 host, or
build the binary natively with `cargo build --release -p switchman` and run it
outside a container. See
[Troubleshooting](./troubleshooting.md#arm64-panic-reading-the-auxiliary-vector).

## The token is required

The image listens on `0.0.0.0:8080`, which is not a loopback address. switchman
refuses to serve a non-loopback address without `auth.token`, so a container
started without one exits immediately with:

```text
switchman: refusing to serve: listen `0.0.0.0:8080` is not a loopback address and no auth.token is set; set auth.token or bind a loopback address
```

Pass the token through the environment, `SWITCHMAN_AUTH__TOKEN`, rather than
the file. An empty value counts as no token. Clients then send
`Authorization: Bearer <token>` on every chat request. `/healthz`, `/readyz`
and `/metrics` never ask for it.

## Running with a config file

The binary reads a file only when you name one, with `--config`/`-c` or the
`SWITCHMAN_CONFIG` environment variable; a named file must exist. Mount it
read-only and make sure user `65532` can read it (a world-readable `0644`
file is enough):

```toml title="switchman.toml"
[routing]
router = "least-in-flight"

[[backends]]
name = "vllm"
url = "http://vllm:8000/v1"
models = [{ name = "qwen", upstream = "Qwen/Qwen3-32B", context_length = 32768 }]

[[backends]]
name = "ollama"
url = "http://ollama:11434/v1"
models = [{ name = "qwen", upstream = "qwen3:32b" }]
```

```sh
docker run --rm -p 8080:8080 \
  -e SWITCHMAN_AUTH__TOKEN="$TOKEN" \
  -v "$PWD/switchman.toml:/etc/switchman/switchman.toml:ro" \
  switchman:dev --config /etc/switchman/switchman.toml
```

A backend `url` that ends in `/v1` gets `/chat/completions` appended; any
other `url` gets `/v1/chat/completions`. So `http://vllm:8000/v1` and
`http://vllm:8000` reach the same endpoint. Backends are configured in the
file.

Three things in a container differ from a run on your workstation:

- **`listen` in the file is ignored.** Environment variables override the
  file, and the image sets `SWITCHMAN_LISTEN=0.0.0.0:8080`. To change the
  port inside the container, set `SWITCHMAN_LISTEN`.
- **`127.0.0.1` is the container.** A backend or collector on the Docker host
  is not at `127.0.0.1`. Use a service name on a shared network, or
  `host.docker.internal` with `--add-host=host.docker.internal:host-gateway`
  on Linux.
- **The default trace endpoint goes nowhere.** `otel.enabled` defaults to
  `true` and `otel.endpoint` to `http://127.0.0.1:4318`, the container's own
  loopback. Point `SWITCHMAN_OTEL__ENDPOINT` at your collector, or set
  `SWITCHMAN_OTEL__ENABLED=false`. Otherwise switchman logs a
  `failed to export trace batch` warning at most every 30 seconds. Serving
  is unaffected either way.

Check the file before you start the server. `--check-config` resolves the
defaults, the file and the environment, prints the result as TOML and exits,
so it works in the same scratch image:

```sh
docker run --rm \
  -v "$PWD/switchman.toml:/etc/switchman/switchman.toml:ro" \
  switchman:dev --config /etc/switchman/switchman.toml --check-config
```

Secrets print as `<set>`, never their value.

## Docker Compose

```yaml title="compose.yaml"
services:
  switchman:
    build:
      context: ./switchman          # your clone of github.com/stump-wtf/switchman
      platforms: [linux/amd64]
    image: switchman:local
    platform: linux/amd64
    command: ["--config", "/etc/switchman/switchman.toml"]
    ports:
      - "8080:8080"
    environment:
      SWITCHMAN_AUTH__TOKEN: ${ROUTER_TOKEN:?set ROUTER_TOKEN}
      SWITCHMAN_OTEL__ENDPOINT: http://otel-collector:4318
    volumes:
      - ./switchman.toml:/etc/switchman/switchman.toml:ro
    extra_hosts:
      - "host.docker.internal:host-gateway"
    stop_grace_period: 15s
    restart: unless-stopped
```

`stop_grace_period: 15s` leaves room for the shutdown sequence: up to 8
seconds to drain open connections, then up to 3 seconds to flush spans,
which is more than Docker's default of 10 seconds. See
[Health checks](./health-checks.md#graceful-shutdown).

There is no `healthcheck:` block, because the image has no shell or HTTP
client to run one. Probe `/healthz` from outside the container instead.

## Running the binary without Docker

The binary is Unix-only (it handles SIGINT and SIGTERM through
`tokio::signal::unix`) and needs Rust 1.96 or newer to build:

```sh
cargo build --release --locked -p switchman
./target/release/switchman --config switchman.toml
```

Without a token it serves `127.0.0.1:8080` only, which is the intended setup
for a single workstation.
