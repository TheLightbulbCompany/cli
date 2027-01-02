//! `hook <agent> <event>` run as the agents run it: the built binary, a fixture on stdin.
//! The caller is pinned with LIGHTBULB_CONNECT_HOOK_CALLER, since the test runner is not
//! an agent. That override is compiled out of release builds, so `cargo test --release`
//! fails the pinned tests here; run them in a debug build.

#[path = "common/name.rs"]
mod name;
use lightbulb::{os, paths};
use name::named;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// The program under test: `$LIGHTBULB_TEST_BIN`, else the one cargo built.
fn bin_exe() -> &'static str {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        std::env::var("LIGHTBULB_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_lightbulb").into())
    })
}

struct Net {
    dir: tempfile::TempDir,
    claude: tempfile::TempDir,
    daemon: Child,
}

impl Net {
    fn new() -> Net {
        Net::with_env(&[])
    }

    /// A daemon with network workers on (assignments are `unsupported` without).
    fn workers() -> Net {
        Net::with(&[], "network_workers = true\n")
    }

    /// A daemon with `env` set too.
    fn with_env(env: &[(&str, &str)]) -> Net {
        Net::with(env, "")
    }

    /// A daemon with `env` set and `config` as its `config.toml`.
    fn with(env: &[(&str, &str)], config: &str) -> Net {
        let dir = tempfile::tempdir().unwrap();
        let claude = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let daemon = Command::new(bin_exe())
            .arg("daemon")
            .envs(env.iter().copied())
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
            if os::ipc::connect_blocking(&net.dir.path().join(paths::SOCKET)).is_ok() {
                return net;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("daemon socket never came up");
    }

    /// `call` from a process reparented to launchd, so no agent is above it (a person's
    /// terminal), for the ops only a person may ask.
    #[cfg(unix)]
    fn person(&self, req: Value) -> Value {
        let out = tempfile::tempdir().unwrap();
        let script = r#"( printf '%s\n' "$REQ" | /usr/bin/perl -MIO::Socket::UNIX -e 'my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die $!; print $s scalar <STDIN>; print scalar <$s>;' "$SOCK" >"$D/out.tmp"; mv "$D/out.tmp" "$D/out" ) &"#;
        let ok = Command::new("/bin/sh")
            .args(["-c", script])
            .env("REQ", req.to_string())
            .env("SOCK", self.dir.path().join(paths::SOCKET))
            .env("D", out.path())
            .status()
            .unwrap();
        assert!(ok.success());
        for _ in 0..300 {
            if let Ok(line) = std::fs::read_to_string(out.path().join("out")) {
                return serde_json::from_str(&line).unwrap();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("no answer from the daemon");
    }

    // ponytail: the Windows suite runs on CI only, where no agent is above it
    #[cfg(windows)]
    fn person(&self, req: Value) -> Value {
        self.call(req)
    }

    fn call(&self, req: Value) -> Value {
        let mut s = os::ipc::connect_blocking(&self.dir.path().join(paths::SOCKET)).unwrap();
        s.write_all(format!("{req}\n").as_bytes()).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn key(&self, provider: &str, conversation: &str) -> String {
        let short = self.call(json!({"id": 1, "op": "status"}))["member_key_short"]
            .as_str()
            .unwrap()
            .to_string();
        format!("{short}/{provider}:{conversation}")
    }

    fn send(&self, to: &str, text: &str, rid: &str) {
        let r = self.call(
            json!({"id": 1, "op": "send", "from": self.key("codex", "a"), "to": to,
            "text": text, "request_id": rid}),
        );
        assert_eq!(r["receipt"]["state"], "stored", "{r}");
    }

    fn receipt(&self, rid: &str) -> Value {
        self.call(
            json!({"id": 1, "op": "receipt", "from": self.key("codex", "a"), "request_id": rid}),
        )["receipt"]["state"]
            .clone()
    }

    fn session(&self, key: &str) -> Option<Value> {
        self.call(json!({"id": 1, "op": "sessions"}))["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == key)
            .cloned()
    }

    /// Runs the hook with `tests/fixtures/hooks/<fixture>.json` on stdin, called as the
    /// agent; returns stdout.
    fn hook(&self, agent: &str, event: &str, fixture: &str) -> String {
        let me = os::process(std::process::id()).unwrap();
        self.hook_as(agent, event, fixture, Some(&me))
    }

    /// `pin: None` leaves the real caller (this test runner, which is no agent).
    fn hook_as(
        &self,
        agent: &str,
        event: &str,
        fixture: &str,
        pin: Option<&os::Process>,
    ) -> String {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/hooks")
            .join(format!("{fixture}.json"));
        let out = self.hook_raw(agent, event, &std::fs::read(path).unwrap(), pin);
        // Nothing on stderr but, on a loaded machine, capture's one "not waiting" line.
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr
                .lines()
                .all(|l| l.contains(": capture took over 10 ms; not waiting for it")),
            "{stderr}"
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// The hook with `stdin` as its payload; it must exit 0, whatever it was given.
    fn hook_raw(
        &self,
        agent: &str,
        event: &str,
        stdin: &[u8],
        pin: Option<&os::Process>,
    ) -> std::process::Output {
        self.hook_from(None, agent, event, stdin, pin)
    }

    /// `hook_raw`, run as Claude Code runs it with `entrypoint` as its `CLAUDE_CODE_ENTRYPOINT`.
    fn hook_from(
        &self,
        entrypoint: Option<&str>,
        agent: &str,
        event: &str,
        stdin: &[u8],
        pin: Option<&os::Process>,
    ) -> std::process::Output {
        let mut cmd = Command::new(bin_exe());
        cmd.env_remove("CLAUDE_CODE_ENTRYPOINT");
        if let Some(e) = entrypoint {
            cmd.env("CLAUDE_CODE_ENTRYPOINT", e);
        }
        if let Some(p) = pin {
            cmd.env(
                "LIGHTBULB_CONNECT_HOOK_CALLER",
                format!("{}:{}", p.pid, p.birth_micros),
            );
        }
        let mut child = cmd
            .args(["hook", agent, event])
            .env(paths::HOME_ENV, self.dir.path())
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", self.claude.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "a hook must always exit 0");
        out
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        let sent = os::ipc::connect_blocking(&self.dir.path().join(paths::SOCKET))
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

fn frame_of(text: &str) -> String {
    named(&format!("[Lightbulb teammate contribution from Your Codex {{\"requestId\":\"{text}\"}}]\nReply with send_message(reply_to=\"{text}\") to answer this message.\n\nbody {text}"))
}

const CLAUDE_CONV: &str = "00000000-0000-4000-8000-0000000000c1";

fn row(net: &Net, provider: &str, conv: &str) -> Value {
    net.session(&net.key(provider, conv)).unwrap()
}

#[test]
fn a_permission_request_marks_the_session_waiting_and_prints_nothing() {
    let net = Net::new();
    net.hook("claude", "session-start", "claude-session-start");
    let out = net.hook("claude", "permission-request", "claude-permission-request");
    assert_eq!(out.trim(), "");
    let s = row(&net, "claude", CLAUDE_CONV);
    assert_eq!(s["status"], "waiting");
    assert_eq!(s["waiting_for"], "permission prompt");
    net.hook("claude", "post-tool-use", "claude-post-tool-use");
    assert_eq!(row(&net, "claude", CLAUDE_CONV)["status"], "live");
}

#[test]
fn notifications_set_waiting_or_idle_by_type() {
    let net = Net::new();
    net.hook("claude", "session-start", "claude-session-start");
    let n = |fixture| net.hook("claude", "notification", fixture);
    assert_eq!(n("claude-notification-permission").trim(), "");
    let s = row(&net, "claude", CLAUDE_CONV);
    assert_eq!(s["status"], "waiting");
    assert_eq!(s["waiting_for"], "permission prompt");
    n("claude-notification-idle");
    assert_eq!(row(&net, "claude", CLAUDE_CONV)["status"], "idle");
    // Back to waiting, then a type that says nothing about waiting leaves the row alone.
    n("claude-notification-permission");
    assert_eq!(n("claude-notification-auth").trim(), "");
    assert_eq!(row(&net, "claude", CLAUDE_CONV)["status"], "waiting");
}

#[test]
fn a_codex_permission_request_marks_the_thread_waiting() {
    let net = Net::new();
    net.hook("codex", "session-start", "codex-session-start");
    let out = net.hook("codex", "permission-request", "codex-permission-request");
    assert_eq!(out.trim(), "");
    let s = row(&net, "codex", "0199aaaa-0000-7000-8000-0000000000d1");
    assert_eq!(s["status"], "waiting");
    assert_eq!(s["waiting_for"], "permission prompt");
}

#[test]
fn stop_hook_hands_waiting_mail_to_grok_as_block_decision() {
    let net = Net::new();
    assert_eq!(net.hook("grok", "session-start", "grok-session-start"), "");
    let key = net.key("grok", "019a0000-0000-7000-8000-0000000000f1");
    assert!(net.session(&key).is_some());
    net.send(&key, "body r1", "r1");

    // A stop that is not the end of a turn is ignored and leaves the mail.
    assert_eq!(net.hook("grok", "stop", "grok-stop-shutdown"), "");
    assert_eq!(net.receipt("r1"), "stored");

    let out: Value = serde_json::from_str(&net.hook("grok", "stop", "grok-stop")).unwrap();
    assert_eq!(out, json!({"decision": "block", "reason": frame_of("r1")}));
    assert_eq!(net.receipt("r1"), "delivered");
    assert_eq!(net.session(&key).unwrap()["status"], "idle");
}

/// OpenCode's hook offers mail without taking it; only the plugin's `ack`, sent once the
/// mail is in the session, delivers it. Unacked mail is offered again; an ack moves only the
/// acking session's own mail.
#[test]
fn opencode_peek_then_ack() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let conv = "ses_0a1b2c3d4e5fOpEnCoDe0001";
    // session-start registers and offers no mail.
    assert_eq!(
        net.hook("opencode", "session-start", "opencode-session-start"),
        ""
    );
    let key = net.key("opencode", conv);
    assert!(net.session(&key).is_some());
    net.send(&key, "body r1", "r1");
    assert_eq!(
        net.hook("opencode", "session-start", "opencode-session-start"),
        ""
    );

    // Offered, and still waiting.
    let peek = || -> Value {
        serde_json::from_str(&net.hook("opencode", "post-tool-use", "opencode-post-tool-use"))
            .unwrap()
    };
    let out = peek();
    assert_eq!(out["text"], frame_of("r1"));
    let ids = out["ids"].clone();
    assert_eq!(ids.as_array().map(Vec::len), Some(1), "{out}");
    assert_eq!(net.receipt("r1"), "stored");
    assert_eq!(net.session(&key).unwrap()["status"], "live");
    // Not acked (the push failed or the plugin died): offered again, the same.
    assert_eq!(peek(), out);
    assert_eq!(net.receipt("r1"), "stored");

    let ack = |conv: &str, pin: &os::Process| {
        let p = json!({"session_id": conv, "cwd": "/tmp/proj", "ids": ids}).to_string();
        let out = net.hook_raw("opencode", "ack", p.as_bytes(), Some(pin));
        assert!(out.stdout.is_empty());
    };
    // Another session acking this one's ids moves nothing.
    let other = "ses_0a1b2c3d4e5fOpEnCoDe0009";
    let p = json!({"session_id": other, "cwd": "/tmp/proj"}).to_string();
    net.hook_raw("opencode", "session-start", p.as_bytes(), Some(&me));
    assert!(net.session(&net.key("opencode", other)).is_some());
    ack(other, &me);
    assert_eq!(net.receipt("r1"), "stored");
    // Nor does an ack for this session from a process that is not its own.
    let stranger = os::Process {
        pid: 1,
        birth_micros: 1,
        executable: PathBuf::new(),
    };
    ack(conv, &stranger);
    assert_eq!(net.receipt("r1"), "stored");

    // Its own ack delivers it, and it is not offered again.
    ack(conv, &me);
    assert_eq!(net.receipt("r1"), "delivered");
    assert_eq!(
        net.hook("opencode", "post-tool-use", "opencode-post-tool-use"),
        ""
    );
    // Acking twice is harmless.
    ack(conv, &me);

    net.send(&key, "body r2", "r2");
    let out: Value = serde_json::from_str(&net.hook("opencode", "stop", "opencode-stop")).unwrap();
    assert_eq!(out["text"], frame_of("r2"));
    assert_eq!(net.session(&key).unwrap()["status"], "idle");

    assert_eq!(
        net.hook("opencode", "session-end", "opencode-session-end"),
        ""
    );
    assert!(net.session(&key).is_none());
}

/// The OpenCode plugin asks for no mail when it could not hand it over with the session's
/// own agent: the hook still registers the session and the mail waits.
#[test]
fn an_opencode_hook_that_asks_for_no_mail_leaves_it_waiting() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let conv = "ses_0a1b2c3d4e5fOpEnCoDe0002";
    let payload =
        |mail: bool| json!({"session_id": conv, "cwd": "/tmp/proj", "mail": mail}).to_string();
    let out = net.hook_raw(
        "opencode",
        "post-tool-use",
        payload(false).as_bytes(),
        Some(&me),
    );
    assert!(out.stdout.is_empty());
    let key = net.key("opencode", conv);
    assert!(net.session(&key).is_some());
    net.send(&key, "body r1", "r1");
    for arg in ["post-tool-use", "stop"] {
        let out = net.hook_raw("opencode", arg, payload(false).as_bytes(), Some(&me));
        assert!(out.stdout.is_empty(), "{arg}");
    }
    assert_eq!(net.receipt("r1"), "stored");
    let out = net.hook_raw("opencode", "stop", payload(true).as_bytes(), Some(&me));
    let out: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out["text"], frame_of("r1"));
    assert_eq!(net.receipt("r1"), "stored");
}

/// An agent that changes its hook format: whatever arrives on stdin that no agent's shape
/// names a conversation in (not JSON, another type, renamed fields, an event name we do not
/// know), the hook, run as that very agent, exits 0, prints nothing for the agent, registers
/// and ends no session, and leaves the waiting message waiting.
#[test]
fn an_unknown_hook_payload_exits_0_and_changes_nothing() {
    let net = Net::new();
    net.hook("claude", "session-start", "claude-session-start");
    let conv = "00000000-0000-4000-8000-0000000000c1";
    let key = net.key("claude", conv);
    net.send(&key, "body r1", "r1");
    let me = os::process(std::process::id()).unwrap();
    let unknown_event = json!({"hook_event_name": "SomethingNew", "session_id": conv});
    let renamed = json!({"sessionUuid": conv, "event": "Stop", "schema": 2});
    let wrong_types =
        json!({"session_id": 5, "conversation_id": [conv], "sessionId": {"id": conv}});
    let payloads = [
        String::new(),
        "not json".into(),
        "null".into(),
        "[1,2]".into(),
        "{}".into(),
        renamed.to_string(),
        wrong_types.to_string(),
    ];
    for agent in ["claude", "codex", "cursor", "grok", "opencode"] {
        // Cursor also reads `session_id`: an unknown event name is only unknown to the two
        // agents that name the event in the payload.
        let extra = ["claude", "codex"]
            .contains(&agent)
            .then(|| unknown_event.to_string());
        for event in lightbulb::hook::EVENTS {
            for stdin in payloads.iter().chain(extra.as_ref()) {
                let out = net.hook_raw(agent, event.arg(), stdin.as_bytes(), Some(&me));
                assert!(out.stdout.is_empty(), "{agent} {} {stdin}", event.arg());
            }
        }
    }
    let sessions = net.call(json!({"id": 1, "op": "sessions"}))["sessions"].clone();
    assert_eq!(sessions.as_array().map(Vec::len), Some(1), "{sessions}");
    assert!(net.session(&key).is_some());
    assert_eq!(net.receipt("r1"), "stored");
}

#[test]
fn the_receipt_walks_stored_delivered_read_through_the_hooks() {
    let net = Net::new();
    net.hook("grok", "session-start", "grok-session-start");
    let key = net.key("grok", "019a0000-0000-7000-8000-0000000000f1");
    net.send(&key, "body r1", "r1");
    assert_eq!(net.receipt("r1"), "stored");
    assert_ne!(net.hook("grok", "stop", "grok-stop"), "");
    assert_eq!(net.receipt("r1"), "delivered");
    // The agent's next hook event, a later second: it has had the message in front of it.
    std::thread::sleep(Duration::from_millis(1100));
    net.hook("grok", "post-tool-use", "grok-post-tool-use");
    assert_eq!(net.receipt("r1"), "read");
}

#[test]
fn session_end_removes_the_record_and_keeps_its_mail() {
    let net = Net::new();
    net.hook("grok", "session-start", "grok-session-start");
    let key = net.key("grok", "019a0000-0000-7000-8000-0000000000f1");
    assert!(net.session(&key).is_some());
    net.send(&key, "body r1", "r1");

    assert_eq!(net.hook("grok", "session-end", "grok-session-end"), "");
    assert!(net.session(&key).is_none());
    assert_eq!(net.receipt("r1"), "stored", "mail waits out the hold");
    // A resume registers the same conversation again and its next stop gets the mail.
    assert_eq!(net.hook("grok", "session-start", "grok-session-start"), "");
    let out: Value = serde_json::from_str(&net.hook("grok", "stop", "grok-stop")).unwrap();
    assert_eq!(out, json!({"decision": "block", "reason": frame_of("r1")}));
    assert_eq!(net.receipt("r1"), "delivered");
}

fn register(net: &Net, conversation: &str, pid: u32, birth: u64) -> String {
    net.call(
        json!({"id": 1, "op": "register", "session": {"provider": "claude",
        "conversation": conversation, "pid": pid, "birth_micros": birth, "cwd": "/"}}),
    )["key"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn a_session_end_after_the_agent_exited_still_ends_the_session() {
    let net = Net::new();
    let key = register(&net, "00000000-0000-4000-8000-0000000000c1", 999_999, 1);
    // The caller check fails (no agent above the hook), yet the recorded process is gone.
    assert_eq!(
        net.hook_as("claude", "session-end", "claude-session-end", None),
        ""
    );
    let r = net.call(json!({"id": 1, "op": "end", "key": key}));
    assert_eq!(r["error"], "not_found", "the row was already ended");
}

/// `/clear` ends the old conversation while its process lives on: it moved on, nothing more.
#[test]
fn a_session_end_after_clear_ends_the_row_as_moved_on() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let c = "00000000-0000-4000-8000-0000000000c1";
    register(&net, c, me.pid, me.birth_micros);
    net.hook("claude", "session-end", "claude-session-end-clear");
    let r = net.call(json!({"id": 1, "op": "sessions"}));
    assert_eq!(r["ended"][0]["conversation"], c, "{r}");
    assert_eq!(r["ended"][0]["reason"], "moved-on");
}

/// A hook sends no title, repo or branch on most events: the row keeps them, across an end too.
#[test]
fn a_register_without_a_title_keeps_the_stored_one_and_a_revived_row_its_repo() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let c = "00000000-0000-4000-8000-0000000000c1";
    let reg = |extra: Value| {
        let mut session = json!({"provider": "claude", "conversation": c, "pid": me.pid,
            "birth_micros": me.birth_micros, "cwd": "/"});
        session
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = net.call(json!({"id": 1, "op": "register", "session": session}));
        assert_eq!(r["ok"], true, "{r}");
        r["key"].as_str().unwrap().to_string()
    };
    let key = reg(json!({"title": "named", "repo": "o/r", "branch": "main"}));
    reg(json!({}));
    let s = net.session(&key).unwrap();
    assert_eq!(s["title"], "named");
    assert_eq!(
        net.call(json!({"id": 1, "op": "end", "key": key}))["ok"],
        true
    );
    reg(json!({}));
    let s = net.session(&key).unwrap();
    assert_eq!(
        (
            s["title"].as_str(),
            s["repo"].as_str(),
            s["branch"].as_str()
        ),
        (Some("named"), Some("o/r"), Some("main"))
    );
}

#[test]
fn a_session_end_on_exit_ends_the_row_as_session_end() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let c = "00000000-0000-4000-8000-0000000000c1";
    // Its row's cwd is `/`: Claude's project dir for it is `-`.
    let projects = net.claude.path().join(".claude/projects/-");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(
        projects.join(format!("{c}.jsonl")),
        "{\"type\":\"ai-title\",\"aiTitle\":\"Fix the list\"}\n",
    )
    .unwrap();
    register(&net, c, me.pid, me.birth_micros);
    net.hook("claude", "session-end", "claude-session-end");
    let r = net.call(json!({"id": 1, "op": "sessions"}));
    assert_eq!(r["ended"][0]["reason"], "session-end", "{r}");
    assert_eq!(r["ended"][0]["title"], "Fix the list", "{r}");
}

#[test]
fn a_hand_run_session_end_cannot_end_a_live_session() {
    let net = Net::new();
    let mut other = Other::new();
    let key = register(
        &net,
        "00000000-0000-4000-8000-0000000000c1",
        other.1.pid,
        other.1.birth_micros,
    );
    assert_eq!(
        net.hook_as("claude", "session-end", "claude-session-end", None),
        ""
    );
    assert!(net.session(&key).is_some());
    // Once its process is gone, the same hook ends it.
    other.0.kill().unwrap();
    other.0.wait().unwrap();
    net.hook_as("claude", "session-end", "claude-session-end", None);
    assert!(net.session(&key).is_none());
}

#[test]
fn claude_post_tool_use_prints_additional_context_with_the_frame() {
    let net = Net::new();
    assert_eq!(
        net.hook("claude", "session-start", "claude-session-start"),
        ""
    );
    let key = net.key("claude", "00000000-0000-4000-8000-0000000000c1");
    net.send(&key, "body r1", "r1");
    let out: Value =
        serde_json::from_str(&net.hook("claude", "post-tool-use", "claude-post-tool-use")).unwrap();
    assert_eq!(
        out,
        json!({"hookSpecificOutput": {"hookEventName": "PostToolUse",
            "additionalContext": frame_of("r1")}})
    );
    assert_eq!(net.session(&key).unwrap()["status"], "live");
    // Drained: the next tool event prints nothing.
    assert_eq!(
        net.hook("claude", "post-tool-use", "claude-post-tool-use"),
        ""
    );
}

#[test]
fn cursor_stop_prints_followup_message() {
    let net = Net::new();
    assert_eq!(
        net.hook("cursor", "session-start", "cursor-session-start"),
        ""
    );
    let key = net.key("cursor", "5c1e0000-0000-4000-8000-0000000000e1");
    net.send(&key, "body r1", "r1");
    net.send(&key, "body r2", "r2");
    let out: Value = serde_json::from_str(&net.hook("cursor", "stop", "cursor-stop")).unwrap();
    assert_eq!(
        out,
        json!({"followup_message": format!("{}\n\n{}", frame_of("r1"), frame_of("r2"))})
    );
}

#[test]
fn register_refuses_a_bad_conversation_id() {
    let net = Net::new();
    let reg = |provider: &str, conversation: &str, status: &str| {
        net.call(
            json!({"id": 1, "op": "register", "session": {"provider": provider,
            "conversation": conversation, "pid": 1, "birth_micros": 1, "cwd": "/",
            "status": status}}),
        )
    };
    assert_eq!(reg("grok", "a b", "idle")["error"], "bad_request");
    assert_eq!(reg("grok", "", "idle")["error"], "bad_request");
    assert_eq!(
        reg("grok", &"a".repeat(129), "idle")["error"],
        "bad_request"
    );
    assert_eq!(reg("vim", "ok", "idle")["error"], "bad_request");
    assert_eq!(reg("grok", "ok", "asleep")["error"], "bad_request");
    assert_eq!(reg("grok", "o.k_-1", "busy")["ok"], true);
}

/// Another live process for a session to belong to; killed on drop.
struct Other(Child, os::Process);

/// A process that only waits: `exe`, a copy of our program, for the input that never comes.
fn waiting(exe: &std::path::Path) -> Child {
    Command::new(exe)
        .args(["hook", "none", "stop"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap()
}

impl Other {
    fn new() -> Other {
        let child = waiting(bin_exe().as_ref());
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

const C1: &str = "00000000-0000-4000-8000-0000000000c1";

#[test]
fn session_end_pinned_to_another_live_process_does_not_end_the_row() {
    let net = Net::new();
    let other = Other::new();
    let key = register(&net, C1, other.1.pid, other.1.birth_micros);
    // A hook from this test's own (live, different) process.
    assert_eq!(net.hook("claude", "session-end", "claude-session-end"), "");
    assert!(net.session(&key).is_some());
    // The same hook for a row this process owns ends it.
    let mine = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let key = register(&mine, C1, me.pid, me.birth_micros);
    assert_eq!(mine.hook("claude", "session-end", "claude-session-end"), "");
    assert!(mine.session(&key).is_none());
}

#[test]
fn register_cannot_overwrite_a_key_owned_by_another_live_process() {
    let net = Net::new();
    let other = Other::new();
    let key = register(&net, C1, other.1.pid, other.1.birth_micros);
    let me = os::process(std::process::id()).unwrap();
    // Under its own pid.
    let r = net.call(
        json!({"id": 1, "op": "register", "session": {"provider": "claude",
        "conversation": C1, "pid": me.pid, "birth_micros": me.birth_micros, "cwd": "/"},
        "caller": {"pid": me.pid, "birth_micros": me.birth_micros}}),
    );
    assert_eq!(
        (r["error"].clone(), r["reason"].clone()),
        (json!("bad_request"), json!("owned_by_live_process"))
    );
    // Forging the owner as `caller` is no better: the peer's own process chain decides.
    let r = net.call(
        json!({"id": 1, "op": "register", "session": {"provider": "claude",
        "conversation": C1, "pid": me.pid, "birth_micros": me.birth_micros, "cwd": "/"},
        "caller": {"pid": other.1.pid, "birth_micros": other.1.birth_micros}}),
    );
    assert_eq!(
        (r["error"].clone(), r["reason"].clone()),
        (json!("bad_request"), json!("not_owner")),
        "{r}"
    );
    assert_eq!(net.session(&key).unwrap()["pid"], other.1.pid);
}

/// A hook whose process chain includes the owner may re-register: this process is above it.
#[test]
fn the_owners_own_hook_may_re_register() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let key = register(&net, C1, me.pid, me.birth_micros);
    net.hook("claude", "user-prompt-submit", "claude-user-prompt-submit");
    assert_eq!(net.session(&key).unwrap()["status"], "live");
    assert_eq!(net.session(&key).unwrap()["pid"], me.pid);
    let r = net.call(
        json!({"id": 1, "op": "register", "session": {"provider": "claude",
        "conversation": C1, "pid": me.pid, "birth_micros": me.birth_micros, "cwd": "/"},
        "caller": {"pid": me.pid, "birth_micros": me.birth_micros}}),
    );
    assert_eq!(r["ok"], true, "{r}");
}

#[test]
fn inbox_from_another_process_is_refused() {
    let net = Net::new();
    let other = Other::new();
    let key = register(
        &net,
        "019a0000-0000-7000-8000-0000000000f1",
        other.1.pid,
        other.1.birth_micros,
    );
    net.send(&key, "body r1", "r1");
    let me = os::process(std::process::id()).unwrap();
    for req in [
        json!({"id": 1, "op": "inbox", "key": key}),
        json!({"id": 1, "op": "inbox", "key": key,
            "caller": {"pid": me.pid, "birth_micros": me.birth_micros}}),
        // A forged owner is no owner: the peer's own process chain decides.
        json!({"id": 1, "op": "inbox", "key": key,
            "caller": {"pid": other.1.pid, "birth_micros": other.1.birth_micros}}),
    ] {
        let r = net.call(req);
        assert_eq!(
            (r["error"].clone(), r["reason"].clone()),
            (json!("bad_request"), json!("not_owner"))
        );
    }
}

#[test]
fn a_discovered_claude_session_drains_its_own_inbox() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let dir = net.claude.path().join(".claude/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{}.json", me.pid)),
        json!({"pid": me.pid, "sessionId": "found-only", "cwd": "/tmp",
            "startedAt": lightbulb::os::started_ms(me.pid).unwrap()})
        .to_string(),
    )
    .unwrap();
    let key = net.key("claude", "found-only");
    net.send(&key, "hello", "r1");

    // Never registered: the owner is the discovered session's process.
    let r = net.call(json!({"id": 1, "op": "inbox", "key": key,
        "caller": {"pid": me.pid, "birth_micros": me.birth_micros}}));
    assert_eq!(r["messages"][0]["text"], "hello", "{r}");
    assert_eq!(net.receipt("r1"), "delivered");
    // Someone else is still refused.
    let r = net.call(json!({"id": 1, "op": "inbox", "key": key,
        "caller": {"pid": me.pid, "birth_micros": 1}}));
    assert_eq!(r["reason"], "not_owner", "{r}");
}

/// Runs `hook claude session-start` pinned to `caller`; returns its stderr.
fn claude_start_as(net: &Net, caller: &os::Process) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/hooks/claude-session-start.json");
    let out = Command::new(bin_exe())
        .args(["hook", "claude", "session-start"])
        .env(
            "LIGHTBULB_CONNECT_HOOK_CALLER",
            format!("{}:{}", caller.pid, caller.birth_micros),
        )
        .env(paths::HOME_ENV, net.dir.path())
        .env("LIGHTBULB_CONNECT_CLAUDE_HOME", net.claude.path())
        .stdin(std::fs::File::open(path).unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "a hook must always exit 0");
    assert!(out.stdout.is_empty());
    String::from_utf8(out.stderr).unwrap()
}

/// `waiting`, as a copy of our program at `exe`.
fn waiting_copy(exe: &std::path::Path) -> Child {
    // Copied by a child `cp`, not by this process: on Linux a parallel test's fork inherits any
    // write fd we hold until it execs, and exec of a file open for writing fails (ETXTBSY).
    #[cfg(unix)]
    assert!(Command::new("/bin/cp")
        .arg(bin_exe())
        .arg(exe)
        .status()
        .unwrap()
        .success());
    #[cfg(windows)]
    std::fs::copy(bin_exe(), exe).unwrap();
    waiting(exe)
}

#[test]
fn a_claude_hook_fired_by_cursor_registers_nothing() {
    let net = Net::new();
    let key = net.key("claude", C1);
    // A process at Cursor's app path ran the Claude hook: nothing.
    let app = tempfile::tempdir().unwrap();
    let exe = app.path().join(if cfg!(windows) {
        "cursor/Cursor.exe"
    } else {
        "Cursor.app/Contents/MacOS/Cursor"
    });
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    let mut cursor = waiting_copy(&exe);
    let p = os::process(cursor.id()).unwrap();
    let err = claude_start_as(&net, &p);
    assert!(err.contains("fired by Cursor"), "{err}");
    assert!(net.session(&key).is_none());
    let _ = cursor.kill();
    let _ = cursor.wait();
    // The same hook from a plain process (this one, above the hook) registers the Claude session.
    let other = os::process(std::process::id()).unwrap();
    // Nothing on stderr but, on a loaded machine, capture's one "not waiting" line.
    let err = claude_start_as(&net, &other);
    assert!(
        err.lines()
            .all(|l| l.contains(": capture took over 10 ms; not waiting for it")),
        "{err}"
    );
    assert!(net.session(&key).is_some());
}

/// A folder whose origin is `<name>.git`, so a session started in it has that repo.
fn repo_dir(name: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join(".git")).unwrap();
    std::fs::write(d.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        d.path().join(".git/config"),
        format!("[remote \"origin\"]\n\turl = git@github.com:Org/{name}.git\n"),
    )
    .unwrap();
    d
}

/// Runs the Claude hook for `conversation` in `cwd`; returns stdout.
fn claude_hook(
    net: &Net,
    event: &str,
    name: &str,
    conversation: &str,
    cwd: &std::path::Path,
) -> String {
    let me = os::process(std::process::id()).unwrap();
    let payload = json!({"session_id": conversation, "cwd": cwd, "hook_event_name": name});
    let out = net.hook_raw("claude", event, payload.to_string().as_bytes(), Some(&me));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .lines()
            .all(|l| l.contains(": capture took over 10 ms; not waiting for it")),
        "{stderr}"
    );
    String::from_utf8(out.stdout).unwrap()
}

fn context(out: &str) -> String {
    let v: Value = serde_json::from_str(out).unwrap();
    v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

fn remember_in(net: &Net, session: &str, subject: &str, fact: &str, scope: &str) {
    let r = net.call(
        json!({"id": 1, "op": "memory.remember", "subject": subject, "fact": fact,
        "kind": "decision", "scope": scope, "session": session}),
    );
    assert_eq!(r["stored"], true, "{r}");
}

const A: &str = "00000000-0000-4000-8000-0000000000a1";
const B: &str = "00000000-0000-4000-8000-0000000000b2";
const INSTRUCTION: &str = "Call `recall` when a task needs something a teammate may know; call `remember` when you finish a task or are told to remember. Personal unless the person says to share.";

#[test]
fn session_start_includes_memory_block_for_repo() {
    let net = Net::new();
    let (cli, other) = (repo_dir("cli"), repo_dir("other"));
    assert_eq!(
        claude_hook(&net, "session-start", "SessionStart", A, cli.path()),
        ""
    );
    let a = net.key("claude", A);
    remember_in(&net, &a, "db", "postgres 16", "me");
    remember_in(&net, &a, "ci", "github actions", "team");
    let text = context(&claude_hook(
        &net,
        "session-start",
        "SessionStart",
        B,
        cli.path(),
    ));
    let (page, tail) = text.split_once("Memory (team and yours):\n").unwrap();
    assert_eq!(page, "");
    assert!(tail.ends_with(&format!("\n{INSTRUCTION}")), "{tail}");
    assert!(tail.find("ci: github actions").unwrap() < tail.find("db: postgres 16").unwrap());
    // The block is kept for `memory last`, and another repo gets none.
    let last = net.dir.path().join("state.db");
    let conn = rusqlite::Connection::open(last).unwrap();
    let block: String = conn
        .query_row(
            "SELECT block FROM memory_last WHERE session = ?1",
            [net.key("claude", B)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        block,
        text.split_once("Memory (team and yours):")
            .map(|(_, t)| format!("Memory (team and yours):{t}"))
            .unwrap()
    );
    assert_eq!(
        claude_hook(
            &net,
            "session-start",
            "SessionStart",
            "other-1",
            other.path()
        ),
        ""
    );
}

#[test]
fn test_session_block_caps_at_1600_chars() {
    let net = Net::new();
    let cli = repo_dir("cli");
    claude_hook(&net, "session-start", "SessionStart", A, cli.path());
    let a = net.key("claude", A);
    for i in 0..60 {
        remember_in(&net, &a, &format!("topic {i:02}"), &"x".repeat(100), "team");
    }
    let text = context(&claude_hook(
        &net,
        "session-start",
        "SessionStart",
        B,
        cli.path(),
    ));
    let tail = text.split_once("Memory (team and yours):\n").unwrap().1;
    let page = tail.strip_suffix(&format!("\n{INSTRUCTION}")).unwrap();
    assert!(page.chars().count() <= 1600, "{}", page.chars().count());
    assert!(page.chars().count() > 1400);
    assert!(
        page.lines()
            .all(|l| l.starts_with("Current:") || l.starts_with("topic ")),
        "{page}"
    );
    assert!(
        page.lines().last().unwrap().ends_with(')'),
        "cut on a line boundary"
    );
}

#[test]
fn user_prompt_submit_never_includes_memory() {
    let net = Net::new();
    let cli = repo_dir("cli");
    claude_hook(&net, "session-start", "SessionStart", A, cli.path());
    remember_in(&net, &net.key("claude", A), "db", "postgres 16", "team");
    for (event, name) in [
        ("user-prompt-submit", "UserPromptSubmit"),
        ("post-tool-use", "PostToolUse"),
    ] {
        assert_eq!(claude_hook(&net, event, name, A, cli.path()), "");
    }
}

#[test]
fn a_failing_memory_recall_still_hands_over_the_mail() {
    let net = Net::new();
    let cli = repo_dir("cli");
    claude_hook(&net, "session-start", "SessionStart", A, cli.path());
    remember_in(&net, &net.key("claude", A), "db", "postgres 16", "team");
    // Break the memory store under the running daemon: recall answers an error.
    rusqlite::Connection::open(net.dir.path().join("state.db"))
        .unwrap()
        .execute_batch("DROP TRIGGER memory_ad; DROP TRIGGER memory_ai; DROP TABLE memory_entries;")
        .unwrap();
    assert_eq!(
        net.call(json!({"id": 1, "op": "memory.recall", "question": ""}))["ok"],
        false
    );
    net.send(&net.key("claude", B), "body r1", "r1");
    // claude_hook asserts stderr is empty.
    let text = context(&claude_hook(
        &net,
        "session-start",
        "SessionStart",
        B,
        cli.path(),
    ));
    assert_eq!(text, frame_of("r1"));
}

/// The prompt comes from UserPromptSubmit; the reply from Stop: the last assistant message of
/// a Claude Code transcript, and what a Codex Stop payload carries.
#[test]
fn a_prompt_and_a_reply_are_recorded_as_turns() {
    let net = Net::new();
    let cwd = tempfile::tempdir().unwrap();
    let me = os::process(std::process::id()).unwrap();
    let transcript = format!(
        "{}/tests/fixtures/hooks/claude-transcript.jsonl",
        env!("CARGO_MANIFEST_DIR")
    );
    let codex = "0199aaaa-0000-7000-8000-0000000000d1";
    let steps = [
        (
            "claude",
            "session-start",
            A,
            json!({"hook_event_name": "SessionStart"}),
        ),
        (
            "claude",
            "user-prompt-submit",
            A,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "list the files"}),
        ),
        (
            "claude",
            "stop",
            A,
            json!({"hook_event_name": "Stop", "transcript_path": transcript}),
        ),
        (
            "codex",
            "session-start",
            codex,
            json!({"hook_event_name": "SessionStart"}),
        ),
        (
            "codex",
            "user-prompt-submit",
            codex,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix the build"}),
        ),
        (
            "codex",
            "stop",
            codex,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Fixed it."}),
        ),
    ];
    for (agent, event, conv, mut payload) in steps {
        payload["session_id"] = json!(conv);
        payload["cwd"] = json!(cwd.path());
        net.hook_raw(agent, event, payload.to_string().as_bytes(), Some(&me));
        // In order: the daemon writes each turn before the next hook runs.
        std::thread::sleep(Duration::from_millis(50));
    }
    let turns = |id: &str| -> Vec<(String, String)> {
        let db = lightbulb::store::Store::open(&net.dir.path().join("state.db")).unwrap();
        lightbulb::capture::turns(&db, id)
            .unwrap()
            .into_iter()
            .map(|t| (t.role, t.text))
            .collect()
    };
    let pair = |r: &str, t: &str| (r.to_string(), t.to_string());
    let want = [
        (
            format!("claude:{A}"),
            vec![pair("user", "list the files"), pair("assistant", "Done.")],
        ),
        (
            format!("codex:{codex}"),
            vec![
                pair("user", "fix the build"),
                pair("assistant", "Fixed it."),
            ],
        ),
    ];
    for (id, turns_want) in want {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while turns(&id).len() < 2 {
            assert!(std::time::Instant::now() < end, "{id}: {:?}", turns(&id));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(turns(&id), turns_want, "{id}");
    }
}

/// A folder whose origin is `url`.
fn repo_at(url: &str) -> tempfile::TempDir {
    let d = repo_dir("x");
    std::fs::write(
        d.path().join(".git/config"),
        format!("[remote \"origin\"]\n\turl = {url}\n"),
    )
    .unwrap();
    d
}

#[test]
fn a_session_in_a_subfolder_gets_the_repo_block() {
    let net = Net::new();
    let cli = repo_dir("cli");
    let deep = cli.path().join("src/net");
    std::fs::create_dir_all(&deep).unwrap();
    claude_hook(&net, "session-start", "SessionStart", A, cli.path());
    remember_in(&net, &net.key("claude", A), "ci", "github actions", "team");
    let text = context(&claude_hook(
        &net,
        "session-start",
        "SessionStart",
        B,
        &deep,
    ));
    assert!(text.contains("ci: github actions"), "{text}");
    let repo = |c| net.session(&net.key("claude", c)).unwrap()["repo"].clone();
    assert_eq!(repo(B), repo(A));
}

#[test]
fn the_repo_key_carries_the_owner() {
    let net = Net::new();
    let ours = repo_at("git@github.com:acme/api.git");
    let theirs = repo_at("https://github.com/other/api");
    let ours_https = repo_at("https://github.com/acme/api.git");
    claude_hook(&net, "session-start", "SessionStart", A, ours.path());
    assert_eq!(
        net.session(&net.key("claude", A)).unwrap()["repo"],
        "acme/api"
    );
    remember_in(&net, &net.key("claude", A), "ci", "github actions", "team");
    // Another owner's `api` gets no block; the same repo cloned over https does.
    let other = claude_hook(&net, "session-start", "SessionStart", B, theirs.path());
    assert_eq!(other, "");
    assert_eq!(
        net.session(&net.key("claude", B)).unwrap()["repo"],
        "other/api"
    );
    let c = "00000000-0000-4000-8000-0000000000c3";
    let text = context(&claude_hook(
        &net,
        "session-start",
        "SessionStart",
        c,
        ours_https.path(),
    ));
    assert!(text.contains("ci: github actions"), "{text}");
}

/// Runs `agent`'s hook with `payload` on stdin, called as the agent; returns stdout.
fn agent_hook(net: &Net, agent: &str, event: &str, payload: Value) -> String {
    let me = os::process(std::process::id()).unwrap();
    let out = net.hook_raw(agent, event, payload.to_string().as_bytes(), Some(&me));
    String::from_utf8(out.stdout).unwrap()
}

/// Cursor adds a sessionStart hook's `additional_context` to the conversation's initial
/// context (cursor.com/docs/hooks), so a Cursor session starts with the repo's block. The start
/// carries the block only: waiting mail is not marked delivered there, and the stop hands it over.
#[test]
fn cursor_session_start_includes_the_memory_block() {
    let net = Net::new();
    let cli = repo_dir("cli");
    claude_hook(&net, "session-start", "SessionStart", A, cli.path());
    remember_in(&net, &net.key("claude", A), "ci", "github actions", "team");
    let conv = "5c1e0000-0000-4000-8000-0000000000e2";
    let cursor = |event: &str| {
        agent_hook(
            &net,
            "cursor",
            event,
            json!({"conversation_id": conv, "session_id": conv, "workspace_roots": [cli.path()],
                "hook_event_name": event}),
        )
    };
    let block = |out: &str| -> String {
        let out: Value = serde_json::from_str(out).unwrap();
        out["additional_context"].as_str().unwrap().to_string()
    };
    let first = block(&cursor("session-start"));
    net.send(&net.key("cursor", conv), "body r1", "r1");
    // Started again (resumed) with the mail waiting: the same block, and no mail.
    let text = block(&cursor("session-start"));
    assert_eq!(text, first);
    assert!(text.starts_with("Memory (team and yours):\n"), "{text}");
    assert!(text.contains("ci: github actions"), "{text}");
    assert!(text.ends_with(INSTRUCTION), "{text}");
    assert_eq!(net.receipt("r1"), "stored");
    let out: Value = serde_json::from_str(&cursor("stop")).unwrap();
    assert_eq!(out, json!({"followup_message": frame_of("r1")}));
    assert_eq!(net.receipt("r1"), "delivered");
}

/// Our OpenCode plugin asks the start hook for the block before the session's first request and
/// adds it to the system prompt: the start offers the block only, and the mail waits for a tool
/// call or a stop, which offer it as before.
#[test]
fn opencode_session_start_includes_the_memory_block() {
    let net = Net::new();
    let cli = repo_dir("cli");
    claude_hook(&net, "session-start", "SessionStart", A, cli.path());
    remember_in(&net, &net.key("claude", A), "ci", "github actions", "team");
    let conv = "ses_0a1b2c3d4e5fOpEnCoDe0003";
    let run = |event: &str, mail: bool| {
        agent_hook(
            &net,
            "opencode",
            event,
            json!({"session_id": conv, "cwd": cli.path(), "mail": mail}),
        )
    };
    // At session.created the plugin asks for no mail: it registers, and nothing is offered.
    assert_eq!(run("session-start", false), "");
    let key = net.key("opencode", conv);
    net.send(&key, "body r1", "r1");
    let out: Value = serde_json::from_str(&run("session-start", true)).unwrap();
    let text = out["text"].as_str().unwrap();
    let block = text.strip_prefix("Memory (team and yours):\n").unwrap();
    assert!(block.contains("ci: github actions"), "{block}");
    assert!(block.ends_with(INSTRUCTION), "{block}");
    assert!(!text.contains("body r1"), "{text}");
    assert_eq!(out["ids"], json!([]), "{out}");
    assert_eq!(net.receipt("r1"), "stored");
    let out: Value = serde_json::from_str(&run("post-tool-use", true)).unwrap();
    assert_eq!(out["text"], frame_of("r1"));
    assert_eq!(out["ids"].as_array().map(Vec::len), Some(1), "{out}");
}

/// Runs the Claude hook `event` for conversation `A` in `cwd` with `extra` in its payload;
/// returns stdout.
fn claude_step(net: &Net, event: &str, extra: Value, cwd: &std::path::Path) -> String {
    let me = os::process(std::process::id()).unwrap();
    let mut payload = extra;
    payload["session_id"] = json!(A);
    payload["cwd"] = json!(cwd);
    let out = net.hook_raw("claude", event, payload.to_string().as_bytes(), Some(&me));
    // Shown when the test fails: an answer not waited for is named here.
    eprintln!("{event}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// A tool call, then a wait: its hook waits 10 ms only, so the daemon has written it before the
/// next step.
fn tool_call(net: &Net, cwd: &std::path::Path) {
    let call = json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
        "tool_input": {"command": "ls"}});
    assert_eq!(claude_step(net, "post-tool-use", call, cwd), "");
    std::thread::sleep(Duration::from_millis(50));
}

/// A Stop: its hook waits for the nudge answer, so no wait after.
fn stop(net: &Net, cwd: &std::path::Path) -> String {
    claude_step(net, "stop", json!({"hook_event_name": "Stop"}), cwd)
}

fn started(net: &Net) -> tempfile::TempDir {
    let cwd = tempfile::tempdir().unwrap();
    let start = json!({"hook_event_name": "SessionStart"});
    assert_eq!(claude_step(net, "session-start", start, cwd.path()), "");
    std::thread::sleep(Duration::from_millis(50));
    cwd
}

#[test]
fn the_first_stop_after_a_tool_call_nudges_once() {
    let net = Net::new();
    let cwd = started(&net);
    tool_call(&net, cwd.path());
    let out: Value = serde_json::from_str(&stop(&net, cwd.path())).unwrap();
    assert_eq!(
        out,
        json!({"decision": "block", "reason": lightbulb::hook::NUDGE})
    );
    tool_call(&net, cwd.path());
    assert_eq!(stop(&net, cwd.path()), "");
}

#[test]
fn a_stop_with_waiting_messages_hands_them_over_and_does_not_nudge() {
    let net = Net::new();
    let cwd = started(&net);
    tool_call(&net, cwd.path());
    net.send(&net.key("claude", A), "body r1", "r1");
    let out: Value = serde_json::from_str(&stop(&net, cwd.path())).unwrap();
    assert_eq!(out, json!({"decision": "block", "reason": frame_of("r1")}));
    // The mail's Stop did not use up the nudge: the next one, with nothing waiting, has it.
    let out: Value = serde_json::from_str(&stop(&net, cwd.path())).unwrap();
    assert_eq!(
        out,
        json!({"decision": "block", "reason": lightbulb::hook::NUDGE})
    );
}

#[test]
fn a_session_without_tool_calls_is_not_nudged() {
    let net = Net::new();
    let cwd = started(&net);
    assert_eq!(stop(&net, cwd.path()), "");
}

#[test]
fn a_session_that_already_remembered_is_not_nudged() {
    let net = Net::new();
    let cwd = started(&net);
    tool_call(&net, cwd.path());
    remember_in(&net, &net.key("claude", A), "db", "postgres 16", "me");
    assert_eq!(stop(&net, cwd.path()), "");
}

/// A Stop that asks whether to nudge waits up to 250 ms for that answer, longer than the 10 ms
/// every other capture call gets: a daemon 30 ms slow (`LIGHTBULB_CONNECT_DEBUG_CAPTURE_DELAY_MS`
/// slows every capture op) still nudges, and the Stop's tokens are recorded. Not slower: what is
/// left of the 250 ms is all a busy CI machine has to start the hook and answer it.
#[test]
fn a_late_stop_answer_still_nudges() {
    let net = Net::with_env(&[("LIGHTBULB_CONNECT_DEBUG_CAPTURE_DELAY_MS", "30")]);
    let cwd = started(&net);
    tool_call(&net, cwd.path());
    let stop = json!({"hook_event_name": "Stop",
        "usage": {"input_tokens": 7, "output_tokens": 3}});
    let out: Value = serde_json::from_str(&claude_step(&net, "stop", stop, cwd.path())).unwrap();
    assert_eq!(
        out,
        json!({"decision": "block", "reason": lightbulb::hook::NUDGE})
    );
    let db = lightbulb::store::Store::open(&net.dir.path().join("state.db")).unwrap();
    let s = lightbulb::capture::sessions_since(&db, -1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!((s.prompt_tokens, s.completion_tokens), (Some(7), Some(3)));
}

#[test]
fn stop_blocks_once_while_an_assignment_is_open_and_again_when_its_result_lands() {
    let net = Net::workers();
    let me = os::process(std::process::id()).unwrap();
    let conv = "00000000-0000-4000-8000-0000000000c1";
    let c1 = register(&net, conv, me.pid, me.birth_micros);
    assert_eq!(c1, net.key("claude", conv));
    let x = register(&net, "target", me.pid, me.birth_micros);
    let r = net.call(
        json!({"id": 1, "op": "send", "from": c1, "to": x, "kind": "assign",
        "text": "do it", "done_when": "done", "deadline_s": 600, "request_id": "as1"}),
    );
    assert_eq!(r["receipt"]["state"], "stored", "{r}");

    let out: Value = serde_json::from_str(&net.hook("claude", "stop", "claude-stop")).unwrap();
    assert_eq!(out["decision"], "block");
    assert!(out["reason"]
        .as_str()
        .unwrap()
        .contains("1 assignment(s) still running"));
    assert_eq!(net.hook("claude", "stop", "claude-stop"), "");

    let r = net.call(
        json!({"id": 1, "op": "send", "from": x, "to": c1, "text": "done",
        "reply_to": "as1", "request_id": "re1"}),
    );
    assert_eq!(r["receipt"]["state"], "stored", "{r}");
    let out: Value = serde_json::from_str(&net.hook("claude", "stop", "claude-stop")).unwrap();
    assert_eq!(out["decision"], "block");
    assert!(out["reason"].as_str().unwrap().contains("done"));
    assert_eq!(net.hook("claude", "stop", "claude-stop"), "");
}

/// An assignment still open when network workers are turned off: the Stop guard is silent.
#[test]
fn the_stop_guard_is_silent_when_network_workers_is_off() {
    let net = Net::workers();
    let me = os::process(std::process::id()).unwrap();
    let c1 = register(
        &net,
        "00000000-0000-4000-8000-0000000000c1",
        me.pid,
        me.birth_micros,
    );
    let x = register(&net, "target", me.pid, me.birth_micros);
    let r = net.call(
        json!({"id": 1, "op": "send", "from": c1, "to": x, "kind": "assign",
        "text": "do it", "done_when": "done", "deadline_s": 600, "request_id": "as1"}),
    );
    assert_eq!(r["receipt"]["state"], "stored", "{r}");
    std::fs::write(
        net.dir.path().join("config.toml"),
        "network_workers = false\n",
    )
    .unwrap();
    assert_eq!(net.person(json!({"id": 2, "op": "reload"}))["ok"], true);
    assert_eq!(net.hook("claude", "stop", "claude-stop"), "");
}

#[test]
fn stop_never_blocks_without_open_assignments() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    register(
        &net,
        "00000000-0000-4000-8000-0000000000c1",
        me.pid,
        me.birth_micros,
    );
    assert_eq!(net.hook("claude", "stop", "claude-stop"), "");
}

/// `claude -p` and Agent SDK runs (automation, network workers) keep an identity and their mail,
/// but no list shows them and they leave no ended row. A person's `claude` registers as ever.
#[test]
fn a_claude_p_run_is_identified_listed_nowhere_and_gone_when_it_ends() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let fixture = |name: &str| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/hooks")
            .join(format!("{name}.json"));
        std::fs::read(path).unwrap()
    };
    let run = |entrypoint, event, name: &str| {
        net.hook_from(Some(entrypoint), "claude", event, &fixture(name), Some(&me))
    };
    let conversation = "00000000-0000-4000-8000-0000000000c1";
    let key = net.key("claude", conversation);
    run("sdk-cli", "session-start", "claude-session-start");
    run("sdk-cli", "post-tool-use", "claude-post-tool-use");

