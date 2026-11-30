//! Raw (merged, substituted) schema → resolved [`Workspace`], applying
//! [`crate::defaults`].

use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::codebase::{resolve_codebase, resolve_path};
use crate::defaults as d;
use crate::diagnostic::{Diagnostic, codes};
use crate::model::*;
use crate::path::ConfigPath;
use crate::raw::*;
use crate::subst::{DeferredKind, DeferredRef};
use crate::types::{CHECK_DEFAULT_TIMEOUT, CheckWhen, Dur, HealthType, Scalar, StemType};

/// Inputs shared by every resolution step.
pub(crate) struct Ctx<'a> {
    pub root: &'a Path,
    pub home: Option<&'a str>,
    pub ws_name: String,
    pub repos_dir: PathBuf,
    pub diagnostics: Vec<Diagnostic>,
    pub deferred: Vec<DeferredRef>,
}

impl<'a> Ctx<'a> {
    pub fn new(raw: &RawWorkspace, root: &'a Path, home: Option<&'a str>) -> Self {
        Self {
            root,
            home,
            ws_name: workspace_name(raw, root),
            repos_dir: resolve_path(root, raw.repos_dir.as_deref().unwrap_or(d::REPOS_DIR), home),
            diagnostics: Vec::new(),
            deferred: Vec::new(),
        }
    }

    fn schema(&mut self, path: ConfigPath, msg: impl Into<String>) {
        self.diagnostics
            .push(Diagnostic::new(codes::SCHEMA_INVALID, msg).with_path(path));
    }

    fn path(&self, base: &Path, s: &str) -> PathBuf {
        resolve_path(base, s, self.home)
    }
}

/// Workspace name: `name:` or the root directory's name.
pub(crate) fn workspace_name(raw: &RawWorkspace, root: &Path) -> String {
    raw.name.clone().unwrap_or_else(|| {
        root.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".into())
    })
}

fn scalars(m: &IndexMap<String, Scalar>) -> IndexMap<String, String> {
    m.iter().map(|(k, v)| (k.clone(), v.to_string())).collect()
}

/// Resolve a stem's port list; invalid entries become diagnostics.
pub(crate) fn resolve_ports(
    raw: Option<&[RawPort]>,
    kind: Option<StemType>,
    path: &ConfigPath,
    diags: &mut Vec<Diagnostic>,
) -> Vec<Port> {
    let containerised = matches!(kind, Some(StemType::Docker | StemType::Compose));
    let mut out = Vec::new();
    for (i, p) in raw.unwrap_or_default().iter().enumerate() {
        let (name, port, container) = match p {
            RawPort::Number(n) => (None, PortRef::Fixed(*n), None),
            RawPort::Mapping(s) => {
                let parse = |x: &str| x.trim().parse::<u16>().ok();
                let parsed = match s.split_once(':') {
                    Some((h, c)) => parse(h)
                        .zip(parse(c))
                        .map(|(h, c)| (PortRef::Fixed(h), Some(c))),
                    None if s.trim() == "auto" => Some((PortRef::Auto, None)),
                    None => parse(s).map(|h| (PortRef::Fixed(h), None)),
                };
                let Some((port, container)) = parsed else {
                    diags.push(
                        Diagnostic::new(
                            codes::SCHEMA_INVALID,
                            format!(
                                "invalid port `{s}`: expected `5432`, `\"15432:5432\"` or `auto`"
                            ),
                        )
                        .with_path(path.index(i)),
                    );
                    continue;
                };
                (None, port, container)
            }
            RawPort::Spec(spec) => {
                let port = match spec.port {
                    RawPortValue::Number(n) => PortRef::Fixed(n),
                    RawPortValue::Auto(_) => PortRef::Auto,
                };
                (spec.name.clone(), port, spec.container_port)
            }
        };
        let container_port = if containerised {
            container.or(match port {
                PortRef::Fixed(n) => Some(n),
                PortRef::Auto => None,
            })
        } else {
            if container.is_some() {
                diags.push(
                    Diagnostic::new(
                        codes::SCHEMA_INVALID,
                        "`container_port` only applies to docker and compose stems",
                    )
                    .with_path(path.index(i)),
                );
            }
            None
        };
        out.push(Port {
            name: name.unwrap_or_else(|| d::port_name(i)),
            port,
            container_port,
        });
    }
    out
}

