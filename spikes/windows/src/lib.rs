//! What the spikes share. Throwaway: deleted in Task 3.
#![cfg(windows)]
use std::collections::HashMap;
use std::io;
use std::process::Command;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::RemoteDesktop::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn unwide(s: &[u16]) -> String {
    String::from_utf16_lossy(s.split(|c| *c == 0).next().unwrap())
}

/// `ok`, or the number Windows gave.
pub fn code<T>(r: &io::Result<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("error {}", e.raw_os_error().unwrap_or(-1)),
    }
}

pub fn unique() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    format!("{}-{}", std::process::id(), t.unwrap().as_nanos())
}

pub fn my_sid() -> String {
    let out = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    s.trim()
        .rsplit(',')
        .next()
        .unwrap()
        .trim_matches('"')
        .into()
}

/// Integrity label and whether the Administrators group is in the token.
pub fn who() -> String {
    let out = Command::new("whoami")
        .args(["/groups", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    let level = s
        .lines()
        .find_map(|l| l.split('"').find(|f| f.starts_with("S-1-16-")));
    let admin = s.contains("S-1-5-32-544");
    format!(
        "sid {} administrators={admin} integrity={}",
        my_sid(),
        level.unwrap_or("?")
    )
}

/// A security descriptor for CreateNamedPipe. Leaked on purpose.
pub fn security(sddl: &str) -> SECURITY_ATTRIBUTES {
    let mut sd = null_mut();
    // SAFETY: a NUL-terminated string in, one pointer out.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(sddl).as_ptr(),
            1,
            &mut sd,
            null_mut(),
        )
    };
    assert!(ok != 0, "{sddl}: {}", io::Error::last_os_error());
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    }
}

/// (pid, parent pid, name) of every process.
pub fn processes() -> Vec<(u32, u32, String)> {
    let mut all = vec![];
    // SAFETY: the entry's size is set; the snapshot is closed once.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        assert!(snap != INVALID_HANDLE_VALUE);
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e);
        while more != 0 {
            all.push((e.th32ProcessID, e.th32ParentProcessID, unwide(&e.szExeFile)));
            more = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    all
}

pub fn session_of(pid: u32) -> io::Result<u32> {
    let mut s = u32::MAX;
    // SAFETY: one out pointer.
    match unsafe { ProcessIdToSessionId(pid, &mut s) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(s),
    }
}

/// pid -> session, from the service that keeps sessions: a second opinion on `session_of`.
pub fn sessions() -> HashMap<u32, u32> {
    let (mut p, mut n) = (null_mut(), 0);
    // SAFETY: the list is read before it is freed.
    unsafe {
        let ok = WTSEnumerateProcessesW(null_mut(), 0, 1, &mut p, &mut n);
        assert!(
            ok != 0,
            "WTSEnumerateProcesses: {}",
            io::Error::last_os_error()
        );
        let list = std::slice::from_raw_parts(p, n as usize);
        let map = list.iter().map(|i| (i.ProcessId, i.SessionId)).collect();
        WTSFreeMemory(p as _);
        map
    }
}

/// The program's path, asked the way the daemon will.
pub fn open_limited(pid: u32) -> io::Result<String> {
    // SAFETY: the handle is closed once; the buffer's length is passed.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let (mut buf, mut len) = ([0u16; 1024], 1024);
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        let path = match ok {
            0 => format!("(open worked, path: {})", io::Error::last_os_error()),
            _ => unwide(&buf),
        };
        CloseHandle(h);
        Ok(path)
    }
}

/// (pid, class, window) of every visible top-level window.
pub fn visible_windows() -> Vec<(u32, String, usize)> {
    unsafe extern "system" fn each(w: HWND, out: LPARAM) -> i32 {
        // SAFETY: `out` is the Vec below, alive for the whole call.
        unsafe {
            if IsWindowVisible(w) != 0 {
                let (mut pid, mut class) = (0, [0u16; 128]);
                GetWindowThreadProcessId(w, &mut pid);
                GetClassNameW(w, class.as_mut_ptr(), 128);
                (*(out as *mut Vec<(u32, String, usize)>)).push((pid, unwide(&class), w as usize));
            }
        }
        1
    }
    let mut all: Vec<(u32, String, usize)> = vec![];
    // SAFETY: the callback only runs during this call.
    unsafe { EnumWindows(Some(each), &mut all as *mut _ as LPARAM) };
    all
}