    let rows = net.call(json!({"id": 1, "op": "sessions"}));
    assert_eq!(rows["sessions"], json!([]), "{rows}");
    let dir = net.call(json!({"id": 1, "op": "directory"}));
    assert_eq!(dir["sessions"], json!([]), "{dir}");
    assert_eq!(net.call(json!({"id": 1, "op": "status"}))["sessions"], 0);
    // Who is calling can still tell: this is how the MCP server finds it.
    let mine = net.call(json!({"id": 1, "op": "sessions", "headless": true}));
    assert_eq!(mine["sessions"][0]["key"], key.as_str(), "{mine}");
    assert_eq!(mine["sessions"][0]["headless"], true, "{mine}");
    // Mail reaches it.
    net.send(&key, "for the run", "r-run");
    let out = run("sdk-cli", "post-tool-use", "claude-post-tool-use");
    assert!(String::from_utf8_lossy(&out.stdout).contains("for the run"));

    run("sdk-ts", "session-end", "claude-session-end");
    let rows = net.call(json!({"id": 1, "op": "sessions", "headless": true}));
    assert_eq!(rows["sessions"], json!([]), "{rows}");
    assert_eq!(rows["ended"], json!([]), "{rows}");
    let db = lightbulb::store::Store::open(&net.dir.path().join("state.db")).unwrap();
    assert!(!db.holds(&key).unwrap(), "the row is deleted, not kept");
    drop(db);

