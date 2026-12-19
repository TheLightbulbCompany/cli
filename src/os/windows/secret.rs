//! Secrets sealed to this Windows account.

use super::unsupported;
use std::io;

/// `b` as it is kept on disk: only this account opens it (`unseal`).
// windows: task 7
pub fn seal(_b: &[u8]) -> io::Result<Vec<u8>> {
    unsupported()
}

/// What `seal` was given.
// windows: task 7
pub fn unseal(_b: &[u8]) -> io::Result<Vec<u8>> {
    unsupported()
}
