//! One actor task per stem. It owns the stem's runtime [`Handle`] and is the
//! only writer of its state; the supervisor talks to it through [`Cmd`]s.
//! Readers (status, the scheduler) look at [`StemCell`] (a mutex-guarded
//! snapshot plus a `watch` of the [`Phase`]).
//!
//! Per start the actor spawns two helper tasks tagged with the start's
//! *generation*: an exit watcher (`runtime.wait`) and the health probe loop
//! (21, [`super::probes`]; a test [`Waiter`] instead waits once). Their
//! results come back as [`Cmd::Exited`] / [`Cmd::Ready`] / [`Cmd::Health`];
//! a result from an older generation is ignored, so a stop or restart never
//! races a stale exit. An exit nobody asked for goes to the restart policy
//! (22, [`super::restart`]); 24's watchdogs use
//! [`StemCell::restart_bypassing_policy`], cascading restarts (FR-LC-9,
//! [`super::cascade`]) [`StemCell::restart_in_cascade`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use stems_api::{EventKind, PortStatus, StemStatus};
use stems_config::{
    Condition, Health, HealthPort, Resolved, ScriptSource, Stem, StemRuntime, StemType,
};
use stems_core::{Error, ErrorCode, StemState};
use stems_runtime::{ExitStatus, Handle, ProcessSpec, Runtime, StartSpec};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use super::Core;
use super::env::{CallEnv, EnvInputs, build_env, render_refs};
use super::ports::check_free;
use super::state;
use super::waiter::WaitTarget;
use crate::events::EventDraft;
use crate::state::{PortRecord, StemRecord};

/// What the watch channel carries: enough for waiters to decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Phase {
    /// Current state.
    pub state: StemState,
    /// Start generation (bumped by every start and stop).
    pub generation: u64,
    /// `healthy`, but `post_start`/`seed` still to run (deliverable 16): the
    /// start sequence is not finished and `condition: seeded` does not hold.
    pub pending: bool,
}

