//! `mcp` driven over stdio as an agent drives it: the built binary, JSON-RPC lines.
//! The calling agent is pinned with LIGHTBULB_CONNECT_HOOK_CALLER (debug builds only),
//! since the test runner is not an agent.

use lightbulb::mail::MAX_HOPS;
use lightbulb::os::ipc::connect_blocking;
use lightbulb::{os, paths};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Lines, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// The program under test: `$LIGHTBULB_TEST_BIN`, else the one cargo built.
fn bin_exe() -> &'static str {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        std::env::var("LIGHTBULB_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_lightbulb").into())
    })
}
const NOTE: &str = "unread message(s) for this session; they arrive at your next step.";

struct Net {
    dir: tempfile::TempDir,
    claude: tempfile::TempDir,
    daemon: Child,
}

impl Net {
    fn new() -> Net {
        Net::with_config("")
    }

    /// A daemon (and its MCP servers) with network workers on.
    fn workers() -> Net {
        Net::with_config("network_workers = true\n")
    }

    fn with_config(config: &str) -> Net {
        let dir = tempfile::tempdir().unwrap();
        let claude = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let daemon = Command::new(bin_exe())
            .arg("daemon")
            .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
            .env(paths::HOME_ENV, dir.path())
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", claude.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let net = Net {
            dir,
            claude,
            daemon,
        };
        // 20 s: a cold start right after a rebuild can take a while.
        for _ in 0..200 {
            if connect_blocking(&net.dir.path().join(paths::SOCKET)).is_ok() {
                return net;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("daemon socket never came up");
    }

    fn call(&self, req: Value) -> Value {
        let mut s = connect_blocking(&self.dir.path().join(paths::SOCKET)).unwrap();
        s.write_all(format!("{req}\n").as_bytes()).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn register(&self, provider: &str, conversation: &str, p: &os::Process) -> String {
        let r = self.call(
            json!({"id": 1, "op": "register", "session": {"provider": provider,
            "conversation": conversation, "pid": p.pid, "birth_micros": p.birth_micros,
            "cwd": "/tmp"}}),
        );
        r["key"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"))
            .to_string()
    }

    /// An unregistered sender on this computer.
    fn peer(&self) -> String {
        let short = self.call(json!({"id": 1, "op": "status"}))["member_key_short"]
            .as_str()
            .unwrap()
            .to_string();
        format!("{short}/codex:a")
    }

    fn send(&self, from: &str, to: &str, text: &str, rid: &str) {
        let r = self.call(json!({"id": 1, "op": "send", "from": from, "to": to,
            "text": text, "request_id": rid}));
        assert_eq!(r["receipt"]["state"], "stored", "{r}");
    }

    /// The MCP server, run as the agent process `as_`.
    fn mcp(&self, as_: &os::Process) -> Mcp {
        self.mcp_named(as_, None)
    }

    /// `mcp`, with `--server-name` when `name` is given.
    fn mcp_named(&self, as_: &os::Process, name: Option<&str>) -> Mcp {
        let mut child = Command::new(bin_exe())
            .arg("mcp")
            .args(name.map(|n| ["--server-name", n]).into_iter().flatten())
            .env(paths::HOME_ENV, self.dir.path())
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", self.claude.path())
            .env(
                "LIGHTBULB_CONNECT_HOOK_CALLER",
                format!("{}:{}", as_.pid, as_.birth_micros),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut m = Mcp {
            stdin: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            next: 1,
            seen: vec![],
        };
        let init = m.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}}),
        );
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            name.unwrap_or(&named("lightbulb")),
            "{init}"
        );
        m.write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        m
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        let sent = connect_blocking(&self.dir.path().join(paths::SOCKET))
            .and_then(|mut s| s.write_all(b"{\"id\":0,\"op\":\"shutdown\"}\n"));
        // Never an unbounded wait: a daemon that did not hear it (one that had not come up when
        // the test panicked) would hang the whole suite.
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while sent.is_ok() && std::time::Instant::now() < end {
            if !matches!(self.daemon.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
    /// What the server sent that answered no request (notifications).
    seen: Vec<Value>,
}

/// A tool call's outcome: whether it is an error, and its text.
struct Out {
    error: bool,
    text: String,
}

impl Out {
    /// The JSON before any trailing note.
    fn json(&self) -> Value {
        let body = self.text.split("\n\n").next().unwrap();
        serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {}", self.text))
    }
}

impl Mcp {
    fn write(&mut self, v: Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = self.lines.next().expect("server closed").unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v;
            }
            self.seen.push(v);
        }
    }

