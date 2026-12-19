//! The system layer: everything that differs between macOS, Linux and Windows. Here, what they
//! share; `unix.rs` (macOS and Linux), `macos.rs`, `linux.rs` and `windows/` hold the rest, under
//! the same names on every system.

use std::path::PathBuf;

mod hook_line;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(windows, test))]
mod local_name;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub use hook_line::*;
pub mod words;
#[cfg(unix)]
pub use imp::{service, verify_signature, ASSET, CODESIGNED};
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
compile_error!("Lightbulb builds for macOS, Linux and Windows only");

pub const WINDOWS: bool = cfg!(windows);
pub const MACOS: bool = cfg!(target_os = "macos");
/// Whether an agent's `team.join` waits for its person's yes: where the Spark app runs, whose
/// agents a hosted page can drive.
pub const ASKS_BEFORE_JOIN: bool = cfg!(any(target_os = "macos", windows));
/// Whether this system's disks ignore the case of file names.
pub const FOLD_CASE: bool = cfg!(any(target_os = "macos", windows));

#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub pid: u32,
    /// Start time in microseconds: since the Unix epoch on macOS and Windows, since boot on Linux (whose
    /// boot time, `/proc/stat`'s `btime`, moves with every clock step: an epoch birth read
    /// later would no longer match). With the pid it names one process for good: a reused pid
    /// has a different birth. Never a wall-clock time: that is `started_ms`.
    pub birth_micros: u64,
    pub executable: PathBuf,
}

/// What the service manager says of the background service (`service::status`).
pub struct Status {
    /// It starts at login.
    pub enabled: bool,
    /// The service manager holds it now.
    pub loaded: bool,
}

#[cfg(any(target_os = "macos", windows))]
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `host`'s first label, trimmed, at most 64 characters.
fn short_name(host: &str) -> String {
    host.split('.')
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(64)
        .collect()
}

#[cfg(unix)]
struct Info {
    ppid: u32,
    /// 0 when the OS will not say (another uid's process).
    birth_micros: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_name_fits_a_computer_name() {
        // GitHub's macOS runner: 68 bytes in full.
        let runner = "dsm41-ai250-f4f311fd-890c-4d34-aa50-5177d395bc82-F655ED2D4EB5.local";
        assert_eq!(
            short_name(runner),
            "dsm41-ai250-f4f311fd-890c-4d34-aa50-5177d395bc82-F655ED2D4EB5"
        );
        assert_eq!(short_name("mac"), "mac");
        assert_eq!(short_name(&"a".repeat(80)).len(), 64);
    }

