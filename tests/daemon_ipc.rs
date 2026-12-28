#[path = "common/serve.rs"]
mod serve;
use lightbulb::os::ipc::{self, ReadHalf, WriteHalf};
use lightbulb::os::proc::{exists as alive, lock_holder};
use lightbulb::{daemon, paths};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};

/// The program under test: `$LIGHTBULB_TEST_BIN`, else the one cargo built.
fn bin_exe() -> &'static str {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        std::env::var("LIGHTBULB_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_lightbulb").into())
    })
}

/// Long enough for a first start on a busy machine.
const WAIT: Duration = Duration::from_secs(15);

async fn connect(dir: &Path) -> (Lines<BufReader<ReadHalf>>, WriteHalf) {
    for _ in 0..50 {
        if let Ok(s) = ipc::connect(&dir.join(paths::SOCKET)).await {
            let (r, w) = ipc::split(s);
            return (BufReader::new(r).lines(), w);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("daemon socket never came up");
}

async fn call(lines: &mut Lines<BufReader<ReadHalf>>, w: &mut WriteHalf, req: Value) -> Value {
    w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
}

#[tokio::test]
async fn ipc_answers_ping_and_rejects_unknown_op() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    // No Claude sessions to discover: keep `status.sessions` off the real ~/.claude.
    std::env::set_var("LIGHTBULB_CONNECT_CLAUDE_HOME", dir.path());
    let daemon = tokio::spawn(async move { serve::run(&home).await.unwrap() });
    let (mut lines, mut w) = connect(dir.path()).await;

    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 1, "op": "ping"})).await,
        json!({"id": 1, "ok": true})
    );
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 2, "op": "nope"})).await,
        json!({"id": 2, "ok": false, "error": "unknown_op"})
    );
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 3, "op": "tool"})).await,
        json!({"id": 3, "ok": false, "error": "unknown_op"})
    );
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 3, "op": "hook"})).await,
        json!({"id": 3, "ok": false, "error": "unknown_op"})
    );
    assert_eq!(
        call(&mut lines, &mut w, json!({"op": "ping"})).await,
        json!({"id": 0, "ok": false, "error": "bad_request"})
    );
    let status = call(&mut lines, &mut w, json!({"id": 4, "op": "status"})).await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["protocol"], 1);
    assert_eq!(status["api"], 1);
    assert_eq!(status["sessions"], 0);
    assert_eq!(status["member_key_short"].as_str().unwrap().len(), 12);
    // The team id is the solo network's genesis hash.
    let store = lightbulb::store::Store::open(&dir.path().join("state.db")).unwrap();
    let entries = lightbulb::roster::entries(&store).unwrap();
    // The genesis alone.
    assert_eq!(entries.len(), 1);
    let genesis = entries.iter().find(|e| e.parents.is_empty()).unwrap();
    assert_eq!(status["team"]["id"], genesis.hash());

    // A subscriber sees the shutdown event; the daemon exits cleanly.
    let (mut sub_lines, mut sub_w) = connect(dir.path()).await;
    assert_eq!(
        call(
            &mut sub_lines,
            &mut sub_w,
            json!({"id": 5, "op": "subscribe"})
        )
        .await,
        json!({"id": 5, "ok": true})
    );
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 6, "op": "shutdown"})).await,
        json!({"id": 6, "ok": true})
    );
    let ev: Value = serde_json::from_str(&sub_lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ev, json!({"event": "shutdown"}));
    tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .unwrap()
        .unwrap();
    assert!(!dir.path().join(paths::SOCKET).exists());
}

#[tokio::test]
async fn two_ensure_running_calls_leave_one_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let exe = Path::new(bin_exe());
    let calls: Vec<_> = (0..2)
        .map(|_| {
            let d = dir.path().to_path_buf();
            tokio::task::spawn_blocking(move || daemon::ensure_running_at(exe, &d, WAIT).unwrap())
        })
        .collect();
    for c in calls {
        c.await.unwrap();
    }

    let pid = lock_holder(dir.path()).expect("one pid beside the lock");
    assert!(alive(pid));

    let (mut lines, mut w) = connect(dir.path()).await;
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 1, "op": "shutdown"})).await,
        json!({"id": 1, "ok": true})
    );
    for _ in 0..50 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("daemon {pid} did not exit after shutdown");
}