/// Where this process lives: its session, that session's state, and whether its window station is shown.
pub fn desktop() -> String {
    // SAFETY: plain out pointers; the WTS buffer holds one i32 and is freed once.
    unsafe {
        let session = session_of(std::process::id()).unwrap();
        let (mut p, mut n) = (null_mut(), 0);
        let state =
            match WTSQuerySessionInformationW(null_mut(), session, WTSConnectState, &mut p, &mut n)
            {
                0 => format!("error {}", GetLastError()),
                _ => {
                    let s = *(p as *const i32);
                    WTSFreeMemory(p as _);
                    s.to_string()
                }
            };
        let mut f: USEROBJECTFLAGS = std::mem::zeroed();
        let size = size_of::<USEROBJECTFLAGS>() as u32;
        GetUserObjectInformationW(
            GetProcessWindowStation() as _,
            UOI_FLAGS,
            &mut f as *mut _ as _,
            size,
            null_mut(),
        );
        format!(
            "session={session} console_session={} state={state} (0 is active) station_shown={} visible_windows={}",
            WTSGetActiveConsoleSessionId(),
            f.dwFlags & 1 != 0,
            visible_windows().len()
        )
    }
}

/// The 8.3 form of a path, or the path itself where the disk keeps none.
pub fn short_path(p: &str) -> String {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let mut buf = [0u16; 1024];
    // SAFETY: a NUL-terminated string and a buffer with its length.
    let n = unsafe { GetShortPathNameW(wide(p).as_ptr(), buf.as_mut_ptr(), 1024) };
    assert!(n > 0, "{}", io::Error::last_os_error());
    unwide(&buf)
}

/// Makes one more instance of a pipe, to see whether somebody else can join the name.
pub fn add_instance(name: &str) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::CreateNamedPipeW;
    // SAFETY: a NUL-terminated name; the handle is closed once.
    unsafe {
        let h = CreateNamedPipeW(
            wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX,
            0,
            255,
            512,
            512,
            0,
            null(),
        );
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(h);
    }
    Ok(())
}

/// Runs the helper as a throwaway standard user and returns what it printed.
pub fn as_standard_user(helper: &str, args: &str) -> String {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "\\standard-user.ps1");
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            script,
        ])
        .args(["-Program", helper, "-Arguments", args])
        // Set by pwsh for its own modules; Windows PowerShell cannot load those.
        .env_remove("PSModulePath")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).replace('\r', "");
    for l in text.lines().filter(|l| !l.is_empty()) {
        println!("  [standard user] {l}");
    }
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?} {err}", out.status.code());
    assert!(text.contains("user removed: True"));
    let who = text.lines().find(|l| l.starts_with("who: ")).unwrap();
    assert!(who.contains("administrators=false"), "{who}");
    assert!(!who.contains(&my_sid()), "that is the same user");
    text
}

pub const SCHTASKS: &str = r"C:\Windows\System32\schtasks.exe";

/// Task XML as the plan writes it, for `triggers`, run as `sid` with `logon`.
pub fn task_xml(sid: &str, triggers: &str, logon: &str, program: &str, args: &str) -> Vec<u8> {
    let x = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>{triggers}</Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>{logon}</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure><Interval>PT1M</Interval><Count>255</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author"><Exec><Command>{program}</Command><Arguments>{args}</Arguments></Exec></Actions>
</Task>"#
    );
    [0xFF, 0xFE]
        .into_iter()
        .chain(x.encode_utf16().flat_map(u16::to_le_bytes))
        .collect()
}

/// Runs schtasks; its exit code and words.
pub fn schtasks(args: &[&str]) -> (i32, String) {
    let o = Command::new(SCHTASKS).args(args).output().unwrap();
    let text = [o.stdout, o.stderr].concat();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&text).trim().to_string(),
    )
}
