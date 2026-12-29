//! What the CLI and network test files share: a temp state dir and HOME, a daemon shut down
//! on drop, a person's shell (`detached`) and socket client (`person`), the daemon env knobs,
//! a two-member team seeded before start, and a member played by the test (`Peer`).
//! ponytail: only `cli.rs`, `team_cli.rs`, `net_two.rs`, `join.rs`, `dialog.rs`,
//! `directory.rs`, `envelope.rs` and `perf.rs` use it;
//! the other test files keep their own copies.
#![allow(dead_code)]

pub mod name;
#[allow(unused_imports)]
pub use name::{canonical, named, version};

use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, PublicKey, SecretKey};
use lightbulb::daemon::net_ops;
use lightbulb::identity::{self, Identity};
use lightbulb::net::frames::{self, Frame, Remote};
use lightbulb::net::{ALPN, PROTOCOL};
use lightbulb::os::ipc::{connect_blocking, Blocking};
use lightbulb::roster::{self, Entry, Kind};
use lightbulb::store::Store;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

/// The program under test: `$LIGHTBULB_TEST_BIN`, else the one cargo built.
pub fn bin_exe() -> &'static str {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        std::env::var("LIGHTBULB_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_lightbulb").into())
    })
}

pub struct Env {
    pub state: tempfile::TempDir,
    pub home: tempfile::TempDir,
    /// `LIGHTBULB_CONNECT_HOOK_CALLER` for the daemon: the process it treats as an agent.
    pub pin: Option<String>,
}

impl Env {
    pub fn new() -> Env {
        Env {
            state: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
            pin: None,
        }
    }

    /// `c` with this env's state dir, Claude home, HOME and user, launchctl off.
    pub fn base_cmd(&self, mut c: Command) -> Command {
        c.env("LIGHTBULB_CONNECT_HOME", self.state.path())
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", self.home.path())
            .env("LIGHTBULB_CONNECT_NO_LAUNCHCTL", "1")
            // A suite run from `claude -p` must not read as one: hooks would register nothing.
            .env_remove("CLAUDE_CODE_ENTRYPOINT")
            .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
            // Never the real model download: a closed port (`embed_model`).
            .env("LIGHTBULB_CONNECT_DEBUG_MODEL_URL", "http://127.0.0.1:9")
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("USER", "prasiddha");
        c
    }

