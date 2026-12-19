//! What only macOS does.

use super::Info;
use crate::Result;
use std::ffi::{c_void, OsStr};
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The ppid from `PROC_PIDT_SHORTBSDINFO`, which answers for any uid's process; the
/// birth from `PROC_PIDTBSDINFO`, which does not (then 0).
pub fn info(pid: u32) -> Result<Info> {
    let short: libc::proc_bsdshortinfo =
        pidinfo(pid, libc::PROC_PIDT_SHORTBSDINFO).ok_or(format!("no process {pid}"))?;
    let birth_micros = pidinfo::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO)
        .map_or(0, |b| b.pbi_start_tvsec * 1_000_000 + b.pbi_start_tvusec);
    Ok(Info {
        ppid: short.pbsi_ppid,
        birth_micros,
    })
}

pub fn started_ms(pid: u32) -> Result<u64> {
    Ok(info(pid)?.birth_micros / 1000)
}

/// One `proc_pidinfo` struct of `flavor`, when the kernel fills it whole.
fn pidinfo<T>(pid: u32, flavor: libc::c_int) -> Option<T> {
    let mut b = MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as libc::c_int;
    // SAFETY: the buffer is `size` bytes and proc_pidinfo writes at most that.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            flavor,
            0,
            b.as_mut_ptr().cast::<c_void>(),
            size,
        )
    };
    // SAFETY: the kernel filled the whole struct (n == size), and these are plain C
    // structs for which any bytes are valid.
    (n == size).then(|| unsafe { b.assume_init() })
}

pub fn executable(pid: u32) -> Result<PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer length is passed alongside the pointer.
    let n = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
        )
    };
    if n <= 0 {
        return Err(format!("no executable path for {pid}").into());
    }
    Ok(PathBuf::from(OsStr::from_bytes(&buf[..n as usize])))
}

pub fn peer_pid(fd: std::os::fd::RawFd) -> Result<u32> {
    let mut pid: libc::pid_t = 0;
    let mut len = size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid` is `len` bytes and getsockopt writes at most that.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    } != 0
    {
        return Err("no peer pid".into());
    }
    Ok(pid as u32)
}

/// Marks a delivered file as downloaded (`com.apple.quarantine`), so Gatekeeper asks before
/// it runs.
pub fn mark_downloaded(path: &Path) -> io::Result<()> {
    let now = crate::daemon::ipc::now();
    let value = format!("0081;{now:x};Lightbulb;");
    let (Ok(p), Ok(n)) = (
        std::ffi::CString::new(path.as_os_str().as_bytes()),
        std::ffi::CString::new("com.apple.quarantine"),
    ) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    // SAFETY: both strings are NUL-terminated and live across the call.
    let r = unsafe {
        libc::setxattr(
            p.as_ptr(),
            n.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
