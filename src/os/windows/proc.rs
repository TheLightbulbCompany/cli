//! Starting, holding and ending processes.

use super::files::{rename, with_user};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use tokio::sync::Notify;
use windows_sys::Win32::Foundation::{
    SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevationType, TokenElevationTypeFull,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    OpenThread, ResumeThread, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
};

/// What `signal_each` is told: there are no signals here.
pub const TERM: i32 = 15;
pub const KILL: i32 = 9;

/// `c` opens no console window, and neither does what it starts.
pub fn quiet(c: &mut Command) -> &mut Command {
    c.creation_flags(CREATE_NO_WINDOW)
}

/// The most a command line may hold (`CreateProcessW`: 32,767 with its closing NUL).
const MAX_LINE: usize = 32_766;

/// Whether `c`'s command line is short enough to start. For an `.exe`: a batch file's line is
/// quoted another way, and shorter.
pub fn fits(c: &Command) -> bool {
    line_len(c) <= MAX_LINE
}

/// The length of the command line std makes for `c`, in UTF-16 units: the program in quotes,
/// then each argument, in quotes when it is empty or holds a space or a tab; a `"` is escaped,
/// and so is each backslash before one or before a closing quote.
fn line_len(c: &Command) -> usize {
    let arg = |a: &OsStr| {
        let (mut len, mut slashes, mut quote) = (1, 0, a.is_empty());
        for u in a.encode_wide() {
            len += 1;
            quote |= u == u16::from(b' ') || u == u16::from(b'\t');
            if u == u16::from(b'"') {
                len += slashes + 1;
            }
            slashes = if u == u16::from(b'\\') {
                slashes + 1
            } else {
                0
            };
        }
        len + if quote { 2 + slashes } else { 0 }
    };
    c.get_program().encode_wide().count() + 2 + c.get_args().map(arg).sum::<usize>()
}

/// Starts `c` so that it outlives the caller, and what ends the caller: the caller's job, its
/// console, a Ctrl-C there.
pub fn spawn_detached(c: &mut Command) -> io::Result<Child> {
    keep_stdio();
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match c.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB).spawn() {
        // The job lets nothing leave it: then `c` lives as long as that does.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => c.creation_flags(flags).spawn(),
        r => r,
    }
}

/// Beside `daemon.lock`, because a locked file cannot be read here.
fn pid_path(dir: &Path) -> PathBuf {
    dir.join("daemon.pid")
}

/// The pid of the daemon that holds `dir`'s lock, or the last that did.
pub fn lock_holder(dir: &Path) -> Option<u32> {
    let pid = std::fs::read_to_string(pid_path(dir)).ok()?;
    pid.trim().parse().ok()
}

/// Writes our pid where `lock_holder` reads it; `lock` is `dir`'s `daemon.lock`, held.
pub fn note_holder(dir: &Path, _lock: &File) -> io::Result<()> {
    std::fs::write(pid_path(dir), format!("{}\n", std::process::id()))
}

/// Whether this process runs as administrator while this user's programs usually do not ("Run as
/// administrator"). Not where everything of the user's has full rights (User Account Control is
/// off): the scheduled task has them there too. What cannot be read counts as no.
pub fn raised() -> bool {
    let kind = with_user(|token, _| {
        let (mut kind, mut len) = (0, 0);
        // SAFETY: a live token handle; the size passed is `kind`'s, the type this class fills.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevationType,
                std::ptr::from_mut(&mut kind).cast(),
                size_of_val(&kind) as u32,
                &mut len,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(kind)
    });
    kind.is_ok_and(|k| k == TokenElevationTypeFull)
}

/// Returns once this process is asked to stop: Ctrl-C or Ctrl-Break, or its console closing.
/// Signing out and shutting down ask nothing: Windows does not tell a console program that has
/// loaded user32, as ours has, and just ends it. The next start copes, as after a crash: the lock
/// and the workers went with the process, `run` removes the old `sock`, SQLite rolls back what was
/// not committed.
pub async fn stop_requested() {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
    let (Ok(mut c), Ok(mut brk), Ok(mut close)) = (ctrl_c(), ctrl_break(), ctrl_close()) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = c.recv() => {}
        _ = brk.recv() => {}
        _ = close.recv() => {}
    }
}

