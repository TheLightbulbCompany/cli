//! The background service (a Scheduled Task of this user's) and the install folder on this
//! user's PATH.

use crate::cli::{real_home, real_home_given, stop_daemon};
use crate::os::proc::quiet;
use crate::os::{files, system_program, xml};
use crate::{paths, Result};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::ptr::null_mut;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, E_ACCESSDENIED,
};
use windows_sys::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_EXPAND_SZ, RRF_NOEXPAND,
    RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

pub use crate::os::Status;

/// What runs the service.
pub const KIND: Option<&str> = Some("Task Scheduler");

/// Whether `home` is this account's own (`real_home_given`): for any other, a test's or a
/// sandbox's, neither the task nor PATH is touched.
fn real(home: &Path) -> bool {
    real_home_given(
        std::env::var_os(paths::HOME_ENV).is_some(),
        Some(home.into()),
    )
}

/// The task's name. Everyone on the computer shares the names, so it holds this user's SID.
fn name() -> io::Result<String> {
    Ok(format!("Lightbulb {}", files::user_sid()?))
}

/// The task as it was last given to Task Scheduler, which gives back only its own wording of it.
fn definition(home: &Path) -> PathBuf {
    let dir = home.join(".lightbulb").join("connect");
    dir.join("task.xml")
}

/// The task that keeps `exe daemon` running: from sign-in, and every minute, which does nothing
/// while it runs (Task Scheduler has no shorter way back after a crash). Without a time limit in its
/// settings a task has one of 72 hours; the limits on the triggers are a precaution. The usual
/// priority, 7, is below normal.
fn task(exe: &Path, sid: &str) -> String {
    // The starter beside it: started by a task, `lightbulb.exe` itself would open a window.
    let starter = xml(&exe.with_file_name(super::HELPERS[0]).to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><UserId>{sid}</UserId></LogonTrigger>
    <TimeTrigger><Enabled>true</Enabled><StartBoundary>2020-01-01T00:00:00</StartBoundary><Repetition><Interval>PT1M</Interval></Repetition><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></TimeTrigger>
  </Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure><Interval>PT1M</Interval><Count>255</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author"><Exec><Command>{starter}</Command><Arguments>daemon</Arguments></Exec></Actions>
</Task>
"#
    )
}

/// `task` as the bytes `schtasks` reads: UTF-16 with its mark.
fn bytes(exe: &Path) -> Result<Vec<u8>> {
    let task = task(exe, files::user_sid()?);
    let units = std::iter::once(0xFEFF).chain(task.encode_utf16());
    Ok(units.flat_map(u16::to_le_bytes).collect())
}

/// How long one call of `schtasks` may take when a person waits for it (`setup`, `doctor`), and
/// when a hook does, which its agent ends after 5 s.
const LIMIT: Duration = Duration::from_secs(15);
const HOOK_LIMIT: Duration = Duration::from_secs(3);

fn schtasks(args: &[&str], limit: Duration) -> io::Result<Output> {
    output_within(
        quiet(Command::new(system_program("schtasks")).args(args)),
        limit,
    )
}

/// `c.output()`, but `c` is ended, and that is an error, when it takes longer than `limit`.
pub(super) fn output_within(c: &mut Command, limit: Duration) -> io::Result<Output> {
    let end = Instant::now() + limit;
    let c = c.stdin(Stdio::null()).stdout(Stdio::piped());
    let mut child = c.stderr(Stdio::piped()).spawn()?;
    // Read on threads: a full pipe would keep it from ending.
    let stdout = read(child.stdout.take());
    let stderr = read(child.stderr.take());
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            let what = c.get_program().to_string_lossy();
            let words = format!("{what} did not finish within {} s", limit.as_secs());
            return Err(io::Error::new(io::ErrorKind::TimedOut, words));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn read(from: Option<impl io::Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut all = vec![];
        let _ = from.map(|mut f| f.read_to_end(&mut all));
        all
    })
}

/// `schtasks verb /TN <our task> more`; what it printed, or why it did not: `NotFound` (there is
/// no such task) and `PermissionDenied` are told apart.
fn ask(verb: &str, more: &[&str]) -> io::Result<String> {
    ask_within(LIMIT, verb, more)
}

