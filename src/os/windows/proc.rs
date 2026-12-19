//! Starting, holding and ending processes.

use super::unsupported;
use std::fs::File;
use std::io;
use std::path::Path;
use std::process::Command;

/// What `signal_each` is told: there are no signals here.
pub const TERM: i32 = 15;
pub const KILL: i32 = 9;

/// `c` opens no console window.
// windows: task 9
pub fn quiet(c: &mut Command) -> &mut Command {
    c
}

/// `c` outlives the caller, and what ends the caller.
// windows: task 9
pub fn detach(_c: &mut Command) {}

/// There are no process groups here; a job (`Group`) holds what must end together.
// windows: task 20
pub fn own_group(c: &mut Command) -> &mut Command {
    c
}

/// The pid of the daemon that holds `dir`'s lock, or the last that did.
// windows: task 9
pub fn lock_holder(_dir: &Path) -> Option<u32> {
    None
}

/// Writes our pid where `lock_holder` reads it; `lock` is `dir`'s `daemon.lock`, held.
// windows: task 9
pub fn note_holder(_dir: &Path, _lock: &File) -> io::Result<()> {
    unsupported()
}

/// Returns once this process is asked to stop.
// windows: task 9
pub async fn stop_requested() {
    std::future::pending().await
}

/// A job: a child and everything it starts, ended with the daemon.
// windows: task 19
#[derive(Debug)]
pub struct Group(());

impl Group {
    pub fn spawn(_c: &mut tokio::process::Command) -> io::Result<(tokio::process::Child, Group)> {
        unsupported()
    }

    /// Nothing to take over: a worker ends with the daemon that started it.
    pub fn adopt(_pid: u32) -> Option<Group> {
        None
    }

    pub fn ask(&self) {}

    pub fn kill(&self) {}

    pub fn alive(&self) -> bool {
        false
    }
}

/// Whether process `pid` exists.
pub fn exists(pid: u32) -> bool {
    crate::os::process(pid).is_ok()
}

/// None to name: the job (`Group`) holds them all.
pub fn descendants(_root: u32) -> Vec<i32> {
    vec![]
}

/// None to name: what a worker started ended with its daemon (`Group`).
pub fn running_in(_folder: &Path) -> Vec<i32> {
    vec![]
}

/// Nothing to send: there are no signals here.
pub fn signal_each(_pids: &[i32], _signal: i32) {}

/// Puts `new` at `dest`, which may be running.
// windows: task 16
pub fn replace_exe(_new: &Path, _dest: &Path) -> io::Result<()> {
    unsupported()
}

/// Removes what `replace_exe` left beside `dest`.
// windows: task 16
pub fn sweep_replaced(_dest: &Path) {}

/// Runs `c` and exits with its code; returns only when it did not start.
// windows: task 16
pub fn hand_over(_c: Command) -> io::Error {
    io::ErrorKind::Unsupported.into()
}