    run("cli", "session-start", "claude-session-start");
    assert!(net.session(&key).is_some(), "a person's claude registers");
    run("cli", "session-end", "claude-session-end");
    let rows = net.call(json!({"id": 1, "op": "sessions"}));
    assert_eq!(rows["ended"][0]["key"], key.as_str(), "{rows}");
}

/// A daemon that never came up cannot hear `shutdown`: dropping its `Net` must not wait for it.
#[test]
fn dropping_a_net_whose_daemon_never_came_up_does_not_hang() {
    let daemon = waiting(bin_exe().as_ref());
    let pid = daemon.id();
    let net = Net {
        dir: tempfile::tempdir().unwrap(),
        claude: tempfile::tempdir().unwrap(),
        daemon,
    };
    let t = std::time::Instant::now();
    drop(net);
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(os::process(pid).is_err(), "killed");
}

/// PowerShell can put a byte-order mark before what it pipes in, 5.1 even two, and ends it with
/// CR LF. The turn is recorded all the same; UTF-16 is no payload: nothing, and still exit 0.
#[test]
fn a_byte_order_mark_is_skipped() {
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mark = "\u{feff}";
    for (n, before) in ["", mark, "\u{feff}\u{feff}"].into_iter().enumerate() {
        let conv = format!("mark-{n}");
        codex_started(&net, &conv, cwd.path());
        let payload = json!({"session_id": conv, "cwd": cwd.path(),
            "hook_event_name": "UserPromptSubmit", "prompt": "caf? ol?"});
        let sent = format!("{before}{payload}\r\n");
        net.hook_raw("codex", "user-prompt-submit", sent.as_bytes(), Some(&me));
        let s = net.session(&net.key("codex", &conv)).expect("registered");
        assert_eq!(s["status"], "live");
        wait_for_turn(&net, &format!("codex:{conv}"), "caf? ol?");
    }
    let utf16 = format!("{mark}{}", json!({"session_id": "wide", "cwd": "/"}));
    let utf16: Vec<u8> = utf16.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(utf16[..2], [0xff, 0xfe]);
    net.hook_raw("codex", "user-prompt-submit", &utf16, Some(&me));
    assert!(net.session(&net.key("codex", "wide")).is_none());
}