    /// One daemon request on a fresh connection (the CLI starts the daemon on first use).
    pub fn ask(&self, body: Value) -> Value {
        let mut s = connect(self).unwrap();
        writeln!(s, "{body}").unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    pub fn identity(&self) -> Identity {
        Identity::load_or_create(self.state.path()).unwrap()
    }

    pub fn store(&self) -> Store {
        Store::open(&self.state.path().join("state.db")).unwrap()
    }

    /// Starts `lightbulb daemon` on this state dir with `lan` (mDNS) and `config` as
    /// `config.toml`, and `env` set, and waits until it answers.
    pub fn daemon(&self, lan: bool, config: &str, env: &[(&str, String)]) {
        let config = format!("lan = {lan}\n{config}");
        std::fs::write(self.state.path().join("config.toml"), config).unwrap();
        let log = std::fs::File::create(self.state.path().join("daemon.log")).unwrap();
        let mut c = self.base_cmd(Command::new(bin_exe()));
        c.arg("daemon")
            // No real dialog on the screen of whoever runs the tests: unanswered, unless a test
            // asks for an answer (`dialog`) or a fake `osascript`.
            .env("LIGHTBULB_CONNECT_DIALOG", "")
            .env_remove("LIGHTBULB_CONNECT_PEERS")
            .env_remove("LIGHTBULB_CONNECT_DEBUG_PROTOCOL")
            .env_remove("LIGHTBULB_CONNECT_DEBUG_RELAY_KEYS")
            .env_remove("LIGHTBULB_CONNECT_DEBUG_RELAY_ONLY")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null());
        // `pin`: the daemon takes this test process for an agent above its callers, as one the
        // CLI starts on first use inherits it. Without it an "agent shell" test only passes when
        // the tests themselves run under an agent.
        if let Some(pin) = &self.pin {
            c.env("LIGHTBULB_CONNECT_HOOK_CALLER", pin);
        }
        if env
            .iter()
            .any(|(k, _)| *k == "LIGHTBULB_CONNECT_DEBUG_OSASCRIPT")
        {
            c.env_remove("LIGHTBULB_CONNECT_DIALOG");
        }
        c.stdout(log.try_clone().unwrap()).stderr(log);
        // Stops the daemon when this test process is gone (killed, so no `Env` was dropped): its
        // job ends then.
        #[cfg(windows)]
        let (mut child, job) = lightbulb::os::proc::Group::spawn_std(&mut c).unwrap();
        #[cfg(unix)]
        let mut child = c.spawn().unwrap();
        // The same here: the pipe's end it reads closes then.
        #[cfg(unix)]
        let mut watch = Command::new("/bin/sh")
            .args(["-c", "read _; kill $0", &child.id().to_string()])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let ping = || {
            connect(self).is_ok_and(|mut s| {
                let mut line = String::new();
                writeln!(s, r#"{{"id":0,"op":"ping"}}"#).is_ok()
                    && BufReader::new(s).read_line(&mut line).is_ok()
                    && line.contains("\"ok\":true")
            })
        };
        // 20 s: a cold start right after a rebuild can take a while.
        until(20, "the daemon starts", || {
            assert!(child.try_wait().unwrap().is_none(), "the daemon exited");
            ping()
        });
        std::thread::spawn(move || {
            let _ = child.wait();
            #[cfg(windows)]
            drop(job);
            // Not `wait`: that closes the pipe, and the pid may name another process by now.
            #[cfg(unix)]
            let _ = watch.kill().and_then(|()| watch.wait());
        });
    }

    /// This computer's member prefix.
    pub fn short(&self) -> String {
        self.identity().short
    }

    /// `send`'s receipt (the op must succeed).
    pub fn send(
        &self,
        from: &str,
        to: &str,
        text: &str,
        rid: &str,
        reply_to: Option<&str>,
    ) -> Value {
        let r = self.ask(
            json!({"id": 1, "op": "send", "from": from, "to": to, "text": text,
            "request_id": rid, "reply_to": reply_to}),
        );
        assert_eq!(r["ok"], true, "{r}");
        r["receipt"].clone()
    }

    pub fn receipt(&self, from: &str, rid: &str) -> Value {
        self.ask(json!({"id": 1, "op": "receipt", "from": from, "request_id": rid}))["receipt"]
            .clone()
    }

    /// The receipt's state, `""` when there is none.
    pub fn state(&self, from: &str, rid: &str) -> String {
        self.receipt(from, rid)["state"]
            .as_str()
            .unwrap_or_default()
            .into()
    }

    /// Takes what waits for `key`.
    pub fn inbox(&self, key: &str) -> Vec<Value> {
        let r = self.ask(json!({"id": 1, "op": "inbox", "key": key}));
        r["messages"].as_array().cloned().unwrap_or_default()
    }

    /// Waits up to 10 s for one message to `key` and takes it.
    pub fn take_one(&self, key: &str) -> Value {
        let mut got = vec![];
        until(10, "a message arrives", || {
            got = self.inbox(key);
            !got.is_empty()
        });
        assert_eq!(got.len(), 1, "{got:?}");
        got.remove(0)
    }

    pub fn unread(&self, key: &str) -> u64 {
        self.ask(json!({"id": 1, "op": "unread", "key": key}))["unread"]
            .as_u64()
            .unwrap()
    }

    pub fn status(&self) -> Value {
        self.ask(json!({"id": 1, "op": "status"}))
    }

    pub fn heads(&self) -> Value {
        self.ask(json!({"id": 1, "op": "team.get"}))["heads"].clone()
    }

    /// `<member key>@127.0.0.1:<port>`: this running daemon, for `LIGHTBULB_CONNECT_PEERS`.
    pub fn peer_arg(&self) -> String {
        format!(
            "{}@127.0.0.1:{}",
            self.identity().key,
            self.status()["port"]
        )
    }

    /// Runs `argv` reparented to launchd (on Windows see `orphan`), so no agent is above
    /// it even when the tests run under one: the daemon sees a person, as at a terminal.
    pub fn detached(&self, argv: &[&str], stdin: &str) -> Output {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("in"), stdin).unwrap();
        #[cfg(unix)]
        let mut c = {
            let script =
                r#"( "$@" <"$D/in" >"$D/out" 2>"$D/err"; echo $? >"$D/c"; mv "$D/c" "$D/code" ) &"#;
            let mut c = self.base_cmd(Command::new("/bin/sh"));
            c.args(["-c", script, "sh"]).args(argv);
            c
        };
        #[cfg(windows)]
        let mut c = {
            std::fs::write(d.path().join("argv"), json!(argv).to_string()).unwrap();
            let mut c = self.base_cmd(orphan::helper("start"));
            c.stdout(Stdio::null());
            c
        };
        c.env("D", d.path())
            .env_remove("LIGHTBULB_CONNECT_HOOK_CALLER");
        if let Some(pin) = &self.pin {
            c.env("LIGHTBULB_CONNECT_HOOK_CALLER", pin);
        }
        assert!(c.status().unwrap().success());
        let deadline = Instant::now() + Duration::from_secs(30);
        let code = loop {
            if let Ok(c) = std::fs::read_to_string(d.path().join("code")) {
                break c.trim().parse::<i32>().unwrap();
            }
            assert!(Instant::now() < deadline, "{argv:?} did not finish");
            std::thread::sleep(Duration::from_millis(20));
        };
        Output {
            #[cfg(unix)]
            status: ExitStatus::from_raw(code << 8),
            #[cfg(windows)]
            status: ExitStatus::from_raw(code as u32),
            stdout: std::fs::read(d.path().join("out")).unwrap(),
            stderr: std::fs::read(d.path().join("err")).unwrap(),
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // Detached: `shutdown` is person-only, and the suite may run under an agent.
        if self.state.path().join("sock").exists() {
            socket_call(self, &json!({"id":1,"op":"shutdown"}));
        }
    }
}

/// A connection to `e`'s daemon.
pub fn connect(e: &Env) -> std::io::Result<Blocking> {
    connect_blocking(&e.state.path().join("sock"))
}

/// Ends `pid` at once, with no chance to tidy up.
pub fn kill_9(pid: u32) {
    let pid = pid.to_string();
    let mut c = Command::new(if cfg!(windows) { "taskkill" } else { "kill" });
    match cfg!(windows) {
        true => c.args(["/F", "/PID", &pid]),
        false => c.args(["-9", &pid]),
    };
    assert!(c.status().unwrap().success());
}

/// A program that does nothing for 100 s.
pub fn sleeper() -> Command {
    let mut c = Command::new(if cfg!(windows) { "ping" } else { "/bin/sleep" });
    match cfg!(windows) {
        true => c.args(["-n", "101", "127.0.0.1"]),
        false => c.arg("100"),
    };
    c
}

/// A stand-in `claude` in `dir`, in place of the one there: a script whose lines `sh` and `cmd`
/// read alike (`PRINT` names the one program that differs).
pub fn fake_claude(dir: &std::path::Path, lines: &str) {
    let tmp = dir.join("claude.new");
    if cfg!(windows) {
        let lines = lines.replace('\n', "\r\n");
        std::fs::write(&tmp, format!("@echo off\r\n{lines}\r\n")).unwrap();
    } else {
        std::fs::write(&tmp, format!("#!/bin/sh\n{lines}\n")).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let name = if cfg!(windows) {
        "claude.cmd"
    } else {
        "claude"
    };
    // Waits for a `cmd` that still reads the old one.
    lightbulb::os::files::rename(&tmp, &dir.join(name)).unwrap();
}

/// Prints a file, in a `fake_claude`.
pub const PRINT: &str = if cfg!(windows) { "type" } else { "cat" };

/// `PATH` with `dir` first and only the system's own programs after it.
pub fn path_with(dir: &std::path::Path) -> String {
    match std::env::var("SystemRoot") {
        Ok(root) if cfg!(windows) => format!("{};{root}\\System32", dir.display()),
        _ => format!("{}:/usr/bin:/bin", dir.display()),
    }
}

/// `link` as another name for the folder `target`: a junction on Windows, where a symbolic link
/// needs a privilege.
pub fn link_dir(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.args(["/c", "mklink", "/J"]).arg(link).arg(target);
        assert!(c.stdout(Stdio::null()).status().unwrap().success());
    }
}

/// The line a person pastes to run `command` in `cwd`, in the shell of this system.
pub fn in_folder(cwd: &str, command: &str) -> String {
    if cfg!(windows) {
        format!("Set-Location -LiteralPath '{cwd}'; {command}")
    } else {
        format!("cd '{cwd}' && {command}")
    }
}

/// Windows' `detached`: these helpers are the test binary itself, run as another process. `start`
/// starts `run` and is gone before that starts the program, so this test is not above it: a daemon
/// may take the test for an agent, whether told by `Env::pin` or by a test's own `env`.
#[cfg(windows)]
mod orphan {
    use super::*;
    use std::fs::{read, read_to_string, rename, write, File};
    use std::path::PathBuf;

