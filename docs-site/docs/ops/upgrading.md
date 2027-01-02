---
sidebar_position: 5
title: Upgrading
---

# Upgrading

switchman is pre-alpha: there are no releases, no changelog and no
compatibility promise yet. Pin the commit you build from, validate your
configuration against the new build with `--check-config` before you
restart, and expect a renamed or removed key to stop the new build at
startup rather than be ignored.

## Configuration changes need a restart

Configuration is read once, at startup, from built-in defaults, then the
file named by `--config`/`SWITCHMAN_CONFIG`, then `SWITCHMAN_*` environment
variables. Nothing watches the file and there is no reload signal. To apply
a change, restart the process or recreate the container.

A restart drains open connections for up to 8 seconds (see
[Graceful shutdown](./health-checks.md#graceful-shutdown)) and resets the
in-memory routing state (see [Data and backups](./data-and-backups.md)).

## Validate with `--check-config`

`switchman --check-config` loads the configuration exactly as the server
would, runs every validation, prints the resolved result as TOML on stdout
and exits:

| Result | Exit code | stdout | stderr |
|---|---|---|---|
| Valid | `0` | The resolved configuration as TOML | empty |
| Invalid | `1` | empty | `switchman: invalid configuration` and the reason, naming the key |
| Named file missing | `1` | empty | The error, naming the file |

It catches unknown keys, wrong types, an unknown `log.level`, an unparseable
`otel.span_filter`, an unusable `metrics.path`, a zero where only a positive
number works, an unknown or unbuilt `routing.router`, an empty
`session.headers`, and a backend that is duplicated, has no model, has a URL
that is not `http://` or `https://`, or has an `api_key` that cannot be sent
as a header.

It does **not** apply the non-loopback rule: a configuration that binds
`0.0.0.0` with no token prints and exits `0`, and the server then refuses to
start with it. That rule belongs to the server, so check the token
separately.

Run it in CI against the configuration you deploy, with the image you are
about to deploy:

```sh
docker run --rm \
  -v "$PWD/switchman.toml:/etc/switchman/switchman.toml:ro" \
  switchman:candidate --config /etc/switchman/switchman.toml --check-config
```

The image has no shell, so you cannot wrap the entrypoint in a script that
checks first. Run the check as a separate step before the rollout: a CI job,
a Kubernetes init container using the same image and arguments plus
`--check-config`, or a deploy script.

The printed TOML shows `token = "<set>"` and `api_key = "<set>"` in place of
secrets. Do not feed it back in as a configuration: those values would then
be the literal string `<set>`.

## Unknown keys fail startup

Every configuration section refuses unknown fields. A key that a new build
renamed or removed, in the file or in the environment, is an error: the
process prints `switchman: invalid configuration` on stderr, followed by a
message that names the unknown key and, for a file, the file, and exits `1`.

The same applies to a stray environment variable with the `SWITCHMAN_`
prefix, such as a misspelled `SWITCHMAN_LIMITS__INFLIGHT`. Clear old
variables from your environment files when a key changes.

This is deliberate: a typo fails loudly instead of silently running on a
default. It also means an upgrade that changes a key cannot start on the old
configuration, which is why `--check-config` belongs before the restart.

## Pin by commit

The crate version (`0.0.1` today) is not bumped per commit, so
`switchman --version` and the `version` label on `switchman_build_info` do
not tell two builds apart. Tag your images by commit instead:

```sh
git clone https://github.com/stump-wtf/switchman
cd switchman
git checkout <commit>
make image IMAGE=switchman:$(git rev-parse --short HEAD)
```

Before moving to a newer commit, read what changed in the configuration
reference and the ADRs (`git log -- docs/ crates/switchman/src/config.rs`
shows it), then:

1. Build the new image under its own tag.
2. Run `--check-config` with the new image and your current config.
3. Fix any key the new build rejects.
4. Recreate the container with the new tag.
5. Watch `/readyz`, the `listening` log line and
   `switchman_proxy_requests{outcome!="committed"}`.

Rolling back is the same with the previous tag. switchman keeps no state on
disk, so there is nothing to migrate in either direction.