/// A job: a child and everything it starts. No process leaves it, and it ends when the last
/// clone of this is dropped, or the daemon ends (its handle closes then).
#[derive(Debug, Clone)]
pub struct Group(Arc<Job>);

#[derive(Debug)]
struct Job {
    handle: OwnedHandle,
    asked: Notify,
}

/// The error of a call that answered 0.
fn ok(answer: i32) -> io::Result<()> {
    match answer {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

impl Group {
    /// Starts `c` in a job of its own.
    pub fn spawn(c: &mut tokio::process::Command) -> io::Result<(tokio::process::Child, Group)> {
        let group = Group::new()?;
        // ponytail: a daemon that dies between the spawn and `take` leaves one suspended process
        // that does nothing, forever. Starting it inside the job (PROC_THREAD_ATTRIBUTE_JOB_LIST)
        // closes that, once std's `raw_attribute` is stable.
        held(c.as_std_mut())?;
        let mut child = c.spawn()?;
        let put = match (child.raw_handle(), child.id()) {
            (Some(h), Some(pid)) => group.take(h, pid),
            _ => Err(io::Error::other("it ended before it ran")),
        };
        if let Err(e) = put {
            let _ = child.start_kill(); // suspended: it has done nothing
            return Err(e);
        }
        Ok((child, group))
    }

    /// `spawn`, off the async runtime.
    pub fn spawn_std(c: &mut Command) -> io::Result<(std::process::Child, Group)> {
        let group = Group::new()?;
        let mut child = held(c)?.spawn()?;
        if let Err(e) = group.take(child.as_raw_handle(), child.id()) {
            let _ = child.kill(); // suspended: it has done nothing
            return Err(e);
        }
        Ok((child, group))
    }

    fn new() -> io::Result<Group> {
        // SAFETY: no name, and no attributes: a child that inherited the handle would keep the
        // job open after the daemon.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just made, and nobody else's.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the pointer and the size are `limits`', the struct this class takes.
        ok(unsafe {
            SetInformationJobObject(
                handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        })?;
        let asked = Notify::new();
        Ok(Group(Arc::new(Job { handle, asked })))
    }

    /// Puts the suspended `process` (`pid`) in this job, then lets it run.
    fn take(&self, process: RawHandle, pid: u32) -> io::Result<()> {
        // SAFETY: two open handles: ours, and the one the caller's `Child` keeps.
        ok(unsafe { AssignProcessToJobObject(self.0.handle.as_raw_handle(), process) })?;
        resume(pid)
    }

    /// Nothing to take over: a worker ends with the daemon that started it.
    pub fn adopt(_pid: u32) -> Option<Group> {
        None
    }

    /// Asks it to end. A program without a window can be sent nothing here: whoever talks to it
    /// hears this (`asked`) and closes its stdin.
    pub fn ask(&self) {
        self.0.asked.notify_one();
    }

    /// Returns once it is asked to end (`ask`), before this call or after; one caller hears it.
    pub async fn asked(&self) {
        self.0.asked.notified().await
    }

    pub fn kill(&self) {
        // SAFETY: an open job handle.
        if let Err(e) = ok(unsafe { TerminateJobObject(self.0.handle.as_raw_handle(), 1) }) {
            eprintln!("a job was not ended: {e}");
        }
    }

    /// Whether any of it is left.
    pub fn alive(&self) -> bool {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the pointer and the size are `info`'s, the struct this class fills.
        let read = ok(unsafe {
            QueryInformationJobObject(
                self.0.handle.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                std::ptr::from_mut(&mut info).cast(),
                size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        });
        // Not readable: taken for alive, so that it is still killed.
        read.is_err() || info.ActiveProcesses > 0
    }
}

/// `c` starts suspended and with no console window (both flags here: `creation_flags` replaces
/// what `quiet` set).
///
/// A batch file (npm's `codex.cmd`) is run by std through `cmd.exe /d /v:OFF /c`, which quotes
/// each argument and refuses one it cannot (a line break) with `InvalidInput`. Left to us: the
/// script's own path, where cmd would still expand a `%`; and cmd's habit of looking for a
/// program in the working folder first, which is a repository's content.
fn held(c: &mut Command) -> io::Result<&mut Command> {
    let program = Path::new(c.get_program()).to_string_lossy().to_lowercase();
    if program.ends_with(".cmd") || program.ends_with(".bat") {
        if program.contains('%') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cmd.exe cannot run a batch file whose path holds a %",
            ));
        }
        // Inherited: the tool's own `cmd /c build.bat` fails too, and needs `.\build.bat`.
        c.env("NoDefaultCurrentDirectoryInExePath", "1");
    }
    Ok(c.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW))
}

