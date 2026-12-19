//! Newline-delimited JSON over the daemon's socket (on Windows, its named pipe).

use super::Daemon;
use crate::agents::listing::{self, Listed};
use crate::os;
use crate::os::ipc::{Listener, ReadHalf, Stream};
use crate::sessions::{self, Key};
use crate::store;
use crate::{doing, files, frame, label, mail, outbox, presence, spark};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::Lines;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast::{error::RecvError, Receiver};
use tokio::task::JoinSet;

// The closed list of `error` codes.
pub const UNKNOWN_OP: &str = "unknown_op";
pub const BAD_REQUEST: &str = "bad_request";
pub const NOT_FOUND: &str = "not_found";
pub const UNSUPPORTED: &str = "unsupported";
pub const INTERNAL: &str = "internal";

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub op: String,
    #[serde(flatten)]
    pub body: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(flatten)]
    pub body: Value,
}

impl Response {
    pub fn ok(id: u64, body: Value) -> Response {
        Response { id, ok: true, body }
    }

    pub fn err(id: u64, code: &str) -> Response {
        Response::err_with(id, code, json!({}))
    }

    /// An `error` response carrying `extra`'s fields beside the code.
    pub fn err_with(id: u64, code: &str, mut extra: Value) -> Response {
        extra["error"] = code.into();
        Response {
            id,
            ok: false,
            body: extra,
        }
    }
}

/// Accepts connections until a `shutdown` op, then tells every connection
/// (subscribers get `{"event":"shutdown"}`) and waits briefly for them to flush.
pub async fn serve(mut listener: Listener, daemon: Arc<Daemon>) {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = os::ipc::accept(&mut listener) => match accepted {
                Ok(stream) => {
                    // `shutdown` answers once notified, so a caller's next ping can get here with
                    // the notice already sent: answered, it would take a daemon on its way out for
                    // a live one and start none. Unanswered, it starts the next.
                    tokio::select! {
                        biased;
                        _ = daemon.shutdown.notified() => break,
                        _ = std::future::ready(()) => {}
                    }
                    // Subscribe here, not in the task, so a connection accepted
                    // just before shutdown cannot miss the shutdown event.
                    conns.spawn(connection(stream, daemon.events.subscribe(), daemon.clone()));
                }
                Err(e) => eprintln!("accept: {e}"),
            },
            _ = daemon.shutdown.notified() => break,
        }
    }
    drop(listener);
    let _ = daemon.events.send(json!({ "event": "shutdown" }));
    let _ = tokio::time::timeout(Duration::from_secs(2), conns.join_all()).await;
}

pub(super) async fn connection(
    mut stream: Stream,
    mut events: Receiver<Value>,
    daemon: Arc<Daemon>,
) {
    if os::ipc::greet(&mut stream).await.is_err() {
        return;
    }
    // `None` when the OS will not say: person-only ops then refuse.
    let peer_pid = os::ipc::peer_pid(&stream).ok();
    let (read, mut write) = os::ipc::split(stream);
    let mut lines = BufReader::new(read).lines();
    let mut subscribed = false;
    loop {
        let (frame, last) = tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => (Some(json!(handle(&line, &daemon, &mut subscribed, &mut lines, peer_pid).await)), false),
                _ => return,
            },
            event = events.recv() => match event {
                Ok(event) => {
                    let last = event["event"] == "shutdown";
                    (subscribed.then_some(event), last)
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            },
        };
        if let Some(frame) = frame {
            if write
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
        if last {
            return;
        }
    }
}

async fn handle(
    line: &str,
    daemon: &Arc<Daemon>,
    subscribed: &mut bool,
    peer: &mut Lines<BufReader<ReadHalf>>,
    peer_pid: Option<u32>,
) -> Response {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Response::err(0, BAD_REQUEST);
    };
    let id = value["id"].as_u64().unwrap_or(0);
    let Ok(req) = serde_json::from_value::<Request>(value) else {
        return Response::err(id, BAD_REQUEST);
    };
    match req.op.as_str() {
        "subscribe" => {
            *subscribed = true;
            Response::ok(id, json!({}))
        }
        "inbox" => inbox(id, &req.body, daemon, peer, Caller(peer_pid)).await,
        op => self::op(id, op, &req.body, daemon, Caller(peer_pid)).await,
    }
}

/// Who an op comes from: a socket connection, by its peer's pid (`None` when the OS will not
/// say).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller(pub Option<u32>);

impl Caller {
    /// Whether a person asked: a socket peer with no agent above it.
    pub fn is_person(self) -> bool {
        matches!(self, Caller(Some(pid)) if super::net_ops::person_only(pid))
    }

    /// Who is asking, for the ops an agent may also run: `local` for a person, else the agent
    /// session above the socket peer (`<member>/<handle>`, `agent` before it registers). `None`
    /// for a caller that cannot be resolved (no pid, a failed lookup).
    pub fn actor(self, store: &crate::store::Store) -> Option<String> {
        let Caller(Some(pid)) = self else {
            return None;
        };
        if super::net_ops::person_only(pid) {
            return Some("local".into());
        }
        super::net_ops::agent_session(store, pid)
    }
}

/// The fields of an `inbox` record an agent (MCP `check_inbox`) is handed.
pub const INBOX_RECORD: [&str; 17] = [
    "id",
    "request_id",
    "thread",
    "from",
    "label",
    "person",
    "person_verified",
    "computer",
    "text",
    "framed",
    "sent_at",
    "kind",
    "reply_to",
    "status",
    "reason",
    "done_when",
    "deadline_at",
];

/// `v` (an `inbox` record from `records`) cut to `INBOX_RECORD`.
pub fn inbox_record(v: &Value) -> Value {
    INBOX_RECORD
        .iter()
        .map(|k| (k.to_string(), v[k].clone()))
        .collect()
}

/// (tests) Milliseconds the daemon holds each `capture.*` op before doing it; debug builds only.
const CAPTURE_DELAY_ENV: &str = "LIGHTBULB_CONNECT_DEBUG_CAPTURE_DELAY_MS";

/// One op, from `caller`: every person-only op refuses without a person.
pub async fn op(id: u64, op: &str, body: &Value, daemon: &Arc<Daemon>, caller: Caller) -> Response {
    // A person only, asked only when needed: it walks the peer's process tree.
    let for_a_person = || caller.is_person();
    match op {
        "ping" => Response::ok(id, json!({})),
        "inbox.peek" | "inbox.ack" => peek_or_ack(id, op, body, daemon, caller).await,
        "status" => {
            // Before the team lock: `live_sessions` takes it.
            let sessions = live_count(daemon);
            let t = daemon.team.lock().unwrap();
            let me = &daemon.identity.key;
            let members = &t.roster.members;
            let total = members.keys().filter(|k| *k != me).count();
            let ours = daemon.peers.knobs().protocol;
            let (online, direct, outdated) = daemon.peers.status();
            let relay = daemon.peers.relay_status();
            // `<computer> needs an update (protocol <theirs>, yours <ours>)`
            let needs_update: Vec<String> = outdated
                .into_iter()
                .filter_map(|(k, theirs)| {
                    let computer = &members.get(&k)?.computer;
                    Some(format!(
                        "{computer} needs an update (protocol {theirs}, yours {ours})"
                    ))
                })
                .collect();
            Response::ok(
                id,
                json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "protocol": ours,
                    // The socket API's version (`docs/socket.md`): 1 until a breaking change.
                    "api": 1,
                    "member_key_short": daemon.identity.short,
                    "team": { "id": t.roster.team_id, "name": t.roster.team_name },
                    "sessions": sessions,
                    "peers": { "online": online, "direct": direct, "total": total },
                    "relay": relay,
                    "port": daemon.peers.port.get(),
                    // Local discovery: "on", "off" (`config.lan`) or "blocked" (macOS).
                    "lan": daemon.peers.lan_status(),
                    "needs_update": needs_update,
                    "dropped": dropped(daemon),
                }),
            )
        }
        // `person {}` -> `{person}`: whether a person asks (`setup` checks before it changes anything).
        "person" => Response::ok(id, json!({ "person": for_a_person() })),
        "shutdown" if !for_a_person() => refused(id, "not_a_person"),
        "shutdown" => {
            daemon.shutdown.notify_one();
            Response::ok(id, json!({}))
        }
        "register" if body.get("session").is_none() => register_app(id, body, daemon, caller),
        "register" => register(id, body, daemon, caller),
        // `sessions {handle?, headless?}`: `headless` adds the runs no list shows, for telling who
        // is calling; with a handle, the live session of it (`not_found` when none
        // is; `bad_request` for a string that is no handle, which is a name).
        "sessions" => match body["handle"].as_str() {
            None => {
                let live = if body["headless"] == true {
                    live_sessions(daemon)
                } else {
                    listed_sessions(daemon)
                };
                // A row that ended yet is seen live again (no hook said so) is shown live.
                let ended: Vec<Value> = ended_sessions(daemon)
                    .iter()
                    .filter(|(r, _)| live.iter().all(|s| s.key.0 != r.key))
                    .take(presence::MAX)
                    .map(|(r, hidden)| ended_json(r, *hidden))
                    .collect();
                Response::ok(id, json!({ "sessions": live, "ended": ended }))
            }
            Some(h) if !is_handle(h) => Response::err(id, BAD_REQUEST),
            Some(h) => match live_sessions(daemon)
                .into_iter()
                .find(|s| s.handle.as_deref() == Some(h))
            {
                Some(s) => Response::ok(id, json!({ "sessions": [s] })),
                None => Response::err(id, NOT_FOUND),
            },
        },
        "end" => match body["key"].as_str() {
            Some(key) => end(id, key, body, daemon, caller),
            None => Response::err(id, BAD_REQUEST),
        },
        // Hops restart at a person: an agent may not speak as one.
        "send" if body["from"].as_str().is_some_and(mail::is_person) && !caller.is_person() => {
            refused(id, "not_a_person")
        }
        // Files come only from a person, staged before anything is locked.
        "send" if !body["files"].is_null() && !caller.is_person() => refused(id, "not_a_person"),
        "send" => {
            let staged = match stage_files(id, body, daemon).await {
                Ok(s) => s,
                Err(r) => return r,
            };
            match send(id, body, daemon, caller, staged) {
                Ok((from, r)) => {
                    let r = finish(daemon, &from, r, body["wait"] == true).await;
                    Response::ok(id, json!({ "receipt": r }))
                }
                Err(r) => r,
            }
        }
        "receipt" => match (body["from"].as_str(), body["request_id"].as_str()) {
            (Some(from), Some(rid)) => {
                let from = Key(from.into());
                let (got, kind) = {
                    let store = daemon.store.lock().unwrap();
                    (
                        mail::receipt(&store, &from, rid),
                        store.kind_of(&from.0, rid).ok().flatten(),
                    )
                };
                match got {
                    Ok(Some(r)) => {
                        let r = finish(daemon, &from, r, false).await;
                        Response::ok(id, json!({ "receipt": r, "kind": kind }))
                    }
                    Ok(None) => Response::err(id, NOT_FOUND),
                    Err(_) => Response::err(id, INTERNAL),
                }
            }
            _ => Response::err(id, BAD_REQUEST),
        },
        // Reads every session's transcript (never its folder): off the async threads.
        "directory" => {
            let (d, q) = (daemon.clone(), body["query"].as_str().map(String::from));
            match tokio::task::spawn_blocking(move || presence::directory(&d, q.as_deref())).await {
                Ok(v) => Response::ok(id, v),
                Err(_) => Response::err(id, INTERNAL),
            }
        }
        // An agent fed a hostile link must not move this computer into another network: on
        // macOS and Windows its person confirms (`admission::join`). A caller that cannot be
        // traced (a sandboxed agent) counts as an agent. The threat is a hosted page driving the
        // desktop app, which Linux does not have: there the signed invite is the approval.
        "team.join" => {
            let agent = os::ASKS_BEFORE_JOIN && !caller.is_person();
            crate::admission::join(id, body, daemon, agent).await
        }
        // `mark_read {key}` -> `{}`: `key`'s session took a step (an MCP tool call), so the mail
        // delivered to it before now has been seen. Only a peer that `owns` the key may say so.
        "mark_read" => match body["key"].as_str() {
            Some(key) => {
                if let Some(r) = deny_unless_owns(id, daemon, caller, None, key) {
                    return r;
                }
                match mail::mark_read_for(&daemon.store.lock().unwrap(), &Key(key.into()), now()) {
                    Ok(()) => {
                        daemon.peers.outbox.notify_one();
                        Response::ok(id, json!({}))
                    }
                    Err(_) => Response::err(id, INTERNAL),
                }
            }
            None => Response::err(id, BAD_REQUEST),
        },
        // `unread {key}` -> `{unread}`: how many messages wait for `key`; takes nothing.
        "unread" => match body["key"].as_str() {
            Some(key) => match mail::unread(&daemon.store.lock().unwrap(), &Key(key.into()), now())
            {
                Ok(n) => Response::ok(id, json!({ "unread": n })),
                Err(_) => Response::err(id, INTERNAL),
            },
            None => Response::err(id, BAD_REQUEST),
        },
        "sessions.turns" => sessions_turns(id, body, daemon, for_a_person()),
        "capture.session_start"
        | "capture.tool_call"
        | "capture.turn"
        | "capture.stop"
        | "capture.session_end"
        | "sessions.list"
        | "sessions.show"
        | "sessions.forget"
        | "sessions.export" => {
            // Debug builds only: a daemon slow to answer capture writes (tests).
            let slow =
                crate::cli::test_env(CAPTURE_DELAY_ENV).and_then(|v| v.to_str()?.parse().ok());
            if let Some(ms) = slow.filter(|_| op.starts_with("capture.")) {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            // Asked only for `sessions.*`: the walk of the peer's process tree is slower than
            // the hook waits for a capture write.
            let person = op.starts_with("sessions.") && for_a_person();
            let r = capture_op(id, op, body, daemon, person);
            // A Stop kicks it only when it carried a reply to embed.
            if op == "capture.turn" || (op == "capture.stop" && body["text"].is_string()) {
                embed_missing(daemon);
            }
            r
        }
        "memory.remember" => memory_remember(id, body, daemon),
        "assignments.guard" => assignments_guard(id, body, daemon, caller),
        "memory.recall" => memory_recall(id, body, daemon),
        #[cfg(feature = "bench")]
        "bench.ingest_turns" => bench_ingest_turns(id, body, daemon),
        #[cfg(feature = "bench")]
        "bench.settle" => bench_settle(id, daemon),
        // Takes the team lock and no store lock; `memory_manage` reads the team first.
        "memory.team" => memory_team(id, body, daemon, for_a_person()),
        "memory.list" | "memory.show" | "memory.forget" | "memory.share" | "memory.last"
        | "memory.export" => memory_manage(id, op, body, daemon, for_a_person()),
        "team.leave" => super::net_ops::leave(id, daemon, for_a_person()).await,
        "holds" | "hold.get" | "hold.answer" => crate::holds::op(id, op, body, daemon, caller),
        "workers.list" | "workers.show" | "workers.stop" | "workers.off" | "workers.policy" => {
            crate::workers::op(id, op, body, daemon, caller)
        }
        // A link lets whoever holds it in, so an agent gets one only once its person pressed
        // Invite (`admission::invite_confirmed`); with no dialog, no.
        "team.invite" => {
            let actor = caller.actor(&daemon.store.lock().unwrap());
            let Some(actor) = actor else {
                return refused(id, "not_a_person"); // it cannot be traced
            };
            let agent = Some(actor).filter(|a| a != "local");
            if let Some(agent) = &agent {
                if !crate::admission::invite_confirmed(daemon, agent).await {
                    return refused(id, "not_a_person");
                }
            }
            let mut r = super::net_ops::handle(id, op, body, daemon, caller, agent);
            if r.ok {
                crate::code::offer(daemon, &mut r.body).await;
            }
            r
        }
        op => super::net_ops::handle(id, op, body, daemon, caller, None),
    }
}

