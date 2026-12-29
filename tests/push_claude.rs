//! Push into Claude Code: the daemon posts a user frame into the session's messaging socket.
//! Not on Windows: nobody has read Claude's messaging pipe or its sign-in on a signed-in Windows
//! computer, so there no session is push tier and mail waits for the next hook.

#[path = "common/name.rs"]
mod name;
#[path = "common/serve.rs"]
mod serve;
#[cfg(unix)]
use lightbulb::frame;
use lightbulb::os::ipc::{self, ReadHalf, WriteHalf};
use lightbulb::{os, paths};
#[cfg(unix)]
use name::named;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
#[cfg(unix)]
use tokio::net::UnixListener;

async fn connect(sock: &Path) -> (Lines<BufReader<ReadHalf>>, WriteHalf) {
    for _ in 0..50 {
        if let Ok(s) = ipc::connect(sock).await {
            let (r, w) = ipc::split(s);
            return (BufReader::new(r).lines(), w);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("daemon socket never came up");
}

async fn call(l: &mut Lines<BufReader<ReadHalf>>, w: &mut WriteHalf, req: Value) -> Value {
    w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    serde_json::from_str(&l.next_line().await.unwrap().unwrap()).unwrap()
}

/// One Claude home for the whole binary (the env var is process-wide): this process is
/// registered as three Claude sessions, `ok-conv` (file `ok.sock`), `gone-conv` (`gone.sock`)
/// and `assign-conv` (`assign.sock`).
fn claude_home() -> &'static Path {
    static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".claude/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        let started = os::started_ms(me).unwrap();
        for (file, conv, sock) in [
            ("a", "ok-conv", "ok.sock"),
            ("b", "gone-conv", "gone.sock"),
            ("c", "assign-conv", "assign.sock"),
        ] {
            let entry = json!({"pid": me, "sessionId": conv, "cwd": "/tmp", "startedAt": started,
                "kind": "interactive", "status": "idle",
                "messagingSocketPath": home.path().join(sock)});
            std::fs::write(dir.join(format!("{file}.json")), entry.to_string()).unwrap();
            // Windows: a real file, so that only the gate that keeps Claude off there (`PEER_PID`)
            // can refuse it. On Unix the tests bind a socket at that path.
            #[cfg(windows)]
            std::fs::write(home.path().join(sock), "").unwrap();
        }
        std::env::set_var("LIGHTBULB_CONNECT_CLAUDE_HOME", home.path());
        home
    })
    .path()
}

