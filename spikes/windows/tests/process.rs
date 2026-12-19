#![cfg(windows)]
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use windows_spike::*;

const HELPER: &str = env!("CARGO_BIN_EXE_spike");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x10;
const DETACHED_PROCESS: u32 = 0x8;
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn s6_a_parent_in_session_0() {
    let _one = ONE_AT_A_TIME.lock();
    println!("S6: as the runner's own administrator:");
    let o = Command::new(HELPER)
        .arg("sessions")
        .current_dir(std::env::temp_dir())
        .output()
        .unwrap();
    print!("{}", String::from_utf8_lossy(&o.stdout));
    println!("S6: as a standard user:");
    let said = as_standard_user(HELPER, "sessions");
    // The plan assumed ProcessIdToSessionId still answers 0. It does not: it is refused too.
    assert!(said.contains("session 0, open error 5, session api error 5"));
    assert!(!said.contains("session 0, open error 5, session api ok"));
    assert!(said.contains("does not know 0, differs from ProcessIdToSessionId 0"));
    let child = said
        .lines()
        .find(|l| l.starts_with("child of WMI"))
        .unwrap();
    assert!(child.contains("session=Err(Some(5)) second opinion=Some(0) open=error 5"));
    // WTSEnumerateProcesses is a Remote Desktop call: does it need that service?
    let sc = |a: &str| {
        let o = Command::new("sc.exe")
            .args([a, "TermService"])
            .output()
            .unwrap();
        let s = String::from_utf8_lossy(&o.stdout).into_owned();
        s.lines()
            .find(|l| l.contains("STATE") || l.contains("FAILED"))
            .unwrap_or(&s)
            .trim()
            .to_string()
    };
    println!("S6: TermService: {}", sc("query"));
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-Command", "Stop-Service TermService -Force"])
        .status();
    let (state, all) = (sc("query"), processes());
    let known = sessions();
    let missing = all.iter().filter(|p| !known.contains_key(&p.0)).count();
    println!(
        "S6: TermService: {state}; of {} processes WTSEnumerateProcesses does not know {missing}",
        all.len()
    );
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-Command", "Start-Service TermService"])
        .status();
}

#[test]
fn s7_a_child_of_a_windowless_program() {
    let _one = ONE_AT_A_TIME.lock();
    println!("S7: here: {}", desktop());
    let mut seen = vec![];
    for (label, parent, child) in [
        (
            "parent CREATE_NO_WINDOW, child no flags",
            CREATE_NO_WINDOW,
            0,
        ),
        (
            "parent CREATE_NO_WINDOW, child CREATE_NEW_CONSOLE (control)",
            CREATE_NO_WINDOW,
            CREATE_NEW_CONSOLE,
        ),
        (
            "parent DETACHED_PROCESS, child no flags (control)",
            DETACHED_PROCESS,
            0,
        ),
    ] {
        let file = std::env::temp_dir().join(format!("spike-{}", unique()));
        let before = visible_windows();
        let mut p = Command::new(HELPER)
            .args(["spawn", &child.to_string(), file.to_str().unwrap()])
            .creation_flags(parent)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pid = String::new();
        BufReader::new(p.stdout.take().unwrap())
            .read_line(&mut pid)
            .unwrap();
        let pid: u32 = pid.trim().parse().unwrap();
        std::thread::sleep(Duration::from_secs(5));
        let new: Vec<_> = visible_windows()
            .into_iter()
            .filter(|w| !before.contains(w))
            .collect();
        let its_own = new.iter().any(|w| w.0 == pid || w.0 == p.id());
        let itself = std::fs::read_to_string(&file).unwrap_or("no answer".into());
        println!("S7: {label}: its own visible window={its_own}, all new visible windows={new:?}, it says {itself}");
        seen.push(its_own || itself.contains("visible=true") || !new.is_empty());
        p.wait().unwrap();
    }
    if !seen[1] {
        return println!("S7: the runner can't show this: even a new console shows no window here");
    }
    assert!(!seen[0]);
}
