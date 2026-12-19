//! Who a socket peer may act as: `send` owns `from`, `inbox` and `end` belong to the key's
//! process, and `shutdown`/`reload` are for a person.
#![cfg(unix)] // windows: task 9

use lightbulb::os;
use serde_json::{json, Value};
use std::process::{Child, Command, Stdio};

mod common;

use common::{person, Env};

impl Env {
    /// A daemon that takes this test process for an agent.
    fn pinned() -> Env {
        let mut e = Env::new();
        e.pin = Some(common::this_pin());
        e
    }

    /// Registers `<short>/codex:<conv>` to `p` and returns its key.
    fn register(&self, conv: &str, p: &os::Process) -> String {
        let r = self.ask(json!({"id":1,"op":"register","session":{"provider":"codex",
            "conversation":conv,"pid":p.pid,"birth_micros":p.birth_micros,"cwd":"/tmp"}}));
        assert_eq!(r["ok"], true, "{r}");
        format!("{}/codex:{conv}", self.short())
    }
}

/// Another live process, as an agent session of its own.
struct Other(Child);
impl Drop for Other {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn other(e: &Env) -> (Other, String, os::Process) {
    let child = Command::new("/bin/sleep")
        .arg("30")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let p = os::process(child.id()).unwrap();
    let key = e.register("other", &p);
    (Other(child), key, p)
}

#[test]
fn send_as_a_live_session_of_another_process_is_not_owner() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    let (_sleep, other_key, _) = other(&e);
    let r = e.ask(
        json!({"id":1,"op":"send","from":other_key,"to":"inbox","text":"hi","request_id":"r1"}),
    );
    assert_eq!(
        (r["error"].as_str(), r["reason"].as_str()),
        (Some("bad_request"), Some("not_owner")),
        "{r}"
    );
    let r = e.ask(
        json!({"id":2,"op":"send","from":"aaaaaaaaaaaa/codex:x","to":"inbox","text":"hi","request_id":"r2"}),
    );
    assert_eq!(r["reason"], "not_owner", "{r}");
}

#[test]
fn inbox_and_end_of_another_live_process_key_are_refused() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    let (_sleep, other_key, sleep) = other(&e);
    assert_eq!(
        e.ask(json!({"id":1,"op":"inbox","key":other_key}))["reason"],
        "not_owner"
    );
    assert_eq!(
        e.ask(json!({"id":2,"op":"end","key":other_key}))["ended"],
        false
    );
    // A forged `caller` naming the owner does not help.
    let r = e.ask(json!({"id":3,"op":"inbox","key":other_key,
        "caller":{"pid":sleep.pid,"birth_micros":sleep.birth_micros}}));
    assert_eq!(r["reason"], "not_owner", "{r}");
}

#[test]
fn own_session_send_inbox_end_still_work() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    let me = os::process(std::process::id()).unwrap();
    let mine = e.register("mine", &me);
    assert_eq!(e.send(&mine, "inbox", "hi", "r1", None)["state"], "stored");
    let r = e.ask(json!({"id":1,"op":"inbox","key":mine}));
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(e.ask(json!({"id":2,"op":"end","key":mine}))["ended"], true);
    // A key whose owner never registered still sends (unchanged).
    let gone = format!("{}/codex:gone", e.short());
    assert_eq!(e.send(&gone, "inbox", "x", "r2", None)["state"], "stored");
}

#[test]
fn shutdown_and_reload_from_an_agent_are_not_a_person() {
    let e = Env::pinned();
    e.daemon(false, "", &[]);
    for op in ["shutdown", "reload"] {
        let r: Value = e.ask(json!({"id":1,"op":op}));
        assert_eq!(r["reason"], "not_a_person", "{op}");
    }
    assert_eq!(person(&e, json!({"id":1,"op":"reload"}))["ok"], true);
}

#[test]
fn register_naming_a_live_process_that_is_not_the_peers_is_refused() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    let (_sleep, other_key, sleep) = other(&e);
    // No `caller`: the body's pid is all the daemon would go on, and it names the victim.
    let r = e.ask(json!({"id":1,"op":"register","session":{"provider":"codex",
        "conversation":"other","pid":sleep.pid,"birth_micros":sleep.birth_micros,
        "cwd":"/elsewhere","title":"taken","headless":true}}));
    assert_eq!(r["reason"], "not_owner", "{r}");
    let row = e.ask(json!({"id":2,"op":"sessions"}));
    let row = row["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == other_key.as_str())
        .cloned()
        .unwrap();
    assert_eq!(row["cwd"], "/tmp", "{row}");
    // The owner's own process (here: this one, registered under its pid) may update its row.
    let me = os::process(std::process::id()).unwrap();
    let mine = e.register("mine", &me);
    let r = e.ask(json!({"id":3,"op":"register","session":{"provider":"codex",
        "conversation":"mine","pid":me.pid,"birth_micros":me.birth_micros,"cwd":"/tmp","title":"t"}}));
    assert_eq!(r["key"], mine.as_str(), "{r}");
}

#[test]
fn mark_read_for_anothers_session_is_not_owner() {
    let e = Env::pinned();
    e.daemon(false, "", &[]);
    let (_sleep, other_key, _) = other(&e);
    let spark = format!("{}/spark", e.short());
    for key in [&other_key, &spark] {
        let r = e.ask(json!({"id":1,"op":"mark_read","key":key}));
        assert_eq!(r["reason"], "not_owner", "{r}");
    }
    let r = person(&e, json!({"id":1,"op":"mark_read","key":spark}));
    assert_eq!(r["ok"], true, "{r}");
}