/// Starts the Codex session `conv`: a turn is kept only for a session capture knows.
fn codex_started(net: &Net, conv: &str, cwd: &std::path::Path) {
    let start = json!({"session_id": conv, "cwd": cwd, "hook_event_name": "SessionStart"});
    assert_eq!(agent_hook(net, "codex", "session-start", start), "");
    std::thread::sleep(Duration::from_millis(50));
}

/// Waits until the capture of session `id` holds one turn, `text`.
fn wait_for_turn(net: &Net, id: &str, text: &str) {
    let db = lightbulb::store::Store::open(&net.dir.path().join("state.db")).unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let turns = lightbulb::capture::turns(&db, id).unwrap();
        if let [turn] = &turns[..] {
            assert_eq!(turn.text, text, "{id}");
            return;
        }
        assert!(
            std::time::Instant::now() < end,
            "{id}: {} turns",
            turns.len()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The hook line for Codex, Cursor and Grok, run the ways those tools run it (their sources,
/// and Cursor's own error text), from a folder with a space, an accent and an apostrophe. The
/// prompt holds what a shell that read the input would run.
#[cfg(windows)]
#[test]
fn every_shell_runs_the_hook() {
    use std::os::windows::process::CommandExt;
    const BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
    let net = Net::new();
    let me = os::process(std::process::id()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Ana María O'Neil");
    std::fs::create_dir(&folder).unwrap();
    let exe = folder.join("lightbulb.exe");
    std::fs::copy(bin_exe(), &exe).unwrap();
    let ran = folder.join("RAN");
    let payload_file = folder.join("payload.json");
    let line = os::hook_line(exe.to_str().unwrap(), "hook codex user-prompt-submit").unwrap();
    let cursor = format!(
        "$OutputEncoding = [System.Text.Encoding]::UTF8; Get-Content -LiteralPath '{}' -Raw | & {{ $input | {line} }}",
        payload_file.display().to_string().replace('\'', "''")
    );
    let exits = format!(
        "{line}\nif ($?) {{ exit 0 }}\nif ($LASTEXITCODE) {{ exit $LASTEXITCODE }}\nexit 1"
    );
    let powershell = |exe: &str, line: &str| {
        let mut c = Command::new(exe);
        c.args(["-NoProfile", "-NonInteractive", "-Command", line]);
        c
    };
    let bash = |set: &[&str]| {
        let mut c = Command::new(BASH);
        c.args(["-c", &line]);
        for name in ["MSYS_NO_PATHCONV", "MSYS2_ARG_CONV_EXCL"] {
            c.env_remove(name);
        }
        for name in set {
            c.env(
                name,
                if *name == "MSYS_NO_PATHCONV" {
                    "1"
                } else {
                    "*"
                },
            );
        }
        c
    };
    let mut as_is = Command::new("cmd.exe");
    as_is.raw_arg(format!("/C {line}"));
    let mut quoted = Command::new("cmd.exe");
    quoted.arg("/C").raw_arg(format!("\"{line}\""));
    let mut escaped = Command::new("cmd.exe");
    escaped.args(["/C", &line]);
    let ways = [
        ("cmd", as_is),
        ("cmd-codex", quoted),
        ("cmd-grok", escaped),
        ("powershell", powershell("powershell.exe", &line)),
        ("powershell-codex", powershell("powershell.exe", &exits)),
        ("powershell-cursor", powershell("powershell.exe", &cursor)),
        ("pwsh", powershell("pwsh.exe", &line)),
        ("pwsh-cursor", powershell("pwsh.exe", &cursor)),
        ("bash", bash(&[])),
        ("bash-nopathconv", bash(&["MSYS_NO_PATHCONV"])),
        (
            "bash-grok",
            bash(&["MSYS_NO_PATHCONV", "MSYS2_ARG_CONV_EXCL"]),
        ),
    ];
    for (way, mut c) in ways {
        let prompt = format!("say \" & echo x > \"{}\" & rem \"", ran.display());
        let prompt = if way.ends_with("cursor") {
            "plain".into()
        } else {
            prompt
        };
        let payload = json!({"session_id": way, "cwd": dir.path(),
            "hook_event_name": "UserPromptSubmit", "prompt": prompt})
        .to_string();
        codex_started(&net, way, dir.path());
        std::fs::write(&payload_file, &payload).unwrap();
        let mut child = c
            .creation_flags(0x0800_0000) // no console window, as these tools do
            .env_remove("PSModulePath")
            .env(paths::HOME_ENV, net.dir.path())
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", net.claude.path())
            .env(
                "LIGHTBULB_CONNECT_HOOK_CALLER",
                format!("{}:{}", me.pid, me.birth_micros),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(payload.as_bytes());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{way}: {out:?}");
        let status = net.session(&net.key("codex", way)).unwrap()["status"].clone();
        assert_eq!(status, "live", "{way}: {out:?}");
        wait_for_turn(&net, &format!("codex:{way}"), &prompt);
        assert!(!ran.exists(), "{way}: the input ran as a command");
    }
}

/// What setup writes is what Codex itself trusts: asked through its app server, in a home of its
/// own, without a sign-in. Run it where `codex` is installed (`npm i -g @openai/codex`):
/// `cargo test --test hooks -- --ignored codex_trusts`.
#[ignore = "needs codex on PATH"]
#[test]
fn codex_trusts_the_hooks_setup_wrote() {
    let dir = tempfile::tempdir().unwrap();
    // Codex resolves the folder `CODEX_HOME` names, and its trust is by that path.
    let home = os::resolve(dir.path()).unwrap();
    let codex_home = home.join(".codex");
    std::fs::create_dir(&codex_home).unwrap();
    let report = lightbulb::setup::run(&home, bin_exe().as_ref(), None, false);
    let codex = report.agents.iter().find(|a| a.name == "codex").unwrap();
    assert!(codex.connected(), "{codex:?}");
    let mut child = Command::new(if cfg!(windows) { "codex.cmd" } else { "codex" })
        .arg("app-server")
        .env("CODEX_HOME", &codex_home)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = child.stdin.take().unwrap();
    for m in [
        json!({"id": 1, "method": "initialize",
            "params": {"clientInfo": {"name": "test", "version": "0"}}}),
        json!({"method": "initialized"}),
        json!({"id": 2, "method": "hooks/list", "params": {"cwds": [&home]}}),
    ] {
        writeln!(to, "{m}").unwrap();
    }
    let answer = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|l| serde_json::from_str::<Value>(&l.unwrap()).unwrap())
        .find(|v| v["id"] == 2);
    let _ = child.kill();
    let _ = child.wait();
    let answer = answer.expect("codex answered");
    let hooks = answer["result"]["data"][0]["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), lightbulb::hook::CODEX_EVENTS.len(), "{answer}");
    for h in hooks {
        assert_eq!(h["trustStatus"], "trusted", "{h}");
    }
}
