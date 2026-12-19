//! What macOS and Linux share.

use super::{imp, short_name, Process};
use crate::Result;
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

/// The parent of `pid`.
pub fn parent(pid: u32) -> Result<Process> {
    process(imp::info(pid)?.ppid)
}

/// The parent of `p`, and the program that has that parent's id now when it is another one: none
/// here, where a process whose parent exits gets a new parent.
pub fn parent_of(p: &Process) -> Result<(Process, Option<PathBuf>)> {
    Ok((parent(p.pid)?, None))
}

/// `pid`'s facts; readable for any uid's process (root-owned `login`, `sshd` included).
pub fn process(pid: u32) -> Result<Process> {
    Ok(Process {
        pid,
        birth_micros: imp::info(pid)?.birth_micros,
        executable: imp::executable(pid)?,
    })
}

/// When `pid` started, milliseconds since the Unix epoch (to compare with another program's
/// record of it). On Linux it moves with the clock: compare it with a margin.
pub fn started_ms(pid: u32) -> Result<u64> {
    imp::started_ms(pid)
}

/// This computer's short host name (its first label, at most 64 characters, so a member
/// admits it as a computer name); empty when the OS will not say.
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer length is passed alongside the pointer.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    short_name(&String::from_utf8_lossy(&buf[..end]))
}

/// The system code page (Windows): here text is UTF-8.
pub fn code_page() -> u32 {
    65001
}

/// Whether a note is pushed into Claude Code here: the push checks the socket's `ipc::peer_pid`.
pub const PEER_PID: bool = true;

pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// The account's home directory, from its passwd entry.
pub fn passwd_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: getuid has no preconditions; getpwuid returns null or an entry of its own.
    let pw = unsafe { libc::getpwuid(libc::getuid()) };
    // SAFETY: `pw` is not null where it is read, and the entry stays until the next getpw call.
    if pw.is_null() || unsafe { (*pw).pw_dir.is_null() } {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(
        // SAFETY: neither pointer is null (above), and `pw_dir` is NUL-terminated.
        unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) }.to_bytes(),
    )))
}

/// No firewall here blocks the program: nothing to say (`doctor`).
pub fn firewall_blocks(_exe: &Path) -> bool {
    false
}

/// The variable that names the home folder.
pub const HOME_VAR: &str = "HOME";

/// The program, as it is installed.
pub const PROGRAM: &str = "lightbulb";
/// What is installed beside it.
pub const HELPERS: &[&str] = &[];

/// Whether a worker keeps running when the daemon that started it ends.
pub const WORKERS_OUTLIVE_THE_DAEMON: bool = true;

/// The system's own program `name`.
pub fn system_program(name: &str) -> PathBuf {
    name.into()
}

/// Whether the install folder itself is on this user's PATH: a link in `~/.local/bin` is, here.
pub fn on_user_path(_dir: &Path) -> bool {
    false
}

/// Nothing to add (`on_user_path`).
pub fn add_to_user_path(_home: &Path, _dir: &Path) -> io::Result<bool> {
    Ok(false)
}

/// This user's id (launchd's name for its domain).
pub fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// `p` with links and `..` resolved; it must exist.
pub fn resolve(p: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(p)
}

/// Where installers put coding tools outside a home: Homebrew's folders. A launchd daemon's
/// `PATH` has neither.
pub fn tool_dirs() -> Vec<PathBuf> {
    ["/opt/homebrew/bin", "/usr/local/bin"]
        .map(PathBuf::from)
        .into()
}

/// The files a coding tool's installers make for its `program` that no other lookup finds.
pub fn tool_paths(_home: &Path, program: &str) -> Vec<PathBuf> {
    tool_dirs().into_iter().map(|d| d.join(program)).collect()
}

/// The folders of a `PATH` value to look for programs in: all of them.
pub fn path_dirs(path: &OsStr) -> Vec<PathBuf> {
    std::env::split_paths(path).collect()
}

/// The files that run as the program `p`, in order: itself.
pub fn program_files(p: &Path) -> Vec<PathBuf> {
    vec![p.into()]
}

