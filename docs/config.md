# Config: profiles, local edits, include / extends

Deliverable 26 (part A). The file format itself is described in
`crates/stems-config/README.md` (merge rules, substitution, defaults) and
`schema/stems.schema.json`. This page covers what 26 adds: stem selection
and profiles (FR-WS-8), `stems config get|set|unset` (FR-CL-5), the
include / extends error cases (FR-WS-9), and stem outputs (FR-ST-6, part B,
[below](#outputs-fr-st-6)).
[Variants](#variants-fr-st-8) (FR-ST-8, `stems switch`) came later: one
stem, several forms, e.g. a local process or a docker container; and
[configurations](#configurations) (`stems configuration`): named,
selectable bundles of such choices. Port declarations and the variables
that address them are in [ports.md](ports.md).

## Profiles (FR-WS-8)

```yaml
profiles:
  default: [postgres, redis, shop-api, shop-worker, shop-web]
  backend: [postgres, redis, shop-api, shop-worker]
  web-only: [shop-web]
  everything: default        # an alias of another profile
default_profile: backend     # committed default
strict_profiles: false       # true: refuse profiles that miss a hard dependency
```

and, in `stems.local.yaml` only for your machine:

```yaml
profile: web-only            # wins over default_profile
stems:
  shop-worker:
    enabled: false           # removed from every profile; `status` shows it as disabled
```

### `enabled`

`enabled` is a bool or a **string rendered by substitution**, so a stem can
be switched on from the environment:

```yaml
stems:
  search:
    enabled: "${env.WITH_SEARCH}"   # on with WITH_SEARCH=1, off when unset
  api:
    depends_on:
      - search                       # api starts without search while it is disabled
      - { stem: search, if_disabled: skip }    # ... or: skip api too
```

* Truthy: `true|1|yes|on`; falsy: `false|0|no|off|""` (case-insensitive).
  Anything else is `SCHEMA_INVALID` at `stems.<n>.enabled`.
* For `enabled` only, an unset `${env.X}` is empty, so **false** (never
  `UNRESOLVED_VARIABLE`); `stems validate` adds the info note
  `ENABLED_VAR_UNSET` ("search disabled: WITH_SEARCH is unset"). Like every
  `${env.X}`, it is read when the daemon (re)loads the config, from the
  environment of the `stems` command that made it reload over the daemon's
  own (see [`${env.X}`](#envx-whose-environment) below). So "unset ⇒
  false" holds only while the daemon has never seen the variable: once the
  daemon itself was started with `WITH_SEARCH=1`, a later shell without it
  does not turn the stem off. Set it to `0` (or empty) to disable it.
* A disabled stem never starts. `stems status` lists it **last** with state
  and glyph `disabled` (`-`; ASCII `OFF`), `enabled: false` and a `reason`
  (`enabled: false in stems.local.yaml`, `enabled: ${env.WITH_SEARCH} →
  false`); `summary.disabled` counts them and `status --enabled` hides
  them. `up`'s result lists the disabled stems it left out in
  `data.disabled` (omitted when empty).
* **Dependants start without it.** A disabled dependency never blocks a
  start: a hard edge to one is dropped (`if_disabled: start`, the
  default), so the dependant does not wait for it and nothing cascades
  from it. `STEMS_<DEP>_PORT`, the dependency's named-port variables and
  `STEMS_<DEP>_CODEBASE` are not set. A `${stem.<dep>.port}` (or
  `.ports.<p>`) reference still resolves to the configured value, but
  nothing listens there while the stem is disabled. `status` shows the disabled stem as `disabled` and the
  dependant as whatever it is (`healthy`, …). Disabling the stems that
  cannot work without it is up to you: `stems validate` warns
  `DEPENDENCY_DISABLED` ("api depends on search, which is disabled; api
  starts without it", `details {stem, dependency, if_disabled}`) for every
  hard edge to a disabled stem.
* `if_disabled: skip` on an edge skips the dependant instead: `up`/`start`
  leave it out, in `skipped` with `skipped_reasons.<stem> ==
  "dependency_disabled:<dep>"`, and so are its own hard dependants (same
  reason, naming the disabled stem). These skips do not make `up` fail
  (`ok` stays true, exit 0): they are the configuration's intent.
  Afterwards `status` shows such a stem `stopped` with `reason: "skipped:
  dependency <dep> is disabled"`. A soft edge never blocks either way.
* A config reload that flips the outcome is an `added`/`removed` stem (see
  *Config reload*).

### Selection rules (`stems_core::selection::Selection::resolve`)

`up`, `start`, `restart`, `down <names>` and `status <names>` all compute
their stem set the same way:

1. **Stem names win.** `stems up shop-web` starts `shop-web` (and its hard
   dependencies); no profile applies. `--profile` together with names is a
   `USAGE` error; `STEMS_PROFILE` is simply ignored when names are given.
2. Otherwise (`up` only) the profile is the first of: `--profile <p>`,
   the `STEMS_PROFILE` environment variable of the client, the local
   override `profile:`, `default_profile:`, a profile literally named
   `default`. If none applies, every enabled stem is selected.
3. A profile is a list of stems or an **alias** (`everything: default`),
   followed for at most 8 hops. An alias loop or an alias to an undefined
   profile is `UNKNOWN_PROFILE` (also reported by `stems validate`, as are
   a `default_profile:` / `profile:` naming an undefined profile).
4. Disabled members (`enabled: false`) are dropped from the profile
   silently (`stems profiles` lists them under `disabled`). Listing a stem
   that does not exist is `UNKNOWN_STEM` (validation).
5. The **closure** adds hard `depends_on` targets transitively. Soft edges
   never pull a stem in. A disabled target is never pulled in: the
   dependant starts without it (a `DEPENDENCY_DISABLED` validation
   warning), or is skipped (`dependency_disabled:<dep>`) when the edge says
   `if_disabled: skip` (see *`enabled`*).
6. The stems the closure added to a profile's own list are `expanded`: `up`
   emits `profile.expanded {profile, added, requested}` before `up.started`
   (whose data now carries `profile`) so the addition is visible.
   `--no-deps` (`start`, `restart`) disables the closure.
7. With `strict_profiles: true` (usually set in `stems.local.yaml`), a
   profile whose closure would add anything is refused with
   `PROFILE_MISSING_DEPENDENCY` (exit 2); `details.missing` lists the
   stems, `details.dependencies` which listed stems need each one.

Unknown profile: `UNKNOWN_PROFILE` (exit 2) with a "did you mean" hint and
`details.known`.

The CLI resolves `--profile` / `STEMS_PROFILE` into `UpParams.profile`
(the daemon does not read `STEMS_*` of the client's environment, which it
receives only as the base layer of what the request starts); `None` makes
the daemon apply rules 2–7 with the workspace default.

### `stems profiles [--json]`

Reads the config locally (no daemon). `data`:

```json
{
  "default": "web",
  "env_profile": null,
  "profiles": [
    { "name": "web", "alias_of": null, "stems": ["web"],
      "closure": ["db", "api", "web"], "expanded": ["db", "api"],
      "disabled": [], "default": true, "default_source": "default_profile" },
    { "name": "all", "alias_of": "everything", "stems": ["db", "api", "web", "tool"],
      "closure": ["db", "api", "web", "tool"], "expanded": [], "disabled": [],
      "default": false }
  ]
}
```

`closure` and `expanded` are in declaration order; `default_source` is
`profile` (local override), `default_profile` or `named` (a profile called
`default`); a profile that cannot be resolved (strict mode, bad alias) has an
`error` object instead of failing the command. `env_profile` echoes
`STEMS_PROFILE` when set.

## `stems config get|set|unset` (FR-CL-5)

Paths are dotted with `[n]` indices: `stems.shop-api.env.PORT`,
`stems.shop-api.ports[0].port`, `profile`, `strict_profiles`.

- **`config get <path>`** prints the *resolved* value (the model
  `stems show --json` prints: defaults applied, variables substituted) and
  its source: `data: {path, value, source, file}` with `source` one of
  `stems.yaml`, `stems.local.yaml`, `include:<file relative to the
  workspace>` (an included or `extends` file) or `default` (written in no
  file: a default or a derived value, e.g. a stem's env inherited from the
  workspace `env:`). A path with no value is `USAGE` (exit 2) with the keys
  available at its parent in the hint.
- **`config set <path> <value>`** writes `value` into `stems.local.yaml`
  (created if missing). The value is YAML: a scalar (`false`, `18080`,
  `"0"`, `abc`) or a flow collection (`[a, b]`, `{ stem: db, soft: true }`).
  Before keeping the change the workspace is re-loaded and validated
  (`requires:` and overlay checks skipped); if the edit introduces an error
  that was not already there, the file is restored byte for byte and the
  errors are returned (exit 2). `data: {path, value, file, changed, diff}`
  where `diff` holds `-old` / `+new` lines.
- **`config unset <path>`** removes the key (and parents left empty: an
  empty `stems.web:` would *clear* the stem when merged), validated the same
  way.
- **`config diff`** / **`config apply`** show and apply what a running
  daemon would change: see [Reload on change](#reload-on-change-fr-wd-3).

A running daemon notices the edit within about a second (its config
watcher) and waits for `stems config apply` before restarting anything.

### How the file is edited (DECISIONS.md: targeted line-level editing)

`stems_config::edit` works on the text, not on a YAML model:

- an existing `key: value` line gets the new value in place; its
  indentation and trailing comment (`port: 1  # why`) are kept;
- a key whose value is a nested block gets the new value on its line and the
  nested lines are removed;
- missing keys are appended at the end of their parent block, one
  indentation step per level (the file's own step, else 2 spaces);
- every other line (comments, blank lines, other keys) is untouched.

When a path goes through a value that is not a block mapping (a flow
mapping `{a: 1}`, a list, an index such as `ports[0]`), that one value is
edited as data and rewritten in flow style on its key line (comments inside
it are lost). A list the local file does not have yet is copied from the
committed config first, so `config set stems.api.ports[0].port 18091`
produces `ports: [{ name: http, port: 18091 }]` in `stems.local.yaml`
(lists replace, they never merge; an entry keeps the `container_port` of
the replaced entry with the same `name`, see [Variants](#variants-fr-st-8)).

## Reload on change (FR-WD-3)

The daemon watches the integration repo's config files: `stems.yaml`,
`stems.local.yaml` (also before it exists) and every `include:` / `extends:`
file (the loaded config's `sources`). A change is picked up after 300 ms
without further writes, loaded and validated (`requires:` tools are not
probed here; overlay conflicts are decided at start as always), and
compared with the **applied** config. Nothing is applied yet.

- **Invalid** (a cycle, a schema error, an unknown dependency, ...): event
  `config.invalid {errors, codes}`; the applied config stays in force
  (`status`, restarts and watchdogs are unaffected); `config diff` reports
  `pending: false` and the errors in `last_error`. Fixing the file emits
  `config.changed` again (with an empty plan when the fix restores the
  applied config).
- **Valid and different**: event `config.changed {plan, sources,
  auto_apply}` with the **reload plan**; the change is *pending* until
  `stems config apply` (or `config.reload.auto_apply`).
- **Valid and equal** (a comment, a reordering): nothing.

### The plan

`ReloadPlan { stems: [{name, action, changes, fields, hot, running}],
workspace: [...], catalog_changed }` lists every stem of the old and the new
config (declaration order, removed stems last). Each stem's resolved config
is serialised to JSON and compared field by field; `changes` has one action
per changed field group, `action` is the strongest, `hot` is true when none
of them restarts the stem, `running` says whether the stem runs now. A
running stem is compared with the config it *runs with* (so a stem left
out of a partial apply stays pending until it restarts).

| Changed field(s) | Action | Hot | What `apply` does |
|---|---|---|---|
| `env` (incl. local env, workspace `env`/`vars` folded in), `env_files`, `ports`, `command`, `cwd`, `shell`, `stdin`, `codebase`, `overlays`, `type`, docker/compose fields (`image`, `pull`, `build`, `volumes`, `entrypoint`, `network`, `labels`, `healthcheck`, ...), `scripts.start`, any other field | `restart_required` (`fields` names them) | no | restart in dependency order with the new config |
| a `${stem.x.port}` target's `ports` (`port: auto` references) | `restart_required` (`stem.x.ports`) | no | restart |
| `outputs` | `outputs_changed` | no | restart (outputs are evaluated at start) |
| new stem, or `enabled: true` again | `added` | no | start it if the last `up` covers it (every stem, or its profile/stems); otherwise just register it |
| stem gone, or `enabled: false` | `removed` | no | stop it, clean its overlays, drop its state entry; a gone stem leaves `status`, a disabled one is listed as `disabled` |
| `health` (incl. `healthy_interval`, and the workspace `health:` defaults folded in) | `health_changed` | yes | restart the prober (a stem still `starting` keeps its readiness probe until its next start; an external stem is re-monitored) |
| `watch` | `watch_changed` | yes | reconfigure the watchdog in place (`watch.reconfigured {rules}`) |
| `scripts` (not `start`) | `scripts_changed` | yes | swap the definitions (the next run uses them) |
| `limits` | `limits_changed` | yes | thresholds apply from the next sample |
| `restart` | `restart_policy_changed` | yes | the next crash uses the new policy (the restart window starts over) |
| `description`, `tags`, `depends_on`, `stop_grace` | `metadata_changed` | yes | swap in place |
| nothing | `unchanged` | yes | nothing |

`workspace` lists workspace-level changes, always applied in place:
`profiles_changed` (`profiles`, `default_profile`, `profile`,
`strict_profiles`), `agent_changed`, `logs_changed` (retention applies at
once), `metrics_changed`, `scripts_changed` (workspace scripts),
`requires_changed`, `config_changed`, ... `catalog_changed` is true when the
custom scripts (the MCP tools, `stems scripts`) change; once applied the
daemon emits `tools.changed {added, removed, changed}` and `stems mcp`
sends `notifications/tools/list_changed`.

### `stems config diff [--json]`

Reads the config on disk *now* and prints the plan from the applied config
(`data = {plan, pending, loaded_at, detected_at, sources, last_error}`).
Human: a `STEM ACTION FIELDS HOT` table of the affected stems, then the
workspace changes. Needs a running daemon (exit 4 otherwise).

### `stems config apply [stems…] [--yes] [--json]`

Asks for confirmation on a terminal; without a terminal (or with `--json`)
it needs `--yes` (`DESTRUCTIVE_NOT_CONFIRMED`, exit 2). The config on disk is
loaded and validated again (with `requires:`), then per stem,
transactionally:

1. stems that restart or were removed are stopped, in reverse dependency
   order (`stem.state` reason `config reload`);
2. removed stems are forgotten (overlays cleaned, state entry dropped);
3. the new config becomes the applied one; hot changes are applied in
   place; every running stem that is up to date is rebased onto it;
4. restarted and added stems start in dependency order (a stem waits for
   its restarted dependencies' edge condition).

Stems whose config did not change keep running, *dependants included*: an
edge condition only gates a start. A failure (a port now in use, a start
that fails) is reported in `failed`, the other stems proceed, and the
command exits 3. `data = {applied: [{stem, action, result}], failed:
[{stem, action, error}], skipped: [{stem, action, reason}], workspace,
pending, ok}` with `result` one of `restarted`, `started`, `registered`,
`stopped`, `removed`, `reconfigured`, `swapped` (a stopped stem: its next
start uses the new config). Event `config.applied`.

With stem names only their changes are applied (plus the removal of any
running stem that left the config: it cannot keep running unlisted); the
new config still becomes the applied one, so the stems left out keep
running their old config and stay pending.

### `config.reload.auto_apply`

```yaml
config:
  reload:
    auto_apply: true   # false (default) | true | all
```

- `false`: every change waits for `stems config apply`.
- `true`: the daemon applies what restarts nothing on its own: hot changes
  of running stems and any change of a stopped stem (`config.applied
  {auto: true}`); restarts stay pending for `stems config apply`. When a
  *running* stem was removed, nothing is applied automatically.
- `all`: the daemon applies everything, restarts included.

The setting of the *new* config counts (turning it on applies that edit).

### Workspace-level settings that reload

`logs`, `metrics`, `agent`, `requires`, workspace `scripts`, `config`,
`notifications` and `daemon` are hot, workspace-level changes (`<key>_changed` in the
plan, never a restart). Desktop notifications
([notifications.md](notifications.md)) read the applied config at every
notification, so `notifications.enabled`, `debounce`, `cooldown` and
`command` take effect as soon as the change is applied.

The workspace `health:` block (defaults for every stem's check,
[health.md](health.md#workspace-wide-defaults)) is not one of them: it is
folded into each stem's resolved `health`, so a change to it is a
`health_changed` of every stem whose check it changes (hot: the prober
restarts with the new cadence), and nothing in `workspace`.

### Interplay with `up`, `start`, `restart`, `run`

These always use the latest **applied** config. Before they run, the daemon
compares the config on disk with it: a difference that restarts no running
stem (a stopped stem's env, a new stem, a hot change) is applied in place
first (`config.applied {implicit: true}`), so editing and then running `up`
works as before; a difference that would restart a running stem stays
pending: the command runs with the applied config and emits
`config.pending {stems}` (run `stems config apply`). A restart policy (22)
respawns a crashed stem with the config it runs with, which `config apply`
rebases onto the latest applied config: *policy restarts use the latest
applied config*.

`stems restart <stems>` is the exception for its own stems: a difference
that would restart only (some of) them is applied first, since they
restart anyway (`config.applied {implicit: true}`, `result: restarted`);
a difference that would also restart another running stem stays pending as
above.

#### `${env.X}`: whose environment

`${env.X}` is substituted when the config is loaded. `up`, `start`,
`restart`, `run` and `build` send the environment of the `stems` command
(and the TUI its own), so the daemon reloads the config with *that*
environment over its own: `TOKEN=new stems restart api` restarts `api`
with `${env.TOKEN}` = `new` even though the daemon was started with
`TOKEN=old`. A variable the command does not set falls back to the
daemon's environment (from when it started). The latest command's
environment stays in use for later loads (the file watcher, `config
diff`/`apply`, MCP requests, which send none), so a running stem is not
reported as changed merely because the next command comes from another
shell — only when its `${env.X}` values really differ.

What this means in practice:

* The daemon's environment is **overlaid by the most recent request's**
  environment; each request loads with its own (the overlay and the load
  happen together, so concurrent commands do not mix environments).
* A later shell cannot **unset** a variable the daemon itself has (it was
  started with it): leaving it out falls back to the daemon's value. Set it
  to `0` or empty instead.
* Two shells with different values for the same variable make `config
  diff` (and the watcher's pending changes) flap between them, one command
  at a time. Values that belong to the machine rather than to one command
  go in `stems.local.yaml` or an env file (`env_files`), not the shell.

## Codebase paths in one place

Where each developer keeps the sibling repositories differs; declare the
root once as a variable and override only that in `stems.local.yaml`
(`vars` is deep-merged like everything else):

```yaml
# stems.yaml
vars: { root: ../repos }
stems:
  api: { codebase: "${var.root}/api", ... }
  web: { codebase: "${var.root}/web", ... }
```

```yaml
# stems.local.yaml (not committed)
vars: { root: /Users/me/src/acme }
```

Scripts get the resolved paths without reading `stems show --json`:
`STEMS_CODEBASE` for the stem's own and `STEMS_<DEP>_CODEBASE` for each
dependency with a codebase ([scripts.md](scripts.md#environment-fr-sc-3)).
Git codebases have a managed location instead; see
[repos.md](repos.md#codebase-paths-in-one-place).

## include / extends (FR-WS-9)

Merge order and rules are in `crates/stems-config/README.md`. Paths in
`include:` / `extends:` are relative to the file that names them, at every
level (`teams/payments.yaml` including `../shared/extra.yaml` resolves from
`teams/`). Precedence, lowest first: `extends` base, `include`s in list
order, the including file, `stems.local.yaml`.

| Case | Result |
|---|---|
| a target is missing / unreadable | `INCLUDE_NOT_FOUND` / `CONFIG_READ_FAILED` |
| files include each other in a loop | `INCLUDE_CYCLE` (the chain in the message) |
| `extends` chain deeper than 5 files | `INCLUDE_CYCLE` with `details.max_depth: 5` and a hint to flatten it |
| the same stem defined by two included files, or by an included file and the file including it | `DUPLICATE_STEM` at `stems.<name>`, `details: {stem, files: [first, second]}` |
| a stem of an `extends` base redefined by the child | allowed: merged (bases exist to be overridden) |
| a stem redefined in `stems.local.yaml` | allowed: merged (the local overlay) |
| the same file included twice | allowed (not a duplicate) |

## Environment (FR-ST-4)

A stem's environment is built in layers; **later wins**:

| # | layer | notes |
|---|---|---|
| 1 | the environment of the `stems` command (else the daemon's), minus `STEMS_*` | see [lifecycle.md](lifecycle.md#a-stems-environment-fr-st-4) |
| 2 | `PORT` = the stem's first host port | when it declares ports |
| 3 | workspace `env:`, then the stem's `env:` | |
| 4 | `env_files`, in list order | **an env file beats `env:`**, unless the entry has `override: false` (or the workspace sets `env_files_override: false`): then keys `env:` sets keep their `env:` value |
| 5 | `stems.local.yaml` `env:` (workspace-level and the stem's) | your machine's overrides beat every file |
| 6 | `stems up --pass-env VAR,…` | |
| 7 | `STEMS_STEM`, `STEMS_WORKSPACE`, `STEMS_CODEBASE`, `STEMS_RUN_ID`, `STEMS_<DEP>_PORT`, … | always set by stems |

`stems status -v` shows layers 2–7 for each running stem.

Env files are read again every time the environment is computed: every
start and `restart`, `stems env`, `stems exec`/`shell`, `stems compose` and
the `stem_env` RPC. Nothing is cached, so a key removed from a file is gone
from all of them at once. A **running** stem keeps the environment it was
started with until it is restarted: when that differs from what the config
and files yield now, `stems env` (which prints the config's values) warns
`ENV_STALE` naming the keys (`data.warnings[]`), and `stems status` adds
`env_stale: [KEY…]` to the stem's row and a `warning <stem>: ENV_STALE: …`
line. `stems restart <stem>` applies the change.

### Secrets

Env values whose **name** is secret are shown as `<redacted>` by `stems show`
(human and `--json`), `stems env`, `stems status -v`, the MCP server and the
`stems logs --export` bundle, and each secret **value** of at least 6
characters is replaced by `<redacted:KEY>` in the stem's log lines before
they are stored ([logs.md](logs.md#secret-redaction)). A name is secret by
the built-in patterns (case-insensitive globs, `-` read as `_`: `*TOKEN*`,
`*SECRET*`, `*PASSWORD*`, `*PASSWD*`, `*CREDENTIAL*`, `*_KEY`, `*_KEY_*`,
`*APIKEY*`), or by a `secrets:` list (workspace or stem; entries are globs;
`!NAME` is an exception that is never redacted; the stem's list is
consulted first, then the workspace's, then the patterns). `redaction:
{patterns: [glob…], builtin: true|false}` adds patterns or turns the
built-in ones off. `stems show --reveal` and `stems env --reveal` show the
values in human output on a terminal (`--reveal` with `--json` is a
`USAGE` error for `show`).

```yaml
secrets: [SENTRY_DSN, "!PUBLIC_KEY"]   # workspace-wide
redaction: { patterns: ["*_DSN"] }     # builtin: true by default
stems:
  api:
    secrets: [PLAIN]                    # only api's PLAIN
```

### `env_files`

```yaml
stems:
  api:
    env: { API_URL: http://localhost:8080 }
    env_files:
      - env/api.env                                    # must exist
      - { path: env/api.local.env, required: false }   # skipped when absent
```

Paths are relative to the integration repo. An entry is a path (the file
must exist) or `{path, required, override}`; `required: false` makes an
absent file a no-op (like compose's `env_file: {path, required: false}`). A
file that exists but cannot be read (permissions, a directory) is always an
error. `stems show` prints an entry with the defaults as its plain path and
any other in the object form.

#### `override`: who wins between `env:` and a file

By default (`override: true`) an env file beats `env:`. With
`override: false` the keys `env:` sets (workspace `env` included) keep their
`env:` value and the file only adds the keys `env:` does not set. This lets
you declare a value once in `stems.yaml` even when a shared `.env` also
sets it:

```yaml
env_files_override: false         # workspace default for every entry (default true)
stems:
  web:
    ports: [{ name: http, port: auto }]
    env: { PORT: "${stem.self.ports.http}" }
    env_files:
      - { path: .env, override: false }   # .env's PORT is ignored, the rest is used
      - { path: .env.ci, override: true } # an entry's own `override` beats the default
```

`override: false` only protects keys of `env:`: between two files the later
one still wins, and `stems.local.yaml` and `--pass-env` still beat both.

| case | `validate` | `doctor` (`env.<stem>`) | start |
|---|---|---|---|
| required file missing | `ENV_FILE_NOT_FOUND` (exit 2), path `stems.<stem>.env_files[i]`, `details {stem, file}` | `fail` | `ENV_FILE_NOT_FOUND`, the stem does not start |
| `required: false` file missing | ok | `ok` (`env/api.local.env optional, absent`) | skipped |
| file unreadable | `CONFIG_READ_FAILED` | `fail` | `CONFIG_READ_FAILED` |
| a file sets a key that `env:` (or an earlier file) sets to a **different** value | warning `ENV_SHADOWED` (exit 0) | `warn` | the file's value is used (`env:`'s with `override: false`); when the file wins, warning `ENV_SHADOWED` on the `up`/`start`/`restart` result and in the daemon log (an `override: false` entry is your choice: `validate` and `doctor` report it, a start does not) |

Dotenv grammar: one `KEY=value` per line; blank lines and lines starting
with `#` are ignored; an optional `export ` prefix; key and value are
trimmed; one pair of matching `'…'` or `"…"` around the value is removed.
There are no escapes, no `${VAR}` interpolation and no multi-line values; a
`#` after a value is part of the value.

### The shadow warning

`ENV_SHADOWED` is a warning of `stems validate` (`data.warnings[]`), of
`stems doctor` (`env.<stem>` → `warn`) and of every start: `stems up`,
`stems start` and `stems restart` list it with the result's warnings
(`data.warnings[]`, a `warning <stem>: …` line), once per started stem, and
the daemon logs it once. It is never an error. The message says which side
won:

```text
warning: ENV_SHADOWED: `API_URL` of `api` from env/api.env shadows env: API_URL (`stems.api.env`)
warning: ENV_SHADOWED: env: PORT of `web` keeps its value; .env's PORT is ignored (override: false)
```

`details {stem, key, file, shadows, winner}`: `shadows` is `"env"` (the
`env:` layer, workspace `env` included) or the earlier env file; `winner`
is `"file"` or `"env"` (`override: false`). An equal value is not reported,
nor is a key that `stems.local.yaml` sets (the local value wins over both).
The fix: keep the value in one place, set `override: false` when `env:`
should win, or move a per-machine value into `stems.local.yaml`.

### Compose stems

For a `type: compose` stem the environment above is compose's
**interpolation input** (`${VAR}` in the compose file), not the
container's environment: a variable reaches the container only when the
compose file names it, unless the stem sets `inject_env: true`. See
[compose.md](compose.md#env-overrides-and-precedence).

## Outputs (FR-ST-6)

A stem can publish values for its dependants:

```yaml
stems:
  api:
    type: process
    ports: [8080]
    outputs:
      API_URL: "http://localhost:${stem.self.port}"          # a template
      TOKEN: { command: "cat $STEMS_STATE_DIR/token", secret: true }
  web:
    type: process
    depends_on: [api]                  # condition: healthy (the default)
    env:
      API_URL: "${stem.api.outputs.API_URL}"
```

Output names are identifiers (`[A-Za-z_][A-Za-z0-9_]*`; anything else is
`SCHEMA_INVALID` at `stems.<stem>.outputs.<name>`). A value is either

* a **template string** (numbers and booleans are taken as text), rendered
  with the stem's own context: `vars`, `${env.X}`, fixed ports and
  `${workspace.root}` are substituted when the config is loaded; `auto`
  ports (`${stem.self.port}`) and outputs of other running stems are filled
  in when it is evaluated; or
* **`{command, secret}`**: a shell command (the stem's `shell`, default
  `/bin/sh`) run in the stem's environment and working directory (its
  codebase, else `$STEMS_STATE_DIR`), bounded by 30 s. Its trimmed stdout
  (the last 20 lines) is the value. It runs through the script runner as a
  script named `outputs` (log tag `outputs`, events `script.started` /
  `script.finished` with `data.output: <NAME>`), except when
  `secret: true`: then it runs quietly — no log lines, no `script.*`
  events, no output tail in errors.

### When they are evaluated

Once per start, when the health check first passes and **before** the stem
enters `healthy`: `starting → [outputs] → healthy → [post_start, seed]`. So
`condition: healthy` (and `seeded`) edges are only satisfied once the
outputs exist, and a dependant renders its env, scripts and overlays at
*its* start with the values in place. The event `stem.outputs {names,
secret}` is emitted (names only, never values). A command that fails (non-zero
exit, timeout) stops the process and fails the stem: `SCRIPT_FAILED` with
`details.output: <NAME>` (and `details.script: "outputs"`).

Values live in the daemon's memory only (never in `state.json` or logs).
They are dropped when the stem stops, exits or fails, and re-evaluated on
every start (`restart` included). A dependant keeps the values it was
started with until it is restarted itself. After a daemon restart, adopted
stems re-evaluate their outputs in the background (a failure is only
logged). External stems evaluate theirs when monitoring starts.

### Consuming them

| Where | How |
|---|---|
| env values (config env, `env_files`, `stems.local.yaml`, `--pass-env`) | `${stem.<name>.outputs.<X>}` |
| inline stem scripts (`command:` text) | `${stem.<name>.outputs.<X>}` (rendered before the script runs) |
| overlay templates | `${stem.<name>.outputs.<X>}` |
| env of every direct dependant | `STEMS_<NAME>_OUTPUT_<X>` (`shop-api`, `TOKEN` → `STEMS_SHOP_API_OUTPUT_TOKEN`) |

A reference without a value when the dependant starts — the dependency
does not declare it, is not running, or is only a `condition: started` /
soft dependency that has not become healthy yet — is `UNRESOLVED_VARIABLE`
(`details: {stem, reference, key}`) with the hint "outputs are available
only from dependencies with condition: healthy"; the dependant fails
without being spawned. `build`, `reset` and custom scripts keep such a
reference literally instead.

### Showing them

* `stems outputs [stem] [--json] [--reveal]` (RPC `outputs {stems?,
  reveal?}` → `{stems: [{name, outputs: [{name, value, secret}]}]}`): every
  stem that declares outputs (or the named one); `value` is `null` until the
  stem is healthy, `"<redacted>"` for a secret. `--reveal` shows secret
  values **only** in human output on a terminal; the JSON envelope never
  contains them.
* `stems status --json`: `stems[].outputs` (`{NAME: value}`, secrets
  `"<redacted>"`; omitted when empty). With `--verbose`, a dependant's `env`
  shows `STEMS_<DEP>_OUTPUT_<X>` of a secret output — and any variable whose
  value contains a secret — as `"<redacted>"`.
* `stems show --json` prints the declarations as written (`{command,
  secret: true}`); there is no value at config time, so nothing leaks.

## Variants (FR-ST-8)

A stem can have alternative forms — "run shop-api as a local process, or
as a docker container built from its codebase" — without duplicating it.
`variants:` holds partial stem definitions; `variant:` picks one.

```yaml
stems:
  api:
    type: process
    codebase: ../repos/api
    command: python3 app.py
    ports: [{ name: http, port: 18080 }]
    health: { type: http, url: "http://127.0.0.1:${stem.api.port}/healthz" }
    variants:
      docker:
        type: docker
        build: { context: "${codebase}" }
        ports: [{ name: http, port: 18080, container_port: 8080 }]
      slow:
        env: { SHOP_SLEEP_START: "1" }
```

### Resolution

Order, lowest first: the stem as defined by `stems.yaml` (with its
`include`s / `extends`) → the **active variant** → `stems.local.yaml`. So a
local override still wins over a variant.

* A variant is merged over the base with the usual [merge
  rules](../crates/stems-config/README.md#merge-rules): maps recursively
  (`env` keys add up), lists replace (`ports`, `depends_on`, …), `scripts`
  per key, a `health` with a different `type` replaces the base's.
* One exception to "lists replace": when a later layer (a variant or
  `stems.local.yaml`) replaces a stem's `ports`, an entry whose `name`
  matches a replaced entry keeps that entry's `container_port` unless it
  sets its own. So a developer (or the e2e harness) remapping only the host
  port in `stems.local.yaml` — `ports: [{ name: http, port: 28080 }]` —
  keeps the docker variant's `container_port: 8080`. A renamed port, an
  unnamed one and the shorthand forms (`5432`, `"15432:5432"`) inherit
  nothing.
* A variant that sets a **different `type`** first drops every
  type-specific field of the base — `cwd`, `command`, `shell`, `stdin`
  (process), `image`, `pull`, `build`, `volumes`, `entrypoint`, `network`,
  `labels`, `healthcheck` (docker), `file`, `service`, `project_name`, `adopt`,
  `build` (compose; a bool there, see [compose.md](compose.md#build)) — and
  keeps the shared ones: `description`, `codebase`, `env`,
  `env_files`, `ports`, `depends_on`, `health`, `restart`, `watch`,
  `overlays`, `outputs`, `tags`, `limits`, `stop_grace`, `scripts` (custom
  scripts keep working; a docker stem ignores `scripts.start`).
* `${…}` is substituted after the merge: `${codebase}` in a variant is the
  stem's codebase (the base's, unless the variant sets its own), so
  `build: { context: "${codebase}" }` builds the stem's own Dockerfile.
* Variant fields go through the same schema: an unknown or invalid field is
  `SCHEMA_INVALID` at its path, e.g. `stems.api.variants.docker.imag`.
  Variant names `local` and `base` are reserved, and a variant cannot set
  `variant` / `variants` itself (`SCHEMA_INVALID`).

### Dropping what a variant inherits

`null` (`~`) in a later layer — a variant, a configuration,
`stems.local.yaml` — **removes** the key, so the default applies. A docker
variant that should not run the base's host-side `setup`, nor get one of
its variables:

```yaml
    variants:
      docker:
        type: docker
        build: { context: "${codebase}" }
        scripts: { setup: ~ }      # no setup in this variant
        env: { SHOP_PSQL: ~ }      # not set at all (`""` sets it empty)
```

`health: ~` gives the type's default check, `watch: ~` no watchdogs.
`stems.<n>.variant: null` in `stems.local.yaml` still means "the base".

A `null` removes the key from the YAML layers only. `env_files` are read
when the stem starts, *after* those layers merged, and beat `env:`
([precedence](#environment-fr-st-4)): `env: { API_URL: ~ }` in
`stems.local.yaml` drops `API_URL` from `env:`, but an env file that sets
`API_URL` adds it back. To override such a key, remove (or override) the
`env_files` entry, or give the key a value in `stems.local.yaml`'s `env:`
(the local layer beats env files).

To start from scratch instead, `inherit: false` merges the variant over an
**empty** stem: nothing of the base is kept except `enabled` (and the
variant selection), so the variant must be a complete definition, `type`
included (otherwise `SCHEMA_INVALID` at `stems.<n>.type`). `stems.local.yaml`
still applies on top. `inherit` is only valid inside a variant
(`SCHEMA_INVALID` at `stems.<n>.inherit` on a stem).

```yaml
    variants:
      published:
        inherit: false
        type: docker
        image: ghcr.io/acme/api:main
        ports: [{ name: http, port: 18080, container_port: 8080 }]
```

### Where a field comes from: `stems show <stem> --variant <name>`

`stems show <stem> --variant <name> --json` resolves the stem with that
variant active (`local` or `base` for the base definition) without changing
anything — `stems switch` is what changes the selection. A name the stem
does not declare is `UNKNOWN_VARIANT` (exit 2, `details.known`);
`--variant` without a stem is a `USAGE` error.

A stem with variants, or with fields set by a configuration or
`stems.local.yaml`, has `inherited_from` in `stems show --json` (and in the
MCP `stems://<stem>/config` resource): each top-level field, and each key
of `env`, `scripts` and `outputs`, mapped to the last layer that set it —
`base` (`stems.yaml` and its includes/extends), `configuration`, `variant`,
`local` — or `removed` when a `null` removed a value a lower layer set.
Fields dropped by a type change or `inherit: false`, defaults no layer
sets, and a `null` with nothing below it (`health: ~` in `stems.yaml`
alone: the default applies) are not listed.

```console
$ stems show api --variant docker --json | jq .data.inherited_from
{
  "build": "variant",
  "codebase": "base",
  "env.SHOP_CHAOS": "base",
  "health": "base",
  "ports": "local",
  "scripts.setup": "base",
  "type": "variant"
}
```

A configuration value equal to the base's is reported as `base`.

### A published image instead of a local build

A variant can run an image someone else built and pushed (CI, another
team) instead of the stem's own code: set `image:` instead of `build:`.
Any registry works — Docker Hub, GHCR, Google Artifact Registry, ECR, a
self-hosted one — with the credentials your `docker pull` already uses (see
[Registry credentials](docker.md#registry-credentials)).

```yaml
stems:
  api:
    type: process
    command: python3 app.py
    ports: [{ name: http, port: 18080 }]
    variants:
      published:
        type: docker
        image: europe-west2-docker.pkg.dev/acme/images/api:main
        pull: always          # re-pull on every start/restart: picks up a moved tag
        ports: [{ name: http, port: 18080, container_port: 8080 }]
```

`pull:` (docker stems with `image:`) decides when the image is pulled:

| `pull` | When |
|---|---|
| `missing` (default) | only when it is not present locally; a moved tag (`latest`, `main`) is **not** refreshed |
| `always` | on every start and restart; a restart recreates the container when the pulled image differs from the one it runs. A failed pull fails the start (even when an older copy is present locally) |
| `never` | never; a missing image is `IMAGE_PULL_FAILED` |

`pull` together with `build:` is `SCHEMA_INVALID` (a built image is always
built). Tags are exact: there are no wildcards such as `api:1.*`.

To move to a newly published version:

* **A pinned tag** (`api:1.4.2`): change the tag in the variant and apply
  (`stems config apply`, or `config.reload.auto_apply`). The `image`
  change restarts the stem, which pulls the new tag.
* **A moving tag** (`api:main`): `stems pull api --restart` pulls it and
  restarts the stem if the image changed (see [`stems
  pull`](docker.md#stems-pull)); a failed pull leaves the running stem
  alone. With `pull: always`, a plain `stems restart api` also pulls and
  recreates the container only when the image changed, but it has stopped
  the stem first: if the pull fails (offline, expired credentials), the
  stem stays down.

`stems doctor` reports where each registry's credentials come from
(`docker.credentials.<registry>`), e.g. a credential helper that is not
installed.

### Choosing one

`stems.<stem>.variant: <name>` selects a variant. In `stems.yaml` it is the
team's default; in `stems.local.yaml` a developer's choice (it wins). Absent,
`local` or `base` (or `null` in the local file) = the base definition. A
name the stem does not declare is `UNKNOWN_VARIANT` (exit 2, at
`stems.<stem>.variant`, `details: {stem, variant, known}`); `validate`
reports it and the base is used meanwhile.

`stems show <stem> --json` reports `variant` (the active one, `"local"` for
the base) and `variants` (the declared names) next to the resolved form;
`stems status --json` has `variant` per stem. Both keys are omitted for a
stem without variants. The human status table's `TYPE` column shows the
effective type.

### `stems switch <stem> [<variant>|local] [--no-apply] [--json]`

* `stems switch api` lists the choices, `*` marking the active one:
  `data: { stem, variant, variants: [{name, type, active}] }` (`local`
  first).
* `stems switch api docker` writes `stems.api.variant: docker` into
  `stems.local.yaml` with the comment-preserving editor (like `config set`),
  re-validates the workspace and restores the file on error. `stems switch
  api local` removes the key (or writes `variant: local` when `stems.yaml`
  selects a default variant). Then, if the daemon runs and `--no-apply` is
  not given, it applies the change to that stem only (`config apply api
  --yes`): the stem stops in its old form (the process group, or the
  container is removed) and starts in the new one; its dependants keep
  running unless their own config changed. A `type` change is
  `restart_required` with field `type` in the reload plan; the variant name
  itself is metadata.
* `data: { stem, from, to, type, path, file, changed, diff, daemon,
  applied, status }`: `applied` is the `config apply` result and `status`
  the stem's status afterwards (`null` with `--no-apply` or without a
  daemon; `daemon: false` when none runs — the next `up` uses the new
  form). A stem that fails to start in its new form is reported as an error
  (`applied.failed`); `stems switch api local` goes back.

### Example: shop-api in hello-shop

`examples/workspaces/hello-shop` runs `shop-api` as a process. This variant
runs the same codebase as a container built from its Dockerfile (the image
listens on `0.0.0.0:$PORT`; stems publishes host port 18080 → container
port 8080). Inside a container `localhost` is the container itself, so the
database URL goes through `host.docker.internal`; the psql-through-`docker
exec` shortcut (`SHOP_PSQL`) is cleared (there is no docker CLI in the
image: `/products` falls back to its in-memory list), and the overlay
`config/local.ini`, still materialised into the codebase, is mounted into
the container. Under `stems.shop-api`:

```yaml
    # `stems switch shop-api docker` runs the same codebase as a container
    # (built from its Dockerfile); `stems switch shop-api local` goes back.
    variants:
      docker:
        type: docker
        build: { context: "${codebase}" }
        ports: [{ name: http, port: 18080, container_port: 8080 }]
        volumes: ["${codebase}/config:/app/config:ro"]
        env:
          PORT: "8080"
          DATABASE_URL: "postgres://${var.pg_user}:local@host.docker.internal:${stem.postgres.port}/shop"
          SHOP_PSQL: ""
          SHOP_CONFIG: /app/config/local.ini
        health: { start_timeout: 3m }
```

```console
$ stems up --detach
$ stems switch shop-api docker     # stops the process, builds, runs the container
$ stems switch shop-api            # * docker
$ stems switch shop-api local      # back to the process; container removed
```

The first switch builds the image (tag `stems/<ws>/<stem>:<run_id>`, see
[docker.md](docker.md)); `start_timeout: 3m` leaves room for it. Only
shop-api restarts: shop-web and the rest keep their pids. The container is
`hello-shop-shop-api`. A `stems.local.yaml` that moves shop-api's host
port keeps `container_port: 8080` (the merge rule above), and a local `PORT`
equal to the new host port is rewritten to the container port inside the
container, so the image still listens on 8080. Scenarios: `tests/features/variants/` (fixture
`tests/fixtures/workspaces/variants-demo`; the Docker ones are `@docker`,
run by `make e2e-docker`; `hello-shop-switch.feature` runs exactly this
example).

## Configurations

A configuration is a named overlay with the shape of `stems.local.yaml` —
variant choices, disabled stems, `env`, `vars`, `profile`, partial stem
definitions, any workspace-level key — declared in `stems.yaml` so the whole
team can switch between bundles of choices ("everything as containers",
"CI", "the frontend team's setup") with one command, instead of editing
several keys of `stems.local.yaml` by hand.

```yaml
# stems.yaml
default_configuration: local          # optional: used when nobody has chosen
configurations:
  local: {}                           # the base config, by name
  docker:                             # inline overlay
    stems:
      shop-api: { variant: docker }
      shop-web: { enabled: false }
  ci: configurations/ci.yaml          # a file (relative to this stems.yaml)
```

```yaml
# configurations/ci.yaml — the same shape as stems.local.yaml
env: { CI: "1" }
profile: backend
stems:
  shop-api: { variant: docker, env: { LOG_LEVEL: warn } }
```

```yaml
# stems.local.yaml — the developer's choice (wins over default_configuration)
configuration: ci
```

### Selection rules

* `configuration: <name>` selects one. In `stems.local.yaml` it is the
  developer's choice; it is allowed in `stems.yaml` too (then it is the
  team's choice), the local file's value winning. `configuration: none`
  (or `null` in the local file) selects **no** configuration even when a
  default exists; `none` is reserved as a name.
* Else `default_configuration: <name>` (same precedence) selects one.
* Else no configuration: the base config.
* A name that `configurations:` does not declare is `UNKNOWN_CONFIGURATION`
  (exit 2, at the selecting key — `configuration` or `default_configuration`
  — with `details: {configuration, known}`); `validate` reports it and the
  base is used meanwhile. A file that does not exist is
  `CONFIGURATION_NOT_FOUND` (exit 2, at `configurations.<name>`) — only when
  that configuration is selected.

### Merge order

Lowest first: `extends` base → `include`s → `stems.yaml` → **the selected
configuration** → each stem's active [variant](#variants-fr-st-8) →
`stems.local.yaml`. The overlay is merged with the usual [merge
rules](../crates/stems-config/README.md#merge-rules) (maps recursively,
lists replace, scripts per key, the `ports`/`container_port` rule). Because
it is merged *before* variants are applied, a `stems.<n>.variant` it sets
selects that variant (dropping the base's type-specific fields when the type
changes, as usual), and `stems.local.yaml` still wins over everything — a
local `variant: local` beats the configuration's `variant: docker`. `${…}`
is substituted after the merge. A configuration's `env` is ordinary config
env (`Stem::local_env` only records keys set by `stems.local.yaml`).

A file-form configuration is loaded like an include: it appears in
`sources` (so the daemon watches it: editing the selected file is a config
change, see [reload](#reload-on-change-fr-wd-3)), its lines carry error
locations, and it goes through the same schema (an unknown field is
`SCHEMA_INVALID` at its path in that file). It is a single overlay:
`include` / `extends` inside it are `SCHEMA_INVALID`, as is a configuration
that sets `configuration`, `configurations` or `default_configuration`.
Configurations declared in `stems.local.yaml` are allowed (they add to or
replace the committed ones by name).

`stems show --json` reports `configuration` (the active one, omitted when
none), `default_configuration` and `configurations: [{name, source:
"inline"|"file", file?}]` at the workspace level; `stems daemon status
--json` and the `workspace.loaded` event carry `configuration` too, and the
TUI's status bar shows `config <name>`.

### `stems configuration [list] [--json]`

Reads the config locally (no daemon). `*` marks the active one, `(default)`
the `default_configuration`:

```console
$ stems configuration
* docker  inline
  ci      file  configurations/ci.yaml  (default)
* = active; switch with `stems configuration use <name>|none`
```

`data: { active, default, configurations: [{name, source, file?, active}] }`
(`file` is absolute, `file` sources only).

### `stems configuration use <name>|none [--no-apply] [--json]`

Writes `configuration: <name>` into `stems.local.yaml` with the
comment-preserving editor (like `config set`), re-validates the workspace and
restores the file on error. `none` removes the key (or writes
`configuration: none` when `stems.yaml` selects a default). Then, if the
daemon runs and `--no-apply` is not given, the daemon does the edit itself
(`switch_configuration`) and applies the change (`config apply --yes`): every
stem whose effective config changed restarts in its new form, the rest keep
running. An unknown name is `UNKNOWN_CONFIGURATION` (exit 2, nothing
written). `data: { from, to, path, file, changed, diff, daemon, applied }`
(`from`/`to` are `null` for none; `applied` is the `config apply` result,
`null` with `--no-apply` or without a daemon; `daemon: false` when none runs
— the next `up` uses it). A stem that fails to start is reported as an error
(`applied.failed`); `stems configuration use <previous>` goes back.

### `stems configuration save <name> [--file <path>] [--force] [--json]`

Turns the current local overrides into a shareable configuration: copies
`stems.local.yaml` (its whole mapping minus the `configuration` key,
comments kept) to `<path>` (default `configurations/<name>.yaml`, relative to
the integration repo; refused if it exists unless `--force`) and adds
`configurations.<name>: <path>` to `stems.yaml` with the comment-preserving
editor (the `configurations:` block is created if absent; validated,
restored on error). It does not select it: `stems.local.yaml` is left as it
is, so `stems configuration use <name>` applies the same choices to anyone
who checks the file in. A missing or empty `stems.local.yaml` is a `USAGE`
error (nothing to save), as is a name already declared inline. `data: {
name, configuration_file, relative, keys, path, value, file, changed, diff
}` (`keys`: the top-level keys saved; `file`/`diff`: the `stems.yaml` edit).

| Case | Result |
|---|---|
| `configuration` / `default_configuration` names an undeclared configuration | `UNKNOWN_CONFIGURATION` at that key, `details: {configuration, known}` (the base is used) |
| the selected file-form configuration's file is missing | `CONFIGURATION_NOT_FOUND` at `configurations.<name>`, `details: {configuration, file}` |
| the file exists but cannot be read | `CONFIG_READ_FAILED` |
| a configuration named `none`, or one that sets `configuration`, `configurations`, `default_configuration`, `include` or `extends` | `SCHEMA_INVALID` at `configurations.<name>[.<key>]` |
| a `configurations.<name>` that is neither a mapping nor a string, or an invalid field inside an overlay | `SCHEMA_INVALID` at its path (the file's line) |
| `stems configuration use <unknown>` | `UNKNOWN_CONFIGURATION`, exit 2, nothing written |
| `stems configuration save` with no `stems.local.yaml`, an existing file (without `--force`) or an inline name | `USAGE`, exit 2 |

Scenarios: `tests/features/config/configurations.feature` (fixture
`tests/fixtures/workspaces/configurations-demo`). Example:
`examples/workspaces/hello-shop` declares a `docker` configuration
(`stems configuration use docker` runs shop-api as a container).

See also: [Ports](ports.md) · [Compose](compose.md) · [Exec and env](exec.md) · [Lifecycle](lifecycle.md) · [What stems can do](features.md)
