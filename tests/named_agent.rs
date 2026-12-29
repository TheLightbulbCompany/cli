//! Agents that bloodline does not know: a name of their own (`--as`, `$BLOODLINE_AS`), and none of the commands that
//! are the person's. The Rust version has neither, so there is nothing to test in it.
#[path = "common/name.rs"]
mod name;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Output, Stdio};

struct Env {
    state: tempfile::TempDir,
    home: tempfile::TempDir,
}

/// Neither output is a terminal, as when an agent reads what a command says. Without it the tests' build takes
/// them for one.
const PIPED: (&str, &str) = ("LIGHTBULB_CONNECT_DEBUG_PIPED", "1");
const NAMED: (&str, &str) = ("BLOODLINE_AS", "muse");
const MARKED: (&str, &str) = ("AI_AGENT", "muse-code");
const NOT_YOU: &str = "not from an agent";

impl Env {
    /// None for the Rust version.
    fn new() -> Option<Env> {
        std::env::var_os("LIGHTBULB_TEST_BIN")?;
        Some(Env {
            state: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        })
    }
    fn cmd(&self, args: &[&str], vars: &[(&str, &str)]) -> Command {
        let mut c = Command::new(std::env::var_os("LIGHTBULB_TEST_BIN").unwrap());
        c.args(args)
            .env("LIGHTBULB_CONNECT_HOME", self.state.path())
            .env("LIGHTBULB_CONNECT_NO_LAUNCHCTL", "1")
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env_remove("AI_AGENT")
            .envs(vars.iter().copied());
        c
    }
    /// Says yes to what it asks.
    fn run(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut c = self.cmd(args, vars);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        // It may be gone before it reads this.
        let _ = child.stdin.take().unwrap().write_all(b"y\n");
        child.wait_with_output().unwrap()
    }
    /// What it prints, once it went well.
    fn ok(&self, args: &[&str], vars: &[(&str, &str)]) -> String {
        let o = self.run(args, vars);
        assert!(o.status.success(), "{args:?}: {}", said(&o));
        String::from_utf8(o.stdout).unwrap()
    }
}
impl Drop for Env {
    fn drop(&mut self) {
        // The person stops the service: it is this test's own.
        let _ = self.run(&["daemon", "--uninstall"], &[]);
        // Linux has no such command.
        #[cfg(target_os = "linux")]
        if let Some(pid) = lightbulb::os::proc::lock_holder(self.state.path()) {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}
fn said(o: &Output) -> String {
    [&o.stdout[..], &o.stderr[..]]
        .map(String::from_utf8_lossy)
        .concat()
}

#[test]
fn an_agent_nobody_knows_is_refused_what_is_the_persons() {
    let Some(e) = Env::new() else { return };
    e.ok(&["who"], &[]);
    let dir = e.home.path().to_str().unwrap();
    for how in [PIPED, NAMED, MARKED] {
        for args in [
            &["leave"][..],
            &["remove", "ann"],
            &["held"],
            &["memory", "team", "off"],
            &["memory", "forget", "abcdef"],
            &["sessions", "turns", "off"],
            &["relay", "--clear"],
            &["folder", dir, "off"],
            &["workers", "on"],
            &["invite"],
            &["daemon", "--uninstall"],
            &["setup", "--remove"],
        ] {
            let o = e.run(args, &[how]);
            assert!(
                !o.status.success() && said(&o).contains(NOT_YOU),
                "{how:?} {args:?}: {}",
                said(&o)
            );
        }
        let o = e.run(&["send", "*", "hi"], &[how]);
        assert!(
            !o.status.success() && said(&o).contains("for people"),
            "{}",
            said(&o)
        );
    }
    // The person, and an agent's mark that was left in the person's own terminal.
    e.ok(&["memory", "team", "off"], &[]);
    e.ok(
        &["memory", "team", "on"],
        &[("AI_AGENT", "claude-code_2-1_agent")],
    );
}

/// In a real terminal (a Windows console, a pseudo-terminal elsewhere) the person is the person.
#[test]
fn a_person_in_a_terminal_is_not_an_agent() {
    let Some(e) = Env::new() else { return };
    e.ok(&["who"], &[]);
    let ours = e.cmd(&["memory", "team", "off"], &[PIPED]);
    let mut c = if cfg!(windows) {
        // No title: without quotes, which `Command` leaves out, it is taken for the program.
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "/MIN", "/WAIT"]);
        c
    } else {
        let mut c = Command::new("script");
        c.args(["-q", "/dev/null"]);
        c
    };
    if cfg!(target_os = "linux") {
        // Its `script` takes the command as one text; no word here has a space.
        let words = std::iter::once(ours.get_program()).chain(ours.get_args());
        let words: Vec<_> = words.map(|w| w.to_str().unwrap()).collect();
        c.args(["-c", &words.join(" ")]);
    } else {
        c.arg(ours.get_program()).args(ours.get_args());
    }
    for (k, v) in ours.get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    let o = c.stdin(Stdio::null()).output().unwrap();
    let set = std::fs::read_to_string(e.state.path().join("config.toml")).unwrap_or_default();
    assert!(set.contains("memory_team = false"), "{set}{}", said(&o));
}