/// Messages to a stem's actor.
pub(crate) enum Cmd {
    /// Start (no-op if running). Replies once spawned (state `starting`) or failed.
    Start {
        ws: Arc<Resolved>,
        actor: String,
        reason: String,
        call: CallEnv,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    /// Stop (SIGTERM → grace → SIGKILL). Replies when stopped.
    Stop {
        grace: Duration,
        actor: String,
        reason: String,
        reply: oneshot::Sender<StopReply>,
    },
    /// The process of `generation` exited.
    Exited { generation: u64, status: ExitStatus },
    /// The readiness wait of `generation` finished.
    Ready {
        generation: u64,
        result: Result<(), Error>,
    },
    /// The health probes of `generation` ask for a transition (21).
    Health {
        generation: u64,
        action: super::probes::Action,
        result: super::probes::ProbeResult,
    },
    /// The restart backoff of `generation` elapsed (22).
    Respawn { generation: u64 },
    /// The stem stayed `unhealthy` for `restart.unhealthy_grace` (22).
    UnhealthyGrace { generation: u64 },
    /// Restart now, bypassing the policy (watchdogs, 24; cascades, FR-LC-9
    /// with the cascade's id).
    ForceRestart {
        actor: String,
        reason: String,
        cascade: Option<String>,
        reply: oneshot::Sender<Result<(), Error>>,
    },
}

/// Outcome of a stop.
#[derive(Debug)]
pub enum StopReply {
    /// Was running, now stopped.
    Stopped,
    /// Nothing was running (or external).
    NotRunning,
    /// The stop failed.
    Failed(Error),
}

/// Mutable facts about a stem (behind the cell's mutex).
pub(crate) struct StemInfo {
    pub state: StemState,
    pub reason: Option<String>,
    pub handle: Option<Handle>,
    pub runtime: Option<Arc<dyn Runtime>>,
    pub ports: Vec<(String, u16)>,
    pub started_at: Option<(Instant, DateTime<Utc>)>,
    /// Taken just before the current attempt's unit was started: the
    /// output tail of an exit-caused failure (36) only shows lines received
    /// after it, never an earlier attempt's. Kept after the exit (the tail
    /// is built once the process state is cleared).
    pub output_since: Option<DateTime<Utc>>,
    pub restarts: u32,
    pub env: BTreeMap<String, String>,
    /// Layer 1 of the current start's environment: the caller's (37);
    /// `None`: the daemon's own. Command health probes use it.
    pub base_env: Option<Arc<BTreeMap<String, String>>>,
    pub error: Option<Error>,
    pub generation: u64,
    pub grace: Duration,
    ready_task: Option<AbortHandle>,
    /// What the running start sequence needs for its scripts (16).
    pub launch: Option<super::hooks::Launch>,
    /// `seed` ran (or its stamp was current) since the last start (16).
    pub seeded: bool,
    /// `post_start`/`seed` still to run (mirrored into [`Phase::pending`]).
    pub pending: bool,
    /// `soft_fail` scripts that failed in this run (41): a healthy stem
    /// with warnings is degraded. Cleared by a stop or a new start.
    pub warnings: Vec<stems_api::ScriptWarning>,
    /// The `build` warning belongs to the next start: its soft-failed
    /// `build` ran in the same `restart --build` (41). Taken by that start.
    pub keep_build_warning: bool,
    /// `restart --build` already ran this stem's `build` in this request:
    /// the start that follows skips its in-sequence `build` step (45), so a
    /// `when: always` build does not run twice. Taken by that start, and
    /// cleared when the request ends.
    pub built_in_request: bool,
    /// Cancels the script currently running for this stem (a stop kills it).
    pub script_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Probe history, failure streak, health transitions (21).
    pub health: super::probes::HealthLog,
    /// What evaluating the outputs needs once the start is ready (26).
    pub outputs_ctx: Option<super::outputs::OutputsCtx>,
    /// Restart policy state: tracker, backoff timer, respawn flags (22).
    pub restart: super::restart::RestartState,
}

/// A stem as seen by the supervisor: shared snapshot + actor mailbox.
pub struct StemCell {
    /// Stem name.
    pub name: String,
    info: Mutex<StemInfo>,
    phase: watch::Sender<Phase>,
    tx: mpsc::UnboundedSender<Cmd>,
}

impl StemCell {
    /// A new cell (state `stopped`) and its actor task.
    pub(crate) fn spawn(core: Arc<Core>, name: &str) -> Arc<StemCell> {
        let (tx, rx) = mpsc::unbounded_channel();
        let cell = Arc::new(StemCell {
            name: name.to_string(),
            info: Mutex::new(StemInfo {
                state: StemState::Stopped,
                reason: None,
                handle: None,
                runtime: None,
                ports: Vec::new(),
                started_at: None,
                output_since: None,
                restarts: 0,
                env: BTreeMap::new(),
                base_env: None,
                error: None,
                generation: 0,
                grace: Duration::from_secs(10),
                ready_task: None,
                launch: None,
                seeded: false,
                pending: false,
                warnings: Vec::new(),
                keep_build_warning: false,
                built_in_request: false,
                script_cancel: None,
                health: Default::default(),
                outputs_ctx: None,
                restart: Default::default(),
            }),
            phase: watch::Sender::new(Phase {
                state: StemState::Stopped,
                generation: 0,
                pending: false,
            }),
            tx,
        });
        tokio::spawn(run(core, cell.clone(), rx));
        cell
    }

    pub(crate) fn info(&self) -> MutexGuard<'_, StemInfo> {
        self.info.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Current state.
    pub fn state(&self) -> StemState {
        self.info().state
    }

    /// Last error.
    pub fn error(&self) -> Option<Error> {
        self.info().error.clone()
    }

