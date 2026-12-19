//! The `<member>/spark` address: a person registers it, any teammate's Spark (or agent session)
//! sends it requests (`assign`), and the result goes back to the asker.
#![cfg(unix)] // windows: task 12

use serde_json::{json, Value};
use std::time::Duration;

mod common;

use common::{pair, person, register, spark, take_spark, until, Env};

/// `b`'s Spark asks `a`'s Spark (with `wait`); the receipt.
fn ask(a: &Env, b: &Env, rid: &str) -> Value {
    person(
        b,
        json!({"id":1,"op":"send","from":"spark","to":spark(a),
        "kind":"assign","text":"when are you free Thursday?","done_when":"Reply with the times",
        "request_id":rid,"wait":true}),
    )["receipt"]
        .clone()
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

/// A teammate's session answers a Spark that wrote to it, and only that: no other plain message
/// reaches the Spark.
#[test]
fn a_session_answers_the_spark_that_wrote_to_it() {
    let (a, b) = pair(&[]);
    register(&a);
    let me = lightbulb::os::process(std::process::id()).unwrap();
    let session = |conv: &str| {
        let r = b.ask(json!({"id":1,"op":"register","session":{"provider":"codex",
            "conversation":conv,"pid":me.pid,"birth_micros":me.birth_micros,"cwd":"/tmp"}}));
        r["key"].as_str().expect("a session").to_string()
    };
    let from = session("x");
    let write = |as_: &str, to: &str, rid: &str| {
        let r = person(
            &a,
            json!({"id":1,"op":"send","from":as_,"to":to,"text":"which port?","request_id":rid,
            "wait":true}),
        );
        assert_eq!(r["receipt"]["state"], "stored", "{r}");
        b.take_one(to)
    };
    let asked = write("spark", &from, "q1");
    let said = asked["framed"].as_str().unwrap();
    assert!(said.contains("send_message(reply_to=\"q1\")"), "{said}");
    let reply = |from: &str, to: Value, parent: Value, rid: &str| {
        b.ask(
            json!({"id":1,"op":"send","from":from,"to":to,"reply_to":parent,"text":"8080",
            "request_id":rid,"wait":true}),
        )["receipt"]
            .clone()
    };
    let r = reply(&from, Value::Null, json!("q1"), "a1");
    assert_eq!(r["state"], "stored", "{r}");
    let m = take_spark(&a);
    assert_eq!(
        (&m["kind"], &m["text"], &m["from"], &m["reply_to_request"]),
        (
            &json!("message"),
            &json!("8080"),
            &json!(from),
            &json!("q1")
        ),
        "{m}"
    );

    // No parent, a's person's message as the parent, and another session's answer.
    let to = json!(spark(&a));
    write("terminal", &from, "q2");
    let other = session("y");
    for (from, parent) in [
        (&from, Value::Null),
        (&from, json!("q2")),
        (&other, asked["id"].clone()),
    ] {
        let rid = common::ulid();
        let r = reply(from, to.clone(), parent, &rid);
        assert_eq!(r["reason"], "policy", "{r}");
    }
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

/// `a`'s Spark answers the assign it took, with a progress line (`rid` names the line).
fn progress(a: &Env, to: &Value, rid: &str) -> Value {
    person(
        a,
        json!({"id":1,"op":"send","from":"spark","reply_to":to,"kind":"progress",
        "text":"Waiting on Aden for one step","request_id":rid}),
    )
}

#[test]
fn a_progress_reaches_the_askers_spark_and_leaves_the_request_open() {
    let (a, b) = pair(&[]);
    register(&a);
    register(&b);
    ask(&a, &b, "r1");
    let m = take_spark(&a);
    assert_eq!(progress(&a, &m["request_id"], "p1")["ok"], true);
    let got = take_spark(&b);
    // `reply_to` is the assign's message id, which also starts its thread.
    assert_eq!(
        (got["kind"].as_str(), got["text"].as_str()),
        (Some("progress"), Some("Waiting on Aden for one step")),
        "{got}"
    );
    assert!(
        got["reply_to"].is_string() && got["reply_to"] == got["thread"],
        "{got}"
    );
    assert_eq!(got["reply_to_request"], "r1", "{got}");
    // The answer still lands.
    person(
        &a,
        json!({"id":2,"op":"send","from":"spark","reply_to":"r1","kind":"result",
        "status":"done","text":"ok","request_id":"res1"}),
    );
    assert_eq!(take_spark(&b)["kind"], "result");
}

#[test]
fn the_thirteenth_progress_in_ten_minutes_is_refused_by_the_rate_limit() {
    let (a, b) = pair(&[]);
    register(&a);
    register(&b);
    ask(&a, &b, "r1");
    let m = take_spark(&a);
    for i in 0..12 {
        let r = progress(&a, &m["request_id"], &format!("p{i}"));
        assert!(r["receipt"]["state"] != "refused", "{i}: {r}");
    }
    let r = progress(&a, &m["request_id"], "p12");
    assert_eq!(
        (
            r["receipt"]["state"].as_str(),
            r["receipt"]["reason"].as_str(),
            r["receipt"]["limit"].as_str()
        ),
        (Some("refused"), Some("loop"), Some("rate")),
        "{r}"
    );
}

#[test]
fn twelve_progress_lines_do_not_crowd_out_the_result() {
    let (a, b) = pair(&[]);
    register(&a);
    register(&b);
    ask(&a, &b, "r1");
    let m = take_spark(&a);
    for i in 0..12 {
        assert_eq!(progress(&a, &m["request_id"], &format!("p{i}"))["ok"], true);
    }
    let r = person(
        &a,
        json!({"id":2,"op":"send","from":"spark","reply_to":"r1","kind":"result",
        "status":"done","text":"ok","request_id":"res1"}),
    );
    assert!(r["receipt"]["state"] != "refused", "{r}");
}

#[test]
fn only_the_first_result_to_an_assign_passes_the_rate_limit() {
    let (a, b) = pair(&[]);
    register(&a);
    register(&b);
    ask(&a, &b, "r1");
    let m = take_spark(&a);
    for i in 0..12 {
        progress(&a, &m["request_id"], &format!("p{i}"));
    }
    let send = |i: usize| {
        person(
            &a,
            json!({"id":2,"op":"send","from":"spark","reply_to":"r1","kind":"result",
            "status":"done","text":"ok","request_id":format!("res{i}")}),
        )["receipt"]["state"]
            .clone()
    };
    assert_ne!(send(0), "refused");
    assert_eq!(send(1), "refused");
}

/// Both computers count: the asker's own, and the one it asked.
#[test]
fn the_first_cancel_of_an_ask_passes_the_rate_limit() {
    let (a, b) = pair(&[]);
    register(&a);
    for i in 0..12 {
        assert_eq!(ask(&a, &b, &format!("r{i}"))["state"], "stored", "{i}");
    }
    let cancel = |i: usize| {
        person(
            &b,
            json!({"id":1,"op":"send","from":"spark","reply_to":"r0","kind":"cancel","text":"",
            "request_id":format!("c{i}"),"wait":true}),
        )["receipt"]
            .clone()
    };
    let r = cancel(0);
    assert_eq!(r["state"], "stored", "{r}");
    let r = cancel(1);
    assert_eq!(
        (&r["state"], &r["limit"]),
        (&json!("refused"), &json!("rate"))
    );
}

/// A file `name` holding `body` in `e`'s home (a person's file, outside the state dir).
fn file_in(e: &Env, name: &str, body: &[u8]) -> String {
    let p = e.home.path().join(name);
    std::fs::write(&p, body).unwrap();
    p.to_str().unwrap().into()
}

/// What `e`'s store holds under `<state>/files`.
fn staged(e: &Env) -> usize {
    std::fs::read_dir(e.state.path().join("files")).map_or(0, |d| d.count())
}

#[test]
fn a_local_send_with_files_to_own_spark_hands_them_over_on_inbox() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    register(&e);
    let p = file_in(&e, "notes.txt", b"hello");
    let r = person(
        &e,
        json!({"id":1,"op":"send","from":"terminal","to":"spark","kind":"assign",
        "text":"read this","done_when":"Say what it says","request_id":"f1","files":[{"path":p}]}),
    );
    assert_eq!(r["receipt"]["state"], "stored", "{r}");
    let out = tempfile::tempdir().unwrap();
    let out = out.path().to_str().unwrap();
    let got = person(
        &e,
        json!({"id":1,"op":"inbox","key":"spark","files_to":out}),
    );
    let f = got["messages"][0]["files"][0].clone();
    assert_eq!(
        std::fs::read(f["path"].as_str().unwrap()).unwrap(),
        b"hello",
        "{got}"
    );
    assert_eq!(f["name"], "notes.txt");
    assert_eq!(
        (f["size"].as_u64(), f["sha256"].as_str().map(str::len)),
        (Some(5), Some(64))
    );
    // Handed over: the store copy moved out.
    assert_eq!(staged(&e), 0);
}

#[test]
fn a_bad_file_or_files_to_is_bad_request() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    register(&e);
    let missing = e.home.path().join("missing").to_str().unwrap().to_string();
    let r = person(
        &e,
        json!({"id":1,"op":"send","from":"terminal","to":"spark","kind":"assign",
        "text":"x","done_when":"y","request_id":"f1","files":[{"path":missing}]}),
    );
    assert_eq!(
        (r["reason"].as_str(), r["file"].as_str()),
        (Some("bad_file"), Some(missing.as_str())),
        "{r}"
    );
    let r = person(
        &e,
        json!({"id":1,"op":"inbox","key":"spark","files_to":"relative"}),
    );
    assert_eq!(r["error"], "bad_request", "{r}");
}

