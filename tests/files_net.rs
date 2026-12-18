//! Files between two computers: fetched over the member connection once the message is stored,
//! checked by sha256, and served only to the member they were sent to.

use lightbulb::files::{FileRef, MAX_FILE_BYTES};
use lightbulb::net::frames::{self, Frame};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;

mod common;

use common::{pair, person, register, take_spark, take_spark_with_files, until, Env, Peer};

fn spark(e: &Env) -> String {
    format!("{}/spark", e.short())
}

fn sha(body: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(body))
}

/// 3 MiB that do not compress or repeat.
fn big() -> Vec<u8> {
    (0u32..98_304)
        .flat_map(|n| Sha256::digest(n.to_le_bytes()))
        .collect()
}

/// Files `named` in `e`'s home, as `send` takes them.
fn files_in(e: &Env, named: &[(&str, &[u8])]) -> Value {
    let put = |(name, body): &(&str, &[u8])| {
        let p = e.home.path().join(name);
        std::fs::write(&p, body).unwrap();
        json!({"path": p})
    };
    named.iter().map(put).collect()
}

/// `<files>/<sha of body>` on `e`.
fn stored(e: &Env, body: &[u8]) -> PathBuf {
    e.state.path().join("files").join(sha(body))
}

/// `from`'s Spark asks `to`'s, with `files`.
fn ask(from: &Env, to: &Env, rid: &str, files: Value) -> Value {
    person(
        from,
        json!({"id":1,"op":"send","from":"spark","to":spark(to),"kind":"assign",
        "text":"read these","done_when":"Say what they say","request_id":rid,"files":files}),
    )["receipt"]
        .clone()
}

#[test]
fn a_teammates_files_arrive_and_match() {
    let (a, b) = pair(&[]);
    register(&a);
    register(&b);
    let big = big();
    let files = files_in(&b, &[("big.bin", &big), ("small.txt", b"hello")]);
    ask(&b, &a, "r1", files);
    let out = tempfile::tempdir().unwrap();
    let m = take_spark_with_files(&a, out.path());
    assert!(std::fs::read(out.path().join("big.bin")).unwrap() == big);
    assert_eq!(
        std::fs::read(out.path().join("small.txt")).unwrap(),
        b"hello"
    );
    assert_eq!(m["files"].as_array().unwrap().len(), 2, "{m}");
}

#[test]
fn a_request_to_a_computer_with_no_spark_fetches_nothing() {
    let (a, b) = pair(&[]);
    register(&b);
    let files = files_in(&b, &[("small.txt", b"hello")]);
    ask(&b, &a, "r1", files);
    until(10, "refused", || b.state(&spark(&b), "r1") == "refused");
    assert_eq!(b.receipt(&spark(&b), "r1")["reason"], "no_worker");
    std::thread::sleep(Duration::from_secs(3));
    assert!(stored(&b, b"hello").exists() && !stored(&a, b"hello").exists());
}