#[tokio::test]
async fn ensure_running_right_after_shutdown_starts_a_new_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let exe = Path::new(bin_exe());
    let d = dir.path().to_path_buf();
    tokio::task::spawn_blocking(move || daemon::ensure_running_at(exe, &d, WAIT).unwrap())
        .await
        .unwrap();

    let (mut lines, mut w) = connect(dir.path()).await;
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 1, "op": "shutdown"})).await,
        json!({"id": 1, "ok": true})
    );
    let d = dir.path().to_path_buf();
    tokio::task::spawn_blocking(move || daemon::ensure_running_at(exe, &d, WAIT).unwrap())
        .await
        .unwrap();

    let (mut lines, mut w) = connect(dir.path()).await;
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 2, "op": "ping"})).await,
        json!({"id": 2, "ok": true})
    );
    call(&mut lines, &mut w, json!({"id": 3, "op": "shutdown"})).await;
}

/// The caller's `wait` is what a direct start gets, as launchd's does: `setup` allows 15 s.
#[test]
fn a_direct_start_waits_as_long_as_its_caller_says() {
    let dir = tempfile::tempdir().unwrap();
    let never_up = Path::new(match cfg!(windows) {
        true => r"C:\Windows\System32\where.exe",
        false => "/usr/bin/false",
    });
    let e = daemon::ensure_running_at(never_up, dir.path(), Duration::from_secs(1)).unwrap_err();
    assert_eq!(e.to_string(), "daemon did not start within 1 s");
}

/// A daemon still flushing on shutdown holds the lock with no listener: the
/// first spawned child loses the lock and exits, so ensure_running must respawn.
#[tokio::test]
async fn ensure_running_respawns_when_a_dying_daemon_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let exe = Path::new(bin_exe());
    let lock = std::fs::File::create(dir.path().join("daemon.lock")).unwrap();
    lock.try_lock().unwrap();
    let d = dir.path().to_path_buf();
    let ensure = tokio::task::spawn_blocking(move || daemon::ensure_running_at(exe, &d, WAIT));
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(lock);
    ensure.await.unwrap().unwrap();

    let (mut lines, mut w) = connect(dir.path()).await;
    call(&mut lines, &mut w, json!({"id": 1, "op": "shutdown"})).await;
}

/// Two daemons started at once: one serves, the other waits on the lock (alive, not
/// serving) and takes over when the first shuts down.
#[tokio::test]
async fn a_lock_loser_waits_and_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        std::process::Command::new(bin_exe())
            .arg("daemon")
            .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
            .env(paths::HOME_ENV, dir.path())
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut daemons = [start(), start()];
    let (mut lines, mut w) = connect(dir.path()).await;
    assert_eq!(
        call(&mut lines, &mut w, json!({"id": 1, "op": "ping"})).await["ok"],
        true
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    for d in &mut daemons {
        assert!(d.try_wait().unwrap().is_none(), "both daemons stay alive");
    }
    let first = lock_holder(dir.path()).unwrap();
    let (winner, loser) = if daemons[0].id() == first {
        (0, 1)
    } else {
        (1, 0)
    };
    assert_eq!(daemons[winner].id(), first);

    call(&mut lines, &mut w, json!({"id": 2, "op": "shutdown"})).await;
    daemons[winner].wait().unwrap();
    // The waiting one takes the lock and serves.
    let mut served = false;
    for _ in 0..50 {
        if lock_holder(dir.path()) == Some(daemons[loser].id())
            && dir.path().join(paths::SOCKET).exists()
        {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(served, "the waiting daemon never took over");
    let (mut lines, mut w) = connect(dir.path()).await;
    call(&mut lines, &mut w, json!({"id": 3, "op": "shutdown"})).await;
    daemons[loser].wait().unwrap();
}

/// Callers at once each start a daemon, and one gets the lock: the others are killed, not left
/// waiting to take over when it stops.
#[tokio::test]
async fn the_losers_callers_started_do_not_take_over() {
    let dir = tempfile::tempdir().unwrap();
    let exe = Path::new(bin_exe());
    let calls = (0..4).map(|_| {
        let d = dir.path().to_path_buf();
        tokio::task::spawn_blocking(move || daemon::ensure_running_at(exe, &d, WAIT).unwrap())
    });
    for c in calls.collect::<Vec<_>>() {
        c.await.unwrap();
    }
    let pid = lock_holder(dir.path()).unwrap();
    let (mut lines, mut w) = connect(dir.path()).await;
    let r = call(&mut lines, &mut w, json!({"id": 1, "op": "shutdown"})).await;
    assert_eq!(r["ok"], true, "{r}");
    for _ in 0..50 {
        if !alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        lock_holder(dir.path()),
        Some(pid),
        "another one took the lock"
    );
    assert!(!dir.path().join(paths::SOCKET).exists());
}
