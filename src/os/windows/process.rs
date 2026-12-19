//! Process facts on Windows.

use crate::os::{short_name, Process};
use crate::Result;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, INVALID_HANDLE_VALUE, STILL_ACTIVE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSEnumerateProcessesW, WTSFreeMemory, WTS_PROCESS_INFOW,
};
use windows_sys::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessId, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Whether `ipc::peer_pid` works here (Claude pushes need it).
// windows: task 21
pub const PEER_PID: bool = false;

/// 1970-01-01 in `FILETIME`'s count: 100 ns steps since 1601.
pub(super) const EPOCH: u64 = 116_444_736_000_000_000;

/// The parent of `pid`; pid 0 when there is none to name: it exited, its id is a later
/// process's now, or it is a service. Any other failure is an error.
pub fn parent(pid: u32) -> Result<Process> {
    Ok(parent_born(pid, None)?)
}

/// The parent of `p` itself: an error when `p.pid` is another process by now.
pub fn parent_of(p: &Process) -> Result<Process> {
    Ok(parent_born(p.pid, Some(p.birth_micros))?)
}

/// `pid`'s facts; an error once it has exited, even while something still holds it open.
pub fn process(pid: u32) -> Result<Process> {
    let h = open(pid)?;
    let birth = birth(&h)?.ok_or_else(gone)?;
    Ok(facts(pid, &h, birth)?)
}

/// When `pid` started, milliseconds since the Unix epoch.
pub fn started_ms(pid: u32) -> Result<u64> {
    let birth = birth(&open(pid)?)?.ok_or_else(gone)?;
    Ok(birth / 1000)
}

/// This computer's short host name; empty when the OS will not say.
pub fn hostname() -> String {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: the buffer's length is passed alongside the pointer.
    let ok = unsafe {
        GetComputerNameExW(ComputerNamePhysicalDnsHostname, buf.as_mut_ptr(), &mut len) != 0
    };
    if !ok {
        return String::new();
    }
    short_name(&String::from_utf16_lossy(&buf[..len as usize]))
}

/// What ends a chain: the walk stops at a pid of 1 or less, as at launchd or init.
fn end() -> Process {
    Process {
        pid: 0,
        birth_micros: 0,
        executable: PathBuf::new(),
    }
}

fn gone() -> io::Error {
    io::ErrorKind::NotFound.into()
}

fn parent_born(pid: u32, birth_micros: Option<u64>) -> io::Result<Process> {
    // Held to the end: while a handle is open, Windows gives its pid to no other process.
    let child = open(pid)?;
    let born = birth(&child)?.ok_or_else(gone)?;
    if birth_micros.is_some_and(|b| b != born) {
        return Err(io::Error::other(format!("{pid} is another process now")));
    }
    let ppid = parent_id(pid)?;
    if ppid == 0 {
        return Ok(end());
    }
    let h = match open(ppid) {
        Ok(h) => h,
        Err(e) => {
            return match e.raw_os_error().map(|c| c as u32) {
                Some(ERROR_INVALID_PARAMETER) => Ok(end()), // no such process
                Some(ERROR_ACCESS_DENIED) => refused(session_of(ppid)),
                _ => Err(e),
            };
        }
    };
    match birth(&h)? {
        Some(b) if !end_of_chain(born, b) => facts(ppid, &h, b),
        _ => Ok(end()),
    }
}

/// Whether a parent id names no parent: that process started after the child, so the parent
/// exited and its id was used again.
// ponytail: start times are wall clock, so a clock set back between an agent's start and its
// child's, by more than the time between them, ends the chain early. Windows documents no other
// start time.
fn end_of_chain(child_birth: u64, parent_birth: u64) -> bool {
    parent_birth > child_birth
}

/// What a parent that may not be opened is, by its session: a service (session 0, where no
/// person's programs run) ends the chain; anything else might be an agent, so it is an error.
fn refused(session: Option<u32>) -> io::Result<Process> {
    match session {
        Some(0) => Ok(end()),
        _ => Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)),
    }
}