/// Lets the suspended process `pid` run: std keeps no handle to its one thread, so it is found
/// among the system's. The first thread that was suspended is it: what another program added
/// (an antivirus) runs, or may be gone by now.
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: no pointers; the answer is checked before it is owned.
    let list = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if list == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just made, and nobody else's.
    let list = unsafe { OwnedHandle::from_raw_handle(list) };
    let mut t = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut why = io::Error::other("its first thread was not found");
    // SAFETY: `t` is the struct both calls fill, its size set.
    let mut more = unsafe { Thread32First(list.as_raw_handle(), &mut t) } != 0;
    while more {
        if t.th32OwnerProcessID == pid {
            // SAFETY: no pointers; the answer is checked before it is owned.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, t.th32ThreadID) };
            if thread.is_null() {
                why = io::Error::last_os_error();
            } else {
                // SAFETY: just opened, and nobody else's.
                let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
                // SAFETY: an open thread handle with the right to resume.
                match unsafe { ResumeThread(thread.as_raw_handle()) } {
                    u32::MAX => why = io::Error::last_os_error(),
                    0 => {}
                    _ => return Ok(()),
                }
            }
        }
        // SAFETY: as `Thread32First`.
        more = unsafe { Thread32Next(list.as_raw_handle(), &mut t) } != 0;
    }
    Err(why)
}

/// Whether process `pid` exists.
pub fn exists(pid: u32) -> bool {
    crate::os::process(pid).is_ok()
}

/// None to name: the job (`Group`) holds them all.
pub fn descendants(_root: u32) -> Vec<i32> {
    vec![]
}

/// None to name: what a worker started ended with its daemon (`Group`).
pub fn running_in(_folder: &Path) -> Vec<i32> {
    vec![]
}

/// Nothing to send: there are no signals here.
pub fn signal_each(_pids: &[i32], _signal: i32) {}