/// Build the resolved workspace.
pub(crate) fn resolve_workspace(
    raw: RawWorkspace,
    ctx: &mut Ctx<'_>,
    config_file: &Path,
    vars: IndexMap<String, String>,
) -> Result<Workspace, Vec<Diagnostic>> {
    let root = ctx.root;
    let ws_env = scalars(&raw.env);
    let env_files_override = raw.env_files_override.unwrap_or(d::ENV_FILES_OVERRIDE);
    let health_defaults = raw.health.clone().unwrap_or_default();
    let mut fatal = Vec::new();

    let scripts = raw
        .scripts
        .iter()
        .map(|(k, s)| {
            let p = ConfigPath::root().key("scripts").key(k);
            (k.clone(), resolve_script(s, root, &p, ctx))
        })
        .collect();

    let mut stems = IndexMap::new();
    for (name, rs) in &raw.stems {
        let p = ConfigPath::root().key("stems").key(name);
        match resolve_stem(
            name,
            rs,
            &ws_env,
            env_files_override,
            &health_defaults,
            &p,
            ctx,
        ) {
            Ok(s) => {
                stems.insert(name.clone(), s);
            }
            Err(e) => fatal.push(*e),
        }
    }
    if !fatal.is_empty() {
        return Err(fatal);
    }

    let agent = raw.agent.unwrap_or_default();
    let logs = raw.logs.unwrap_or_default();
    let metrics = raw.metrics.unwrap_or_default();
    Ok(Workspace {
        schema_version: raw.schema_version.unwrap_or(d::SCHEMA_VERSION),
        name: ctx.ws_name.clone(),
        root: root.to_path_buf(),
        config_file: config_file.to_path_buf(),
        vars,
        env: ws_env,
        requires: raw.requires,
        checks: resolve_checks(raw.checks),
        profiles: raw
            .profiles
            .into_iter()
            .map(|(k, v)| {
                let p = match v {
                    RawProfile::Stems(s) => Profile::Stems(s),
                    RawProfile::Alias(a) => Profile::Alias(a),
                };
                (k, p)
            })
            .collect(),
        default_profile: raw.default_profile,
        strict_profiles: raw.strict_profiles.unwrap_or(d::STRICT_PROFILES),
        profile: raw.profile,
        configuration: raw.configuration,
        default_configuration: raw.default_configuration,
        configurations: Vec::new(),
        agent: Agent {
            allow_destructive: agent
                .allow_destructive
                .unwrap_or(d::AGENT_ALLOW_DESTRUCTIVE),
            allowed_tools: agent.allowed_tools.unwrap_or_default(),
            denied_tools: agent.denied_tools.unwrap_or_default(),
        },
        logs: Logs {
            max_size: logs.max_size.unwrap_or(d::LOGS_MAX_SIZE),
            keep: logs.keep.unwrap_or(d::LOGS_KEEP),
            ring: logs.ring.unwrap_or(d::LOGS_RING),
        },
        metrics: Metrics {
            interval: metrics.interval.unwrap_or(d::METRICS_INTERVAL),
            persist: metrics.persist.unwrap_or(d::METRICS_PERSIST),
        },
        config: ConfigSettings {
            reload: ReloadSettings {
                auto_apply: raw
                    .config
                    .as_ref()
                    .and_then(|c| c.reload.as_ref())
                    .and_then(|r| r.auto_apply)
                    .unwrap_or(d::RELOAD_AUTO_APPLY),
            },
        },
        notifications: resolve_notifications(raw.notifications.as_ref()),
        daemon: DaemonSettings {
            shutdown_timeout: raw.daemon.as_ref().and_then(|d| d.shutdown_timeout),
        },
        secrets: raw.secrets.clone(),
        redaction: raw
            .redaction
            .as_ref()
            .map(|r| Redaction {
                patterns: r.patterns.clone().unwrap_or_default(),
                builtin: r.builtin.unwrap_or(true),
            })
            .unwrap_or_default(),
        repos_dir: ctx.repos_dir.clone(),
        scripts,
        stems,
    })
}

/// `notifications:` (34): defaults for what is absent; an empty `command`
/// counts as none.
fn resolve_notifications(raw: Option<&RawNotifications>) -> NotificationSettings {
    let d = NotificationSettings::default();
    let Some(n) = raw else { return d };
    NotificationSettings {
        enabled: n.enabled.unwrap_or(d.enabled),
        debounce: n.debounce.unwrap_or(d.debounce),
        cooldown: n.cooldown.unwrap_or(d.cooldown),
        command: n
            .command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned),
    }
}