#[test]
fn files_to_a_coding_session_are_refused_unsupported() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    let p = file_in(&e, "notes.txt", b"hello");
    let r = person(
        &e,
        json!({"id":1,"op":"send","from":"terminal","to":format!("{}/codex:x", e.short()),"text":"see",
        "request_id":"f1","files":[{"path":p}]}),
    );
    assert_eq!(r["receipt"]["reason"], "unsupported", "{r}");
    assert_eq!(staged(&e), 0);
}

#[test]
fn eleven_files_are_refused_unsupported() {
    let e = Env::new();
    e.daemon(false, "", &[]);
    register(&e);
    let p = file_in(&e, "notes.txt", b"hello");
    let files: Vec<Value> = (0..11).map(|_| json!({"path":p})).collect();
    let r = person(
        &e,
        json!({"id":1,"op":"send","from":"terminal","to":"spark","kind":"assign",
        "text":"x","done_when":"y","request_id":"f1","files":files}),
    );
    assert_eq!(r["receipt"]["reason"], "unsupported", "{r}");
    assert_eq!(staged(&e), 0);
}

#[test]
fn files_on_a_progress_are_refused_unsupported() {
    let (a, b) = pair(&[]);
    register(&a);
    ask(&a, &b, "r1");
    let m = take_spark(&a);
    let p = file_in(&a, "notes.txt", b"hello");
    let r = person(
        &a,
        json!({"id":1,"op":"send","from":"spark","reply_to":m["request_id"],"kind":"progress",
        "text":"half way","request_id":"p1","files":[{"path":p}]}),
    );
    assert_eq!(r["receipt"]["reason"], "unsupported", "{r}");
    assert_eq!(staged(&a), 0);
}

