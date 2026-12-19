//! Files between two computers: fetched over the member connection once the message is stored,
//! checked by sha256, and served only to the member they were sent to.
#![cfg(unix)] // windows: task 13

use lightbulb::files::{FileRef, MAX_FILE_BYTES};
use lightbulb::net::frames::{self, Frame};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;

mod common;

use common::{pair, person, register, spark, take_spark, take_spark_with_files, until, Env, Peer};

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

/// `p` (member `short`) sends `a`'s Spark a request listing `files`; its id, once `a` answered
/// with `state`.
async fn request(p: &mut Peer, short: &str, a: &Env, files: &[&FileRef], state: &str) -> String {
    let id = common::ulid();
    let files: Vec<String> = files.iter().map(|f| f.wire()).collect();
    let env = json!({"t":"envelope","id":id,"request_id":id,"kind":"assign",
        "from":format!("{short}/spark"),"to":spark(a),"reply_to":null,"thread":null,"hops":0,
        "body":"x","files":files,"sent_at":common::now_s(),
        "meta":{"done_when":"y","deadline_at":common::now_s() + 600}});
    p.send_raw(&env).await;
    assert_eq!(p.ack(&id).await.0, state);
    id
}

/// Waits for `a` to ask `p` for a file, and answers with `head` then `body`; what it asked for.
async fn answer(p: &Peer, head: Frame, body: &[u8]) -> Frame {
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

/// Whether `a` asks `p` for nothing more within 2 s.
async fn no_more(p: &Peer) -> bool {
    let more = tokio::time::timeout(Duration::from_secs(2), p.conn.accept_bi());
    more.await.is_err()
}

/// A request listing `f`, its fetch answered with `head` then `body`; what `a` asked for.
async fn offer(p: &mut Peer, short: &str, a: &Env, f: &FileRef, head: Frame, body: &[u8]) -> Frame {
    request(p, short, a, &[f], "stored").await;
    answer(p, head, body).await
}

/// The next receipt for `id`.
async fn told(p: &mut Peer, id: &str) -> (String, Option<String>) {
    let mine = |f: &Frame| matches!(f, Frame::Receipt { id: i, .. } if i == id);
    match p.recv_where(mine).await {
        Frame::Receipt { state, reason, .. } => (state, reason),
        _ => unreachable!(),
    }
}

/// The file `body`, said to be `size` bytes.
fn file(body: &[u8], size: u64) -> FileRef {
    FileRef {
        sha256: sha(body),
        size,
        name: "x.txt".into(),
    }
}

/// A `FileHead` that grants the file.
fn head(size: u64) -> Frame {
    let refused = None;
    Frame::FileHead { size, refused }
}

/// `a`'s daemon with its Spark, and its teammate's identity, for the test to play.
fn alone() -> (Env, lightbulb::identity::Identity) {
    let (a, b) = (Env::new(), Env::new());
    common::seed_pair(&a, &b);
    a.daemon(false, "", &[]);
    register(&a);
    (a, b.identity())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_wrong_copies_of_a_file_end_its_message() {
    let (a, who) = alone();
    let (mut p, _ep) = common::played(&who, &a).await;
    let one = file(b"one", 3);
    let id = request(&mut p, &who.short, &a, &[&one], "stored").await;
    for _ in 0..3 {
        answer(&p, head(3), b"two").await;
    }
    assert_eq!(told(&mut p, &id).await, ("expired".into(), None));
    assert!(no_more(&p).await, "asked a fourth time");
    // Two are forgiven.
    request(&mut p, &who.short, &a, &[&one], "stored").await;
    for body in [b"two", b"two", b"one"] {
        answer(&p, head(3), body).await;
    }
    until(10, "the third copy", || stored(&a, b"one").exists());
}

/// A store that fails as the message is given up is tried again by the same daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_give_up_is_tried_again() {
    let (a, who) = alone();
    let (mut p, _ep) = common::played(&who, &a).await;
    let conn = rusqlite::Connection::open(a.state.path().join("state.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    let sql = |s: &str| conn.execute_batch(s).unwrap();
    sql(
        "CREATE TRIGGER full BEFORE INSERT ON receipts WHEN NEW.state = 'expired'
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    );
    let one = file(b"one", 3);
    let id = request(&mut p, &who.short, &a, &[&one], "stored").await;
    for _ in 0..3 {
        answer(&p, head(3), b"two").await;
    }
    assert!(no_more(&p).await, "asked a fourth time");
    sql("DROP TRIGGER full");
    let db = a.state.path().join("state.db");
    let expired =
        format!("SELECT COUNT(*) FROM receipts WHERE request_id = '{id}' AND state = 'expired'");
    assert_eq!(common::count(&db, &expired), 0);
    // `RETRY` is 30 s.
    until(45, "given up", || common::count(&db, &expired) == 1);
}

/// A result whose file never comes right still brings its text, and the files that did come.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_wrong_copies_of_a_results_file_leave_its_text() {
    let (a, who) = alone();
    let (mut p, _ep) = common::played(&who, &a).await;
    let to = format!("{}/spark", who.short);
    let r = person(
        &a,
        json!({"id":1,"op":"send","from":"spark","to":to,"kind":"assign","text":"x",
        "done_when":"y","request_id":"r1"}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let asked = p.recv_where(|f| matches!(f, Frame::Envelope { .. })).await;
    let Frame::Envelope { id: ask, .. } = asked else {
        unreachable!()
    };
    let (one, two) = (file(b"one", 3), file(b"two", 3));
    let id = common::ulid();
    let env = json!({"t":"envelope","id":id,"request_id":id,"kind":"result","from":to,
        "to":spark(&a),"reply_to":ask,"thread":ask,"hops":1,"body":"Thursday",
        "files":[one.wire(), two.wire()],"sent_at":common::now_s(),"meta":{"status":"done"}});
    p.send_raw(&env).await;
    assert_eq!(p.ack(&id).await.0, "stored");
    for _ in 0..3 {
        answer(&p, head(3), b"bad").await;
    }
    answer(&p, head(3), b"two").await;
    let m = take_spark(&a);
    assert_eq!(
        (&m["kind"], &m["text"]),
        (&json!("result"), &json!("Thursday"))
    );
    assert!(m["files"][0]["path"].is_null(), "{m}");
    assert!(m["files"][1]["path"].is_string(), "{m}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_during_a_fetch_stops_the_rest() {
    let (a, who) = alone();
    let (mut p, _ep) = common::played(&who, &a).await;
    let (one, two) = (file(b"one", 3), file(b"two", 3));
    let id = request(&mut p, &who.short, &a, &[&one, &two], "stored").await;
    let cancel = common::ulid();
    let env = json!({"t":"envelope","id":cancel,"request_id":cancel,"kind":"cancel",
        "from":format!("{}/spark", who.short),"to":spark(&a),"reply_to":id,"thread":null,
        "hops":1,"body":"","files":[],"sent_at":common::now_s()});
    p.send_raw(&env).await;
    assert_eq!(p.ack(&cancel).await, ("stored".into(), None));
    answer(&p, head(3), b"one").await;
    assert_eq!(told(&mut p, &id).await, ("expired".into(), None));
    assert!(no_more(&p).await, "the second file is not fetched");
    assert_eq!(take_spark(&a)["kind"], "cancel");
    let r = person(&a, json!({"id":1,"op":"inbox","key":"spark"}));
    assert_eq!(r["messages"], json!([]), "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_over_its_half_of_the_store_is_busy() {
    let (a, who) = alone();
    let (mut p, _ep) = common::played(&who, &a).await;
    let full: Vec<FileRef> = (0u8..11).map(|n| file(&[n], MAX_FILE_BYTES)).collect();
    let ten: Vec<&FileRef> = full[..10].iter().collect();
    request(&mut p, &who.short, &a, &ten, "stored").await;
    request(&mut p, &who.short, &a, &[&full[10]], "refused").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lying_teammate_gets_nothing_into_the_store() {
    let (a, who) = alone();
    let (mut p, _ep) = common::played(&who, &a).await;
    let f = file;
    let get = |sha256, offset| Frame::FileGet { sha256, offset };
    // Other bytes than the sha's; a head of another size; a claimed size the bytes do not have.
    let asked = offer(&mut p, &who.short, &a, &f(b"one", 3), head(3), b"two").await;
    assert_eq!(asked, get(sha(b"one"), 0));
    answer(&p, head(3), b"two").await;
    answer(&p, head(3), b"two").await;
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