fn resolve_script(s: &RawScript, default_cwd: &Path, p: &ConfigPath, ctx: &mut Ctx<'_>) -> Script {
    let spec = match s {
        RawScript::Inline(c) if names_script_file(c, ctx.root) => RawScriptSpec {
            file: Some(c.trim().to_string()),
            ..Default::default()
        },
        RawScript::Inline(c) => RawScriptSpec {
            command: Some(c.clone()),
            ..Default::default()
        },
        RawScript::Spec(spec) => (**spec).clone(),
    };
    let source = match (&spec.command, &spec.file) {
        (Some(c), None) => ScriptSource::Command(c.clone()),
        (None, Some(f)) => ScriptSource::File(ctx.path(ctx.root, f)),
        (Some(c), Some(_)) => {
            ctx.schema(
                p.clone(),
                "a script takes either `command` or `file`, not both",
            );
            ScriptSource::Command(c.clone())
        }
        (None, None) => {
            ctx.schema(p.clone(), "a script needs `command` or `file`");
            ScriptSource::Command(String::new())
        }
    };
    Script {
        source,
        description: spec.description,
        args: spec
            .args
            .unwrap_or_default()
            .into_iter()
            .map(|a| ScriptArg {
                name: a.name,
                kind: a.kind.unwrap_or(d::ARG_TYPE),
                default: a.default,
                required: a.required.unwrap_or(d::ARG_REQUIRED),
                description: a.description,
                values: a.values.unwrap_or_default(),
            })
            .collect(),
        inputs: spec.inputs.unwrap_or_default(),
        requires: spec.requires.unwrap_or_default(),
        requires_stopped: spec.requires_stopped.unwrap_or_default(),
        timeout: spec.timeout,
        retries: spec.retries.unwrap_or(d::SCRIPT_RETRIES),
        soft_fail: spec.soft_fail.unwrap_or(d::SCRIPT_SOFT_FAIL),
        when: spec.when.unwrap_or_default(),
        concurrent: spec.concurrent.unwrap_or(d::SCRIPT_CONCURRENT),
        stamp_env: spec.stamp_env.unwrap_or_default(),
        cwd: match spec.cwd.as_deref() {
            None => default_cwd.to_path_buf(),
            Some("workspace") => ctx.root.to_path_buf(),
            Some(c) => ctx.path(default_cwd, c),
        },
        inherit_env: spec.inherit_env.unwrap_or(d::SCRIPT_INHERIT_ENV),
        cwd_set: spec.cwd.is_some(),
    }
}

/// A bare-string script (`seed: scripts/postgres/seed.sh`) is a file when it
/// is a single word (no whitespace) naming an existing file relative to the
/// integration repo; anything else is an inline shell command.
pub(crate) fn names_script_file(s: &str, root: &Path) -> bool {
    let t = s.trim();
    !t.is_empty() && !t.contains(char::is_whitespace) && !t.contains('$') && root.join(t).is_file()
}

/// Names of the type-specific stem fields (kept in step with
/// `variants::TYPE_SPECIFIC_FIELDS` by a unit test there).
#[cfg(test)]
pub(crate) fn type_specific_field_names() -> Vec<&'static str> {
    type_specific_fields(&RawStem::default())
        .into_iter()
        .map(|(f, _, _)| f)
        .collect()
}

/// Fields that only apply to some stem types: (field, is set, allowed types).
fn type_specific_fields(rs: &RawStem) -> Vec<(&'static str, bool, &'static [StemType])> {
    use StemType::*;
    vec![
        ("cwd", rs.cwd.is_some(), &[Process]),
        ("command", rs.command.is_some(), &[Process, Docker]),
        ("shell", rs.shell.is_some(), &[Process]),
        ("stdin", rs.stdin.is_some(), &[Process]),
        ("image", rs.image.is_some(), &[Docker]),
        ("pull", rs.pull.is_some(), &[Docker]),
        ("build", rs.build.is_some(), &[Docker, Compose]),
        ("volumes", rs.volumes.is_some(), &[Docker]),
        ("entrypoint", rs.entrypoint.is_some(), &[Docker]),
        ("network", rs.network.is_some(), &[Docker]),
        ("labels", !rs.labels.is_empty(), &[Docker]),
        ("healthcheck", rs.healthcheck.is_some(), &[Docker]),
        ("file", rs.file.is_some(), &[Compose]),
        ("service", rs.service.is_some(), &[Compose]),
        ("project_name", rs.project_name.is_some(), &[Compose]),
        ("adopt", rs.adopt.is_some(), &[Compose]),
        ("inject_env", rs.inject_env.is_some(), &[Compose]),
    ]
}

