//! Private files, links, and received files on Windows.

use super::unsupported;
use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Creates `p` (and its parents) for this user only; one that exists is narrowed.
// windows: task 6
pub fn private_dir(_p: &Path) -> io::Result<()> {
    unsupported()
}

/// Creates the folder `p` for this user only; one that exists is an error, and its parent must
/// be there.
// windows: task 6
pub fn new_private_dir(_p: &Path) -> io::Result<()> {
    unsupported()
}

/// Makes `p` (a folder or a file) this user's only.
// windows: task 6
pub fn make_private(_p: &Path) -> io::Result<()> {
    unsupported()
}

/// `make_private` for an open file.
// windows: task 6
pub fn make_private_open(_f: &File) -> io::Result<()> {
    unsupported()
}

/// Whether `p` is this user's only, as `make_private` leaves it.
// windows: task 6
pub fn is_private(_p: &Path) -> io::Result<bool> {
    unsupported()
}

/// A file `o` creates is this user's only: it inherits that from its folder (`private_dir`).
pub fn private(o: &mut OpenOptions) -> &mut OpenOptions {
    o
}

/// `o` follows no link at the path itself and never waits on a pipe or a device (the caller
/// checks what it opened: `is_plain`).
// windows: task 6
pub fn no_follow(o: &mut OpenOptions) -> &mut OpenOptions {
    o
}

/// `o` never waits on a pipe or a device; a link is followed.
// windows: task 6
pub fn no_wait(o: &mut OpenOptions) -> &mut OpenOptions {
    o
}

/// Whether `f` is a regular file.
// windows: task 6
pub fn is_plain(_f: &File) -> io::Result<bool> {
    unsupported()
}

/// Moves `from` over `to`, waiting up to 2 s for another program to let go of either.
// windows: task 6
pub fn rename(_from: &Path, _to: &Path) -> io::Result<()> {
    unsupported()
}

/// An id of the file at `p`: another file there has another id.
// windows: task 6
pub fn file_id(_p: &Path) -> io::Result<(u64, u64)> {
    unsupported()
}

/// The name a received file called `wire` gets here: one Windows can hold.
// windows: task 13
pub fn local_name(wire: &str) -> Cow<'_, str> {
    Cow::Borrowed(wire)
}

/// Marks a delivered file as downloaded, so Windows asks before it runs.
// windows: task 13
pub fn mark_downloaded(_p: &Path) -> io::Result<()> {
    unsupported()
}

/// Files have no permission bits here.
pub fn mode_of(_p: &Path) -> Option<u32> {
    None
}

/// Files have no permission bits here.
pub fn with_mode(o: &mut OpenOptions, _mode: u32) -> &mut OpenOptions {
    o
}

/// Whether `p` is a file: no permission bit says more here.
pub fn is_executable(p: &Path) -> bool {
    p.is_file()
}

/// Nothing to set: a file needs no permission bit to run here.
pub fn make_executable(_p: &Path) -> io::Result<()> {
    Ok(())
}

/// Whether this user owns `p`.
// windows: task 21
pub fn is_ours(_p: &Path) -> io::Result<bool> {
    unsupported()
}

/// A link needs a privilege here: the install folder goes on PATH instead.
// windows: task 14
pub fn symlink(_target: &Path, _link: &Path) -> io::Result<()> {
    unsupported()
}