    fn tool_meta(&mut self, name: &str, args: Value, meta: Value) -> Out {
        let r = self.rpc(
            "tools/call",
            json!({"name": name, "arguments": args, "_meta": meta}),
        );
        let res = &r["result"];
        Out {
            error: res["isError"] == true,
            text: res["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("{r}"))
                .to_string(),
        }
    }

    fn tool(&mut self, name: &str, args: Value) -> Out {
        self.tool_meta(name, args, json!({}))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Ends `o`'s process, so the sessions it owned can be read and ended by anyone.
fn stop(o: &mut Other) {
    o.0.kill().unwrap();
    o.0.wait().unwrap();
}

/// Another live process for a session to belong to; killed on drop.
struct Other(Child, os::Process);

impl Other {
    fn new() -> Other {
        let child = common::sleeper().spawn().unwrap();
        let p = os::process(child.id()).unwrap();
        Other(child, p)
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// This engine's binary at `to`, copied by a child `cp`: a parallel test's fork inherits any write
/// fd this process holds until it execs, and exec of a file open for writing fails (ETXTBSY).
fn copy_exe(to: &std::path::Path) {
    if cfg!(windows) {
        std::fs::copy(bin_exe(), to).unwrap();
        return;
    }
    assert!(Command::new("cp")
        .arg(bin_exe())
        .arg(to)
        .status()
        .unwrap()
        .success());
}

/// A live process whose executable is named `opencode` (this engine's binary copied under that
/// name, a hook waiting for its stdin to end), for the agent above an OpenCode MCP server;
/// killed on drop.
/// The temp dir holds its executable: kept for the process's lifetime.
struct FakeOpencode(Child, os::Process, #[allow(dead_code)] tempfile::TempDir);

impl FakeOpencode {
    fn new() -> FakeOpencode {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir
            .path()
            .join(format!("opencode{}", std::env::consts::EXE_SUFFIX));
        // A copy, not a hard link: macOS may name a hard-linked running image by its other link.
        copy_exe(&exe);
        let mut child = Command::new(&exe)
            .args(["hook", "none", "none"])
            .env(paths::HOME_ENV, dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Until its exec lands, the child's executable is still this test's.
        for _ in 0..50 {
            let p = os::process(child.id()).unwrap();
            if p.executable.file_stem().is_some_and(|n| n == "opencode") {
                return FakeOpencode(child, p, dir);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("the fake opencode never ran");
    }
}

impl Drop for FakeOpencode {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// OpenCode 2.x names its session in every call's `_meta`: among one OpenCode process's
/// sessions that picks the source, and a session no hook has registered yet is registered
/// from the MCP side (to that OpenCode process) on its first call.
#[test]
fn opencode_calls_pick_and_register_their_session_from_meta() {
    let net = Net::new();
    let oc = FakeOpencode::new();
    let a = net.register("opencode", "ses_a", &oc.1);
    let b = net.register("opencode", "ses_b", &oc.1);
    let mut m = net.mcp(&oc.1);
    let this = |v: &Value| -> Vec<String> {
        v["sessions"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .filter(|s| s["is_this_session"] == true)
            .map(|s| s["session_id"].as_str().unwrap().to_string())
            .collect()
    };
    let meta = |id: &str| json!({"ai.opencode/sessionID": id});
    assert_eq!(
        m.tool("find_sessions", json!({})).text,
        r#"{"error":"source_ambiguous"}"#
    );
    for key in [&b, &a] {
        let id = key.rsplit(':').next().unwrap();
        let v = m.tool_meta("find_sessions", json!({}), meta(id)).json();
        assert_eq!(this(&v), std::slice::from_ref(key), "{v}");
    }

    // An OpenCode process with no session yet: its first call registers the one it names, to
    // that process. An id that is no session id is refused first and registers nothing.
    let oc = FakeOpencode::new();
    let mut m = net.mcp(&oc.1);
    let before = net.call(json!({"id": 1, "op": "sessions"}))["sessions"].clone();
    for bad in ["a b", "", "x/y", &"s".repeat(129)] {
        let out = m.tool_meta("find_sessions", json!({}), meta(bad));
        assert_eq!(out.text, r#"{"error":"source_unidentified"}"#, "{bad:?}");
    }
    assert_eq!(
        net.call(json!({"id": 1, "op": "sessions"}))["sessions"],
        before
    );
    // The fake OpenCode is not above this MCP server in the process tree (the test spawns
    // both), so the daemon refuses its pid as the registering caller: a process that merely
    // names an agent cannot take a session for it. (A real OpenCode is the server's parent.)
    let out = m.tool_meta("find_sessions", json!({}), meta("ses_new"));
    assert_eq!(out.text, r#"{"error":"source_unidentified"}"#);
    assert_eq!(
        net.call(json!({"id": 1, "op": "sessions"}))["sessions"],
        before
    );
}

/// A subagent's tool call names its child session, which no hook registers (the plugin skips
/// child sessions): it never gets a row of its own. With one session on the OpenCode process
/// it is that session's call; with several it is unidentified.
#[test]
fn an_opencode_subagent_call_registers_no_session() {
    let net = Net::new();
    let oc = FakeOpencode::new();
    let parent = net.register("opencode", "ses_parent", &oc.1);
    let mut m = net.mcp(&oc.1);
    let rows = || net.call(json!({"id": 1, "op": "sessions"}))["sessions"].clone();
    let meta = json!({"ai.opencode/sessionID": "ses_child"});
    let v = m.tool_meta("find_sessions", json!({}), meta.clone()).json();
    let this: Vec<&Value> = v["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .filter(|s| s["is_this_session"] == true)
        .collect();
    assert_eq!(this.len(), 1, "{v}");
    assert_eq!(this[0]["session_id"], parent.as_str());
    assert_eq!(rows().as_array().map(Vec::len), Some(1), "{}", rows());

    net.register("opencode", "ses_other", &oc.1);
    let out = m.tool_meta("find_sessions", json!({}), meta);
    assert_eq!(out.text, r#"{"error":"source_unidentified"}"#);
    assert_eq!(rows().as_array().map(Vec::len), Some(2), "{}", rows());
}

/// The OpenCode meta key means nothing to another agent: it never registers a session for it.
#[test]
fn a_non_opencode_caller_with_opencode_meta_is_unaffected() {
    let net = Net::new();
    let claude = Other::new();
    let key = net.register("claude", "c1", &claude.1);
    let mut m = net.mcp(&claude.1);
    let v = m
        .tool_meta(
            "find_sessions",
            json!({}),
            json!({"ai.opencode/sessionID": "ses_x"}),
        )
        .json();
    let this: Vec<&Value> = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["is_this_session"] == true)
        .collect();
    assert_eq!(this.len(), 1, "{v}");
    assert_eq!(this[0]["session_id"], key.as_str());
    // With no session of its own, it stays unidentified and nothing is registered.
    let lone = Other::new();
    let mut m = net.mcp(&lone.1);
    let out = m.tool_meta(
        "find_sessions",
        json!({}),
        json!({"ai.opencode/sessionID": "ses_y"}),
    );
    assert_eq!(out.text, r#"{"error":"source_unidentified"}"#);
    let sessions = net.call(json!({"id": 1, "op": "sessions"}))["sessions"].clone();
    assert_eq!(sessions.as_array().map(Vec::len), Some(1), "{sessions}");
}

fn me() -> os::Process {
    os::process(std::process::id()).unwrap()
}

/// A headless run sends as itself, and `find_sessions` does not show it.
#[test]
fn a_headless_run_can_send_and_is_not_found() {
    let net = Net::new();
    let mut other = Other::new();
    let codex = net.register("codex", "t1", &other.1);
    let p = me();
    let r = net.call(
        json!({"id": 1, "op": "register", "session": {"provider": "claude",
        "conversation": "run", "pid": p.pid, "birth_micros": p.birth_micros, "cwd": "/tmp",
        "headless": true}}),
    );
    let run = r["key"].as_str().unwrap().to_string();
    let mut m = net.mcp(&me());
    let v = m.tool("find_sessions", json!({})).json();
    assert_eq!(v["total"], 1, "{v}");
    assert_eq!(v["sessions"][0]["session_id"], codex.as_str(), "{v}");
    let out = m.tool(
        "send_message",
        json!({"request_id": "r-headless", "text": "hi", "session_id": codex}),
    );
    assert!(!out.error, "{}", out.text);
    assert_eq!(out.json()["state"], "stored");
    stop(&mut other);
    let r = net.call(json!({"id": 1, "op": "inbox", "key": codex}));
    assert_eq!(r["messages"][0]["from"], run.as_str(), "{r}");
}

#[test]
fn send_message_from_claude_to_codex_returns_stored_and_receipt_follows() {
    let net = Net::new();
    let mut codex = Other::new();
    let from = net.register("claude", "c1", &me());
    let to = net.register("codex", "t1", &codex.1);
    let mut m = net.mcp(&me());

    let out = m.tool(
        "send_message",
        json!({"request_id": "r1", "text": "hi codex", "session_id": to}),
    );
    assert!(!out.error, "{}", out.text);
    assert_eq!(out.json()["state"], "stored");
    assert_eq!(out.json()["request_id"], "r1");

    let out = m.tool("message_receipt", json!({"request_id": "r1"}));
    assert_eq!(out.json()["state"], "stored");

    // The codex session takes it; the sender's receipt follows.
    stop(&mut codex);
    let r = net.call(json!({"id": 1, "op": "inbox", "key": to}));
    assert_eq!(r["messages"][0]["from"], from.as_str());
    assert_eq!(r["messages"][0]["text"], "hi codex");
    let out = m.tool("message_receipt", json!({"request_id": "r1"}));
    assert_eq!(out.json()["state"], "delivered");
}

#[test]
fn check_inbox_waits_until_mail_arrives() {
    let net = Net::new();
    let key = net.register("claude", "c1", &me());
    let mut m = net.mcp(&me());

    let started = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_secs(1));
            net.send(&net.peer(), &key, "late news", "r9");
        });
        let out = m.tool("check_inbox", json!({"wait_secs": 3}));
        let took = started.elapsed();
        assert!(!out.error, "{}", out.text);
        assert!(
            took >= Duration::from_millis(900) && took < Duration::from_millis(2500),
            "{took:?}"
        );
        let msgs = out.json()["messages"].clone();
        assert_eq!(msgs.as_array().unwrap().len(), 1, "{msgs}");
        let msg = &msgs[0];
        assert_eq!(msg["request_id"], "r9");
        assert_eq!(msg["from"], net.peer());
        assert_eq!(msg["text"], "late news", "{msg}");
        let framed = msg["framed"].as_str().unwrap();
        assert!(
            framed.contains("late news") && framed.contains("reply_to=\"r9\""),
            "{msg}"
        );
        for f in ["id", "thread", "sent_at"] {
            assert!(!msg[f].is_null(), "{f} missing: {msg}");
        }
    });
    let out = m.tool("check_inbox", json!({"wait_secs": 601}));
    assert!(out.error);
    assert_eq!(out.json(), json!({"error": "bad_request"}));
}

#[test]
fn source_unidentified_when_no_session_matches() {
    let net = Net::new();
    net.register("claude", "someone-else", &Other::new().1);
    let mut m = net.mcp(&me());
    for (tool, args) in [
        ("find_sessions", json!({})),
        (
            "send_message",
            json!({"request_id": "r1", "text": "t", "session_id": "x/claude:y"}),
        ),
        ("message_receipt", json!({"request_id": "r1"})),
        ("check_inbox", json!({})),
    ] {
        let out = m.tool(tool, args);
        assert!(out.error, "{tool}");
        assert_eq!(out.text, r#"{"error":"source_unidentified"}"#, "{tool}");
    }
}

#[test]
fn tool_results_carry_the_unread_note_for_pull_tier() {
    let net = Net::new();
    let key = net.register("claude", "c1", &me());
    let mut m = net.mcp(&me());
    let out = m.tool("find_sessions", json!({}));
    assert!(!out.text.contains(NOTE), "no mail, no note: {}", out.text);

    net.send(&net.peer(), &key, "one", "r1");
    net.send(&net.peer(), &key, "two", "r2");
    let out = m.tool("find_sessions", json!({}));
    assert!(
        out.text
            .ends_with("\n\n2 unread message(s) for this session; they arrive at your next step."),
        "{}",
        out.text
    );
    // The note only counts: the mail still waits.
    let out = m.tool("check_inbox", json!({}));
    assert_eq!(out.json()["messages"].as_array().unwrap().len(), 2);
    assert!(!out.text.contains(NOTE));
}

#[test]
fn find_sessions_lists_ended_ones_after_the_live_with_their_resume() {
    let net = Net::new();
    let other = Other::new();
    let mine = net.register("claude", "c1", &me());
    let live = net.register("codex", "t1", &other.1);
    let ended = net.register("codex", "t2", &me());
    let r = net.call(json!({"id": 1, "op": "end", "key": ended, "reason": "session-end"}));
    assert_eq!(r["ended"], true, "{r}");
    let mut m = net.mcp(&me());

    let v = m.tool("find_sessions", json!({})).json();
    assert_eq!(v["total"], 3, "{v}");
    let list = v["sessions"].as_array().unwrap();
    let ids: Vec<&str> = list
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert!(
        ids[..2].contains(&mine.as_str()) && ids[..2].contains(&live.as_str()),
        "{v}"
    );
    assert_eq!(ids[2], ended, "{v}");
    assert_eq!(list[2]["status"], "ended", "{v}");
    assert_eq!(list[2]["reason"], "session-end", "{v}");
    assert_eq!(
        list[2]["resume"],
        common::in_folder("/tmp", "codex resume t2"),
        "{v}"
    );
    assert!(list[2]["ended_at"].is_u64(), "{v}");
    assert!(list[0].get("resume").is_none(), "{v}");
}

#[test]
fn ended_rows_do_not_push_live_teammates_off_the_page() {
    let (a, b) = common::pair(&[]);
    let codex = Other::new();
    let mine = register_on(&a, "claude", "c1", &me(), "/tmp");
    let theirs = register_on(&b, "codex", "b1", &codex.1, "/tmp/api");
    for i in 0..3 {
        let key = register_on(&a, "codex", &format!("e{i}"), &me(), "/tmp");
        let r = a.ask(json!({"id": 1, "op": "end", "key": key}));
        assert_eq!(r["ended"], true, "{r}");
    }
    common::until(15, "A sees B's session", || common::sees(&a, &theirs));
    let mut m = mcp_on(&a, &me());
    let v = m.tool("find_sessions", json!({"limit": 2})).json();
    assert_eq!(v["total"], 5, "{v}");
    let ids: Vec<&str> = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [mine.as_str(), theirs.as_str()], "{v}");
}

#[test]
fn a_receipt_says_when_its_session_has_ended() {
    const ENDED: &str = "That session has ended. It reads this only if resumed within a day.";
    let (a, b) = common::pair(&[]);
    let codex = Other::new();
    let from = register_on(&a, "claude", "c1", &me(), "/tmp");
    let live = register_on(&a, "codex", "live", &codex.1, "/tmp");
    let gone = register_on(&a, "codex", "gone", &me(), "/tmp");
    let theirs = register_on(&b, "codex", "b1", &me(), "/tmp/api");
    for (e, key) in [(&a, &gone), (&b, &theirs)] {
        let r = e.ask(json!({"id": 1, "op": "end", "key": key, "reason": "session-end"}));
        assert_eq!(r["ended"], true, "{r}");
    }
    let listed = |status: &str| {
        a.ask(json!({"id": 1, "op": "directory"}))["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["session_id"] == theirs.as_str() && s["status"] == status)
    };
    common::until(15, "A sees B's session ended", || listed("ended"));
    let mut m = mcp_on(&a, &me());
    let send = |m: &mut Mcp, to: &str, rid: &str| {
        m.tool(
            "send_message",
            json!({"session_id": to, "text": "hi", "request_id": rid}),
        )
        .json()
    };
    for (to, rid) in [(&gone, "r1"), (&theirs, "r2")] {
        let v = send(&mut m, to, rid);
        assert!(v["note"].as_str().unwrap().ends_with(ENDED), "{v}");
        let v = m.tool("message_receipt", json!({"request_id": rid})).json();
        assert!(v["note"].as_str().unwrap().ends_with(ENDED), "{v}");
    }
    assert_eq!(a.state(&from, "r1"), "stored");
    let v = send(&mut m, &live, "r3");
    assert!(!v.to_string().contains(ENDED), "{v}");
}

#[test]
fn find_sessions_marks_is_this_session() {
    let net = Net::new();
    let other = Other::new();
    let mine = net.register("claude", "c1", &me());
    let theirs = net.register("codex", "t1", &other.1);
    let mut m = net.mcp(&me());

    let out = m.tool("find_sessions", json!({}));
    let v = out.json();
    assert_eq!(v["total"], 2, "{v}");
    let find = |key: &str| {
        v["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == key)
            .cloned()
            .unwrap_or_else(|| panic!("{key} not in {v}"))
    };
    let (a, b) = (find(&mine), find(&theirs));
    assert_eq!(
        (a["is_this_session"].clone(), b["is_this_session"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(b["agent"], "codex");
    assert_eq!(b["status"], "idle");
    assert_eq!(b["cwd"], "/tmp");
    assert_eq!(
        b["person_verified"], true,
        "this computer, as its label says"
    );
    // `who`'s name for each, and a query by it finds just that one.
    let name = b["name"]
        .as_str()
        .unwrap_or_else(|| panic!("no name in {b}"))
        .to_string();
    assert!(name.starts_with("codex-"), "{name}");
    let by_name = m.tool("find_sessions", json!({"query": name})).json();
    assert_eq!(by_name["total"], 1, "{by_name}");
    assert_eq!(by_name["sessions"][0]["session_id"], theirs.as_str());
    assert_eq!(b["online"], true);
    assert_eq!(b["tier"], "next_step");
    assert!(b["computer"].as_str().is_some_and(|c| !c.is_empty()));
    assert!(b["person"].as_str().is_some_and(|c| !c.is_empty()));

    let v = m
        .tool("find_sessions", json!({"query": "codex", "limit": 5}))
        .json();
    assert_eq!(v["total"], 1, "{v}");
    let v = m.tool("find_sessions", json!({"limit": 1})).json();
    assert_eq!(
        (v["total"].clone(), v["sessions"].as_array().unwrap().len()),
        (json!(2), 1)
    );
}

/// Codex times a tool call out at 60 s: a Codex session's long wait comes back before that.
#[test]
fn a_codex_wait_returns_inside_codexs_tool_timeout() {
    let net = Net::new();
    net.register("codex", "t1", &me());
    let mut m = net.mcp(&me());
    let started = Instant::now();
    let out = m.tool("check_inbox", json!({"wait_secs": 600}));
    let took = started.elapsed();
    assert!(!out.error, "{}", out.text);
    assert_eq!(out.json()["messages"], json!([]));
    assert!(took < Duration::from_secs(60), "{took:?}");
}

#[test]
fn codex_calls_pick_their_thread_from_meta() {
    let net = Net::new();
    let codex = Other::new();
    let t1 = net.register("codex", "t1", &codex.1);
    net.register("codex", "t2", &codex.1);
    let mut m = net.mcp(&codex.1);

    let out = m.tool("find_sessions", json!({}));
    assert_eq!(out.text, r#"{"error":"source_ambiguous"}"#);
    let v = m
        .tool_meta("find_sessions", json!({}), json!({"threadId": "t1"}))
        .json();
    let this: Vec<&Value> = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["is_this_session"] == true)
        .collect();
    assert_eq!(this.len(), 1, "{v}");
    assert_eq!(this[0]["session_id"], t1.as_str());
}

#[cfg(unix)] // unix only: nothing is pushed into Claude Code on Windows, so no push can fail
#[test]
fn a_failed_push_brings_the_unread_note_back() {
    let net = Net::new();
    // This process as a Claude session whose messaging socket has no listener.
    let sock = net.claude.path().join("dead.sock");
    drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
    let sessions = net.claude.path().join(".claude/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let entry = json!({"pid": me().pid, "sessionId": "c9", "cwd": "/tmp",
        "startedAt": lightbulb::os::started_ms(me().pid).unwrap(), "status": "idle", "messagingSocketPath": sock});
    std::fs::write(sessions.join("a.json"), entry.to_string()).unwrap();
    let short = net.call(json!({"id": 1, "op": "status"}))["member_key_short"]
        .as_str()
        .unwrap()
        .to_string();
    let key = format!("{short}/claude:c9");
    let mut m = net.mcp(&me());
    let tier =
        |m: &mut Mcp| m.tool("find_sessions", json!({})).json()["sessions"][0]["tier"].clone();
    assert_eq!(tier(&mut m), "push");

    net.send(&net.peer(), &key, "one", "r1");
    let deadline = Instant::now() + Duration::from_secs(5);
    while tier(&mut m) != "next_step" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = m.tool("find_sessions", json!({}));
    assert_eq!(
        out.json()["sessions"][0]["tier"],
        "next_step",
        "{}",
        out.text
    );
    assert!(out.text.ends_with(&format!("\n\n1 {NOTE}")), "{}", out.text);
}

#[test]
fn the_server_advertises_its_installed_name() {
    let net = Net::new();
    // mcp_named asserts serverInfo.name on initialize.
    net.mcp_named(&me(), Some("work-tools"));
}

#[test]
fn send_message_with_reply_to_alone_answers_the_sender() {
    let net = Net::new();
    let key = net.register("claude", "c1", &me());
    // A name mailbox on this computer: a reply under another prefix would leave it.
    let short = net.call(json!({"id": 1, "op": "status"}))["member_key_short"]
        .as_str()
        .unwrap()
        .to_string();
    let desk = format!("{short}/desk");
    net.send(&desk, &key, "question", "q1");
    let mut m = net.mcp(&me());
    assert!(!m.tool("check_inbox", json!({})).error);
    let out = m.tool(
        "send_message",
        json!({"request_id": "a1", "text": "answer", "reply_to": "q1"}),
    );
    assert!(!out.error, "{}", out.text);
    let r = net.call(json!({"id": 1, "op": "inbox", "key": desk}));
    assert_eq!(r["messages"][0]["text"], "answer", "{r}");
    // Answering it marked the question read.
    let r = net.call(json!({"id": 1, "op": "receipt", "from": desk, "request_id": "q1"}));
    assert_eq!(r["receipt"]["state"], "read", "{r}");
    // Neither a recipient nor a reply_to: refused.
    let out = m.tool("send_message", json!({"request_id": "a2", "text": "t"}));
    assert!(out.error, "{}", out.text);
}

#[test]
fn a_tool_call_after_a_delivery_marks_it_read() {
    let net = Net::new();
    let key = net.register("claude", "c1", &me());
    net.send(&net.peer(), &key, "hello", "r1");
    let mut m = net.mcp(&me());
    assert!(!m.tool("check_inbox", json!({})).error);
    let receipt = || {
        net.call(json!({"id": 1, "op": "receipt", "from": net.peer(), "request_id": "r1"}))
            ["receipt"]["state"]
            .clone()
    };
    assert_eq!(receipt(), "delivered");
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!m.tool("find_sessions", json!({})).error);
    assert_eq!(receipt(), "read");
}

// ---- across members ---------------------------------------------------------------------

mod common;
use common::named;

/// The MCP server on `e`'s daemon, run as the agent process `as_`.
fn mcp_on(e: &common::Env, as_: &os::Process) -> Mcp {
    let mut c = e.base_cmd(Command::new(bin_exe()));
    c.arg("mcp").env(
        "LIGHTBULB_CONNECT_HOOK_CALLER",
        format!("{}:{}", as_.pid, as_.birth_micros),
    );
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut m = Mcp {
        stdin: child.stdin.take().unwrap(),
        lines: BufReader::new(child.stdout.take().unwrap()).lines(),
        child,
        next: 1,
        seen: vec![],
    };
    m.rpc(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}),
    );
    m.write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    m
}

/// Registers `p` on `e` as session `<provider>:<conv>` in `cwd`; its key.
fn register_on(e: &common::Env, provider: &str, conv: &str, p: &os::Process, cwd: &str) -> String {
    let r = e.ask(
        json!({"id": 1, "op": "register", "session": {"provider": provider,
        "conversation": conv, "pid": p.pid, "birth_micros": p.birth_micros, "cwd": cwd}}),
    );
    r["key"]
        .as_str()
        .unwrap_or_else(|| panic!("{r}"))
        .to_string()
}

#[test]
fn find_sessions_lists_teammates_with_person_and_computer() {
    let (a, b) = common::pair(&[]);
    let codex = Other::new();
    let mine = register_on(&a, "claude", "c1", &me(), "/tmp");
    let theirs = register_on(&b, "codex", "b1", &codex.1, "/tmp/api");
    common::until(15, "A sees B's session", || common::sees(&a, &theirs));
    let mut m = mcp_on(&a, &me());
    let v = m.tool("find_sessions", json!({})).json();
    let find = |key: &str| {
        v["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == key)
            .cloned()
            .unwrap_or_else(|| panic!("{key} not in {v}"))
    };
    let (own, bob) = (find(&mine), find(&theirs));
    assert_eq!(own["is_this_session"], true, "{own}");
    assert_eq!(own["computer"], "mac", "{own}");
    assert_eq!(
        (&bob["person"], &bob["computer"], &bob["person_verified"]),
        (&json!("bob"), &json!("mbp"), &json!(false)),
        "{bob}"
    );
    assert_eq!(bob["is_this_session"], false, "{bob}");
    assert_eq!(bob["cwd"], "", "a teammate's path stays on their computer");
    // The query reaches teammates too: by person, by computer.
    for q in ["bob", "mbp"] {
        let v = m.tool("find_sessions", json!({"query": q})).json();
        assert_eq!(v["total"], 1, "{q}: {v}");
    }
}

/// An agent answers the Spark on its own computer as the frame tells it to.
#[test]
fn send_message_answers_the_spark_that_wrote() {
    let e = common::Env::new();
    e.daemon(false, "", &[]);
    common::register(&e);
    let key = register_on(&e, "claude", "c1", &me(), "/tmp");
    let r = common::person(
        &e,
        json!({"id": 1, "op": "send", "from": "spark", "to": key, "text": "which port?",
        "request_id": "q1"}),
    );
    assert_eq!(r["receipt"]["state"], "stored", "{r}");
    let mut m = mcp_on(&e, &me());
    let shown = m.tool("check_inbox", json!({})).text;
    assert!(shown.contains("which port?"), "{shown}");
    assert!(shown.contains("from Your Spark"), "{shown}");
    let reply = json!({"request_id": "a1", "text": "8080", "reply_to": "q1"});
    let v = m.tool("send_message", reply).json();
    assert_eq!(v["state"], "stored", "{v}");
    let got = common::take_spark(&e);
    assert_eq!(
        (&got["text"], &got["reply_to_request"]),
        (&json!("8080"), &json!("q1")),
        "{got}"
    );
    let chat = json!({"request_id": "a2", "text": "hi", "session_id": common::spark(&e)});
    let v = m.tool("send_message", chat).json();
    assert_eq!(v["reason"], "policy", "{v}");
}

#[test]
fn send_message_to_teammate_says_where_it_waits() {
    let (a, b) = (common::Env::new(), common::Env::new());
    // One team: members trust each other, so the message is stored on bob's computer.
    common::seed_team(&a, &b);
    common::start_pair(&a, &b, &common::computer("mac"), &[]);
    register_on(&a, "claude", "c1", &me(), "/tmp");
    let to = format!("{}/codex:b1", b.short());
    let mut m = mcp_on(&a, &me());

    let out = m.tool(
        "send_message",
        json!({"request_id": "r1", "text": "did the token format change?", "session_id": to}),
    );
    assert!(!out.error, "{}", out.text);
    let v = out.json();
    assert_eq!(v["state"], "stored", "{v}");
    assert_eq!(v["note"], "stored on mbp.", "{v}");
    let from = format!("{}/claude:c1", a.short());
    b.take_one(&to);
    common::until(10, "r1 delivered", || a.state(&from, "r1") == "delivered");

    // Groups stay refused.
    let out = m.tool(
        "send_message",
        json!({"request_id": "g1", "text": "x", "session_id": "*"}),
    );
    assert!(out.error);
    assert_eq!(out.json(), json!({"error": "group_send_not_allowed"}));

    // Bob's computer goes offline: queued, retried for a day.
    b.ask(json!({"id": 1, "op": "shutdown"}));
    common::until(10, "B offline", || a.status()["peers"]["online"] == 0);
    let v = m
        .tool(
            "send_message",
            json!({"request_id": "r3", "text": "x", "session_id": to}),
        )
        .json();
    assert_eq!(v["state"], "queued", "{v}");
    let note = v["note"].as_str().unwrap_or_else(|| panic!("{v}"));
    assert!(
        note.starts_with("queued: mbp is offline. Will retry until ") && note.ends_with('.'),
        "{note}"
    );
    assert_eq!(v["online"], false, "{v}");

    // The 12-per-10-minutes limit, in words.
    for i in 4..=13 {
        let rid = format!("r{i}");
        let v = m
            .tool(
                "send_message",
                json!({"request_id": rid, "text": "x", "session_id": to}),
            )
            .json();
        assert_eq!(v["state"], "queued", "{v}");
    }
    let v = m
        .tool(
            "send_message",
            json!({"request_id": "r14", "text": "x", "session_id": to}),
        )
        .json();
    assert_eq!(v["reason"], "loop", "{v}");
    assert_eq!(
        v["note"], "loop limit: 12 messages in 10 minutes to this session",
        "{v}"
    );
}

#[test]
fn check_inbox_record_names_person_and_computer() {
    let (a, b) = common::pair(&[]);
    let mine = register_on(&a, "claude", "c1", &me(), "/tmp");
    let sb = format!("{}/codex:b1", b.short());
    let r = b.send(&sb, &mine, "the token format changed", "q1", None);
    assert_eq!(r["state"], "queued", "{r}");
    let mut m = mcp_on(&a, &me());
    let out = m.tool("check_inbox", json!({"wait_secs": 10}));
    assert!(!out.error, "{}", out.text);
    let msg = out.json()["messages"][0].clone();
    assert_eq!(msg["from"], sb.as_str(), "{msg}");
    assert_eq!(msg["label"], "bob's Codex (not verified)", "{msg}");
    assert_eq!(msg["person"], "bob", "{msg}");
    assert_eq!(msg["person_verified"], false, "{msg}");
    assert_eq!(msg["computer"], "mbp", "{msg}");
    assert_eq!(msg["text"], "the token format changed", "{msg}");
    for f in ["id", "request_id", "thread", "sent_at"] {
        assert!(!msg[f].is_null(), "{f} missing: {msg}");
    }
}

#[test]
fn an_online_teammate_that_has_not_acked_has_not_confirmed_yet() {
    // A drops every ack it is sent: B stays online but never confirms.
    let (a, b) = common::pair(&[("LIGHTBULB_CONNECT_DEBUG_DROP_ACKS", "1".into())]);
    register_on(&a, "claude", "c1", &me(), "/tmp");
    let to = format!("{}/codex:b1", b.short());
    let mut m = mcp_on(&a, &me());
    let v = m
        .tool(
            "send_message",
            json!({"request_id": "r1", "text": "x", "session_id": to}),
        )
        .json();
    assert_eq!(
        (&v["state"], &v["online"]),
        (&json!("queued"), &json!(true)),
        "{v}"
    );
    let note = v["note"].as_str().unwrap_or_else(|| panic!("{v}"));
    assert!(
        note.starts_with("queued: mbp has not confirmed yet. Will retry until "),
        "{note}"
    );
}

#[test]
fn loop_refusals_name_their_limit_here_and_on_a_teammate() {
    let (a, b) = common::pair(&[]);
    let mine = register_on(&a, "claude", "c1", &me(), "/tmp");
    let x = format!("{}/codex:x", a.short());
    let mut m = mcp_on(&a, &me());

    // Here: the agent reply past MAX_HOPS in a chain.
    a.send(&mine, &x, "x", "h0", None);
    for i in 1..MAX_HOPS {
        let (from, to) = if i % 2 == 1 { (&x, &mine) } else { (&mine, &x) };
        a.send(
            from,
            to,
            "x",
            &format!("h{i}"),
            Some(&format!("h{}", i - 1)),
        );
    }
    let v = m
        .tool(
            "send_message",
            json!({"request_id": format!("h{MAX_HOPS}"), "text": "x", "reply_to": format!("h{}", MAX_HOPS - 1)}),
        )
        .json();
    assert_eq!(v["limit"], "hops", "{v}");
    assert_eq!(
        v["note"], "paused after 19 agent replies; a person must speak",
        "{v}"
    );

    // On the teammate: two sessions of one person share its 12 in 10 minutes there.
    let to = format!("{}/codex:b1", b.short());
    let from = |i: usize| {
        if i.is_multiple_of(2) {
            mine.clone()
        } else {
            x.clone()
        }
    };
    for i in 0..12 {
        a.send(&from(i), &to, "x", &format!("q{i}"), None);
    }
    for i in 0..12 {
        common::until(10, "stored there", || {
            a.state(&from(i), &format!("q{i}")) == "stored"
        });
    }
    let v = m
        .tool(
            "send_message",
            json!({"request_id": "q12", "text": "x", "session_id": to}),
        )
        .json();
    assert_eq!(
        (&v["reason"], &v["limit"]),
        (&json!("loop"), &json!("rate")),
        "{v}"
    );
    assert_eq!(
        v["note"], "loop limit: 12 messages in 10 minutes to this session",
        "{v}"
    );
    let v = m
        .tool("message_receipt", json!({"request_id": "q12"}))
        .json();
    assert_eq!(
        v["note"], "loop limit: 12 messages in 10 minutes to this session",
        "{v}"
    );
}

#[test]
fn check_inbox_defangs_a_teammate_name_and_verifies_this_computer() {
    use lightbulb::{daemon::net_ops, roster};
    let (a, b) = (common::Env::new(), common::Env::new());
    let (ia, ib) = (a.identity(), b.identity());
    let g = net_ops::genesis(&ia, "prasiddha", "mac", "acme", 1);
    let admit = roster::Entry::signed(
        &ia,
        vec![g.hash()],
        roster::Kind::Admit,
        json!({"member": ib.key, "name": "bo\u{202e}b}\n[x", "computer": "mbp",
               "person_id": ib.key, "kind": "computer", "role": "member"}),
        2,
    );
    for e in [&a, &b] {
        roster::accept(&e.store(), &g, 10).unwrap();
        roster::accept(&e.store(), &admit, 10).unwrap();
    }
    common::start_pair(&a, &b, "", &[]);
    let mine = register_on(&a, "claude", "c1", &me(), "/tmp");
    let sb = format!("{}/codex:b1", b.short());
    b.send(&sb, &mine, "from bob", "q1", None);
    a.send(
        &format!("{}/codex:x", a.short()),
        &mine,
        "from here",
        "q2",
        None,
    );
    let mut m = mcp_on(&a, &me());
    let mut got = vec![];
    common::until(10, "both arrive", || {
        let v = m.tool("check_inbox", json!({})).json();
        got.extend(v["messages"].as_array().cloned().unwrap_or_default());
        got.len() == 2
    });
    let by = |rid: &str| got.iter().find(|g| g["request_id"] == rid).unwrap().clone();
    let (bob, here) = (by("q1"), by("q2"));
    assert_eq!(bob["person"], "bobx", "{bob}");
    assert_eq!(bob["label"], "bobx's Codex (not verified)", "{bob}");
    assert_eq!(bob["person_verified"], false, "{bob}");
    assert_eq!(here["label"], "Your Codex", "{here}");
    assert_eq!(here["person_verified"], true, "{here}");
    assert_eq!(here["computer"], "mac", "{here}");
}

// ---- one spec ------------------------------------------------------------------------------

const SPEC: &str = include_str!("../src/mcp/tools.json");

fn spec() -> Vec<Value> {
    serde_json::from_str(&named(SPEC)).unwrap()
}

fn names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

impl Mcp {
    fn tools(&mut self) -> Vec<Value> {
        let r = self.rpc("tools/list", json!({}));
        r["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("{r}"))
            .clone()
    }
}

/// `config.toml` naming the computer, with network workers on (every tool listed).
fn mac_workers() -> String {
    format!("{}network_workers = true\n", common::computer("mac"))
}

#[test]
fn tools_list_matches_tools_json() {
    let e = common::Env::new();
    e.daemon(false, &mac_workers(), &[]);
    register_on(&e, "claude", "c1", &me(), "/tmp");
    let mut m = mcp_on(&e, &me());
    let shape = |t: &Value| json!({"name": t["name"], "description": t["description"], "inputSchema": t["inputSchema"]});
    let got: Vec<Value> = m.tools().iter().map(shape).collect();
    let want: Vec<Value> = spec().iter().map(shape).collect();
    assert_eq!(got, want);
    assert_eq!(names(&got).len(), 9);
}

#[test]
fn tools_json_flag_prints_the_spec() {
    // Printed before anything else runs: no daemon, no state read.
    let dir = tempfile::tempdir().unwrap();
    let o = Command::new(bin_exe())
        .args(["mcp", "--tools-json"])
        .env(paths::HOME_ENV, dir.path().join("none"))
        .output()
        .unwrap();
    assert!(!dir.path().join("none").exists());
    assert!(o.status.success());
    assert_eq!(o.stdout, named(SPEC).as_bytes());
}

#[test]
fn tools_json_lists_remember_and_recall() {
    let tool = |n: &str| spec().iter().find(|t| t["name"] == n).unwrap().clone();
    let (recall, remember) = (tool("recall"), tool("remember"));
    assert_eq!(recall["scope"], "network");
    assert_eq!(remember["scope"], "network");
    assert_eq!(
        recall["description"],
        "Call when a task starts or you need something a teammate may know, not on every turn: the answer is one page of about 8,000 tokens, up to about 9,000 on a full page. It also includes excerpts from your own prompts and replies in this repository on this computer, or in every repository when the folder has no git origin."
    );
    assert_eq!(
        remember["description"],
        "Returns what is already known on the subject; call again with `replaces` if yours is a change. Personal unless the person says to share"
    );
    assert_eq!(recall["inputSchema"]["required"], json!(["question"]));
    let p = &remember["inputSchema"]["properties"];
    assert_eq!(
        p["kind"]["enum"],
        json!(["fact", "decision", "lesson", "preference"])
    );
    assert_eq!(p["scope"]["enum"], json!(["me", "team"]));
    assert_eq!(p["scope"]["default"], "me");
    assert_eq!(p["replaces"]["type"], "array");
    assert_eq!(
        remember["inputSchema"]["required"],
        json!(["subject", "fact", "kind"])
    );
}

#[test]
fn remember_through_mcp_stamps_the_session_and_ignores_undeclared_args() {
    let e = common::Env::new();
    e.daemon(false, &common::computer("mac"), &[]);
    let r = e.ask(
        json!({"id": 1, "op": "register", "session": {"provider": "claude", "conversation": "c1",
        "pid": me().pid, "birth_micros": me().birth_micros, "cwd": "/tmp", "repo": "engine"}}),
    );
    let key = r["key"].as_str().unwrap().to_string();
    let mut m = mcp_on(&e, &me());
    // `when` and `budget_chars` are not in the schema: a model cannot backdate or widen a page.
    let v = m
        .tool(
            "remember",
            json!({"subject": "db", "fact": "postgres 16", "kind": "fact", "when": 1, "budget_chars": 3}),
        )
        .json();
    assert_eq!(v["stored"], true, "{v}");
    assert!(v.get("ok").is_none() && v.get("id").is_none(), "{v}");
    let held = lightbulb::memory::since(&e.store(), &e.identity().key, 0, 10).unwrap();
    let lightbulb::memory::Op::Remember { when, source, .. } = &held[0].op else {
        panic!("{held:?}")
    };
    assert_eq!(*when, None);
    assert_eq!(
        (
            source.harness.as_str(),
            source.repo.as_deref(),
            source.session.as_deref()
        ),
        ("Claude Code", Some("engine"), Some(key.as_str()))
    );
    let page = m
        .tool("recall", json!({"question": "db", "budget_chars": 3}))
        .json();
    assert!(
        page["page"].as_str().unwrap().contains("db: postgres 16"),
        "{page}"
    );
}

/// A question's recall through the tool is the one page: no `block`, no `facts` or `turns`
/// arrays (the daemon's op keeps them for the hook and the benchmark), and a full page stays
/// within 9,000 tokens by the benchmark's count (characters / 4, rounded up).
#[test]
fn a_question_recall_through_mcp_is_one_page() {
    let e = common::Env::new();
    e.daemon(false, &common::computer("mac"), &[]);
    for i in 0..60 {
        let fact = format!(
            "the deploy step {i} runs {}",
            "the vault script again ".repeat(25)
        );
        let r = e.ask(
            json!({"id": 1, "op": "memory.remember", "subject": format!("deploy {i}"),
            "fact": fact, "kind": "fact"}),
        );
        assert_eq!(r["stored"], true, "{r}");
    }
    e.ask(
        json!({"id": 1, "op": "register", "session": {"provider": "claude", "conversation": "c1",
        "pid": me().pid, "birth_micros": me().birth_micros, "cwd": "/tmp", "repo": "engine"}}),
    );
    let mut m = mcp_on(&e, &me());
    let out = m.tool("recall", json!({"question": "deploy vault script"}));
    let v = out.json();
    assert!(v["page"].as_str().unwrap().contains("deploy 0: "), "{v}");
    for k in ["block", "facts", "turns"] {
        assert!(v.get(k).is_none(), "{k} in {v}");
    }
    assert!(v["counts"]["facts"].as_u64().unwrap() > 40, "{v}");
    let tokens = out.text.chars().count().div_ceil(4);
    assert!(tokens <= 9_000, "{tokens} tokens");
    assert!(tokens > 6_000, "a full page: {tokens} tokens");
    // The start view (no question) keeps the daemon's whole answer, `block` included.
    let start = m.tool("recall", json!({"question": ""})).json();
    assert!(
        start.get("block").is_some() && start.get("facts").is_some(),
        "{start}"
    );
}

/// Network workers off (the default): the assignment tools are not listed, and calling one
/// answers what an unknown tool does; turned on, the next list has them.
#[test]
fn the_assignment_tools_are_hidden_until_network_workers_is_on() {
    let net = Net::new();
    net.register("claude", "c1", &me());
    let mut m = net.mcp(&me());
    let names = |m: &mut Mcp| -> Vec<String> {
        let listed = m.rpc("tools/list", json!({}));
        (listed["result"]["tools"].as_array().unwrap().iter())
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    let hidden = ["find_workers", "assign", "cancel_assignment"];
    let off = names(&mut m);
    assert!(off.iter().all(|n| !hidden.contains(&n.as_str())), "{off:?}");
    assert!(off.iter().any(|n| n == "send_message"), "{off:?}");
    let unknown = m.tool("no_such_tool", json!({}));
    for n in hidden {
        let out = m.tool(n, json!({"request_id": "r1", "assignment": "a"}));
        assert!(out.error, "{n}");
        assert_eq!(out.text, unknown.text, "{n}");
    }
    std::fs::write(
        net.dir.path().join("config.toml"),
        "network_workers = true\n",
    )
    .unwrap();
    let on = names(&mut m);
    assert!(hidden.iter().all(|n| on.iter().any(|o| o == n)), "{on:?}");
}

#[test]
fn the_three_assignment_tools_are_listed_and_assign_round_trips() {
    let net = Net::workers();
    let mut codex = Other::new();
    net.register("claude", "c1", &me());
    let t = net.register("codex", "t1", &codex.1);
    let mut m = net.mcp(&me());

    let listed = m.rpc("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    for n in ["find_workers", "assign", "cancel_assignment"] {
        assert!(tools.iter().any(|x| x["name"] == n), "{n} not listed");
    }
    let send = tools.iter().find(|x| x["name"] == "send_message").unwrap();
    assert!(!send["inputSchema"]["properties"]["status"].is_null());

    let out = m.tool(
        "assign",
        json!({"request_id": "as1", "to": t, "brief": "run tests", "done_when": "green"}),
    );
    assert!(!out.error, "{}", out.text);
    assert_eq!(out.json()["state"], "stored");
    stop(&mut codex);
    let r = net.call(json!({"id": 1, "op": "inbox", "key": t}));
    assert_eq!(r["messages"][0]["kind"], "assign", "{r}");

    let r = net.call(json!({"id": 1, "op": "send", "from": t, "reply_to": "as1",
        "request_id": "res1", "text": "green", "kind": "result", "status": "failed",
        "reason": "error"}));
    assert_eq!(r["receipt"]["state"], "stored", "{r}");
    let out = m.tool("check_inbox", json!({"wait_secs": 1}));
    let msgs = out.json()["messages"].clone();
    assert_eq!(msgs.as_array().unwrap().len(), 1, "{msgs}");
    assert_eq!(msgs[0]["kind"], "result");
    assert_eq!(msgs[0]["status"], "failed");
    let out = m.tool("message_receipt", json!({"request_id": "as1"}));
    assert_eq!(out.json()["result"]["status"], "failed", "{}", out.text);

    let out = m.tool(
        "cancel_assignment",
        json!({"assignment": "as1", "request_id": "c1"}),
    );
    assert_eq!(out.json()["state"], "stored", "{}", out.text);
    let r = net.call(json!({"id": 1, "op": "inbox", "key": t}));
    assert_eq!(r["messages"][0]["kind"], "cancel", "{r}");

    let out = m.tool(
        "assign",
        json!({"request_id": "as2", "to": t, "brief": "b", "done_when": "d", "deadline_s": 99999}),
    );
    assert!(out.error);
    assert_eq!(out.json()["error"], "bad_request");
}

#[test]
fn find_workers_lists_always_on_sessions_only() {
    let net = Net::workers();
    let codex = Other::new();
    net.register("claude", "c1", &me());
    let t = net.register("codex", "t1", &codex.1);
    let short = net.call(json!({"id": 1, "op": "status"}))["member_key_short"]
        .as_str()
        .unwrap()
        .to_string();
    net.call(json!({"id": 1, "op": "inbox", "key": format!("{short}/friday"), "wait_secs": 0}));
    let mut m = net.mcp(&me());

    // `directory` does not list a name row, so no worker is online here; the registered
    // coding session T is filtered out all the same.
    let v = m.tool("find_workers", json!({})).json();
    let sessions = v["sessions"].as_array().unwrap();
    assert!(sessions.iter().all(|s| s["always_on"] == true), "{v}");
    assert!(
        sessions.iter().all(|s| s["session_id"] != t.as_str()),
        "{v}"
    );
    assert_eq!(v["total"], 0, "{v}");
}

#[test]
fn find_workers_shows_a_teammates_worker_host() {
    let (b, a) = (common::Env::new(), common::Env::new());
    common::seed_pair(&b, &a);
    // Network workers on at both: B hosts, A's agent lists it.
    a.daemon(false, "network_workers = true\n", &[]);
    let b_config =
        "computer = \"mbp\"\nnetwork_workers = true\nworkers_offer = \"claude\"\nworkers_max = 2\n";
    b.daemon(false, b_config, &[common::peers(&[&a])]);
    common::until(10, "both online", || {
        a.status()["peers"]["online"] == 1 && b.status()["peers"]["online"] == 1
    });
    let key = format!("{}/claude:new", b.short());
    common::until(15, "A sees B's worker host", || common::sees(&a, &key));
    register_on(&a, "claude", "c1", &me(), "/tmp");
    let mut m = mcp_on(&a, &me());
    let v = m.tool("find_workers", json!({})).json();
    let host = v["sessions"][0].clone();
    assert_eq!(host["session_id"], key.as_str(), "{v}");
    assert_eq!(
        (&host["always_on"], &host["free"]),
        (&json!(false), &json!(2)),
        "{v}"
    );
    assert_eq!(host["folder"], "lightbulb-work", "{v}");
    assert_eq!(v["total"], 1, "{v}");
}
