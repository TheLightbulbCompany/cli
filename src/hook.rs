//! `hook <agent> <event>`: run by an agent's hook config with the agent's payload on stdin.
//! Registers or updates the session, ends it on SessionEnd, and hands waiting mail to the
//! agent in the shape that agent reads. A client of the daemon, like every other.
//! Every op carries the identified agent process as `caller`, so a hook run from an agent's
//! own tools cannot end, take over or drain another live session; this is the ceiling,
//! since any same-uid client can speak raw IPC: it stops an agent's ordinary tools, not a
//! hostile user.

use crate::agents::caller::{self, CallerError};
use crate::agents::cursor_grok;
use crate::os::{self, Process};
use crate::{daemon, paths, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Debug builds only: `<pid>:<birth_micros>` stands in for the calling agent (tests).
/// Compiled out of release builds.
#[cfg(debug_assertions)]
pub const CALLER_ENV: &str = "LIGHTBULB_CONNECT_HOOK_CALLER";

/// Debug builds only: any value makes capture's daemon connection a dead one (tests).
#[cfg(debug_assertions)]
pub const CAPTURE_DOWN_ENV: &str = "LIGHTBULB_CONNECT_DEBUG_CAPTURE_DOWN";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    SessionStart,
    UserPromptSubmit,
    PostToolUse,
    Stop,
    SessionEnd,
    PermissionRequest,
    Notification,
}

pub const EVENTS: [Event; 7] = [
    Event::SessionStart,
    Event::UserPromptSubmit,
    Event::PostToolUse,
    Event::Stop,
    Event::SessionEnd,
    Event::PermissionRequest,
    Event::Notification,
];

/// Codex documents `PermissionRequest` but no `Notification`.
pub const CODEX_EVENTS: [Event; 6] = [
    Event::SessionStart,
    Event::UserPromptSubmit,
    Event::PostToolUse,
    Event::Stop,
    Event::SessionEnd,
    Event::PermissionRequest,
];

impl Event {
    /// Claude Code's (and Codex's) `hook_event_name`.
    pub fn name(self) -> &'static str {
        match self {
            Event::SessionStart => "SessionStart",
            Event::UserPromptSubmit => "UserPromptSubmit",
            Event::PostToolUse => "PostToolUse",
            Event::Stop => "Stop",
            Event::SessionEnd => "SessionEnd",
            Event::PermissionRequest => "PermissionRequest",
            Event::Notification => "Notification",
        }
    }

    /// The command-line argument: `hook <agent> <arg>`.
    pub fn arg(self) -> &'static str {
        match self {
            Event::SessionStart => "session-start",
            Event::UserPromptSubmit => "user-prompt-submit",
            Event::PostToolUse => "post-tool-use",
            Event::Stop => "stop",
            Event::SessionEnd => "session-end",
            Event::PermissionRequest => "permission-request",
            Event::Notification => "notification",
        }
    }

    /// The two events that only report a session waiting for its person (Claude and Codex).
    pub fn waits(self) -> bool {
        matches!(self, Event::PermissionRequest | Event::Notification)
    }
}

/// One agent's hook payload in one shape.
#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    pub provider: &'static str,
    pub event: Event,
    pub conversation: String,
    pub cwd: String,
    pub transcript_path: Option<String>,
}

