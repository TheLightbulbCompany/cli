use crate::os;
use std::path::PathBuf;

/// Overrides the state dir (tests, side-by-side installs).
pub const HOME_ENV: &str = "LIGHTBULB_CONNECT_HOME";
pub const SOCKET: &str = "sock";
/// The local embedding model's folder in the state dir (`embed_model`).
pub const MODEL: &str = "model";

/// `~/.lightbulb/connect` (or `$LIGHTBULB_CONNECT_HOME`), not created.
pub fn state_path() -> PathBuf {
    match std::env::var_os(HOME_ENV) {
        Some(d) => PathBuf::from(d),
        None => os::home_dir()
            .expect("no home directory")
            .join(".lightbulb")
            .join("connect"),
    }
}

/// `state_path`, created for this user only (mode 0700).
pub fn state_dir() -> PathBuf {
    try_state_dir().unwrap_or_else(|e| panic!("{e}"))
}

/// `state_dir`, for a caller that must not panic: a hook never fails its agent.
pub fn try_state_dir() -> crate::Result<PathBuf> {
    let dir = state_path();
    match os::files::private_dir(&dir) {
        Ok(()) => Ok(dir),
        Err(e) => Err(format!("cannot create {}: {e}", dir.display()).into()),
    }
}

pub fn socket() -> PathBuf {
    state_dir().join(SOCKET)
}
