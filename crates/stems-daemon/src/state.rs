//! The durable state file (FR-CR-1, deliverable 11): what the daemon runs,
//! so a new daemon can adopt it after a crash (`docs/recovery.md`).
//!
//! `<home>/<ws-hash>/state.json` ([`DaemonPaths::state`](crate::DaemonPaths)):
//!
//! ```json
//! { "version": 1, "run_id": "<ULID>", "daemon": { "pid": 1, "start_time": 1 },
//!   "stems": { "<name>": { "pid", "pgid", "start_time", "container_id",
//!              "ports": [{"name", "port", "auto"}], "overlays": [OverlayRecord],
//!              "state", "started_at", "log_file" } },
//!   "stamps": { "<stem>": { "<script>": Stamp } },
//!   "overlays": { "<stem>": [OverlayRecord] } }
//! ```
//!
//! [`StateStore`] keeps the current [`StateFile`] in memory; that is what the
//! daemon reads. The file follows it, written by one dedicated thread:
//!
//! * A mutation changes memory under the store's mutex, marks it dirty,
//!   wakes the writer and returns. It does no I/O, and the mutex is never
//!   held across file I/O, so a state transition costs microseconds however
//!   slow the disk is.
//! * The writer starts as soon as it is woken (no debounce): it serialises
//!   the latest state under the mutex, releases it, and replaces the file
//!   atomically (temp file in the same directory, `fsync`, `rename`, `fsync`
//!   of the directory). Changes that arrive during a write are covered by
//!   exactly one following write, so a burst of N changes costs a handful of
//!   writes and the file is never behind memory by more than the write in
//!   flight plus one.
//! * [`StateStore::flush`] / [`StateStore::flushed`] are barriers: they
//!   return once the state as of the call is on disk. The daemon uses them
//!   where the file must be current before something observable happens:
//!   the record of a freshly spawned or adopted unit (before its start
//!   proceeds), an overlay record (before the overlay file is written), the
//!   end of crash recovery, the reply of every state-changing RPC, and
//!   shutdown (before the workspace lock is released).
//!
//! A reader — or a daemon started after `kill -9` — therefore sees a
//! complete document, the previous or the next one, never a torn one; after
//! a crash it may miss the last transitions that needed no barrier (a
//! `state` field, a stamp, the removal of a stopped stem's record), which
//! recovery tolerates (`docs/recovery.md`). A leftover temp file is ignored.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use stems_core::StemState;
use stems_core::overlays::OverlayRecord;
use stems_core::stamps::StampStore;
use stems_runtime::os::StartTime;
use stems_runtime::{AdoptRecord, os};
use tokio::sync::watch;

/// Schema version of `state.json`.
pub const STATE_VERSION: u32 = 1;

/// The daemon that wrote the file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRecord {
    /// Daemon pid.
    pub pid: u32,
    /// Its start time (see [`StartTime`]).
    pub start_time: u64,
}

/// One host port of a running stem.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortRecord {
    /// Port name.
    pub name: String,
    /// Host port.
    pub port: u16,
    /// Allocated for `port: auto` (restored as sticky on adoption).
    pub auto: bool,
}

/// A running stem, as persisted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StemRecord {
    /// Leader pid.
    pub pid: i32,
    /// Process group (signals go to `-pgid`).
    pub pgid: i32,
    /// Leader start time (pid-reuse defence).
    pub start_time: StartTime,
    /// Container id (docker/compose stems, deliverable 14).
    #[serde(default)]
    pub container_id: Option<String>,
    /// Host ports.
    #[serde(default)]
    pub ports: Vec<PortRecord>,
    /// Materialised overlays (deliverable 18).
    #[serde(default)]
    pub overlays: Vec<OverlayRecord>,
    /// Last known state.
    pub state: StemState,
    /// When it was started.
    pub started_at: DateTime<Utc>,
    /// Where its output is logged (deliverable 12), so adopted stems keep their history.
    #[serde(default)]
    pub log_file: Option<PathBuf>,
}