fn resolve_stem(
    name: &str,
    rs: &RawStem,
    ws_env: &IndexMap<String, String>,
    env_files_override: bool,
    health_defaults: &RawHealthDefaults,
    p: &ConfigPath,
    ctx: &mut Ctx<'_>,
) -> Result<Stem, Box<Diagnostic>> {
    let Some(kind) = rs.kind else {
        return Err(Box::new(
            Diagnostic::new(
                codes::SCHEMA_INVALID,
                format!("stem `{name}` has no `type`"),
            )
            .with_path(p.key("type"))
            .with_hint("set `type:` to one of process, docker, compose, external"),
        ));
    };
    if let Some(n) = &rs.name
        && n != name
    {
        ctx.schema(
            p.key("name"),
            format!("`name: {n}` does not match the stem key `{name}`"),
        );
    }
    for (field, set, allowed) in type_specific_fields(rs) {
        if set && !allowed.contains(&kind) {
            let list: Vec<String> = allowed.iter().map(ToString::to_string).collect();
            let mut diag = Diagnostic::new(
                codes::SCHEMA_INVALID,
                format!(
                    "field `{field}` is not valid for a {kind} stem (only {})",
                    list.join(", ")
                ),
            )
            .with_path(p.key(field));
            if field == "build" && kind == StemType::Process {
                // `build.before_setup` and friends (44, 51) are for images;
                // a process stem builds with its `build` script.
                diag = diag.with_hint(
                    "use build.when: a `scripts.build` with `when: changed` or `when: always` runs in every start, after `setup` (docs/scripts.md)",
                );
            }
            ctx.diagnostics.push(diag);
        }
    }

    if kind == StemType::Docker && rs.pull.is_some() && rs.build.is_some() {
        ctx.schema(
            p.key("pull"),
            "`pull` applies to `image`; a stem with `build` is always built".to_string(),
        );
    }

    let root = ctx.root;
    let codebase = rs
        .codebase
        .as_ref()
        .map(|c| resolve_codebase(c, name, root, &ctx.repos_dir, ctx.home));
    let base_dir = codebase.as_ref().map_or(root, Codebase::path).to_path_buf();

    let mut env = ws_env.clone();
    env.extend(scalars(&rs.env));

    let ports = resolve_ports(
        rs.ports.as_deref(),
        Some(kind),
        &p.key("ports"),
        &mut ctx.diagnostics,
    );

    let depends_on = rs
        .depends_on
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|dep| match dep {
            RawDependency::Name(stem) => Dependency {
                stem,
                condition: d::DEP_CONDITION,
                soft: d::DEP_SOFT,
                if_disabled: d::DEP_IF_DISABLED,
                protocol: None,
                via: None,
            },
            RawDependency::Spec(s) => Dependency {
                stem: s.stem,
                condition: s.condition.unwrap_or(d::DEP_CONDITION),
                soft: s.soft.unwrap_or(d::DEP_SOFT),
                if_disabled: s.if_disabled.unwrap_or(d::DEP_IF_DISABLED),
                protocol: s.protocol,
                via: s.via,
            },
        })
        .collect();

    let scripts = rs
        .scripts
        .iter()
        .map(|(k, s)| {
            (
                k.clone(),
                resolve_script(s, &base_dir, &p.key("scripts").key(k), ctx),
            )
        })
        .collect();

    let health = resolve_health(
        name,
        kind,
        rs.health.as_ref(),
        health_defaults,
        &ports,
        &p.key("health"),
        ctx,
    );

    let watch = rs
        .watch
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|w| Watch {
            paths: w.paths,
            ignore: d::WATCH_IGNORE
                .iter()
                .map(|s| (*s).to_string())
                .chain(w.ignore.unwrap_or_default())
                .collect(),
            debounce: w.debounce.unwrap_or(d::WATCH_DEBOUNCE),
            action: w.action.unwrap_or(d::WATCH_ACTION),
            settle: w.settle.unwrap_or(d::WATCH_SETTLE),
            root: w.root.unwrap_or(d::WATCH_ROOT),
            cascade: w.cascade,
        })
        .collect();

    let r = rs.restart.clone().unwrap_or_default();
    let b = r.backoff.unwrap_or_default();
    let restart = Restart {
        policy: r.policy.unwrap_or(d::RESTART_POLICY),
        max: r.max.unwrap_or(d::RESTART_MAX),
        window: r.window.unwrap_or(d::RESTART_WINDOW),
        backoff: Backoff {
            initial: b.initial.unwrap_or(d::BACKOFF_INITIAL),
            max: b.max.unwrap_or(d::BACKOFF_MAX),
            factor: b.factor.unwrap_or(d::BACKOFF_FACTOR),
        },
        on_unhealthy: r.on_unhealthy.unwrap_or(d::RESTART_ON_UNHEALTHY),
        unhealthy_grace: r.unhealthy_grace.unwrap_or(d::UNHEALTHY_GRACE),
        cascade: r.cascade.unwrap_or(d::RESTART_CASCADE),
    };

    let limits = rs
        .limits
        .clone()
        .map(|l| Limits {
            memory: l.memory.map(|m| m.size),
            cpu: l.cpu.map(|c| c.cores),
            memory_for: l.memory.and_then(|m| m.for_),
            cpu_for: l.cpu.and_then(|c| c.for_),
        })
        .unwrap_or_default();

    let mut overlays = Vec::new();
    for (i, o) in rs
        .overlays
        .clone()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
    {
        let op = p.key("overlays").index(i);
        let source = match (&o.template, &o.file) {
            (Some(t), None) => OverlaySource::Template(ctx.path(root, t)),
            (None, Some(f)) => OverlaySource::File(ctx.path(root, f)),
            _ => {
                ctx.schema(op, "an overlay needs exactly one of `template` or `file`");
                continue;
            }
        };
        overlays.push(Overlay {
            source,
            dest: PathBuf::from(&o.dest),
            keep: o.keep.unwrap_or(d::OVERLAY_KEEP),
            mode: o.mode.unwrap_or(d::OVERLAY_MODE),
        });
    }

    let runtime = match kind {
        StemType::Process => StemRuntime::Process(ProcessSpec {
            cwd: rs
                .cwd
                .as_deref()
                .map_or_else(|| base_dir.clone(), |c| ctx.path(&base_dir, c)),
            command: rs.command.as_ref().map(|c| c.to_joined()),
            shell: rs.shell.clone().unwrap_or_else(|| d::PROCESS_SHELL.into()),
            stdin: rs.stdin.unwrap_or(d::PROCESS_STDIN),
        }),
        StemType::Docker => StemRuntime::Docker(Box::new(DockerSpec {
            image: rs.image.clone(),
            pull: rs.pull.unwrap_or_default(),
            build: docker_build(rs, p, ctx).map(|b| {
                let context = b
                    .context
                    .as_deref()
                    .map_or_else(|| base_dir.clone(), |c| ctx.path(&base_dir, c));
                let dockerfile =
                    ctx.path(&context, b.dockerfile.as_deref().unwrap_or(d::DOCKERFILE));
                DockerBuild {
                    context,
                    dockerfile,
                    secrets: build_secrets(b, &p.key("build"), ctx),
                    allow_read: allow_read(b, ctx),
                    before_setup: b.before_setup.unwrap_or(false),
                }
            }),
            volumes: rs.volumes.clone().unwrap_or_default(),
            command: rs.command.as_ref().map(|c| c.to_list()),
            entrypoint: rs.entrypoint.as_ref().map(|c| c.to_list()),
            network: rs.network.clone(),
            labels: rs.labels.clone(),
            healthcheck: rs.healthcheck.as_ref().map(|h| DockerHealthcheck {
                test: h.test.as_ref().map(|t| t.to_list()),
                interval: h.interval,
                timeout: h.timeout,
                retries: h.retries,
                start_period: h.start_period,
                disable: h.disable.unwrap_or(false),
            }),
        })),
        StemType::Compose => StemRuntime::Compose(ComposeSpec {
            file: rs.file.as_deref().map(|f| ctx.path(root, f)),
            service: rs.service.clone().unwrap_or_else(|| name.to_string()),
            project_name: rs
                .project_name
                .clone()
                .unwrap_or_else(|| format!("stems-{}", ctx.ws_name)),
            adopt: rs.adopt.unwrap_or(d::COMPOSE_ADOPT),
            build: compose_build(rs, p, ctx),
            build_options: compose_build_options(rs, p, ctx),
            inject_env: rs.inject_env.unwrap_or(d::COMPOSE_INJECT_ENV),
        }),
        StemType::External => StemRuntime::External,
    };

    Ok(Stem {
        name: name.to_string(),
        runtime,
        description: rs.description.clone(),
        codebase,
        enabled: match &rs.enabled {
            None => d::STEM_ENABLED,
            Some(e) => e.value().unwrap_or_else(|| {
                let shown = match e {
                    RawEnabled::Text(t) => t.as_str(),
                    RawEnabled::Bool(_) => "",
                };
                ctx.schema(
                    p.key("enabled"),
                    format!(
                        "`enabled` must be a boolean or one of true|1|yes|on / false|0|no|off|\"\" (case-insensitive), got `{shown}`"
                    ),
                );
                d::STEM_ENABLED
            }),
        },
        enabled_template: None,
        env,
        local_env: Default::default(),
        env_files: rs
            .env_files
            .clone()
            .unwrap_or_default()
            .iter()
            .map(|f| EnvFile {
                path: ctx.path(root, f.path()),
                required: f.required(),
                override_env: f.override_env().unwrap_or(env_files_override),
            })
            .collect(),
        ports,
        depends_on,
        scripts,
        health,
        watch,
        restart,
        limits,
        outputs: resolve_outputs(&rs.outputs, &p.key("outputs"), ctx),
        overlays,
        tags: rs.tags.clone().unwrap_or_default(),
        secrets: rs.secrets.clone().unwrap_or_default(),
        stop_grace: rs.stop_grace.unwrap_or(d::STOP_GRACE),
        requires: rs.requires.clone(),
        checks: resolve_checks(rs.checks.clone()),
        variant: None,
        variants: Vec::new(),
        inherited_from: Default::default(),
    })
}