/// Nothing this process starts from here on holds its stdin, stdout or stderr unless it is given
/// them. Windows hands a child every handle marked so, whatever its own three are: a daemon that
/// held a caller's pipe would keep that caller waiting for as long as it runs.
// ponytail: only these three. Any other handle our caller left inheritable still reaches the
// daemon; std has no stable way to name the ones a child gets.
pub fn keep_stdio() {
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: no pointers; a missing handle is refused and changes nothing. std marks its own
        // copy for a child that is given one.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// The copies `replace_exe` put aside for `dest`, the newest last.
fn aside(dest: &Path) -> Vec<(u32, PathBuf)> {
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let start = format!("{name}.old-");
    let dir = dest.parent().and_then(|d| std::fs::read_dir(d).ok());
    let mut all: Vec<_> = (dir.into_iter().flatten().flatten())
        .filter_map(|e| {
            let n = e.file_name().to_str()?.strip_prefix(&start)?.parse().ok()?;
            Some((n, e.path()))
        })
        .collect();
    all.sort();
    all
}

/// Puts each `new` at its `dest`, which may be running: all of them, or none. A running program
/// can be renamed but not written over or deleted, so the old one is put aside, as
/// `<name>.old-<n>`, until the next start (`sweep_replaced`).
pub fn replace_exe(new: &[(PathBuf, PathBuf)]) -> io::Result<()> {
    let mut done: Vec<(&Path, Option<PathBuf>)> = vec![];
    let swapped = new.iter().try_for_each(|(new, dest)| {
        let old = dest.exists().then(|| {
            let n = aside(dest).last().map_or(1, |(n, _)| n + 1);
            let mut old = dest.clone().into_os_string();
            old.push(format!(".old-{n}"));
            PathBuf::from(old)
        });
        if let Some(old) = &old {
            rename(dest, old)?;
        }
        done.push((dest, old));
        rename(new, dest)
    });
    if swapped.is_err() {
        for (dest, old) in done.iter().rev() {
            let back = match old {
                Some(old) => rename(old, dest),
                None => std::fs::remove_file(dest),
            };
            if let Err(e) = back.or_else(|e| match e.kind() {
                io::ErrorKind::NotFound => Ok(()),
                _ => Err(e),
            }) {
                eprintln!("{} was not put back: {e}", dest.display());
            }
        }
    }
    swapped
}

/// Whether there is no program at `p`: no file, or one that a power cut left empty or blank. One
/// that cannot be opened now (an antivirus holds it) counts as a program.
fn no_program(p: &Path) -> bool {
    let mut start = [0; 2];
    match File::open(p).and_then(|mut f| f.read(&mut start)) {
        Ok(_) => start != *b"MZ",
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Removes what `replace_exe` left beside `dest`, but for a copy that still runs. With no program
/// at `dest`, as when the power went between its two renames, the newest good copy goes back
/// first; while that fails, every copy stays.
pub fn sweep_replaced(dest: &Path) {
    let old = aside(dest);
    if no_program(dest) {
        let good = old.iter().rev().find(|(_, p)| !no_program(p));
        if !good.is_some_and(|(_, p)| rename(p, dest).is_ok()) {
            return;
        }
    }
    for (_, old) in old {
        let _ = std::fs::remove_file(old);
    }
}

/// Puts back a `dest` that a cut short `replace_exe` left only aside. One between its two renames
/// looks the same, so it is given 2 s to finish.
pub fn restore_missing(dest: &Path) {
    let missing = || no_program(dest) && !aside(dest).is_empty();
    if missing() {
        std::thread::sleep(std::time::Duration::from_secs(2));
        if missing() {
            sweep_replaced(dest);
        }
    }
}

/// Runs `c` and exits with its code; returns only when it did not start. It shares this
/// terminal, so it is not `quiet`.
pub fn hand_over(mut c: Command) -> io::Error {
    match c.status() {
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// A folder with the programs `names`, each holding `MZ old <name>`, and the swaps that put a
    /// `MZ new <name>` in their place.
    fn programs(names: &[&str]) -> (tempfile::TempDir, Vec<(PathBuf, PathBuf)>) {
        let dir = tempfile::tempdir().unwrap();
        let swaps = names.iter().map(|n| {
            let (new, dest) = (dir.path().join(format!("{n}.tmp")), dir.path().join(n));
            std::fs::write(&new, format!("MZ new {n}")).unwrap();
            std::fs::write(&dest, format!("MZ old {n}")).unwrap();
            (new, dest)
        });
        let swaps = swaps.collect();
        (dir, swaps)
    }

    fn text(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    #[test]
    fn a_failed_swap_puts_the_old_one_back() {
        let (dir, swaps) = programs(&["w.exe", "l.exe"]);
        std::fs::remove_file(&swaps[1].0).unwrap(); // the second has nothing to put in place
        assert!(replace_exe(&swaps).is_err());
        assert_eq!(text(&swaps[0].1), "MZ old w.exe");
        assert_eq!(text(&swaps[1].1), "MZ old l.exe");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        // One that was not there before is not there after.
        let (_dir, swaps) = programs(&["w.exe", "l.exe"]);
        std::fs::remove_file(&swaps[0].1).unwrap();
        std::fs::remove_file(&swaps[1].0).unwrap();
        assert!(replace_exe(&swaps).is_err());
        assert!(!swaps[0].1.exists());
        assert_eq!(text(&swaps[1].1), "MZ old l.exe");
    }

    #[test]
    fn leftovers_go_at_the_next_start() {
        let (dir, swaps) = programs(&["l.exe"]);
        replace_exe(&swaps).unwrap();
        let dest = &swaps[0].1;
        assert_eq!(text(dest), "MZ new l.exe");
        assert_eq!(text(&dir.path().join("l.exe.old-1")), "MZ old l.exe");
        std::fs::write(dir.path().join("l.exe.old-x"), "not ours").unwrap();
        sweep_replaced(dest);
        assert_eq!(text(dest), "MZ new l.exe");
        assert!(!dir.path().join("l.exe.old-1").exists());
        assert!(dir.path().join("l.exe.old-x").exists());
    }

    #[test]
    fn a_swap_cut_short_is_undone_at_the_next_start() {
        let (dir, swaps) = programs(&["l.exe"]);
        let dest = &swaps[0].1;
        std::fs::write(dir.path().join("l.exe.old-9"), "MZ older").unwrap();
        std::fs::rename(dest, dir.path().join("l.exe.old-10")).unwrap();
        sweep_replaced(dest);
        assert_eq!(text(dest), "MZ old l.exe");
        assert!(aside(dest).is_empty());
    }

    #[test]
    fn a_swap_still_going_on_is_left_to_finish() {
        let (dir, swaps) = programs(&["l.exe"]);
        let (new, dest) = swaps[0].clone();
        let old = dir.path().join("l.exe.old-1");
        std::fs::rename(&dest, &old).unwrap();
        let to = dest.clone();
        let swap = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            std::fs::rename(new, to).unwrap();
        });
        restore_missing(&dest);
        swap.join().unwrap();
        assert_eq!(text(&dest), "MZ new l.exe");
        assert!(old.exists(), "the swap may still need it");
        // Cut short: an empty program, and nobody finishes it.
        std::fs::write(&dest, "").unwrap();
        restore_missing(&dest);
        assert_eq!(text(&dest), "MZ old l.exe");
    }

    #[test]
    fn an_empty_program_counts_as_missing() {
        for lost in ["", "\0\0\0\0"] {
            let (dir, swaps) = programs(&["l.exe"]);
            let dest = &swaps[0].1;
            replace_exe(&swaps).unwrap();
            // The newest copy is no better: the one before it goes back.
            std::fs::write(dir.path().join("l.exe.old-2"), lost).unwrap();
            std::fs::write(dest, lost).unwrap();
            sweep_replaced(dest);
            assert_eq!(text(dest), "MZ old l.exe");
            assert!(aside(dest).is_empty());
        }
        // With no good copy there is nothing to do, and nothing is thrown away.
        let (dir, swaps) = programs(&["l.exe"]);
        std::fs::write(&swaps[0].1, "").unwrap();
        std::fs::write(dir.path().join("l.exe.old-1"), "").unwrap();
        sweep_replaced(&swaps[0].1);
        assert_eq!(aside(&swaps[0].1).len(), 1);
    }

    const HOLDER: &str = "os::windows::proc::tests::starts_one_that_stays";

    #[test]
    #[ignore = "a helper the test below runs"]
    #[allow(clippy::zombie_processes)] // it is to outlive us
    fn starts_one_that_stays() {
        keep_stdio();
        Command::new(crate::os::system_program("ping"))
            .args(["-n", "20", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
    }

    #[test]
    fn what_outlives_us_does_not_hold_our_output() {
        let began = Instant::now();
        // `output` returns when nobody holds the pipes any more.
        let o = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", HOLDER, "--ignored"])
            .output()
            .unwrap();
        assert!(o.status.success());
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
    }

    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    /// A process held open, so that its pid names no other.
    struct Held(OwnedHandle);

    impl Held {
        fn open(pid: u32) -> Held {
            // SAFETY: no pointers; the answer is checked before it is owned.
            let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!h.is_null(), "{pid}: {}", io::Error::last_os_error());
            // SAFETY: just opened, and nobody else's.
            Held(unsafe { OwnedHandle::from_raw_handle(h) })
        }

        /// Whether it ends within `ms`.
        fn ends(&self, ms: u32) -> bool {
            // SAFETY: an open handle with the right to wait.
            unsafe { WaitForSingleObject(self.0.as_raw_handle(), ms) == WAIT_OBJECT_0 }
        }
    }

    /// The `ping` that `parent` started, once there is one.
    fn ping_of(parent: u32) -> Held {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            // SAFETY: no pointers; the answer is checked before it is owned.
            let list = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            assert_ne!(list, INVALID_HANDLE_VALUE);
            // SAFETY: just made, and nobody else's.
            let list = unsafe { OwnedHandle::from_raw_handle(list) };
            let mut p = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            // SAFETY: `p` is the struct both calls fill, its size set.
            let mut more = unsafe { Process32FirstW(list.as_raw_handle(), &mut p) } != 0;
            while more {
                let name = String::from_utf16_lossy(&p.szExeFile).to_lowercase();
                if p.th32ParentProcessID == parent && name.starts_with("ping.exe") {
                    return Held::open(p.th32ProcessID);
                }
                // SAFETY: as `Process32FirstW`.
                more = unsafe { Process32NextW(list.as_raw_handle(), &mut p) } != 0;
            }
            assert!(Instant::now() < until, "{parent} started no ping");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A worker whose first act is to start a child: cmd, then a `ping` of a minute.
    fn harness() -> Command {
        let mut c = Command::new("cmd");
        c.args(["/d", "/c", "ping -n 60 127.0.0.1"]);
        c.stdin(Stdio::null()).stdout(Stdio::null());
        c
    }

    #[tokio::test]
    async fn killing_a_group_takes_grandchildren() {
        let mut c = tokio::process::Command::from(harness());
        let (mut child, group) = Group::spawn(&mut c).unwrap();
        let ping = ping_of(child.id().unwrap());
        assert!(group.alive() && !ping.ends(0));
        group.kill();
        assert!(ping.ends(1_000), "the grandchild outlived its group");
        assert_eq!(child.wait().await.unwrap().code(), Some(1));
        assert!(!group.alive());
    }

    #[test]
    fn a_child_started_at_once_cannot_slip_out() {
        for n in 0..50 {
            let (mut child, group) = Group::spawn_std(&mut harness()).unwrap();
            let ping = ping_of(child.id());
            // The last handle closes: no explicit kill.
            drop(group);
            assert!(ping.ends(1_000), "run {n}: the grandchild slipped out");
            child.wait().unwrap();
        }
    }

    /// `a_dead_daemon_takes_its_workers` runs this in a process of its own, as the daemon.
    #[test]
    #[ignore = "a helper process"]
    fn daemon_with_a_worker() {
        let Some(said) = std::env::var_os("LB_TEST_WORKER_PID") else {
            return;
        };
        let (child, _group) = Group::spawn_std(&mut harness()).unwrap();
        std::fs::write(said, format!("{}\n", child.id())).unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn a_dead_daemon_takes_its_workers() {
        let d = tempfile::tempdir().unwrap();
        let said = d.path().join("pid");
        let mut daemon = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact"])
            .arg("os::windows::proc::tests::daemon_with_a_worker")
            .env("LB_TEST_WORKER_PID", &said)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        let pid: u32 = loop {
            let text = std::fs::read_to_string(&said).unwrap_or_default();
            if let Some(pid) = text.strip_suffix('\n') {
                break pid.parse().unwrap();
            }
            assert!(Instant::now() < until, "no worker started");
            std::thread::sleep(Duration::from_millis(20));
        };
        let (worker, ping) = (Held::open(pid), ping_of(pid));
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        assert!(
            worker.ends(1_000) && ping.ends(1_000),
            "a worker outlived its daemon"
        );
    }

    #[test]
    fn a_command_line_is_counted_as_it_is_quoted() {
        let len = |args: &[&str]| line_len(Command::new("a").args(args));
        for (args, line) in [
            (&[][..], r#""a""#),
            (&["b", "", "c d"], r#""a" b "" "c d""#),
            (&[r#"say "hi""#], r#""a" "say \"hi\"""#),
            (
                &[r#"x\"y"#, r"c:\e f\", r"c:\g\"],
                r#""a" x\\\"y "c:\e f\\" c:\g\"#,
            ),
            (&["é😀"], r#""a" é😀"#),
        ] {
            assert_eq!(len(args), line.encode_utf16().count(), "{line}");
        }
        // The longest line that fits does start; quotes alone can double a message.
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--list", "--exact"]).stdout(Stdio::null());
        let left = MAX_LINE - line_len(&c) - 1;
        let start = |pad: String| {
            let mut c = Command::new(c.get_program());
            c.args(["--list", "--exact"]).arg(pad).stdout(Stdio::null());
            (fits(&c), c.status().is_ok())
        };
        assert_eq!(start("x".repeat(left)), (true, true));
        assert_eq!(start("\"".repeat(left / 2)), (true, true));
        assert_eq!(start("x".repeat(left + 100)), (false, false));
        assert_eq!(start("\"".repeat(left / 2 + 100)), (false, false));
    }

    #[test]
    fn a_cmd_shim_gets_its_arguments_whole() {
        let d = tempfile::tempdir().unwrap();
        // A shim as npm writes one: every argument handed on with `%*`.
        let home = d.path().join("Ana María O'Neil & (co)");
        std::fs::create_dir_all(&home).unwrap();
        let shim = home.join("tool.cmd");
        std::fs::write(&shim, "@echo off\r\npython \"%~dp0tool.py\" %*\r\n").unwrap();
        let show = "import json,sys\nprint(json.dumps(sys.argv[1:]))\n";
        std::fs::write(home.join("tool.py"), show).unwrap();
        let run = |args: &[&str]| {
            let mut c = Command::new(&shim);
            c.args(args).current_dir(d.path()).stdout(Stdio::piped());
            Group::spawn_std(&mut c).map(|(child, _group)| {
                let o = child.wait_with_output().unwrap();
                serde_json::from_slice::<Vec<String>>(&o.stdout).unwrap()
            })
        };
        let args = [
            "plain",
            "two words",
            "",
            r#"say "hi" twice: "ho""#,
            r#"" & echo out> injected.txt & ""#,
            "& echo out> injected.txt",
            "| more",
            "a^b <c> (d) ; , =",
            "%PATH% %CD% 100%",
            "!PATH!",
            r"C:\ends in\",
            r#"back\"slash"#,
            "María",
        ];
        assert_eq!(run(&args).unwrap(), args);
        assert!(!d.path().join("injected.txt").exists());
        // What cmd cannot carry starts nothing.
        for bad in ["two\nlines", "two\r\nlines", "a nul\0"] {
            let e = run(&[bad]).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
    }

    #[test]
    fn a_shim_never_runs_a_program_from_its_working_folder() {
        let d = tempfile::tempdir().unwrap();
        let (bin, repo) = (d.path().join("bin"), d.path().join("repo"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(bin.join("tool.cmd"), "@echo off\r\nlb-no-such\r\n").unwrap();
        std::fs::write(repo.join("lb-no-such.cmd"), "@echo planted\r\n").unwrap();
        let mut c = Command::new(bin.join("tool.cmd"));
        c.current_dir(&repo)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let (child, _group) = Group::spawn_std(&mut c).unwrap();
        let o = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout), "");
        // A path that cmd would expand is refused.
        let e = Group::spawn_std(&mut Command::new(r"C:\%TEMP%\tool.cmd")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }
}