impl StemRecord {
    /// What the runtime needs to verify and re-attach.
    pub fn adopt_record(&self) -> AdoptRecord {
        AdoptRecord {
            pid: self.pid,
            pgid: self.pgid,
            start_time: self.start_time,
            container_id: self.container_id.clone(),
        }
    }

    /// Alive and still the same process (pid + start time)? Containers are
    /// verified by their runtime (14), so they count as alive here.
    pub fn is_alive(&self) -> bool {
        self.container_id.is_some() || os::is_alive(self.pid, self.start_time)
    }
}

/// The whole document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    /// [`STATE_VERSION`].
    pub version: u32,
    /// The run (a ULID) that wrote it.
    pub run_id: String,
    /// The daemon that wrote it.
    pub daemon: DaemonRecord,
    /// Running stems by name.
    #[serde(default)]
    pub stems: BTreeMap<String, StemRecord>,
    /// Script stamps (deliverable 16); carried over from run to run.
    #[serde(default)]
    pub stamps: StampStore,
    /// The last [`SCRIPT_RUNS_KEPT`] script runs, oldest first (deliverable 16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_runs: Vec<ScriptRun>,
    /// Overlays stems materialised, by stem (deliverable 18). Independent of
    /// `stems` (a record is written *before* its file, i.e. before the stem
    /// runs, and `keep: true` ones outlive the stem); carried from run to run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overlays: BTreeMap<String, Vec<OverlayRecord>>,
}

/// Script runs kept in [`StateFile::script_runs`].
pub const SCRIPT_RUNS_KEPT: usize = 100;

/// One finished script run (deliverable 16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRun {
    /// Stem (`None`: a workspace script such as `bootstrap`).
    #[serde(default)]
    pub stem: Option<String>,
    /// Script name.
    pub script: String,
    /// Start.
    pub started: DateTime<Utc>,
    /// End.
    pub ended: DateTime<Utc>,
    /// Exit code (`None`: killed by a signal, e.g. a timeout).
    pub exit: Option<i32>,
    /// Killed because it exceeded its `timeout`.
    #[serde(default)]
    pub timed_out: bool,
}

/// Outcome of [`StateFile::load`].
#[derive(Debug, Default)]
pub struct Loaded {
    /// The previous state (`None`: no file, or it was corrupt).
    pub file: Option<StateFile>,
    /// A corrupt file was moved here (`state.json.corrupt-<ts>`), with the parse error.
    pub corrupt: Option<(PathBuf, String)>,
}

/// A fresh run id: a ULID (time-ordered, unique).
pub fn new_run_id() -> String {
    ulid::Ulid::generate().to_string()
}

impl StateFile {
    /// An empty state for `run_id` written by `daemon`.
    pub fn new(run_id: impl Into<String>, daemon: DaemonRecord) -> Self {
        Self {
            version: STATE_VERSION,
            run_id: run_id.into(),
            daemon,
            stems: BTreeMap::new(),
            stamps: StampStore::default(),
            script_runs: Vec::new(),
            overlays: BTreeMap::new(),
        }
    }

    /// Read `path` without side effects (`None` if missing or unreadable).
    /// For the CLI, which must never move the daemon's files.
    pub fn peek(path: &Path) -> Option<StateFile> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Load `path` for recovery: a missing file is `file: None`; a corrupt
    /// one is renamed to `state.json.corrupt-<ts>` (with a warning) and
    /// treated as empty.
    pub fn load(path: &Path) -> Loaded {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Loaded::default(),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot read the state file; starting empty");
                return Loaded::default();
            }
        };
        match serde_json::from_str::<StateFile>(&text) {
            Ok(f) => Loaded {
                file: Some(f),
                corrupt: None,
            },
            Err(e) => {
                let ts = Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
                let name = format!(
                    "{}.corrupt-{ts}",
                    path.file_name()
                        .map_or("state.json".into(), |n| n.to_string_lossy())
                );
                let dest = path.with_file_name(name);
                if let Err(re) = std::fs::rename(path, &dest) {
                    tracing::warn!(error = %re, "cannot move the corrupt state file aside");
                }
                tracing::warn!(
                    path = %path.display(),
                    moved_to = %dest.display(),
                    error = %e,
                    "the state file is corrupt; moved aside, starting empty"
                );
                Loaded {
                    file: None,
                    corrupt: Some((dest, e.to_string())),
                }
            }
        }
    }

    /// Write atomically: `<path>.tmp-<pid>`, fsync, rename over `path`,
    /// fsync the directory.
    pub fn write_atomic(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        write_atomic(path, &bytes)
    }
}