    /// Subscribe to phase changes.
    pub fn watch(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    /// Ask the actor to start the stem, in the caller environment and with
    /// the `--pass-env` of its last user start (a start stems performs on
    /// its own: watchdogs, config apply), so `restart.begin` keeps both.
    pub(crate) async fn start(
        &self,
        ws: Arc<Resolved>,
        actor: &str,
        reason: &str,
    ) -> Result<(), Error> {
        let call = self.info().restart.call_env();
        self.start_with(ws, actor, reason, call).await
    }

    /// Ask the actor to start the stem in `call`'s environment (37).
    pub(crate) async fn start_with(
        &self,
        ws: Arc<Resolved>,
        actor: &str,
        reason: &str,
        call: CallEnv,
    ) -> Result<(), Error> {
        let (reply, rx) = oneshot::channel();
        self.send(Cmd::Start {
            ws,
            actor: actor.into(),
            reason: reason.into(),
            call,
            reply,
        });
        rx.await
            .unwrap_or_else(|_| Err(Error::internal("stem actor went away")))
    }

    /// Ask the actor to stop the stem.
    pub(crate) async fn stop(&self, grace: Duration, actor: &str, reason: &str) -> StopReply {
        // A script of the start sequence (setup/seed) would hold the actor:
        // kill it so the stop is handled now (16).
        if let Some(t) = self.info().script_cancel.take() {
            t.cancel();
        }
        let (reply, rx) = oneshot::channel();
        self.send(Cmd::Stop {
            grace,
            actor: actor.into(),
            reason: reason.into(),
            reply,
        });
        rx.await
            .unwrap_or_else(|_| StopReply::Failed(Error::internal("stem actor went away")))
    }

    pub(crate) fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// Restart the stem now, bypassing the restart policy: not counted
    /// against `restart.max`, no backoff (`stem.restarting` with `attempt:
    /// 0`, `counted: false`). The entry point for watchdogs (24). Replies
    /// once the old unit is stopped and the restart is scheduled; refused
    /// (`USAGE`) when the stem does not run.
    pub async fn restart_bypassing_policy(&self, actor: &str, reason: &str) -> Result<(), Error> {
        let (reply, rx) = oneshot::channel();
        self.send(Cmd::ForceRestart {
            actor: actor.into(),
            reason: reason.into(),
            cascade: None,
            reply,
        });
        rx.await
            .unwrap_or_else(|_| Err(Error::internal("stem actor went away")))
    }

    /// [`Self::restart_bypassing_policy`] as a dependant of the cascading
    /// restart `cascade` (FR-LC-9): `stem.restarting` carries `cascade: id`,
    /// and a crash during it never starts a cascade of its own.
    pub async fn restart_in_cascade(
        &self,
        actor: &str,
        reason: &str,
        cascade: &str,
    ) -> Result<(), Error> {
        let (reply, rx) = oneshot::channel();
        self.send(Cmd::ForceRestart {
            actor: actor.into(),
            reason: reason.into(),
            cascade: Some(cascade.into()),
            reply,
        });
        rx.await
            .unwrap_or_else(|_| Err(Error::internal("stem actor went away")))
    }

    /// Remember the workspace an adopted unit belongs to, so the restart
    /// policy applies to it (crash recovery, `adopt_orphans`).
    pub(crate) fn remember_workspace(&self, ws: &Arc<Resolved>) {
        if let Some(stem) = ws.workspace.stem(&self.name) {
            self.info().restart.adopted(ws, stem);
        }
    }

    /// Remember the task to abort on the next stop/exit (readiness wait or
    /// probe loop).
    pub(crate) fn set_ready_task(&self, task: AbortHandle) {
        self.info().ready_task = Some(task);
    }

    /// Abort the readiness wait / probe loop without a new generation (33:
    /// a reloaded health check restarts the prober of a running stem).
    pub(crate) fn abort_ready_task(&self) {
        if let Some(t) = self.info().ready_task.take() {
            t.abort();
        }
    }

    /// Move to `to`, emitting `stem.state`. Illegal transitions (a bug) are
    /// logged and refused.
    pub(crate) fn transition(
        &self,
        core: &Core,
        to: StemState,
        reason: impl Into<String>,
        actor: &str,
        data: Value,
    ) -> bool {
        let reason = reason.into();
        let (from, generation, pid, pending) = {
            let mut info = self.info();
            let from = info.state;
            if from == to {
                info.reason = Some(reason);
                return false;
            }
            if !state::allowed(from, to) {
                tracing::error!(stem = %self.name, %from, %to, "illegal state transition refused");
                return false;
            }
            info.state = to;
            info.reason = Some(reason.clone());
            // A stop ends the run its soft-failure warnings belong to (41).
            if to == StemState::Stopped {
                info.warnings.clear();
            }
            // Outputs live only while the stem runs (26).
            super::outputs::on_transition(core, &self.name, to);
            // Watchdogs stop with the stem (24).
            super::watch::on_transition(core, &self.name, to);
            // Healthy uptime and the `on_unhealthy` timer (22).
            let generation = info.generation;
            info.restart.observe(to, generation, &self.tx);
            (
                from,
                info.generation,
                info.handle.as_ref().map(Handle::pid),
                info.pending,
            )
        };
        let mut data = match data {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        data.entry("pid").or_insert(json!(pid));
        core.events.emit(
            EventDraft::new(EventKind::STEM_STATE, actor)
                .stem(&self.name)
                .transition(from.as_str(), to.as_str())
                .reason(reason)
                .data(Value::Object(data)),
        );
        self.phase.send_replace(Phase {
            state: to,
            generation,
            pending,
        });
        self.persist(core);
        true
    }

    /// Put this stem's record in the state store (deliverable 11): a
    /// record while a unit is attached, none otherwise. Fields owned by other
    /// deliverables (overlays, log file) are kept by the store. Memory only:
    /// the store's writer thread brings the file up to date, and whoever
    /// needs it there first awaits [`StateStore::flushed`](crate::state::StateStore::flushed).
    pub(crate) fn persist(&self, core: &Core) {
        let Some(store) = &core.state else { return };
        let rec = {
            let info = self.info();
            info.handle.as_ref().map(|h| StemRecord {
                pid: h.pid(),
                pgid: h.pgid(),
                start_time: h.start_time(),
                // Docker/compose stems (14/15): adoption verifies it.
                container_id: h.container_id().map(str::to_string),
                ports: info
                    .ports
                    .iter()
                    .map(|(n, p)| PortRecord {
                        name: n.clone(),
                        port: *p,
                        auto: core.ports.allocated(&self.name, n) == Some(*p),
                    })
                    .collect(),
                overlays: Vec::new(),
                state: info.state,
                started_at: info.started_at.map_or_else(Utc::now, |(_, t)| t),
                log_file: None,
            })
        };
        store.set_stem(&self.name, rec);
    }

    /// Re-publish the phase (e.g. `pending` cleared without a state change).
    pub(crate) fn notify(&self) {
        let info = self.info();
        let phase = Phase {
            state: info.state,
            generation: info.generation,
            pending: info.pending,
        };
        drop(info);
        self.phase.send_replace(phase);
    }

    pub(crate) fn bump_generation(&self) -> u64 {
        let mut info = self.info();
        info.generation += 1;
        if let Some(t) = info.ready_task.take() {
            t.abort();
        }
        info.generation
    }

    pub(crate) fn fail(&self, core: &Core, e: Error, actor: &str) {
        {
            let mut info = self.info();
            info.error = Some(e.clone());
            info.pending = false;
        }
        let data = json!({ "error": e });
        self.transition(core, StemState::Failed, e.message.clone(), actor, data);
    }

    pub(crate) fn clear_process(&self) -> Option<(Handle, Arc<dyn Runtime>)> {
        let mut info = self.info();
        info.started_at = None;
        match (info.handle.take(), info.runtime.take()) {
            (Some(h), Some(r)) => Some((h, r)),
            _ => None,
        }
    }

    /// The `status` view of this stem; `verbose` (`status -v`) adds the
    /// env, redacted by the workspace's [`Redactor`](stems_core::redact::Redactor)
    /// and for secret outputs (47).
    pub fn status(
        &self,
        stem: &Stem,
        core: &Core,
        verbose: Option<&stems_core::redact::Redactor>,
    ) -> StemStatus {
        let info = self.info();
        let running = info.handle.is_some();
        let ports = stem
            .ports
            .iter()
            .map(|p| {
                let auto = matches!(p.port, stems_config::PortRef::Auto);
                let port = info
                    .ports
                    .iter()
                    .find(|(n, _)| *n == p.name)
                    .map(|(_, v)| *v)
                    .or_else(|| match p.port {
                        stems_config::PortRef::Fixed(n) => Some(n),
                        stems_config::PortRef::Auto => core.ports.allocated(&stem.name, &p.name),
                    });
                PortStatus {
                    name: p.name.clone(),
                    port,
                    auto,
                }
            })
            .collect();
        StemStatus {
            name: stem.name.clone(),
            kind: stem.kind().to_string(),
            state: info.state,
            glyph: info.state.glyph(false),
            reason: info.reason.clone(),
            enabled: true,
            pid: info.handle.as_ref().map(Handle::pid),
            pgid: info.handle.as_ref().map(Handle::pgid),
            ports,
            uptime_s: info.started_at.map(|(i, _)| i.elapsed().as_secs()),
            started_at: info.started_at.map(|(_, t)| t),
            restarts: info.restarts,
            restarts_in_window: info.restart.in_window(Instant::now()),
            seeded: info.seeded,
            degraded: false,
            warnings: info.warnings.clone(),
            health: info.health.status(Instant::now()),
            metrics: None,
            error: info.error.clone(),
            env: verbose.filter(|_| running).map(|names| {
                let mut env = info.env.clone();
                super::outputs::redact_env_with(core, stem, &mut env, Some(names));
                env
            }),
            env_stale: Vec::new(),
            outputs: super::outputs::shown(core, &stem.name),
            watch: core.watch.summary(stem),
            variant: stem.variant.clone(),
            cascade: core.cascade.of(&stem.name),
        }
    }
}

/// The actor loop.
async fn run(core: Arc<Core>, cell: Arc<StemCell>, mut rx: mpsc::UnboundedReceiver<Cmd>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Start {
                ws,
                actor,
                reason,
                call,
                reply,
            } => {
                let r = start(&core, &cell, &ws, &actor, &reason, &call).await;
                let _ = reply.send(r);
            }
            Cmd::Stop {
                grace,
                actor,
                reason,
                reply,
            } => {
                let r = stop(&core, &cell, grace, &actor, &reason).await;
                let _ = reply.send(r);
            }
            Cmd::Exited { generation, status } => on_exit(&core, &cell, generation, status).await,
            Cmd::Ready { generation, result } => on_ready(&core, &cell, generation, result).await,
            Cmd::Health {
                generation,
                action,
                result,
            } => super::probes::on_health(&core, &cell, generation, action, result).await,
            Cmd::Respawn { generation } => {
                super::restart::respawn(&core, &cell, generation).await;
            }
            Cmd::UnhealthyGrace { generation } => {
                super::restart::on_unhealthy_grace(&core, &cell, generation).await;
            }
            Cmd::ForceRestart {
                actor,
                reason,
                cascade,
                reply,
            } => {
                let r =
                    super::restart::bypass(&core, &cell, &actor, &reason, cascade.as_deref()).await;
                let _ = reply.send(r);
            }
        }
    }
}

async fn start(
    core: &Arc<Core>,
    cell: &Arc<StemCell>,
    ws: &Arc<Resolved>,
    actor: &str,
    reason: &str,
    call: &CallEnv,
) -> Result<(), Error> {
    let Some(stem) = ws.workspace.stem(&cell.name) else {
        return Err(Error::new(
            ErrorCode::UnknownStem,
            format!("stem `{}` does not exist", cell.name),
        ));
    };
    let current = cell.state();
    if stem.kind() == StemType::External {
        if current == StemState::Stopped {
            // The external runtime spawns nothing; its handle is not kept
            // (nothing to stop, persist or adopt). With a health check the
            // probes drive `unknown ⇄ healthy/unhealthy` (21).
            // Outputs of an external stem: evaluated when monitoring starts (26).
            if let Err(e) = super::outputs::for_external(core, ws, stem, actor).await {
                cell.fail(core, e.clone(), actor);
                return Err(e);
            }
            let rt = core.runtimes.get(StemType::External)?;
            let handle = rt
                .start(&StartSpec::External {
                    stem: stem.name.clone(),
                })
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let reason = if stem.health.is_some() {
                "external: monitored, not managed by stems"
            } else {
                "external: not managed by stems (no health check)"
            };
            cell.transition(core, StemState::Unknown, reason, actor, json!({}));
            super::probes::start_external(core, cell, ws, stem, rt, handle);
        }
        return Ok(());
    }
    if current.is_running() {
        return Ok(());
    }
    cell.info().grace = stem.stop_grace.as_duration();
    // A user start: fresh restart window and backoff (22).
    cell.info().restart.begin(ws, stem, call);
    // `ENV_SHADOWED`, once per user start: logged, and on the start's
    // result (`UpResult.warnings`).
    super::env::warn_shadowed(core, &ws.workspace.root, stem);
    // A git codebase whose managed clone is missing is cloned first (20).
    let repo_ctx = crate::repos::RepoCtx::for_core(core, actor);
    if let Err(e) =
        crate::repos::ensure_clone(stem, &crate::repos::SyncOptions::default(), &repo_ctx).await
    {
        cell.fail(core, e.clone(), actor);
        return Err(e);
    }
    // Watchdogs start with the start (after a clone, before `setup`), so
    // edits during a slow start count (24).
    super::watch::on_start(core, ws, stem);
    // setup (when its stamp changed) and pre_start (16).
    super::hooks::before_start(core, cell, ws, stem, actor, call).await?;
    cell.transition(core, StemState::Starting, reason, actor, json!({}));
    match spawn(core, cell, ws, stem, call).await {
        Ok(()) => Ok(()),
        Err(e) => {
            cell.fail(core, e.clone(), actor);
            Err(e)
        }
    }
}

/// The start command of a process stem: `command`, else `scripts.start`.
pub(crate) fn start_script(stem: &Stem) -> Result<(String, String, std::path::PathBuf), Error> {
    let StemRuntime::Process(p) = &stem.runtime else {
        return Err(Error::internal(format!(
            "`{}` is not a process stem",
            stem.name
        )));
    };
    let script = match (&p.command, stem.scripts.get("start").map(|s| &s.source)) {
        (Some(c), _) => c.clone(),
        (None, Some(ScriptSource::Command(c))) => c.clone(),
        (None, Some(ScriptSource::File(f))) => {
            format!("exec '{}'", f.display().to_string().replace('\'', "'\\''"))
        }
        (None, None) => {
            return Err(Error::new(
                ErrorCode::StartFailed,
                format!("`{}` has no `command` and no `scripts.start`", stem.name),
            )
            .with_hint(format!(
                "add `command:` or `scripts.start` to `stems.{}`",
                stem.name
            )));
        }
    };
    Ok((p.shell.clone(), script, p.cwd.clone()))
}

fn port_of_url(url: &str) -> Option<u16> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next()?;
    let (_, port) = authority.rsplit_once(':')?;
    port.parse().ok()
}

