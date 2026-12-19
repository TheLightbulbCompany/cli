//! What only Windows does, one concern a file. A body marked `windows: task N` is not written
//! yet: it says `Unsupported`, or the nearest answer its type allows.

pub mod files;
pub mod ipc;
pub mod proc;
mod process;
mod secret;

pub use process::*;
pub use secret::*;

use std::io;
use std::path::{Path, PathBuf};

/// The system code page: how programs that predate Unicode, PowerShell 5.1 among them, read a file.
pub fn code_page() -> u32 {
    // SAFETY: takes nothing, only reads a setting.
    unsafe { windows_sys::Win32::Globalization::GetACP() }
}

fn unsupported<T>() -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

// windows: task 6
pub fn home_dir() -> Option<PathBuf> {
    None
}

/// The account's home directory, whatever the environment says.
// windows: task 14
pub fn passwd_home() -> Option<PathBuf> {
    None
}

/// launchd's name for this user's domain: only code for macOS asks.
// windows: task 14
pub fn uid() -> u32 {
    0
}

/// `p` with links and `..` resolved, never as `\\?\`; it must exist.
// windows: task 6
pub fn resolve(_p: &Path) -> io::Result<PathBuf> {
    unsupported()
}

/// `secs` broken down in local time; `None` when there is none to be had.
// windows: task 6
pub fn local_tm(_secs: i64) -> Option<libc::tm> {
    None
}

/// No permission here refuses a program the local network.
pub fn lan_refused(_e: &io::Error) -> bool {
    false
}

/// Whether an interface other than loopback is up and can multicast.
// windows: task 11
pub fn multicast_up() -> bool {
    false
}

/// The folder where this user's daemons on this computer find each other.
// windows: task 11
pub fn same_computer_dir() -> Option<PathBuf> {
    None
}
