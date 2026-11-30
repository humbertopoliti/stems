# Health checks and the status model

Every stem has a health check (`health:` in `stems.yaml`). The daemon probes
it for as long as the stem runs, and the result is the stem's state:
`starting → healthy` on the first passing probe, `healthy ⇄ unhealthy` after
that. `degraded` (`!`) is derived on top of it for every `status` snapshot.
Requirements: FR-HS-1, FR-HS-2, FR-GR-1, FR-GR-6, FR-ST-3. Code:
`crates/stems-daemon/src/supervisor/probes.rs` (probes, transitions),
`crates/stems-core/src/health.rs` (degraded derivation).

## Probe types

| `type` | Passes when | Parameters |
|---|---|---|
| `tcp` | a TCP connect to `host:port` succeeds within `timeout` | `host` (default `localhost`), `port` (default: the stem's first port) |
| `http` | a `GET url` answers `status` (any 2xx when unset) and, with `body_contains`, a body containing it | `url` (default `http://<host>:<port>/`), `status`, `body_contains`, `headers` (map), `insecure` (accept invalid TLS certificates) |
| `command` | the shell command exits 0 within `timeout`; for docker/compose stems it runs inside the container (`docker exec <id> sh -c '<command>'`, so `pg_isready`/`redis-cli` come from the image) | `command`, `cwd` (process stems: relative to the stem's codebase; default the codebase) |
| `docker` | Docker reports the container `healthy` (its own healthcheck); `starting`/`unhealthy` fail; a container without a healthcheck passes while it runs | the stem's `healthcheck:` override (docker stems) |
| `process` | the process (group leader) or container is alive | — |
| `grpc` | not in this build: a stem with a `grpc` check fails to start with `NOT_IMPLEMENTED` (hint: `type: tcp` on the gRPC port, or a `command` probe running `grpc_health_probe`) | `host`, `port` |

When a stem has no `health:` at all: process stems get `process`, docker
and compose stems `docker`, external stems none. `type` is inferred from
`url` (http), `command` (command) or `port` (tcp) when omitted. `url` and
`port` may reference auto ports (`${stem.api.port}`); they are rendered when
the stem starts.

Common parameters:

| Parameter | Default | Meaning |
|---|---|---|
| `interval` | `2s` | time between probes while the stem is starting, unhealthy, or healthy with a failing probe (test and example workspaces use ≤ 500 ms) |
| `healthy_interval` | `interval` | time between probes while the stem is healthy and its probes pass ([below](#probing-a-healthy-stem-less-often)) |
| `timeout` | `1s` | one probe's bound (connect/request/command; a command is killed) |
| `retries` | `3` | failed probes in a row that make a healthy stem `unhealthy` (0 counts as 1) |
| `start_period` | `0s` | failures in this period after the start do not count |
| `start_timeout` | `60s` | a stem still `starting` after this is `failed` with `START_TIMEOUT` |

Each of these five and `healthy_interval` can be given once for every stem
in a workspace-level `health:` block; a stem's own value wins
([below](#workspace-wide-defaults)).

Probes of one stem never overlap: they run one after the other, the next
one a period after the previous one *started* (at once when a probe took
longer than the period; never less than 50 ms apart). `http` probes use `reqwest`
with rustls (no native TLS) and a fresh connection each time; `command`
probes run through the script runner with tag `health` in the stem's
environment, without `script.*` events or run records.

**Command probe output** goes to the stem's log tagged `health` (`stems
logs <stem> --script health`) only when the probe fails or its outcome
changes (pass → fail or fail → pass), followed by a `[stems] health check
passed|failed (...)` line — a passing check every 2 s does not flood the log.

## Probing a healthy stem less often

A probe every 2 s is what makes `up` fast (a stem is `healthy` within one
`interval` of being ready), but for a service that stays up all day it is
an access-log line or a spawned command every 2 s. `healthy_interval` sets
a second, slower cadence for a stem that is healthy:

```yaml
stems:
  api:
    type: process
    command: npm run dev
    health:
      url: "http://localhost:8080/health"
      interval: 1s            # while starting, unhealthy, or re-checking a failure
      healthy_interval: 30s   # while healthy
```

The time to the next probe is `healthy_interval` only when the stem is
`healthy` *and* the probe that just finished passed; in every other case
(`starting`, `setup`, `seeding`, `unhealthy`, `unknown`, and a healthy stem
whose probe just failed) it is `interval`. So:

* readiness is as fast as before: a starting stem is probed every `interval`
  (the first probe that passes is followed by one more at `interval`, then
  the slow cadence);
* a failure is confirmed quickly: the first failed probe of a healthy stem
  switches to `interval` for the `retries` that follow. A stem that stops
  answering is reported `unhealthy` at most
  `healthy_interval + (retries - 1) × interval` (plus the probes' own
  duration, at most `timeout` each) after it broke: 32 s above with the
  default `retries: 3`, against 6 s at `interval: 2s` alone;
* recovery is quick: an `unhealthy` stem is probed every `interval`.

What it costs is that first term: a healthy stem that breaks is noticed up
to `healthy_interval` later, and so are `restart.on_unhealthy`, the
`degraded` flag of its dependants and `stems status`. A process that
*exits* is still noticed at once (that is not a probe). Unset,
`healthy_interval` is `interval`: one cadence, as before. It may be shorter
than `interval`. `stems health` shows when each probe ran.

For external stems it is the same rule: probed every `interval` while
`unknown` or `unhealthy`, every `healthy_interval` while `healthy`.

### Workspace-wide defaults

A top-level `health:` block sets the cadence and thresholds of every stem's
check at once: `interval`, `healthy_interval`, `timeout`, `retries`,
`start_period` and `start_timeout` (nothing else: what to probe is each
stem's own business).

```yaml
health:
  healthy_interval: 30s     # every stem: one probe every 30 s once healthy
  start_timeout: 2m

stems:
  api:   { type: process, command: npm run dev, health: { url: "http://localhost:8080/health" } }
  db:    { type: docker, image: "postgres:16" }           # no health: of its own, same defaults
  proxy: { type: process, command: ./proxy, health: { port: 8443, healthy_interval: 5s } }   # its own value wins
```

Per field, the first that is set wins: the stem's `health.<field>`, the
workspace's `health.<field>`, the built-in default. It reaches every stem
with a check: those without a `health:` block (the default `process` /
`docker` check of their type) and external stems with one. Like every
workspace-level key it can come from an included or extended file, a
[configuration](config.md#configurations) or `stems.local.yaml` (to quieten
the probes on your machine only: `health: { healthy_interval: 1m }`).
`stems show <stem>` prints the values a stem ends up with.

### Container healthchecks

A `docker` check (the default of docker and compose stems) only asks Docker
for the container's health status: the probe itself, the `HEALTHCHECK` of
the image, runs inside the container on Docker's schedule, whatever
`interval` and `healthy_interval` say. To run *that* less often, set the
docker stem's [`healthcheck.interval`](docker.md#the-container) (a change
of it recreates the container; for a compose stem it is the service's
`healthcheck:` in the compose file). A `command` check of a
container stem is a `docker exec` per probe, and follows `interval` /
`healthy_interval` like any other.

## Transitions

The probe task starts with the process and feeds the stem's actor, which is
the only writer of its state:

| State | Probe results | New state | Event |
|---|---|---|---|
| `starting` | one passes | `healthy` (then `post_start`/`seed`, see [scripts.md](scripts.md)) | `stem.state` |
| `starting` | none passed within `start_timeout` | `failed`, `START_TIMEOUT` (message names the last probe error); the process is stopped | `stem.state` |
| `healthy` | `retries` in a row fail (failures within `start_period` of the start do not count) | `unhealthy`, `reason` = the last probe's detail | `stem.state` + `stem.health` |
| `unhealthy` | one passes | `healthy`, `reason` cleared | `stem.state` + `stem.health` |
| `setup`, `seeding`, `stopping` | any | unchanged (results are recorded) | — |

A process that exits is handled as before ([lifecycle.md](lifecycle.md)):
`starting` → `failed` with `START_FAILED`, later → the restart policy
([restart.md](restart.md)). A stem that stays `unhealthy` is left alone
unless `restart.on_unhealthy: true`, which restarts it after
`restart.unhealthy_grace` (event `stem.restarting {reason: "unhealthy"}`).

`stem.health` is emitted once per health transition, never per probe:
`{kind: "stem.health", stem, from, to, reason, data: {probe, detail,
latency_ms, outcome, consecutive_failures}}`. Probe results themselves are
stored (the last 50 per stem), not streamed: `stems health` shows them.

Edges wait on the real state ([lifecycle.md](lifecycle.md#readiness)):
`condition: started` = the process is alive, `healthy` = the probe passed,
`seeded` = healthy and the seed finished. `up --timeout D` bounds the whole
run (`START_TIMEOUT` for what was not ready by then).

## External stems

An external stem is never started, only monitored. With a health check its
probe drives `unknown ⇄ healthy/unhealthy` from `up` until `down` (which
ends the monitoring: state `stopped`). There is no `START_TIMEOUT`.

| Probe outcome | Examples | Managed stem | External stem |
|---|---|---|---|
| `ok` | connected, HTTP 2xx, exit 0 | pass | → `healthy` |
| `fail` — it ran and failed | connection refused, HTTP 503, exit 1, timeout, body mismatch | failure | `retries` in a row → `unhealthy` |
| `unknown` — it could not run | host name does not resolve, invalid URL, command cannot be spawned | failure | `retries` in a row → `unknown` |

A `condition: healthy` edge to an external stem waits until its probe
passes, bounded by the external's `start_timeout`: past it `up` reports the
external `failed` with `HEALTH_TIMEOUT` (its state stays `unknown`/
`unhealthy`) and its dependants are skipped. An external stem without a
health check stays `unknown` and satisfies every edge immediately.

## Degraded

Degraded (glyph `!`, colour yellow, `summary.degraded`) is derived for every
`status` snapshot and never stored. Only a `healthy` stem can be degraded;
`state` stays `healthy`, `degraded: true`, and `reason` lists the reasons
joined with `; `:

| Reason | When | Deliverable |
|---|---|---|
| `dependency <name> unhealthy` / `dependency <name> failed` | a hard (`soft: false`) dependency is `unhealthy` or `failed` | 21 |
| `flapping` | ≥ 3 health transitions (`stem.health`) in the last 60 s | 21 |
| `restarts (N recently)` | the restart tracker's threshold (`is_restart_degraded`) | 22 |
| a metric threshold, e.g. `memory > 2GB` | a threshold of `limits` is crossed ([metrics.md](metrics.md#thresholds)) | 25 |
| `setup exited 3 (soft_fail)`, `seed timed out (soft_fail)` | a `soft_fail` script failed in the stem's current run (`status.warnings`; cleared by a stop or restart, [scripts.md](scripts.md#partial-installs-soft_fail)) | 41 |

Not degrading: a dependency that is `unknown` (an external stem stems cannot
reach — it cannot tell the service is down), or `stopped`/`starting`/
`seeding` (deliberate or transient). A plain healthy stem has an empty
`reason`.

## Glyphs

| Glyph (ASCII) | Colour | States |
|---|---|---|
| `✓` (`OK`) | green | `healthy` |
| `!` (`WARN`) | yellow | `healthy` and degraded |
| `✗` (`FAIL`) | red | `failed`, `unhealthy` |
| `·` (`-`) | grey | `stopped` |
| `?` (`?`) | magenta | `unknown` |
| `↻` (`..`) | cyan | `setup`, `starting`, `seeding`, `stopping` |
| `-` (`OFF`) | grey | `disabled` (`enabled` is false; never probed, `summary.disabled`; [config.md](config.md#enabled)) |

The legend (`stems graph`, the TUI) lists the first six: a disabled stem
is not a running state.

## Status fields

`status` (`StemStatus`, see [protocol.md](protocol.md)) adds:

* `degraded: bool` and `reason` as above;
* `warnings: [{script, exit, signal, timed_out, tail, at}]` — the failed
  `soft_fail` scripts behind a `(soft_fail)` reason (omitted when empty);
* `health: {type, last: {ts, ok, outcome, latency_ms, detail},
  consecutive_failures, transitions_60s, container?}` — `null` when the stem
  has no health check; `container` is Docker's own health status for
  container stems.

## `stems health [stem] [--last N] [--json]`

The last probe results per stem (the daemon keeps 50), oldest first: without
a stem each stem's latest result, with one its last 10 (`--last` changes
both). Human output has one row per probe:

```
STEM      TYPE  OK   LATENCY  DETAIL               TS
echo-svc  http  yes  2ms      HTTP 200             12:00:01.200
echo-svc  http  no   3ms      HTTP 503 (want 2xx)  12:00:01.400
```

`OK` is `yes`, `no` or `?` (the probe could not run). JSON: `data =
{stems: [{name, type, state, consecutive_failures, transitions_60s,
results: [{ts, ok, outcome, latency_ms, detail}]}]}` (RPC `health {stems?,
last?}`).

## Overhead

Twenty process stems probed over tcp every 200 ms keep the daemon under 10 %
of one CPU (measured ~3 %; `tests/features/health/overhead.feature`, `@slow`); at the
default 2 s interval the probe overhead is well under 1 %, and less again
with a `healthy_interval`.

See also: [Lifecycle](lifecycle.md) · [Restart policies](restart.md) · [Watchdogs](watchdogs.md) · [What stems can do](features.md)