pub(crate) async fn spawn(
    core: &Arc<Core>,
    cell: &Arc<StemCell>,
    ws: &Arc<Resolved>,
    stem: &Stem,
    call: &CallEnv,
) -> Result<(), Error> {
    let runtime = core.runtimes.get(stem.kind())?;
    let workspace = &ws.workspace;
    let mut allocated = Vec::new();

    // Ports: fixed ones must be free; auto ones are allocated (sticky).
    let mut ports = Vec::new();
    for p in &stem.ports {
        let hp = core.ports.host_port(&stem.name, p)?;
        if hp.newly_allocated {
            allocated.push((stem.name.clone(), p.name.clone(), hp.port));
        }
        ports.push((p.name.clone(), hp.port));
    }
    let checks = ports.clone();
    let name = stem.name.clone();
    tokio::task::spawn_blocking(move || {
        checks
            .iter()
            .try_for_each(|(n, port)| check_free(&name, n, *port))
    })
    .await
    .map_err(|e| Error::internal(e.to_string()))??;

    let env = build_env(
        workspace,
        stem,
        &EnvInputs {
            base: call.base(&core.base_env),
            pass_env: &call.pass,
            run_id: &core.run_id,
            ports: &core.ports,
            outputs: Some(&core.outputs),
            strict_outputs: true,
        },
        &mut allocated,
    )?;
    let outputs_ctx = super::outputs::OutputsCtx {
        ws: ws.clone(),
        env: env.full.clone(),
        actor: cell
            .info()
            .launch
            .as_ref()
            .map_or_else(|| stems_api::DAEMON_ACTOR.to_string(), |l| l.actor.clone()),
    };
    let mut lookup =
        |n: &str, p: Option<&str>| core.ports.resolve_ref(workspace, n, p, &mut allocated);
    let health: Option<Health> = stem.health.clone().map(|mut h| {
        h.url = h.url.map(|u| render_refs(&u, &stem.name, &mut lookup));
        if let Some(HealthPort::Deferred(s)) = &h.port {
            let r = render_refs(s, &stem.name, &mut lookup);
            h.port = Some(match r.trim().parse() {
                Ok(n) => HealthPort::Number(n),
                Err(_) => HealthPort::Deferred(r),
            });
        }
        h
    });
    for (s, n, p) in &allocated {
        core.events.emit(
            EventDraft::new(EventKind::STEM_PORT_ALLOCATED, stems_api::DAEMON_ACTOR)
                .stem(s)
                .data(json!({ "port": p, "name": n })),
        );
    }
    let probe_port = health
        .as_ref()
        .and_then(|h| match &h.port {
            Some(HealthPort::Number(n)) => Some(*n),
            _ => h.url.as_deref().and_then(port_of_url),
        })
        .or_else(|| ports.first().map(|(_, p)| *p));

    // Before the unit starts (its first lines may be read before `start`
    // returns): the lower bound of this attempt's output tail (36).
    cell.info().output_since = Some(Utc::now());
    let handle = if matches!(stem.kind(), StemType::Docker | StemType::Compose) {
        // Containers (14/15): spec from config, errors mapped to §7.5.
        let spec =
            super::containers::start_spec(core, workspace, stem, &env.own, &env.full, &ports)?;
        super::containers::start(core, &stem.name, stem.kind(), &runtime, &spec).await?
    } else {
        let (shell, script, cwd) = start_script(stem)?;
        let spec = StartSpec::Process(ProcessSpec {
            command: shell,
            args: vec!["-c".into(), script],
            shell: false,
            cwd,
            env: env.full,
            clear_env: true,
        });
        runtime.start(&spec).await.map_err(|e| {
            Error::new(
                ErrorCode::StartFailed,
                format!("cannot start `{}`: {e}", stem.name),
            )
            .with_hint("check the stem's `command`/`scripts.start`, `shell` and `cwd`")
            .with_details(json!({ "stem": stem.name }))
        })?
    };

    let generation = {
        let mut info = cell.info();
        info.generation += 1;
        info.handle = Some(handle.clone());
        info.runtime = Some(runtime.clone());
        info.ports = ports;
        info.started_at = Some((Instant::now(), Utc::now()));
        info.env = env.own;
        info.base_env = call.caller.clone();
        info.error = None;
        info.outputs_ctx = (!stem.outputs.is_empty()).then_some(outputs_ctx);
        info.generation
    };
    cell.phase.send_replace(Phase {
        state: StemState::Starting,
        generation,
        pending: false,
    });
    cell.persist(core);
    core.sink.attach(&stem.name, runtime.output_stream(&handle));
    super::containers::watch_health(core, cell, runtime.clone(), handle.clone(), generation);

    // Exit watcher.
    let (tx, rt, h) = (cell.tx.clone(), runtime.clone(), handle.clone());
    tokio::spawn(async move {
        let status = rt.wait(&h).await.unwrap_or(ExitStatus::UNKNOWN);
        let _ = tx.send(Cmd::Exited { generation, status });
    });
    // The record of the new unit (pid, pgid, start time, ports) is on disk
    // before the start goes on to readiness: a daemon killed after this
    // point leaves a unit its successor adopts (`docs/recovery.md`). The
    // store's writer thread does the I/O; starts in flight share its writes.
    if let Some(store) = &core.state {
        store.flushed().await;
    }
    // Readiness.
    let target = WaitTarget {
        stem: stem.name.clone(),
        runtime,
        handle,
        health,
        probe_port,
    };
    if core.waiter.probes() {
        // Health probes (21): readiness, then healthy ⇄ unhealthy.
        super::probes::start(core, cell, ws, stem, &target, generation);
        return Ok(());
    }
    let (tx, waiter) = (cell.tx.clone(), core.waiter.clone());
    let task = tokio::spawn(async move {
        let result = waiter.wait_condition(&target, Condition::Healthy).await;
        let _ = tx.send(Cmd::Ready { generation, result });
    });
    cell.info().ready_task = Some(task.abort_handle());
    Ok(())
}