/// The docker form of `stems.<n>.build`; a bool on a docker stem is
/// `SCHEMA_INVALID` (and ignored).
fn docker_build<'a>(
    rs: &'a RawStem,
    p: &ConfigPath,
    ctx: &mut Ctx<'_>,
) -> Option<&'a RawDockerBuild> {
    match rs.build.as_ref()? {
        RawBuild::Spec(b) => {
            if b.services.is_some() {
                ctx.schema(
                    p.key("build").key("services"),
                    "`build.services` is for compose stems; a docker stem's `build` takes `context`, `dockerfile`, `before_setup`, `secrets` and `allow_read`",
                );
            }
            Some(b)
        }
        RawBuild::Flag(_) => {
            ctx.schema(
                p.key("build"),
                "`build` on a docker stem is an object (`build: { context: ., dockerfile: Dockerfile }`); the bool form (`build: true|false`) is for compose stems",
            );
            None
        }
    }
}

/// The compose form of `stems.<n>.build` (default `COMPOSE_BUILD`): the
/// bool, or `true` for the object form (44). `context`/`dockerfile` on a
/// compose stem are `SCHEMA_INVALID` (the service's `build:` lives in the
/// compose file).
fn compose_build(rs: &RawStem, p: &ConfigPath, ctx: &mut Ctx<'_>) -> bool {
    match rs.build.as_ref() {
        None => d::COMPOSE_BUILD,
        Some(RawBuild::Flag(b)) => *b,
        Some(RawBuild::Spec(b)) => {
            if b.context.is_some() || b.dockerfile.is_some() {
                ctx.schema(
                    p.key("build"),
                    "`build` on a compose stem is a bool (`build: true|false`, whether `up` runs `compose up --build`) or `{ services, before_setup, secrets, allow_read }`; `context` and `dockerfile` are for docker stems and the service's `build:` lives in the compose file",
                );
            }
            true
        }
    }
}