fn fact_json(f: &crate::memory::Fact) -> Value {
    json!({
        "id": f.id, "subject": f.subject, "value": f.value, "kind": f.kind, "scope": f.scope,
        "author": f.author, "when": f.when,
        "status": format!("{:?}", f.status).to_lowercase(),
        "history": f.history.iter().map(|(id, v, w)| json!({"id": id, "value": v, "when": w})).collect::<Vec<_>>(),
    })
}

/// `memory.remember {subject, fact, kind, scope?, replaces?, when?, session?}` ->
/// `{stored, entry_id?, neighbours, refused?}`: stores a signed entry, with the harness and repo
/// of `session` (an MCP caller's key) as its source. `neighbours` are the current facts on the
/// subject from before this one. A secret or an oversize entry is `stored: false` with `refused`.
fn memory_remember(id: u64, body: &Value, daemon: &Arc<Daemon>) -> Response {
    use crate::memory::{self, Kind, Op, Scope, Source, Status};
    let (Some(subject), Some(fact), Ok(kind)) = (
        body["subject"].as_str(),
        body["fact"].as_str(),
        serde_json::from_value::<Kind>(body["kind"].clone()),
    ) else {
        return Response::err(id, BAD_REQUEST);
    };
    let scope = match body.get("scope") {
        None | Some(Value::Null) => Ok(Scope::Me),
        Some(v) => serde_json::from_value(v.clone()),
    };
    let replaces: Result<Vec<String>, _> = match body.get("replaces") {
        None | Some(Value::Null) => Ok(vec![]),
        Some(v) => serde_json::from_value(v.clone()),
    };
    let (Ok(scope), Ok(replaces)) = (scope, replaces) else {
        return Response::err(id, BAD_REQUEST);
    };
    if subject.trim().is_empty() {
        return refused(id, "no_subject");
    }
    if scope == Scope::Team && !daemon.team.lock().unwrap().config.memory_team {
        return Response::ok(id, json!({ "stored": false, "refused": "team_off" }));
    }
    let session = body["session"].as_str().map(String::from);
    let found = session
        .as_deref()
        .and_then(|k| live_sessions(daemon).into_iter().find(|s| s.key.0 == k));
    let source = Source {
        harness: found
            .as_ref()
            .map_or("unknown".into(), |s| crate::frame::agent_name(&s.provider)),
        repo: found.and_then(|s| s.repo),
        session,
        on_behalf_of: None,
        shared_from: None,
    };
    let op = Op::Remember {
        subject: subject.into(),
        fact: fact.into(),
        kind,
        scope,
        when: body["when"].as_i64(),
        source,
        replaces,
    };
    let store = daemon.store.lock().unwrap();
    let neighbours: Vec<Value> = memory::search(&store, subject, 5)
        .unwrap_or_default()
        .iter()
        .filter(|f| f.status != Status::Replaced)
        .map(fact_json)
        .collect();
    match memory::remember(&store, &daemon.identity, op, now() as i64) {
        Ok(e) => Response::ok(
            id,
            json!({ "stored": true, "entry_id": e.id, "neighbours": neighbours }),
        ),
        Err(e) => {
            let reason = e.to_string();
            if reason.starts_with("secret:") || reason == "too_long" {
                Response::ok(
                    id,
                    json!({ "stored": false, "refused": reason, "neighbours": neighbours }),
                )
            } else {
                Response::err(id, INTERNAL)
            }
        }
    }
}

/// `{tool, args, duration_ms?, ok?}` recorded for session `sid`; whether it was.
fn tool_call(store: &crate::store::Store, sid: &str, b: &Value) -> crate::Result<bool> {
    let Some(tool) = b["tool"].as_str() else {
        return Err("bad".into());
    };
    crate::capture::record_tool_call(
        store,
        sid,
        tool,
        b["args"].as_str().unwrap_or_default(),
        b["duration_ms"].as_i64(),
        b["ok"].as_bool().unwrap_or(true),
    )
}

/// Local capture. The hooks send `capture.session_start {harness, conversation, cwd, repo?,
/// branch?}`, `capture.tool_call {harness, conversation, tool, args, duration_ms?, ok?, cwd?,
/// repo?, branch?}` (which opens a session that has no row),
/// `capture.turn {harness, conversation, role, text}` -> `{stored}`,
/// `capture.stop {harness, conversation, prompt_tokens?, completion_tokens?, text?, key?}` ->
/// `{nudge}` (the reply `text` kept as the assistant's turn; `Store::nudge`, asked only with
/// `key`) and
/// `capture.session_end {harness, conversation, prompt_tokens?, completion_tokens?}` -> `{stored}`. A person reads and deletes:
/// `sessions.list` -> `{sessions}`, `sessions.show {session}` -> `{session, tool_calls}`,
/// `sessions.forget {session}` -> `{}`, `sessions.export` -> `{sessions: [{..., tool_calls}]}`.
fn capture_op(id: u64, op: &str, body: &Value, daemon: &Arc<Daemon>, person: bool) -> Response {
    use crate::capture;
    let bad = Response::err(id, BAD_REQUEST);
    let who = |b: &Value| match (b["harness"].as_str(), b["conversation"].as_str()) {
        (Some(h), Some(c)) if !h.is_empty() && !c.is_empty() => Some(format!("{h}:{c}")),
        _ => None,
    };
    // Team before store, never the other way round.
    let (computer, hidden) = {
        let t = daemon.team.lock().unwrap();
        let cwd = body["cwd"].as_str();
        (
            t.config.computer.clone(),
            cwd.is_some_and(|c| presence::hidden(&t.off, c)),
        )
    };
    let store = daemon.store.lock().unwrap();
    // From the file each time: `sessions turns off` reaches a running service.
    let turn = |store: &crate::store::Store, sid: &str, role: &str, text: &str| {
        let on = crate::config::Config::load(&daemon.dir).is_ok_and(|c| c.capture_turns);
        crate::Result::Ok(on && capture::record_turn(store, sid, role, text, now() as i64)?)
    };
    // Opens session `sid` from `body`'s cwd, repo and branch; whether it was (a cwd, not in
    // a hidden folder, and new).
    let start = |sid: &str| -> crate::Result<bool> {
        let Some(cwd) = body["cwd"].as_str() else {
            return Ok(false);
        };
        let row = capture::SessionRow {
            id: sid.into(),
            harness: body["harness"].as_str().unwrap_or_default().into(),
            computer: computer.clone(),
            repo: body["repo"].as_str().map(String::from),
            branch: body["branch"].as_str().map(String::from),
            started: now() as i64,
            ended: None,
            prompt_tokens: None,
            completion_tokens: None,
        };
        Ok(!hidden && capture::start_session(&store, &row, cwd)?)
    };
    let r: crate::Result<Value> = (|| match op {
        "capture.session_start" => {
            let (Some(sid), Some(_)) = (who(body), body["cwd"].as_str()) else {
                return Err("bad".into());
            };
            Ok(json!({ "stored": start(&sid)? }))
        }
        "capture.tool_call" => {
            let Some(sid) = who(body) else {
                return Err("bad".into());
            };
            // A session running before capture existed has no row: this call (which carries
            // `cwd`, `repo` and `branch`) opens it, in the one request, so a hook that has
            // stopped waiting never loses the call.
            let stored =
                tool_call(&store, &sid, body)? || (start(&sid)? && tool_call(&store, &sid, body)?);
            Ok(json!({ "stored": stored }))
        }
        "capture.turn" => {
            let (Some(sid), Some(role), Some(text)) =
                (who(body), body["role"].as_str(), body["text"].as_str())
            else {
                return Err("bad".into());
            };
            Ok(json!({ "stored": turn(&store, &sid, role, text)? }))
        }
        "capture.stop" => {
            let Some(sid) = who(body) else {
                return Err("bad".into());
            };
            // One commit: the hook waits 250 ms for this answer.
            let tx = store.begin()?;
            capture::set_tokens(
                &store,
                &sid,
                body["prompt_tokens"].as_i64(),
                body["completion_tokens"].as_i64(),
            )?;
            // The reply, if any: a turn that fails never costs the Stop its tokens or nudge.
            if let Some(text) = body["text"].as_str() {
                let _ = turn(&store, &sid, "assistant", text);
            }
            // But a disk error can end the transaction there, the tokens with it: then no nudge is
            // spent, and the Stop fails whole. (A commit for the turn alone could outlast the hook.)
            if store.conn().is_autocommit() {
                return Err("the Stop could not be written".into());
            }
            // `key`: the hook can hand the agent a nudge on this Stop. One that fails is none: the
            // reply and the tokens are kept, unless it ended the transaction (the commit fails).
            let nudge = match body["key"].as_str() {
                Some(key) => store.nudge(&sid, key, now() as i64).unwrap_or(false),
                None => false,
            };
            tx.commit()?;
            Ok(json!({ "nudge": nudge }))
        }
        "capture.session_end" => {
            let Some(sid) = who(body) else {
                return Err("bad".into());
            };
            // The hook's one call at the end carries the transcript's totals, when it had any.
            let tokens = (
                body["prompt_tokens"].as_i64(),
                body["completion_tokens"].as_i64(),
            );
            capture::set_tokens(&store, &sid, tokens.0, tokens.1)?;
            capture::end_session(&store, &sid, now() as i64)?;
            Ok(json!({}))
        }
        _ if !person => Err("not_a_person".into()),
        "sessions.list" => Ok(json!({ "sessions": capture::sessions_since(&store, -1)? })),
        "sessions.show" | "sessions.forget" => {
            let Some(s) = capture::find(&store, body["session"].as_str().unwrap_or_default())?
            else {
                return Err("not_found".into());
            };
            if op == "sessions.forget" {
                capture::forget(&store, &s.id)?;
                return Ok(json!({}));
            }
            Ok(
                json!({ "session": s, "tool_calls": capture::tool_calls(&store, &s.id, true)?,
                "turns": capture::turns(&store, &s.id)? }),
            )
        }
        _ => {
            let mut all = vec![];
            for s in capture::sessions_since(&store, -1)? {
                let mut j = serde_json::to_value(&s)?;
                j["tool_calls"] = serde_json::to_value(capture::tool_calls(&store, &s.id, true)?)?;
                all.push(j);
            }
            Ok(json!({ "sessions": all }))
        }
    })();
    match r {
        Ok(v) => Response::ok(id, v),
        Err(e) if e.to_string() == "bad" => bad,
        Err(e) if e.to_string() == "not_a_person" => refused(id, "not_a_person"),
        Err(e) if e.to_string() == "not_found" => Response::err(id, NOT_FOUND),
        Err(e) if e.to_string() == "ambiguous" => Response::err(id, "ambiguous"),
        Err(_) => Response::err(id, INTERNAL),
    }
}