/// Install a unit re-attached after a daemon restart, or an adopted orphan
/// (deliverable 11): `stopped → healthy` (reason `adopted`), event
/// `stem.adopted {pid, pgid}`, and an exit watcher. The unit has no output
/// stream (`OutputSink::attach` gets `None`).
pub(crate) fn adopt(
    core: &Arc<Core>,
    cell: &Arc<StemCell>,
    runtime: Arc<dyn Runtime>,
    handle: Handle,
    rec: &StemRecord,
    grace: Duration,
    actor: &str,
) {
    if cell.state() == StemState::Failed {
        cell.transition(core, StemState::Stopped, "adopting", actor, json!({}));
    }
    let age = (Utc::now() - rec.started_at).to_std().unwrap_or_default();
    let generation = {
        let mut info = cell.info();
        info.generation += 1;
        info.handle = Some(handle.clone());
        info.runtime = Some(runtime.clone());
        info.ports = rec.ports.iter().map(|p| (p.name.clone(), p.port)).collect();
        info.started_at = Some((
            Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
            rec.started_at,
        ));
        info.env = BTreeMap::new();
        info.error = None;
        info.grace = grace;
        info.launch = None;
        info.pending = false;
        info.generation
    };
    core.events.emit(
        EventDraft::new(EventKind::STEM_ADOPTED, actor)
            .stem(&cell.name)
            .data(json!({
                "pid": handle.pid(),
                "pgid": handle.pgid(),
                "started_at": rec.started_at,
                "container_id": handle.container_id(),
            })),
    );
    cell.transition(
        core,
        StemState::Healthy,
        "adopted",
        actor,
        json!({ "adopted": true }),
    );
    cell.persist(core);
    core.sink.attach(&cell.name, runtime.output_stream(&handle));
    super::containers::watch_health(core, cell, runtime.clone(), handle.clone(), generation);
    let tx = cell.tx.clone();
    tokio::spawn(async move {
        let status = runtime.wait(&handle).await.unwrap_or(ExitStatus::UNKNOWN);
        let _ = tx.send(Cmd::Exited { generation, status });
    });
}