/// `None` for anything to ignore: unknown agents or events, Grok subagent hooks,
/// a Grok stop that is not the end of a turn, a payload without a conversation.
pub fn normalize(provider: &str, event_arg: &str, payload: &Value) -> Option<Hook> {
    let from_arg = EVENTS.into_iter().find(|e| e.arg() == event_arg);
    match provider {
        "claude" | "codex" => {
            // Claude and Codex name the event in the payload; the argument is the fallback.
            let event = match payload["hook_event_name"].as_str() {
                Some(n) => EVENTS.into_iter().find(|e| e.name() == n)?,
                None => from_arg?,
            };
            Some(Hook {
                provider: if provider == "claude" {
                    "claude"
                } else {
                    "codex"
                },
                event,
                conversation: payload["session_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())?
                    .into(),
                cwd: payload["cwd"].as_str().unwrap_or_default().into(),
                transcript_path: payload["transcript_path"].as_str().map(String::from),
            })
        }
        // Cursor, Grok and OpenCode have no waiting events.
        "cursor" => cursor_grok::normalize_cursor(from_arg.filter(|e| !e.waits())?, payload),
        "grok" => cursor_grok::normalize_grok(from_arg.filter(|e| !e.waits())?, payload),
        "opencode" => cursor_grok::normalize_opencode(from_arg.filter(|e| !e.waits())?, payload),
        _ => None,
    }
}

/// What a Stop hands the agent once per session, after a tool call, when nothing waits for it
/// and it has remembered nothing yet (`capture.stop`'s `nudge`).
pub const NUDGE: &str = "Before you stop: if this session settled a fact, made a decision or learned a lesson worth keeping, call remember for each (subject, fact, kind; replaces when a fact changed). Personal unless the person said to share. Then stop.";

/// Whether this event hands mail to the model.
pub fn takes_mail(h: &Hook) -> bool {
    match (h.provider, h.event) {
        (_, Event::SessionEnd | Event::PermissionRequest | Event::Notification) => false,
        ("cursor" | "grok" | "opencode", e) => matches!(e, Event::PostToolUse | Event::Stop),
        _ => true,
    }
}

/// What the agent reads from stdout to see `text`.
pub fn output(h: &Hook, text: &str) -> Value {
    match (h.provider, h.event) {
        ("cursor", e) => cursor_grok::cursor_output(e, text),
        // Our OpenCode plugin, not OpenCode, reads this.
        ("opencode", _) => json!({ "text": text }),
        (_, Event::Stop) => json!({ "decision": "block", "reason": text }),
        (_, e) => json!({
            "hookSpecificOutput": { "hookEventName": e.name(), "additionalContext": text }
        }),
    }
}

/// Runs one hook; `Ok(Some(stdout))` when there is something for the agent.
pub fn run(agent: &str, event: &str, stdin: &str) -> Result<Option<String>> {
    // PowerShell puts a byte-order mark, sometimes two, before what it pipes into a program.
    let payload: Value = serde_json::from_str(stdin.trim_start_matches('\u{feff}'))?;
    if agent == "opencode" && event == "ack" {
        return ack_opencode(&payload).map(|()| None);
    }
    let Some(mut h) = normalize(agent, event, &payload) else {
        return Ok(None);
    };
    // Cursor runs Claude's hooks too, and ours are installed for both: its own hooks own the
    // session, so a Claude hook it fired registers and delivers nothing (no second session).
    if agent == "claude" && caller::fired_by_cursor() {
        if cfg!(debug_assertions) {
            eprintln!("hook: claude {event} fired by Cursor; Cursor's hooks own this session");
        }
        return Ok(None);
    }
    let caller = calling_agent(Some(agent));
    if h.event == Event::SessionEnd {
        // The agent may have exited before its SessionEnd hook ran, so the caller check
        // can fail; then the daemon ends the row only if its recorded process is gone too.
        daemon::ensure_running()?;
        let mut conn = Conn::open()?;
        let key = crate::sessions::Key::new(&conn.member()?, h.provider, &h.conversation);
        capture(&h, &payload, &json!({}));
        let reason = match (h.provider, payload["reason"].as_str()) {
            ("claude", Some("clear" | "resume")) => "moved-on",
            _ => "session-end",
        };
        let r = match &caller {
            Ok(me) => conn.call(
                "end",
                json!({ "key": key, "caller": proc_json(me), "reason": reason }),
            )?,
            Err(_) => conn.call(
                "end",
                json!({ "key": key, "if_gone": true, "reason": reason }),
            )?,
        };
        if r["ok"] != true && r["error"] != "not_found" {
            return Err(format!("end: {r}").into());
        }
        return Ok(None);
    }
    let me = match caller {
        Ok(p) => p,
        Err(CallerError::NotThatAgent) => return Ok(None),
        Err(CallerError::Lookup(e)) => return Err(e.into()),
    };
    // A permission or input prompt reads `waiting` the moment the agent asks; other
    // notification types say nothing about waiting and register nothing.
    let (status, waiting_for) = match h.event {
        Event::PermissionRequest => ("waiting", Some("permission prompt")),
        Event::Notification => match payload["notification_type"].as_str() {
            Some("permission_prompt") => ("waiting", Some("permission prompt")),
            Some("elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input") => {
                ("waiting", Some("input needed"))
            }
            Some("idle_prompt") => ("idle", None),
            _ => return Ok(None),
        },
        Event::UserPromptSubmit | Event::PostToolUse => ("busy", None),
        _ => ("idle", None),
    };
    if os::WINDOWS {
        // Never recorded under a folder we cannot name: it could be one the person turned off.
        h.cwd = on_disk(&h.cwd, os::code_page())
            .ok_or_else(|| format!("cannot tell which folder {} is", h.cwd))?;
    }
    daemon::ensure_running()?;
    let mut conn = Conn::open()?;
    // Read here, in the agent's process, which has the folder access the person gave it: the
    // folder resolved (what `folders_off` is matched against) and, at a session's start and
    // each prompt, its repo and branch (absent otherwise: the daemon keeps the last).
    let cwd = crate::presence::resolved(std::path::Path::new(&h.cwd));
    let mut session = json!({ "provider": h.provider, "conversation": h.conversation,
        "pid": me.pid, "birth_micros": me.birth_micros, "cwd": cwd, "status": status,
        "executable": me.executable });
    if let Some(w) = waiting_for {
        session["waiting_for"] = w.into();
    }
    if matches!(h.event, Event::SessionStart | Event::UserPromptSubmit) {
        let (repo, branch) = crate::mcp::git(&h.cwd);
        (session["repo"], session["branch"]) = (repo.into(), branch.into());
    }
    // A `claude -p` or Agent SDK run (automation, a network worker): it sends and is sent to as
    // any session, and no list shows it.
    if h.provider == "claude"
        && std::env::var("CLAUDE_CODE_ENTRYPOINT").is_ok_and(|e| e.starts_with("sdk-"))
    {
        session["headless"] = true.into();
    }
    let r = conn.call(
        "register",
        json!({ "session": session, "caller": proc_json(&me) }),
    )?;
    let key = r["key"].clone();
    if !key.is_string() {
        return Err(format!("register: {r}").into());
    }
    if h.event.waits() {
        return Ok(None);
    }
    // Our OpenCode plugin sends `mail: false` when it could not hand mail over (it has not
    // seen the session's agent and model yet): the mail waits for `check_inbox`.
    // Cursor's and OpenCode's start carries the memory block only: Cursor may drop it, and our
    // OpenCode plugin puts it in the system prompt; their mail waits for a tool call or a stop.
    // (Grok ignores a SessionStart hook's stdout: docs.x.ai/build/features/hooks.)
    let block_only = matches!(
        (h.provider, h.event),
        ("cursor" | "opencode", Event::SessionStart)
    );
    let hands_over = takes_mail(&h) && !(h.provider == "opencode" && payload["mail"] == false);
    // With the key, a Stop's `capture.stop` also asks whether to nudge (only when this hook
    // can hand the agent something).
    if hands_over && h.event == Event::Stop {
        session["key"] = key.clone();
    }
    let nudge = capture(&h, &payload, &session);
    if !(takes_mail(&h) || block_only) || (h.provider == "opencode" && payload["mail"] == false) {
        return Ok(None);
    }
    // OpenCode's plugin is offered the mail and acks it once it is in the session
    // (`hook opencode ack`): a push that fails leaves it waiting, to be offered again.
    let op = if h.provider == "opencode" {
        "inbox.peek"
    } else {
        "inbox"
    };
    let r = if block_only {
        json!({ "messages": [] })
    } else {
        conn.call(op, json!({ "key": key, "caller": proc_json(&me) }))?
    };
    let messages = r["messages"]
        .as_array()
        .ok_or_else(|| format!("{op}: {r}"))?;
    let mut framed: Vec<&str> = messages
        .iter()
        .filter_map(|m| m["framed"].as_str())
        .collect();
    // At a session's start, after the mail: what the team and the person know of this repo.
    let block = match (h.event, session["repo"].as_str()) {
        (Event::SessionStart, Some(repo)) => {
            // Any failure is "no block": the mail is still handed over.
            conn.call(
                "memory.recall",
                json!({ "question": "", "repo": repo, "budget_chars": 1600, "session": key }),
            )
            .ok()
            .and_then(|r| {
                r["block"]
                    .as_str()
                    .filter(|b| !b.is_empty())
                    .map(String::from)
            })
        }
        _ => None,
    };
    framed.extend(block.as_deref());
    // At a Stop, open assignments hold the session once per change (`assignments.guard`).
    let guard = (h.event == Event::Stop)
        .then(|| {
            conn.call(
                "assignments.guard",
                json!({ "key": key, "caller": proc_json(&me) }),
            )
            .ok()
            .and_then(|r| r["block"].as_str().map(String::from))
        })
        .flatten();
    framed.extend(guard.as_deref());
    // The nudge never rides along with mail: the daemon checked none waited.
    if framed.is_empty() && nudge {
        framed.push(NUDGE);
    }
    if framed.is_empty() {
        return Ok(None);
    }
    let mut out = output(&h, &framed.join("\n\n"));
    if h.provider == "opencode" {
        out["ids"] = messages.iter().map(|m| m["id"].clone()).collect();
    }
    Ok(Some(out.to_string()))
}

/// The folder a Windows agent's `cwd` means. Cursor writes a root as `/c:/x`, and PowerShell,
/// which hands it our input, can turn the accents of `María` into `?` or misread them (`MarÃ­a`):
/// then it is the folder on disk that differs in nothing but those. `None` when there is none, or
/// more than one, or when the system's `code_page` holds characters of two bytes: misread, one can
/// take the plain letter after it along, and `客户单A` would pass for its neighbour `客户`. A real
/// folder whose name is exactly the garbled text is taken as given.
fn on_disk(cwd: &str, code_page: u32) -> Option<String> {
    let cwd = match cwd.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() => &cwd[1..],
        _ => cwd,
    };
    if loose(cwd) == cwd || Path::new(cwd).exists() {
        return Some(cwd.into());
    }
    // Japanese, Chinese (simplified), Korean, Chinese (traditional), Korean (Johab).
    if matches!(code_page, 932 | 936 | 949 | 950 | 1361) {
        return None;
    }
    let mut at = PathBuf::new();
    for part in Path::new(cwd).components() {
        let next = at.join(part);
        if !matches!(part, Component::Normal(_)) || next.exists() {
            at = next;
            continue;
        }
        let want = loose(&part.as_os_str().to_string_lossy());
        let mut fits = std::fs::read_dir(&at).ok()?.flatten().filter(|e| {
            let name = loose(&e.file_name().to_string_lossy());
            name == want && e.path().is_dir()
        });
        let one = fits.next()?;
        if fits.next().is_some() {
            return None;
        }
        at = one.path();
    }
    Some(at.to_string_lossy().into_owned())
}

