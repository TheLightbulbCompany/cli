//! The daemon's local connection: a named pipe.
// windows: task 8 (all of it; the types stand in so that the callers compile)

use super::unsupported;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

pub struct Listener(());
pub type Stream = tokio::io::DuplexStream;
pub type ReadHalf = tokio::io::ReadHalf<Stream>;
pub type WriteHalf = tokio::io::WriteHalf<Stream>;
/// `Read`, `Write` and a read timeout, off the async runtime.
pub struct Blocking(());

impl Blocking {
    pub fn set_read_timeout(&self, _d: Option<Duration>) -> io::Result<()> {
        unsupported()
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        unsupported()
    }
}

impl Read for Blocking {
    fn read(&mut self, _b: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }
}

impl Write for Blocking {
    fn write(&mut self, _b: &[u8]) -> io::Result<usize> {
        unsupported()
    }

    fn flush(&mut self) -> io::Result<()> {
        unsupported()
    }
}

/// Listens on a new pipe and names it in the file `sock`.
pub fn bind(_sock: &Path) -> io::Result<Listener> {
    unsupported()
}

pub async fn accept(_l: &mut Listener) -> io::Result<Stream> {
    unsupported()
}

/// Connects to the pipe that the file `sock` names.
pub async fn connect(_sock: &Path) -> io::Result<Stream> {
    unsupported()
}

pub fn split(s: Stream) -> (ReadHalf, WriteHalf) {
    tokio::io::split(s)
}

/// The pid of the process at the other end of `s`.
pub fn peer_pid(_s: &Stream) -> io::Result<u32> {
    unsupported()
}

/// `connect`, off the async runtime.
pub fn connect_blocking(_sock: &Path) -> io::Result<Blocking> {
    unsupported()
}

/// Two connected ends (tests).
pub fn pair() -> io::Result<(Blocking, Blocking)> {
    unsupported()
}