/// Starts a daemon; returns its connection and the key of Claude session `conv`, which it lists as push tier
/// (next step on Windows, where a file at that path is not enough).
async fn start(
    conv: &str,
) -> (
    tempfile::TempDir,
    Lines<BufReader<ReadHalf>>,
    WriteHalf,
    String,
) {
    claude_home();
    let dir = tempfile::tempdir().unwrap();
    // Network workers on: one test pushes an assignment.
    std::fs::write(dir.path().join("config.toml"), "network_workers = true\n").unwrap();
    let home: PathBuf = dir.path().into();
    tokio::spawn(async move { serve::run(&home).await.unwrap() });
    let (mut l, mut w) = connect(&dir.path().join(paths::SOCKET)).await;
    let short = call(&mut l, &mut w, json!({"id": 1, "op": "status"})).await["member_key_short"]
        .as_str()
        .unwrap()
        .to_string();
    let key = format!("{short}/claude:{conv}");
    let s = call(&mut l, &mut w, json!({"id": 2, "op": "sessions"})).await;
    let mine = s["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == key.as_str())
        .cloned();
    let listed = if cfg!(windows) { "next_step" } else { "push" };
    assert_eq!(mine.unwrap_or_default()["tier"], listed, "{s}");
    (dir, l, w, key)
}

/// Another session on the computer `to` is on.
fn sender(to: &str) -> String {
    format!("{}/codex:a", to.split('/').next().unwrap())
}

async fn receipt(
    l: &mut Lines<BufReader<ReadHalf>>,
    w: &mut WriteHalf,
    to: &str,
    rid: &str,
) -> Value {
    call(
        l,
        w,
        json!({"id": 9, "op": "receipt", "from": sender(to), "request_id": rid}),
    )
    .await["receipt"]["state"]
        .clone()
}

#[cfg(unix)] // unix only: nothing is pushed into Claude Code on Windows
#[tokio::test]
async fn claude_push_posts_a_user_frame_to_the_inbox_socket_and_marks_delivered() {
    let listener = UnixListener::bind(claude_home().join("ok.sock")).unwrap();
    let (_dir, mut l, mut w, to) = start("ok-conv").await;

    let sent = call(
        &mut l,
        &mut w,
        json!({"id": 3, "op": "send", "from": sender(&to),
        "to": to, "text": "hello claude", "request_id": "r1"}),
    )
    .await;
    assert_eq!(sent["receipt"]["state"], "stored", "{sent}");

    let (conn, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut got = String::new();
    BufReader::new(conn).read_line(&mut got).await.unwrap();
    let framed = frame::framed("Your Codex", "r1", "hello claude");
    assert_eq!(
        got,
        named(&format!(
            "{{\"from\":\"lightbulb-teammate\",\"message\":{{\"content\":{},\"role\":\"user\"}},\"type\":\"user\"}}\n",
            serde_json::to_string(&framed).unwrap()
        ))
    );

    let mut state = Value::Null;
    for _ in 0..50 {
        state = receipt(&mut l, &mut w, &to, "r1").await;
        if state == "delivered" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(state, "delivered");
    let unread = call(&mut l, &mut w, json!({"id": 4, "op": "unread", "key": to})).await;
    assert_eq!(unread["unread"], 0);
}

/// An assignment is pushed with its own header: its done_when and deadline, and how to answer.
#[cfg(unix)] // unix only: nothing is pushed into Claude Code on Windows
#[tokio::test]
async fn claude_push_frames_an_assignment_as_one() {
    let listener = UnixListener::bind(claude_home().join("assign.sock")).unwrap();
    let (_dir, mut l, mut w, to) = start("assign-conv").await;
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    };
    let before = now();
    let sent = call(
        &mut l,
        &mut w,
        json!({"id": 3, "op": "send", "from": sender(&to), "to": to, "kind": "assign",
        "text": "run the tests", "done_when": "tests pass", "deadline_s": 600,
        "request_id": "as1"}),
    )
    .await;
    let after = now();
    assert_eq!(sent["receipt"]["state"], "stored", "{sent}");

    let (conn, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut got = String::new();
    BufReader::new(conn).read_line(&mut got).await.unwrap();
    let got: Value = serde_json::from_str(&got).unwrap();
    let content = got["message"]["content"].as_str().unwrap();
    let framed = (before..=after)
        .map(|t| {
            let meta = lightbulb::mail::Meta {
                done_when: Some("tests pass".into()),
                deadline_at: Some(t + 600),
                ..Default::default()
            };
            frame::framed_kind("assign", "Your Codex", "as1", None, &meta, "run the tests")
        })
        .find(|f| named(f) == content);
    assert!(framed.is_some(), "{content}");
}

#[tokio::test]
async fn a_failed_push_leaves_the_mail_for_the_next_hook() {
    // Unix: the socket file exists (so the session is push tier) but nothing listens on it.
    // Windows: the file is a plain one and push is off there, so nothing is tried; the mail waits
    // just the same.
    #[cfg(unix)]
    drop(UnixListener::bind(claude_home().join("gone.sock")).unwrap());
    let (_dir, mut l, mut w, to) = start("gone-conv").await;

    let sent = call(
        &mut l,
        &mut w,
        json!({"id": 2, "op": "send", "from": sender(&to),
        "to": to, "text": "kept", "request_id": "r2"}),
    )
    .await;
    assert_eq!(sent["receipt"]["state"], "stored", "{sent}");
    tokio::time::sleep(Duration::from_millis(500)).await; // the push has been tried and failed

    assert_eq!(receipt(&mut l, &mut w, &to, "r2").await, "stored");
    let s = call(&mut l, &mut w, json!({"id": 5, "op": "sessions"})).await;
    let mine = s["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == to.as_str())
        .cloned();
    assert_eq!(
        mine.unwrap_or_default()["tier"],
        "next_step",
        "a failed push reads next_step: {s}"
    );
    let unread = call(&mut l, &mut w, json!({"id": 3, "op": "unread", "key": to})).await;
    assert_eq!(unread["unread"], 1);
    let got = call(&mut l, &mut w, json!({"id": 4, "op": "inbox", "key": to})).await;
    assert_eq!(got["messages"][0]["text"], "kept");
    assert_eq!(receipt(&mut l, &mut w, &to, "r2").await, "delivered");
}