/// `name` with each run of `?` and characters outside ASCII as one `*`, which no Windows name holds.
fn loose(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii() && c != '?' {
            out.push(c);
        } else if !out.ends_with('*') {
            out.push('*');
        }
    }
    out
}

/// How long the hook waits for each capture write's answer: capture never slows the agent.
/// Opening the connection is not in it: on Windows a service that stalls right then can hold that
/// for up to 4 s (a free pipe, then its greeting).
/// The daemon finishes a write it was not waited for.
const CAPTURE_WAIT: Duration = Duration::from_millis(10);
/// The one longer wait: a Stop's `capture.stop` that carries the session's `key` asks whether
/// to nudge, and that answer is what the hook hands the agent.
const NUDGE_WAIT: Duration = Duration::from_millis(250);

/// Tells the daemon what this event adds to the local capture (`capture::*`, written by the
/// daemon), on a connection of its own so a slow write holds nothing behind it. Any failure
/// is silent: capture never breaks the agent or the mail. Whether the daemon said to nudge.
fn capture(h: &Hook, payload: &Value, session: &Value) -> bool {
    // Debug builds only: capture's connection is a dead one, for tests of the failure path.
    #[cfg(debug_assertions)]
    let dead = std::env::var_os(CAPTURE_DOWN_ENV).and_then(|_| {
        let (a, _b) = os::ipc::pair().ok()?;
        Some(Conn {
            stream: BufReader::new(a),
            next: 1,
        })
    });
    #[cfg(not(debug_assertions))]
    let dead = None;
    dead.or_else(|| Conn::open().ok())
        .and_then(|mut conn| capture_on(&mut conn, h, payload, session))
        .unwrap_or(false)
}