#[test]
fn files_come_back_on_the_result() {
    let (a, b) = pair(&[]);
    register(&a);
    register(&b);
    ask(&b, &a, "r1", json!([]));
    let m = take_spark(&a);
    let files = files_in(&a, &[("answer.txt", b"thursday")]);
    let r = person(
        &a,
        json!({"id":1,"op":"send","from":"spark","reply_to":m["request_id"],"kind":"result",
        "status":"done","text":"here","request_id":"res1","files":files}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let out = tempfile::tempdir().unwrap();
    let got = take_spark_with_files(&b, out.path());
    assert_eq!(got["kind"], "result", "{got}");
    assert_eq!(
        std::fs::read(out.path().join("answer.txt")).unwrap(),
        b"thursday"
    );
}

/// What `p`'s member is told when it asks for `sha256` from `offset`, and the bytes after it.
async fn get(p: &Peer, sha256: &str, offset: u64) -> (Frame, Vec<u8>) {
    let (mut send, mut recv) = p.conn.open_bi().await.unwrap();
    let sha256 = sha256.into();
    frames::write(&mut send, &Frame::FileGet { sha256, offset })
        .await
        .unwrap();
    let head = tokio::time::timeout(Duration::from_secs(5), frames::read(&mut recv)).await;
    let head = head.expect("an answer").unwrap();
    (head, recv.read_to_end(1 << 20).await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_teammate_never_gets_a_file_sent_to_someone_else() {
    let (a, b) = (Env::new(), Env::new());
    let [_, admit_b] = common::seed_pair(&a, &b);
    let who = common::identity();
    let admit_c = common::admit(&a.identity(), &admit_b, &who, "carol", json!({}));
    lightbulb::roster::accept(&a.store(), &admit_c, 10).unwrap();
    common::start_pair(&a, &b, "", &[]);
    register(&b);
    ask(&a, &b, "r1", files_in(&a, &[("small.txt", b"hello")]));
    until(10, "fetched by b", || stored(&b, b"hello").exists());
    let (c, _ep) = common::played(&who, &a).await;
    let refused = || Frame::FileHead {
        size: 0,
        refused: Some("not_found".into()),
    };
    let sha = sha(b"hello");
    assert_eq!(get(&c, &sha, 0).await, (refused(), vec![]));
    // Nor anything that is no sha, and the next question is still answered.
    for odd in ["../state.db", "%", "", &sha.to_uppercase()] {
        assert_eq!(get(&c, odd, 0).await, (refused(), vec![]), "{odd}");
    }
    // Once a sends it to c, c may have it, from any offset within it.
    let r = person(
        &a,
        json!({"id":1,"op":"send","from":"spark","kind":"assign","text":"x","done_when":"y",
        "to":format!("{}/spark", who.short),"request_id":"r2",
        "files":files_in(&a, &[("small.txt", b"hello")])}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let head = |size| Frame::FileHead {
        size,
        refused: None,
    };
    assert_eq!(get(&c, &sha, 0).await, (head(5), b"hello".to_vec()));
    assert_eq!(get(&c, &sha, 3).await, (head(5), b"lo".to_vec()));
    assert_eq!(get(&c, &sha, 5).await, (head(5), vec![]));
    assert_eq!(get(&c, &sha, 6).await, (refused(), vec![]));
}

/// `p` (member `short`) sends `a`'s Spark a request listing `f`, answers the fetch with `head`
/// then `body`; what a asked for.
async fn offer(p: &mut Peer, short: &str, a: &Env, f: &FileRef, head: Frame, body: &[u8]) -> Frame {
    let id = common::ulid();
    let env = json!({"t":"envelope","id":id,"request_id":id,"kind":"assign",
        "from":format!("{short}/spark"),"to":spark(a),"reply_to":null,"thread":null,"hops":0,
        "body":"x","files":[f.wire()],"sent_at":common::now_s(),
        "meta":{"done_when":"y","deadline_at":common::now_s() + 600}});
    p.send_raw(&env).await;
    assert_eq!(p.ack(&id).await, ("stored".into(), None));
    let asked = tokio::time::timeout(Duration::from_secs(5), p.conn.accept_bi()).await;
    let (mut send, mut recv) = asked.expect("a fetch").unwrap();
    let asked = frames::read(&mut recv).await.unwrap();
    frames::write(&mut send, &head).await.unwrap();
    // a may stop reading early.
    let _ = send.write_all(body).await;
    let _ = send.finish();
    let _ = tokio::time::timeout(Duration::from_secs(5), send.stopped()).await;
    asked
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lying_teammate_gets_nothing_into_the_store() {
    let (a, b) = (Env::new(), Env::new());
    common::seed_pair(&a, &b);
    a.daemon(false, "", &[]);
    register(&a);
    let who = b.identity();
    let (mut p, _ep) = common::played(&who, &a).await;
    let f = |body: &[u8], size| FileRef {
        sha256: sha(body),
        size,
        name: "x.txt".into(),
    };
    let head = |size| Frame::FileHead {
        size,
        refused: None,
    };
    let get = |sha256, offset| Frame::FileGet { sha256, offset };
    // Other bytes than the sha's; a head of another size; a claimed size the bytes do not have.
    let asked = offer(&mut p, &who.short, &a, &f(b"one", 3), head(3), b"two").await;
    assert_eq!(asked, get(sha(b"one"), 0));
    offer(
        &mut p,
        &who.short,
        &a,
        &f(b"four", 4),
        head(MAX_FILE_BYTES),
        b"four",
    )
    .await;
    offer(&mut p, &who.short, &a, &f(b"five", 9), head(9), b"five").await;
    // An honest one after them, part of it here from an earlier try, with bytes past its size.
    let part = format!("{}.{}.part", sha(b"six"), who.short);
    std::fs::write(a.state.path().join("files").join(part), b"si").unwrap();
    let six = f(b"six", 3);
    let asked = offer(&mut p, &who.short, &a, &six, head(3), b"x and more").await;
    assert_eq!(asked, get(sha(b"six"), 2));
    until(10, "the honest file", || stored(&a, b"six").exists());
    for body in [&b"one"[..], b"two", b"four", b"five"] {
        assert!(!stored(&a, body).exists(), "{body:?}");
    }
    let out = tempfile::tempdir().unwrap();
    let m = take_spark_with_files(&a, out.path());
    assert_eq!(m["files"][0]["sha256"], sha(b"six"), "{m}");
    assert_eq!(std::fs::read(out.path().join("x.txt")).unwrap(), b"six");
    let r = person(&a, json!({"id":1,"op":"inbox","key":"spark"}));
    assert_eq!(r["messages"], json!([]), "the others still wait");
}
