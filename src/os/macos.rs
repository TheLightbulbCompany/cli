//! What only macOS does.

use super::Info;
use crate::Result;
use std::ffi::{c_void, OsStr};
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// This build's release asset (`install.sh` picks the same one).
pub const ASSET: &str = "lightbulb-macos-arm64.tar.gz";

/// Releases are signed by codesign here: no release key is needed (`cli::release_key`).
pub const CODESIGNED: bool = true;

/// The code requirement every release binary must meet: Apple-anchored, our Developer ID team.
const REQUIREMENT: &str = "=anchor apple generic and certificate leaf[subject.OU] = \"WZX4U3C22Y\"";

/// Refuses a binary that is not validly signed by our team; the old binary is untouched.
fn codesign_args(bin: &Path) -> Vec<std::ffi::OsString> {
    ["--verify", "--strict", "-R", REQUIREMENT]
        .into_iter()
        .map(Into::into)
        .chain([bin.as_os_str().to_owned()])
        .collect()
}

pub fn verify_signature(bin: &Path) -> Result<()> {
    let ok = Command::new("codesign")
        .args(codesign_args(bin))
        .output()
        .is_ok_and(|o| o.status.success());
    if ok {
        Ok(())
    } else {
        Err("The download is not signed by Lightbulb; nothing changed.".into())
    }
}

/// The background service: a launchd job.
pub mod service {
    use crate::cli::{real_home, stop_daemon, test_env};
    use crate::os::{uid, xml};
    use crate::{paths, Result};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub use crate::os::Status;

    /// What runs the service.
    pub const KIND: Option<&str> = Some("launchd");
    const LABEL: &str = "company.thelightbulb.connect";
    /// Set to skip every `launchctl` call (tests).
    const NO_LAUNCHCTL: &str = "LIGHTBULB_CONNECT_NO_LAUNCHCTL";

    fn plist_path(home: &Path) -> PathBuf {
        home.join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    /// Whether the job is written down (launchd may not have it loaded).
    pub fn installed(home: &Path) -> bool {
        plist_path(home).exists()
    }

    /// Whether the job on disk is the one that runs `exe`.
    pub fn current(home: &Path, exe: &Path) -> bool {
        fs::read_to_string(plist_path(home)).ok().as_deref()
            == Some(plist(exe, &paths::state_dir().join("daemon.log")).as_str())
    }

    /// Loads the installed job when launchd does not hold it (a hook started the daemon). Its
    /// daemon waits on the lock the running one holds, so nothing is dropped.
    pub fn load(home: &Path) {
        if use_launchctl() && !launchctl(&["print", &job_target()]) {
            let file = plist_path(home).to_string_lossy().into_owned();
            let domain = format!("gui/{}", uid());
            let _ = launchctl(&["bootstrap", &domain, &file]) || launchctl(&["load", "-w", &file]);
        }
    }

    /// Writes and loads the launchd job that runs `exe daemon`, after stopping the daemon that
    /// runs now (`stop_daemon`), so the one that answers after is `exe`'s.
    pub fn install(home: &Path, exe: &Path) -> Result<bool> {
        let path = plist_path(home);
        let (domain, service, file) = (
            format!("gui/{}", uid()),
            job_target(),
            path.to_string_lossy().into_owned(),
        );
        // The plist first: a folder that cannot be written fails before anything is stopped.
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, plist(exe, &paths::state_dir().join("daemon.log")))?;
        // The loaded job goes first (result ignored): with it loaded, KeepAlive would restart the
        // daemon `stop_daemon` stops, and the new one would hold the lock it waits on.
        if use_launchctl() {
            launchctl(&["bootout", &service]);
        }
        stop_daemon()?;
        // Load the job so an update restarts it: bootstrap, and `kickstart -k` if that fails.
        let sequence =
            format!("bootout {service}; bootstrap {domain} {file}; kickstart -k {service}");
        if use_launchctl() {
            let up = launchctl(&["bootstrap", &domain, &file])
                || launchctl(&["load", "-w", &file])
                || launchctl(&["kickstart", "-k", &service]);
            if !up {
                println!(
                    "Background service: could not start it ({}).",
                    path.display()
                );
                return Ok(false);
            }
            println!("Background service: running (starts at login).");
        } else {
            println!("Background service: launchctl skipped (would run: {sequence})");
        }
        Ok(true)
    }