/// `memory.recall {question, budget_chars?, repo?, session?}` -> `{page, facts, turns}`: what the
/// team holds that matches `question` (all of it when empty, or only `repo`'s, team facts first),
/// as the page an agent reads and as facts, and up to 5 of this computer's own turns that match a
/// question (never for an empty one), only `repo`'s when it is given. With `repo` and `session` (a session-start hook) the page is kept
/// for `memory last`.
fn memory_recall(id: u64, body: &Value, daemon: &Arc<Daemon>) -> Response {
    use crate::memory::{self, Status};
    let Some(q) = body["question"].as_str() else {
        return Response::err(id, BAD_REQUEST);
    };
    // The start block keeps its 1,600 characters. A question's page is the benchmark's:
    // `memory::trim_evidence` is its only cutter, and the page holds every result it kept, each
    // with its line's author and date (so `counts` are the page's lines).
    let asked = !q.trim().is_empty();
    let budget = body["budget_chars"]
        .as_u64()
        .map_or(if asked { usize::MAX } else { 1_600 }, |b| b as usize);
    let as_of = bench_as_of(body);
    let names = member_names(daemon);
    // From the file, before the lock: `sessions turns off` also stops recall using the turns
    // already stored (they stay for `sessions show` and `sessions forget`).
    let turns_on = crate::config::Config::load(&daemon.dir).is_ok_and(|c| c.capture_turns);
    let store = daemon.store.lock().unwrap();
    let found = if q.trim().is_empty() {
        let repo = body["repo"].as_str();
        memory::facts(&store, None, repo).map(|mut f| {
            if repo.is_some() {
                f.sort_by_key(|f| f.scope != memory::Scope::Team);
            }
            f
        })
    } else {
        memory::search_as_of(&store, q, 50, as_of)
    };
    let Ok(mut facts) = found else {
        return Response::err(id, INTERNAL);
    };
    facts.retain(|f| f.status != Status::Replaced);
    // The session-start block (an empty question) never carries turns.
    let turns = if q.trim().is_empty() || !turns_on {
        Ok(Vec::new())
    } else {
        crate::capture::search_turns(&store, q, body["repo"].as_str(), 50, as_of)
    };
    let Ok(mut turns) = turns else {
        return Response::err(id, INTERNAL);
    };
    if asked {
        memory::trim_evidence(&mut facts, &mut turns);
    }
    // The start block caps one subject's lines; a question's page is governed by its trim.
    let per_subject = if asked {
        usize::MAX
    } else {
        memory::START_LINES_PER_SUBJECT
    };
    let page = memory::page(&store, &facts, &turns, &names, budget, per_subject);
    let block = memory::block(&page);
    // Only the start block is kept: an agent's `recall` carries its repo and session too.
    if let (Some(_), Some(session), false, true) = (
        body["repo"].as_str(),
        body["session"].as_str(),
        block.is_empty(),
        q.trim().is_empty(),
    ) {
        let _ = store.set_memory_last(session, &block, now() as i64);
    }
    let mut out = json!({ "page": page, "block": block, "facts": facts.iter().map(fact_json).collect::<Vec<_>>(), "turns": turns });
    if let Some(t) = as_of {
        out["as_of"] = t.into();
    }
    Response::ok(id, out)
}

/// `memory.recall`'s benchmark knob, `as_of` (unix seconds): read only in a `bench` build;
/// a release recalls as of now.
#[cfg(feature = "bench")]
fn bench_as_of(body: &Value) -> Option<i64> {
    body["as_of"].as_i64()
}

#[cfg(not(feature = "bench"))]
fn bench_as_of(_: &Value) -> Option<i64> {
    None
}

/// `bench.ingest_turns {session, turns: [{role, text, at}]}` -> `{stored}`: a benchmark's turns,
/// in order, at the times the dataset gives (unix seconds), through `capture::record_turn`.
#[cfg(feature = "bench")]
fn bench_ingest_turns(id: u64, body: &Value, daemon: &Arc<Daemon>) -> Response {
    use crate::capture::{record_turn, start_session, SessionRow};
    let (Some(session), Some(turns)) = (body["session"].as_str(), body["turns"].as_array()) else {
        return Response::err(id, BAD_REQUEST);
    };
    let store = daemon.store.lock().unwrap();
    let row = SessionRow {
        id: session.into(),
        harness: "bench".into(),
        computer: "bench".into(),
        repo: None,
        branch: None,
        started: turns.first().and_then(|t| t["at"].as_i64()).unwrap_or(0),
        ended: None,
        prompt_tokens: None,
        completion_tokens: None,
    };
    if start_session(&store, &row, "/bench").is_err() {
        return Response::err(id, INTERNAL);
    }
    let mut stored = 0;
    for t in turns {
        let (Some(role), Some(text), Some(at)) =
            (t["role"].as_str(), t["text"].as_str(), t["at"].as_i64())
        else {
            return Response::err(id, BAD_REQUEST);
        };
        match record_turn(&store, session, role, text, at) {
            Ok(true) => stored += 1,
            Ok(false) => {}
            Err(_) => return Response::err(id, INTERNAL),
        }
    }
    Response::ok(id, json!({ "stored": stored }))
}

/// `bench.settle` -> `{embedded}`: embeds every entry and turn still without a vector, before
/// answering, so a benchmark's questions see all of it.
#[cfg(feature = "bench")]
fn bench_settle(id: u64, daemon: &Arc<Daemon>) -> Response {
    let mut embedded = 0;
    loop {
        match crate::memory::embed_missing(&daemon.store.lock().unwrap(), 200) {
            Ok(0) => break,
            Ok(n) => embedded += n,
            Err(_) => return Response::err(id, INTERNAL),
        }
    }
    Response::ok(id, json!({ "embedded": embedded }))
}

/// Member key -> the name shown for it.
fn member_names(daemon: &Daemon) -> std::collections::HashMap<String, String> {
    daemon
        .team
        .lock()
        .unwrap()
        .roster
        .members
        .values()
        .map(|m| (m.key.clone(), m.name.clone()))
        .collect()
}

/// Embeds what has no vector yet (turns, and memory entries, received ones too) in the
/// background, taking the store lock only to read and to write. Run after each turn and by the
/// housekeeping loop every minute; one pass at a time, a kick during a pass is dropped.
pub(crate) fn embed_missing(daemon: &Arc<Daemon>) {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering::SeqCst;
    if RUNNING.swap(true, SeqCst) {
        return; // what a pass misses, the next minute's picks up
    }
    /// Clears `RUNNING` however the pass ends, a panic included.
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.store(false, SeqCst);
        }
    }
    let d = daemon.clone();
    tokio::task::spawn_blocking(move || {
        let _done = Done;
        let lock = || d.store.lock().unwrap();
        if let Err(e) = crate::memory::embed_missing_with(lock, 200) {
            eprintln!("embed: {e}");
        }
    });
}

/// `sessions.turns {on}` -> `{}`: a person keeps or stops keeping their prompts and replies.
fn sessions_turns(id: u64, body: &Value, daemon: &Arc<Daemon>, person: bool) -> Response {
    if !person {
        return refused(id, "not_a_person");
    }
    let Some(on) = body["on"].as_bool() else {
        return Response::err(id, BAD_REQUEST);
    };
    match crate::config::Config::set(&daemon.dir, "capture_turns", &on.to_string()) {
        Ok(()) => Response::ok(id, json!({})),
        Err(_) => Response::err(id, INTERNAL),
    }
}

/// `memory.team {on}` -> `{}`: a person turns team memory on or off.
fn memory_team(id: u64, body: &Value, daemon: &Arc<Daemon>, person: bool) -> Response {
    if !person {
        return refused(id, "not_a_person");
    }
    let Some(on) = body["on"].as_bool() else {
        return Response::err(id, BAD_REQUEST);
    };
    match crate::config::Config::set(&daemon.dir, "memory_team", &on.to_string())
        .and_then(|_| super::net_ops::reload(daemon))
    {
        Ok(_) => Response::ok(id, json!({})),
        Err(_) => Response::err(id, INTERNAL),
    }
}

