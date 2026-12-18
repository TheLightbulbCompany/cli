//! The `<member>/spark` address: a person registers it, any teammate's Spark (or agent session)
//! sends it requests (`assign`), and the result goes back to the asker.

use serde_json::{json, Value};
use std::time::Duration;

mod common;

use common::{pair, person, register, take_spark, until, Env};

/// `b`'s Spark asks `a`'s Spark (with `wait`); the receipt.
fn ask(a: &Env, b: &Env, rid: &str) -> Value {
    person(
        b,
        json!({"id":1,"op":"send","from":"spark","to":format!("{}/spark", a.short()),
        "kind":"assign","text":"when are you free Thursday?","done_when":"Reply with the times",
        "request_id":rid,"wait":true}),
    )["receipt"]
        .clone()
}

fn spark(e: &Env) -> String {
    format!("{}/spark", e.short())
}

fn pinned() -> Env {
    let mut e = Env::new();
    e.pin = Some(common::this_pin());
    e.daemon(false, "", &[]);
    e
}

#[test]
fn register_app_spark_is_person_only() {
    let a = pinned();
    let r = a.ask(json!({"id":1,"op":"register","app":"spark"}));
    assert_eq!(r["reason"], "not_a_person", "{r}");
    assert_eq!(
        person(&a, json!({"id":1,"op":"register","app":"spark"}))["key"],
        spark(&a)
    );
    for body in [
        json!({"id":1,"op":"register"}),
        json!({"id":1,"op":"register","app":"other"}),
    ] {
        assert_eq!(person(&a, body)["error"], "bad_request");
    }
}

#[test]
fn an_assign_to_an_unregistered_spark_is_no_worker() {
    let (a, b) = pair(&[]);
    let r = ask(&a, &b, "r1");
    assert_eq!(
        (r["state"].as_str(), r["reason"].as_str()),
        (Some("refused"), Some("no_worker")),
        "{r}"
    );
}

#[test]
fn a_teammates_assign_is_stored_at_once_without_network_workers() {
    let (a, b) = pair(&[]);
    register(&a);
    ask(&a, &b, "r1");
    until(10, "stored", || b.state(&spark(&b), "r1") == "stored");
    assert_eq!(person(&a, json!({"id":0,"op":"holds"}))["holds"], json!([]));
    let m = person(&a, json!({"id":1,"op":"inbox","key":"spark"}))["messages"][0].clone();
    assert_eq!(
        (m["kind"].as_str(), m["done_when"].as_str()),
        (Some("assign"), Some("Reply with the times")),
        "{m}"
    );
    // A teammate's label also says ` (not verified)` after it.
    assert!(
        m["label"].as_str().unwrap().starts_with("bob's Spark"),
        "{m}"
    );
}

#[test]
fn an_assign_waits_stored_until_spark_reads_it() {
    let (a, b) = pair(&[]);
    register(&a);
    ask(&a, &b, "r1");
    until(10, "stored", || b.state(&spark(&b), "r1") == "stored");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(b.state(&spark(&b), "r1"), "stored");
    take_spark(&a);
    until(10, "delivered", || b.state(&spark(&b), "r1") == "delivered");
}