/// The object form's options of a compose stem's `build:` (44); the bool
/// form is all defaults.
fn compose_build_options(rs: &RawStem, p: &ConfigPath, ctx: &mut Ctx<'_>) -> ComposeBuild {
    let Some(RawBuild::Spec(b)) = rs.build.as_ref() else {
        return ComposeBuild::default();
    };
    ComposeBuild {
        services: b.services.clone().unwrap_or_default(),
        before_setup: b.before_setup.unwrap_or(false),
        secrets: build_secrets(b, &p.key("build"), ctx),
        allow_read: allow_read(b, ctx),
    }
}

/// `build.secrets`: each `{id, file}` or `{id, env}` (exactly one of the
/// two, else `SCHEMA_INVALID` and the entry is dropped). Files resolve
/// against the workspace root.
fn build_secrets(b: &RawDockerBuild, p: &ConfigPath, ctx: &mut Ctx<'_>) -> Vec<BuildSecret> {
    let root = ctx.root;
    let mut out = Vec::new();
    for (i, s) in b.secrets.iter().flatten().enumerate() {
        let source = match (&s.file, &s.env) {
            (Some(f), None) => SecretSource::File(ctx.path(root, f)),
            (None, Some(e)) => SecretSource::Env(e.clone()),
            _ => {
                ctx.schema(
                    p.key("secrets").index(i),
                    format!(
                        "build secret `{}` needs exactly one of `file` and `env` (`{{ id: {}, file: <path> }}` or `{{ id: {}, env: <VAR> }}`)",
                        s.id, s.id, s.id
                    ),
                );
                continue;
            }
        };
        out.push(BuildSecret {
            id: s.id.clone(),
            source,
        });
    }
    out
}

