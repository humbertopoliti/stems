//! The built-in checks (ids in `docs/doctor.md`).

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use regex::Regex;
use serde_json::json;
use stems_config::{Codebase, PortRef, Requirement, ScriptSource, Stem, StemRuntime, StemType};
use stems_core::overlays::{ExistingFile, OverlayStatus, status_of};
use stems_core::tools::SystemTools;
use stems_core::{
    ErrorCode,
    validate::{RequireScope, check_requirement},
};
use stems_runtime::docker::{
    CredentialSource, DockerConfigFile, find_helper, helper_dirs, registry_host,
};
use stems_runtime::os;
use stems_runtime::stale::{self, Verdict};
use stems_runtime::{ComposeOptions, ComposeRuntime, Orphan, OrphanScope};

use super::{
    Check, CheckResult, CheckStatus, DaemonProbe, DoctorCtx, MIN_FREE_BYTES, runtime_error,
};
use crate::lock::{self, LockState};
use crate::state::StateFile;

/// The registry for `cx`'s workspace.
pub(super) fn registry(cx: &DoctorCtx) -> Vec<Box<dyn Check>> {
    let mut v: Vec<Box<dyn Check>> = vec![Box::new(ConfigCheck), Box::new(DaemonCheck)];
    let Some(ws) = cx.workspace() else {
        v.push(Box::new(DiskCheck {
            id: "disk.home".into(),
            path: cx.input.home.clone(),
        }));
        return v;
    };
    if cx.needs_docker() {
        v.push(Box::new(DockerCheck));
    }
    if cx.needs_compose() {
        v.push(Box::new(ComposeCheck));
    }
    if ws
        .stems()
        .any(|s| matches!(&s.runtime, StemRuntime::Docker(d) if d.image.is_some()))
    {
        v.push(Box::new(CredentialsCheck));
    }
    for (tool, req) in &ws.requires {
        v.push(Box::new(RequiresCheck {
            stem: None,
            dir: ws.root.clone(),
            tool: tool.clone(),
            req: req.clone(),
            deferred: false,
        }));
    }
    for stem in ws.stems().filter(|s| s.enabled) {
        let dir = stems_core::validate::requires_dir(stem, &ws.root).to_path_buf();
        for (tool, req) in &stem.requires {
            v.push(Box::new(RequiresCheck {
                stem: Some(stem.name.clone()),
                dir: dir.clone(),
                tool: tool.clone(),
                req: req.clone(),
                deferred: stems_core::validate::requirement_deferred(stem, req),
            }));
        }
    }
    for entry in stems_core::checks::entries(ws, stems_config::CheckWhen::Doctor) {
        v.push(Box::new(CustomCheck {
            id: entry.id(),
            name: entry.name.to_string(),
            spec: entry.spec.clone(),
            dir: entry.dir.clone(),
            env: entry.env.clone(),
        }));
    }
    for stem in ws.stems() {
        if stem.kind() == StemType::External {
            continue;
        }
        for (name, port) in declared_ports(stem, cx.state.as_ref()) {
            v.push(Box::new(PortCheck {
                stem: stem.name.clone(),
                name,
                port,
            }));
        }
    }
    for stem in ws.stems() {
        let image = match &stem.runtime {
            StemRuntime::Compose(c) => Some(ImageCheck::Compose {
                stem: stem.name.clone(),
                build: c.build,
            }),
            StemRuntime::Docker(d) => d.build.as_ref().map(|b| ImageCheck::Docker {
                stem: stem.name.clone(),
                context: b.context.clone(),
                dockerfile: b.dockerfile.clone(),
            }),
            _ => None,
        };
        if let Some(check) = image {
            v.push(Box::new(check));
        }
    }
    for stem in ws.stems() {
        if let Some(cb) = &stem.codebase {
            v.push(Box::new(CodebaseCheck {
                stem: stem.name.clone(),
                codebase: cb.clone(),
                has_build: stem.scripts.contains_key("build"),
            }));
        }
    }
    for stem in ws.stems() {
        for (name, script) in &stem.scripts {
            if let ScriptSource::File(f) = &script.source {
                v.push(Box::new(ScriptCheck {
                    id: format!("scripts.{}.{name}", stem.name),
                    file: f.clone(),
                }));
            }
        }
    }
    for (name, script) in &ws.scripts {
        if let ScriptSource::File(f) = &script.source {
            v.push(Box::new(ScriptCheck {
                id: format!("scripts.workspace.{name}"),
                file: f.clone(),
            }));
        }
    }
    for stem in ws.stems() {
        if !stem.env_files.is_empty() {
            v.push(Box::new(EnvFilesCheck {
                stem: stem.name.clone(),
            }));
        }
    }
    let ledger = cx
        .state
        .as_ref()
        .map(|s| s.overlays.clone())
        .unwrap_or_default();
    for stem in ledger.keys() {
        v.push(Box::new(OverlaysCheck { stem: stem.clone() }));
    }
    v.push(Box::new(OrphansCheck));
    v.push(Box::new(DiskCheck {
        id: "disk.home".into(),
        path: cx.input.home.clone(),
    }));
    let mut seen = BTreeSet::new();
    for stem in ws.stems() {
        if let Some(cb) = &stem.codebase
            && seen.insert(cb.path().to_path_buf())
        {
            v.push(Box::new(DiskCheck {
                id: format!("disk.codebase.{}", stem.name),
                path: cb.path().to_path_buf(),
            }));
        }
    }
    for stem in ws.stems() {
        if !stem.watch.is_empty() {
            v.push(Box::new(HotReloadCheck {
                stem: stem.name.clone(),
            }));
        }
    }
    v.push(Box::new(NotificationsCheck));
    v
}

/// Run blocking work off the async thread (so the check timeout can fire).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

// ---------------------------------------------------------------------------
// config, daemon
// ---------------------------------------------------------------------------

struct ConfigCheck;

#[async_trait]
impl Check for ConfigCheck {
    fn id(&self) -> String {
        "config".into()
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        if let Some(first) = cx.config_errors.first() {
            let n = cx.config_errors.len();
            let mut r = CheckResult::from_error("config", CheckStatus::Fail, first);
            if n > 1 {
                r.message = format!("{} (and {} more; see `stems validate`)", r.message, n - 1);
            }
            r.details = json!({ "errors": cx.config_errors });
            return vec![r];
        }
        let ws = cx.workspace().expect("no errors means a workspace");
        vec![
            CheckResult::ok(
                "config",
                format!(
                    "{} is valid ({} stem{})",
                    ws.config_file
                        .file_name()
                        .map_or("stems.yaml".into(), |n| n.to_string_lossy()),
                    ws.stems().count(),
                    if ws.stems().count() == 1 { "" } else { "s" }
                ),
            )
            .details(json!({ "workspace": ws.name, "config_file": ws.config_file })),
        ]
    }
}