#[test]
fn a_named_agent_sends_and_gets_answers_as_itself() {
    let Some(e) = Env::new() else { return };
    let sent = e.ok(
        &[
            "send",
            "inbox",
            "hello",
            "--as",
            "muse",
            "--request-id",
            "q1",
        ],
        &[PIPED],
    );
    assert!(
        sent.contains("/muse. Replies: bloodline listen --as muse"),
        "{sent}"
    );
    let got = e.ok(&["listen", "--as", "inbox", "--once"], &[]);
    assert!(
        got.contains("hello") && got.contains("/muse \"…\" --reply-to q1\n"),
        "{got}"
    );
    e.ok(
        &[
            "send",
            "muse",
            "hi muse",
            "--reply-to",
            "q1",
            "--request-id",
            "a1",
        ],
        &[],
    );
    let got = e.ok(&["listen", "--as", "muse", "--once"], &[PIPED]);
    assert!(
        got.contains("hi muse") && got.contains("--reply-to a1 --as muse"),
        "{got}"
    );
    e.ok(&["receipt", "q1", "--as", "muse"], &[PIPED]);
    e.ok(&["receipt", "q1"], &[NAMED]);

    // Without a name it is not the person either.
    let sent = e.ok(&["send", "inbox", "x", "--request-id", "q2"], &[PIPED]);
    assert!(
        sent.contains("/agent. Replies: bloodline listen --as agent"),
        "{sent}"
    );
    e.ok(&["receipt", "q2"], &[PIPED]);
    for bad in ["terminal", "spark", "a b"] {
        assert!(
            !e.run(&["send", "inbox", "x", "--as", bad], &[])
                .status
                .success(),
            "{bad}"
        );
    }
    let me = e.run(&["send", "inbox", "x", "--from", "terminal"], &[PIPED]);
    assert!(!me.status.success(), "{}", said(&me));
}

/// Calls each tool once on a server started with `args`; what each one said.
fn tools(e: &Env, args: &[&str], calls: &[(&str, Value)]) -> Vec<String> {
    let mut child = e
        .cmd(args, &[PIPED])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = child.stdin.take().unwrap();
    let mut from = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut ask = |id: usize, method: &str, params: Value| -> Value {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(to, "{line}").unwrap();
        serde_json::from_str(&from.next().unwrap().unwrap()).unwrap()
    };
    ask(
        0,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "muse", "version": "1"}}),
    );
    let mut out = vec![];
    for (i, (tool, args)) in calls.iter().enumerate() {
        let r = ask(
            i + 1,
            "tools/call",
            json!({"name": tool, "arguments": args}),
        );
        out.push(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    drop(ask);
    drop(to);
    child.wait().unwrap();
    out
}

#[test]
fn a_named_mcp_server_has_an_address() {
    let Some(e) = Env::new() else { return };
    let calls = [
        ("find_sessions", json!({})),
        (
            "send_message",
            json!({"session_id": "inbox", "text": "from the tool", "request_id": "m1"}),
        ),
        ("message_receipt", json!({"request_id": "m1"})),
        (
            "remember",
            json!({"subject": "launch day", "fact": "Friday", "kind": "fact"}),
        ),
        ("check_inbox", json!({})),
    ];
    // No name: as before.
    assert_eq!(
        tools(&e, &["mcp"], &calls)[0],
        r#"{"error":"source_unidentified"}"#
    );
    let got = tools(&e, &["mcp", "--as", "muse"], &calls);
    for g in &got {
        assert!(!g.contains("\"error\""), "{got:?}");
    }
    assert!(got[4].contains("\"messages\":[]"), "{got:?}");
    assert!(e
        .ok(&["memory", "export"], &[])
        .contains(r#""harness":"muse""#));
    e.ok(&["send", "muse", "for the tool"], &[]);
    let got = tools(&e, &["mcp", "--as", "muse"], &calls[4..]);
    assert!(got[0].contains("for the tool"), "{got:?}");
    let o = e.run(&["mcp", "--as", "terminal"], &[]);
    assert!(!o.status.success());
}