    pub fn helper(name: &str) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", &format!("common::orphan::{name}")])
            .args(["--ignored", "--nocapture"]);
        c
    }

    #[test]
    #[ignore = "a helper process"]
    fn start() {
        if std::env::var_os("D").is_none() {
            return;
        }
        let null = Stdio::null;
        let mut c = helper("run");
        c.stdin(null()).stdout(null()).stderr(null());
        drop(c.spawn().unwrap()); // it outlives this process
    }

    #[test]
    #[ignore = "a helper process"]
    fn run() {
        let Some(d) = std::env::var_os("D").map(PathBuf::from) else {
            return;
        };
        let me = std::process::id();
        until(20, "the parent is gone", || {
            lightbulb::os::parent(me).map_or(true, |p| p.pid == 0)
        });
        let argv: Vec<String> = serde_json::from_slice(&read(d.join("argv")).unwrap()).unwrap();
        let code = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(File::open(d.join("in")).unwrap())
            .stdout(File::create(d.join("out")).unwrap())
            .stderr(File::create(d.join("err")).unwrap())
            .status()
            .unwrap()
            .code()
            .unwrap();
        write(d.join("c"), code.to_string()).unwrap();
        rename(d.join("c"), d.join("code")).unwrap();
    }

    /// Sends its stdin's line to the daemon, and prints the answer on a line of its own.
    #[test]
    #[ignore = "a helper process"]
    fn ask() {
        let Some(d) = std::env::var_os("D").map(PathBuf::from) else {
            return;
        };
        let state = PathBuf::from(std::env::var_os("LIGHTBULB_CONNECT_HOME").unwrap());
        let mut s = connect_blocking(&state.join("sock")).unwrap();
        s.write_all(read_to_string(d.join("in")).unwrap().as_bytes())
            .unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        println!("\n{line}");
    }
}