struct DaemonCheck;

#[async_trait]
impl Check for DaemonCheck {
    fn id(&self) -> String {
        "daemon".into()
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let paths = &cx.input.paths;
        let r = match &cx.input.daemon {
            DaemonProbe::Running(st) => CheckResult::ok(
                "daemon",
                format!(
                    "running (pid {}, stems {}, up {}s)",
                    st.info.pid, st.info.version, st.info.uptime_s
                ),
            )
            .details(json!({
                "running": true,
                "pid": st.info.pid,
                "version": st.info.version,
                "api_version": st.info.api_version,
                "uptime_s": st.info.uptime_s,
                "workspace_name": st.workspace_name,
                "compatible": true,
            })),
            DaemonProbe::Incompatible(e) => {
                let mut r = CheckResult::from_error("daemon", CheckStatus::Fail, e);
                if let serde_json::Value::Object(m) = &mut r.details {
                    m.insert("compatible".into(), json!(false));
                }
                r
            }
            DaemonProbe::Unreachable(e) => CheckResult::from_error("daemon", CheckStatus::Fail, e),
            DaemonProbe::NotRunning => match lock::probe(paths) {
                LockState::Stale { pid } => CheckResult::fail(
                    "daemon",
                    format!("stale lock: the daemon (pid {pid}) exited without cleaning up"),
                )
                .hint("`stems doctor --fix` removes it (starting the daemon also reclaims it)")
                .code(ErrorCode::DaemonNotRunning)
                .fixable()
                .details(json!({
                    "running": false,
                    "lock_state": "stale",
                    "pid": pid,
                    "lock": paths.lock,
                    "socket": paths.socket,
                    "stale_socket": paths.socket.exists(),
                })),
                LockState::Held { pid, version } => CheckResult::fail(
                    "daemon",
                    format!(
                        "a daemon (pid {pid}, stems {version}) holds the lock but does not answer"
                    ),
                )
                .hint(format!(
                    "see its log {} or stop it with `stems daemon stop`",
                    paths.log_path().display()
                ))
                .code(ErrorCode::DaemonNotRunning)
                .details(json!({ "running": false, "lock_state": "held", "pid": pid })),
                LockState::Free if paths.socket.exists() => {
                    CheckResult::fail("daemon", "stale socket: no daemon listens on it")
                        .hint("`stems doctor --fix` removes it")
                        .code(ErrorCode::DaemonNotRunning)
                        .fixable()
                        .details(json!({
                            "running": false,
                            "lock_state": "free",
                            "socket": paths.socket,
                            "stale_socket": true,
                        }))
                }
                LockState::Free => {
                    CheckResult::ok("daemon", "not running (`stems up` starts it on demand)")
                        .details(json!({ "running": false, "lock_state": "free" }))
                }
            },
        };
        vec![r]
    }
}

// ---------------------------------------------------------------------------
// docker, compose
// ---------------------------------------------------------------------------

struct DockerCheck;

#[async_trait]
impl Check for DockerCheck {
    fn id(&self) -> String {
        "docker.reachable".into()
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let docker = match cx.docker().await {
            Ok(d) => d,
            Err(e) => {
                return vec![CheckResult::from_error(
                    "docker.reachable",
                    CheckStatus::Fail,
                    &e,
                )];
            }
        };
        let mut out = vec![
            CheckResult::ok(
                "docker.reachable",
                format!("reachable at {}", docker.host()),
            )
            .details(json!({ "host": docker.host() })),
        ];
        out.push(match docker.server_version().await {
            Ok(v) => {
                let buildx = buildx_version().await;
                let needs = cx
                    .resolved
                    .as_ref()
                    .map(|r| stems_needing_buildx(&r.workspace))
                    .unwrap_or_default();
                buildx_note(&v, buildx.as_deref(), &needs)
            }
            Err(e) => {
                CheckResult::from_error("docker.version", CheckStatus::Fail, &runtime_error(e))
            }
        });
        out
    }
}

