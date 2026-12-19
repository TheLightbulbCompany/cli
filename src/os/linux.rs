//! What only Linux does.

use super::Info;
use crate::Result;
use std::io;
use std::mem::size_of;
use std::path::{Path, PathBuf};

/// From `/proc/<pid>/stat` (readable for any uid's process): the ppid, and the start
/// time in clock ticks since boot. Never placed on the epoch: `btime` is now minus uptime,
/// whole seconds, so a clock step (NTP, a VM's host sync: WSL) moves it and every birth
/// read after it, and then no registered session matches its own process (`started_ms`).
pub fn info(pid: u32) -> Result<Info> {
    let (ppid, ticks) = stat(pid)?;
    Ok(Info {
        ppid,
        birth_micros: boot_tag() | since_boot(ticks),
    })
}

/// `info`'s start placed on the epoch by `btime`: as good as the clock now.
pub fn started_ms(pid: u32) -> Result<u64> {
    let boot = boot_micros().ok_or("no btime in /proc/stat")?;
    Ok((boot + since_boot(stat(pid)?.1)) / 1000)
}

fn since_boot(ticks: u64) -> u64 {
    ticks * 1_000_000 / clock_ticks()
}

/// Bits above 2^45 µs of uptime (about 1.1 years) that name this boot, so a stored row
/// from an earlier boot never matches a new process with the same pid and start tick.
/// FNV-1a of `/proc/sys/kernel/random/boot_id`: stable across engine builds, unlike std's
/// hasher. No boot id: 0, the plain since-boot birth.
pub(super) fn boot_tag() -> u64 {
    static TAG: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *TAG.get_or_init(|| {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        let id = id.trim();
        if id.is_empty() {
            return 0;
        }
        let h = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        (h & 0x3FFFF) << 45
    })
}

/// `/proc/<pid>/stat`'s ppid and starttime (clock ticks since boot).
fn stat(pid: u32) -> Result<(u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|_| format!("no process {pid}"))?;
    // `pid (comm) state ppid …`: comm may hold spaces and parentheses, so fields count
    // from the last `)`; ppid is field 4 and starttime field 22.
    let rest = stat.rsplit_once(')').ok_or("bad /proc stat")?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let num =
        |i: usize| -> Result<u64> { Ok(fields.get(i).ok_or("bad /proc stat")?.parse::<u64>()?) };
    Ok((num(1)? as u32, num(19)?))
}

fn clock_ticks() -> u64 {
    // SAFETY: sysconf takes no pointers.
    match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
        n if n > 0 => n as u64,
        _ => 100,
    }
}

/// Boot time, microseconds since the epoch (`btime`, whole seconds).
fn boot_micros() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().find(|l| l.starts_with("btime "))?;
    Some(line[6..].trim().parse::<u64>().ok()? * 1_000_000)
}

/// `/proc/<pid>/exe`, less the ` (deleted)` Linux adds once the binary was replaced (an
/// agent updated mid-session is still that agent). A process that refuses that link
/// (another uid's: pid 1, root `sshd`/`login`, WSL's `/init`; or a same-uid one that is
/// non-dumpable: setuid, file capabilities, `PR_SET_DUMPABLE` 0) is named (`by_name`).
/// Any other failure (the process is gone) is an error, so a walk through it fails closed.
pub fn executable(pid: u32) -> Result<PathBuf> {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(p) => Ok(undeleted(p)),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .map_err(|_| format!("no executable path for {pid}"))?;
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            Ok(by_name(&comm, &cmdline))
        }
        Err(_) => Err(format!("no executable path for {pid}").into()),
    }
}

/// A process's name from `comm` (its exe's file name, at most 15 bytes), or its `argv[0]`
/// when that is an agent: `comm` drops the install path `classify` also reads (Claude's
/// `.../claude/versions/<v>`, Cursor's `.../cursor-agent/.../node`) and cuts
/// `codex-app-server`. `argv[0]` only ever adds an agent, never hides one `comm` names.
pub(super) fn by_name(comm: &str, cmdline: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let arg0 = cmdline.split(|b| *b == 0).next().unwrap_or_default();
    let arg0 = PathBuf::from(std::ffi::OsStr::from_bytes(arg0));
    if crate::agents::caller::classify(&arg0).is_some() {
        return arg0;
    }
    PathBuf::from(comm.trim_end_matches('\n'))
}

fn undeleted(p: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let b = p.as_os_str().as_bytes();
    match b.strip_suffix(b" (deleted)") {
        Some(b) => std::ffi::OsString::from_vec(b.to_vec()).into(),
        None => p,
    }
}

pub fn peer_pid(fd: std::os::fd::RawFd) -> Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` is `len` bytes and getsockopt writes at most that.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    } != 0
        || cred.pid <= 0
    {
        return Err("no peer pid".into());
    }
    Ok(cred.pid as u32)
}

/// Linux has no mark for a downloaded file.
pub fn mark_downloaded(_: &Path) -> io::Result<()> {
    Ok(())
}

/// This build's release asset (`install.sh` picks the same one).
#[cfg(target_arch = "aarch64")]
pub const ASSET: &str = "lightbulb-linux-arm64.tar.gz";
#[cfg(target_arch = "x86_64")]
pub const ASSET: &str = "lightbulb-linux-x86_64.tar.gz";
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("no release asset for this Linux architecture (arm64 and x86_64 only)");

/// The release key signs what is installed here (`cli::release_key`), not codesign.
pub const CODESIGNED: bool = false;

/// Nothing to check in the program itself (`CODESIGNED`).
pub fn verify_signature(_bin: &Path) -> Result<()> {
    Ok(())
}

/// The background service: none is written here.
pub mod service {
    use crate::cli::NO_SERVICE;
    use crate::Result;
    use std::path::Path;

    pub use crate::os::Status;

    pub const KIND: Option<&str> = None;

    pub fn installed(_home: &Path) -> bool {
        false
    }

    pub fn current(_home: &Path, _exe: &Path) -> bool {
        false
    }

    pub fn load(_home: &Path) {}

    pub fn install(_home: &Path, _exe: &Path) -> Result<bool> {
        Err(NO_SERVICE.into())
    }

    pub fn refresh(_home: &Path, _exe: &Path) -> Result<()> {
        Err(NO_SERVICE.into())
    }

    pub fn kick() -> bool {
        false
    }

    pub fn uninstall(_home: &Path) -> Result<()> {
        Err(NO_SERVICE.into())
    }

    pub fn status(_home: &Path) -> Status {
        Status {
            enabled: false,
            loaded: false,
        }
    }
}