/// `seed_team` (kept for the tests that name a pair: members trust each other).
/// `pid:birth` of this test process, for `LIGHTBULB_CONNECT_HOOK_CALLER` / `Env::pin`: the
/// daemon then takes the test for an agent.
pub fn this_pin() -> String {
    let birth = lightbulb::os::process(std::process::id())
        .unwrap()
        .birth_micros;
    format!("{}:{birth}", std::process::id())
}

pub fn seed_pair(a: &Env, b: &Env) -> [Entry; 2] {
    seed_team(a, b)
}

/// `who` admitted by `by` after `parent` as `name` (its computer too), a computer member of
/// its own person, with `extra`'s fields over those.
pub fn admit(by: &Identity, parent: &Entry, who: &Identity, name: &str, extra: Value) -> Entry {
    let mut body = json!({"member": who.key, "name": name, "computer": name, "role": "member"});
    for (k, v) in extra.as_object().expect("an object") {
        body[k] = v.clone();
    }
    Entry::signed(by, vec![parent.hash()], Kind::Admit, body, 2)
}

/// `who` played by the test, dialing the member `key` listening on loopback `port`, `hello` sent.
pub async fn dial_at(key: &str, port: u64, who: &Identity) -> (Peer, Endpoint) {
    let ep = endpoint(who).await;
    let conn = ep.connect(loopback(key, port), ALPN).await.unwrap();
    let (send, recv) = conn.open_bi().await.unwrap();
    let mut p = Peer { conn, send, recv };
    p.hello(vec![]).await;
    (p, ep)
}

/// `<short>/codex:<conv>` on `e`.
pub fn session(e: &Env, conv: &str) -> String {
    format!("{}/codex:{conv}", e.short())
}