pub(crate) async fn on_ready(
    core: &Arc<Core>,
    cell: &Arc<StemCell>,
    generation: u64,
    r: Result<(), Error>,
) {
    {
        let info = cell.info();
        if info.generation != generation || info.state != StemState::Starting {
            return;
        }
    }
    match r {
        Ok(()) => {
            // Outputs first (26): `healthy` (what `condition: healthy`
            // dependants wait for) only once they are evaluated.
            if !super::outputs::on_ready(core, cell, generation).await {
                return;
            }
            // post_start and seed follow `healthy` (16); `pending` keeps the
            // scheduler (and `condition: seeded`) waiting for them.
            let more = super::hooks::has_after_ready(cell);
            cell.info().pending = more;
            if cell.transition(
                core,
                StemState::Healthy,
                "health check passed",
                stems_api::DAEMON_ACTOR,
                json!({}),
            ) {
                // A plain healthy stem shows no reason in `status`.
                cell.info().reason = None;
            }
            if more {
                super::hooks::after_ready(core, cell, generation).await;
            }
        }
        Err(e) => {
            cell.bump_generation();
            if let Some((h, rt)) = cell.clear_process() {
                let grace = cell.info().grace;
                if let Err(err) = rt.stop(&h, grace).await {
                    tracing::warn!(stem = %cell.name, error = %err, "stopping a stem that failed to become ready");
                }
                rt.release(&h);
            }
            cell.fail(core, e, stems_api::DAEMON_ACTOR);
        }
    }
}

