---
sidebar_position: 3
title: Health checks
---

# Health checks

Probe `GET /healthz` for liveness and `GET /readyz` for readiness, over HTTP
from your orchestrator. Both answer `200` as long as the process is serving
and say nothing about the backends. The image defines no Docker
`HEALTHCHECK`.

## The two endpoints

| Path | Method | Answer | Token | Means |
|---|---|---|---|---|
| `/healthz` | `GET` (and `HEAD`) | `200`, body `ok` | not required | The process is up and its listener answers |
| `/readyz` | `GET` (and `HEAD`) | `200`, body `ready` | not required | It accepts traffic |

Both are fixed routes in
[`server.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/server.rs)
that return a constant. They sit outside the inbound controls: no bearer
token, no `Origin` check, and they do not take an in-flight slot, so a proxy
at its `limits.in_flight` cap still answers them. Any other method gets `405`.
`metrics.path` may not be set to either path; `--check-config` rejects that.

What they do **not** check today:

- Backend reachability. A switchman whose every backend is down is still
  live and ready; those requests fail with `502` or `503` instead. Watch
  `switchman_proxy_requests{outcome="exhausted"}` and the breaker skips in
  traces for that (see [Observability](./observability.md)).
- The trace collector. An unreachable collector costs traces, never
  readiness.

Use `/healthz` for a liveness probe and `/readyz` for readiness or a load
balancer's health check. Because neither depends on anything but the
process, a failed probe means the process is wedged, gone, or not listening
where you think it is.

## Probing from an orchestrator

The image is `scratch`: there is no shell, `curl` or `wget` inside it, so a
command-style check (`docker run --health-cmd`, a Compose `healthcheck:`
`test:`, a Kubernetes `exec` probe) has nothing to run. Use an HTTP probe
from outside the container.

Kubernetes:

```yaml
livenessProbe:
  httpGet: { path: /healthz, port: 8080 }
  periodSeconds: 10
readinessProbe:
  httpGet: { path: /readyz, port: 8080 }
  periodSeconds: 5
terminationGracePeriodSeconds: 15
```

From another container on the same network, or from the host:

```sh
curl -fsS http://localhost:8080/healthz    # ok
curl -fsS http://localhost:8080/readyz     # ready
```

Uptime monitors (Uptime Kuma, Gatus, Blackbox exporter) work the same way:
an HTTP check for status `200` on `/healthz`.

## Graceful shutdown

switchman stops on SIGINT or SIGTERM; `docker stop` and Kubernetes send
SIGTERM. The sequence, from
[`main.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/main.rs)
and
[`transport.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/transport.rs):

```mermaid
sequenceDiagram
  participant O as Orchestrator
  participant S as switchman
  participant C as Collector
  O->>S: SIGTERM
  S->>S: log "shutting down" (signal=SIGTERM)
  S->>S: stop accepting, close the listener
  S->>S: drain open connections (up to 8 s)
  S->>C: flush in-flight spans (up to 3 s)
  S->>O: exit 0
```

1. It logs `shutting down` with a `signal` field naming `SIGINT` or
   `SIGTERM`.
2. It stops accepting and drops the listening socket. New connections are
   refused from here on.
3. Open connections get **8 seconds** to finish. Requests in progress,
   including streams, keep going; idle keep-alive connections are closed.
   If some are still open at the deadline, it logs
   `connections still open at the drain deadline` and moves on.
4. It flushes spans to the collector, bounded at **3 seconds**, so an
   unreachable collector cannot hold up the stop.
5. It exits `0`.

The worst case is about 11 seconds, one more than Docker's default grace
period of 10. Set `stop_grace_period: 15s` in Compose, `--stop-timeout 15`
on `docker run`, or `terminationGracePeriodSeconds: 15` in Kubernetes if you
run long streams and want them to finish rather than be killed.

A stream longer than the drain window is cut when the process exits. The
client sees the connection close without the protocol's end marker; no other
backend picks it up. Plan restarts for quiet periods if that matters.

Readiness does not flip to failing during the drain. The listener closes
first, so a probe in that window gets a refused connection, which every
orchestrator treats as not ready.
