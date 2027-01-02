//! The daemon as a Windows process: what ends it, what must not, and what nobody sees.
#![cfg(windows)]

#[path = "common/name.rs"]
mod name;
use lightbulb::os::ipc::connect_blocking;
use lightbulb::os::proc::{exists, lock_holder};
use lightbulb::{daemon, paths};
use name::named;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
};

/// The program under test: `$LIGHTBULB_TEST_BIN`, else the one cargo built.
fn bin_exe() -> &'static str {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        std::env::var("LIGHTBULB_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_lightbulb").into())
    })
}
const WAIT: Duration = Duration::from_secs(20);

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The answer's line to `op`, `None` when nobody answers.
fn ask(dir: &Path, op: &str) -> Option<String> {
    let mut s = connect_blocking(&dir.join(paths::SOCKET)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    writeln!(s, r#"{{"id":1,"op":"{op}"}}"#).ok()?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).ok()?;
    line.contains("\"ok\":true").then_some(line)
}

/// Stops the daemon of `dir` and waits until it is gone.
fn shutdown(dir: &Path) {
    let pid = lock_holder(dir).unwrap();
    ask(dir, "shutdown").unwrap();
    until("the daemon ends", || !exists(pid));
    assert!(!dir.join(paths::SOCKET).exists());
}

/// As a hook or an agent's shell does: starts the daemon, with the stdin, stdout and stderr it
/// was itself given.
#[test]
#[ignore = "a helper process"]
fn starts_a_daemon() {
    let Some(dir) = std::env::var_os("LB_DIR").map(PathBuf::from) else {
        return;
    };
    // Until it is told to: by then it is in its job.
    std::io::stdin().read_line(&mut String::new()).unwrap();
    daemon::ensure_running_at(Path::new(bin_exe()), &dir, WAIT).unwrap();
    println!("\nstarted");
    if std::env::var_os("LB_STAY").is_some() {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn starter(dir: &Path) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "starts_a_daemon", "--ignored", "--nocapture"])
        .env("LB_DIR", dir)
        .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
        .env("LIGHTBULB_CONNECT_CLAUDE_HOME", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

/// Whoever reads the output of what started the daemon sees its end: the daemon holds none of it.
#[test]
fn a_daemon_keeps_nobodys_output_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = starter(dir.path()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let (done, read) = mpsc::channel();
    std::thread::spawn(move || done.send(child.wait_with_output()));
    let o = read.recv_timeout(WAIT * 2);
    let up = ask(dir.path(), "ping").is_some();
    if up {
        shutdown(dir.path());
    }
    let o = o.expect("its output never ended").unwrap();
    assert!(o.status.success() && up, "{o:?}");
}

/// Windows keeps every process's current folder from being deleted: the daemon must not sit in the
/// project of whoever started it. The state folder is named from there, and keeps its meaning.
#[test]
fn a_daemon_does_not_hold_its_callers_folder() {
    let (state, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let relative = Path::new("..").join(state.path().file_name().unwrap());
    let mut child = starter(&relative)
        .env("LIGHTBULB_CONNECT_CLAUDE_HOME", state.path())
        .current_dir(project.path())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{o:?}");
    let (path, gone) = (project.path().to_path_buf(), project.close());
    let up = ask(state.path(), "ping").is_some();
    if up {
        shutdown(state.path());
    }
    assert!(up, "no daemon answers in {}", state.path().display());
    gone.unwrap();
    assert!(!path.exists());
}

#[test]
fn a_daemon_outlives_the_job_that_started_it() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: no attributes and no name.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    assert!(!job.is_null());
    // SAFETY: just made, and nobody else's.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    // SAFETY: the pointer and the size are `limits`', the struct this class takes.
    let set = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        )
    };
    assert_ne!(set, 0);
    let mut child = starter(dir.path()).env("LB_STAY", "1").spawn().unwrap();
    // SAFETY: two open handles.
    let put = unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
    assert_ne!(put, 0);
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let said = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(said.map_while(Result::ok).any(|l| l == "started"));
    let pid = lock_holder(dir.path()).unwrap();
    drop(job);
    child.wait().unwrap(); // the job took it
    std::thread::sleep(Duration::from_millis(500));
    assert!(exists(pid), "the daemon went with the job");
    assert!(ask(dir.path(), "ping").is_some());
    shutdown(dir.path());
}

/// The processes whose parent is `pid`.
fn children(pid: u32) -> HashSet<u32> {
    // SAFETY: no pointers.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    // SAFETY: just made, and nobody else's; a failed one is refused below.
    let snap = unsafe { OwnedHandle::from_raw_handle(snap) };
    let mut e = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = HashSet::new();
    // SAFETY: a snapshot of processes, and an entry that says its size.
    let mut more = unsafe { Process32FirstW(snap.as_raw_handle(), &mut e) };
    assert_ne!(more, 0);
    while more != 0 {
        if e.th32ParentProcessID == pid {
            found.insert(e.th32ProcessID);
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap.as_raw_handle(), &mut e) };
    }
    found
}