#[test]
fn files_from_an_agent_are_not_a_person() {
    let a = pinned();
    let p = file_in(&a, "notes.txt", b"hello");
    let r = a.ask(
        json!({"id":1,"op":"send","from":"desk","to":"spark","kind":"assign","text":"x",
        "done_when":"y","request_id":"f1","files":[{"path":p}]}),
    );
    assert_eq!(r["reason"], "not_a_person", "{r}");
    assert_eq!(staged(&a), 0);
}

#[test]
fn files_past_the_store_cap_are_refused_busy() {
    let (a, b) = pair(&[]);
    register(&a);
    let dir = a.state.path().join("files");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::File::create(dir.join("f".repeat(64)))
        .unwrap()
        .set_len(lightbulb::files::MAX_STORE_BYTES)
        .unwrap();
    let p = file_in(&b, "ten.txt", b"0123456789");
    let r = person(
        &b,
        json!({"id":1,"op":"send","from":"spark","to":spark(&a),"kind":"assign","text":"x",
        "done_when":"y","request_id":"f1","files":[{"path":p}],"wait":true}),
    );
    until(10, "refused", || b.state(&spark(&b), "f1") == "refused");
    assert_eq!(b.receipt(&spark(&b), "f1")["reason"], "busy", "{r}");
}