/// `t` broken down in local time; `None` when there is none to be had (an out-of-range time).
pub fn local_tm(t: i64) -> Option<libc::tm> {
    // SAFETY: `tm` is plain data, and `localtime_r` writes only the one we pass it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to locals that live across the call.
    let ok = !unsafe { libc::localtime_r(&(t as libc::time_t), &mut tm) }.is_null();
    ok.then_some(tm)
}

/// `b` as it is kept on disk: as it is (the file's mode keeps it private).
pub fn seal(b: &[u8]) -> io::Result<Vec<u8>> {
    Ok(b.to_vec())
}

/// What `seal` was given.
pub fn unseal(b: &[u8]) -> io::Result<Vec<u8>> {
    Ok(b.to_vec())
}

/// Whether a multicast failed as macOS fails every one of a program without the Local Network
/// permission.
pub fn lan_refused(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EHOSTUNREACH)
}

/// Whether an interface other than loopback is up, running, multicast-capable and has an
/// IPv4 address.
pub fn multicast_up() -> bool {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` fills `head` with a list we only read, then `freeifaddrs` it.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return false;
    }
    let want = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_MULTICAST) as u32;
    let mut found = false;
    let mut p = head;
    // SAFETY: null or an entry of the list, which lives until `freeifaddrs`.
    while let Some(i) = unsafe { p.as_ref() } {
        // SAFETY: null or an address of that entry.
        let v4 =
            unsafe { i.ifa_addr.as_ref() }.is_some_and(|a| a.sa_family as i32 == libc::AF_INET);
        found |= v4 && i.ifa_flags & want == want && i.ifa_flags & libc::IFF_LOOPBACK as u32 == 0;
        p = i.ifa_next;
    }
    // SAFETY: `head` came from `getifaddrs`, is freed once and not read again.
    unsafe { libc::freeifaddrs(head) };
    found
}

/// `/tmp/lightbulb-<uid>`, if it is ours (a directory, not a link, mode 0700),
/// kept once it was; one log line the first time it is not.
pub fn same_computer_dir() -> Option<PathBuf> {
    static OURS: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    static WARNED: std::sync::Once = std::sync::Once::new();
    if let Some(d) = OURS.get() {
        return Some(d.clone());
    }
    let uid = uid();
    let d = PathBuf::from(format!("/tmp/lightbulb-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
    let m = std::fs::symlink_metadata(&d).ok();
    let ok = m.is_some_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0);
    if !ok {
        WARNED.call_once(|| {
            eprintln!(
                "net: {} is not a private folder of this user; daemons on this computer are not found through it",
                d.display()
            )
        });
    }
    ok.then(|| OURS.get_or_init(|| d).clone())
}

/// The program that shows a dialog; Linux has none, and an empty one answers nothing.
pub fn dialog_program() -> PathBuf {
    if cfg!(target_os = "macos") {
        "/usr/bin/osascript".into()
    } else {
        PathBuf::new()
    }
}

/// `osascript` arguments for one dialog (`dialog::args`).
pub fn dialog_args(title: &str, text: &str, buttons: &[&str]) -> Vec<String> {
    let items: Vec<String> = (3..3 + buttons.len())
        .map(|i| format!("item {i} of argv"))
        .collect();
    let show = format!(
        "display dialog (item 2 of argv) with title (item 1 of argv) buttons {{{}}} \
         default button 1 giving up after 600",
        items.join(", ")
    );
    let mut a: Vec<String> = [
        "-e",
        "on run argv",
        "-e",
        &show,
        "-e",
        "end run",
        "--",
        title,
        text,
    ]
    .map(String::from)
    .into();
    a.extend(buttons.iter().map(|b| b.to_string()));
    a
}

/// `lightbulb ask-person` is Windows' way to show a dialog: no command here.
pub fn ask_person(_args: &[String]) -> i32 {
    eprintln!("Unknown command: ask-person. Run lightbulb --help.");
    2
}

pub mod files {
    use std::borrow::Cow;
    use std::fs::{DirBuilder, File, OpenOptions, Permissions};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    pub use super::imp::mark_downloaded;

    /// Creates `p` (and its parents) for this user only; one that exists is narrowed.
    pub fn private_dir(p: &Path) -> io::Result<()> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)
            .and_then(|_| std::fs::set_permissions(p, Permissions::from_mode(0o700)))
    }

    /// Creates the folder `p` for this user only; one that exists is an error, and its parent
    /// must be there.
    pub fn new_private_dir(p: &Path) -> io::Result<()> {
        DirBuilder::new().mode(0o700).create(p)
    }

    /// The mode of what only this user may read: 0700 for a folder, 0600 for a file.
    fn private_mode(p: &Path) -> io::Result<u32> {
        Ok(if std::fs::metadata(p)?.is_dir() {
            0o700
        } else {
            0o600
        })
    }

    /// Makes `p` (a folder or a file) this user's only.
    pub fn make_private(p: &Path) -> io::Result<()> {
        std::fs::set_permissions(p, Permissions::from_mode(private_mode(p)?))
    }

    /// `make_private` for an open file.
    pub fn make_private_open(f: &File) -> io::Result<()> {
        f.set_permissions(Permissions::from_mode(0o600))
    }

    /// Whether `p` is this user's only, as `make_private` leaves it.
    pub fn is_private(p: &Path) -> io::Result<bool> {
        let mode = std::fs::metadata(p)?.permissions().mode() & 0o777;
        Ok(mode == private_mode(p)?)
    }

    /// A file `o` creates is this user's only.
    pub fn private(o: &mut OpenOptions) -> &mut OpenOptions {
        o.mode(0o600)
    }

    /// `o` follows no link at the path itself and never waits on a FIFO or a device (the caller
    /// checks what it opened: `is_plain`).
    pub fn no_follow(o: &mut OpenOptions) -> &mut OpenOptions {
        o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
    }

    /// Opens `p` for reading, as `no_follow` does.
    pub fn open_nofollow(p: &Path) -> io::Result<File> {
        no_follow(OpenOptions::new().read(true)).open(p)
    }

    /// `o` never waits on a FIFO or a device; a link is followed.
    pub fn no_wait(o: &mut OpenOptions) -> &mut OpenOptions {
        o.custom_flags(libc::O_NONBLOCK)
    }

    /// Whether `f` is a regular file.
    pub fn is_plain(f: &File) -> io::Result<bool> {
        Ok(f.metadata()?.is_file())
    }

    /// Moves `from` over `to`.
    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    /// The (device, inode) at `p`: another file there has another id.
    pub fn file_id(p: &Path) -> io::Result<(u64, u64)> {
        let m = std::fs::metadata(p)?;
        Ok((m.dev(), m.ino()))
    }

    /// The name a received file called `wire` gets here: its own.
    pub fn local_name(wire: &str) -> Cow<'_, str> {
        Cow::Borrowed(wire)
    }

    /// `path`'s permission bits, to create another file with (`with_mode`).
    pub fn mode_of(path: &Path) -> Option<u32> {
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    }

    /// A file `o` creates gets permission bits `mode`.
    pub fn with_mode(o: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
        o.mode(mode)
    }

    pub fn is_executable(p: &Path) -> bool {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    pub fn make_executable(p: &Path) -> io::Result<()> {
        std::fs::set_permissions(p, Permissions::from_mode(0o755))
    }

    /// Whether this user owns `p`.
    pub fn is_ours(p: &Path) -> io::Result<bool> {
        // SAFETY: geteuid has no preconditions.
        Ok(std::fs::metadata(p)?.uid() == unsafe { libc::geteuid() })
    }

    /// Makes `link` a symlink to `target`.
    pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }
}

/// The daemon's local connection: a Unix socket.
pub mod ipc {
    use super::{files, imp};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    pub type Listener = tokio::net::UnixListener;
    pub type Stream = tokio::net::UnixStream;
    pub type ReadHalf = tokio::net::unix::OwnedReadHalf;
    pub type WriteHalf = tokio::net::unix::OwnedWriteHalf;
    /// `Read`, `Write` and a read timeout, off the async runtime.
    pub type Blocking = std::os::unix::net::UnixStream;

    /// Listens at `sock`, where nothing may be yet.
    pub fn bind(sock: &Path) -> io::Result<Listener> {
        let listener = Listener::bind(sock)?;
        // Briefly wider than 0600 after bind; the 0700 state dir closes that window.
        files::make_private(sock)?;
        Ok(listener)
    }

    pub async fn accept(l: &mut Listener) -> io::Result<Stream> {
        Ok(l.accept().await?.0)
    }

    /// Nothing to say: a socket in our own folder is ours.
    pub async fn greet(_s: &mut Stream) -> io::Result<()> {
        Ok(())
    }

    pub async fn connect(sock: &Path) -> io::Result<Stream> {
        Stream::connect(sock).await
    }

    pub fn split(s: Stream) -> (ReadHalf, WriteHalf) {
        s.into_split()
    }

    /// The pid of the process at the other end of `s`.
    pub fn peer_pid(s: &Stream) -> io::Result<u32> {
        imp::peer_pid(s.as_raw_fd()).map_err(io::Error::other)
    }

    pub fn connect_blocking(sock: &Path) -> io::Result<Blocking> {
        Blocking::connect(sock)
    }

    /// Two connected ends (tests).
    pub fn pair() -> io::Result<(Blocking, Blocking)> {
        Blocking::pair()
    }
}

/// Starting, holding and ending processes.
pub mod proc {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};

    /// What `signal_each` sends: asked to end, and killed.
    pub const TERM: i32 = libc::SIGTERM;
    pub const KILL: i32 = libc::SIGKILL;

    /// `c` opens no console window: there are none here.
    pub fn quiet(c: &mut Command) -> &mut Command {
        c
    }

    /// Whether `c`'s command line is short enough to start. Never too long as far as this system
    /// says before it tries: the spawn fails then.
    pub fn fits(_c: &Command) -> bool {
        true
    }

    /// Whether this process has more rights than this user's programs usually do. Only Windows
    /// has such terminals; root is another user here.
    pub fn raised() -> bool {
        false
    }

    /// Starts `c` so that it outlives the caller, and what ends the caller.
    pub fn spawn_detached(c: &mut Command) -> io::Result<Child> {
        // Its own session, not only its own group: an agent's sandbox that ends a command by
        // killing that command's session (a VM's shell tool) leaves the daemon running.
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        c.spawn()
    }

    /// The pid in `dir`'s `daemon.lock`: of the daemon that holds it, or the last that did.
    pub fn lock_holder(dir: &Path) -> Option<u32> {
        let pid = std::fs::read_to_string(crate::daemon::lock_path(dir)).ok()?;
        pid.trim().parse().ok()
    }

    /// Writes our pid where `lock_holder` reads it; `lock` is `dir`'s `daemon.lock`, held.
    pub fn note_holder(_dir: &Path, mut lock: &File) -> io::Result<()> {
        lock.set_len(0)?;
        writeln!(lock, "{}", std::process::id())
    }

    /// Returns once this process is asked to stop: SIGTERM (launchd's stop) or SIGINT.
    pub async fn stop_requested() {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }

    /// A process group: a child and what it starts, unless one of those leaves it
    /// (`descendants`).
    #[derive(Debug, Clone)]
    pub struct Group(i32);

    impl Group {
        /// Starts `c` as the leader of its own group.
        pub fn spawn(
            c: &mut tokio::process::Command,
        ) -> io::Result<(tokio::process::Child, Group)> {
            let child = c.process_group(0).spawn()?;
            let group = Group(child.id().unwrap_or_default() as i32);
            Ok((child, group))
        }

        /// `spawn`, off the async runtime.
        pub fn spawn_std(c: &mut Command) -> io::Result<(std::process::Child, Group)> {
            let child = c.process_group(0).spawn()?;
            let group = Group(child.id() as i32);
            Ok((child, group))
        }

        /// The group `pid` leads; never group 0 (the daemon's own).
        pub fn adopt(pid: u32) -> Option<Group> {
            i32::try_from(pid).ok().filter(|&p| p > 0).map(Group)
        }

        fn signal(&self, signal: i32) -> bool {
            // SAFETY: a plain syscall on a process group id.
            self.0 > 0 && unsafe { libc::killpg(self.0, signal) } == 0
        }

        /// Asks it to end.
        pub fn ask(&self) {
            self.signal(TERM);
        }

        /// Never returns: `ask` reaches the processes themselves here.
        pub async fn asked(&self) {
            std::future::pending().await
        }

        pub fn kill(&self) {
            self.signal(KILL);
        }

        /// Whether any of it is left.
        pub fn alive(&self) -> bool {
            self.signal(0) // signal 0 only asks whether the group exists
        }
    }

    /// Whether process `pid` exists (and is ours to signal).
    pub fn exists(pid: u32) -> bool {
        // SAFETY: signal 0 only asks.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    /// Every process below `root`, whichever process group it is in: a harness's tool can start
    /// its own session (OpenCode's shell tool does), and then the group's signal never reaches it.
    /// Read while `root` lives: once it is gone they hang off pid 1 and nothing names them.
    pub fn descendants(root: u32) -> Vec<i32> {
        let Ok(out) = std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,ppid="])
            .output()
        else {
            return vec![];
        };
        let rows: Vec<(i32, i32)> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
            })
            .collect();
        let mut found = vec![];
        let mut next = vec![root as i32];
        while let Some(parent) = next.pop() {
            for &(pid, _) in rows.iter().filter(|(_, p)| *p == parent) {
                found.push(pid);
                next.push(pid);
            }
        }
        found
    }

    /// The processes whose working directory is `folder` (a worker's own): after a daemon restart
    /// the worker's tools hang off pid 1, and only where they run still names them.
    // ponytail: a tool that changed directory is missed; a person's shell sitting in a worker's folder
    // is not, which is why `reap` only sends it SIGTERM.
    pub fn running_in(folder: &Path) -> Vec<i32> {
        let Ok(folder) = folder.canonicalize() else {
            return vec![];
        };
        #[cfg(target_os = "linux")]
        let pids = std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let pid: i32 = e.file_name().to_str()?.parse().ok()?;
                (std::fs::read_link(e.path().join("cwd")).ok()? == folder).then_some(pid)
            })
            .collect();
        #[cfg(not(target_os = "linux"))]
        let pids = {
            let out = std::process::Command::new("lsof")
                .args(["-a", "-d", "cwd", "-Fpn", "+d"])
                .arg(&folder)
                .output();
            let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
            let mut pid = 0;
            let mut found = vec![];
            for line in text.unwrap_or_default().lines() {
                match line.split_at_checked(1) {
                    Some(("p", p)) => pid = p.parse().unwrap_or(0),
                    Some(("n", n)) if Path::new(n) == folder => found.push(pid),
                    _ => {}
                }
            }
            found
        };
        let pids: Vec<i32> = pids;
        pids.into_iter()
            .filter(|&p| p != std::process::id() as i32)
            .collect()
    }

    /// Sends `signal` to each of `pids` (`descendants`).
    // ponytail: a pid could be reused between the read and a signal; the window is the 5 s stop grace
    // at most, and a pidfd per process is not worth it for that.
    pub fn signal_each(pids: &[i32], signal: i32) {
        for &pid in pids.iter().filter(|&&p| p > 1) {
            // SAFETY: a plain syscall on a process id.
            unsafe { libc::kill(pid, signal) };
        }
    }

    /// Puts each `new` at its `dest`, which may be running: renamed over it, so the running one
    /// keeps its own file.
    pub fn replace_exe(new: &[(PathBuf, PathBuf)]) -> io::Result<()> {
        new.iter()
            .try_for_each(|(new, dest)| std::fs::rename(new, dest))
    }

    /// Removes what `replace_exe` left beside `dest`: nothing, here.
    pub fn sweep_replaced(_dest: &Path) {}

    /// Puts back a `dest` that a cut short `replace_exe` left only aside: never so, here.
    pub fn restore_missing(_dest: &Path) {}

    /// Becomes `c`; returns only when that failed.
    pub fn hand_over(mut c: Command) -> io::Error {
        c.exec()
    }
}