/// Unix seconds.
pub fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// `e`'s invite link of `mode` (`team.invite`): its ticket.
pub fn invite(e: &Env, mode: &str) -> String {
    // A person: an agent's link is always one-time.
    let r = person(e, json!({"id": 1, "op": "team.invite", "mode": mode}));
    assert_eq!(r["ok"], true, "{r}");
    r["ticket"].as_str().unwrap().into()
}

/// `e`'s members (`team.get`).
pub fn members(e: &Env) -> Vec<Value> {
    let r = e.ask(json!({"id": 1, "op": "team.get"}));
    r["members"].as_array().unwrap().clone()
}

/// The same team in both stores before either daemon starts: `a` founds "acme" (computer
/// "mac") and admits `b` as "bob" (computer "mbp"). Returns `[genesis, admit]`.
pub fn seed_team(a: &Env, b: &Env) -> [Entry; 2] {
    let (ia, ib) = (a.identity(), b.identity());
    let g = net_ops::genesis(&ia, "prasiddha", "mac", "acme", 1);
    let admit = admit(&ia, &g, &ib, "bob", json!({"computer": "mbp"}));
    for env in [a, b] {
        let store = env.store();
        roster::accept(&store, &g, 10).unwrap();
        roster::accept(&store, &admit, 10).unwrap();
    }
    [g, admit]
}

/// Starts `a` and `b`, already one team (`seed_pair`), A dialing B with `a_config` and `a_env`;
/// returns once both are online.
pub fn start_pair(a: &Env, b: &Env, a_config: &str, a_env: &[(&str, String)]) {
    b.daemon(false, "", &[]);
    let mut env = vec![peers(&[b])];
    env.extend_from_slice(a_env);
    a.daemon(false, a_config, &env);
    until(10, "both online", || {
        a.status()["peers"]["online"] == 1 && b.status()["peers"]["online"] == 1
    });
}

/// Two new computers in one team (`seed_pair`), running (`start_pair`, `a_env` on A).
pub fn pair(a_env: &[(&str, String)]) -> (Env, Env) {
    let (a, b) = (Env::new(), Env::new());
    seed_pair(&a, &b);
    start_pair(&a, &b, "", a_env);
    (a, b)
}

/// A fresh ULID, as ids and threads are.
pub fn ulid() -> String {
    ulid::Ulid::generate().to_string()
}

/// Polls `f` every 20 ms until it holds; panics after `secs`.
pub fn until(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

pub fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// An executable `/bin/sh` script `dir/osascript` running `body` (a fake `osascript`).
// Written by a child `sh`, not by this process: on Linux a parallel test's fork inherits any
// write fd we hold until it execs, and exec of a file open for writing fails (ETXTBSY).
#[cfg(unix)]
pub fn script(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    use std::io::Write;
    let p = dir.join("osascript");
    let mut sh = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(&p)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = sh.stdin.take().unwrap();
    stdin
        .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
        .unwrap();
    drop(stdin);
    assert!(sh.wait().unwrap().success());
    p
}

/// A fake of the program that shows dialogs, in `dir`: the script `sh`. Windows runs no script as
/// a program, so there it is `fixtures/fake-dialog.rs`, which notes every dialog as the scripts do
/// and answers by `rules`: the answer beside the first text its arguments hold (`#1`: beside the
/// first dialog). With no such text it waits for `<title>.answer`.
pub fn fake_dialog(dir: &std::path::Path, sh: &str, rules: &[(&str, &str)]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        let _ = rules;
        script(dir, sh)
    }
    #[cfg(windows)]
    {
        let _ = sh;
        static BUILT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let built = BUILT.get_or_init(|| {
            let name = format!("fake-dialog-{}.exe", std::process::id());
            let exe = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
            let mut rustc = Command::new("rustc");
            rustc.args(["--edition", "2021", "-o"]).arg(&exe);
            rustc.arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/fake-dialog.rs"
            ));
            assert!(rustc.status().unwrap().success());
            exe
        });
        let rules: String = rules.iter().map(|(t, a)| format!("{t}\t{a}\n")).collect();
        std::fs::write(dir.join("rules"), rules).unwrap();
        let exe = dir.join("osascript.exe");
        std::fs::copy(built, &exe).unwrap();
        exe
    }
}