    #[test]
    fn a_new_private_folder_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a");
        files::new_private_dir(&p).unwrap();
        assert!(files::is_private(&p).unwrap());
        let again = files::new_private_dir(&p).unwrap_err();
        assert_eq!(again.kind(), std::io::ErrorKind::AlreadyExists);
        // Never its parents: a gone one is an error.
        assert!(files::new_private_dir(&dir.path().join("b/c")).is_err());
        assert!(!dir.path().join("b").exists());
    }

    #[cfg(unix)] // unix only: launchd, systemd and parent_id; on Windows see the tests of `windows::process`
    #[test]
    fn own_process_and_parent_are_found() {
        let me = process(std::process::id()).unwrap();
        assert!(me.birth_micros > 0);
        assert!(me.executable.is_absolute());
        assert_eq!(
            parent(me.pid).unwrap().pid,
            std::os::unix::process::parent_id()
        );
        assert!(process(999_999).is_err());
        // Root-owned pid 1 (launchd, systemd): lookups work across uids.
        assert_eq!(imp::info(1).unwrap().ppid, 0);
        #[cfg(target_os = "macos")] // unix only: pid 1 is launchd, a Mac's
        assert_eq!(
            process(1).unwrap().executable,
            PathBuf::from("/sbin/launchd")
        );
        #[cfg(target_os = "linux")] // unix only: pid 1 is init, which Windows has not
        {
            // Not root, `/proc/1/exe` is refused and the name comes from `comm`: whatever pid 1
            // is (systemd, init, or a container's tini or sh), it resolves to a name.
            let init = process(1).unwrap().executable;
            assert!(!init.as_os_str().is_empty());
        }
    }

    /// A birth is since boot, never on the epoch through `btime`, which a clock step moves
    /// (WSL's host sync): a birth read after one would match no registered session.
    #[cfg(target_os = "linux")] // unix only: Linux counts a birth since boot, the others from a fixed day
    #[test]
    fn a_birth_does_not_move_with_the_clock() {
        let me = process(std::process::id()).unwrap();
        let uptime: f64 = std::fs::read_to_string("/proc/uptime")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let since_boot = me.birth_micros & ((1u64 << 45) - 1);
        assert_eq!(me.birth_micros - since_boot, imp::boot_tag(), "{me:?}");
        assert!(since_boot <= (uptime * 1e6) as u64 + 1_000_000, "{me:?}");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let started = started_ms(me.pid).unwrap();
        assert!(
            started <= now + 2_000 && started.abs_diff(now) < 3_600_000,
            "{started} vs {now}"
        );
    }

    /// A refused `exe` is named by `comm`, or by `argv[0]` when that is an agent `comm` misses;
    /// every agent name `classify` matches fits `comm`'s 15 bytes.
    #[cfg(target_os = "linux")] // unix only: only Linux names a process by `comm`
    #[test]
    fn a_refused_exe_is_named() {
        use crate::agents::caller::classify;
        let named = |comm: &str, cmdline: &[u8]| classify(&imp::by_name(comm, cmdline));
        assert_eq!(named("cua-spacesd\n", b"/usr/bin/cua-spacesd\0-d\0"), None);
        assert_eq!(named("bash\n", b""), None);
        for (comm, agent) in [
            ("claude", "claude"),
            ("codex", "codex"),
            ("cursor-agent", "cursor"),
            ("grok", "grok"),
            ("grok-native", "grok"),
            ("opencode", "opencode"),
            ("opencode.exe", "opencode"),
        ] {
            assert!(comm.len() <= 15, "{comm}");
            assert_eq!(
                named(&format!("{comm}\n"), b"-bash\0"),
                Some(agent),
                "{comm}"
            );
        }
        let claude = b"/home/u/.local/share/claude/versions/2.1.307\0";
        assert_eq!(named("2.1.307\n", claude), Some("claude"));
        assert_eq!(named("2.1.307\n", b"claude\0-p\0"), Some("claude"));
        let codex = b"/home/u/.codex/app-server-daemon/bin/codex-app-server\0";
        assert_eq!(named("codex-app-serve\n", codex), Some("codex"));
        let cursor = b"/home/u/.local/share/cursor-agent/versions/1/node\0";
        assert_eq!(named("node\n", cursor), Some("cursor"));
    }

    /// An agent whose binary is replaced mid-session keeps its path (Linux says
    /// `<path> (deleted)`).
    #[cfg(target_os = "linux")] // unix only: only Linux adds ` (deleted)` to the path
    #[test]
    fn a_replaced_binary_keeps_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let codex = dir.path().join("codex");
        // `cp`, not `fs::copy`: a write fd held here races a parallel test's fork (ETXTBSY).
        let cp = std::process::Command::new("cp")
            .arg("/bin/sleep")
            .arg(&codex)
            .status();
        assert!(cp.unwrap().success());
        let mut child = std::process::Command::new(&codex)
            .arg("30")
            .spawn()
            .unwrap();
        // Until the child's exec lands, its exe is still this test binary.
        let me = std::env::current_exe().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process(child.id()).unwrap().executable == me {
            assert!(
                std::time::Instant::now() < deadline,
                "the child never exec'd"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::remove_file(&codex).unwrap();
        let exe = process(child.id()).unwrap().executable;
        assert_eq!(exe, codex);
        assert_eq!(crate::agents::caller::classify(&exe), Some("codex"));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