fn ask_within(limit: Duration, verb: &str, more: &[&str]) -> io::Result<String> {
    let name = name()?;
    let args = [&[verb, "/TN", name.as_str()], more].concat();
    let o = schtasks(&args, limit)?;
    if o.status.success() {
        return Ok(String::from_utf8_lossy(&o.stdout).into_owned());
    }
    // Its words are in this computer's language and its exit code is 1 for everything; asked
    // again this way it exits with the number.
    let again = schtasks(&[&args[..], &["/HRESULT"]].concat(), limit)?;
    if again.status.success() {
        return Ok(String::from_utf8_lossy(&again.stdout).into_owned());
    }
    let words = String::from_utf8_lossy(&o.stderr).trim().to_string();
    Err(match again.status.code() {
        Some(E_ACCESSDENIED) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("A task made from an administrator terminal is in the way. Open PowerShell as administrator and run: schtasks /Delete /F /TN \"{name}\""),
        ),
        Some(NO_SUCH_TASK) => io::Error::new(io::ErrorKind::NotFound, words),
        _ => io::Error::other(words),
    })
}

/// `ERROR_FILE_NOT_FOUND` as an HRESULT.
const NO_SUCH_TASK: i32 = 0x8007_0002_u32 as i32;

/// Whether `query`, an answer to `/Query`, says there is no task. Any other error (access denied, no
/// answer in time) does not say so.
fn gone(query: &io::Result<String>) -> bool {
    (query.as_ref()).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn create(definition: &Path) -> io::Result<()> {
    ask("/Create", &["/F", "/XML", &definition.to_string_lossy()]).map(drop)
}

/// Gives Task Scheduler the task that runs `exe`, and keeps the definition it took.
fn write(home: &Path, exe: &Path) -> Result<()> {
    let starter = exe.with_file_name(super::HELPERS[0]);
    if !starter.is_file() {
        return Err(format!("{} is missing.", starter.display()).into());
    }
    let file = definition(home);
    std::fs::create_dir_all(file.parent().unwrap())?;
    let new = file.with_extension("new");
    std::fs::write(&new, bytes(exe)?)?;
    if real(home) {
        create(&new)?;
    }
    Ok(files::rename(&new, &file)?)
}

/// Whether the task was made (a person may have deleted it since).
pub fn installed(home: &Path) -> bool {
    definition(home).exists()
}

/// Whether the last task made is the one that runs `exe`.
pub fn current(home: &Path, exe: &Path) -> bool {
    let had = std::fs::read(definition(home)).ok();
    had.is_some() && had == bytes(exe).ok()
}

/// Makes the task again when it is gone or turned off. The daemon that runs now is left alone: the
/// task's own waits for it to end.
pub fn load(home: &Path) {
    if real(home) && !status(home).enabled {
        if let Err(e) = create(&definition(home)) {
            eprintln!("Background service: {e}");
        }
    }
}

/// Makes the task that runs `exe daemon` and starts it, after stopping the daemon that runs now,
/// so the one that answers after is `exe`'s.
pub fn install(home: &Path, exe: &Path) -> Result<bool> {
    // The task first: one that is refused fails before anything is stopped.
    write(home, exe)?;
    end(home);
    stop_daemon()?;
    if !real(home) {
        println!("Background service: Task Scheduler skipped (not this account's home folder)");
        return Ok(true);
    }
    if let Err(e) = ask("/Run", &[]) {
        println!("Background service: could not start it ({e}).");
        return Ok(false);
    }
    println!("Background service: running (starts at login).");
    Ok(true)
}

/// Ends the daemon the task runs. It is asked first: `/End` gives it no time to finish. After it,
/// `/End` is for one that was waiting for the first to go, and would now be the old program.
fn end(home: &Path) {
    if real(home) {
        let _ = stop_daemon();
        let _ = ask("/End", &[]);
    }
}

/// The task half of `setup --refresh`, which only the daemon runs, after an update: makes the
/// task again when it changed, and stops and starts nothing.
pub fn refresh(home: &Path, exe: &Path) -> Result<()> {
    if current(home, exe) {
        return Ok(());
    }
    write(home, exe)
}

/// Asks Task Scheduler to start the task if it is not running; whether it agreed.
pub fn kick() -> bool {
    real_home() && ask_within(HOOK_LIMIT, "/Run", &[]).is_ok()
}

/// Deletes the task; the daemon may still run. Nothing to delete is fine.
pub fn uninstall(home: &Path) -> Result<()> {
    end(home);
    if real(home) {
        if let Err(e) = ask("/Delete", &["/F"]) {
            match e.kind() {
                io::ErrorKind::NotFound => {}
                io::ErrorKind::PermissionDenied => return Err(e.into()),
                _ if gone(&ask("/Query", &[])) => {}
                _ => return Err(e.into()),
            }
        }
    }
    match std::fs::remove_file(definition(home)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Whether the task is there and nobody has turned it off.
pub fn status(home: &Path) -> Status {
    let on = !real(home)
        || ask("/Query", &["/XML"]).is_ok_and(|x| !x.contains("<Enabled>false</Enabled>"));
    Status {
        enabled: on,
        loaded: on,
    }
}

/// Where Windows keeps this user's own variables.
const ENVIRONMENT: &str = "Environment";

/// Whether the folder `dir` is on this user's PATH, for programs started from now on.
pub fn on_user_path(dir: &Path) -> bool {
    matches!(path_in(ENVIRONMENT), Ok(Some((kind, p))) if has(kind, &p, dir))
}

/// Puts the folder `dir` on this user's PATH and tells the programs that run, so a terminal
/// opened next has it; whether it was not there before. Nothing for a `home` that is not this
/// account's.
pub fn add_to_user_path(home: &Path, dir: &Path) -> io::Result<bool> {
    if !real(home) || !add_in(ENVIRONMENT, dir)? {
        return Ok(false);
    }
    let what = wide(ENVIRONMENT);
    // SAFETY: a NUL-terminated string that lives across the call; no answer is asked for.
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            what.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            1000,
            null_mut(),
        )
    };
    Ok(true)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn path_in(key: &str) -> io::Result<Option<(u32, Vec<u16>)>> {
    text_in(key, "Path")
}

/// The text `value` as it is stored in this user's registry key `key`: its type, and its text
/// with names like `%USERPROFILE%` left as they are. `None`: there is none.
pub(super) fn text_in(key: &str, value: &str) -> io::Result<Option<(u32, Vec<u16>)>> {
    let (key, value) = (wide(key), wide(value));
    let mut text = vec![0u16; 1024];
    loop {
        let (mut kind, mut len) = (0, (text.len() * 2) as u32);
        // SAFETY: NUL-terminated names, and a buffer whose length is passed alongside it.
        let e = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                &mut kind,
                text.as_mut_ptr().cast(),
                &mut len,
            )
        };
        match e {
            ERROR_SUCCESS => {
                text.truncate(len as usize / 2);
                while text.last() == Some(&0) {
                    text.pop();
                }
                return Ok(Some((kind, text)));
            }
            ERROR_MORE_DATA => text.resize(text.len() * 2, 0),
            ERROR_FILE_NOT_FOUND => return Ok(None),
            e => return Err(io::Error::from_raw_os_error(e as i32)),
        }
    }
}