/// The `memory.*` ops a person manages memory with: `list {scope?, repo?}` -> `{facts}`;
/// `show {entry}` -> `{fact, source}`; `forget {entry}` -> `{}`; `share {entry}` -> `{entry_id}`;
/// `last {session?}` -> `{block}`; `export` -> `{entries}`. `entry` is an entry id or its first
/// six or more digits. Authors are member names where the roster knows them.
fn memory_manage(id: u64, op: &str, body: &Value, daemon: &Arc<Daemon>, person: bool) -> Response {
    use crate::memory::{self, Op, Scope};
    let names = member_names(daemon);
    let who = |k: &str| {
        names
            .get(k)
            .cloned()
            .unwrap_or_else(|| k.chars().take(12).collect())
    };
    let shown = |f: &memory::Fact| {
        let mut j = fact_json(f);
        j["author"] = who(&f.author).into();
        j
    };
    let bad = |c: &str| Response::err(id, c);
    // Before the store lock: team then store is the order everywhere else.
    let memory_team = daemon.team.lock().unwrap().config.memory_team;
    let store = daemon.store.lock().unwrap();
    let entry = || match body["entry"].as_str() {
        Some(i) => memory::entry(&store, i)
            .map_err(|_| bad(INTERNAL))
            .and_then(|e| e.ok_or_else(|| bad(NOT_FOUND))),
        None => Err(bad(BAD_REQUEST)),
    };
    if !person && matches!(op, "memory.forget" | "memory.share") {
        return refused(id, "not_a_person");
    }
    let r: Result<Value, Response> = (|| match op {
        "memory.list" => {
            let scope = match body["scope"].as_str() {
                None => None,
                Some("me") => Some(Scope::Me),
                Some("team") => Some(Scope::Team),
                Some(_) => return Err(bad(BAD_REQUEST)),
            };
            let f =
                memory::facts(&store, scope, body["repo"].as_str()).map_err(|_| bad(INTERNAL))?;
            Ok(json!({ "facts": f.iter().map(&shown).collect::<Vec<_>>() }))
        }
        "memory.show" => {
            let e = entry()?;
            let f = memory::fact(&store, &e.id)
                .map_err(|_| bad(INTERNAL))?
                .ok_or_else(|| bad(NOT_FOUND))?;
            let Op::Remember { source, .. } = e.op else {
                return Err(bad(NOT_FOUND));
            };
            let mut fact = shown(&f);
            fact["history"] = f
                .history
                .iter()
                .map(|(i, v, w)| json!({"id": i, "value": v, "when": w}))
                .collect();
            Ok(json!({ "fact": fact, "source": source }))
        }
        "memory.forget" => {
            let e = entry()?;
            let op = Op::Forget { target: e.id };
            memory::remember(&store, &daemon.identity, op, now() as i64)
                .map_err(|_| bad(INTERNAL))?;
            daemon.peers.outbox.notify_one();
            Ok(json!({}))
        }
        "memory.share" => {
            if !memory_team {
                return Err(bad("team_off"));
            }
            let e = entry()?;
            let Op::Remember {
                subject,
                fact,
                kind,
                scope: Scope::Me,
                mut source,
                ..
            } = e.op
            else {
                return Err(bad("not_mine"));
            };
            if e.author != daemon.identity.key {
                return Err(bad("not_mine"));
            }
            let current = memory::fact(&store, &e.id)
                .map_err(|_| bad(INTERNAL))?
                .ok_or_else(|| bad(NOT_FOUND))?;
            if current.status == memory::Status::Replaced {
                let newer = memory::facts(&store, None, None)
                    .map_err(|_| bad(INTERNAL))?
                    .into_iter()
                    .find(|f| f.history.iter().any(|(h, _, _)| *h == e.id));
                return Err(Response::err_with(
                    id,
                    "replaced",
                    json!({ "current": newer.map(|f| f.id) }),
                ));
            }
            let shared = memory::entries(&store).map_err(|_| bad(INTERNAL))?;
            if shared.iter().any(|x| {
                matches!(&x.op, Op::Remember { source, .. } if source.shared_from.as_deref() == Some(&e.id))
            }) {
                return Err(bad("already_shared"));
            }
            source.shared_from = Some(e.id);
            let op = Op::Remember {
                subject,
                fact,
                kind,
                scope: Scope::Team,
                when: None,
                source,
                replaces: vec![],
            };
            let n = memory::remember(&store, &daemon.identity, op, now() as i64)
                .map_err(|_| bad(INTERNAL))?;
            Ok(json!({ "entry_id": n.id }))
        }
        "memory.last" => {
            let b = store
                .memory_last(body["session"].as_str())
                .map_err(|_| bad(INTERNAL))?;
            Ok(json!({ "block": b.unwrap_or_default() }))
        }
        _ => Ok(json!({ "entries": memory::entries(&store).map_err(|_| bad(INTERNAL))? })),
    })();
    match r {
        Ok(b) => Response::ok(id, b),
        Err(r) => r,
    }
}

/// A process as `(pid, birth_micros)`.
type Proc = (u32, u64);

/// The optional `caller: {pid, birth_micros}` a hook sends: the agent process it acts for.
/// `Err` when present but malformed.
fn caller(body: &Value) -> Result<Option<Proc>, ()> {
    match body.get("caller") {
        None | Some(Value::Null) => Ok(None),
        Some(c) => match (
            c["pid"].as_u64().and_then(|p| u32::try_from(p).ok()),
            c["birth_micros"].as_u64(),
        ) {
            (Some(p), Some(b)) => Ok(Some((p, b))),
            _ => Err(()),
        },
    }
}

/// The process a stored row names; `Ok(None)` for no row (or one without a process).
fn row_process(store: &store::Store, key: &str) -> rusqlite::Result<Option<Proc>> {
    Ok(store.session(key)?.and_then(|s| {
        Some((
            u32::try_from(s.pid?).ok()?,
            u64::try_from(s.birth_micros?).ok()?,
        ))
    }))
}

/// The process a key belongs to: its stored row's, else (never registered) the Claude
/// session discovered under that key.
fn owner_process(daemon: &Daemon, key: &str) -> rusqlite::Result<Option<Proc>> {
    if let Some(p) = row_process(&daemon.store.lock().unwrap(), key)? {
        return Ok(Some(p));
    }
    Ok(
        sessions::scan_claude(&daemon.claude_home, &daemon.identity.short)
            .into_iter()
            .find(|s| s.key.0 == key)
            .map(|s| (s.pid, s.birth_micros)),
    )
}

/// Whether the socket peer `caller` may act as `key` (send as it, read its inbox, end it).
/// A key under another member's prefix: no. `<me>/terminal` and `<me>/spark`: a person. Any
/// other name (`listen --as`): yes. A session key: yes when nothing alive owns it, else only
/// when its owner is the peer or above it in the peer's process chain.
pub(crate) fn owns(daemon: &Daemon, caller: Caller, key: &str) -> crate::Result<bool> {
    let Some((member, rest)) = sessions::split_addr(key) else {
        return Ok(false);
    };
    if member != daemon.identity.short {
        return Ok(false);
    }
    if rest == "terminal" || rest == spark::ADDRESS {
        return Ok(caller.is_person());
    }
    if sessions::valid_name(rest) {
        return Ok(true);
    }
    let Some((pid, birth)) = owner_process(daemon, key)? else {
        return Ok(true);
    };
    if !sessions::alive(pid, birth) {
        return Ok(true);
    }
    Ok(in_chain(caller, (pid, birth)))
}

/// Whether `p` is the peer or one of its ancestors.
fn in_chain(caller: Caller, p: Proc) -> bool {
    let Caller(Some(pid)) = caller else {
        return false;
    };
    crate::agents::caller::ancestors_from(pid)
        .map_while(Result::ok)
        .any(|(a, _)| (a.pid, a.birth_micros) == p)
}

/// `owns`, after checking the `caller` a body claims: it is never trusted, so one outside the
/// peer's chain is refused (`false`).
fn owns_as_claimed(
    daemon: &Daemon,
    peer: Caller,
    claimed: Option<Proc>,
    key: &str,
) -> crate::Result<bool> {
    if claimed.is_some_and(|c| !in_chain(peer, c)) {
        return Ok(false);
    }
    owns(daemon, peer, key)
}

/// `Some(reply)` when `peer` may not act as `key` (`not_owner`, or `internal` on a store error).
fn deny_unless_owns(
    id: u64,
    daemon: &Daemon,
    peer: Caller,
    claimed: Option<Proc>,
    key: &str,
) -> Option<Response> {
    match owns_as_claimed(daemon, peer, claimed, key) {
        Ok(true) => None,
        Ok(false) => Some(refused(id, "not_owner")),
        Err(_) => Some(Response::err(id, INTERNAL)),
    }
}

pub(crate) fn refused(id: u64, reason: &str) -> Response {
    Response::err_with(id, BAD_REQUEST, json!({ "reason": reason }))
}

/// `assignments.guard {key, caller?}` -> `{block?}`: the Stop hook's question. `block` (what to
/// tell the session) is set only when `key` has open assignments (no result, deadline ahead)
/// and something changed since the last block (a new assignment or a result for one); the
/// answer is given once per change, so a session can end on its second Stop with nothing new.
/// Only the session's own process (the peer or above it, `owns`) may ask, as for `inbox`; a
/// `caller` outside the peer's chain is refused. Network workers off: `{}`.
fn assignments_guard(id: u64, body: &Value, daemon: &Daemon, peer: Caller) -> Response {
    let (Some(key), Ok(claimed)) = (body["key"].as_str(), caller(body)) else {
        return Response::err(id, BAD_REQUEST);
    };
    if !daemon.team.lock().unwrap().config.network_workers {
        return Response::ok(id, json!({}));
    }
    if let Some(r) = deny_unless_owns(id, daemon, peer, claimed, key) {
        return r;
    }
    let now = now() as i64;
    let store = daemon.store.lock().unwrap();
    let Ok((open, latest)) = store.open_assignments(key, now) else {
        return Response::err(id, INTERNAL);
    };
    let Ok(seen) = store.stop_guard_at(key) else {
        return Response::err(id, INTERNAL);
    };
    if open == 0 || latest <= seen {
        return Response::ok(id, json!({}));
    }
    if store.set_stop_guard_at(key, now).is_err() {
        return Response::err(id, INTERNAL);
    }
    Response::ok(
        id,
        json!({ "block": format!("{open} assignment(s) still running: call check_inbox(wait_secs=600) to wait for results, or cancel_assignment the ones you no longer need.") }),
    )
}

/// `end {key, caller?, if_gone?, reason?}` -> `{ended}`: ends the session row (kept, ended);
/// `reason` is `process-exited` (default), `moved-on`, `job-done` or `session-end`;
/// its mail stays for the hold. Only a peer that `owns` the key (the row's process or below
/// it, or nothing alive owns it) may end it; with `if_gone`, also anyone once the row's
/// process is dead. `ended: false` when refused. A `caller` outside the peer's chain is never
/// trusted.
fn end(id: u64, key: &str, body: &Value, daemon: &Daemon, peer: Caller) -> Response {
    let Ok(claimed) = caller(body) else {
        return Response::err(id, BAD_REQUEST);
    };
    let reason = match body["reason"].as_str() {
        None => "process-exited",
        Some(r @ ("process-exited" | "moved-on" | "job-done" | "session-end")) => r,
        Some(_) => return Response::err(id, BAD_REQUEST),
    };
    let if_gone = body["if_gone"] == true;
    // `owns` takes the store lock itself, so it runs outside the lock below.
    let gone = if_gone && {
        let store = daemon.store.lock().unwrap();
        match row_process(&store, key) {
            Ok(r) => !r.is_some_and(|(p, b)| sessions::alive(p, b)),
            Err(_) => return Response::err(id, INTERNAL),
        }
    };
    if !gone {
        match owns_as_claimed(daemon, peer, claimed, key) {
            Ok(true) => {}
            Ok(false) => return Response::ok(id, json!({ "ended": false })),
            Err(_) => return Response::err(id, INTERNAL),
        }
    }
    let row = match daemon.store.lock().unwrap().session(key) {
        Ok(r) => r,
        Err(_) => return Response::err(id, INTERNAL),
    };
    // Off the store lock: a transcript's tail.
    let title = row
        .filter(|r| r.provider == "claude")
        .and_then(|r| doing::title(&daemon.claude_home, &r.cwd, r.conversation.as_deref()?));
    // The row stays, ended, with its reason: its address is kept (`presence`).
    let store = daemon.store.lock().unwrap();
    match store.end_session(key, now() as i64, reason, title.as_deref()) {
        Ok(true) => {
            daemon.presence.notify_one();
            daemon.listing.lock().unwrap().dirty = true;
            Response::ok(id, json!({ "ended": true }))
        }
        Ok(false) => Response::err(id, NOT_FOUND),
        Err(_) => Response::err(id, INTERNAL),
    }
}

#[derive(Deserialize)]
struct Register {
    provider: String,
    conversation: String,
    pid: u32,
    birth_micros: u64,
    cwd: String,
    title: Option<String>,
    status: Option<String>,
    executable: Option<String>,
    repo: Option<String>,
    branch: Option<String>,
    waiting_for: Option<String>,
    headless: Option<bool>,
}

/// `register {app: "spark"}` -> `{key}`: a person's Spark takes `<me>/spark` (the row `inbox`
/// keeps for a name). Person-only; any other `app` is `bad_request`.
fn register_app(id: u64, body: &Value, daemon: &Daemon, caller: Caller) -> Response {
    if body["app"] != crate::spark::ADDRESS {
        return Response::err(id, BAD_REQUEST);
    }
    if !caller.is_person() {
        return refused(id, "not_a_person");
    }
    let key = format!("{}/{}", daemon.identity.short, crate::spark::ADDRESS);
    match put_row(daemon, &daemon.store.lock().unwrap(), &name_row(&key)) {
        Ok(()) => Response::ok(id, json!({ "key": key })),
        Err(_) => Response::err(id, INTERNAL),
    }
}

/// The row a name (`listen --as`, a Spark) holds while in use: no process, no folder.
fn name_row(key: &str) -> store::Session {
    store::Session {
        key: key.into(),
        provider: String::new(),
        conversation: None,
        pid: None,
        birth_micros: None,
        cwd: String::new(),
        title: None,
        status: "idle".into(),
        seen_at: now() as i64,
        executable: None,
        repo: None,
        branch: None,
        handle: None,
        reason: None,
        ended_at: None,
        waiting_for: None,
        headless: false,
    }
}