/// `pid`'s session, from the service that keeps sessions: `ProcessIdToSessionId` is refused for
/// just the processes that may not be opened. `None` when it does not say.
fn session_of(pid: u32) -> Option<u32> {
    let mut list: *mut WTS_PROCESS_INFOW = std::ptr::null_mut();
    let mut n = 0;
    // SAFETY: a null server is this computer; version 1 fills `list` and `n`.
    if unsafe { WTSEnumerateProcessesW(std::ptr::null_mut(), 0, 1, &mut list, &mut n) } == 0 {
        return None;
    }
    // SAFETY: the call above filled `n` entries at `list`, which lives until it is freed below.
    let all = unsafe { std::slice::from_raw_parts(list, n as usize) };
    let found = all.iter().find(|p| p.ProcessId == pid).map(|p| p.SessionId);
    // SAFETY: allocated by the call above, freed once, not read again.
    unsafe { WTSFreeMemory(list.cast()) };
    found
}

/// The pid of the process that started `pid`, whether or not it still runs.
fn parent_id(pid: u32) -> io::Result<u32> {
    // SAFETY: no pointers; the result is checked before it is owned.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle that nothing else closes.
    let snap = unsafe { OwnedHandle::from_raw_handle(snap) };
    // SAFETY: plain data, for which zeroes are valid.
    let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: a live snapshot, and an entry whose size is set.
    let mut more = unsafe { Process32FirstW(snap.as_raw_handle(), &mut e) };
    while more != 0 {
        if e.th32ProcessID == pid {
            return Ok(e.th32ParentProcessID);
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap.as_raw_handle(), &mut e) };
    }
    Err(io::ErrorKind::NotFound.into())
}

/// Opens `pid` to ask about it; while the handle lives, Windows gives that pid to no other
/// process.
pub(super) fn open(pid: u32) -> io::Result<OwnedHandle> {
    // SAFETY: no pointers; the result is checked before it is owned.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle that nothing else closes.
    let h = unsafe { OwnedHandle::from_raw_handle(h) };
    // `OpenProcess` ignores a pid's two lowest bits: 4001 opens process 4000.
    // SAFETY: a live process handle.
    if unsafe { GetProcessId(h.as_raw_handle()) } != pid {
        return Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER as i32));
    }
    Ok(h)
}

