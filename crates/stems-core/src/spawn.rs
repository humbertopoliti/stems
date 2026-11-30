//! Starting child processes: one fork at a time per process.
//!
//! Where there is no `pipe2` (macOS) the standard library creates a pipe and
//! only then makes it close-on-exec. A child forked by another thread in
//! between inherits the pipe and holds it until it exits. When the pipe is
//! the one a spawn reads to learn whether its `exec` worked, that spawn
//! blocks for as long as the other child lives; when it is an output pipe,
//! its reader never sees the end. So every spawn of a process that has
//! threads goes through here: [`fork_lock`] is held from before the pipes
//! exist until the child is forked.
//!
//! `Command::spawn`, `output` and `status` are not called anywhere else
//! (`tests/spawn_sites.rs` checks); async code uses `stems_runtime::spawn`,
//! which also keeps the fork off the async workers.

use std::io;
use std::process::{Child, Command, ExitStatus, Output};
use std::sync::{Mutex, MutexGuard};

static FORK: Mutex<()> = Mutex::new(());

/// The process-wide fork lock. Hold it across a whole `spawn()` call (pipe
/// creation and fork), and across nothing else.
pub fn fork_lock() -> MutexGuard<'static, ()> {
    FORK.lock().unwrap_or_else(|e| e.into_inner())
}

/// `cmd.spawn()` under the [`fork_lock`].
pub fn spawn(cmd: &mut Command) -> io::Result<Child> {
    let _fork = fork_lock();
    cmd.spawn()
}

/// `cmd.status()`: [`spawn`], then wait.
pub fn status(cmd: &mut Command) -> io::Result<ExitStatus> {
    spawn(cmd)?.wait()
}

/// `cmd.output()`: [`spawn`], then collect. Unlike `Command::output` it
/// leaves the stdio as `cmd` has it: pipe what is to be captured.
pub fn output(cmd: &mut Command) -> io::Result<Output> {
    spawn(cmd)?.wait_with_output()
}
