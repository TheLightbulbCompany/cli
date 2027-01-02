//! The background service on Windows: the starter, and the real Scheduled Task.
#![cfg(windows)]

#[path = "common/name.rs"]
mod name;
use lightbulb::os;
use name::{canonical, named};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// The program under test: `$LIGHTBULB_TEST_BIN`, else the one cargo built.
fn bin_exe() -> &'static str {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        std::env::var("LIGHTBULB_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_lightbulb").into())
    })
}
const STARTER: &str = env!("CARGO_BIN_EXE_lightbulbw");

/// `exe args` with the test knobs, in this account's own home unless `home` names another.
fn run(exe: &Path, home: Option<&Path>, args: &[&str]) -> Output {
    let mut c = Command::new(exe);
    c.args(args)
        .env_remove("LIGHTBULB_CONNECT_HOME")
        .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
        .env("LIGHTBULB_CONNECT_DEBUG_MODEL_URL", "http://127.0.0.1:9")
        .stdin(Stdio::null());
    if let Some(h) = home {
        c.env("USERPROFILE", h);
    }
    c.output().unwrap()
}

fn words(o: &Output) -> String {
    String::from_utf8_lossy(&[&o.stdout[..], &o.stderr].concat()).into_owned()
}

fn until(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The pid of the daemon that answers in the state folder `dir`.
fn serves(dir: &Path) -> Option<u32> {
    let mut s = os::ipc::connect_blocking(&dir.join("sock")).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.write_all(b"{\"id\":1,\"op\":\"ping\"}\n").ok()?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).ok()?;
    line.contains("\"ok\":true").then_some(())?;
    os::proc::lock_holder(dir)
}

fn kill(pid: u32) {
    let o = Command::new(os::system_program("taskkill"))
        .args(["/F", "/PID", &pid.to_string()])
        .output();
    assert!(o.unwrap().status.success());
}

/// This account's own tasks of ours, as Task Scheduler lists them.
fn tasks() -> Vec<String> {
    let o = Command::new(os::system_program("schtasks"))
        .args(["/Query", "/FO", "CSV", "/NH"])
        .output()
        .unwrap();
    let all = String::from_utf8_lossy(&o.stdout).into_owned();
    // One line a trigger: the name is the first field.
    let mut names: Vec<_> = (all.lines())
        .filter_map(|l| l.split('"').nth(1))
        .filter(|n| n.starts_with(&named(r"\Lightbulb S-1-")))
        .map(String::from)
        .collect();
    names.dedup();
    names
}

#[test]
fn the_starter_returns_the_daemons_exit_code_and_takes_it_down_with_it() {
    let state = tempfile::tempdir().unwrap();
    let start = |args: &[&str]| {
        Command::new(STARTER)
            .args(args)
            .env("LIGHTBULB_CONNECT_HOME", state.path())
            .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
            .spawn()
            .unwrap()
    };
    // `update` refuses this version with exit 2 before it looks at anything.
    let refused = start(&["update", "--version", "v0.2.1"]).wait().unwrap();
    assert_eq!(refused.code(), Some(2));
    let log = std::fs::read_to_string(state.path().join("daemon.log")).unwrap();
    assert!(log.contains("Versions before 0.2.2"), "{log}");

    let mut starter = start(&["daemon"]);
    let mut pid = 0;
    until(20, "the daemon answers", || {
        pid = serves(state.path()).unwrap_or(0);
        pid != 0
    });
    assert_ne!(pid, starter.id());
    starter.kill().unwrap();
    starter.wait().unwrap();
    until(5, "the daemon ends", || !os::proc::exists(pid));
}

#[test]
fn the_starter_says_why_the_program_did_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let alone = dir.path().join("lightbulbw.exe");
    std::fs::copy(STARTER, &alone).unwrap();
    let mut c = Command::new(&alone);
    c.arg("daemon").env("LIGHTBULB_CONNECT_HOME", dir.path());
    assert_eq!(c.status().unwrap().code(), Some(1));
    let log = std::fs::read_to_string(dir.path().join("daemon.log")).unwrap();
    assert!(log.contains("lightbulb.exe did not start: "), "{log}");
}

/// An update cut short between the starter's two renames leaves it only aside.
#[test]
fn setup_puts_back_a_missing_starter() {
    let home = tempfile::tempdir().unwrap();
    let program = lightbulb::cli::canonical(home.path());
    let starter = program.with_file_name("lightbulbw.exe");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::copy(bin_exe(), &program).unwrap();
    std::fs::copy(STARTER, program.with_file_name("lightbulbw.exe.old-1")).unwrap();
    // Run from where it is installed, so there is no other copy to take it from.
    lightbulb::cli::install_alias(home.path(), &program, false).unwrap();
    assert_eq!(
        std::fs::read(starter).unwrap(),
        std::fs::read(STARTER).unwrap()
    );
}