/// When the process started, in microseconds since 1970; `None` when it has exited.
fn birth(h: &OwnedHandle) -> io::Result<Option<u64>> {
    let mut code = 0;
    // SAFETY: a live process handle and one out pointer.
    if unsafe { GetExitCodeProcess(h.as_raw_handle(), &mut code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // One that exited with this very code looks alive, and then has no path: an error (`facts`).
    if code != STILL_ACTIVE as u32 {
        return Ok(None);
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut born, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: a live process handle and four out pointers.
    let ok = unsafe {
        GetProcessTimes(
            h.as_raw_handle(),
            &mut born,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let born = u64::from(born.dwHighDateTime) << 32 | u64::from(born.dwLowDateTime);
    Ok(Some(born.saturating_sub(EPOCH) / 10))
}

fn facts(pid: u32, h: &OwnedHandle, birth_micros: u64) -> io::Result<Process> {
    // The longest path Windows has.
    let mut buf = vec![0u16; 32_768];
    let mut len = buf.len() as u32;
    // SAFETY: a live process handle; the buffer's length is passed alongside the pointer.
    if unsafe { QueryFullProcessImageNameW(h.as_raw_handle(), 0, buf.as_mut_ptr(), &mut len) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Process {
        pid,
        birth_micros,
        executable: OsString::from_wide(&buf[..len as usize]).into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    const SLEEPER: &str = "os::windows::process::tests::says_its_pid_and_sleeps";

    #[test]
    #[ignore = "a helper the tests below run"]
    fn says_its_pid_and_sleeps() {
        println!("\n{}", std::process::id());
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    /// Starts `c`; it and the pid `SLEEPER` prints.
    fn sleeper(c: &mut Command) -> (Child, u32) {
        let mut child = c.stdout(Stdio::piped()).spawn().unwrap();
        let pid = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .find_map(|l| l.ok()?.trim().parse().ok())
            .unwrap();
        (child, pid)
    }

    fn end_it(pid: u32) {
        let kill = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output();
        assert!(kill.unwrap().status.success());
    }

    #[test]
    fn my_parent_started_before_me() {
        let me = process(std::process::id()).unwrap();
        let above = parent(me.pid).unwrap();
        assert!(above.birth_micros <= me.birth_micros);
        assert!(above.pid != 0 && above.executable.exists(), "{above:?}");
        assert_eq!(parent_of(&me).unwrap(), above);
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
        assert!(now.abs_diff(started_ms(me.pid).unwrap()) < 3_600_000);
        assert!(!hostname().is_empty());
    }

    #[test]
    fn a_reused_pid_has_no_parent_to_tell() {
        let mut me = process(std::process::id()).unwrap();
        me.birth_micros -= 1;
        assert!(parent_of(&me).is_err());
    }

    #[test]
    fn a_parent_that_exited_ends_the_chain() {
        let me = std::env::current_exe().unwrap();
        let line = format!(
            r#"/d /s /c "start "" /b "{}" --exact {SLEEPER} --ignored --nocapture""#,
            me.display()
        );
        let (mut cmd, pid) = sleeper(Command::new("cmd").raw_arg(line));
        cmd.wait().unwrap();
        // `cmd` still holds the exited process open here, so its pid is not free yet.
        assert!(process(cmd.id()).is_err());
        assert_eq!(parent(pid).unwrap(), end());
        drop(cmd);
        assert_eq!(parent(pid).unwrap(), end());
        end_it(pid);
    }

    #[test]
    fn a_younger_parent_is_not_a_parent() {
        assert!(end_of_chain(100, 101));
        assert!(!end_of_chain(100, 100));
        assert!(!end_of_chain(100, 99));
    }

    #[test]
    fn a_process_that_is_not_there_is_an_error() {
        assert!(process(0xFFFF_FFF0).is_err());
        assert!(parent(0xFFFF_FFF0).is_err());
        assert!(process(0).is_err());
        // Windows itself would open this process for that pid.
        assert!(process(std::process::id() + 1).is_err());
    }

    #[test]
    fn a_refused_service_ends_the_chain_and_another_refusal_is_an_error() {
        assert_eq!(refused(Some(0)).unwrap(), end());
        assert!(refused(Some(1)).is_err());
        assert!(refused(None).is_err());
    }

    #[test]
    fn the_session_of_a_refused_process_is_known() {
        let out = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq services.exe", "/FO", "CSV", "/NH"])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        let services = out.split('"').nth(3).unwrap().parse().unwrap();
        assert_eq!(session_of(services), Some(0));
        assert_eq!(session_of(0xFFFF_FFF0), None);
    }

    #[test]
    fn a_long_or_accented_path_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        // As `\\?\`: the only form in which Windows starts a program from a path this long.
        let dir = dir.path().canonicalize().unwrap();
        let exe = dir.join("é").join("x".repeat(200)).join("program.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let args = ["--exact", SLEEPER, "--ignored", "--nocapture"];
        let (mut child, pid) = sleeper(Command::new(&exe).args(args));
        assert_eq!(pid, child.id());
        let seen = process(pid).unwrap().executable;
        assert_eq!(seen.canonicalize().unwrap(), exe);
        child.kill().unwrap();
        child.wait().unwrap();
        // What was killed is gone, though `child` holds it open.
        assert!(process(pid).is_err());
    }
}