async fn on_exit(core: &Arc<Core>, cell: &Arc<StemCell>, generation: u64, status: ExitStatus) {
    let (state, pid) = {
        let info = cell.info();
        if info.generation != generation {
            return;
        }
        (info.state, info.handle.as_ref().map(Handle::pid))
    };
    if !state.is_running() || state == StemState::Stopping {
        return;
    }
    core.events.emit(
        EventDraft::new(EventKind::PROCESS_EXITED, stems_api::DAEMON_ACTOR)
            .stem(&cell.name)
            .data(json!({ "pid": pid, "code": status.code, "signal": status.signal })),
    );
    cell.bump_generation();
    // The restart policy decides (22): restart with backoff, give up,
    // `stopped` or `failed`. A user stop never gets here (it bumped the
    // generation before signalling), so the intent is always a crash.
    let unit = cell.clear_process();
    // Let the dying attempt's output reach the log ring first, so a failure
    // can carry its last lines (36).
    super::tail::settle(core, &cell.name).await;
    super::restart::on_exit(core, cell, state, status, unit).await;
}

async fn stop(
    core: &Arc<Core>,
    cell: &Arc<StemCell>,
    grace: Duration,
    actor: &str,
    reason: &str,
) -> StopReply {
    let state = cell.state();
    let running = cell.info().handle.is_some();
    if !running {
        // Waiting for a policy restart (22): cancel it, `stopped`.
        if cell.info().restart.cancel_backoff() {
            cell.bump_generation();
            cell.transition(core, StemState::Stopping, reason, actor, json!({}));
            super::overlays::cleanup(core, &cell.name, actor);
            cell.transition(core, StemState::Stopped, reason, actor, json!({}));
            return StopReply::Stopped;
        }
        if state == StemState::Failed {
            cell.transition(core, StemState::Stopped, reason, actor, json!({}));
        }
        // Overlays left by a failed or exited start (18).
        super::overlays::cleanup(core, &cell.name, actor);
        return StopReply::NotRunning;
    }
    cell.bump_generation();
    cell.transition(core, StemState::Stopping, reason, actor, json!({}));
    let Some((h, rt)) = cell.clear_process() else {
        cell.transition(core, StemState::Stopped, reason, actor, json!({}));
        return StopReply::Stopped;
    };
    let pid = h.pid();
    // pre_stop, the custom `stop` script (else SIGTERM), post_stop (16).
    super::hooks::pre_stop(core, cell, actor).await;
    let outcome = super::hooks::stop_unit(core, cell, &h, &rt, grace, actor).await;
    // Containers (14/15): removed on `down`, kept on `stop`/`restart`.
    super::containers::after_stop(core, &cell.name, &h, reason).await;
    rt.release(&h);
    super::hooks::post_stop(core, cell, actor).await;
    // Remove the overlays stems wrote (unless modified or `keep`) (18).
    super::overlays::cleanup(core, &cell.name, actor);
    match outcome {
        Ok(o) => {
            cell.transition(
                core,
                StemState::Stopped,
                reason,
                actor,
                json!({ "pid": pid, "outcome": o }),
            );
            StopReply::Stopped
        }
        Err(e) => {
            let err = Error::internal(format!("stopping `{}` failed: {e}", cell.name));
            cell.fail(core, err.clone(), actor);
            StopReply::Failed(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_ports() {
        assert_eq!(port_of_url("http://localhost:8080/healthz"), Some(8080));
        assert_eq!(port_of_url("http://[::1]:81/x"), Some(81));
        assert_eq!(port_of_url("https://httpbin.org/get"), None);
        assert_eq!(port_of_url("localhost:9"), Some(9));
    }
}