/// One test, in order: there is one task for the account. Only on a GitHub runner: it installs,
/// kills and removes this account's real Lightbulb.
#[test]
fn the_real_task() {
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        eprintln!("skipped: it would replace this account's own Lightbulb");
        return;
    }
    let home = os::passwd_home().unwrap();
    let state = home.join(r".lightbulb\connect");
    let installed = canonical(&home);
    // Whatever an earlier step left; also: nothing to remove is fine.
    for _ in 0..2 {
        let o = run(Path::new(bin_exe()), None, &["setup", "--remove"]);
        assert!(o.status.success(), "{}", words(&o));
    }
    assert!(tasks().is_empty());

    a_test_home_never_touches_the_real_task();

    // It runs the canonical program, and setup does not hold its caller's output: `output`
    // returns only when nobody has it any more.
    let began = Instant::now();
    let o = run(Path::new(bin_exe()), None, &["setup", "--no-model"]);
    assert!(o.status.success(), "{}", words(&o));
    assert!(began.elapsed() < Duration::from_secs(60));
    assert_eq!(tasks().len(), 1);
    assert!(installed.is_file() && installed.with_file_name(named("lightbulbw.exe")).is_file());
    let mut first = serves(&state).expect("a daemon answers after setup");
    let runs = os::process(first).unwrap().executable;
    let same = |a: &Path, b: &Path| os::resolve(a).unwrap() == os::resolve(b).unwrap();
    assert!(same(&runs, &installed), "{}", runs.display());
    assert!(os::on_user_path(installed.parent().unwrap()));

    // Again changes nothing.
    let xml = std::fs::read(state.join("task.xml")).unwrap();
    let o = run(Path::new(bin_exe()), None, &["setup", "--no-model"]);
    assert!(o.status.success(), "{}", words(&o));
    assert_eq!(serves(&state), Some(first));
    assert_eq!(std::fs::read(state.join("task.xml")).unwrap(), xml);
    assert_eq!(tasks().len(), 1);

    // Made by another version, the task is made again over its running daemon.
    std::fs::write(state.join("task.xml"), "another version's").unwrap();
    let o = run(Path::new(bin_exe()), None, &["setup", "--no-model"]);
    assert!(o.status.success(), "{}", words(&o));
    assert_eq!(std::fs::read(state.join("task.xml")).unwrap(), xml);
    assert_eq!(tasks().len(), 1);
    let old = std::mem::replace(&mut first, serves(&state).expect("a daemon answers"));
    assert_ne!(first, old);
    until(5, "the old daemon is gone", || !os::proc::exists(old));
    let runs = os::process(first).unwrap().executable;
    assert!(same(&runs, &installed), "{}", runs.display());

    // As Task Scheduler took it: no time limit on the task or on either trigger.
    let name = tasks().remove(0);
    let task = |args: &[&str]| {
        let mut c = Command::new(os::system_program("schtasks"));
        let o = c.args(args).args(["/TN", &name]).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", words(&o));
        words(&o)
    };
    let xml = task(&["/Query", "/XML"]);
    let limits = xml.matches("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>");
    assert_eq!(limits.count(), 3, "{xml}");
    assert!(xml.contains("<Priority>5</Priority>"), "{xml}");

    // Turned off, it is turned on again by setup, and the daemon is left alone.
    task(&["/Change", "/DISABLE"]);
    let off = "<Enabled>false</Enabled>";
    assert!(task(&["/Query", "/XML"]).contains(off));
    let o = run(Path::new(bin_exe()), None, &["setup", "--no-model"]);
    assert!(o.status.success(), "{}", words(&o));
    assert!(!task(&["/Query", "/XML"]).contains(off));
    assert_eq!(serves(&state), Some(first));

    // It comes back by itself.
    kill(first);
    until(90, "a new daemon answers", || {
        serves(&state).is_some_and(|p| p != first)
    });

    // With the starter only aside, as a cut short update leaves it, any command puts it back.
    let starter = installed.with_file_name(named("lightbulbw.exe"));
    let aside = installed.with_file_name(named("lightbulbw.exe.old-1"));
    std::fs::rename(&starter, &aside).unwrap();
    kill(serves(&state).unwrap());
    let o = run(&installed, None, &["who"]);
    assert!(o.status.success(), "{}", words(&o));
    assert!(starter.is_file() && !aside.exists());
    assert!(serves(&state).is_some());

    // Removed: the daemon and the task go, the state stays.
    let o = run(&installed, None, &["setup", "--remove"]);
    assert!(o.status.success(), "{}", words(&o));
    assert!(tasks().is_empty());
    assert_eq!(serves(&state), None);
    assert!(state.join("state.db").exists());
}

fn a_test_home_never_touches_the_real_task() {
    let home = tempfile::tempdir().unwrap();
    let path = || {
        let mut c = Command::new(os::system_program("reg"));
        c.args(["query", r"HKCU\Environment", "/v", "Path"]);
        c.output().unwrap().stdout
    };
    let before = path();
    let o = run(
        Path::new(bin_exe()),
        Some(home.path()),
        &["setup", "--no-model"],
    );
    assert!(o.status.success(), "{}", words(&o));
    assert!(
        words(&o).contains("Task Scheduler skipped"),
        "{}",
        words(&o)
    );
    assert!(canonical(home.path()).is_file());
    assert!(tasks().is_empty());
    assert_eq!(path(), before);
    let o = run(
        Path::new(bin_exe()),
        Some(home.path()),
        &["setup", "--remove"],
    );
    assert!(o.status.success(), "{}", words(&o));
    assert_eq!(serves(&home.path().join(r".lightbulb\connect")), None);
}

/// An agent is refused before anything is written.
#[test]
fn service_start_is_refused_to_an_agent_before_anything_is_written() {
    let home = tempfile::tempdir().unwrap();
    let me = std::process::id();
    let birth = os::process(me).unwrap().birth_micros;
    let o = Command::new(bin_exe())
        .args(["service", "start"])
        .env("LIGHTBULB_CONNECT_HOME", home.path().join("state"))
        .env("USERPROFILE", home.path())
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", format!("{me}:{birth}"))
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", words(&o));
    assert!(
        words(&o).contains("Run this from your own terminal"),
        "{}",
        words(&o)
    );
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}