/// `build.allow_read`: an absolute path (after substitution and `~`) is
/// normalised (`..` folded); anything else is kept as written for
/// `validate` to reject (exact absolute paths only).
fn allow_read(b: &RawDockerBuild, ctx: &Ctx<'_>) -> Vec<PathBuf> {
    b.allow_read
        .iter()
        .flatten()
        .map(|s| {
            let p = crate::codebase::expand_tilde(s, ctx.home);
            if p.is_absolute() {
                crate::codebase::normalize(&p)
            } else {
                p
            }
        })
        .collect()
}

/// Outputs (FR-ST-6): names must be identifiers (they become env var
/// suffixes, `STEMS_<STEM>_OUTPUT_<NAME>`); invalid ones are `SCHEMA_INVALID`.
fn resolve_outputs(
    raw: &IndexMap<String, RawOutput>,
    p: &ConfigPath,
    ctx: &mut Ctx<'_>,
) -> IndexMap<String, Output> {
    let mut out = IndexMap::new();
    for (name, o) in raw {
        if !is_output_name(name) {
            ctx.diagnostics.push(
                Diagnostic::new(
                    codes::SCHEMA_INVALID,
                    format!("output name `{name}` is not an identifier"),
                )
                .with_path(p.key(name))
                .with_hint(
                    "use letters, digits and `_` (not starting with a digit), e.g. `API_URL`",
                ),
            );
            continue;
        }
        let o = match o {
            RawOutput::Value(v) => Output::Value(v.clone()),
            RawOutput::Command(c) => Output::Command {
                command: c.command.clone(),
                secret: c.secret.unwrap_or(false),
            },
        };
        out.insert(name.clone(), o);
    }
    out
}