/// `register {session: {provider, conversation, pid, birth_micros, cwd, title?, status?, waiting_for?, executable?, repo?, branch?, headless?}, caller?}`
/// upserts by key; the daemon supplies the member prefix. A `cwd` under `folders_off` is
/// answered `{key, ignored: true}` and nothing is written. A key whose row names another
/// live process is refused (`bad_request`, reason `owned_by_live_process`). `status` is `idle` (default),
/// `busy` (stored as live) or `waiting` (with `waiting_for`, at most 64 characters, what for); `conversation` is `[A-Za-z0-9._-]{1,128}`. `repo` and `branch` are
/// what the hook read from `cwd`'s `.git` (it has the folder access the person gave the agent).
fn register(id: u64, body: &Value, daemon: &Daemon, peer: Caller) -> Response {
    let Ok(r) = serde_json::from_value::<Register>(body["session"].clone()) else {
        return Response::err(id, BAD_REQUEST);
    };
    let status = match r.status.as_deref() {
        None | Some("idle") => "idle",
        Some("busy") => "live",
        Some("waiting") => "waiting",
        Some(_) => return Response::err(id, BAD_REQUEST),
    };
    if r.waiting_for
        .as_ref()
        .is_some_and(|w| w.chars().count() > 64)
    {
        return Response::err(id, BAD_REQUEST);
    }
    if !sessions::PROVIDERS.contains(&r.provider.as_str()) || !sessions::word(&r.conversation, 128)
    {
        return Response::err(id, BAD_REQUEST);
    }
    let Ok(caller) = caller(body) else {
        return Response::err(id, BAD_REQUEST);
    };
    // A `caller` is never trusted: it must be the peer or above it, else any process could
    // name a live owner and take its key (and with it `owns`).
    if caller.is_some_and(|c| !in_chain(peer, c)) {
        return refused(id, "not_owner");
    }
    let me = caller.unwrap_or((r.pid, r.birth_micros));
    let key = Key::new(&daemon.identity.short, &r.provider, &r.conversation);
    // A folder turned off is not shown to anyone: its sessions are not registered at all, and
    // their key is remembered so a discovery of it (Claude's own file, whose cwd may name the
    // folder another way) is left out too, until a register finds it shown again.
    let hidden = presence::hidden(&daemon.team.lock().unwrap().off, &r.cwd);
    let store = daemon.store.lock().unwrap();
    match store.set_hidden(&key.0, hidden, now() as i64) {
        // Its teammates learn at once (a discovery of it may be on their screens).
        Ok(true) => daemon.presence.notify_one(),
        Ok(false) => {}
        Err(_) => return Response::err(id, INTERNAL),
    }
    if hidden {
        return Response::ok(id, json!({ "key": key, "ignored": true }));
    }
    match row_process(&store, &key.0) {
        Ok(Some(owner)) if owner != me && sessions::alive(owner.0, owner.1) => {
            return refused(id, "owned_by_live_process")
        }
        // Naming the live owner's own pid is no proof either: the peer must be it or below it.
        Ok(Some(owner)) if sessions::alive(owner.0, owner.1) && !in_chain(peer, owner) => {
            return refused(id, "not_owner")
        }
        Ok(_) => {}
        Err(_) => return Response::err(id, INTERNAL),
    }
    // Shown to teammates: plain text, cut to 256 characters, whatever the caller sent. A hook
    // reads them only at a session's start and each prompt: absent, the stored ones stay.
    let clamp = |s: Option<String>| {
        s.map(|s| crate::label::plain(&s, 256))
            .filter(|s| !s.is_empty())
    };
    let reported = ["repo", "branch"]
        .iter()
        .any(|f| body["session"].get(f).is_some());
    // A hook sends a title rarely, and a revived row is still the same conversation.
    let old = store.any_session(&key.0).ok().flatten();
    // Claude's listing has news only when this says something new; a tool call in a busy session
    // does not, and asking costs (`super::current_at`).
    let news = old.as_ref().is_none_or(|o| {
        o.ended_at.is_some() || o.status != status || o.pid != Some(i64::from(r.pid))
    });
    let title = r.title.or(old.as_ref().and_then(|o| o.title.clone()));
    let (repo, branch) = if reported {
        (clamp(r.repo), clamp(r.branch))
    } else {
        old.map_or((None, None), |o| (o.repo, o.branch))
    };
    // A running network worker's hooks register it too: it keeps the title and status its
    // daemon gave it ("<asker>'s worker", busy).
    let worker = crate::holds::is_workers(&store, &key.0);
    let kept = worker
        .then(|| store.session(&key.0).ok().flatten())
        .flatten();
    let (title, status) = match kept {
        Some(o) => (o.title, o.status),
        None => (title, status.into()),
    };
    let row = store::Session {
        key: key.0.clone(),
        provider: r.provider,
        conversation: Some(r.conversation),
        pid: Some(r.pid.into()),
        birth_micros: i64::try_from(r.birth_micros).ok(),
        cwd: r.cwd,
        title,
        status: status.clone(),
        seen_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64),
        executable: r.executable,
        repo,
        branch,
        handle: None,
        reason: None,
        ended_at: None,
        waiting_for: r.waiting_for.filter(|_| status == "waiting"),
        // A network worker runs headless and stays listed: it is found and steered by its row.
        headless: r.headless == Some(true) && !worker,
    };
    // Every hook event registers: mail delivered before it has been seen.
    match put_row(daemon, &store, &row).and_then(|()| mail::mark_read_for(&store, &key, now())) {
        Ok(()) => {
            if news {
                daemon.listing.lock().unwrap().dirty = true;
            }
            // A `read` owed to a sender goes now (`Net::flush_loop`).
            daemon.peers.outbox.notify_one();
            Response::ok(id, json!({ "key": key }))
        }
        Err(_) => Response::err(id, INTERNAL),
    }
}

/// Writes `row`, and wakes the presence sender when that changes what it publishes: a new
/// (or revived) row, or another folder, process, executable, status or title.
fn put_row(daemon: &Daemon, store: &store::Store, row: &store::Session) -> crate::Result<()> {
    let old = store.session(&row.key)?;
    store.put_session(row)?;
    let fields = |r: &store::Session| {
        (
            r.cwd.clone(),
            r.pid,
            r.executable.clone(),
            r.status.clone(),
            r.title.clone(),
            r.repo.clone(),
            r.branch.clone(),
        )
    };
    let same = |o: &store::Session| fields(o) == fields(row);
    if !old.as_ref().is_some_and(same) {
        daemon.presence.notify_one();
    }
    Ok(())
}

/// Registered and discovered sessions; a discovered one gains a row and a row no longer live
/// ends (`record`). A session whose last push failed reads `next_step`: its mail waits for the next step. One
/// under a hidden folder, or marked by a register a hidden folder refused, reads `hidden`.
pub(crate) fn live_sessions(daemon: &Daemon) -> Vec<sessions::Session> {
    let (rows, marked, workers) = {
        let store = daemon.store.lock().unwrap();
        let workers: Vec<String> = (store.workers(true).unwrap_or_default().into_iter())
            .map(|w| w.session)
            .collect();
        // A running worker's row lives with its process, as a headless run's does: a Claude worker
        // is an SDK run, whose pid file would otherwise end the row and leave its tool calls with
        // no session. It stays listed (below).
        let rows: Vec<store::Session> = (store.sessions().unwrap_or_default().into_iter())
            .map(|r| store::Session {
                headless: r.headless || workers.contains(&r.key),
                ..r
            })
            .collect();
        (rows, store.hidden_keys().unwrap_or_default(), workers)
    };
    let off = daemon.team.lock().unwrap().off.clone();
    let listed = super::current_at(daemon);
    let mut all = sessions::all(
        &rows,
        listed.as_ref().map(|(l, at)| (l.as_slice(), *at)),
        &daemon.claude_home,
        &daemon.identity.short,
    );
    for s in all.iter_mut().filter(|s| workers.contains(&s.key.0)) {
        s.headless = false;
    }
    let failed = daemon.push_failed.lock().unwrap();
    for s in &mut all {
        if s.tier == sessions::Tier::Push && failed.contains(&s.key.0) {
            s.tier = sessions::Tier::NextStep;
        }
        s.hidden = marked.contains(&s.key.0) || presence::hidden(&off, &s.cwd);
    }
    drop(failed);
    let hidden = |key: &str, cwd: &str| marked.contains(key) || presence::hidden(&off, cwd);
    let listed = listed.as_ref().map(|(l, _)| l.as_slice());
    record(daemon, &rows, &mut all, listed, &hidden);
    all
}

/// `live_sessions` as a list shows them: no headless run.
pub(crate) fn listed_sessions(daemon: &Daemon) -> Vec<sessions::Session> {
    let mut live = live_sessions(daemon);
    live.retain(|s| !s.headless);
    live
}

/// The most rows of finished jobs written per read of the listing: hundreds of old jobs arrive
/// over a minute or so, not at once.
const JOBS_PER_READ: usize = 200;

/// The one writer of rows from what was seen: a live Claude session with no row gets one, a row
/// `all` no longer finds live ends with its reason and title (its stored one when no transcript
/// has one), and a finished job with no process
/// and no row gets one, ended. Reads transcripts only for rows it ends or creates ended, and
/// outside the store lock.
fn record(
    daemon: &Daemon,
    rows: &[store::Session],
    live: &mut [sessions::Session],
    listed: Option<&[Listed]>,
    hidden: &dyn Fn(&str, &str) -> bool,
) {
    let (home, now) = (&daemon.claude_home, now() as i64);
    if listed.is_some() {
        first_listing_stamp(daemon, now);
    }
    let is_live = |key: &str| live.iter().any(|s| s.key.0 == key);
    let title = |provider: &str, cwd: &str, conversation: &str| {
        (provider == "claude")
            .then(|| doing::title(home, cwd, conversation))
            .flatten()
    };
    let last_written = |cwd: &str, conversation: &str| {
        doing::last_written(home, cwd, conversation).map(|at| at.min(now))
    };
    // Found gone, perhaps long after (the daemon was off): it ended no later than its transcript
    // says, not when this pass got to it.
    let gone: Vec<(&store::Session, &str, i64, Option<String>)> = rows
        .iter()
        .filter(|r| !r.provider.is_empty() && !is_live(&r.key))
        .map(|r| {
            let conversation = r.conversation.as_deref().unwrap_or_default();
            let at = (r.provider == "claude")
                .then(|| last_written(&r.cwd, conversation))
                .flatten();
            (
                r,
                ended_reason(r, listed),
                // No transcript: its last word, so an upgrade never announces it as just ended.
                at.unwrap_or(r.seen_at),
                title(&r.provider, &r.cwd, conversation),
            )
        })
        .collect();
    let jobs = new_ended_jobs(daemon, listed, &is_live, hidden);
    let jobs: Vec<(String, &Listed, i64, Option<String>)> = jobs
        .into_iter()
        .map(|(key, l)| {
            // Claude keeps no end time: its transcript's last write, else its start. Never
            // "just ended" for a job over long before this computer looked.
            let started = (l.started_ms / 1000) as i64;
            let at = last_written(&l.cwd, &l.conversation).unwrap_or(started.min(now));
            if at + (presence::WEEK as i64) < now {
                (key, l, at, None)
            } else {
                let found = title("claude", &l.cwd, &l.conversation);
                (key, l, at, found.or(l.name.clone()))
            }
        })
        .collect();
    let store = daemon.store.lock().unwrap();
    let mut changed = false;
    for s in live.iter_mut() {
        if s.provider != "claude" || s.hidden || store.holds(&s.key.0).unwrap_or(true) {
            continue;
        }
        if store.put_session(&discovered_row(s, now)).is_ok() {
            changed = true;
            s.handle = store
                .session(&s.key.0)
                .ok()
                .flatten()
                .and_then(|r| r.handle);
        }
    }
    // The name Claude's listing or pid file gives it is known only while it is live: kept, so
    // that it outlasts the session with no transcript title to fall back on.
    for s in live.iter() {
        let untitled = rows.iter().any(|r| r.key == s.key.0 && r.title.is_none());
        if let Some(title) = s.title.as_deref().filter(|_| untitled) {
            let _ = store.fill_title(&s.key.0, title);
        }
    }
    for (r, reason, at, title) in &gone {
        // A hook wrote it after `rows` was read: it is the newer word.
        if store.session(&r.key).ok().flatten().as_ref() == Some(*r) {
            changed |= store
                .end_session(&r.key, *at, reason, title.as_deref())
                .unwrap_or(false);
        }
    }
    if !jobs.is_empty() {
        // One transaction: up to `JOBS_PER_READ` rows under the store lock.
        let tx = store.conn().unchecked_transaction();
        for (key, l, at, title) in &jobs {
            changed |= store
                .put_ended_job(key, &l.conversation, &l.cwd, title.as_deref(), *at)
                .unwrap_or(false);
        }
        if let Ok(tx) = tx {
            let _ = tx.commit();
        }
    }
    drop(store);
    if changed {
        daemon.presence.notify_one();
    }
}