/// One request from a person: a line over `e`'s socket from a detached `perl` (on Windows
/// `orphan::ask`), which returns
/// as soon as the answer arrives (the daemon refuses person-only ops from an agent's tree).
pub fn person(e: &Env, req: Value) -> Value {
    let o = socket_call(e, &req);
    // On Windows the test harness prints around it.
    let answer = out(&o)
        .lines()
        .find(|l| l.starts_with('{'))
        .map(String::from);
    serde_json::from_str(&answer.unwrap_or_default())
        .unwrap_or_else(|_| panic!("{}{}", out(&o), err(&o)))
}

/// One request on `e`'s socket, from a process with no agent above it.
fn socket_call(e: &Env, req: &Value) -> Output {
    #[cfg(windows)]
    {
        let ask = orphan::helper("ask");
        let argv = std::iter::once(ask.get_program()).chain(ask.get_args());
        let argv: Vec<&str> = argv.map(|a| a.to_str().unwrap()).collect();
        e.detached(&argv, &format!("{req}\n"))
    }
    #[cfg(unix)]
    let sock = e.state.path().join("sock");
    #[cfg(unix)]
    let script = "my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die $!; \
                  print $s scalar <STDIN>; print scalar <$s>;";
    #[cfg(unix)]
    e.detached(
        &[
            "/usr/bin/perl",
            "-MIO::Socket::UNIX",
            "-e",
            script,
            sock.to_str().unwrap(),
        ],
        &format!("{req}\n"),
    )
}

/// `LIGHTBULB_CONNECT_DIALOG`: every dialog answers `button` (empty: no answer).
pub fn dialog(button: &str) -> (&'static str, String) {
    ("LIGHTBULB_CONNECT_DIALOG", button.into())
}

/// `LIGHTBULB_CONNECT_PEERS`: the running daemons of `envs`.
pub fn peers(envs: &[&Env]) -> (&'static str, String) {
    let list: Vec<String> = envs.iter().map(|e| e.peer_arg()).collect();
    ("LIGHTBULB_CONNECT_PEERS", list.join(","))
}

/// The join wait (600 s), shortened to `s`.
pub fn wait_s(s: u64) -> (&'static str, String) {
    ("LIGHTBULB_CONNECT_DEBUG_JOIN_WAIT_S", s.to_string())
}

/// A `config.toml` line naming the computer.
pub fn computer(name: &str) -> String {
    format!("computer = \"{name}\"\n")
}

/// A fresh identity outside any state dir.
pub fn identity() -> Identity {
    Identity::load_or_create(tempfile::tempdir().unwrap().path()).unwrap()
}

/// The running daemon of `env`, on the loopback.
pub fn addr(env: &Env) -> EndpointAddr {
    loopback(&env.identity().key, env.status()["port"].as_u64().unwrap())
}

/// The member `key` listening on loopback `port`.
pub fn loopback(key: &str, port: u64) -> EndpointAddr {
    let key = PublicKey::from_bytes(&identity::key_bytes(key).unwrap()).unwrap();
    EndpointAddr::new(key).with_ip_addr(format!("127.0.0.1:{port}").parse().unwrap())
}

/// A member played by the test: its own endpoint, holding `id`'s key.
pub async fn endpoint(id: &Identity) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::from_bytes(&id.signing.to_bytes()))
        .bind()
        .await
        .unwrap()
}

/// One member connection played by the test: the connection and its one stream.
pub struct Peer {
    pub conn: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
}

impl Peer {
    /// Dials `env`'s daemon on the member ALPN and opens the connection's one stream.
    pub async fn dial(ep: &Endpoint, env: &Env) -> Peer {
        let conn = ep.connect(addr(env), ALPN).await.unwrap();
        let (send, recv) = conn.open_bi().await.unwrap();
        Peer { conn, send, recv }
    }

    pub async fn send(&mut self, f: &Frame) {
        frames::write(&mut self.send, f).await.unwrap();
    }

    /// A frame as raw JSON (`v`), for fields a `Frame` cannot spell (a hand-set `sig`).
    pub async fn send_raw(&mut self, v: &Value) {
        let body = serde_json::to_vec(v).unwrap();
        self.send
            .write_all(&(body.len() as u32).to_be_bytes())
            .await
            .unwrap();
        self.send.write_all(&body).await.unwrap();
    }

    pub async fn hello(&mut self, heads: Vec<String>) {
        self.hello_full(heads, false).await;
    }

