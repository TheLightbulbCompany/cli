//! Process facts on Windows.

use crate::os::{short_name, Process};
use crate::Result;

const NOT_YET: &str = "process lookup is not implemented on Windows yet";

/// Whether `ipc::peer_pid` works here (Claude pushes need it).
// windows: task 21
pub const PEER_PID: bool = false;

/// The parent of `pid`.
// windows: task 4
pub fn parent(_pid: u32) -> Result<Process> {
    Err(NOT_YET.into())
}

/// `pid`'s facts.
// windows: task 4
pub fn process(_pid: u32) -> Result<Process> {
    Err(NOT_YET.into())
}

/// When `pid` started, milliseconds since the Unix epoch.
// windows: task 4
pub fn started_ms(_pid: u32) -> Result<u64> {
    Err(NOT_YET.into())
}

/// This computer's short host name; empty when the OS will not say.
// windows: task 4
pub fn hostname() -> String {
    short_name(&std::env::var("COMPUTERNAME").unwrap_or_default())
}