/// `try_capture` on `conn`, waiting at most `CAPTURE_WAIT` for each answer (`NUDGE_WAIT` for a
/// Stop that asks whether to nudge). Past it, one line says so and the rest of this event's
/// capture is skipped (`None`); else whether to nudge.
fn capture_on(conn: &mut Conn, h: &Hook, payload: &Value, session: &Value) -> Option<bool> {
    let wait = if h.event == Event::Stop && session["key"].is_string() {
        NUDGE_WAIT
    } else {
        CAPTURE_WAIT
    };
    if conn.wait_up_to(wait).is_err() {
        return Some(false);
    }
    match try_capture(conn, h, payload, session) {
        Ok(nudge) => Some(nudge),
        Err(e) if e.to_string() == no_answer(wait) => {
            eprintln!(
                "lightbulb hook {} {}: capture took over {} ms; not waiting for it",
                h.provider,
                h.event.arg(),
                wait.as_millis()
            );
            None
        }
        Err(_) => Some(false),
    }
}

/// `body` with the fields of `extra` added; never panics.
fn with(body: &Value, extra: Value) -> Value {
    let mut b = body.clone();
    if let (Some(m), Some(e)) = (b.as_object_mut(), extra.as_object()) {
        m.extend(e.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    b
}

/// Most bytes of a tool's input sent to the daemon, which keeps 200 characters of one field.
const ARGS_MAX: usize = 4 * 1024;

/// A tool input as sent for its summary: its top-level text fields (the only ones a summary
/// reads), each cut to 256 characters, kept while the whole stays within `ARGS_MAX`. A
/// multi-megabyte Write never makes the request outlast the hook's wait.
fn capped_args(args: &Value) -> String {
    let mut kept = serde_json::Map::new();
    let mut size = 2;
    for (k, v) in args.as_object().into_iter().flatten() {
        let Some(text) = v.as_str() else { continue };
        let text: String = text.chars().take(256).collect();
        let n = json!({ k: text }).to_string().len();
        if size + n > ARGS_MAX {
            break;
        }
        size += n;
        kept.insert(k.clone(), text.into());
    }
    Value::Object(kept).to_string()
}

/// Whether the daemon said to nudge (a Stop sent with the session's `key`).
fn try_capture(conn: &mut Conn, h: &Hook, payload: &Value, session: &Value) -> Result<bool> {
    let who = json!({ "harness": h.provider, "conversation": h.conversation });
    match h.event {
        Event::SessionStart => {
            let body = json!({ "cwd": session["cwd"], "repo": session["repo"],
                "branch": session["branch"] });
            conn.call("capture.session_start", with(&who, body))?;
        }
        Event::PostToolUse => {
            let tool = ["tool_name", "toolName", "tool"]
                .iter()
                .find_map(|k| payload[k].as_str());
            let Some(tool) = tool else { return Ok(false) };
            let args = ["tool_input", "args"]
                .iter()
                .map(|k| &payload[k])
                .find(|a| !a.is_null());
            // With the folder, repo and branch: a session already running before capture
            // existed has no row, and the daemon opens it from this one request (applying the
            // hidden-folder rules), so no second call waits on the first answer. The git
            // lookup is a few small file reads.
            let (repo, branch) = crate::mcp::git(session["cwd"].as_str().unwrap_or_default());
            let call = json!({ "tool": tool, "args": args.map(capped_args),
                "duration_ms": payload["duration"].as_i64(),
                "ok": payload["tool_response"]["is_error"] != true,
                "cwd": session["cwd"], "repo": repo, "branch": branch });
            conn.call("capture.tool_call", with(&who, call))?;
        }
        Event::Stop => {
            // A Stop fires every turn: it reads only the `usage` its own payload carries, never
            // the transcript (that is read once, at SessionEnd).
            let u = &payload["usage"];
            let (i, o) = (u["input_tokens"].as_i64(), u["output_tokens"].as_i64());
            // The reply: what the payload carries (Codex), else the last assistant message at the
            // end of a Claude Code transcript. Cursor, Grok and OpenCode send no text.
            let reply = payload["last_assistant_message"]
                .as_str()
                .map(String::from)
                .or_else(|| {
                    (h.provider == "claude")
                        .then_some(h.transcript_path.as_deref())
                        .flatten()
                        .and_then(crate::capture::last_assistant_text)
                });
            // One call for the tokens, the reply and the nudge: the daemon keeps the tokens
            // whatever happens to the turn.
            let text = reply
                .filter(|t| !t.trim().is_empty())
                .map(|t| turn_text(&t));
            if i.is_some() || o.is_some() || text.is_some() || session["key"].is_string() {
                let body = json!({ "prompt_tokens": i, "completion_tokens": o,
                    "text": text, "key": session["key"] });
                return Ok(conn.call("capture.stop", with(&who, body))?["nudge"] == true);
            }
        }
        Event::SessionEnd => {
            // Claude Code's transcript is the one verified source of tokens; other agents'
            // payloads have none we have confirmed, so theirs stay null. One call: a write
            // not waited for must not cost the end.
            let tokens = (h.provider == "claude")
                .then_some(h.transcript_path.as_deref())
                .flatten()
                .and_then(crate::capture::transcript_tokens);
            let body = match tokens {
                Some((i, o)) => json!({ "prompt_tokens": i, "completion_tokens": o }),
                None => json!({}),
            };
            conn.call("capture.session_end", with(&who, body))?;
        }
        Event::UserPromptSubmit => {
            if let Some(text) = payload["prompt"].as_str().filter(|t| !t.trim().is_empty()) {
                let body = json!({ "role": "user", "text": turn_text(text) });
                let _ = conn.call("capture.turn", with(&who, body));
            }
        }
        // `run` returns before capture for these.
        Event::PermissionRequest | Event::Notification => {}
    }
    Ok(false)
}

/// A turn as sent to the daemon: `[refused: <pattern>]` when the whole text holds a credential
/// (so one past the 4 KB cut is still caught), else the text cut to 4 KB.
fn turn_text(text: &str) -> String {
    match crate::memory::refuse_secret(text) {
        Some(p) => crate::capture::refused(p),
        None => crate::capture::cut_turn(text).to_string(),
    }
}

/// `hook opencode ack`, payload `{session_id, ids}`: the plugin put those messages into the
/// session, so they are delivered. Only that session's own OpenCode may ack its mail.
fn ack_opencode(payload: &Value) -> Result<()> {
    let Some(conversation) = payload["session_id"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let me = match calling_agent(Some("opencode")) {
        Ok(p) => p,
        Err(CallerError::NotThatAgent) => return Ok(()),
        Err(CallerError::Lookup(e)) => return Err(e.into()),
    };
    daemon::ensure_running()?;
    let mut conn = Conn::open()?;
    let key = crate::sessions::Key::new(&conn.member()?, "opencode", conversation);
    let r = conn.call(
        "inbox.ack",
        json!({ "key": key, "caller": proc_json(&me), "ids": payload["ids"] }),
    )?;
    if r["ok"] != true {
        return Err(format!("ack: {r}").into());
    }
    Ok(())
}

pub(crate) fn proc_json(p: &Process) -> Value {
    json!({ "pid": p.pid, "birth_micros": p.birth_micros })
}

/// The agent process this runs for: `agent`'s, or with `None` any agent's (the MCP server).
pub(crate) fn calling_agent(agent: Option<&str>) -> std::result::Result<Process, CallerError> {
    if let Some(pinned) = pinned_caller() {
        return pinned;
    }
    match agent {
        Some(a) => caller::identify(a),
        None => caller::identify_any(),
    }
}

/// The agent process `CALLER_ENV` (`<pid>:<birth_micros>`) names, when set; always `None`
/// in release builds.
pub(crate) fn pinned_caller() -> Option<std::result::Result<Process, CallerError>> {
    #[cfg(not(debug_assertions))]
    return None;
    #[cfg(debug_assertions)]
    {
        let v = std::env::var(CALLER_ENV).ok()?;
        let (pid, birth) = v.split_once(':')?;
        let bad = |_| CallerError::Lookup(format!("{CALLER_ENV} is not <pid>:<birth_micros>"));
        Some((|| {
            let pid = pid.parse().map_err(bad)?;
            Ok(Process {
                pid,
                birth_micros: birth.parse().map_err(bad)?,
                // As the walk would see it, so what it is (`classify`) holds in tests too.
                executable: os::process(pid).map(|p| p.executable).unwrap_or_default(),
            })
        })())
    }
}

/// One blocking connection to the daemon.
pub(crate) struct Conn {
    stream: BufReader<os::ipc::Blocking>,
    next: u64,
}

impl Conn {
    /// How long one `call` waits for its answer (default 10 s).
    pub(crate) fn wait_up_to(&self, d: Duration) -> Result<()> {
        Ok(self.stream.get_ref().set_read_timeout(Some(d))?)
    }

    pub(crate) fn open() -> Result<Conn> {
        let stream = os::ipc::connect_blocking(&paths::socket())?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        Ok(Conn {
            stream: BufReader::new(stream),
            next: 1,
        })
    }

    /// This computer's member prefix, from the daemon's `status`.
    pub(crate) fn member(&mut self) -> Result<String> {
        Ok(self.call("status", json!({}))?["member_key_short"]
            .as_str()
            .ok_or("status without member_key_short")?
            .to_string())
    }

    pub(crate) fn call(&mut self, op: &str, mut body: Value) -> Result<Value> {
        body["id"] = self.next.into();
        body["op"] = op.into();
        self.next += 1;
        self.stream
            .get_mut()
            .write_all(format!("{body}\n").as_bytes())?;
        let mut line = String::new();
        match self.stream.read_line(&mut line) {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let waited = self.stream.get_ref().read_timeout().ok().flatten();
                Err(no_answer(waited.unwrap_or_default()).into())
            }
            Err(e) => Err(e.into()),
            Ok(_) => Ok(serde_json::from_str(&line)?),
        }
    }
}

/// What a person is told when the daemon does not answer within `waited`.
fn no_answer(waited: Duration) -> String {
    format!(
        "The background service did not answer in {} s. {}",
        waited.as_secs(),
        os::words::NO_ANSWER_HINT
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_person_is_told_when_the_service_is_silent() {
        let said = no_answer(Duration::from_secs(1));
        if cfg!(windows) {
            assert_eq!(
                said,
                "The background service did not answer in 1 s. Try again."
            );
        } else {
            assert_eq!(said, "The background service did not answer in 1 s. If macOS is asking whether lightbulb may read a folder, click Allow, then try again.");
        }
    }

    #[test]
    fn a_daemon_that_does_not_answer_is_a_sentence() {
        let (a, _b) = os::ipc::pair().unwrap();
        let mut conn = Conn {
            stream: BufReader::new(a),
            next: 1,
        };
        conn.wait_up_to(Duration::from_secs(1)).unwrap();
        let e = conn.call("ping", json!({})).unwrap_err().to_string();
        if os::WINDOWS {
            let want = "The background service did not answer in 1 s. Try again.";
            return assert_eq!(e, want);
        }
        assert_eq!(e, "The background service did not answer in 1 s. If macOS is asking whether lightbulb may read a folder, click Allow, then try again.");
    }

    #[test]
    fn capture_on_a_dead_connection_errs_and_the_wrapper_swallows_it() {
        for e in EVENTS
            .into_iter()
            .filter(|e| *e != Event::UserPromptSubmit && !e.waits())
        {
            let (a, b) = os::ipc::pair().unwrap();
            drop(b);
            let mut conn = Conn {
                stream: BufReader::new(a),
                next: 1,
            };
            let p = json!({"tool_name": "Bash", "tool_input": {}, "usage": {"input_tokens": 1}});
            let h = Hook {
                transcript_path: Some(format!(
                    "{}/tests/fixtures/hooks/claude-transcript.jsonl",
                    env!("CARGO_MANIFEST_DIR")
                )),
                ..hook("claude", e)
            };
            assert!(try_capture(&mut conn, &h, &p, &json!({})).is_err(), "{e:?}");
            assert_eq!(capture_on(&mut conn, &h, &p, &json!({})), Some(false));
        }
    }

    #[test]
    fn a_huge_tool_input_is_cut_before_it_is_sent() {
        let (a, b) = os::ipc::pair().unwrap();
        let sent = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(&b).read_line(&mut line).unwrap();
            let _ = (&b).write_all(b"{\"ok\":true,\"stored\":true}\n");
            line
        });
        let mut conn = Conn {
            stream: BufReader::new(a),
            next: 1,
        };
        let p = json!({"tool_name": "Write", "tool_input": {"file_path": "/x/y.rs",
            "content": "x".repeat(2 * 1024 * 1024)}});
        try_capture(
            &mut conn,
            &hook("claude", Event::PostToolUse),
            &p,
            &json!({}),
        )
        .unwrap();
        let line = sent.join().unwrap();
        assert!(line.len() < 8 * 1024, "{}", line.len());
        // What the summary needs is still there.
        let v: Value = serde_json::from_str(&line).unwrap();
        let args: Value = serde_json::from_str(v["args"].as_str().unwrap()).unwrap();
        assert_eq!(args["file_path"], "/x/y.rs");
    }

    #[test]
    fn a_daemon_slow_to_answer_capture_is_not_waited_for() {
        let (a, b) = os::ipc::pair().unwrap();
        // The daemon reads the write and answers it 500 ms later.
        let held = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(&b).read_line(&mut line).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let _ = (&b).write_all(b"{\"ok\":true}\n");
            line
        });
        let mut conn = Conn {
            stream: BufReader::new(a),
            next: 1,
        };
        let t = std::time::Instant::now();
        let session = json!({"cwd": "/p"});
        assert_eq!(
            capture_on(
                &mut conn,
                &hook("claude", Event::SessionStart),
                &json!({}),
                &session
            ),
            None
        );
        let took = t.elapsed();
        assert!(took < Duration::from_millis(100), "{took:?}");
        assert!(held.join().unwrap().contains("capture.session_start"));
    }

    #[test]
    fn a_folder_whose_accents_were_lost_is_found_again() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_str().unwrap();
        for dir in ["Ana María/código", "Ana Mario", "Zoë", "Zoé"] {
            std::fs::create_dir_all(d.path().join(dir)).unwrap();
        }
        let found = |p: &str| on_disk(&format!("{root}/{p}"), 1252).map(PathBuf::from);
        let want = Some(d.path().join("Ana María").join("código"));
        for lost in [
            "Ana María/código",
            "Ana Mar?a/c?digo",
            "Ana Mar??a/c??digo",
            "Ana MarÃ\u{ad}a/cÃ³digo",
        ] {
            assert_eq!(found(lost), want, "{lost}");
        }
        // Two fit, or none: no guess.
        assert_eq!(found("Zo?"), None);
        assert_eq!(found("Ana Mar?a/n?"), None);
        // With nothing lost the folder need not be there.
        assert_eq!(found("gone"), Some(d.path().join("gone")));
        for page in [1252, 936] {
            let found = on_disk("/c:/Users/a b", page);
            assert_eq!(found.as_deref(), Some("c:/Users/a b"));
            assert_eq!(on_disk("", page).as_deref(), Some(""));
        }
    }

    #[test]
    fn a_garbled_folder_is_not_guessed_on_a_two_byte_code_page() {
        let d = tempfile::tempdir().unwrap();
        for dir in ["客户单A", "客户"] {
            std::fs::create_dir(d.path().join(dir)).unwrap();
        }
        let at = |name: &str| d.path().join(name).to_string_lossy().into_owned();
        // `客户单A` misread as 936: its last byte went with the `A`, and it looks like `客户`.
        let misread = at("瀹㈡埛鍗旳");
        assert_eq!(on_disk(&misread, 1252), Some(at("客户")));
        for page in [932, 936, 949, 950, 1361] {
            assert_eq!(on_disk(&misread, page), None, "{page}");
            assert_eq!(on_disk(&at("???A"), page), None, "{page}");
            // Read right, it is itself.
            assert_eq!(on_disk(&at("客户单A"), page), Some(at("客户单A")));
        }
    }

    fn hook(provider: &'static str, event: Event) -> Hook {
        Hook {
            provider,
            event,
            conversation: "c".into(),
            cwd: "/".into(),
            transcript_path: None,
        }
    }

    #[test]
    fn claude_prefers_the_payload_event_name() {
        let p = json!({"session_id": "s1", "cwd": "/p", "hook_event_name": "Stop"});
        let h = normalize("codex", "post-tool-use", &p).unwrap();
        assert_eq!((h.event, h.conversation.as_str()), (Event::Stop, "s1"));
        let h = normalize("claude", "stop", &json!({"session_id": "s1"})).unwrap();
        assert_eq!(h.event, Event::Stop);
        assert!(normalize(
            "claude",
            "stop",
            &json!({"session_id": "s1", "hook_event_name": "PreToolUse"})
        )
        .is_none());
        assert!(normalize("vim", "stop", &p).is_none());
        assert!(normalize("cursor", "nope", &p).is_none());
        let h = normalize(
            "opencode",
            "stop",
            &json!({"session_id": "ses_1", "cwd": "/p"}),
        )
        .unwrap();
        assert_eq!((h.provider, h.event), ("opencode", Event::Stop));
    }

    #[test]
    fn which_events_take_mail() {
        for e in EVENTS {
            let both = e != Event::SessionEnd && !e.waits();
            let tool_or_stop = matches!(e, Event::PostToolUse | Event::Stop);
            assert_eq!(takes_mail(&hook("claude", e)), both);
            assert_eq!(takes_mail(&hook("codex", e)), both);
            assert_eq!(takes_mail(&hook("cursor", e)), tool_or_stop);
            assert_eq!(takes_mail(&hook("grok", e)), tool_or_stop);
            assert_eq!(takes_mail(&hook("opencode", e)), tool_or_stop);
        }
    }

    #[test]
    fn output_shapes() {
        assert_eq!(
            output(&hook("grok", Event::PostToolUse), "t"),
            json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": "t"}})
        );
        assert_eq!(
            output(&hook("codex", Event::UserPromptSubmit), "t"),
            json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": "t"}})
        );
        assert_eq!(
            output(&hook("claude", Event::Stop), "t"),
            json!({"decision": "block", "reason": "t"})
        );
        assert_eq!(
            output(&hook("cursor", Event::PostToolUse), "t"),
            json!({"additional_context": "t"})
        );
        for e in [Event::PostToolUse, Event::Stop] {
            assert_eq!(output(&hook("opencode", e), "t"), json!({"text": "t"}));
        }
    }
}
