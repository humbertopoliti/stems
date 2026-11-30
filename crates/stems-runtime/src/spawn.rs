//! Starting child processes from async code: under the process-wide
//! [`fork_lock`] (see [`stems_core::spawn`] for why), and on the blocking
//! pool, so a fork that has to wait (for the lock, or for the child's `exec`)
//! never holds an async worker.

use std::io;
use std::process::Output;

use stems_core::spawn::fork_lock;
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

/// A spawn's result on its way to whoever asked for it. Dropped on the way
/// (the caller was cancelled after the fork), the child is killed: nothing
/// would supervise it.
struct Spawned(Option<io::Result<Child>>);

impl Drop for Spawned {
    fn drop(&mut self) {
        if let Some(Ok(child)) = &mut self.0 {
            let _ = child.start_kill();
        }
    }
}

/// `cmd.spawn()`, one fork at a time, off the async workers. A caller that
/// is dropped before it gets the child leaves none behind.
pub async fn spawn(mut cmd: Command) -> io::Result<Child> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let child = {
            let _fork = fork_lock();
            cmd.spawn()
        };
        let _ = tx.send(Spawned(Some(child)));
    });
    match rx.await {
        Ok(mut spawned) => spawned
            .0
            .take()
            .unwrap_or_else(|| Err(io::Error::other("spawn result taken twice"))),
        Err(_) => Err(io::Error::other("the spawn task went away")),
    }
}

/// `cmd.output()`: [`spawn`], then collect. Unlike `Command::output` it
/// leaves the stdio as `cmd` has it: pipe what is to be captured.
pub async fn output(cmd: Command) -> io::Result<Output> {
    spawn(cmd).await?.wait_with_output().await
}