/// `jobs_published_after`, set once, at the first read of the listing.
fn first_listing_stamp(daemon: &Daemon, now: i64) {
    let mut team = daemon.team.lock().unwrap();
    if team.config.jobs_published_after == 0 {
        team.config.jobs_published_after = now;
        // Lost, the next start stamps later: its older jobs stay unpublished all the same.
        let _ = crate::config::Config::set(&daemon.dir, "jobs_published_after", &now.to_string());
    }
}

/// Why `r`, no longer live, ended.
fn ended_reason(r: &store::Session, listed: Option<&[Listed]>) -> &'static str {
    let job_done = r.provider == "claude"
        && listed.is_some_and(|l| {
            listing::ended_jobs(l)
                .any(|j| Some(j.conversation.as_str()) == r.conversation.as_deref())
        });
    let alive = || {
        r.pid
            .zip(r.birth_micros)
            .is_some_and(|(p, b)| sessions::alive(p as u32, b as u64))
    };
    if job_done {
        "job-done"
    } else if alive() {
        // The process lives but the harness left the conversation (`/clear`, `/resume`, the
        // agent view).
        "moved-on"
    } else {
        "process-exited"
    }
}

/// The first `JOBS_PER_READ` finished jobs of a read not yet looked at, with their keys, that
/// have no row and may have one. Each read is looked at once.
fn new_ended_jobs<'a>(
    daemon: &Daemon,
    listed: Option<&'a [Listed]>,
    is_live: &dyn Fn(&str) -> bool,
    hidden: &dyn Fn(&str, &str) -> bool,
) -> Vec<(String, &'a Listed)> {
    let Some(listed) = listed else {
        return vec![];
    };
    {
        let mut c = daemon.listing.lock().unwrap();
        if c.recorded == c.at {
            return vec![];
        }
        c.recorded = c.at;
    }
    let store = daemon.store.lock().unwrap();
    listing::ended_jobs(listed)
        .map(|l| {
            (
                Key::new(&daemon.identity.short, "claude", &l.conversation).0,
                l,
            )
        })
        .filter(|(key, l)| {
            !is_live(key) && !hidden(key, &l.cwd) && !store.holds(key).unwrap_or(true)
        })
        .take(JOBS_PER_READ)
        .collect()
}

/// A discovered session's first row. `waiting` is left to the hooks, its one writer: the
/// discovery's own status is laid over the row on every read.
fn discovered_row(s: &sessions::Session, now: i64) -> store::Session {
    store::Session {
        key: s.key.0.clone(),
        provider: s.provider.clone(),
        conversation: Some(s.conversation.clone()),
        pid: Some(s.pid.into()),
        birth_micros: i64::try_from(s.birth_micros).ok(),
        cwd: s.cwd.clone(),
        title: s.title.clone(),
        status: if s.status == sessions::Status::Live {
            "live".into()
        } else {
            "idle".into()
        },
        seen_at: now,
        executable: None,
        repo: None,
        branch: None,
        handle: None,
        reason: None,
        ended_at: None,
        waiting_for: None,
        headless: false,
    }
}

/// The sessions that ended within the week, newest first, each with whether it is kept from
/// teammates (its folder is hidden: `presence::build` leaves it out; its owner still sees it,
/// and can resume it). Rows past it go, except the finished jobs Claude still lists: they stay, unseen, so that they are not
/// born again as just ended.
pub(crate) fn ended_sessions(daemon: &Daemon) -> Vec<(store::Session, bool)> {
    let since = now().saturating_sub(presence::WEEK) as i64;
    let listed = super::current(daemon);
    let off = daemon.team.lock().unwrap().off.clone();
    let store = daemon.store.lock().unwrap();
    let keep = match listed {
        Some(l) => listing::finished(&l)
            .iter()
            .map(|c| Key::new(&daemon.identity.short, "claude", c).0)
            .collect(),
        // No word from the listing (a daemon just started): its jobs wait for one.
        // ponytail: a computer whose Claude is gone for good keeps these rows; each is one
        // small unseen row, purge by age if that ever matters.
        None => store.ended_job_keys().unwrap_or_default(),
    };
    let marked = store.hidden_keys().unwrap_or_default();
    let ended = store.ended_since(since, &keep).unwrap_or_default();
    ended
        .into_iter()
        .filter(|r| r.ended_at.is_some_and(|at| at >= since))
        .map(|r| {
            let hidden = marked.contains(&r.key) || presence::hidden(&off, &r.cwd);
            (r, hidden)
        })
        .collect()
}

/// An ended row as `sessions` answers it, with the owner's resume command.
fn ended_json(r: &store::Session, hidden: bool) -> Value {
    let mut v = json!({
        "status": "ended",
        "key": r.key,
        "provider": r.provider,
        "conversation": r.conversation,
        "cwd": r.cwd,
        "title": r.title,
        "handle": r.handle,
        "repo": r.repo,
        "branch": r.branch,
        "reason": r.reason,
        "ended_at": r.ended_at,
        "resume": r.conversation.as_deref().and_then(|c| sessions::resume(&r.provider, c, &r.cwd)),
    });
    if hidden {
        v["hidden"] = true.into();
    }
    v
}

/// `status`'s `dropped`: frames `from_peer_ok` dropped, by kind.
fn dropped(daemon: &Daemon) -> Value {
    json!(*daemon.peers.dropped.lock().unwrap())
}

/// Whether `s` is a `who` handle: `<provider>-<n>`.
fn is_handle(s: &str) -> bool {
    s.rsplit_once('-')
        .is_some_and(|(p, n)| sessions::PROVIDERS.contains(&p) && n.parse::<u32>().is_ok())
}

fn live_count(daemon: &Daemon) -> usize {
    listed_sessions(daemon).len()
}