#[test]
fn an_agent_sessions_assign_is_stored_like_any_teammates() {
    let (a, b) = pair(&[]);
    register(&a);
    // A coding-agent session on b: this test process, so it may send as it.
    let me = lightbulb::os::process(std::process::id()).unwrap();
    let r = b.ask(json!({"id":1,"op":"register","session":{"provider":"codex",
        "conversation":"x","pid":me.pid,"birth_micros":me.birth_micros,"cwd":"/tmp"}}));
    assert_eq!(r["ok"], true, "{r}");
    let from = format!("{}/codex:x", b.short());
    let r = b.ask(
        json!({"id":1,"op":"send","from":from,"to":spark(&a),"kind":"assign",
        "text":"when are you free Thursday?","done_when":"Reply with the times",
        "request_id":"r1","wait":true}),
    );
    assert_eq!(r["receipt"]["state"], "stored", "{r}");
    // a's Spark answers the session (network workers off on both).
    let m = take_spark(&a);
    let r = person(
        &a,
        json!({"id":1,"op":"send","from":"spark","reply_to":m["request_id"],"kind":"result",
        "status":"done","text":"Thursday 2-4pm","request_id":"res1"}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let got = b.take_one(&from);
    assert_eq!(
        (got["kind"].as_str(), got["text"].as_str()),
        (Some("result"), Some("Thursday 2-4pm")),
        "{got}"
    );
}

#[test]
fn a_sparks_assign_to_a_coding_session_is_unsupported_without_network_workers() {
    let (a, b) = pair(&[]);
    let r = person(
        &b,
        json!({"id":1,"op":"send","from":"spark","to":format!("{}/codex:x", a.short()),
        "kind":"assign","text":"t","done_when":"d","request_id":"r1"}),
    );
    assert_eq!(r["error"], "unsupported", "{r}");
}

#[test]
fn a_plain_message_to_spark_is_refused_policy() {
    let (a, b) = pair(&[]);
    register(&a);
    let r = person(
        &b,
        json!({"id":1,"op":"send","from":"spark","to":spark(&a),"text":"hi","request_id":"m1"}),
    );
    assert_eq!(r["receipt"]["reason"], "policy", "{r}");
}

#[test]
fn only_a_person_may_read_or_speak_as_spark() {
    let a = pinned();
    let r = a.ask(json!({"id":1,"op":"inbox","key":"spark"}));
    assert_eq!(r["reason"], "not_owner", "{r}");
    let r =
        a.ask(json!({"id":1,"op":"send","from":"spark","to":"desk","text":"hi","request_id":"m1"}));
    assert_eq!(r["reason"], "not_owner", "{r}");
}

#[test]
fn the_spark_result_reaches_the_askers_spark() {
    let (a, b) = pair(&[]);
    register(&a);
    register(&b);
    ask(&a, &b, "r1");
    let m = take_spark(&a);
    let r = person(
        &a,
        json!({"id":1,"op":"send","from":"spark","reply_to":m["request_id"],"kind":"result",
        "status":"done","text":"Thursday 2-4pm","request_id":"res1"}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let got = take_spark(&b);
    assert_eq!(
        (
            got["kind"].as_str(),
            got["status"].as_str(),
            got["text"].as_str()
        ),
        (Some("result"), Some("done"), Some("Thursday 2-4pm")),
        "{got}"
    );
}

#[test]
fn the_asker_can_cancel_a_stored_assign() {
    let (a, b) = pair(&[]);
    register(&a);
    ask(&a, &b, "r1");
    until(10, "stored", || b.state(&spark(&b), "r1") == "stored");
    let r = person(
        &b,
        json!({"id":1,"op":"send","from":"spark","reply_to":"r1","kind":"cancel","text":"",
        "request_id":"c1"}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let mut kinds = vec![];
    until(10, "the cancel arrives", || {
        let r = person(&a, json!({"id":1,"op":"inbox","key":"spark"}));
        kinds.extend(
            r["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["kind"].clone()),
        );
        kinds.contains(&json!("cancel"))
    });
    assert_eq!(kinds, [json!("assign"), json!("cancel")]);
}

#[test]
fn an_assign_from_this_computer_is_taken_the_same_way() {
    let a = Env::new();
    a.daemon(false, "", &[]);
    let send = |rid: &str| {
        person(
            &a,
            json!({"id":1,"op":"send","from":"terminal","to":"spark","kind":"assign",
            "text":"tidy my desktop","done_when":"Say what moved","request_id":rid}),
        )["receipt"]
            .clone()
    };
    assert_eq!(send("r1")["reason"], "no_worker");
    register(&a);
    assert_eq!(send("r2")["state"], "stored");
    assert_eq!(take_spark(&a)["request_id"], "r2");
}
