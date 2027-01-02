---
sidebar_position: 6
title: Data and backups
---

# Data and backups

switchman has no database and writes nothing to disk. Back up its
configuration file and the secrets you give it; everything else is rebuilt
from those at startup.

## What to back up

| Item | Where it lives | Back it up? |
|---|---|---|
| The config file | Wherever you mount it, named by `--config` or `SWITCHMAN_CONFIG` | Yes. Keep it in version control |
| `auth.token` | Your secret store, passed as `SWITCHMAN_AUTH__TOKEN` | Yes, in the secret store, not in the repository |
| Backend `api_key` values | The config file's `[[backends]]` tables | Yes, with the same care as the token |
| Other `SWITCHMAN_*` variables | Your Compose file, unit file or manifest | Yes, with that file |
| The image | Rebuilt from a commit of the repository | Record the commit; see [Upgrading](./upgrading.md#pin-by-commit) |

`--check-config` prints `<set>` in place of every secret, so its output is
safe to store or diff, but it cannot restore the secrets themselves.

There is nothing to back up inside the container: the image is `scratch`,
the process runs as an unprivileged user with no writable paths of its own,
and it needs no volume other than the read-only config file.

## What lives only in memory

Three pieces of routing state are held in the process and start empty on
every start:

| State | What it does | After a restart |
|---|---|---|
| Circuit breakers | One per backend. `breaker.failures` failed attempts in a row open it for `breaker.open_seconds`, then one trial attempt is let through | Every breaker is closed, so a backend that was failing gets traffic again until it fails `breaker.failures` times |
| In-flight counts | Requests each backend is serving, used by `least-in-flight` routing and session spill | Zero for every backend |
| Session pins | The backend that last served each (model, session header value), kept for `session.ttl_seconds` after last use, at most `session.max_entries` | Empty: the next request of each session is routed as new and pinned again |

Losing the session pins costs a cache miss, not an error. A pin is a
preference and never a filter ([ADR-0009](/architecture/adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin)),
so a request whose pin is gone goes to whatever the router chooses, and that
backend may need to re-read the prompt it would otherwise have had cached.

None of this state is shared between replicas. Two switchman processes in
front of the same backends each keep their own breakers, counts and pins; a
session that alternates between them is pinned in each separately.

## Logs, metrics and traces

switchman stores none of them. Logs go to stdout for your log collector,
metrics are held in memory until scraped (counters reset on restart, as
Prometheus expects), and spans leave for the collector every 500 ms. Retain
them in the systems that receive them.