/// The processes with a window on the screen.
fn with_windows() -> HashSet<u32> {
    unsafe extern "system" fn each(w: HWND, found: LPARAM) -> BOOL {
        let mut pid = 0;
        // SAFETY: a window's handle, good or gone, and one out pointer.
        unsafe { GetWindowThreadProcessId(w, &mut pid) };
        // SAFETY: a window's handle, good or gone.
        if unsafe { IsWindowVisible(w) } != 0 {
            // SAFETY: the set `with_windows` passes, which outlives the call and is used by
            // nothing else meanwhile.
            unsafe { &mut *(found as *mut HashSet<u32>) }.insert(pid);
        }
        1
    }
    let mut found = HashSet::new();
    // SAFETY: `each` takes the set passed along.
    unsafe { EnumWindows(Some(each), std::ptr::from_mut(&mut found) as LPARAM) };
    found
}

#[test]
fn a_daemon_opens_no_window() {
    let dir = tempfile::tempdir().unwrap();
    daemon::ensure_running_at(Path::new(bin_exe()), dir.path(), WAIT).unwrap();
    let pid = lock_holder(dir.path()).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    let mut seen = false;
    while !seen && Instant::now() < until {
        let mut its = children(pid);
        its.insert(pid);
        seen = !its.is_disjoint(&with_windows());
        std::thread::sleep(Duration::from_millis(50));
    }
    shutdown(dir.path());
    assert!(!seen, "a window of the daemon's was on the screen");
}

/// `lightbulb daemon` on this console, as a person runs it, answering.
fn in_this_console(dir: &Path) -> Child {
    let child = Command::new(bin_exe())
        .arg("daemon")
        .env(paths::HOME_ENV, dir)
        .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
        .env("LIGHTBULB_CONNECT_CLAUDE_HOME", dir)
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the daemon answers", || ask(dir, "ping").is_some());
    child
}

#[test]
fn stopping_removes_the_sock_file() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join(paths::SOCKET);
    let mut child = in_this_console(dir.path());
    assert!(sock.exists());
    ask(dir.path(), "shutdown").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(!sock.exists());

    let mut child = in_this_console(dir.path());
    // SAFETY: no pointers; the group is the child's own.
    assert_ne!(
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) },
        0
    );
    assert!(
        child.wait().unwrap().success(),
        "it was not asked, but ended"
    );
    assert!(!sock.exists());
}