/// Whether `dir` is in `path`, as it is or under `%USERPROFILE%` (which only a `Path` of the type
/// `REG_EXPAND_SZ` stands for anything in).
fn has(kind: u32, path: &[u16], dir: &Path) -> bool {
    let plain = |s: &str| s.trim_matches('"').trim_end_matches('\\').to_lowercase();
    let dir = plain(&dir.to_string_lossy());
    let profile = std::env::var("USERPROFILE").ok();
    let profile = profile.filter(|_| kind == REG_EXPAND_SZ).map(|p| plain(&p));
    String::from_utf16_lossy(path).split(';').any(|p| {
        let p = plain(p);
        p == dir || (profile.as_ref()).is_some_and(|to| p.replace("%userprofile%", to) == dir)
    })
}

/// Adds `dir` at the end of the `Path` in this user's registry key `key`, unless it is there;
/// what is there keeps its type and every character.
fn add_in(key: &str, dir: &Path) -> io::Result<bool> {
    // Any error but "there is none" ends here: PATH is never written over unread.
    let (kind, mut text) = path_in(key)?.unwrap_or((REG_EXPAND_SZ, vec![]));
    if has(kind, &text, dir) {
        return Ok(false);
    }
    let semicolon = u16::from(b';');
    if text.last().is_some_and(|&c| c != semicolon) {
        text.push(semicolon);
    }
    text.extend(dir.as_os_str().encode_wide());
    text.push(0);
    let (key, value) = (wide(key), wide("Path"));
    // SAFETY: NUL-terminated names, and text whose length in bytes is passed alongside it.
    let e = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            kind,
            text.as_ptr().cast(),
            (text.len() * 2) as u32,
        )
    };
    match e {
        ERROR_SUCCESS => Ok(true),
        e => Err(io::Error::from_raw_os_error(e as i32)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::REG_SZ;

    #[test]
    fn the_task_is_exactly_this() {
        let exe = Path::new(r"C:\Users\Ana María O'Neil\R&D <x>\lightbulb.exe");
        assert_eq!(
            task(exe, "S-1-5-21-7"),
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><UserId>S-1-5-21-7</UserId></LogonTrigger>
    <TimeTrigger><Enabled>true</Enabled><StartBoundary>2020-01-01T00:00:00</StartBoundary><Repetition><Interval>PT1M</Interval></Repetition><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></TimeTrigger>
  </Triggers>
  <Principals><Principal id="Author"><UserId>S-1-5-21-7</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure><Interval>PT1M</Interval><Count>255</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author"><Exec><Command>C:\Users\Ana María O'Neil\R&amp;D &lt;x&gt;\lightbulbw.exe</Command><Arguments>daemon</Arguments></Exec></Actions>
</Task>
"#
        );
        // "í" as one UTF-16 unit, after the mark.
        let b = bytes(exe).unwrap();
        assert_eq!(b[..4], [0xFF, 0xFE, b'<', 0]);
        assert!(b.windows(2).any(|w| w == [0xED, 0]));
    }

    /// A registry key of this test's own, deleted at the end.
    struct Key(String);

    impl Key {
        fn new(what: &str) -> Key {
            Key(format!(
                r"Software\LightbulbTest-{what}-{}",
                std::process::id()
            ))
        }

        fn put(&self, kind: u32, text: &str) {
            let (key, value, text) = (wide(&self.0), wide("Path"), wide(text));
            // SAFETY: NUL-terminated strings, the text's length in bytes alongside it.
            let e = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    kind,
                    text.as_ptr().cast(),
                    (text.len() * 2) as u32,
                )
            };
            assert_eq!(e, ERROR_SUCCESS);
        }

        fn get(&self) -> (u32, String) {
            let (kind, text) = path_in(&self.0).unwrap().unwrap();
            (kind, String::from_utf16(&text).unwrap())
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            let key = format!(r"HKCU\{}", self.0);
            let _ = Command::new(system_program("reg"))
                .args(["delete", &key, "/f"])
                .output();
        }
    }

    #[test]
    fn the_install_folder_goes_on_the_users_path_once() {
        let dir = Path::new(r"C:\Users\Ana María\.lightbulb\connect\bin");
        let key = Key::new("once");
        let had = r"%USERPROFILE%\AppData\Local\Microsoft\WindowsApps;;C:\x y\";
        key.put(REG_EXPAND_SZ, had);
        assert!(add_in(&key.0, dir).unwrap());
        let want = (REG_EXPAND_SZ, format!("{had};{}", dir.display()));
        assert_eq!(key.get(), want);
        assert!(!add_in(&key.0, dir).unwrap());
        assert!(!add_in(&key.0, Path::new(&dir.to_string_lossy().to_uppercase())).unwrap());
        assert_eq!(key.get(), want);
        // Its type is kept, a closing semicolon is not doubled, and length is no limit.
        let long = format!("{};", r"C:\a\long\folder".repeat(300));
        key.put(REG_SZ, &long);
        assert!(add_in(&key.0, dir).unwrap());
        assert_eq!(key.get(), (REG_SZ, format!("{long}{}", dir.display())));
    }

    #[test]
    fn the_install_folder_under_userprofile_is_there_already() {
        let key = Key::new("profile");
        let dir = Path::new(&std::env::var("USERPROFILE").unwrap()).join(r".lightbulb\connect\bin");
        let had = r"C:\x;%UserProfile%\.lightbulb\connect\bin\";
        key.put(REG_EXPAND_SZ, had);
        assert!(!add_in(&key.0, &dir).unwrap());
        assert_eq!(key.get(), (REG_EXPAND_SZ, had.into()));
        // Text of the plain type is not expanded.
        key.put(REG_SZ, had);
        assert!(add_in(&key.0, &dir).unwrap());
    }

    #[test]
    fn a_task_is_gone_only_when_task_scheduler_says_so() {
        let says = |kind| gone(&Err(io::Error::from(kind)));
        assert!(says(io::ErrorKind::NotFound));
        assert!(!says(io::ErrorKind::TimedOut) && !says(io::ErrorKind::Other));
        assert!(!says(io::ErrorKind::PermissionDenied));
        assert!(!gone(&Ok(String::new())));
    }

    #[test]
    fn a_call_that_hangs_is_ended() {
        let ping = |n: &str| {
            let mut c = Command::new(system_program("ping"));
            c.args(["-n", n, "127.0.0.1"]);
            c
        };
        let began = Instant::now();
        let e = output_within(&mut ping("30"), Duration::from_millis(500)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(began.elapsed() < Duration::from_secs(5));
        let o = output_within(&mut ping("1"), Duration::from_secs(20)).unwrap();
        assert!(o.status.success() && !o.stdout.is_empty());
    }

    #[test]
    fn a_first_path_holds_only_the_install_folder() {
        let key = Key::new("first");
        assert_eq!(path_in(&key.0).unwrap(), None);
        assert!(add_in(&key.0, Path::new(r"C:\x")).unwrap());
        assert_eq!(key.get(), (REG_EXPAND_SZ, r"C:\x".into()));
    }

    #[test]
    fn another_home_is_not_real() {
        assert!(!real(tempfile::tempdir().unwrap().path()));
        assert!(real(&crate::os::passwd_home().unwrap()));
    }
}
