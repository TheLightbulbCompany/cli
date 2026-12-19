//! An app written in Node, as Spark is, over the service's socket (on Windows, its named pipe).

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;

mod common;

use common::Env;

const CLIENT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/pipe-client.mjs"
);

fn no_node() -> bool {
    let none = Command::new("node").arg("--version").output().is_err();
    // Windows is what these are for: its runner has Node.
    assert!(!none || cfg!(unix), "these tests need Node");
    none
}

fn answer(c: &mut Command) -> Value {
    let o = c.output().unwrap();
    let line = common::out(&o)
        .lines()
        .find(|l| l.starts_with('{'))
        .map(String::from);
    let line = line.unwrap_or_else(|| panic!("{}{}", common::out(&o), common::err(&o)));
    serde_json::from_str(&line).unwrap()
}

#[test]
fn node_talks_to_the_daemon() {
    if no_node() {
        return;
    }
    let e = Env::new();
    e.daemon(false, "", &[]);
    let r = answer(
        Command::new("node")
            .arg(CLIENT)
            .arg(e.state.path())
            .arg("status"),
    );
    assert_eq!((&r["id"], &r["ok"]), (&json!(7), &json!(true)), "{r}");
    assert_eq!(r["api"], 1, "{r}");
}

/// A service that greets with another proof than `sock` holds is asked nothing.
#[cfg(windows)]
#[test]
fn node_leaves_a_pipe_with_another_proof() {
    assert!(!no_node());
    let e = Env::new();
    e.daemon(false, "", &[]);
    let sock = e.state.path().join("sock");
    let kept = std::fs::read_to_string(&sock).unwrap();
    let (name, _) = kept.split_once('\n').unwrap();
    std::fs::write(&sock, format!("{name}\n{}", "0".repeat(32))).unwrap();
    let o = Command::new("node")
        .args([CLIENT.as_ref(), e.state.path(), "status".as_ref()])
        .output()
        .unwrap();
    std::fs::write(&sock, kept).unwrap(); // `Env` stops the daemon through it
    assert!(!o.status.success() && o.stdout.is_empty(), "{o:?}");
    assert!(common::err(&o).contains("not the service"), "{o:?}");
}

#[test]
#[ignore = "a helper the test below runs as Spark's agent: Node, under it"]
fn runs_node() {
    let Some(state) = std::env::var_os("LB_STATE") else {
        return;
    };
    println!();
    let s = Command::new("node")
        .arg(CLIENT)
        .arg(state)
        .arg("person")
        .status();
    assert!(s.unwrap().success());
}

/// The same request, with and without `spark-agent` above the program that sends it.
#[test]
fn node_under_spark_agent_is_no_person() {
    if no_node() {
        return;
    }
    let e = Env::new();
    e.daemon(false, "", &[]);
    let dir = tempfile::tempdir().unwrap();
    let copy = |name: &str| -> PathBuf {
        let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let exe = dir.path().join(exe);
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        exe
    };
    let args = ["--exact", "runs_node", "--ignored", "--nocapture"];
    let r = answer(
        Command::new(copy("spark-agent"))
            .args(args)
            .env("LB_STATE", e.state.path()),
    );
    assert_eq!(r, json!({"id": 7, "ok": true, "person": false}));
    // Through `detached`: these tests may themselves run under an agent.
    let node = ["node", CLIENT, e.state.path().to_str().unwrap(), "person"];
    let o = e.detached(&node, "");
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r, json!({"id": 7, "ok": true, "person": true}));
}

/// There is no dialog on Windows yet to ask its person in, so an agent's join is a no, before any
/// other computer is reached.
#[cfg(windows)]
#[test]
fn an_agent_join_is_refused_on_windows() {
    let mut e = Env::new();
    e.pin = Some(common::this_pin());
    // `None` for the knob that answers dialogs: the real way, which has no program.
    e.daemon(
        false,
        "",
        &[("LIGHTBULB_CONNECT_DEBUG_OSASCRIPT", String::new())],
    );
    let before = e.heads();
    let r = e.ask(json!({"id": 1, "op": "team.join", "code": "a-b-c-d"}));
    assert_eq!(r["state"], "refused", "{r}");
    assert_eq!(r["reason"], "needs_a_person", "{r}");
    assert_eq!(e.heads(), before);
}