/// Codex ends a hook after 5 s, before the hook could stop the daemon it started.
#[test]
fn a_caller_ended_halfway_leaves_no_waiting_daemon() {
    let state = tempfile::tempdir().unwrap();
    // Another process holds the lock, and answers nobody.
    let lock = std::fs::File::create(state.path().join("daemon.lock")).unwrap();
    lock.lock().unwrap();
    let mut caller = Command::new(bin_exe())
        .arg("who")
        .env(paths::HOME_ENV, state.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut started = HashSet::new();
    until("the caller starts a daemon", || {
        started = children(caller.id());
        !started.is_empty()
    });
    caller.kill().unwrap();
    caller.wait().unwrap();
    until("the daemon gives up", || {
        !started.iter().any(|pid| exists(*pid))
    });
    let log = std::fs::read_to_string(state.path().join("daemon.log")).unwrap();
    assert!(log.contains("another engine holds this state dir"), "{log}");
}

#[test]
fn a_directly_started_daemon_in_the_default_folder_is_the_installed_one() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join(".lightbulb").join("connect");
    let program = name::canonical(home.path());
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::copy(bin_exe(), &program).unwrap();
    // Only an installed daemon clears what an update left; with no setup before it, that is all
    // it does.
    let left = program.with_file_name(named("lightbulb.exe.old-1"));
    std::fs::copy(bin_exe(), &left).unwrap();
    let o = Command::new(&program)
        .arg("who")
        .env_remove(paths::HOME_ENV)
        .env("USERPROFILE", home.path())
        .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    until("the leftover goes", || !left.exists());
    shutdown(&state);
}

/// A daemon of a program of its own, waiting behind this process for `dir`'s lock.
fn waiter(dir: &Path) -> (Child, PathBuf, std::fs::File) {
    let lock = std::fs::File::create(dir.join("daemon.lock")).unwrap();
    lock.lock().unwrap();
    let program = dir.join("lightbulb.exe");
    std::fs::copy(bin_exe(), &program).unwrap();
    let mut child = Command::new(&program)
        .arg("daemon")
        .env(paths::HOME_ENV, dir)
        .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Nothing tells that it waits; by now it does.
    std::thread::sleep(Duration::from_secs(3));
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(lock_holder(dir), None);
    (child, program, lock)
}

#[test]
fn a_daemon_that_waited_serves_when_its_program_is_still_there() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _, lock) = waiter(dir.path());
    drop(lock);
    until("it answers", || ask(dir.path(), "ping").is_some());
    assert_eq!(lock_holder(dir.path()), Some(child.id()));
    ask(dir.path(), "shutdown").unwrap();
    assert!(child.wait().unwrap().success());
}

/// An update installed by the daemon that held the lock: the old program behind it must not serve.
#[test]
fn a_daemon_that_waited_hands_over_to_the_program_that_replaced_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, program, lock) = waiter(dir.path());
    let new = dir.path().join("new.tmp");
    std::fs::copy(bin_exe(), &new).unwrap();
    lightbulb::os::proc::replace_exe(&[(new, program)]).unwrap();
    drop(lock);
    until("the new one answers", || ask(dir.path(), "ping").is_some());
    let serves = lock_holder(dir.path()).unwrap();
    assert_ne!(serves, child.id());
    assert!(children(child.id()).contains(&serves));
    ask(dir.path(), "shutdown").unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_daemon_that_waited_ends_when_its_program_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, program, lock) = waiter(dir.path());
    std::fs::rename(&program, dir.path().join("lightbulb.exe.old-1")).unwrap();
    drop(lock);
    assert_eq!(child.wait().unwrap().code(), Some(1));
    // It opened and wrote nothing.
    assert_eq!(lock_holder(dir.path()), None);
    assert!(!dir.path().join("state.db").exists());
}

/// Clients that connect and never read hold up nobody else.
#[test]
fn clients_that_never_read_hold_up_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = in_this_console(dir.path());
    let sock = std::fs::read_to_string(dir.path().join(paths::SOCKET)).unwrap();
    let name = sock.lines().next().unwrap();
    let mut silent = vec![];
    until("all are connected", || {
        let pipe = std::fs::File::options().read(true).write(true).open(name);
        silent.extend(pipe.ok()); // one can be busy for a moment
        silent.len() == 20
    });
    assert!(ask(dir.path(), "ping").is_some());
    drop(silent);
    ask(dir.path(), "shutdown").unwrap();
    assert!(child.wait().unwrap().success());
}