/// Temp file name used by [`write_atomic`] for `path`.
pub fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map_or("state.json".into(), |n| n.to_string_lossy());
    path.with_file_name(format!("{name}.tmp-{}", std::process::id()))
}

/// Replace `path` by `bytes` atomically (same-directory temp + rename).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = temp_path(path);
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Summary for `stems daemon status` (`data.state`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSummary {
    /// Run that wrote the file.
    pub run_id: String,
    /// Stems recorded.
    pub stems: usize,
    /// Of those, still alive (pid + start time).
    pub alive: usize,
}

impl StateSummary {
    /// Summary of the file at `path` (`None` if missing/unreadable).
    pub fn of(path: &Path) -> Option<StateSummary> {
        let f = StateFile::peek(path)?;
        Some(StateSummary {
            run_id: f.run_id.clone(),
            stems: f.stems.len(),
            alive: f.stems.values().filter(|r| r.is_alive()).count(),
        })
    }
}

/// What the writer thread calls to put a serialised document on disk
/// ([`write_atomic`]; tests inject slow or counting ones).
type WriteFn = Box<dyn Fn(&Path, &[u8]) -> io::Result<()> + Send + Sync>;

/// The state in memory plus the writer's bookkeeping, under one mutex that
/// is never held across file I/O.
#[derive(Debug)]
struct Mem {
    file: StateFile,
    /// Version of `file`: bumped by every mutation.
    seq: u64,
    /// The version the last finished write attempt covered (`seq > done`:
    /// dirty).
    done: u64,
    /// Finished write attempts (diagnostics, tests).
    writes: u64,
    /// The last write attempt failed (the next flush retries it).
    failed: bool,
    /// The store is being dropped: write what is dirty, then exit.
    stop: bool,
    /// A writer thread is running.
    writer: bool,
}

/// What the store and its writer thread share.
#[derive(Debug)]
struct Shared {
    mem: Mutex<Mem>,
    /// Wakes the writer (dirty, or stop).
    dirty: Condvar,
    /// Wakes [`StateStore::flush`] callers (a write finished).
    synced: Condvar,
    /// `Mem::done`, for [`StateStore::flushed`] (async callers).
    done: watch::Sender<u64>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Mem> {
        self.mem.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The in-memory state plus its file.
///
/// Mutations change memory, mark it dirty and wake the writer thread; they
/// never do I/O. The writer (one `stems-state` thread per file-backed
/// store) serialises the latest state under the lock, releases it and
/// replaces the file atomically; changes made during a write are covered by
/// exactly one following write. [`StateStore::flush`] (blocking) and
/// [`StateStore::flushed`] (async) return once the state as of the call is
/// on disk. Dropping the store writes what is still dirty and stops the
/// writer. Write errors are logged, never fatal.
#[derive(Debug)]
pub struct StateStore {
    path: Option<PathBuf>,
    shared: Arc<Shared>,
    writer: Option<std::thread::JoinHandle<()>>,
}

/// Body of the writer thread: wait for dirty → serialise under the lock →
/// write without it. No debounce: a write starts as soon as the previous
/// one is done and something changed.
fn writer_loop(shared: &Shared, path: &Path, write: &WriteFn) {
    /// Releases waiting flushers if the thread ends for any reason.
    struct Gone<'a>(&'a Shared);
    impl Drop for Gone<'_> {
        fn drop(&mut self) {
            self.0.lock().writer = false;
            self.0.synced.notify_all();
            // Async waiters give up when they see `u64::MAX`.
            self.0.done.send_replace(u64::MAX);
        }
    }
    let _gone = Gone(shared);
    let mut g = shared.lock();
    loop {
        while g.seq == g.done && !g.stop {
            g = shared.dirty.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        if g.seq == g.done {
            return; // stopped, nothing left to write
        }
        let seq = g.seq;
        let bytes = serde_json::to_vec_pretty(&g.file).map_err(io::Error::other);
        drop(g);
        let result = bytes.and_then(|b| write(path, &b));
        if let Err(e) = &result {
            tracing::warn!(path = %path.display(), error = %e, "cannot write the state file");
        }
        g = shared.lock();
        g.failed = result.is_err();
        g.done = seq;
        g.writes += 1;
        shared.synced.notify_all();
        shared.done.send_replace(seq);
    }
}

impl StateStore {
    /// A store persisted at `path`, starting empty for `run_id`. Nothing is
    /// written until the first change (or [`StateStore::flush`]).
    pub fn new(path: impl Into<PathBuf>, run_id: impl Into<String>, daemon: DaemonRecord) -> Self {
        Self::with_writer(path, run_id, daemon, Box::new(write_atomic))
    }

    /// [`StateStore::new`] with `write` in place of [`write_atomic`].
    fn with_writer(
        path: impl Into<PathBuf>,
        run_id: impl Into<String>,
        daemon: DaemonRecord,
        write: WriteFn,
    ) -> Self {
        let path = path.into();
        let shared = Self::shared(StateFile::new(run_id, daemon));
        shared.lock().writer = true;
        let (s, p) = (shared.clone(), path.clone());
        let writer = std::thread::Builder::new()
            .name("stems-state".into())
            .spawn(move || writer_loop(&s, &p, &write));
        let writer = match writer {
            Ok(w) => Some(w),
            Err(e) => {
                // Without a writer the store still works in memory and
                // `flush` returns at once; nothing reaches the disk.
                tracing::error!(error = %e, "cannot start the state writer thread; state is not persisted");
                shared.lock().writer = false;
                None
            }
        };
        Self {
            path: Some(path),
            shared,
            writer,
        }
    }

    /// A store that never touches the disk (tests): no file, no writer.
    pub fn in_memory(run_id: impl Into<String>) -> Self {
        Self {
            path: None,
            shared: Self::shared(StateFile::new(run_id, DaemonRecord::default())),
            writer: None,
        }
    }

    fn shared(file: StateFile) -> Arc<Shared> {
        Arc::new(Shared {
            mem: Mutex::new(Mem {
                file,
                seq: 0,
                done: 0,
                writes: 0,
                failed: false,
                stop: false,
                writer: false,
            }),
            dirty: Condvar::new(),
            synced: Condvar::new(),
            done: watch::Sender::new(0),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Mem> {
        self.shared.lock()
    }

    /// The file path (`None` for in-memory stores).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// This run's id.
    pub fn run_id(&self) -> String {
        self.lock().file.run_id.clone()
    }

    /// A copy of the current state (memory: what the file will hold after
    /// the next [`StateStore::flush`]).
    pub fn snapshot(&self) -> StateFile {
        self.lock().file.clone()
    }

    /// File writes finished so far (diagnostics, tests).
    pub fn writes(&self) -> u64 {
        self.lock().writes
    }

    /// Mutate the state in memory and schedule a write. Returns without
    /// doing I/O; mutations are applied (and written) in lock order.
    pub fn update<R>(&self, f: impl FnOnce(&mut StateFile) -> R) -> R {
        let mut g = self.lock();
        let r = f(&mut g.file);
        g.seq += 1;
        drop(g);
        self.shared.dirty.notify_one();
        r
    }

    /// The version a flush called now must see on disk (`None`: nothing to
    /// wait for). A flush of a store that never changed still writes the
    /// (empty) document once, and a flush after a failed write retries it.
    fn flush_target(&self) -> Option<u64> {
        let mut g = self.lock();
        if !g.writer {
            return None;
        }
        // Never written, or the last write failed: write (again).
        if g.seq == 0 || (g.failed && g.seq == g.done) {
            g.seq += 1;
        }
        let target = g.seq;
        if g.done >= target {
            return None;
        }
        drop(g);
        self.shared.dirty.notify_one();
        Some(target)
    }

    /// Barrier: returns once the state as of this call is durably in the
    /// file (whether that takes a new write, the end of the one in flight
    /// plus one more, or nothing). **Blocks** for the duration of up to two
    /// file writes: async code uses [`StateStore::flushed`].
    pub fn flush(&self) {
        let Some(target) = self.flush_target() else {
            return;
        };
        let mut g = self.lock();
        while g.done < target && g.writer {
            g = self
                .shared
                .synced
                .wait(g)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// [`StateStore::flush`] for async code: waits without blocking the
    /// executor thread.
    pub async fn flushed(&self) {
        let Some(target) = self.flush_target() else {
            return;
        };
        let mut rx = self.shared.done.subscribe();
        // `u64::MAX`: the writer is gone. An error: the store is.
        let _ = rx.wait_for(|done| *done >= target).await;
    }

    /// Record (or, with `None`, forget) a stem. Fields the supervisor does
    /// not own (`overlays`, `log_file`, `container_id`) are kept from the
    /// previous record when the new one leaves them empty.
    pub fn set_stem(&self, name: &str, record: Option<StemRecord>) {
        if record.is_none() && !self.lock().file.stems.contains_key(name) {
            return;
        }
        self.update(|f| match record {
            Some(mut r) => {
                if let Some(old) = f.stems.get(name) {
                    if r.overlays.is_empty() {
                        r.overlays = old.overlays.clone();
                    }
                    if r.log_file.is_none() {
                        r.log_file = old.log_file.clone();
                    }
                    if r.container_id.is_none() {
                        r.container_id = old.container_id.clone();
                    }
                }
                f.stems.insert(name.to_string(), r);
            }
            None => {
                f.stems.remove(name);
            }
        });
    }

    /// Change a recorded stem in place (no-op if it is not recorded).
    pub fn update_stem(&self, name: &str, change: impl FnOnce(&mut StemRecord)) {
        self.update(|f| {
            if let Some(r) = f.stems.get_mut(name) {
                change(r);
            }
        });
    }

    /// The recorded stem, if any.
    pub fn stem(&self, name: &str) -> Option<StemRecord> {
        self.lock().file.stems.get(name).cloned()
    }

    /// Replace the stamps (deliverable 16 calls this after a script run).
    pub fn set_stamps(&self, stamps: StampStore) {
        self.update(|f| f.stamps = stamps);
    }

    /// The recorded stamps.
    pub fn stamps(&self) -> StampStore {
        self.lock().file.stamps.clone()
    }

    /// Change the stamps in place.
    pub fn update_stamps<R>(&self, f: impl FnOnce(&mut StampStore) -> R) -> R {
        self.update(|file| f(&mut file.stamps))
    }

    /// The overlay records of `stem` (deliverable 18).
    pub fn overlays(&self, stem: &str) -> Vec<OverlayRecord> {
        self.lock()
            .file
            .overlays
            .get(stem)
            .cloned()
            .unwrap_or_default()
    }

    /// Record (or replace, by `dest`) an overlay of `stem`.
    pub fn record_overlay(&self, stem: &str, rec: OverlayRecord) {
        self.update(|f| {
            let list = f.overlays.entry(stem.to_string()).or_default();
            list.retain(|r| r.dest != rec.dest);
            list.push(rec);
        });
    }

    /// Forget the overlay of `stem` at `dest`.
    pub fn forget_overlay(&self, stem: &str, dest: &Path) {
        self.update(|f| {
            if let Some(list) = f.overlays.get_mut(stem) {
                list.retain(|r| r.dest != dest);
                if list.is_empty() {
                    f.overlays.remove(stem);
                }
            }
        });
    }

    /// Append a script run, keeping the last [`SCRIPT_RUNS_KEPT`].
    pub fn record_script_run(&self, run: ScriptRun) {
        self.update(|f| {
            f.script_runs.push(run);
            let extra = f.script_runs.len().saturating_sub(SCRIPT_RUNS_KEPT);
            f.script_runs.drain(..extra);
        });
    }
}

impl Drop for StateStore {
    /// Write what is still dirty, then stop the writer thread.
    fn drop(&mut self) {
        if let Some(w) = self.writer.take() {
            self.shared.lock().stop = true;
            self.shared.dirty.notify_one();
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use stems_core::stamps::Stamp;

    fn sample() -> StateFile {
        let mut f = StateFile::new(
            "01J8ZQ7Y6M5X4W3V2T1S0R9Q8P",
            DaemonRecord {
                pid: 4242,
                start_time: 1_790_000_000_000,
            },
        );
        let at = Utc.with_ymd_and_hms(2026, 9, 26, 12, 0, 0).unwrap();
        f.stems.insert(
            "echo-svc".into(),
            StemRecord {
                pid: 5001,
                pgid: 5001,
                start_time: StartTime(1_790_000_000_500),
                container_id: None,
                ports: vec![
                    PortRecord {
                        name: "http".into(),
                        port: 18090,
                        auto: false,
                    },
                    PortRecord {
                        name: "admin".into(),
                        port: 49152,
                        auto: true,
                    },
                ],
                overlays: vec![OverlayRecord {
                    dest: "/ws/repos/api/.env".into(),
                    sha256: "ab".repeat(32),
                    run_id: "01J8ZQ7Y6M5X4W3V2T1S0R9Q8P".into(),
                    keep: false,
                }],
                state: StemState::Healthy,
                started_at: at,
                log_file: Some("/h/abc/logs/echo-svc.log".into()),
            },
        );
        f.stamps.record(
            "echo-svc",
            "setup",
            Stamp {
                hash: "cd".repeat(32),
                computed_at: at,
                inputs: vec!["requirements.txt".into()],
            },
        );
        f
    }

    #[test]
    fn round_trip_golden() {
        let f = sample();
        insta::assert_json_snapshot!("state_file", f);
        let text = serde_json::to_string(&f).unwrap();
        let back: StateFile = serde_json::from_str(&text).unwrap();
        assert_eq!(back, f);
    }

    #[test]
    fn script_runs_are_a_ring() {
        let s = StateStore::in_memory(new_run_id());
        let at = Utc.with_ymd_and_hms(2026, 9, 26, 12, 0, 0).unwrap();
        for i in 0..(SCRIPT_RUNS_KEPT + 5) {
            s.record_script_run(ScriptRun {
                stem: Some("a".into()),
                script: format!("s{i}"),
                started: at,
                ended: at,
                exit: Some(0),
                timed_out: false,
            });
        }
        let runs = s.snapshot().script_runs;
        assert_eq!(runs.len(), SCRIPT_RUNS_KEPT);
        assert_eq!(runs[0].script, "s5");
        // Old files without the field still load.
        let f: StateFile =
            serde_json::from_str(r#"{"version":1,"run_id":"x","daemon":{"pid":1,"start_time":1}}"#)
                .unwrap();
        assert!(f.script_runs.is_empty());
    }

    #[test]
    fn missing_file_loads_empty() {
        let d = tempfile::tempdir().unwrap();
        let l = StateFile::load(&d.path().join("state.json"));
        assert!(l.file.is_none() && l.corrupt.is_none());
        assert!(StateFile::peek(&d.path().join("state.json")).is_none());
    }

    #[test]
    fn atomic_write_and_simulated_crash() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        let old = sample();
        old.write_atomic(&path).unwrap();
        assert!(!temp_path(&path).exists(), "temp file renamed away");
        // A crash between writing the temp file and the rename: the temp file
        // is garbage (half written), state.json is still the old document.
        std::fs::write(temp_path(&path), b"{\"version\": 1, \"run_id\": \"x").unwrap();
        let l = StateFile::load(&path);
        assert_eq!(l.file.as_ref(), Some(&old));
        assert!(l.corrupt.is_none());
        // The next write replaces both.
        let mut new = old.clone();
        new.stems.clear();
        new.write_atomic(&path).unwrap();
        assert_eq!(StateFile::load(&path).file, Some(new));
        assert!(!temp_path(&path).exists());
    }

    #[test]
    fn corrupt_file_is_moved_aside() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let l = StateFile::load(&path);
        assert!(l.file.is_none());
        let (moved, err) = l.corrupt.expect("corrupt reported");
        assert!(!err.is_empty());
        assert!(!path.exists());
        assert!(
            moved
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("state.json.corrupt-")
        );
        assert_eq!(std::fs::read(&moved).unwrap(), b"{ not json");
    }

    #[test]
    fn store_writes_every_change_by_the_next_flush_and_keeps_foreign_fields() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        let s = StateStore::new(&path, new_run_id(), DaemonRecord::default());
        assert!(!path.exists(), "nothing written before the first change");
        let rec = sample().stems["echo-svc"].clone();
        s.set_stem("echo-svc", Some(rec.clone()));
        s.flush();
        assert_eq!(StateFile::peek(&path).unwrap().stems["echo-svc"], rec);
        // A supervisor update without overlays/log_file keeps them.
        let mut bare = rec.clone();
        bare.overlays.clear();
        bare.log_file = None;
        bare.state = StemState::Stopping;
        s.set_stem("echo-svc", Some(bare));
        assert_eq!(s.stem("echo-svc").unwrap().overlays, rec.overlays);
        s.flush();
        let on_disk = StateFile::peek(&path).unwrap();
        assert_eq!(on_disk.stems["echo-svc"].overlays, rec.overlays);
        assert_eq!(on_disk.stems["echo-svc"].state, StemState::Stopping);
        s.set_stem("echo-svc", None);
        s.flush();
        assert!(StateFile::peek(&path).unwrap().stems.is_empty());
        assert_eq!(s.run_id().len(), 26, "ULID");
    }

    fn stamp_n(s: &StateStore, stem: &str, n: usize) {
        s.update(|f| {
            f.stamps.record(
                stem,
                "setup",
                Stamp {
                    hash: format!("{n:064}"),
                    computed_at: Utc.with_ymd_and_hms(2026, 9, 26, 12, 0, 0).unwrap(),
                    inputs: Vec::new(),
                },
            );
        });
    }

    /// A store whose writes each take `delay` longer than [`write_atomic`].
    fn slow_store(path: &Path, delay: std::time::Duration) -> StateStore {
        StateStore::with_writer(
            path,
            new_run_id(),
            DaemonRecord::default(),
            Box::new(move |p, b| {
                std::thread::sleep(delay);
                write_atomic(p, b)
            }),
        )
    }

    #[test]
    fn a_burst_of_updates_coalesces_into_few_writes() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        let s = slow_store(&path, std::time::Duration::from_millis(2));
        const N: usize = 2000;
        for i in 0..N {
            stamp_n(&s, "a", i);
        }
        s.flush();
        assert_eq!(StateFile::peek(&path).unwrap(), s.snapshot());
        let writes = s.writes();
        assert!(
            (1..=N as u64 / 10).contains(&writes),
            "{writes} writes for {N} updates"
        );
        // Clean: another flush writes nothing.
        s.flush();
        assert_eq!(s.writes(), writes);
    }

    #[test]
    fn mutations_do_not_wait_for_a_write_in_flight_and_coalesce_into_one() {
        use std::sync::mpsc;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        // Each write announces itself, then waits to be released.
        let (entered_tx, entered) = mpsc::channel::<()>();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let s = Arc::new(StateStore::with_writer(
            &path,
            new_run_id(),
            DaemonRecord::default(),
            Box::new(move |p, b| {
                let _ = entered_tx.send(());
                let _ = gate.lock().unwrap().recv();
                write_atomic(p, b)
            }),
        ));
        stamp_n(&s, "a", 0);
        entered.recv().unwrap(); // write 1 is in flight, holding no lock
        let (done_tx, done) = mpsc::channel();
        let s2 = s.clone();
        std::thread::spawn(move || {
            for i in 1..=100 {
                stamp_n(&s2, "a", i);
            }
            let _ = s2.snapshot();
            let _ = done_tx.send(());
        });
        done.recv_timeout(std::time::Duration::from_secs(10))
            .expect("mutations and reads return while a write is in flight");
        assert_eq!(s.writes(), 0, "the first write is still in flight");
        assert!(!path.exists());
        // A flush called now needs write 1 to end and one more write.
        let (flushed_tx, flushed) = mpsc::channel();
        let s3 = s.clone();
        std::thread::spawn(move || {
            s3.flush();
            let _ = flushed_tx.send(s3.writes());
        });
        release.send(()).unwrap();
        entered.recv().unwrap(); // write 2 started at once, no debounce
        assert!(
            flushed.try_recv().is_err(),
            "flush waits for the write that covers its state"
        );
        assert_eq!(
            StateFile::peek(&path)
                .unwrap()
                .stamps
                .for_stem("a")
                .map(|m| m["setup"].hash.clone()),
            Some(format!("{:064}", 0))
        );
        release.send(()).unwrap();
        assert_eq!(
            flushed.recv().unwrap(),
            2,
            "100 changes, one following write"
        );
        assert_eq!(StateFile::peek(&path).unwrap(), s.snapshot());
        assert!(
            entered.try_recv().is_err(),
            "nothing left to write: no third write"
        );
    }

    #[test]
    fn flush_is_a_barrier_under_concurrent_updates() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        let s = Arc::new(StateStore::new(
            &path,
            new_run_id(),
            DaemonRecord::default(),
        ));
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let (s, path) = (s.clone(), path.clone());
                std::thread::spawn(move || {
                    let me = format!("t{t}");
                    for i in 0..25 {
                        stamp_n(&s, &me, i);
                        s.flush();
                        let on_disk = StateFile::peek(&path).expect("a complete document");
                        let mine = on_disk.stamps.for_stem(&me).expect("my stamp is on disk");
                        // Only this thread writes `me`: the file is at
                        // least as new as the state when flush was called.
                        assert_eq!(mine["setup"].hash, format!("{i:064}"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        s.flush();
        assert_eq!(StateFile::peek(&path).unwrap(), s.snapshot());
    }

    #[tokio::test]
    async fn flushed_is_the_async_barrier() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        let s = slow_store(&path, std::time::Duration::from_millis(5));
        // Never changed: still writes the empty document once.
        s.flushed().await;
        assert_eq!(StateFile::peek(&path).unwrap(), s.snapshot());
        for i in 0..50 {
            stamp_n(&s, "a", i);
        }
        s.flushed().await;
        assert_eq!(StateFile::peek(&path).unwrap(), s.snapshot());
        assert!(s.writes() <= 4, "{} writes", s.writes());
    }

    #[test]
    fn drop_writes_what_is_dirty_and_stops_the_writer() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        let s = slow_store(&path, std::time::Duration::from_millis(20));
        stamp_n(&s, "a", 1);
        stamp_n(&s, "a", 2);
        let last = s.snapshot();
        drop(s); // joins the writer: returns after the final write
        assert_eq!(StateFile::peek(&path).unwrap(), last);
        assert!(!temp_path(&path).exists());
        // A store that never changed writes nothing, on drop either.
        let other = d.path().join("other.json");
        drop(StateStore::new(
            &other,
            new_run_id(),
            DaemonRecord::default(),
        ));
        assert!(!other.exists());
    }

    #[test]
    fn a_failed_write_is_logged_and_retried_by_the_next_flush() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("missing-dir").join("state.json");
        let s = StateStore::new(&path, new_run_id(), DaemonRecord::default());
        stamp_n(&s, "a", 1);
        s.flush(); // returns although the directory does not exist
        assert!(!path.exists());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        s.flush();
        assert_eq!(StateFile::peek(&path).unwrap(), s.snapshot());
    }

    #[test]
    fn in_memory_stores_have_no_writer() {
        let s = StateStore::in_memory(new_run_id());
        stamp_n(&s, "a", 1);
        s.flush();
        assert_eq!(s.writes(), 0);
        assert!(s.writer.is_none() && s.path().is_none());
    }

    #[test]
    fn summary_counts_live_records() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        let mut f = sample();
        let me = std::process::id() as i32;
        let mut live = f.stems["echo-svc"].clone();
        live.pid = me;
        live.start_time = os::process_start_time(me).unwrap();
        f.stems.insert("me".into(), live);
        f.write_atomic(&path).unwrap();
        let s = StateSummary::of(&path).unwrap();
        assert_eq!((s.stems, s.alive), (2, 1));
    }
}