    /// The job half of `setup --refresh`, which only the daemon runs, as its own child, after an
    /// auto-update (`refresh_setup`). It writes the plist when it changed and never touches
    /// launchctl: `install`'s bootout would kill this process along with the daemon it runs
    /// under, before its bootstrap, leaving no job loaded. launchd already runs the new binary (the
    /// plist names the canonical path, which an update overwrites), and a changed plist is read at
    /// the next load: login, or a person's `setup`.
    pub fn refresh(home: &Path, exe: &Path) -> Result<()> {
        let path = plist_path(home);
        let want = plist(exe, &paths::state_dir().join("daemon.log"));
        if fs::read_to_string(&path).ok().as_deref() != Some(want.as_str()) {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, want)?;
        }
        Ok(())
    }

    /// Asks launchd to start the installed job if it is not running; whether launchctl agreed.
    pub fn kick() -> bool {
        use_launchctl() && launchctl(&["kickstart", &job_target()])
    }

    /// Unloads the job and removes it; the daemon may still run.
    pub fn uninstall(home: &Path) -> Result<()> {
        if use_launchctl() {
            launchctl(&["bootout", &job_target()]);
        }
        match fs::remove_file(plist_path(home)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Whether launchd has not disabled the job, and has it loaded now (one that is not is not
    /// kept alive until the next login).
    pub fn status(_home: &Path) -> Status {
        if !use_launchctl() {
            return Status {
                enabled: true,
                loaded: true,
            };
        }
        let uid = uid();
        let listing = Command::new("launchctl")
            .args(["print-disabled", &format!("gui/{uid}")])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        Status {
            enabled: !disabled_in(&listing, LABEL),
            loaded: launchctl(&["print", &format!("gui/{uid}/{LABEL}")]),
        }
    }

    fn launchctl(args: &[&str]) -> bool {
        Command::new("launchctl")
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// (tests, debug builds) Let launchctl run from a temporary HOME (the macOS shim test).
    #[cfg(debug_assertions)]
    const LAUNCHCTL_ANYWHERE: &str = "LIGHTBULB_CONNECT_DEBUG_LAUNCHCTL_ANYWHERE";

    fn use_launchctl() -> bool {
        #[cfg(debug_assertions)]
        let anywhere = test_env(LAUNCHCTL_ANYWHERE).is_some();
        #[cfg(not(debug_assertions))]
        let anywhere = false;
        test_env(NO_LAUNCHCTL).is_none() && (real_home() || anywhere)
    }

    /// launchd's name for our job in this user's domain.
    fn job_target() -> String {
        format!("gui/{}/{LABEL}", uid())
    }

    /// Whether `launchctl print-disabled` output marks `label` disabled (`=> disabled`, or
    /// `=> true` on older macOS). A label it does not list is enabled.
    fn disabled_in(listing: &str, label: &str) -> bool {
        let key = format!("\"{label}\"");
        listing.lines().any(|l| {
            let mut parts = l.trim().splitn(2, "=>");
            parts.next().map(str::trim) == Some(key.as_str())
                && matches!(parts.next().map(str::trim), Some("disabled" | "true"))
        })
    }

    fn plist(exe: &Path, log: &Path) -> String {
        let (exe, log) = (xml(&exe.to_string_lossy()), xml(&log.to_string_lossy()));
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{exe}</string><string>daemon</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#
        )
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn print_disabled_marks_only_the_disabled_label() {
            let l = "\tdisabled services = {\n\t\t\"a.b\" => disabled\n\t\t\"c.d\" => enabled\n\t\t\"e.f\" => true\n\t}\n";
            assert!(super::disabled_in(l, "a.b"));
            assert!(super::disabled_in(l, "e.f"));
            assert!(!super::disabled_in(l, "c.d"));
            assert!(!super::disabled_in(l, "missing"));
            assert!(!super::disabled_in(l, "a"));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_signature_requirement_is_pinned_to_our_team() {
        let bin = std::path::Path::new("/x/lightbulb");
        assert_eq!(
            super::REQUIREMENT,
            "=anchor apple generic and certificate leaf[subject.OU] = \"WZX4U3C22Y\""
        );
        let want: Vec<std::ffi::OsString> = [
            "--verify",
            "--strict",
            "-R",
            super::REQUIREMENT,
            "/x/lightbulb",
        ]
        .map(Into::into)
        .to_vec();
        assert_eq!(super::codesign_args(bin), want);
        // Apple-signed, but not by our team.
        assert!(super::verify_signature(std::path::Path::new("/bin/ls")).is_err());
    }
}