    /// A `hello` that also says whether this peer syncs memory.
    pub async fn hello_full(&mut self, heads: Vec<String>, memory: bool) {
        let protocol = PROTOCOL;
        let addrs = vec![];
        self.send(&Frame::Hello {
            protocol,
            heads,
            addrs,
            memory,
        })
        .await;
    }

    /// The next frame `pred` holds for (the others are skipped), within 5 s.
    pub async fn recv_where(&mut self, pred: impl Fn(&Frame) -> bool) -> Frame {
        loop {
            let f = tokio::time::timeout(Duration::from_secs(5), frames::read(&mut self.recv))
                .await
                .expect("a frame within 5 s")
                .unwrap();
            if pred(&f) {
                return f;
            }
        }
    }

    /// The `ack` for envelope `id`, as `(state, reason)`.
    pub async fn ack(&mut self, id: &str) -> (String, Option<String>) {
        match self
            .recv_where(|f| matches!(f, Frame::Ack { id: i, .. } if i == id))
            .await
        {
            Frame::Ack { state, reason, .. } => (state, reason),
            _ => unreachable!(),
        }
    }

    /// The next frame other than a `presence` (each `hello` is also answered with one).
    pub async fn recv(&mut self) -> Frame {
        self.recv_where(|f| !matches!(f, Frame::Presence { .. }))
            .await
    }

    /// The next `presence`.
    pub async fn presence(&mut self) -> Frame {
        self.recv_where(|f| matches!(f, Frame::Presence { .. }))
            .await
    }
}

/// A valid published session `session_id` (a codex one, idle).
pub fn remote(session_id: &str) -> Remote {
    Remote {
        session_id: session_id.into(),
        agent: "codex".into(),
        repo: None,
        branch: None,
        folder: "x".into(),
        status: "idle".into(),
        doing: None,
        tier: "pull".into(),
        title: None,
        free: None,
        waiting_for: None,
    }
}

/// `member`'s presence `seq` of `sessions`, nothing known or kept.
pub fn presence_with(member: &str, seq: u64, sessions: Vec<Remote>) -> Frame {
    Frame::Presence {
        member: member.into(),
        seq,
        sessions,
        known: vec![],
        kept: vec![],
        ended: vec![],
    }
}

/// Whether `env`'s `directory` lists `session_id`, not ended.
pub fn sees(env: &Env, session_id: &str) -> bool {
    let r = env.ask(json!({"id": 1, "op": "directory"}));
    r["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["session_id"] == session_id && s["status"] != "ended")
}

/// A member `who` played by the test, dialed in: `hello`, then `presence`.
pub async fn played(who: &Identity, env: &Env) -> (Peer, Endpoint) {
    let ep = endpoint(who).await;
    let mut p = Peer::dial(&ep, env).await;
    p.hello(vec![]).await;
    p.presence().await;
    (p, ep)
}

/// The one number `sql` selects from the database at `db`.
pub fn count(db: &std::path::Path, sql: &str) -> i64 {
    let c = rusqlite::Connection::open(db).unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// `e`'s Spark address.
pub fn spark(e: &Env) -> String {
    format!("{}/spark", e.short())
}

/// `e`'s Spark, registered by a person (`register {app: "spark"}`).
pub fn register(e: &Env) {
    let r = person(e, json!({"id": 1, "op": "register", "app": "spark"}));
    assert_eq!(r["key"], spark(e), "{r}");
}

/// Waits up to 10 s for a message to `e`'s Spark and takes it (as a person: the address is
/// person-only); the first when more wait.
pub fn take_spark(e: &Env) -> Value {
    take_spark_into(e, Value::Null)
}

/// `take_spark`, its files written into `out`.
pub fn take_spark_with_files(e: &Env, out: &std::path::Path) -> Value {
    take_spark_into(e, json!(out))
}

fn take_spark_into(e: &Env, files_to: Value) -> Value {
    let key = spark(e);
    let mut got = vec![];
    until(10, "a message for Spark", || {
        let req = json!({"id": 1, "op": "inbox", "key": key, "files_to": files_to});
        let r = person(e, req);
        got = r["messages"].as_array().cloned().unwrap_or_default();
        !got.is_empty()
    });
    got.remove(0)
}