/// `docker buildx version` as `buildx v<x.y.z>`, `None` when it fails (44).
async fn buildx_version() -> Option<String> {
    let mut cmd = tokio::process::Command::new(stems_runtime::docker::docker_program());
    cmd.args(["buildx", "version"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stems_runtime::spawn::output(cmd),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim();
    // `github.com/docker/buildx v0.37.1 <commit>` → `buildx v0.37.1`.
    match line.split_whitespace().nth(1) {
        Some(v) if v.starts_with('v') => Some(format!("buildx {v}")),
        _ => Some(line.to_string()).filter(|l| !l.is_empty()),
    }
}

/// Enabled stems whose build needs `docker buildx` (44): docker stems with
/// build secrets or `allow_read`, compose stems with the object form of
/// `build:`.
pub fn stems_needing_buildx(ws: &stems_config::Workspace) -> Vec<String> {
    ws.stems()
        .filter(|s| s.enabled)
        .filter(|s| match &s.runtime {
            StemRuntime::Docker(d) => d
                .build
                .as_ref()
                .is_some_and(|b| !b.secrets.is_empty() || !b.allow_read.is_empty()),
            StemRuntime::Compose(c) => c.build && !c.build_options.is_plain(),
            _ => false,
        })
        .map(|s| s.name.clone())
        .collect()
}

/// `docker.version` with the buildx note (44): ok with the buildx version;
/// without buildx, ok when no stem needs it, else `fail` with
/// `DOCKER_UNAVAILABLE` naming the stems.
pub fn buildx_note(engine: &str, buildx: Option<&str>, needs: &[String]) -> CheckResult {
    match buildx {
        Some(b) => CheckResult::ok("docker.version", format!("Docker Engine {engine}; {b}"))
            .details(json!({ "version": engine, "buildx": b })),
        None if needs.is_empty() => CheckResult::ok(
            "docker.version",
            format!("Docker Engine {engine}; buildx not found (only build secrets and `allow_read` need it)"),
        )
        .details(json!({ "version": engine, "buildx": null })),
        None => CheckResult::fail(
            "docker.version",
            format!(
                "Docker Engine {engine}; buildx not found, which {} need{} to build",
                needs.join(", "),
                if needs.len() == 1 { "s" } else { "" }
            ),
        )
        .code(ErrorCode::DockerUnavailable)
        .hint(stems_runtime::docker::BUILDX_MISSING_HINT)
        .details(json!({ "version": engine, "buildx": null, "stems": needs })),
    }
}

struct ComposeCheck;

#[async_trait]
impl Check for ComposeCheck {
    fn id(&self) -> String {
        "compose.version".into()
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        // An unreachable Docker is `docker.reachable`'s failure.
        let Ok(docker) = cx.docker().await else {
            return Vec::new();
        };
        let ws_name = cx.workspace().map(|w| w.name.clone()).unwrap_or_default();
        let opts = ComposeOptions::new(ws_name, cx.input.paths.dir.join("compose"));
        // The CLI found by `docker_cli_path` (PATH, then the well-known
        // install locations), shown so a user can tell which one ran.
        let cli = opts.binary.to_string_lossy().into_owned();
        let rt = ComposeRuntime::new(docker, opts);
        vec![match rt.ensure_version().await {
            Ok(v) => CheckResult::ok("compose.version", format!("docker compose {v}"))
                .details(json!({ "version": v.to_string(), "cli": cli })),
            Err(e) => {
                CheckResult::from_error("compose.version", CheckStatus::Fail, &runtime_error(e))
            }
        }]
    }
}

// ---------------------------------------------------------------------------
// stale images (35)
// ---------------------------------------------------------------------------

/// `image.<stem>`: is the stem's built image older than its build inputs?
/// Compose: the service's `build:` from `compose config` (a service without
/// one is skipped: an `image:` service is somebody else's build). Docker
/// `build:` stems: the image of the current daemon run
/// (`stems/<ws>/<stem>:<run_id>`). Needs Docker reachable.
enum ImageCheck {
    Compose {
        stem: String,
        build: bool,
    },
    Docker {
        stem: String,
        context: PathBuf,
        dockerfile: PathBuf,
    },
}

impl ImageCheck {
    fn stem(&self) -> &str {
        match self {
            Self::Compose { stem, .. } | Self::Docker { stem, .. } => stem,
        }
    }
}

/// The result of `image.<stem>` for `verdict`. `rebuilds`: the stem
/// rebuilds on every start anyway (compose `build: true`, every docker
/// `build:` stem), which the stale hint says.
pub fn image_result(stem: &str, image: &str, verdict: &Verdict, rebuilds: bool) -> CheckResult {
    use crate::supervisor::stale::{fmt_time, stale_details, stale_hint};
    let id = format!("image.{stem}");
    match verdict {
        Verdict::Fresh {
            image_created,
            newest,
        } => CheckResult::ok(
            &id,
            format!(
                "{image} built {}, inputs unchanged since",
                fmt_time(*image_created)
            ),
        )
        .details(json!({
            "image": image,
            "image_created": chrono::DateTime::<chrono::Utc>::from(*image_created).to_rfc3339(),
            "newest_input": newest.map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
        })),
        Verdict::Stale {
            image_created,
            newest,
            path,
        } => {
            let hint = if rebuilds {
                format!("the next `stems up`/`restart {stem}` rebuilds it (build: true)")
            } else {
                stale_hint(stem)
            };
            CheckResult::warn(
                &id,
                format!(
                    "{image} is older than the checkout: {} modified {}, image built {}",
                    path.display(),
                    fmt_time(*newest),
                    fmt_time(*image_created)
                ),
            )
            .hint(hint)
            .code(ErrorCode::ImageStale)
            .details(stale_details(stem, image, verdict))
        }
        Verdict::NoImage => CheckResult::ok(
            &id,
            format!("{image} is not built yet (the first `up` builds it)"),
        )
        .details(json!({ "image": image })),
        Verdict::Unknown { reason } => {
            CheckResult::ok(&id, format!("{image}: cannot compare ({reason})"))
                .details(json!({ "image": image, "reason": reason }))
        }
    }
}

#[async_trait]
impl Check for ImageCheck {
    fn id(&self) -> String {
        format!("image.{}", self.stem())
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let Some(ws) = cx.workspace() else {
            return Vec::new();
        };
        // An unreachable Docker is `docker.reachable`'s failure.
        let Ok(docker) = cx.docker().await else {
            return Vec::new();
        };
        let (image, context, dockerfile, extras, rebuilds) = match self {
            Self::Compose { stem, build } => {
                let Some(s) = ws.stem(stem) else {
                    return Vec::new();
                };
                let env = crate::supervisor::containers::config_env(
                    ws,
                    s,
                    "doctor",
                    &crate::supervisor::ports::PortBook::default(),
                );
                let Ok(spec) = crate::supervisor::containers::compose_spec(ws, s, "doctor", &env)
                else {
                    return Vec::new();
                };
                let opts = ComposeOptions::new(ws.name.clone(), cx.input.paths.dir.join("compose"));
                let rt = ComposeRuntime::new(docker.clone(), opts);
                let cfg = match rt.service_config(&spec).await {
                    Ok(c) => c,
                    Err(e) => {
                        return vec![CheckResult::from_error(
                            self.id(),
                            CheckStatus::Warn,
                            &runtime_error(e),
                        )];
                    }
                };
                let Some(b) = cfg.build else {
                    // An `image:` service: nothing of ours to compare.
                    return Vec::new();
                };
                let extras = vec![b.dockerfile.clone(), spec.file.clone()];
                (cfg.image, b.context, b.dockerfile, extras, *build)
            }
            Self::Docker {
                stem,
                context,
                dockerfile,
            } => {
                let run_id = cx.state.as_ref().map(|s| s.run_id.clone());
                let image = format!(
                    "stems/{}/{}:{}",
                    ws.name.to_lowercase(),
                    stem.to_lowercase(),
                    run_id.as_deref().unwrap_or("none")
                );
                if run_id.is_none() {
                    return vec![image_result(stem, &image, &Verdict::NoImage, true)];
                }
                (
                    image,
                    context.clone(),
                    dockerfile.clone(),
                    vec![dockerfile.clone()],
                    true,
                )
            }
        };
        let created = match docker.image_facts(&image).await {
            Ok(f) => f.and_then(|f| f.created),
            Err(e) => {
                return vec![CheckResult::from_error(
                    self.id(),
                    CheckStatus::Warn,
                    &runtime_error(e),
                )];
            }
        };
        let verdict = blocking(move || {
            stale::check(
                created,
                &context,
                &dockerfile,
                &extras,
                std::time::SystemTime::now(),
            )
        })
        .await
        .unwrap_or(Verdict::Unknown {
            reason: "the scan was cancelled".into(),
        });
        vec![image_result(self.stem(), &image, &verdict, rebuilds)]
    }
}

// ---------------------------------------------------------------------------
// registry credentials
// ---------------------------------------------------------------------------

/// `docker.credentials.<registry>`: where pulls from each registry the
/// workspace's images come from get their credentials, and whether the
/// credential helpers exist. The helpers are not run (a token refresh can
/// take longer than a check's budget).
struct CredentialsCheck;

#[async_trait]
impl Check for CredentialsCheck {
    fn id(&self) -> String {
        "docker.credentials".into()
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let Some(ws) = cx.workspace() else {
            return Vec::new();
        };
        // (registry, stems pulling from it), in declaration order.
        let mut registries: Vec<(String, Vec<String>)> = Vec::new();
        for stem in ws.stems() {
            let StemRuntime::Docker(d) = &stem.runtime else {
                continue;
            };
            let Some(image) = &d.image else { continue };
            let host = registry_host(image);
            match registries.iter_mut().find(|(h, _)| *h == host) {
                Some((_, stems)) => stems.push(stem.name.clone()),
                None => registries.push((host, vec![stem.name.clone()])),
            }
        }
        let config = cx.input.docker_config.clone();
        let path = cx.input.path.clone();
        let home = cx.input.load.env.get("HOME").map(PathBuf::from);
        blocking(move || {
            let loaded = match &config {
                Some(p) => DockerConfigFile::load(p).map_err(|e| (p.clone(), e)),
                None => Ok(DockerConfigFile::default()),
            };
            let extra = helper_dirs(home.as_deref());
            let find = |name: &str| {
                find_helper(
                    name,
                    path.as_deref().map(std::ffi::OsStr::new),
                    &extra,
                    &stems_runtime::docker::is_executable,
                )
            };
            credential_results(&loaded, &registries, &find)
        })
        .await
        .unwrap_or_default()
    }
}

/// The `docker.credentials.<registry>` results for `registries` (each with
/// the stems pulling from it), given the loaded docker config (or the
/// config file and why it could not be read) and a helper lookup.
pub fn credential_results(
    config: &Result<DockerConfigFile, (PathBuf, String)>,
    registries: &[(String, Vec<String>)],
    find: &dyn Fn(&str) -> Option<PathBuf>,
) -> Vec<CheckResult> {
    let cfg = match config {
        Ok(c) => c,
        Err((path, e)) => {
            return vec![
                CheckResult::fail(
                    "docker.credentials",
                    format!("cannot use the docker config: {e}"),
                )
                .code(ErrorCode::ImagePullFailed)
                .hint(format!("fix or remove {}", path.display()))
                .details(json!({ "config": path })),
            ];
        }
    };
    let path_hint = "If it is installed: the daemon looks helpers up on the PATH of the shell that started it, then next to the docker CLI; restart it (`stems daemon stop`, then `stems daemon start`) from a shell where the helper is on PATH";
    registries
        .iter()
        .map(|(host, stems)| {
            let id = format!("docker.credentials.{host}");
            let base = json!({ "registry": host, "stems": stems });
            let with = |mut d: serde_json::Value, extra: serde_json::Value| {
                if let (Some(d), Some(e)) = (d.as_object_mut(), extra.as_object()) {
                    d.extend(e.clone());
                }
                d
            };
            match cfg.source_for(host) {
                CredentialSource::Helper(h) => match find(&h) {
                    Some(p) => CheckResult::ok(&id, format!("credential helper `{h}` ({})", p.display()))
                        .details(with(base, json!({ "source": "helper", "helper": h, "path": p }))),
                    None => CheckResult::fail(
                        &id,
                        format!("credential helper `docker-credential-{h}` (credHelpers) not found: pulls from {host} fail"),
                    )
                    .code(ErrorCode::ImagePullFailed)
                    .hint(format!("install it (for Artifact Registry: the gcloud SDK). {path_hint}"))
                    .details(with(base, json!({ "source": "helper", "helper": h, "path": null }))),
                },
                CredentialSource::Store(h) => match find(&h) {
                    Some(p) => CheckResult::ok(&id, format!("credential store `{h}` ({})", p.display()))
                        .details(with(base, json!({ "source": "store", "helper": h, "path": p }))),
                    None => CheckResult::warn(
                        &id,
                        format!("credential store `docker-credential-{h}` (credsStore) not found: pulls from {host} are anonymous, so private images fail"),
                    )
                    .hint(format!("remove `credsStore` from the docker config if you no longer use it, or install the helper. {path_hint}"))
                    .details(with(base, json!({ "source": "store", "helper": h, "path": null }))),
                },
                CredentialSource::Inline => CheckResult::ok(&id, "credentials in the docker config (`auths`)")
                    .details(with(base, json!({ "source": "auths" }))),
                CredentialSource::InvalidInline(e) => CheckResult::fail(&id, format!("unusable credentials: {e}"))
                    .code(ErrorCode::ImagePullFailed)
                    .hint(format!("run `docker login {host}` again"))
                    .details(with(base, json!({ "source": "auths" }))),
                CredentialSource::Anonymous => CheckResult::ok(&id, "anonymous (public images only)")
                    .hint(format!("for private images, `docker login {host}` or configure the registry's credential helper"))
                    .details(with(base, json!({ "source": "anonymous" }))),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// requires
// ---------------------------------------------------------------------------

struct RequiresCheck {
    stem: Option<String>,
    dir: PathBuf,
    tool: String,
    req: Requirement,
    /// `from:` in a git codebase not cloned yet: `warn`, not probed (40).
    deferred: bool,
}

#[async_trait]
impl Check for RequiresCheck {
    fn id(&self) -> String {
        match &self.stem {
            Some(s) => format!("requires.{s}.{}", self.tool),
            None => format!("requires.{}", self.tool),
        }
    }
    async fn run(&self, _cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let (tool, req, dir, stem) = (
            self.tool.clone(),
            self.req.clone(),
            self.dir.clone(),
            self.stem.clone(),
        );
        let id = self.id();
        if self.deferred {
            return vec![
                CheckResult::warn(&id, format!("{}: codebase not cloned yet", self.tool))
                    .code(ErrorCode::RequiresNotChecked)
                    .hint("`stems up` clones it; run `stems doctor` again afterwards to check the version")
                    .details(json!({
                        "tool": self.tool, "stem": self.stem, "from": self.req.from(),
                        "required": null, "found": null
                    })),
            ];
        }
        let r = blocking(move || {
            let scope = RequireScope {
                dir: &dir,
                stem: stem.as_deref(),
            };
            check_requirement(&tool, &req, &scope, &mut SystemTools::new())
        })
        .await;
        vec![match r {
            Some(Ok(ok)) => {
                let source = ok
                    .from
                    .as_ref()
                    .map(|f| format!(" (from {f})"))
                    .unwrap_or_default();
                let mut details = json!({
                    "tool": self.tool, "required": ok.required, "found": ok.version.to_string()
                });
                if let Some(o) = details.as_object_mut() {
                    if let Some(f) = &ok.from {
                        o.insert("from".into(), json!(f));
                    }
                    if let Some(s) = &self.stem {
                        o.insert("stem".into(), json!(s));
                    }
                }
                CheckResult::ok(
                    &id,
                    format!(
                        "{} {} satisfies {}{source}",
                        self.tool, ok.version, ok.required
                    ),
                )
                .details(details)
            }
            Some(Err(e)) => CheckResult::from_error(&id, CheckStatus::Fail, &e),
            None => CheckResult::fail(&id, "the version probe panicked"),
        }]
    }
}

// ---------------------------------------------------------------------------
// custom checks (`checks:`, deliverable 48)
// ---------------------------------------------------------------------------

/// A user-defined `checks:` entry: a shell command, exit 0 = ok.
struct CustomCheck {
    id: String,
    name: String,
    spec: stems_config::CustomCheckSpec,
    dir: PathBuf,
    env: Vec<(String, String)>,
}

#[async_trait]
impl Check for CustomCheck {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn timeout(&self) -> Option<std::time::Duration> {
        // The command enforces its own timeout; leave room for the kill.
        Some(self.spec.timeout.as_duration() + std::time::Duration::from_secs(2))
    }
    async fn run(&self, _cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let (command, timeout, dir, env) = (
            self.spec.command.clone(),
            self.spec.timeout.as_duration(),
            self.dir.clone(),
            self.env.clone(),
        );
        let r =
            blocking(move || stems_core::tools::run_check_command(&command, timeout, &dir, &env))
                .await;
        let Some(run) = r else {
            return vec![CheckResult::fail(&self.id, "the check panicked")];
        };
        let details = json!({
            "command": self.spec.command, "exit": run.exit, "tail": run.tail,
        });
        if run.passed() {
            return vec![
                CheckResult::ok(&self.id, format!("`{}` passed", self.name)).details(details),
            ];
        }
        let entry_msg = {
            let base = self
                .spec
                .message
                .clone()
                .unwrap_or_else(|| "check failed".into());
            if run.timed_out {
                format!("{base} (timed out after {}s)", timeout.as_secs_f64())
            } else {
                base
            }
        };
        let mut res = match self.spec.severity {
            stems_config::CheckSeverity::Fail => CheckResult::fail(&self.id, entry_msg),
            stems_config::CheckSeverity::Warn => CheckResult::warn(&self.id, entry_msg),
        }
        .details(details)
        .code(ErrorCode::CheckFailed);
        if let Some(h) = &self.spec.hint {
            res = res.hint(h.clone());
        }
        if self.spec.fix.is_some() {
            res = res.fixable();
        }
        vec![res]
    }
}

// ---------------------------------------------------------------------------
// ports
// ---------------------------------------------------------------------------

/// `(port name, host port)` of `stem`: fixed ports, plus `auto` ports
/// recorded in state.
fn declared_ports(stem: &Stem, state: Option<&StateFile>) -> Vec<(String, u16)> {
    let mut out: Vec<(String, u16)> = stem
        .ports
        .iter()
        .filter_map(|p| match p.port {
            PortRef::Fixed(n) => Some((p.name.clone(), n)),
            PortRef::Auto => None,
        })
        .collect();
    if let Some(r) = state.and_then(|f| f.stems.get(&stem.name)) {
        for p in r.ports.iter().filter(|p| p.auto) {
            if !out.iter().any(|(n, _)| *n == p.name) {
                out.push((p.name.clone(), p.port));
            }
        }
    }
    out
}

struct PortCheck {
    stem: String,
    name: String,
    port: u16,
}

#[async_trait]
impl Check for PortCheck {
    fn id(&self) -> String {
        format!("ports.{}.{}", self.stem, self.name)
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let id = self.id();
        let port = self.port;
        let listeners = blocking(move || {
            os::listeners_on_port(port)
                .into_iter()
                .map(|l| {
                    let cmd = os::command_line(l.pid).unwrap_or_else(|| l.command.clone());
                    (l.pid, os::process_group(l.pid), cmd)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        if listeners.is_empty() {
            return vec![
                CheckResult::ok(&id, format!("port {port} is free"))
                    .details(json!({ "port": port })),
            ];
        }
        // Owned by a recorded stem (this one is fine, another is a clash).
        let owner = |pid: i32, pgid: Option<i32>| -> Option<String> {
            let st = cx.state.as_ref()?;
            st.stems
                .iter()
                .find(|(_, r)| {
                    r.is_alive()
                        && (r.pid == pid
                            || r.pgid == pid
                            || pgid.is_some_and(|g| g == r.pgid)
                            || (r.container_id.is_some() && r.ports.iter().any(|p| p.port == port)))
                })
                .map(|(n, _)| n.clone())
        };
        let (pid, pgid, command) = listeners[0].clone();
        match owner(pid, pgid) {
            Some(s) if s == self.stem => vec![
                CheckResult::ok(&id, format!("port {port} is in use by {s} (pid {pid})"))
                    .details(json!({ "port": port, "pid": pid, "stem": s })),
            ],
            Some(s) => vec![
                CheckResult::warn(
                    &id,
                    format!("port {port} is held by stem {s} (pid {pid}), not {}", self.stem),
                )
                .hint(format!("two stems use port {port}: change one in stems.local.yaml"))
                .code(ErrorCode::PortInUse)
                .details(json!({ "port": port, "pid": pid, "stem": s, "command": command })),
            ],
            None if cx.input.daemon.pid() == Some(pid) => vec![
                CheckResult::warn(&id, format!("port {port} is held by the stems daemon (pid {pid})"))
                    .code(ErrorCode::PortInUse)
                    .details(json!({ "port": port, "pid": pid, "command": command })),
            ],
            None => vec![
                CheckResult::warn(
                    &id,
                    format!("port {port} is held by pid {pid} ({command}), which stems did not start"),
                )
                .hint(format!(
                    "stop that process or change stems.{}.ports in stems.local.yaml; if it is a leftover of {}, `stems doctor --fix` (with --kill-foreign for anything else) kills it",
                    self.stem, self.stem
                ))
                .code(ErrorCode::PortInUse)
                .details(json!({
                    "port": port,
                    "pid": pid,
                    "pgid": pgid,
                    "command": command,
                    "listeners": listeners.iter().map(|(p, _, c)| json!({"pid": p, "command": c})).collect::<Vec<_>>(),
                })),
            ],
        }
    }
}

// ---------------------------------------------------------------------------
// codebases, scripts
// ---------------------------------------------------------------------------

/// `git -C dir <args>` stdout (trimmed), `None` if it fails. Killed when the
/// check times out.
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = stems_runtime::spawn::output(cmd).await.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

struct CodebaseCheck {
    stem: String,
    codebase: Codebase,
    has_build: bool,
}

#[async_trait]
impl Check for CodebaseCheck {
    fn id(&self) -> String {
        format!("codebase.{}", self.stem)
    }
    async fn run(&self, _cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let id = self.id();
        let path = self.codebase.path();
        let git_url = match &self.codebase {
            Codebase::Git { url, .. } => Some(url.clone()),
            Codebase::Local { .. } => None,
        };
        let details = json!({ "path": path, "git": git_url });
        if !path.is_dir() {
            return vec![match &git_url {
                Some(url) => CheckResult::warn(&id, format!("{} is not cloned yet", path.display()))
                    .hint(format!("`stems repos sync` (or `stems up`) clones {url}"))
                    .details(details),
                None => CheckResult::fail(&id, format!("codebase {} does not exist", path.display()))
                    .hint(format!(
                        "create it, or point stems.{}.codebase at the right directory (stems.local.yaml)",
                        self.stem
                    ))
                    .code(ErrorCode::CodebaseNotFound)
                    .details(details),
            }];
        }
        let top = git(path, &["rev-parse", "--show-toplevel"]).await;
        let Some(_top) = top else {
            return vec![match git_url {
                Some(_) => CheckResult::warn(
                    &id,
                    format!("{} exists but is not a git repository", path.display()),
                )
                .hint("move it aside so `stems repos sync` can clone it")
                .details(details),
                None => CheckResult::ok(
                    &id,
                    format!("{} exists (not a git repository)", path.display()),
                )
                .details(details),
            }];
        };
        let branch = git(path, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await
            .unwrap_or_else(|| "?".into());
        if self.has_build {
            let dirty = git(path, &["status", "--porcelain", "--", "."])
                .await
                .is_some_and(|s| !s.is_empty());
            if dirty {
                return vec![
                    CheckResult::warn(
                        &id,
                        format!(
                            "{} has uncommitted changes and a `build` script",
                            path.display()
                        ),
                    )
                    .hint("builds from a dirty tree are not reproducible; commit or stash first")
                    .details(json!({ "path": path, "branch": branch, "dirty": true })),
                ];
            }
        }
        vec![
            CheckResult::ok(&id, format!("{} (git, {branch})", path.display()))
                .details(json!({ "path": path, "branch": branch })),
        ]
    }
}

struct ScriptCheck {
    id: String,
    file: PathBuf,
}

#[async_trait]
impl Check for ScriptCheck {
    fn id(&self) -> String {
        self.id.clone()
    }
    async fn run(&self, _cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let d = json!({ "file": self.file });
        let r = match std::fs::metadata(&self.file) {
            Err(_) => {
                CheckResult::fail(&self.id, format!("{} does not exist", self.file.display()))
                    .hint("create the script or fix its `file:` path")
                    .code(ErrorCode::ScriptNotFound)
                    .details(d)
            }
            Ok(m) if !m.is_file() => {
                CheckResult::fail(&self.id, format!("{} is not a file", self.file.display()))
                    .code(ErrorCode::ScriptNotFound)
                    .details(d)
            }
            Ok(m) if m.permissions().mode() & 0o111 == 0 => CheckResult::warn(
                &self.id,
                format!("{} is not executable", self.file.display()),
            )
            .hint(format!("chmod +x {}", self.file.display()))
            .details(d),
            Ok(_) => {
                CheckResult::ok(&self.id, format!("{} exists", self.file.display())).details(d)
            }
        };
        vec![r]
    }
}

/// `env.<stem>` (38): every `env_files` entry readable (or absent and
/// `required: false`), and no `ENV_SHADOWED`.
struct EnvFilesCheck {
    stem: String,
}

#[async_trait]
impl Check for EnvFilesCheck {
    fn id(&self) -> String {
        format!("env.{}", self.stem)
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let Some(ws) = cx.workspace() else {
            return Vec::new();
        };
        let Some(stem) = ws.stem(&self.stem) else {
            return Vec::new();
        };
        let id = self.id();
        let root = &ws.root;
        let files: Vec<serde_json::Value> = stem
            .env_files
            .iter()
            .map(|f| json!({ "path": f.path, "required": f.required, "exists": f.path.exists() }))
            .collect();
        let errors = stems_core::envfiles::errors(root, stem);
        if let Some(e) = errors.first() {
            let all: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
            let mut r = CheckResult::from_error(&id, CheckStatus::Fail, e);
            r = r.details(json!({ "stem": self.stem, "file": e.details["file"], "files": files, "errors": all }));
            return vec![r];
        }
        let shadows = stems_core::envfiles::shadow_warnings(root, stem);
        if let Some(w) = shadows.first() {
            let keys: Vec<&serde_json::Value> = shadows.iter().map(|w| &w.details["key"]).collect();
            let r = CheckResult::from_error(&id, CheckStatus::Warn, w).details(json!({
                "stem": self.stem,
                "key": w.details["key"],
                "file": w.details["file"],
                "shadows": w.details["shadows"],
                "winner": w.details["winner"],
                "keys": keys,
                "files": files,
            }));
            return vec![r];
        }
        let shown: Vec<String> = stem
            .env_files
            .iter()
            .map(|f| {
                let p = stems_core::envfiles::shown(root, &f.path);
                match (f.required, f.path.exists()) {
                    (false, false) => format!("{p} optional, absent"),
                    (false, true) => format!("{p} optional"),
                    _ => p,
                }
            })
            .collect();
        vec![
            CheckResult::ok(&id, shown.join(", "))
                .details(json!({ "stem": self.stem, "files": files })),
        ]
    }
}

// ---------------------------------------------------------------------------
// overlays, orphans
// ---------------------------------------------------------------------------

/// Is `stem` recorded as running (and alive) in `state`?
pub(super) fn stem_running(state: Option<&StateFile>, stem: &str) -> bool {
    state
        .and_then(|s| s.stems.get(stem))
        .is_some_and(|r| r.is_alive())
}

struct OverlaysCheck {
    stem: String,
}

#[async_trait]
impl Check for OverlaysCheck {
    fn id(&self) -> String {
        format!("overlays.{}", self.stem)
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let id = self.id();
        let recs = cx
            .state
            .as_ref()
            .and_then(|s| s.overlays.get(&self.stem))
            .cloned()
            .unwrap_or_default();
        let running = stem_running(cx.state.as_ref(), &self.stem);
        let mut stale = Vec::new();
        let mut modified = Vec::new();
        let mut listed = Vec::new();
        for r in &recs {
            let status = match ExistingFile::probe(&r.dest) {
                Ok(x) => status_of(r, &x),
                Err(_) => OverlayStatus::Modified,
            };
            let is_stale = !running && !r.keep;
            listed.push(
                json!({ "dest": r.dest, "status": status, "keep": r.keep, "stale": is_stale }),
            );
            if is_stale {
                stale.push(r.dest.display().to_string());
            } else if status == OverlayStatus::Modified {
                modified.push(r.dest.display().to_string());
            }
        }
        let details = json!({ "running": running, "overlays": listed });
        let r = if !stale.is_empty() {
            CheckResult::warn(
                &id,
                format!(
                    "stale overlay{}: {} (recorded, but {} is not running)",
                    if stale.len() == 1 { "" } else { "s" },
                    stale.join(", "),
                    self.stem
                ),
            )
            .hint("`stems doctor --fix` removes unchanged files and forgets the records (modified files are left in place)")
            .fixable()
            .details(details)
        } else if !modified.is_empty() {
            CheckResult::warn(
                &id,
                format!("modified since stems wrote {}: {}", if modified.len() == 1 { "it" } else { "them" }, modified.join(", ")),
            )
            .hint("stems leaves modified overlays in place when the stem stops; delete them yourself if the change is not needed")
            .details(details)
        } else {
            CheckResult::ok(
                &id,
                format!(
                    "{} overlay{} recorded{}",
                    recs.len(),
                    if recs.len() == 1 { "" } else { "s" },
                    if running {
                        ", stem running"
                    } else {
                        " (keep: true)"
                    }
                ),
            )
            .details(details)
        };
        vec![r]
    }
}

/// Process orphans (11's scan) plus, when Docker is needed and reachable,
/// container orphans. The second value is set when Docker was not scanned.
pub(super) async fn scan_orphans(cx: &Arc<DoctorCtx>) -> (Vec<Orphan>, Option<String>) {
    let Some(ws) = cx.workspace() else {
        return (Vec::new(), None);
    };
    let mut ignore = cx.input.ignore_pids.clone();
    ignore.extend(cx.input.daemon.pid());
    let ws2 = ws.clone();
    let state = cx.state.clone();
    let mut found = blocking(move || crate::orphans::scan(&ws2, state.as_ref(), &ignore))
        .await
        .unwrap_or_default();
    let mut skipped = None;
    if cx.needs_docker() {
        match cx.docker().await {
            Ok(d) => {
                let known = cx
                    .state
                    .as_ref()
                    .map(|s| s.stems.values().map(|r| r.adopt_record()).collect())
                    .unwrap_or_default();
                let scope = OrphanScope {
                    workspace: ws.name.clone(),
                    known,
                };
                match d.scan_container_orphans(&scope).await {
                    Ok(c) => found.extend(c.into_iter().map(Orphan::from)),
                    Err(e) => skipped = Some(e.to_string()),
                }
                // Containers of stems-owned compose projects (15); they
                // carry no `stems.*` labels, so nothing is listed twice.
                if cx.needs_compose() {
                    use stems_runtime::Runtime as _;
                    let rt = ComposeRuntime::new(
                        d.clone(),
                        ComposeOptions::new(ws.name.clone(), cx.input.paths.dir.join("compose")),
                    );
                    found.extend(rt.scan_orphans(&scope).await);
                }
            }
            Err(e) => skipped = Some(e.message),
        }
    }
    (found, skipped)
}

struct OrphansCheck;

#[async_trait]
impl Check for OrphansCheck {
    fn id(&self) -> String {
        "orphans".into()
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let (found, skipped) = scan_orphans(&cx).await;
        let note = skipped
            .as_ref()
            .map(|_| " (containers not scanned: Docker is not reachable)")
            .unwrap_or("");
        if found.is_empty() {
            return vec![
                CheckResult::ok("orphans", format!("no orphans{note}"))
                    .details(json!({ "orphans": [], "containers_scanned": skipped.is_none() })),
            ];
        }
        let fixable = found.iter().any(|o| o.matches_start_command);
        let list: Vec<String> = found
            .iter()
            .map(|o| match (o.pid, o.port) {
                (Some(pid), Some(port)) => format!(
                    "pid {pid} on port {port} ({})",
                    o.stem.as_deref().unwrap_or("-")
                ),
                _ => o.command.clone(),
            })
            .collect();
        let mut r = CheckResult::warn(
            "orphans",
            format!(
                "{} orphan{}: {}{note}",
                found.len(),
                if found.len() == 1 { "" } else { "s" },
                list.join("; ")
            ),
        )
        .hint("`stems doctor --fix` kills processes that look like their stem's start command and removes stems-labelled containers; `--kill-foreign` also kills the rest; `stems doctor --orphans` to decide one by one")
        .code(ErrorCode::OrphansFound)
        .details(json!({ "orphans": found, "containers_scanned": skipped.is_none() }));
        r.fixable = fixable;
        vec![r]
    }
}

// ---------------------------------------------------------------------------
// disk, hot reload
// ---------------------------------------------------------------------------

/// Free bytes on the filesystem holding `path` (or its nearest existing ancestor).
pub fn free_bytes(path: &Path) -> Option<u64> {
    let mut p = path;
    while !p.exists() {
        p = p.parent()?;
    }
    let st = nix::sys::statvfs::statvfs(p).ok()?;
    #[allow(clippy::useless_conversion)]
    Some(u64::from(st.blocks_available()) * u64::from(st.fragment_size()))
}

fn human_bytes(n: u64) -> String {
    const GB: f64 = (1u64 << 30) as f64;
    const MB: f64 = (1u64 << 20) as f64;
    if n as f64 >= GB {
        format!("{:.1} GB", n as f64 / GB)
    } else {
        format!("{:.0} MB", n as f64 / MB)
    }
}

struct DiskCheck {
    id: String,
    path: PathBuf,
}

#[async_trait]
impl Check for DiskCheck {
    fn id(&self) -> String {
        self.id.clone()
    }
    async fn run(&self, _cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let path = self.path.clone();
        let free = blocking(move || free_bytes(&path)).await.flatten();
        let d = |free: Option<u64>| json!({ "path": self.path, "free_bytes": free });
        vec![match free {
            None => CheckResult::warn(&self.id, format!("cannot read free space of {}", self.path.display()))
                .details(d(None)),
            Some(f) if f < MIN_FREE_BYTES => CheckResult::warn(
                &self.id,
                format!("only {} free under {}", human_bytes(f), self.path.display()),
            )
            .hint("free some disk space (logs, docker images: `docker system prune`); stems needs at least 1 GB")
            .details(d(Some(f))),
            Some(f) => CheckResult::ok(
                &self.id,
                format!("{} free under {}", human_bytes(f), self.path.display()),
            )
            .details(d(Some(f))),
        }]
    }
}

static HOT_RELOAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[\s/;&|(])(vite|next dev|nodemon|cargo[\s-]watch|air|uvicorn\b.*--reload|flask run.*--reload|webpack\b.*--watch)(?:$|[\s;&|)])",
    )
    .expect("valid hot-reload regex")
});

/// The hot-reloading dev server in `command` (`vite`, `next dev`, `nodemon`,
/// `cargo watch`, `air`, `uvicorn --reload`, `flask run --reload`,
/// `webpack --watch`), if any.
pub fn hot_reload_command(command: &str) -> Option<String> {
    HOT_RELOAD
        .captures(command)
        .and_then(|c| c.get(1))
        .map(|m| {
            m.as_str()
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string()
        })
}

/// Does a `watch` cover the sources a dev server reloads (`src/**` or `**`)?
pub fn watch_overlaps_sources(paths: &[String]) -> bool {
    paths.iter().any(|p| {
        let p = p.trim_start_matches("./");
        p == "**" || p == "**/*" || p == "src" || p.starts_with("src/")
    })
}

/// The start command of `stem` as text (process `command`/`scripts.start`,
/// docker `command`).
fn start_command(stem: &Stem) -> Option<String> {
    match &stem.runtime {
        StemRuntime::Process(_) => crate::supervisor::actor::start_script(stem)
            .ok()
            .map(|(_, s, _)| s),
        StemRuntime::Docker(d) => d.command.as_ref().map(|c| c.join(" ")),
        _ => None,
    }
}

struct HotReloadCheck {
    stem: String,
}

#[async_trait]
impl Check for HotReloadCheck {
    fn id(&self) -> String {
        format!("watch.hot-reload.{}", self.stem)
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let id = self.id();
        let Some(stem) = cx.workspace().and_then(|w| w.stem(&self.stem)) else {
            return Vec::new();
        };
        let cmd = start_command(stem).unwrap_or_default();
        let server = hot_reload_command(&cmd);
        let overlapping: Vec<&String> = stem
            .watch
            .iter()
            .filter(|w| watch_overlaps_sources(&w.paths))
            .flat_map(|w| w.paths.iter())
            .collect();
        vec![match server {
            Some(s) if !overlapping.is_empty() => CheckResult::warn(
                &id,
                format!(
                    "`{s}` already hot-reloads, and a watch on {} restarts {} too",
                    overlapping.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", "),
                    self.stem
                ),
            )
            .hint(format!(
                "remove the watch from stems.{} (or narrow it to files the dev server does not reload, e.g. config), or `stems watch pause {}`",
                self.stem, self.stem
            ))
            .details(json!({ "command": cmd, "server": s, "paths": overlapping })),
            _ => CheckResult::ok(&id, "no overlap between the watch and a hot-reloading dev server")
                .details(json!({ "command": cmd, "server": server })),
        }]
    }
}

// ---------------------------------------------------------------------------
// notifications (34)
// ---------------------------------------------------------------------------

/// Informational: which desktop notification backend the daemon would use.
struct NotificationsCheck;

/// The `notifications` result for `settings` with the backends found on
/// `path` for `os` (pure: golden-tested).
pub fn notifications_result(
    settings: &stems_config::NotificationSettings,
    path: Option<&std::ffi::OsStr>,
    os: &str,
) -> CheckResult {
    use crate::notify::Backend;
    let id = "notifications";
    if !settings.enabled {
        return CheckResult::ok(id, "disabled (notifications.enabled: false)")
            .details(json!({ "enabled": false, "backend": null }));
    }
    if let Some(cmd) = &settings.command {
        return CheckResult::ok(id, format!("custom command `{cmd}`"))
            .details(json!({ "enabled": true, "backend": "command", "command": cmd }));
    }
    match Backend::detect(path, os) {
        Some(b) => CheckResult::ok(id, format!("{} ({})", b.name(), b.path().display()))
            .details(json!({ "enabled": true, "backend": b.name(), "path": b.path() })),
        None => CheckResult::warn(id, "no notification backend found")
            .hint(match os {
                "macos" => "install terminal-notifier (`brew install terminal-notifier`) or make sure /usr/bin is on PATH (osascript); or set notifications.command",
                "linux" => "install libnotify (notify-send); or set notifications.command",
                _ => "desktop notifications need macOS or Linux; set notifications.command to post them another way",
            })
            .details(json!({ "enabled": true, "backend": null, "os": os })),
    }
}

#[async_trait]
impl Check for NotificationsCheck {
    fn id(&self) -> String {
        "notifications".into()
    }
    async fn run(&self, cx: Arc<DoctorCtx>) -> Vec<CheckResult> {
        let Some(ws) = cx.workspace() else {
            return Vec::new();
        };
        let path = cx.input.path.clone();
        vec![notifications_result(
            &ws.notifications,
            path.as_deref().map(std::ffi::OsStr::new),
            std::env::consts::OS,
        )]
    }
}