/// `m`'s sender as this computer's agents are told it (`label::sender`).
pub(crate) fn sender_label(daemon: &Daemon, m: &store::Message) -> String {
    let from = label::from(&daemon.identity.short, m);
    let declared = presence::declared_agents(daemon).remove(&from);
    let team = daemon.team.lock().unwrap();
    let me = (daemon.identity.key.as_str(), daemon.identity.short.as_str());
    label::sender(&team.roster, me, m, declared.as_deref())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `send {from, to?, text, request_id, reply_to?, kind?}` -> `{receipt}`; a bare `from` name is
/// this member's (`<member>/<name>`), and `to` may be left out
/// only with `reply_to` (the reply goes to the parent's sender). `to` follows
/// `sessions::qualify` (a bare name is this member's; anything else, groups included, is
/// refused with reason `bad_address`). `kind` is one of `mail::KINDS` (`message` by default); an `assign` also takes
/// `done_when`, `deadline_s` (1..=14 400, default 3 600) and `repo`/`branch`, a `result` its
/// `status`/`reason`; a bad `deadline_s` is `bad_request`.
/// Mail for a session here is stored, then pushed into a Claude or Codex session
/// (`super::deliver`) if its tier is `push`; mail under another member's prefix goes to the
/// outbox (`queued`, `where` that member's computer), `not_member` for a prefix no member has.
/// `staged` are its files' refs (`stage_files`); `None`, or files `files::check` refuses for
/// where the message goes, are refused `unsupported`; one no longer in the store is `internal`
/// with reason `file_gone` (send again).
pub(crate) fn send(
    id: u64,
    body: &Value,
    daemon: &Arc<Daemon>,
    caller: Caller,
    staged: Option<Vec<String>>,
) -> Result<(Key, mail::Receipt), Response> {
    let (Some(from), Some(text), Some(rid)) = (
        body["from"].as_str(),
        body["text"].as_str(),
        body["request_id"].as_str(),
    ) else {
        return Err(Response::err(id, BAD_REQUEST));
    };
    let kind = match body.get("kind") {
        None | Some(Value::Null) => "message",
        Some(k) => match k.as_str().filter(|k| mail::KINDS.contains(k)) {
            Some(k) => k,
            None => return Err(Response::err(id, UNSUPPORTED)),
        },
    };
    let text_of = |k: &str| body[k].as_str().map(String::from);
    let mut meta = mail::Meta {
        done_when: text_of("done_when"),
        repo: text_of("repo"),
        branch: text_of("branch"),
        status: text_of("status"),
        reason: text_of("reason"),
        ..Default::default()
    };
    let reply_to = body["reply_to"].as_str();
    let to = match body["to"].as_str() {
        Some(t) => match sessions::qualify(&daemon.identity.short, t) {
            Some(t) => Some(Key(t)),
            None => return Err(refused(id, "bad_address")),
        },
        None if reply_to.is_some() => None,
        None => return Err(Response::err(id, BAD_REQUEST)),
    };
    // A bare name is this member's own, as for `to` (the workspace bridge sends `friday`).
    let from = match sessions::valid_name(from) {
        true => format!("{}/{from}", daemon.identity.short),
        false => from.to_string(),
    };
    let from = Key(from);
    // Network workers off: plain messages only, as before assignments existed, except a
    // Spark's requests and answers (`spark::exempt`).
    let plain = kind == "message" && body.get("status").is_none_or(Value::is_null);
    let spark = spark::exempt(kind, &from.0, to.as_ref().map(|t| t.0.as_str()));
    if !plain && !spark && !daemon.team.lock().unwrap().config.network_workers {
        return Err(Response::err(id, UNSUPPORTED));
    }
    if let Some(r) = deny_unless_owns(
        id,
        daemon,
        caller,
        self::caller(body).ok().flatten(),
        &from.0,
    ) {
        return Err(r);
    }
    if kind == "assign" {
        // An integer in 1..=14 400 seconds; anything else is refused, never clamped.
        let secs = match body.get("deadline_s") {
            None | Some(Value::Null) => 3_600,
            Some(v) => match v.as_i64().filter(|n| (1..=MAX_DEADLINE_S).contains(n)) {
                Some(n) => n,
                None => return Err(Response::err(id, BAD_REQUEST)),
            },
        };
        meta.deadline_at = Some(now() as i64 + secs);
    }
    let team = daemon.team.lock().unwrap();
    let store = daemon.store.lock().unwrap();
    let internal = |_| Response::err(id, INTERNAL);
    let prepared = mail::prepare(
        &store,
        &from,
        to.as_ref(),
        text,
        rid,
        reply_to,
        kind,
        meta,
        now(),
    );
    let mut p = match prepared.map_err(internal)? {
        mail::Prep::Go(p) => p,
        mail::Prep::Done(r) => return Ok((from, r)),
    };
    match staged.filter(|f| files::check(f, &p.to.0, &p.kind).is_ok()) {
        Some(f) => {
            // Staged before the lock: a hand-over of the same file may have dropped the copy
            // since. Nothing is stored yet, so the same request may be sent again.
            let mut refs = f.iter().filter_map(|f| files::FileRef::parse(f));
            if !refs.all(|f| files::have(&daemon.dir, &f)) {
                let gone = json!({ "reason": "file_gone" });
                return Err(Response::err_with(id, INTERNAL, gone));
            }
            p.files = f;
        }
        None => {
            let r = mail::refuse(store.conn(), &from, rid, "unsupported", None, now());
            return Ok((from, r.map_err(internal)?));
        }
    }
    match dispatch_locked(daemon, team, store, &p, mail::Origin::Local) {
        Ok(r) => Ok((from, r)),
        Err(Failed::NotMember) => Err(Response::err(id, super::net_ops::NOT_MEMBER)),
        Err(Failed::Internal(_)) => Err(Response::err(id, INTERNAL)),
    }
}

/// `send`'s `files` (`[{path, name?}]`, absolute paths), staged (`files::stage`) off the async
/// threads: their refs. `None` (refused `unsupported`, nothing read) for more than
/// `files::MAX_FILES`, a kind other than `assign` or `result`, or a `to` that is no Spark
/// address; `bad_request` with reason `bad_file` and `file` for one that cannot be staged.
async fn stage_files(
    id: u64,
    body: &Value,
    daemon: &Daemon,
) -> Result<Option<Vec<String>>, Response> {
    let list = match &body["files"] {
        Value::Null => return Ok(Some(vec![])),
        Value::Array(l) if l.is_empty() => return Ok(Some(vec![])),
        Value::Array(l) => l,
        _ => return Err(Response::err(id, BAD_REQUEST)),
    };
    let mut wanted = vec![];
    for f in list {
        match (f["path"].as_str(), &f["name"]) {
            (Some(p), Value::Null) => wanted.push((std::path::PathBuf::from(p), None)),
            (Some(p), Value::String(n)) => wanted.push((p.into(), Some(n.clone()))),
            _ => return Err(Response::err(id, BAD_REQUEST)),
        }
    }
    let kind = body["kind"].as_str().unwrap_or("message");
    let to_spark = body["to"]
        .as_str()
        .and_then(|t| sessions::qualify(&daemon.identity.short, t))
        .is_none_or(|t| spark::is_spark(&t));
    if wanted.len() > files::MAX_FILES || !matches!(kind, "assign" | "result") || !to_spark {
        return Ok(None);
    }
    let state = daemon.dir.clone();
    let staged = tokio::task::spawn_blocking(move || {
        wanted
            .into_iter()
            .map(|(p, name)| {
                let f = p
                    .is_absolute()
                    .then(|| files::stage(&state, &p, name.as_deref()));
                match f {
                    Some(Ok(f)) => Ok(f.wire()),
                    Some(Err(e)) => Err((p, e.to_string())),
                    None => Err((p, "not an absolute path".into())),
                }
            })
            .collect::<Result<Vec<_>, _>>()
    })
    .await;
    match staged {
        Ok(Ok(refs)) => Ok(Some(refs)),
        Ok(Err((p, why))) => {
            let mut more = json!({ "reason": "bad_file", "file": p });
            // OneDrive may not give a file that is only online.
            if os::WINDOWS {
                more["why"] = why.into();
            }
            Err(Response::err_with(id, BAD_REQUEST, more))
        }
        Err(_) => Err(Response::err(id, INTERNAL)),
    }
}

/// The longest an assignment may run from its send.
const MAX_DEADLINE_S: i64 = 14_400;

/// Why `dispatch` did not route a message.
#[derive(Debug)]
pub(crate) enum Failed {
    /// Its recipient's member prefix is in no roster.
    NotMember,
    Internal(String),
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failed::NotMember => f.write_str("not_member"),
            Failed::Internal(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for Failed {}

fn internal(e: impl std::fmt::Display) -> Failed {
    Failed::Internal(e.to_string())
}

/// Routes the prepared message `p` from this computer: to the outbox for another member, else
/// recorded here (`dispatch_locked`); its receipt.
pub(crate) fn dispatch(daemon: &Arc<Daemon>, p: &mail::Prepared) -> Result<mail::Receipt, Failed> {
    let team = daemon.team.lock().unwrap();
    let store = daemon.store.lock().unwrap();
    dispatch_locked(daemon, team, store, p, mail::Origin::Local)
}

/// `dispatch` under the locks the caller prepared `p` with (they are released here, before any
/// wake or follow-up that takes them again). An assignment to this computer's fresh-worker
/// address is refused, held (its dialog shown) or started (`workers::take_assign`); a cancel
/// of one is stored and reaches `workers::cancel`; any other mail for a session here is
/// stored and the session woken.
fn dispatch_locked(
    daemon: &Arc<Daemon>,
    team: std::sync::MutexGuard<'_, super::TeamState>,
    store: std::sync::MutexGuard<'_, store::Store>,
    p: &mail::Prepared,
    origin: mail::Origin,
) -> Result<mail::Receipt, Failed> {
    let prefix = sessions::member_of(&p.to.0).unwrap_or("");
    let me = &daemon.identity.short;
    if prefix != me {
        let Some(member) = team.roster.by_short(prefix) else {
            return Err(Failed::NotMember);
        };
        let r = outbox::enqueue(&store, &daemon.identity, p.clone(), member).map_err(internal)?;
        daemon.peers.outbox.notify_one();
        return Ok(r);
    }
    // An assign to a fresh worker, or the cancel of one (any other cancel is plain mail).
    let of_worker = |id: &String| store.message(id).ok().flatten();
    let worker_cancel =
        (p.reply_to.as_ref().and_then(of_worker)).is_some_and(|a| mail::is_new_worker(&a.to_key));
    let spark_assign = spark::is_spark(&p.to.0) && p.kind == "assign";
    if spark_assign || mail::is_new_worker(&p.to.0) && (p.kind == "assign" || worker_cancel) {
        return fresh_worker(daemon, team, store, p, origin);
    }
    drop(team);
    let sent = mail::store_local_from(&store, p, origin).map_err(internal)?;
    drop(store);
    match sent.state {
        // Mail with files has no mailbox row yet (`mail::record`).
        mail::State::Stored if !p.files.is_empty() => spark::release(daemon, &p.message_id),
        mail::State::Stored => stored(daemon, &p.to),
        _ => {}
    }
    Ok(sent)
}

/// `dispatch_locked` for an assign (or its cancel) addressed to `<me>/<provider>:new`, or an
/// assign to `<me>/spark` (`spark::take_assign`, then `spark::release`).
fn fresh_worker(
    daemon: &Arc<Daemon>,
    team: std::sync::MutexGuard<'_, super::TeamState>,
    store: std::sync::MutexGuard<'_, store::Store>,
    p: &mail::Prepared,
    origin: mail::Origin,
) -> Result<mail::Receipt, Failed> {
    use crate::workers::{self, Taken};
    let now = now();
    let tx = store.conn().unchecked_transaction().map_err(internal)?;
    let (mut taken, mut cancelled) = (None, None);
    if p.kind == "assign" {
        let m = store::Message::from(p);
        let me = &daemon.identity.short;
        let take = if spark::is_spark(&p.to.0) {
            spark::take_assign
        } else {
            workers::take_assign
        };
        match take(&store, &team.config, me, &m, now as i64).map_err(internal)? {
            Taken::Refused(reason) => {
                drop(tx); // nothing was written
                let r = mail::refuse(store.conn(), &p.from, &p.request_id, reason, None, now)
                    .map_err(internal)?;
                return Ok(r);
            }
            t => taken = Some(t),
        }
    } else {
        mail::put(&store, p, origin, mail::State::Stored).map_err(internal)?;
        cancelled = p.reply_to.clone();
    }
    tx.commit().map_err(internal)?;
    let r = mail::receipt(&store, &p.from, &p.request_id)
        .map_err(internal)?
        .ok_or_else(|| internal("receipt missing after write"))?;
    if let Some(Taken::Held { hold }) = taken {
        if let Some(h) = crate::holds::get(&store, hold).map_err(internal)? {
            crate::holds::shown(daemon, &team, &store, &h);
        }
    }
    drop((team, store));
    let log = |e: Box<dyn std::error::Error + Send + Sync>| {
        eprintln!("workers: {} {}: {e}", p.kind, p.message_id)
    };
    match taken {
        Some(Taken::Start) if spark::is_spark(&p.to.0) => spark::release(daemon, &p.message_id),
        Some(Taken::Start) => {
            if let Err(e) = workers::start(daemon, &p.message_id) {
                log(e);
            }
        }
        _ => {}
    }
    if let Some(assign) = cancelled {
        workers::cancel(daemon, &assign, &p.from.0).unwrap_or_else(log);
    }
    Ok(r)
}

/// Mail was stored for `to` here: a waiting `inbox` looks again, a Claude or Codex session is
/// pushed it (`super::deliver`) if its tier is `push`.
pub(crate) fn stored(daemon: &Arc<Daemon>, to: &Key) {
    daemon.mail.notify_waiters();
    if matches!(
        frame::Sender::of("", &to.0),
        frame::Sender::Agent("claude" | "codex")
    ) {
        tokio::spawn(super::deliver(daemon.clone(), to.clone()));
    }
}

/// How long a `send` with `wait` waits for a teammate's online computer to answer.
const SETTLE: Duration = Duration::from_secs(5);

/// Receipt `r` of `from`'s message as its reader is told it: with `wait`, first `settle`d; then,
/// for mail under another member's prefix, with `where` (that member's computer), `person` (its
/// person's name, `you` for this computer's own), `online` (whether that computer is connected
/// now), `tier` (the session's, from that member's presence) and, while queued, `until` (when
/// the outbox gives up). Any receipt of a message (not a refusal) carries its `thread`; one still
/// waiting for a session known to have ended says `ended`.
pub(crate) async fn finish(daemon: &Daemon, from: &Key, mut r: mail::Receipt, wait: bool) -> Value {
    let thread = daemon
        .store
        .lock()
        .unwrap()
        .thread_of(&from.0, &r.request_id)
        .ok()
        .flatten();
    let with_thread = |r: &mail::Receipt, member: Option<&str>| {
        let mut v = json!(r);
        if let Some(t) = &thread {
            v["thread"] = t.as_str().into();
        }
        let waits = matches!(r.state, mail::State::Queued | mail::State::Stored);
        if waits
            && r.to
                .as_deref()
                .is_some_and(|to| known_ended(daemon, to, member))
        {
            v["ended"] = true.into();
        }
        v
    };
    let member = r.to.as_deref().and_then(sessions::member_of).and_then(|p| {
        let team = daemon.team.lock().unwrap();
        let m = team
            .roster
            .by_short(p)
            .filter(|m| m.key != daemon.identity.key)?;
        let mine = m.person_id == team.roster.person_of(&daemon.identity.key);
        let person = if mine { "you".into() } else { label::name(m) };
        Some((m.key.clone(), m.computer.clone(), person))
    });
    let Some((member, computer, person)) = member else {
        return with_thread(&r, None);
    };
    if wait {
        r = settle(daemon, from, r, &member).await;
    }
    let mut v = with_thread(&r, Some(&member));
    v["where"] = computer.into();
    v["person"] = person.into();
    if let Some(h) = r.to.as_deref().and_then(mail::new_harness) {
        v["harness"] = h.into();
    }
    if r.to.as_deref().is_some_and(spark::is_spark) {
        v["spark"] = true.into();
    }
    v["online"] = daemon.peers.is_online(&member).into();
    let latest = daemon.latest.lock().unwrap();
    let to = r.to.as_deref().unwrap_or_default();
    if let Some(s) = latest
        .get(&member)
        .and_then(|l| l.sessions.iter().find(|s| s.session_id == to))
    {
        v["tier"] = s.tier.clone().into();
    }
    if let (mail::State::Queued, Some(at)) = (r.state, r.at) {
        v["until"] = (at + outbox::TTL_S as i64).into();
    }
    v
}

/// Whether `to` has ended as far as this computer knows: a teammate's (`member`) by its latest
/// presence, this computer's by its row. A row can have ended and be seen live again (no hook
/// said so): only then is the whole list read.
fn known_ended(daemon: &Daemon, to: &str, member: Option<&str>) -> bool {
    match member {
        Some(m) => daemon.latest.lock().unwrap().get(m).is_some_and(|l| {
            l.ended.iter().any(|e| e.session_id == to)
                && l.sessions.iter().all(|s| s.session_id != to)
        }),
        None => {
            let row = daemon.store.lock().unwrap().any_session(to).ok().flatten();
            row.is_some_and(|r| r.ended_at.is_some())
                && live_sessions(daemon).iter().all(|s| s.key.0 != to)
        }
    }
}

/// Waits up to `SETTLE` for queued receipt `r` to move while `member` is online, waking when a
/// member answers (`Peers::acked`) or one disconnects: a teammate's computer that is up stores
/// (or holds) the mail within a moment.
async fn settle(daemon: &Daemon, from: &Key, mut r: mail::Receipt, member: &str) -> mail::Receipt {
    let deadline = tokio::time::Instant::now() + SETTLE;
    while r.state == mail::State::Queued && daemon.peers.is_online(member) {
        // Interest first, so an answer between the look and the wait is not missed.
        let (acked, gone) = (
            daemon.peers.acked.notified(),
            daemon.peers.disconnected.notified(),
        );
        tokio::pin!(acked, gone);
        acked.as_mut().enable();
        gone.as_mut().enable();
        let now = mail::receipt(&daemon.store.lock().unwrap(), from, &r.request_id);
        if let Ok(Some(now)) = now {
            r = now;
        }
        if r.state != mail::State::Queued {
            break;
        }
        tokio::select! {
            _ = acked => {}
            _ = gone => {}
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }
    r
}

/// Inbox records for `messages`, each with `framed`, the text as the agent is shown it
/// (`frame::framed`), and who sent it: `label` (`label::sender`) and its member's `person`,
/// `person_verified` (`label::verified`, as the label says it) and `computer`; this computer's
/// own name and user, verified, before it is in a team. One team lock, one label per sender.
pub(crate) fn records(daemon: &Daemon, messages: &[store::Message]) -> Vec<Value> {
    let (key, short) = (&daemon.identity.key, &daemon.identity.short);
    // Before `team`: the presences' own lock.
    let declared = presence::declared_agents(daemon);
    // Parents' request ids (a header's `replyTo`). Every caller has dropped the store lock, and
    // this one is taken and released before `team`, the order everywhere else.
    let parents: HashMap<&str, String> = {
        let store = daemon.store.lock().unwrap();
        messages
            .iter()
            .filter_map(|m| m.reply_to.as_deref())
            .filter_map(|id| Some((id, store.message(id).ok()??.request_id)))
            .collect()
    };
    let team = daemon.team.lock().unwrap();
    let mut senders: HashMap<String, Value> = HashMap::new();
    messages
        .iter()
        .map(|m| {
            let from = label::from(short, m);
            let who = senders.entry(from.clone()).or_insert_with(|| {
                let agent = declared.get(&from).map(String::as_str);
                let label = label::render_as(&team.roster, key, &from, agent);
                match team
                    .roster
                    .by_short(sessions::member_of(&from).unwrap_or(""))
                {
                    Some(s) => json!({ "label": label, "person": label::name(s),
                        "person_verified": label::verified(s, key), "computer": s.computer }),
                    None => json!({ "label": label, "person": super::user_name(),
                        "person_verified": true, "computer": team.config.computer }),
                }
            });
            let label = who["label"].as_str().unwrap_or_default();
            json!({ "id": m.id, "request_id": m.request_id, "from": m.from_key, "to": m.to_key,
                "kind": m.kind, "thread": m.thread, "hops": m.hops, "text": m.body,
                "sent_at": m.sent_at, "label": who["label"], "person": who["person"],
                "person_verified": who["person_verified"], "computer": who["computer"],
                "reply_to": m.reply_to,
                "reply_to_request": m.reply_to.as_deref().and_then(|id| parents.get(id)),
                "status": m.meta.status, "reason": m.meta.reason,
                "done_when": m.meta.done_when, "deadline_at": m.meta.deadline_at,
                "framed": frame::framed_kind(&m.kind, label, &m.request_id,
                    m.reply_to.as_deref().and_then(|id| parents.get(id)).map(String::as_str),
                    &m.meta, &m.body) })
        })
        .collect()
}

/// The files of each of `messages` that has any, for its reader (`files::deliver_all`), by message
/// id: copied off the async threads and outside the store lock. `None` when the copying was
/// stopped.
async fn copy_files(
    daemon: &Daemon,
    messages: &[store::Message],
    files_to: Option<&std::path::Path>,
) -> Option<HashMap<String, (Vec<Value>, bool)>> {
    let mut with = messages.to_vec();
    with.retain(|m| !m.files.is_empty());
    if with.is_empty() {
        return Some(HashMap::new());
    }
    let state = daemon.dir.clone();
    let to = files_to.map(std::path::Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        with.into_iter()
            .map(|m| {
                let copied = files::deliver_all(&state, &m, to.as_deref());
                (m.id, copied)
            })
            .collect()
    })
    .await
    .ok()
}

/// Takes `messages` from `key`'s mailbox, then drops the store copies of those whose every file
/// was `copied` into the reader's folder (`files::drop_copies`); those taken.
fn take_copied(
    daemon: &Daemon,
    key: &Key,
    messages: &[store::Message],
    copied: &HashMap<String, (Vec<Value>, bool)>,
) -> crate::Result<Vec<store::Message>> {
    let store = daemon.store.lock().unwrap();
    let taken = mail::take_these(&store, key, messages, now())?;
    let (delivered, not): (Vec<_>, Vec<_>) = (taken.iter().filter(|m| !m.files.is_empty()))
        .partition(|m| copied.get(&m.id).is_some_and(|(_, all)| *all));
    for m in delivered {
        if let Err(e) = files::drop_copies(&store, &daemon.dir, m, &not) {
            eprintln!("ipc: hand over {}: {e}", m.id);
        }
    }
    Ok(taken)
}

/// Whether `peer` hung up, without waiting. Bytes it sent meanwhile (its next request) stay
/// buffered, and end the `watch`.
async fn hung_up(peer: &mut Lines<BufReader<ReadHalf>>, watch: &mut bool) -> bool {
    if !*watch {
        return false;
    }
    // A turn for the runtime, so it has seen a hang-up from before now.
    tokio::task::yield_now().await;
    tokio::select! {
        biased;
        buf = peer.get_mut().fill_buf() => {
            *watch = false;
            !matches!(buf, Ok(b) if !b.is_empty())
        }
        () = std::future::ready(()) => false,
    }
}

/// For a hook that hands mail over only once it is in the session (OpenCode's plugin):
/// `inbox.peek {key, caller}` -> `{messages}` (`records`), left waiting; `inbox.ack {key,
/// caller, ids}` -> `{acked}` takes those messages from `key`'s mailbox, so delivers them (an
/// id not waiting for `key`, another session's or one acked before, is skipped). Only the
/// row's own process (`owns`, the `caller` in the peer's chain) may do either (`bad_request`,
/// reason `not_owner`, otherwise).
async fn peek_or_ack(id: u64, op: &str, body: &Value, daemon: &Daemon, peer: Caller) -> Response {
    let (Some(key), Ok(Some(claimed))) =
        (body["key"].as_str().map(|k| Key(k.into())), caller(body))
    else {
        return Response::err(id, BAD_REQUEST);
    };
    if let Some(r) = deny_unless_owns(id, daemon, peer, Some(claimed), &key.0) {
        return r;
    }
    // Under the key's lock, like `inbox`: nothing else takes this mail meanwhile.
    let lock = daemon.key_lock(&key.0);
    let _held = lock.lock().await;
    if op == "inbox.peek" {
        let Ok(waiting) = mail::waiting(&daemon.store.lock().unwrap(), &key, now()) else {
            return Response::err(id, INTERNAL);
        };
        return Response::ok(id, json!({ "messages": records(daemon, &waiting) }));
    }
    let Some(ids) = body["ids"]
        .as_array()
        .and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
    else {
        return Response::err(id, BAD_REQUEST);
    };
    let acked = {
        let store = daemon.store.lock().unwrap();
        let mut n = 0;
        for m in ids {
            match mail::take_one(&store, &key, m, now()) {
                Ok(taken) => n += usize::from(taken.is_some()),
                Err(_) => return Response::err(id, INTERNAL),
            }
        }
        n
    };
    if acked > 0 {
        // Their `delivered` goes to the senders now (`Net::flush_loop`).
        daemon.peers.outbox.notify_one();
    }
    Response::ok(id, json!({ "acked": acked }))
}

/// `inbox {key, wait_secs?, files_to?}` -> `{messages}` (`records`): takes (and so delivers) what
/// waits for `key`; with `wait_secs` (at most 600) it first waits for something to arrive. A
/// message with files gains `files` (`files::deliver_all`, into `files_to`, an absolute path to an
/// existing directory, else left in the store): copied before anything is taken, so a stop or a
/// peer that hangs up meanwhile leaves the mail for the next call, under the same ids. Only
/// the peer that `owns` the key (a `caller`, if sent, in the peer's chain) may take it
/// (`bad_request`, reason `not_owner`, otherwise).
async fn inbox(
    id: u64,
    body: &Value,
    daemon: &Arc<Daemon>,
    peer: &mut Lines<BufReader<ReadHalf>>,
    who: Caller,
) -> Response {
    let (Some(key), Ok(claimed)) = (body["key"].as_str(), caller(body)) else {
        return Response::err(id, BAD_REQUEST);
    };
    // A bare name is this member's own, as for `send` (Spark reads `spark`).
    let key = match sessions::valid_name(key) {
        true => Key(format!("{}/{key}", daemon.identity.short)),
        false => Key(key.into()),
    };
    if let Some(r) = deny_unless_owns(id, daemon, who, claimed, &key.0) {
        return r;
    }
    let wait = match body.get("wait_secs") {
        None | Some(Value::Null) => 0,
        Some(v) => match v.as_u64() {
            Some(w) if w <= 600 => w,
            _ => return Response::err(id, BAD_REQUEST),
        },
    };
    let files_to = match body.get("files_to") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str().map(std::path::Path::new) {
            Some(p) if p.is_absolute() && p.is_dir() => Some(p),
            _ => return Response::err(id, BAD_REQUEST),
        },
    };
    // A name (`listen --as`, `spark`) holds a row (no process, no folder) from its first read,
    // until `end`: with no process to watch, nothing else ends it.
    let short = &daemon.identity.short;
    if let frame::Sender::Name(_) = frame::Sender::of(short, &key.0) {
        if sessions::member_of(&key.0) == Some(short.as_str())
            && put_row(daemon, &daemon.store.lock().unwrap(), &name_row(&key.0)).is_err()
        {
            return Response::err(id, INTERNAL);
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait);
    let mut events = daemon.events.subscribe();
    // Watch the peer for EOF while waiting, so mail that arrives after it hung up stays in
    // the mailbox. Bytes it sent meanwhile stay buffered for the next request.
    let mut watch_peer = true;
    loop {
        // Register interest before looking, so a send between the look and the wait is not missed.
        let notified = daemon.mail.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Under the key's lock, so a push in flight is not delivered twice; a push holding
        // it past the deadline means nothing for this call.
        let lock = daemon.key_lock(&key.0);
        let Ok(held) = tokio::time::timeout_at(deadline, lock.lock()).await else {
            return Response::ok(id, json!({ "messages": [] }));
        };
        // Look at the peer once more, without waiting: one that hung up as the mail arrived
        // (both ready in the same wakeup) must not have mail taken for it.
        if hung_up(peer, &mut watch_peer).await {
            return Response::ok(id, json!({ "messages": [] }));
        }
        // The asker's own lapsed assignments close here, so a waiting asker needs no tick.
        let lapsed = mail::expire_assignments(&daemon.store.lock().unwrap(), short, now());
        match lapsed {
            Err(e) => eprintln!("ipc: expire assignments: {e}"),
            Ok(woken) => woken.iter().for_each(|(k, _)| stored(daemon, k)),
        }
        let waiting = mail::waiting(&daemon.store.lock().unwrap(), &key, now());
        let Ok(waiting) = waiting else {
            return Response::err(id, INTERNAL);
        };
        if !waiting.is_empty() {
            let records = records(daemon, &waiting);
            // Still under the key's lock: no other reader copies or takes them meanwhile.
            let Some(mut copied) = copy_files(daemon, &waiting, files_to).await else {
                return Response::err(id, INTERNAL);
            };
            if hung_up(peer, &mut watch_peer).await {
                return Response::ok(id, json!({ "messages": [] }));
            }
            let Ok(taken) = take_copied(daemon, &key, &waiting, &copied) else {
                return Response::err(id, INTERNAL);
            };
            // Their `delivered` goes to the senders now (`Net::flush_loop`).
            daemon.peers.outbox.notify_one();
            let messages: Vec<Value> = waiting
                .iter()
                .zip(records)
                .filter(|(m, _)| taken.iter().any(|t| t.id == m.id))
                .map(|(m, mut r)| {
                    if let Some((files, _)) = copied.remove(&m.id) {
                        r["files"] = files.into();
                    }
                    r
                })
                .collect();
            return Response::ok(id, json!({ "messages": messages }));
        }
        drop(held);
        // Wake on mail, the deadline, shutdown (so this connection can say goodbye), or the
        // peer hanging up (then take nothing: there is no one to hand it to).
        let woke = tokio::select! {
            r = tokio::time::timeout_at(deadline, &mut notified) => r.is_ok(),
            _ = async { while !matches!(events.recv().await, Ok(e) if e["event"] == "shutdown") {} } => false,
            buf = peer.get_mut().fill_buf(), if watch_peer => match buf {
                Ok(b) if !b.is_empty() => {
                    watch_peer = false;
                    continue;
                }
                _ => false,
            },
        };
        if !woke {
            return Response::ok(id, json!({ "messages": [] }));
        }
    }
}