/// A stem's health check. The cadence and threshold fields fall back to
/// the workspace `health:` block (`ws`), then to the built-in defaults;
/// also for a stem without a `health:` of its own.
fn resolve_health(
    stem: &str,
    kind: StemType,
    raw: Option<&RawHealth>,
    ws: &RawHealthDefaults,
    ports: &[Port],
    p: &ConfigPath,
    ctx: &mut Ctx<'_>,
) -> Option<Health> {
    let default_kind = d::health_type_for(kind);
    let h = match raw {
        Some(h) => h.clone(),
        None => RawHealth {
            kind: Some(default_kind?),
            ..Default::default()
        },
    };
    let inferred = if h.url.is_some() {
        Some(HealthType::Http)
    } else if h.command.is_some() {
        Some(HealthType::Command)
    } else if h.port.is_some() {
        Some(HealthType::Tcp)
    } else {
        default_kind
    };
    let Some(hkind) = h.kind.or(inferred) else {
        ctx.schema(
            p.clone(),
            "health check needs a `type` (or a `url`, `command` or `port`)",
        );
        return None;
    };
    let port = match h.port {
        Some(RawHealthPort::Number(n)) => Some(HealthPort::Number(n)),
        Some(RawHealthPort::Expr(s)) => match s.trim().parse::<u16>() {
            Ok(n) => Some(HealthPort::Number(n)),
            Err(_) => {
                if !s.contains("${") {
                    ctx.schema(p.key("port"), format!("invalid health port `{s}`"));
                }
                Some(HealthPort::Deferred(s))
            }
        },
        None if matches!(hkind, HealthType::Tcp | HealthType::Grpc) => {
            ports.first().map(|first| match first.port {
                PortRef::Fixed(n) => HealthPort::Number(n),
                PortRef::Auto => {
                    let reference = format!("stem.{stem}.port");
                    ctx.deferred.push(DeferredRef {
                        path: p.key("port"),
                        reference: reference.clone(),
                        kind: DeferredKind::AutoPort,
                    });
                    HealthPort::Deferred(format!("${{{reference}}}"))
                }
            })
        }
        None => None,
    };
    Some(Health {
        kind: hkind,
        host: h.host.unwrap_or_else(|| d::HEALTH_HOST.into()),
        port,
        url: h.url,
        status: h.status,
        body_contains: h.body_contains,
        headers: h.headers.unwrap_or_default().into_iter().collect(),
        insecure: h.insecure.unwrap_or(false),
        command: h.command,
        cwd: h.cwd,
        interval: h.interval.or(ws.interval).unwrap_or(d::HEALTH_INTERVAL),
        healthy_interval: h.healthy_interval.or(ws.healthy_interval),
        timeout: h.timeout.or(ws.timeout).unwrap_or(d::HEALTH_TIMEOUT),
        retries: h.retries.or(ws.retries).unwrap_or(d::HEALTH_RETRIES),
        start_period: h
            .start_period
            .or(ws.start_period)
            .unwrap_or(d::HEALTH_START_PERIOD),
        start_timeout: h
            .start_timeout
            .or(ws.start_timeout)
            .unwrap_or(d::HEALTH_START_TIMEOUT),
    })
}

/// Resolve `checks:` entries (defaults: `severity: fail`, `timeout: 2s`,
/// `when: [doctor, up]`).
fn resolve_checks(
    raw: IndexMap<String, crate::raw::RawCheck>,
) -> IndexMap<String, CustomCheckSpec> {
    raw.into_iter()
        .map(|(name, c)| {
            (
                name,
                CustomCheckSpec {
                    command: c.command,
                    message: c.message,
                    hint: c.hint,
                    severity: c.severity.unwrap_or_default(),
                    timeout: c.timeout.unwrap_or(Dur(CHECK_DEFAULT_TIMEOUT)),
                    fix: c.fix,
                    when: c
                        .when
                        .unwrap_or_else(|| vec![CheckWhen::Doctor, CheckWhen::Up]),
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_script_names_a_file_only_when_it_exists_and_has_no_spaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts/postgres")).unwrap();
        std::fs::write(root.join("scripts/postgres/seed.sh"), "#!/bin/sh\n").unwrap();
        assert!(names_script_file("scripts/postgres/seed.sh", root));
        assert!(names_script_file(" scripts/postgres/seed.sh ", root));
        // Missing file, a command with arguments, a directory, a bare command.
        assert!(!names_script_file("scripts/postgres/nope.sh", root));
        assert!(!names_script_file("sh scripts/postgres/seed.sh", root));
        assert!(!names_script_file("scripts/postgres", root));
        assert!(!names_script_file("true", root));
        assert!(!names_script_file("", root));
    }

    #[test]
    fn bare_script_resolves_to_file_or_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/seed.sh"), "#!/bin/sh\n").unwrap();
        let raw = RawWorkspace::default();
        let mut ctx = Ctx::new(&raw, &root, None);
        let p = ConfigPath::root().key("scripts").key("seed");
        let file = resolve_script(
            &RawScript::Inline("scripts/seed.sh".into()),
            &root,
            &p,
            &mut ctx,
        );
        assert_eq!(
            file.source,
            ScriptSource::File(root.join("scripts/seed.sh"))
        );
        let cmd = resolve_script(
            &RawScript::Inline("scripts/nope.sh".into()),
            &root,
            &p,
            &mut ctx,
        );
        assert_eq!(cmd.source, ScriptSource::Command("scripts/nope.sh".into()));
        let cmd = resolve_script(
            &RawScript::Inline("python3 app.py".into()),
            &root,
            &p,
            &mut ctx,
        );
        assert_eq!(cmd.source, ScriptSource::Command("python3 app.py".into()));
        assert!(ctx.diagnostics.is_empty());
    }
}
