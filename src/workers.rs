//! Network workers, host side: what this computer offers and whom it lets start a worker; the
//! start, the registry of running workers, their prompts, stop, deadline and reap, and the
//! result each sends from its own key.

pub mod acp;
pub mod claude;
pub mod codex;
pub mod cursor;
mod driver;
pub mod grok;
pub mod opencode;

pub use driver::{
    driver_for, launchable, Decision, Driver, Outcome, PermissionRequest, Relay, Run,
};

use crate::config::{expand_home, Config};
use crate::daemon::{ipc, Daemon, TeamState};
use crate::holds::{self, signed_record};
use crate::identity::Identity;
use crate::mail::{self, Meta, State};
use crate::os::{self, proc::Group};
use crate::sessions::{self, Key, PROVIDERS};
use crate::store::{Message, Store, Worker};
use crate::{frame, label, Result};
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// What a member may do here: start a worker without asking, be asked, or be refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    Allow,
    Ask,
    Refuse,
}

/// `member`'s policy for starting workers on this computer `me`: its latest standing row
/// (`set_policy`: `always` Allow, `refused` Refuse, `revoked` Ask), else Allow for this
/// computer's own key and Ask for any other. A row naming `me` overrides the built-in Allow.
/// A store error is an error, never an Allow: the caller's transaction rolls back.
pub fn policy_for(store: &Store, me: &str, member: &str) -> Result<Policy> {
    let scope: Option<String> = store
        .conn()
        .query_row(
            "SELECT scope FROM approvals WHERE hold_id IS NULL AND resource IS NULL \
             AND scope IN ('always', 'refused', 'revoked') \
             AND json_extract(record, '$.member') = ?1 ORDER BY rowid DESC LIMIT 1",
            [member],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match scope.as_deref() {
        Some("always") => Policy::Allow,
        Some("refused") => Policy::Refuse,
        Some(_) => Policy::Ask,
        None if member == me => Policy::Allow,
        None => Policy::Ask,
    })
}

/// Records `scope` (`always`, `refused` or `revoked`) for `member`, signed by this computer.
pub fn set_policy(
    store: &Store,
    me: &Identity,
    member: &str,
    scope: &str,
    by: &str,
    now: i64,
) -> Result<()> {
    let verdict = match scope {
        "always" => "allow",
        "refused" => "decline",
        "revoked" => "revoke",
        _ => return Err(format!("no worker policy {scope}").into()),
    };
    let (nonce, record) = signed_record(
        me,
        serde_json::json!({"member": member, "scope": scope, "by": by, "decided_at": now}),
    );
    store.conn().execute(
        "INSERT INTO approvals (hold_id, verdict, scope, \"by\", nonce, decided_at, record) VALUES (NULL, ?1, ?2, ?3, ?4, ?5, ?6)",
        params![verdict, scope, by, nonce, now, record],
    )?;
    Ok(())
}

/// The harnesses `workers_offer` names that this build knows; none while `network_workers`
/// is off (the one gate for taking, starting and publishing workers).
pub fn offers(config: &Config) -> Vec<String> {
    if !config.network_workers {
        return vec![];
    }
    config
        .workers_offer
        .split(',')
        .map(str::trim)
        .filter(|p| PROVIDERS.contains(p))
        .map(String::from)
        .collect()
}

/// The folder workers run in (`~` expanded).
pub fn folder(config: &Config) -> PathBuf {
    expand_home(&config.workers_folder)
}

/// What `take_assign` did with an assignment addressed to a fresh worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// Nothing written; the asker is told this reason (`no_worker`, `busy`, `declined`).
    Refused(&'static str),
    /// Stored, receipt `held`, with this open `holds` row: the caller shows its dialog.
    Held { hold: i64 },
    /// Stored, receipt `stored`: the caller runs `start`.
    Start,
}

/// Decides assignment `assign` (to `<member>/<provider>:new`) on this computer `me` (member
/// short key): refused when this computer does not offer the harness, is running `workers_max`
/// workers, or refuses the asker; else stored (in no mailbox) and either held for the person
/// (their policy for the asker is Ask) or ready to start; a deadline past `now +
/// workers_max_deadline_s` is stored as that. The caller holds the store lock and a transaction.
pub fn take_assign(
    store: &Store,
    config: &Config,
    me: &str,
    assign: &Message,
    now: i64,
) -> Result<Taken> {
    let provider = sessions::split_addr(&assign.to_key)
        .and_then(|(_, rest)| rest.strip_suffix(":new"))
        .unwrap_or_default();
    if !offers(config).iter().any(|p| p == provider) {
        return Ok(Taken::Refused("no_worker"));
    }
    if store.workers(true)?.len() as i64 >= config.workers_max {
        return Ok(Taken::Refused("busy"));
    }
    let member = sessions::member_of(&assign.from_key).unwrap_or_default();
    let verdict = policy_for(store, me, member)?;
    if verdict == Policy::Refuse {
        return Ok(Taken::Refused("declined"));
    }
    let assign = put_capped(store, config, assign, now)?;
    let (from, rid, at) = (&assign.from_key, &assign.request_id, now as u64);
    if verdict == Policy::Allow {
        mail::advance(store.conn(), from, rid, State::Stored, None, None, at)?;
        return Ok(Taken::Start);
    }
    mail::advance(store.conn(), from, rid, State::Held, None, None, at)?;
    let hold = holds::insert(store, assign, member, now)?;
    Ok(Taken::Held { hold: hold.id })
}

/// Stores `assign` with its deadline cut to `now + workers_max_deadline_s` (this host works on
/// a request that long at most, whatever the asker asked); the stored copy.
pub(crate) fn put_capped(
    store: &Store,
    config: &Config,
    assign: &Message,
    now: i64,
) -> Result<Message> {
    let mut assign = assign.clone();
    let cap = now.saturating_add(config.workers_max_deadline_s);
    assign.meta.deadline_at = assign.meta.deadline_at.map(|d| d.min(cap));
    store.put_message(&assign)?;
    Ok(assign)
}

/// The workers this daemon runs, by `workers` row id, and the worker prompts waiting on a
/// person, by hold id.
#[derive(Default)]
pub struct Registry {
    running: Mutex<HashMap<i64, Running>>,
    prompts: Mutex<HashMap<i64, oneshot::Sender<Decision>>>,
}

/// Why a worker is stopped, and by whom.
type Stop = (&'static str, String);

/// A running worker: its process, its group and the channel that tells its task why it stops.
pub struct Running {
    pub pid: u32,
    pub group: Group,
    /// Taken by the first `stop`.
    stop: Option<oneshot::Sender<Stop>>,
}

impl Registry {
    /// Hold `hold` closed with `verdict` (`allow`, `decline`, `expired`; `by` none for an
    /// expiry): a worker waiting on it hears the answer.
    pub fn answered(&self, hold: i64, verdict: &str, by: Option<&str>) {
        let Some(reply) = self.prompts.lock().unwrap().remove(&hold) else {
            return;
        };
        let _ = reply.send(match (verdict, by) {
            (holds::ALLOW, _) => Decision::Allow,
            (_, Some(by)) => Decision::Deny(format!("declined by {by}")),
            (_, None) => Decision::Deny("the prompt expired unanswered".into()),
        });
    }

    fn insert(&self, id: i64, pid: u32, group: Group) -> oneshot::Receiver<Stop> {
        debug_assert!(pid != 0, "a worker's pid is never 0");
        let (tx, rx) = oneshot::channel();
        let run = Running {
            pid,
            group,
            stop: Some(tx),
        };
        self.running.lock().unwrap().insert(id, run);
        rx
    }
}

/// The provider of a `<member>/<provider>:new` address.
pub(crate) fn provider_of(to: &str) -> &str {
    sessions::split_addr(to)
        .and_then(|(_, rest)| rest.strip_suffix(":new"))
        .unwrap_or_default()
}

/// The folder of the worker for assignment `assign_id`: `<workers_folder>/<assign_id>/`. The id
/// is the assignment's message id, a ULID checked on receipt (never a dot name), unique on this
/// host because the store refuses a duplicate message id.
pub fn folder_for(config: &Config, assign_id: &str) -> PathBuf {
    dir_for(&folder(config), assign_id)
}

/// `folder_for` under the workers folder `base`.
pub fn dir_for(base: &Path, assign_id: &str) -> PathBuf {
    base.join(assign_id)
}

/// The worker's stderr: beside its folder (`<base>/<assign_id>.log`), so a worktree never
/// commits it.
pub fn log_for(base: &Path, assign_id: &str) -> PathBuf {
    base.join(format!("{assign_id}.log"))
}

/// Creates `dir` (and its parents) `0700` when it does not exist.
fn private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        os::files::private_dir(dir)?;
    }
    Ok(())
}

/// The first line of a result (and of the first prompt) when a repo hint made no worktree.
pub const NO_WORKTREE: &str =
    "no worktree: no clone of that repo here could check it out; the worker ran in an empty folder";

/// Assignment `id`'s folder, `<base>/<id>/`, new and private (`0700`; one that exists already
/// is an error, `folder exists`): a git worktree when `meta.repo` names a clone right under
/// `base`, on a new branch `meta.branch` (else `lb/<id>`), or, when `meta.branch` exists
/// already, on a new `lb/<id>` based on it; else empty. No fetch. The folder, and whether a
/// repo was hinted but no worktree made. Blocking (git): off the async threads.
pub fn workspace(base: &Path, id: &str, meta: &Meta) -> Result<(PathBuf, bool)> {
    private_dir(base)?;
    let dir = dir_for(base, id);
    if dir.exists() {
        return Err("folder exists".into());
    }
    // One plain name: never a path out of `base`.
    let clone = (meta.repo.as_deref())
        .filter(|r| sessions::word(r, 256) && !r.starts_with('.'))
        .map(|r| base.join(r))
        .filter(|c| c.join(".git").exists());
    let mut made = false;
    if let Some(clone) = clone {
        let add = |branch: &str, from: Option<&str>| {
            os::proc::quiet(&mut std::process::Command::new("git"))
                .arg("-C")
                .arg(&clone)
                .args(["worktree", "add", "-q", "-b", branch])
                .arg(&dir)
                .args(from)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let own = format!("lb/{id}");
        made = match meta.branch.as_deref() {
            Some(b) => add(b, None) || add(&own, Some(b)),
            None => add(&own, None),
        };
        if !made {
            eprintln!("worker {id}: no worktree of its repo; an empty folder");
        }
    }
    if !dir.exists() {
        os::files::new_private_dir(&dir)?;
    }
    os::files::make_private(&dir)?;
    Ok((dir, meta.repo.is_some() && !made))
}

/// The worker's first prompt: assignment `a` framed as an agent gets it from `label`, its
/// header line saying how to answer it.
pub fn first_prompt(label: &str, a: &Message) -> String {
    frame::framed_kind("assign", label, &a.request_id, None, &a.meta, &a.body)
}

/// `start`'s half under the store lock, the one place the cap is kept: assignment `a`, not yet
/// claimed and before its deadline, gets a `starting` row as `session` while its harness is
/// offered and fewer than `workers_max` run; else its receipt is `refused`/`no_worker` (not
/// offered) or `busy` (at the cap; a hold it came through stays closed as it is). The row, or
/// `None` when nothing is to start.
pub fn claim(
    store: &Store,
    config: &Config,
    a: &Message,
    session: &str,
    now: i64,
) -> Result<Option<Worker>> {
    let late = a.meta.deadline_at.is_none_or(|d| now >= d);
    if late || store.worker_by_assignment(&a.id)?.is_some() {
        return Ok(None);
    }
    // Not offered any more (`workers off` since it was held): nothing starts.
    let offered = offers(config).iter().any(|p| p == provider_of(&a.to_key));
    let full = store.workers(true)?.len() as i64 >= config.workers_max;
    if !offered || full {
        let (from, rid, at) = (&a.from_key, &a.request_id, now as u64);
        let why = Some(if offered { "busy" } else { "no_worker" });
        mail::advance(store.conn(), from, rid, State::Refused, why, None, at)?;
        return Ok(None);
    }
    let mut w = Worker {
        id: 0,
        assignment: a.id.clone(),
        session: session.into(),
        provider: provider_of(&a.to_key).into(),
        folder: folder_for(config, &a.id),
        pid: None,
        started_at: now,
        ended_at: None,
        state: "starting".into(),
        by: None,
    };
    w.id = store.insert_worker(&w)?;
    Ok(Some(w))
}

/// Starts the worker for stored assignment `assign_id` (called with no lock held): claims it
/// (`claim`), makes its folder (`workspace`), registers its session `<me>/<provider>:<fresh
/// id>` and spawns its harness; a task (`drive`) hands it the first prompt and sends its
/// result. Nothing starts at the cap (`busy`), or without a driver for the harness
/// (`no_worker`): the refusal's reason, sent to the asker, is returned.
pub fn start(d: &Arc<Daemon>, assign_id: &str) -> Result<Option<&'static str>> {
    let Some(a) = d.store.lock().unwrap().message(assign_id)? else {
        return Err(format!("no assignment {assign_id}").into());
    };
    let provider = provider_of(&a.to_key).to_string();
    let now = ipc::now() as i64;
    // Takes the store lock only to find the program; the person's config is read without it.
    let driver = driver_for(&provider, d.peers.knobs(), &d.claude_home, &d.store);
    let Some(driver) = driver else {
        let (from, rid, at) = (&a.from_key, &a.request_id, now as u64);
        let refused = Some("no_worker");
        let store = d.store.lock().unwrap();
        mail::advance(store.conn(), from, rid, State::Refused, refused, None, at)?;
        drop(store);
        d.peers.outbox.notify_one();
        eprintln!("worker for {assign_id}: no {provider} driver");
        return Ok(Some("no_worker"));
    };
    let label = ipc::sender_label(d, &a); // takes the team lock
    let conv = uuid_v4();
    let key = Key::new(&d.identity.short, &provider, &conv);
    let (claimed, base, asker) = {
        let team = d.team.lock().unwrap();
        let store = d.store.lock().unwrap();
        let member = sessions::member_of(&a.from_key).unwrap_or_default();
        (
            claim(&store, &team.config, &a, &key.0, now)?,
            folder(&team.config),
            team.roster.by_short(member).map(label::name),
        )
    };
    let Some(w) = claimed else {
        d.peers.outbox.notify_one(); // a `busy` or `no_worker` refusal goes to its asker
        eprintln!("worker for {assign_id}: not started");
        let store = d.store.lock().unwrap();
        let r = mail::receipt(&store, &Key(a.from_key.clone()), &a.request_id)?;
        let why = r
            .filter(|r| r.state == State::Refused)
            .and_then(|r| r.reason);
        return Ok(["busy", "no_worker"]
            .into_iter()
            .find(|w| why.as_deref() == Some(*w)));
    };
    let launch = Launch {
        w,
        a,
        driver,
        label,
        conv,
        key,
        base,
        asker,
    };
    tokio::spawn(launch.run(d.clone()));
    Ok(None)
}

/// A claimed worker, to launch.
struct Launch {
    w: Worker,
    a: Message,
    /// Or why its harness cannot run here: the start fails with that.
    driver: std::result::Result<Box<dyn Driver>, &'static str>,
    label: String,
    conv: String,
    key: Key,
    base: PathBuf,
    asker: Option<String>,
}

impl Launch {
    /// Makes the folder (`workspace`, blocking), spawns the harness and registers it
    /// (`register`), then drives it (`drive`); a folder or spawn that fails ends it
    /// `failed`/`error`.
    async fn run(self, d: Arc<Daemon>) {
        let Launch {
            w,
            a,
            driver,
            label,
            conv,
            key,
            base,
            asker,
        } = self;
        let driver = match driver {
            Ok(driver) => driver,
            Err(why) => {
                eprintln!("worker {}: not started: no harness", w.id);
                let o = Outcome {
                    status: "failed",
                    reason: Some("error"),
                    body: why.into(),
                };
                return finish(&d, &w, o, None);
            }
        };
        let (b, id, meta) = (base.clone(), a.id.clone(), a.meta.clone());
        let made = tokio::task::spawn_blocking(move || workspace(&b, &id, &meta)).await;
        let made = made.unwrap_or_else(|e| Err(e.to_string().into()));
        let spawned = made.and_then(|(dir, bare)| {
            if let Some(why) = driver.refuses(&dir) {
                return Err(why.into());
            }
            let argv = driver.argv(&dir, &conv);
            Ok((
                driver::spawn(&argv, &driver.env(), &dir, &log_for(&base, &a.id))?,
                dir,
                argv,
                bare.then_some(NO_WORKTREE),
            ))
        });
        let ((child, group), dir, argv, note) = match spawned {
            Ok(s) => s,
            Err(e) => {
                eprintln!("worker {}: not started: {e}", w.id);
                let o = Outcome {
                    status: "failed",
                    reason: Some("error"),
                    body: format!("the worker could not be started: {e}"),
                };
                return finish(&d, &w, o, None);
            }
        };
        let pid = child.id().unwrap_or_default();
        let now = ipc::now() as i64;
        let stop = {
            let store = d.store.lock().unwrap();
            let Some(stop) = register(&store, &d.workers, &w, pid, &group).unwrap_or_else(|e| {
                eprintln!("worker {}: not registered: {e}", w.id);
                group.kill();
                None
            }) else {
                // Cancelled while it started: killed, and the cancel already closed it.
                eprintln!("worker {}: ended before it ran; killed pid={pid}", w.id);
                return;
            };
            let birth = crate::os::process(pid).ok().map(|p| p.birth_micros as i64);
            let row = store.put_session(&crate::store::Session {
                key: key.0.clone(),
                provider: w.provider.clone(),
                conversation: Some(conv),
                pid: Some(pid.into()),
                birth_micros: birth,
                cwd: dir.to_string_lossy().into(),
                title: Some(format!(
                    "{}'s worker",
                    asker.as_deref().unwrap_or("a teammate")
                )),
                status: "live".into(),
                seen_at: now,
                executable: argv.first().cloned(),
                repo: None,
                branch: None,
                handle: None,
                reason: None,
                ended_at: None,
                waiting_for: None,
                headless: false,
            });
            if let Err(e) = row {
                eprintln!("worker {}: no session row: {e}", w.id);
            }
            stop
        };
        d.presence.notify_one();
        eprintln!("worker {}: running pid={pid} for {}", w.id, a.id);
        let mut prompt = first_prompt(&label, &a);
        if let Some(n) = note {
            prompt = format!("{prompt}\n({n}.)");
        }
        drive(d, w, driver, (child, group), prompt, stop, note).await;
    }
}

/// Registers spawned worker `w` (process `pid`, `group`'s leader): its registry entry, then
/// its row `running`. When the row ended meanwhile (a cancel during the start) its process
/// group is killed, the entry removed, and `None` returned: nothing is to drive or report.
pub fn register(
    store: &Store,
    reg: &Registry,
    w: &Worker,
    pid: u32,
    group: &Group,
) -> Result<Option<oneshot::Receiver<Stop>>> {
    if pid == 0 {
        return Err("the harness exited at once".into());
    }
    let stop = reg.insert(w.id, pid, group.clone());
    let running = store.set_worker_running(w.id, pid);
    if let Ok(true) = running {
        return Ok(Some(stop));
    }
    // Ended meanwhile, or not marked: no entry stays behind (the caller kills on an error).
    reg.running.lock().unwrap().remove(&w.id);
    running?;
    group.kill();
    Ok(None)
}

/// Runs worker `w`'s driver to its end: each permission prompt becomes a hold on the worker's
/// session (`prompt`), a conversation id the harness names re-keys it (`rekey`), a stop is
/// remembered; then its result goes out (`finish`).
async fn drive(
    d: Arc<Daemon>,
    mut w: Worker,
    driver: Box<dyn Driver>,
    (child, group): (tokio::process::Child, Group),
    first_prompt: String,
    mut stop: oneshot::Receiver<Stop>,
    note: Option<&str>,
) {
    let (permission, mut asks) = tokio::sync::mpsc::channel(8);
    let (session, mut named) = oneshot::channel();
    let run = driver.run(
        child,
        group,
        first_prompt,
        Relay {
            permission,
            session,
        },
    );
    tokio::pin!(run);
    let (mut stopped, mut stop_seen, mut named_seen) = (None, false, false);
    let mut outcome = loop {
        // Biased: a conversation id named before a prompt re-keys the worker before its hold.
        tokio::select! {
            biased;
            r = &mut named, if !named_seen => {
                named_seen = true;
                if let Ok(conv) = r {
                    rekey(&d, &mut w, &conv);
                }
            }
            o = &mut run => break o,
            Some(ask) = asks.recv() => prompt(&d, &w, ask),
            r = &mut stop, if !stop_seen => {
                stop_seen = true;
                stopped = r.ok();
            }
        }
    };
    // A stop that raced the harness's own end still names why it ended.
    if !stop_seen {
        stopped = stop.try_recv().ok();
    }
    if let Some(n) = note {
        outcome.body = format!("{n}\n{}", outcome.body);
    }
    finish(&d, &w, outcome, stopped);
}

/// Files worker `w`'s prompt `ask` as a permission hold on its session and shows its dialog;
/// the hold's close answers it (`Registry::answered`), and a prompt the harness withdraws
/// (its reply dropped) closes the hold `expired`.
fn prompt(d: &Arc<Daemon>, w: &Worker, ask: PermissionRequest) {
    let team = d.team.lock().unwrap();
    let store = d.store.lock().unwrap();
    let text = format!("{}: {}", ask.tool, ask.summary);
    match holds::file_permission(&store, &w.session, &text, ipc::now() as i64) {
        Ok(h) => {
            let (tx, rx) = oneshot::channel();
            d.workers.prompts.lock().unwrap().insert(h.id, tx);
            holds::shown(d, &team, &store, &h);
            eprintln!("worker {}: prompt {}", w.id, h.name());
            let (d, id, mut reply) = (d.clone(), h.id, ask.reply);
            tokio::spawn(async move {
                tokio::select! {
                    r = rx => if let Ok(r) = r { let _ = reply.send(r); },
                    _ = reply.closed() => withdrawn(&d, id),
                }
            });
        }
        Err(e) => {
            eprintln!("worker {}: prompt not filed: {e}", w.id);
            let _ = ask
                .reply
                .send(Decision::Deny("the person could not be asked".into()));
        }
    }
}

/// The harness withdrew prompt hold `id`: closed `expired` if still open, its dialog gone.
fn withdrawn(d: &Daemon, id: i64) {
    d.workers.prompts.lock().unwrap().remove(&id);
    let h = {
        let store = d.store.lock().unwrap();
        let sql = "UPDATE holds SET state = 'expired' WHERE id = ?1 AND state = 'open'";
        match store.conn().execute(sql, [id]) {
            Ok(1) => holds::get(&store, id).ok().flatten(),
            _ => None,
        }
    };
    if let Some(h) = h {
        holds::closed(d, &h, "expired", None, None, None);
    }
}

/// The harness named its own conversation id `conv` (Codex): the worker's session is
/// `<me>/<provider>:<conv>` from now on.
fn rekey(d: &Daemon, w: &mut Worker, conv: &str) {
    let key = Key::new(&d.identity.short, &w.provider, conv);
    let store = d.store.lock().unwrap();
    let moved = (|| -> rusqlite::Result<()> {
        let c = store.conn();
        c.execute(
            "UPDATE sessions SET key = ?2, conversation = ?3 WHERE key = ?1",
            params![w.session, key.0, conv],
        )?;
        c.execute(
            "UPDATE workers SET session = ?2 WHERE id = ?1",
            params![w.id, key.0],
        )?;
        Ok(())
    })();
    match moved {
        Ok(()) => w.session = key.0,
        Err(e) => eprintln!("worker {}: not re-keyed: {e}", w.id),
    }
}

/// `named`, taking the team lock (the caller holds none).
pub fn named_here(d: &Daemon, who: &str) -> String {
    match who {
        "local" | "cli" | "dialog" => named(d, &d.team.lock().unwrap(), who),
        _ => who.into(),
    }
}

/// `who` as the asker reads it: this computer's person for a local surface, else as given.
fn named(d: &Daemon, team: &TeamState, who: &str) -> String {
    match who {
        "local" | "cli" | "dialog" => team
            .roster
            .by_short(&d.identity.short)
            .map(label::name)
            .unwrap_or_else(|| who.into()),
        _ => who.into(),
    }
}

/// Worker `w` ended with `o` (or was `stopped`): its result goes to the asker from the
/// worker's own key, unless the worker already answered; its row and session end; its open
/// prompts close `expired`.
fn finish(d: &Arc<Daemon>, w: &Worker, o: Outcome, stopped: Option<Stop>) {
    let (status, reason, state) = match &stopped {
        Some(("cancelled", _)) => ("cancelled", None, "cancelled"),
        Some(("stopped", _)) => ("failed", Some("stopped"), "stopped"),
        Some((r, _)) => ("failed", Some(*r), "failed"),
        None => (o.status, o.reason, o.status),
    };
    let by = stopped.as_ref().map(|(_, by)| by.as_str());
    let mut body = match &stopped {
        Some(("stopped", who)) => {
            let team = d.team.lock().unwrap();
            let line = format!(
                "stopped by {} on {}",
                named(d, &team, who),
                team.config.computer
            );
            format!("{line}\n{}", o.body)
        }
        _ => o.body,
    };
    if body.len() > mail::MAX_TEXT {
        let mut n = mail::MAX_TEXT;
        while !body.is_char_boundary(n) {
            n -= 1;
        }
        body.truncate(n);
    }
    let now = ipc::now();
    // One lock: the result is prepared while the row is live (a worker's reply binds through
    // it), and sent only if this call ended the row (a cancel that ended it first sent none).
    let (prepared, ended, closed) = {
        let store = d.store.lock().unwrap();
        let live = store.worker_by_assignment(&w.assignment);
        let live = live.is_ok_and(|r| r.is_some_and(|r| r.ended_at.is_none()));
        let prepared = match live {
            true => result_for(&store, w, status, reason, &body, now),
            false => Ok(None),
        };
        let at = now as i64;
        let ended = store.end_worker(w.id, state, by, at);
        if let Err(e) = store.end_session(&w.session, at, "job-done", None) {
            eprintln!("worker {}: session not ended: {e}", w.id);
        }
        (
            prepared,
            ended,
            holds::expire_for(&store, &w.session).unwrap_or_default(),
        )
    };
    match (ended, prepared) {
        (Ok(true), Ok(Some(p))) => {
            if let Err(e) = ipc::dispatch(d, &p) {
                eprintln!("worker {}: result not sent: {e}", w.id);
            }
        }
        (Ok(_), Ok(_)) => {}
        (Err(e), _) => eprintln!("worker {}: not ended: {e}", w.id),
        (_, Err(e)) => eprintln!("worker {}: no result: {e}", w.id),
    }
    for h in closed {
        holds::closed(d, &h, "expired", None, None, None);
    }
    d.workers.running.lock().unwrap().remove(&w.id);
    d.presence.notify_one();
    eprintln!("worker {}: {state} ({} bytes)", w.id, body.len());
}

/// Worker `w`'s result (`status`, `reason`, `body`) from its own key to its asker, prepared;
/// none when the worker already answered it itself.
fn result_for(
    store: &Store,
    w: &Worker,
    status: &str,
    reason: Option<&str>,
    body: &str,
    now: u64,
) -> Result<Option<mail::Prepared>> {
    let Some(a) = store.message(&w.assignment)? else {
        return Ok(None);
    };
    if store.result_of(&a.id)?.is_some() {
        return Ok(None); // the worker answered it itself
    }
    let meta = Meta {
        status: Some(status.into()),
        reason: reason.map(Into::into),
        ..Meta::default()
    };
    let (rid, from) = (format!("result-{}", a.id), Key(w.session.clone()));
    let reply_to = Some(a.request_id.as_str());
    let p = mail::prepare(
        store, &from, None, body, &rid, reply_to, "result", meta, now,
    )?;
    Ok(match p {
        mail::Prep::Go(p) => Some(p),
        mail::Prep::Done(r) => {
            eprintln!("worker {}: result {:?} {:?}", w.id, r.state, r.reason);
            None
        }
    })
}

/// A random (version 4) UUID: a worker's conversation id, as the harnesses expect one.
fn uuid_v4() -> String {
    let mut b = rand::random::<[u8; 16]>();
    (b[6], b[8]) = ((b[6] & 0x0f) | 0x40, (b[8] & 0x3f) | 0x80);
    let h = data_encoding::HEXLOWER.encode(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// The person-only ops of `lightbulb workers` (`caller` must be a person):
/// `workers.list` -> `{workers: [{handle, asker, provider, folder, started_at, ended_at?, state,
/// assignment, result_status?}]}`; `workers.show {worker}` -> that row (a handle or an assignment
/// id) with `result`, `conversation`; `workers.stop {worker}`; `workers.off` (stops every running
/// worker); `workers.policy {action?: allow|refuse|revoke, member?}` -> `{members: [{name, short,
/// policy}]}`. `member` is a name, an address, or `self`.
pub fn op(
    id: u64,
    op: &str,
    body: &serde_json::Value,
    d: &Arc<Daemon>,
    caller: ipc::Caller,
) -> ipc::Response {
    use serde_json::json;
    if !caller.is_person() {
        return ipc::refused(id, "not_a_person");
    }
    let me = &d.identity.short;
    let by = named_here(d, "local");
    let list = || -> Result<Vec<serde_json::Value>> {
        let team = d.team.lock().unwrap();
        let store = d.store.lock().unwrap();
        let mut rows = vec![];
        for w in store.workers(false)? {
            let m = store.message(&w.assignment)?;
            let result = store.result_message(&w.assignment)?;
            let handle: Option<String> = store
                .conn()
                .query_row(
                    "SELECT handle FROM sessions WHERE key = ?1",
                    [&w.session],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            rows.push(json!({
                "handle": handle.unwrap_or_else(|| w.assignment.clone()),
                "asker": m.as_ref().map(|m| label::render(&team.roster, me, &m.from_key)),
                "provider": w.provider, "folder": w.folder, "started_at": w.started_at,
                "ended_at": w.ended_at, "state": w.state, "assignment": w.assignment,
                "result_status": result.as_ref().map(|r| r.meta.status.clone().unwrap_or_else(|| "done".into())),
                "result": result.map(|r| r.body),
                "conversation": w.session.split_once(':').map(|(_, c)| c.to_string()),
                "worker": w.id,
            }));
        }
        Ok(rows)
    };
    let found = |rows: Vec<serde_json::Value>| {
        let want = body["worker"].as_str().unwrap_or_default();
        rows.into_iter()
            .rev()
            .find(|r| r["handle"] == want || r["assignment"] == want)
    };
    let fail = |e: Box<dyn std::error::Error + Send + Sync>| {
        eprintln!("{op}: {e}");
        ipc::Response::err(id, ipc::INTERNAL)
    };
    match op {
        "workers.list" => match list() {
            Ok(rows) => ipc::Response::ok(id, json!({ "workers": rows })),
            Err(e) => fail(e),
        },
        "workers.show" => match list().map(found) {
            Ok(Some(w)) => ipc::Response::ok(id, w),
            Ok(None) => ipc::Response::err(id, ipc::NOT_FOUND),
            Err(e) => fail(e),
        },
        "workers.stop" => match list().map(found) {
            Ok(Some(w)) if w["ended_at"].is_null() => {
                match stop(d, w["worker"].as_i64().unwrap_or_default(), "stopped", &by) {
                    Ok(()) => ipc::Response::ok(id, json!({})),
                    Err(e) => fail(e),
                }
            }
            Ok(Some(_)) => ipc::refused(id, "not_running"),
            Ok(None) => ipc::Response::err(id, ipc::NOT_FOUND),
            Err(e) => fail(e),
        },
        "workers.off" => {
            // Every start dialog still up is declined (`no_worker`), then the running stop.
            let declined = {
                let store = d.store.lock().unwrap();
                let ids: Vec<i64> = (holds::open(&store).unwrap_or_default().iter())
                    .filter(|h| h.kind() == holds::Kind::Worker)
                    .map(|h| h.id)
                    .collect();
                decline(&store, &ids, "no_worker", ipc::now() as i64)
            };
            match declined {
                Ok(h) => declined_here(d, &h, "local", None),
                Err(e) => return fail(e),
            }
            let running = d.store.lock().unwrap().workers(true).unwrap_or_default();
            for w in running {
                let _ = stop(d, w.id, "stopped", &by);
            }
            ipc::Response::ok(id, json!({}))
        }
        "workers.policy" => {
            let team = d.team.lock().unwrap();
            let store = d.store.lock().unwrap();
            let members: Vec<_> = team.roster.members.values().collect();
            if let Some(action) = body["action"].as_str() {
                let want = body["member"].as_str().unwrap_or_default();
                let hit: Vec<_> = members
                    .iter()
                    .filter(|m| {
                        want == "self" && m.short == *me
                            || m.short == want
                            || label::name(m).eq_ignore_ascii_case(want)
                    })
                    .collect();
                let scope = match action {
                    "allow" => "always",
                    "refuse" => "refused",
                    "revoke" => "revoked",
                    _ => return ipc::Response::err(id, ipc::BAD_REQUEST),
                };
                let [m] = hit[..] else {
                    return ipc::refused(
                        id,
                        if hit.is_empty() {
                            "no_such_member"
                        } else {
                            "ambiguous_member"
                        },
                    );
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |t| t.as_secs() as i64);
                if let Err(e) = set_policy(&store, &d.identity, &m.short, scope, &by, now) {
                    return fail(e);
                }
            }
            let rows: Vec<_> = members
                .iter()
                .map(|m| {
                    let p = policy_for(&store, me, &m.short).unwrap_or(Policy::Ask);
                    json!({"name": label::name(m), "short": m.short, "self": m.short == *me,
                        "policy": match p { Policy::Allow => "always", Policy::Ask => "ask", Policy::Refuse => "refused" }})
                })
                .collect();
            ipc::Response::ok(id, json!({ "members": rows }))
        }
        _ => ipc::Response::err(id, ipc::BAD_REQUEST),
    }
}

/// Stops worker `worker_id` for `reason` (`stopped`, `cancelled`, `timed_out`) by `by`: its
/// task is told why, its process group is asked to end (SIGTERM; on Windows its stdin closes),
/// and killed 5 s later if any of it is left. A second stop of the same worker does nothing; one
/// not running here is an error.
pub fn stop(d: &Arc<Daemon>, worker_id: i64, reason: &'static str, by: &str) -> Result<()> {
    stop_in(&d.workers, worker_id, reason, by)
}

/// `stop` in registry `reg`.
fn stop_in(reg: &Registry, worker_id: i64, reason: &'static str, by: &str) -> Result<()> {
    let (pid, group, tell) = {
        let mut running = reg.running.lock().unwrap();
        let Some(r) = running.get_mut(&worker_id) else {
            return Err(format!("worker {worker_id} is not running here").into());
        };
        (r.pid, r.group.clone(), r.stop.take())
    };
    let Some(tell) = tell else {
        return Ok(());
    };
    let _ = tell.send((reason, by.into()));
    let below = driver::descendants(pid);
    driver::signal_each(&below, os::proc::TERM);
    group.ask();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        driver::signal_each(&below, os::proc::KILL);
        // ponytail: a group id is reused only once all of its processes are gone and a new
        // leader gets that pid; within 5 s that is not a risk worth a pidfd.
        driver::end_group(&group);
    });
    eprintln!("worker {worker_id}: stopping ({reason})");
    Ok(())
}

/// A person asked to stop worker `session` (the dialog's Stop worker).
pub fn stop_requested(d: &Arc<Daemon>, session: &str, by: &str) {
    let running = d.store.lock().unwrap().worker_by_session(session);
    if let Ok(Some(w)) = running {
        if w.ended_at.is_none() {
            if let Err(e) = stop(d, w.id, "stopped", by) {
                eprintln!("worker {}: {e}", w.id);
            }
        }
    }
}

/// The asker `by` cancelled assignment `assign_id` addressed to a fresh worker: an open start
/// hold is declined (reason `cancelled`, its receipt `refused`/`cancelled`) and its dialog
/// withdrawn; a running worker is stopped (`cancelled`); a row
/// with nothing running here ends `cancelled`.
pub fn cancel(d: &Arc<Daemon>, assign_id: &str, by: &str) -> Result<()> {
    let now = ipc::now() as i64;
    let (declined, cancelled) = {
        let store = d.store.lock().unwrap();
        let ids: Vec<i64> = {
            let mut stmt = (store.conn())
                .prepare("SELECT id FROM holds WHERE message_id = ?1 AND state = 'open'")?;
            let rows = stmt.query_map([assign_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let declined = decline(&store, &ids, "cancelled", now)?;
        let cancelled = cancel_worker(&store, &d.workers, assign_id, by, now);
        (declined, cancelled)
    };
    declined_here(d, &declined, by, Some("cancelled"));
    cancelled?;
    eprintln!("worker for {assign_id}: cancelled");
    Ok(())
}

/// Declines open start holds `ids` (the caller holds the store lock): each asker's receipt is
/// `refused`/`why`. The holds declined.
pub(crate) fn decline(store: &Store, ids: &[i64], why: &str, now: i64) -> Result<Vec<holds::Hold>> {
    let mut declined = vec![];
    for &id in ids {
        let sql = "UPDATE holds SET state = 'declined' WHERE id = ?1 AND state = 'open'";
        if store.conn().execute(sql, [id])? == 0 {
            continue;
        }
        let Some(h) = holds::get(store, id)? else {
            continue;
        };
        // Its asker hears the held assignment went nowhere.
        let (m, at) = (&h.message, now as u64);
        let (from, rid) = (&m.from_key, &m.request_id);
        mail::advance(store.conn(), from, rid, State::Refused, Some(why), None, at)?;
        declined.push(h);
    }
    Ok(declined)
}

/// `decline`'s daemon side, with no lock held: the dialogs withdrawn (declined by `by`), the
/// refused receipts sent.
pub(crate) fn declined_here(d: &Daemon, declined: &[holds::Hold], by: &str, reason: Option<&str>) {
    for h in declined {
        holds::closed(d, h, holds::DECLINE, Some(by), reason, None);
    }
    if !declined.is_empty() {
        d.peers.outbox.notify_one(); // the refused receipts go to their askers
    }
}

/// `cancel`'s worker half, under the store lock the caller holds (`register` takes the same
/// lock, then the registry's, so the two never interleave): a worker registered here is
/// stopped (`cancelled`); one not registered yet (or not here) has its row ended `cancelled`,
/// and a `register` after that kills it.
fn cancel_worker(store: &Store, reg: &Registry, assign_id: &str, by: &str, now: i64) -> Result<()> {
    let Some(w) = store.worker_by_assignment(assign_id)? else {
        return Ok(());
    };
    if w.ended_at.is_none() && !reg.running.lock().unwrap().contains_key(&w.id) && alive(store, &w)
    {
        if let Some(pid) = w.pid {
            driver::signal_each(&driver::descendants(pid), os::proc::TERM);
            match Group::adopt(pid) {
                Some(g) => g.ask(),
                None => eprintln!("worker {}: pid={pid} is not ours to stop", w.id),
            }
        }
        store.end_worker(w.id, "cancelled", Some(by), now)?;
        return Ok(());
    }
    if w.ended_at.is_none() && stop_in(reg, w.id, "cancelled", by).is_err() {
        store.end_worker(w.id, "cancelled", Some(by), now)?;
    }
    Ok(())
}

/// The running workers whose assignment's deadline is at or before `now` are stopped
/// (`timed_out`); from the 60 s mail timer.
pub fn tick(d: &Arc<Daemon>, now: i64) {
    let due: Vec<i64> = {
        let store = d.store.lock().unwrap();
        let past = |w: &Worker| {
            let a = store.message(&w.assignment).ok().flatten();
            a.and_then(|a| a.meta.deadline_at).is_some_and(|t| t <= now)
        };
        let running = store.workers(true).unwrap_or_default();
        running.into_iter().filter(past).map(|w| w.id).collect()
    };
    for id in due {
        if d.workers.running.lock().unwrap().contains_key(&id) {
            let _ = stop(d, id, "timed_out", "deadline");
        }
    }
}

/// Whether worker `w`'s process is still the one it started: its session row's pid and birth.
/// No birth time (or no row) is not alive: an unverified pid is never re-adopted or killed.
fn alive(store: &Store, w: &Worker) -> bool {
    let row = store.session(&w.session).ok().flatten();
    row.and_then(|s| {
        Some((
            u32::try_from(s.pid?).ok()?,
            u64::try_from(s.birth_micros?).ok()?,
        ))
    })
    .is_some_and(|(pid, birth)| sessions::alive(pid, birth))
}

/// `reap`'s store half: the unended workers whose process is gone (to `finish` as failed),
/// and those still alive (to re-adopt: none on Windows, where a worker ends with its daemon).
/// Nothing is written.
pub fn reaped(store: &Store) -> Result<(Vec<Worker>, Vec<Worker>)> {
    Ok(store
        .workers(true)?
        .into_iter()
        .partition(|w| !alive(store, w) || w.pid.and_then(Group::adopt).is_none()))
}

/// At daemon start: each worker whose process is gone ends `failed`/`error` and its asker is
/// sent that result (`finish`: its row and session end, its prompts close); one still running
/// (its own process group outlived the old daemon) is re-adopted with a stop channel and no
/// stream: stopped, or found gone, it ends `failed` with what is known (its output went to the
/// old daemon).
pub fn reap(d: &Arc<Daemon>) {
    let r = reaped(&d.store.lock().unwrap());
    let (dead, adopted) = match r {
        Ok(r) => r,
        Err(e) => return eprintln!("workers: reap: {e}"),
    };
    for w in dead {
        let o = Outcome {
            status: "failed",
            reason: Some("error"),
            body: "the worker's daemon restarted; nothing more came from it".into(),
        };
        // The job must not keep running with no one able to stop it: a tool in its own session
        // outlived the harness (`driver::descendants`), and only its folder still names it.
        driver::signal_each(&driver::running_in(&w.folder), os::proc::TERM);
        finish(d, &w, o, None);
    }
    for w in adopted {
        let Some((pid, group)) = w.pid.and_then(|p| Some((p, Group::adopt(p)?))) else {
            continue; // `reaped` left it with the dead
        };
        let mut stop = d.workers.insert(w.id, pid, group);
        eprintln!("worker {}: re-adopted pid={pid}", w.id);
        let d = d.clone();
        tokio::spawn(async move {
            let gone = || !os::proc::exists(pid);
            let stopped = loop {
                tokio::select! {
                    r = &mut stop => break r.ok(),
                    _ = tokio::time::sleep(Duration::from_secs(5)) => if gone() { break None },
                }
            };
            for _ in 0..12 {
                if gone() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let body = "the worker's output went to a daemon that has since restarted".into();
            let o = Outcome {
                status: "failed",
                reason: Some("error"),
                body,
            };
            finish(&d, &w, o, stopped);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assign(id: &str, rid: &str, from: &str, deadline: i64) -> Message {
        Message {
            id: id.into(),
            request_id: rid.into(),
            from_key: from.into(),
            to_key: "m/claude:new".into(),
            kind: "assign".into(),
            thread: None,
            hops: 0,
            origin: None,
            body: "do it".into(),
            sent_at: 1,
            reply_to: None,
            meta: Meta {
                done_when: Some("tests pass".into()),
                deadline_at: Some(deadline),
                ..Meta::default()
            },
            ..Default::default()
        }
    }

    /// This computer's own key may, unless a standing row names it.
    #[test]
    fn my_own_rows_override_the_built_in_allow() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let id = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(policy_for(&s, "m", "m").unwrap(), Policy::Allow);
        set_policy(&s, &id, "m", "revoked", "me", 1).unwrap();
        assert_eq!(policy_for(&s, "m", "m").unwrap(), Policy::Ask);
        set_policy(&s, &id, "m", "refused", "me", 2).unwrap();
        assert_eq!(policy_for(&s, "m", "m").unwrap(), Policy::Refuse);
        // Another member's row leaves mine alone.
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(&t.path().join("state.db")).unwrap();
        set_policy(&s, &id, "q", "refused", "me", 1).unwrap();
        assert_eq!(policy_for(&s, "m", "m").unwrap(), Policy::Allow);
        assert_eq!(policy_for(&s, "m", "q").unwrap(), Policy::Refuse);
    }

    /// A config offering Claude Code workers (the tests' assignments are to `m/claude:new`).
    fn offering() -> Config {
        Config {
            network_workers: true,
            workers_offer: "claude".into(),
            ..Config::default()
        }
    }

    #[cfg(unix)] // unix only: there are no modes on Windows
    fn mode(p: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn a_worker_folder_is_private_and_per_request() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("work");
        let (f, bare) = workspace(&base, "a1", &Meta::default()).unwrap();
        assert_eq!((f, bare), (base.join("a1"), false));
        let f = base.join("a1");
        #[cfg(unix)] // unix only: there are no modes on Windows
        assert_eq!((mode(&base), mode(&f)), (0o700, 0o700));
        assert!(os::files::is_private(&base).unwrap() && os::files::is_private(&f).unwrap());
        // A second assignment gets its own folder.
        let (g, _) = workspace(&base, "a2", &Meta::default()).unwrap();
        assert_eq!(g, base.join("a2"));
    }

    #[test]
    fn a_repo_hint_makes_a_worktree_of_a_clone_under_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("work");
        let clone = base.join("app");
        std::fs::create_dir_all(&clone).unwrap();
        git(&clone, &["init", "-q"]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let hint = |repo: &str| Meta {
            repo: Some(repo.into()),
            ..Meta::default()
        };
        let (f, bare) = workspace(&base, "a1", &hint("app")).unwrap();
        assert!(!bare);
        #[cfg(unix)] // unix only: there are no modes on Windows
        assert_eq!(mode(&f), 0o700);
        assert!(os::files::is_private(&f).unwrap());
        let list = git(&clone, &["worktree", "list"]);
        // Git may write a Windows path its own way (`C:/`, a long name for a short one).
        assert!(list.lines().any(|l| l.ends_with("[lb/a1]")), "{list}");
        #[cfg(unix)] // unix only: see above
        let shown = f.canonicalize().unwrap();
        #[cfg(unix)] // unix only: on Windows Git writes the path its own way, see above
        assert!(
            list.lines()
                .any(|l| l.starts_with(&*shown.to_string_lossy()) && l.ends_with("[lb/a1]")),
            "{list}"
        );
        // A branch hint naming a branch that exists: a new `lb/<id>` based on it.
        git(&clone, &["branch", "feature"]);
        let branch = Meta {
            branch: Some("feature".into()),
            ..hint("app")
        };
        let (f, bare) = workspace(&base, "a5", &branch).unwrap();
        assert!(!bare);
        let head = git(&f, &["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(head.trim(), "lb/a5");
        // No clone of that name (nor one outside the folder): an empty folder, said so.
        for (id, repo) in [("a2", "nope"), ("a3", "../app"), ("a4", "..")] {
            let (f, bare) = workspace(&base, id, &hint(repo)).unwrap();
            assert_eq!(std::fs::read_dir(&f).unwrap().count(), 0, "{repo}");
            assert!(bare, "{repo}");
        }
    }

    #[test]
    fn the_folder_is_named_by_the_assignment_id_and_refuses_dot_names() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("work");
        let config = Config {
            workers_folder: base.to_string_lossy().into(),
            ..offering()
        };
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let id = ulid::Ulid::generate().to_string();
        let a = assign(&id, "..", "p/codex:a", 100);
        let w = claim(&s, &config, &a, "m/claude:w1", 10).unwrap().unwrap();
        assert_eq!(w.folder, base.join(&id));
        assert_eq!(folder_for(&config, &id), base.join(&id));
        let (f, _) = workspace(&base, &id, &Meta::default()).unwrap();
        assert_eq!(f, base.join(&id));
        // Nothing outside the workers folder was touched, and only its folder is in it.
        let names = |d: &Path| {
            let mut v: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into())
                .collect();
            v.sort();
            v
        };
        let mut outside = names(dir.path());
        outside.retain(|n| !n.starts_with("state.db"));
        assert_eq!(outside, ["work"]);
        assert_eq!(names(&base), std::slice::from_ref(&id));
        // An existing folder is never reused: the start fails.
        let again = workspace(&base, &id, &Meta::default()).unwrap_err();
        assert_eq!(again.to_string(), "folder exists");
        assert_eq!(log_for(&base, &id), base.join(format!("{id}.log")));
    }

    #[tokio::test]
    async fn a_cancel_during_the_start_window_kills_the_worker() {
        #[cfg(unix)] // unix only: there are no signals on Windows
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let reg = Registry::default();
        let config = offering();
        let a = assign("a1", "r1", "p/codex:a", 100);
        let w = claim(&s, &config, &a, "m/claude:w1", 10).unwrap().unwrap();
        // The cancel lands after the claim, before the spawned worker registers.
        s.end_worker(w.id, "cancelled", Some("p/codex:a"), 11)
            .unwrap();
        let argv = driver::tests::sleeper(30);
        let log = dir.path().join("w.log");
        let (mut child, group) = driver::spawn(&argv, &[], dir.path(), &log).unwrap();
        let pid = child.id().unwrap();
        assert!(register(&s, &reg, &w, pid, &group).unwrap().is_none());
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("the worker's process is killed")
            .unwrap();
        #[cfg(unix)] // unix only: there are no signals on Windows
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(!status.success());
        assert!(reg.running.lock().unwrap().is_empty());
        let row = s.worker_by_assignment("a1").unwrap().unwrap();
        assert_eq!((row.state.as_str(), row.pid), ("cancelled", None));
        assert!(s.workers(true).unwrap().is_empty());
        // Not cancelled: registered and running; a pid 0 is never registered (nor killed).
        let b = assign("a2", "r2", "p/codex:a", 100);
        let w = claim(&s, &config, &b, "m/claude:w2", 10).unwrap().unwrap();
        let (mut child, group) = driver::spawn(&argv, &[], dir.path(), &log).unwrap();
        let pid = child.id().unwrap();
        assert!(register(&s, &reg, &w, pid, &group).unwrap().is_some());
        assert_eq!(s.workers(true).unwrap()[0].state, "running");
        assert!(register(&s, &reg, &w, 0, &group).is_err());
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn a_cancel_racing_registration_still_stops_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let reg = Registry::default();
        let a = assign("a1", "r1", "p/codex:a", 100);
        let w = claim(&s, &offering(), &a, "m/claude:w1", 10)
            .unwrap()
            .unwrap();
        let argv = driver::tests::sleeper(30);
        let (mut child, group) =
            driver::spawn(&argv, &[], dir.path(), &dir.path().join("w.log")).unwrap();
        // Registered first: the cancel stops it (its task hears why) and leaves the row live
        // for the task's own end.
        let mut stop = register(&s, &reg, &w, child.id().unwrap(), &group)
            .unwrap()
            .unwrap();
        cancel_worker(&s, &reg, "a1", "p/codex:a", 11).unwrap();
        assert_eq!(stop.try_recv().unwrap(), ("cancelled", "p/codex:a".into()));
        // On Windows this one hears no ask (no driver closes its stdin): it is killed after 5 s.
        let wait = Duration::from_secs(if cfg!(windows) { 10 } else { 5 });
        let status = tokio::time::timeout(wait, child.wait())
            .await
            .expect("the worker's process is stopped")
            .unwrap();
        #[cfg(unix)] // unix only: there are no signals on Windows
        use std::os::unix::process::ExitStatusExt;
        #[cfg(unix)] // unix only: there are no signals on Windows
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert!(!status.success());
        assert_eq!(
            s.worker_by_assignment("a1").unwrap().unwrap().ended_at,
            None
        );
        // Not registered yet: the row ends, and a register after it kills the process.
        let b = assign("a2", "r2", "p/codex:a", 100);
        let w = claim(&s, &offering(), &b, "m/claude:w2", 10)
            .unwrap()
            .unwrap();
        cancel_worker(&s, &reg, "a2", "p/codex:a", 12).unwrap();
        let row = s.worker_by_assignment("a2").unwrap().unwrap();
        assert_eq!((row.state.as_str(), row.ended_at), ("cancelled", Some(12)));
        let (mut child, group) =
            driver::spawn(&argv, &[], dir.path(), &dir.path().join("w.log")).unwrap();
        assert!(register(&s, &reg, &w, child.id().unwrap(), &group)
            .unwrap()
            .is_none());
        let status = child.wait().await.unwrap();
        #[cfg(unix)] // unix only: there are no signals on Windows
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(!status.success());
        // A finished row is never ended twice: the second end changes nothing.
        assert!(!s.end_worker(w.id, "failed", None, 13).unwrap());
        assert_eq!(
            s.worker_by_assignment("a2").unwrap().unwrap().state,
            "cancelled"
        );
    }

    #[test]
    fn the_first_prompt_is_the_assignment_frame() {
        let p = first_prompt("Aden's Codex", &assign("a1", "r1", "p/codex:a", 100));
        assert!(
            p.starts_with("[Lightbulb assignment from Aden's Codex"),
            "{p}"
        );
        assert!(p.contains("\"doneWhen\""), "{p}");
        // Exactly one reply line, with the real request id.
        assert_eq!(p.matches("reply_to=").count(), 1, "{p}");
        assert!(
            p.contains("\nReply to this assignment with reply_to=\"r1\" "),
            "{p}"
        );
    }

    /// A worker of this process for `assign_id`, as session `key`; `alive` picks this
    /// process's real birth time, else a wrong one.
    fn worker_row(s: &Store, assign_id: &str, key: &str, alive: bool) -> i64 {
        let me = std::process::id();
        let birth = crate::os::process(me).unwrap().birth_micros as i64;
        s.put_session(&crate::store::Session {
            key: key.into(),
            provider: "claude".into(),
            conversation: Some("w".into()),
            pid: Some(me.into()),
            birth_micros: Some(if alive { birth } else { 1 }),
            cwd: "/".into(),
            title: None,
            status: "live".into(),
            seen_at: 0,
            executable: None,
            repo: None,
            branch: None,
            handle: None,
            reason: None,
            ended_at: None,
            waiting_for: None,
            headless: false,
        })
        .unwrap();
        s.insert_worker(&Worker {
            id: 0,
            assignment: assign_id.into(),
            session: key.into(),
            provider: "claude".into(),
            folder: "/f".into(),
            pid: Some(me),
            started_at: 1,
            ended_at: None,
            state: "running".into(),
            by: None,
        })
        .unwrap()
    }

    /// Nothing is taken over where a worker ends with its daemon, not even a live pid.
    #[test]
    fn a_restarted_daemon_reports_a_lost_worker_failed() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        worker_row(&s, "a1", "m/claude:w1", false);
        worker_row(&s, "a2", "m/claude:w2", true);
        let (dead, adopted) = reaped(&s).unwrap();
        let ids = |v: &[Worker]| v.iter().map(|w| w.assignment.clone()).collect::<Vec<_>>();
        match Group::adopt(std::process::id()) {
            None => assert_eq!(
                (ids(&dead), adopted.len()),
                (vec!["a1".into(), "a2".into()], 0)
            ),
            Some(_) => assert_eq!(
                (ids(&dead), ids(&adopted)),
                (vec!["a1".into()], vec!["a2".into()])
            ),
        }
    }

    #[cfg(unix)] // unix only: nothing is re-adopted on Windows (the test above)
    #[test]
    fn a_restarted_daemon_reaps_a_worker_whose_process_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let gone = worker_row(&s, "a1", "m/claude:w1", false);
        let live = worker_row(&s, "a2", "m/claude:w2", true);
        let (dead, adopted) = reaped(&s).unwrap();
        // The dead one is left for `finish` (it sends the result and ends the row).
        assert_eq!(dead.iter().map(|w| w.id).collect::<Vec<_>>(), [gone]);
        let w = s.worker_by_assignment("a1").unwrap().unwrap();
        assert_eq!((w.state.as_str(), w.ended_at), ("running", None));
        // The live one is re-adopted, untouched.
        assert_eq!(adopted.iter().map(|w| w.id).collect::<Vec<_>>(), [live]);
        // A live pid with no birth time on record is not verified: never re-adopted.
        s.conn()
            .execute(
                "UPDATE sessions SET birth_micros = NULL WHERE key = 'm/claude:w2'",
                [],
            )
            .unwrap();
        let (dead, adopted) = reaped(&s).unwrap();
        assert_eq!(dead.len(), 2);
        assert!(adopted.is_empty());
    }

    const BYPASS: [&str; 14] = [
        "--dangerously-skip-permissions",
        "--dangerously-bypass-approvals-and-sandbox",
        "bypassPermissions",
        "--approve-for-me",
        "--force",
        "--yolo",
        "--always-approve",
        "--auto-review",
        "--approve-mcps",
        "--trust",
        "--auto",
        "dontAsk",
        "--cors",
        "--mdns",
    ];

    /// A driver whose argv is fixed.
    struct Fake(Vec<String>);

    impl Driver for Fake {
        fn argv(&self, _folder: &Path, _session_id: &str) -> Vec<String> {
            self.0.clone()
        }
        fn run(
            self: Box<Self>,
            _c: tokio::process::Child,
            _g: Group,
            _p: String,
            _r: Relay,
        ) -> Run {
            Box::pin(async {
                Outcome {
                    status: "done",
                    reason: None,
                    body: String::new(),
                }
            })
        }
    }

    /// Each tool's driver over its fake, started as the tool is (on Windows through a `.cmd`
    /// shim) from a home with a space, an accent and an apostrophe: it asks, is allowed, and
    /// answers.
    #[tokio::test]
    async fn a_worker_runs_under_a_home_with_a_space_and_an_accent() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("Ana María O'Neil");
        let folder = home.join("work/a1");
        std::fs::create_dir_all(&folder).unwrap();
        let s = Store::open(&d.path().join("state.db")).unwrap();
        fn no<T>(why: &str) -> T {
            panic!("{why}")
        }
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workers");
        let bash = serde_json::json!({"tool": "Bash", "input": {"command": "ls"}});
        let acp = serde_json::json!({"kind": "execute", "title": "ls"});
        let opencode = serde_json::json!({"type": "bash", "pattern": "ls", "title": "ls"});
        for (provider, fake, ask, allowed) in [
            ("claude", "claude", bash, "allow"),
            ("codex", "codex", "ls".into(), "accept"),
            ("cursor", "acp", acp.clone(), "allow_once"),
            ("grok", "acp", acp, "allow_once"),
            ("opencode", "opencode", opencode, "once"),
        ] {
            let name = |ext: &str| format!("fake-{fake}.{ext}");
            for file in [name("py"), name("cmd")] {
                let (from, to) = (fixtures.join(&file), home.join(&file));
                match cfg!(windows) {
                    true => drop(std::fs::copy(from, to).unwrap()),
                    // A link: a file this process wrote may not exec yet on Linux (ETXTBSY).
                    false => drop(os::files::symlink(&from, &to)),
                }
            }
            let program = home.join(name(if cfg!(windows) { "cmd" } else { "py" }));
            let steps = serde_json::json!([{"ask": ask}, {"result": "héllo {last}"}]).to_string();
            let p = Some(program.as_path());
            let driver: Box<dyn Driver> = match provider {
                "claude" => Box::new(claude::Claude::here(p, &home, &s).unwrap_or_else(no)),
                "codex" => Box::new(codex::Codex::here(p, &home, &s).unwrap_or_else(no)),
                "cursor" => Box::new(cursor::here(p, &home, &s).unwrap_or_else(no)),
                "grok" => Box::new(grok::here(p, &home, &s).unwrap_or_else(no)),
                _ => Box::new(opencode::here(p, &home, &s).unwrap_or_else(no)),
            };
            let mut env = driver.env();
            env.extend([
                ("FAKE_CLAUDE_SCRIPT", Some(steps.clone())),
                ("FAKE_CODEX_SCRIPT", Some(steps.clone())),
                ("FAKE_OPENCODE_SCRIPT", Some(steps.clone())),
                ("FAKE_ACP_SCRIPT", Some(steps)),
                ("FAKE_ACP_HARNESS", Some(provider.into())),
            ]);
            let argv = driver.argv(&folder, "s1");
            let log = home.join(format!("{provider}.log"));
            let (child, group) = driver::spawn(&argv, &env, &folder, &log).unwrap();
            let (permission, mut asks) = tokio::sync::mpsc::channel::<PermissionRequest>(8);
            let person = tokio::spawn(async move {
                let ask = asks.recv().await.unwrap();
                ask.reply.send(Decision::Allow).unwrap();
            });
            let relay = Relay {
                permission,
                session: oneshot::channel().0,
            };
            let run = driver.run(child, group.clone(), "do it".into(), relay);
            let o = tokio::time::timeout(Duration::from_secs(40), run).await;
            let said = || std::fs::read_to_string(&log).unwrap_or_default();
            let o = o.unwrap_or_else(|_| panic!("{provider}: {}", said()));
            assert_eq!(o.body, format!("héllo {allowed}"), "{provider}: {}", said());
            assert_eq!(o.status, "done", "{provider}");
            person.await.unwrap();
        }
    }

    #[test]
    fn no_launch_argv_contains_a_bypass_flag() {
        let folder = Path::new("/w/r1");
        let peers = crate::net::Peers::default();
        let dir = tempfile::tempdir().unwrap();
        let s = std::sync::Mutex::new(Store::open(&dir.path().join("state.db")).unwrap());
        assert!(launchable(
            &claude::Claude::new("claude".into()).argv(folder, "s1")
        ));
        for provider in ["claude", "codex", "cursor", "grok", "opencode"] {
            if let Some(Ok(d)) = driver_for(provider, peers.knobs(), dir.path(), &s) {
                let argv = d.argv(folder, "s1");
                assert!(launchable(&argv), "{provider}: {argv:?}");
            }
        }
        assert!(launchable(
            &Fake(vec!["claude".into(), "-p".into()]).argv(folder, "s")
        ));
        for flag in BYPASS {
            let argv = vec!["claude".into(), format!("--permission-mode={flag}")];
            assert!(!launchable(&argv), "{flag}");
            assert!(!launchable(&["x".into(), flag.into()]), "{flag}");
        }
    }

    #[test]
    fn start_refuses_busy_under_the_cap_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let config = Config {
            workers_max: 1,
            ..offering()
        };
        let (a, b) = (
            assign("a1", "r1", "p/codex:a", 100),
            assign("a2", "r2", "q/codex:b", 100),
        );
        for m in [&a, &b] {
            s.put_message(m).unwrap();
            mail::advance(
                s.conn(),
                &m.from_key,
                &m.request_id,
                State::Stored,
                None,
                None,
                1,
            )
            .unwrap();
        }
        let first = claim(&s, &config, &a, "m/claude:w1", 10).unwrap().unwrap();
        assert_eq!(
            (first.state.as_str(), first.session.as_str()),
            ("starting", "m/claude:w1")
        );
        assert!(claim(&s, &config, &b, "m/claude:w2", 10).unwrap().is_none());
        let r = mail::receipt(&s, &crate::sessions::Key(b.from_key.clone()), "r2")
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.state, r.reason.as_deref()),
            (State::Refused, Some("busy"))
        );
        assert_eq!(s.workers(true).unwrap().len(), 1);
        // Claimed once: a second start of the same assignment starts nothing.
        let config = Config {
            workers_max: 3,
            ..config
        };
        assert!(claim(&s, &config, &a, "m/claude:w3", 11).unwrap().is_none());
        // Past its deadline: not started.
        let late = assign("a3", "r3", "p/codex:a", 5);
        s.put_message(&late).unwrap();
        assert!(claim(&s, &config, &late, "m/claude:w4", 10)
            .unwrap()
            .is_none());
    }

    #[test]
    fn start_refuses_a_harness_no_longer_offered() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let a = assign("a1", "r1", "p/codex:a", 100);
        s.put_message(&a).unwrap();
        mail::advance(s.conn(), &a.from_key, "r1", State::Held, None, None, 1).unwrap();
        // `workers off`, an offer of Codex only, or network workers turned off since the
        // assignment was held.
        for (offer, on) in [("", true), ("codex", true), ("claude", false)] {
            let config = Config {
                network_workers: on,
                workers_offer: offer.into(),
                ..Config::default()
            };
            assert!(claim(&s, &config, &a, "m/claude:w1", 10).unwrap().is_none());
            let r = mail::receipt(&s, &crate::sessions::Key(a.from_key.clone()), "r1")
                .unwrap()
                .unwrap();
            assert_eq!(
                (r.state, r.reason.as_deref()),
                (State::Refused, Some("no_worker")),
                "{offer:?} {on}"
            );
        }
        assert!(s.workers(false).unwrap().is_empty());
    }

    /// Only standing member rows count: a hold's answer (which names this computer as
    /// `member`) and a retired rules exception (with a `resource`) do not. A store that cannot
    /// be read is an error, never an Allow.
    #[test]
    fn policy_for_reads_standing_rows_only_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let me = Identity::load_or_create(dir.path()).unwrap();
        let (mine, bob) = (me.key.as_str(), "bobkey");
        let rec = |m: &str| serde_json::json!({"member": m}).to_string();
        store
            .conn()
            .execute(
                "INSERT INTO approvals (hold_id, verdict, scope, \"by\", nonce, decided_at, record) \
                 VALUES (1, 'decline', 'refused', 'local', 'n1', 1, ?1)",
                [rec(mine)],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO approvals (hold_id, verdict, scope, \"by\", nonce, decided_at, record, \
                 resource) VALUES (NULL, 'allow', 'always', 'local', 'n2', 2, ?1, 'session:x')",
                [rec(bob)],
            )
            .unwrap();
        assert_eq!(policy_for(&store, mine, mine).unwrap(), Policy::Allow);
        assert_eq!(policy_for(&store, mine, bob).unwrap(), Policy::Ask);
        store.conn().execute("DROP TABLE approvals", []).unwrap();
        assert!(policy_for(&store, mine, mine).is_err());
        assert!(policy_for(&store, mine, bob).is_err());
    }

    #[test]
    fn policy_defaults_and_latest_record_wins() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let me = Identity::load_or_create(dir.path()).unwrap();
        let (mine, bob) = (me.key.as_str(), "bobkey");
        assert_eq!(policy_for(&store, mine, mine).unwrap(), Policy::Allow);
        assert_eq!(policy_for(&store, mine, bob).unwrap(), Policy::Ask);
        for (scope, want, now) in [
            ("always", Policy::Allow, 1),
            ("refused", Policy::Refuse, 2),
            ("revoked", Policy::Ask, 3),
        ] {
            set_policy(&store, &me, bob, scope, "me", now).unwrap();
            assert_eq!(policy_for(&store, mine, bob).unwrap(), want, "{scope}");
        }
        // Another member's record does not touch bob's; the signature verifies.
        assert_eq!(policy_for(&store, mine, "carol").unwrap(), Policy::Ask);
        let rec: String = store
            .conn()
            .query_row(
                "SELECT record FROM approvals ORDER BY rowid DESC",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&rec).unwrap();
        assert!(crate::identity::verify(
            &me.key,
            &v,
            v["sig"].as_str().unwrap()
        ));
    }

    #[cfg(unix)] // unix only: no worker survives its daemon on Windows
    #[tokio::test]
    async fn ordinary_cancel_stops_a_verified_survivor_and_closes_its_hold() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity::load_or_create(dir.path()).unwrap();
        let (dialogs, answers) = crate::dialog::Queue::headless();
        let d = Arc::new(Daemon {
            dir: dir.path().to_path_buf(),
            store: Mutex::new(Store::open(&dir.path().join("state.db")).unwrap()),
            identity,
            team: Mutex::new(TeamState {
                roster: Default::default(),
                config: offering(),
                off: vec![],
            }),
            claude_home: dir.path().to_path_buf(),
            events: tokio::sync::broadcast::channel(32).0,
            shutdown: Default::default(),
            mail: Default::default(),
            mailbox_locks: Mutex::default(),
            push_failed: Mutex::default(),
            peers: Default::default(),
            dialogs,
            dialog_answers: Mutex::new(Some(answers)),
            answered_by: Mutex::default(),
            confirms: Mutex::default(),
            agent_invites: Mutex::default(),
            roster_changed: Default::default(),
            joining: tokio::sync::Mutex::new(()),
            codes: Mutex::default(),
            presence: Default::default(),
            built: Mutex::default(),
            latest: Mutex::default(),
            workers: Default::default(),
            listing: Default::default(),
        });
        let argv: Vec<String> = ["/bin/sleep", "30"].map(String::from).into();
        let (mut child, _group) =
            driver::spawn(&argv, &[], dir.path(), &dir.path().join("worker.log")).unwrap();
        let pid = child.id().unwrap();
        let mut events = d.events.subscribe();
        let hold = {
            let store = d.store.lock().unwrap();
            let id = worker_row(&store, "survivor", "m/claude:survivor", true);
            store.set_worker_running(id, pid).unwrap();
            let birth = crate::os::process(pid).unwrap().birth_micros as i64;
            store.conn().execute(
                "UPDATE sessions SET pid = ?1, birth_micros = ?2 WHERE key = 'm/claude:survivor'",
                params![pid, birth],
            ).unwrap();
            let a = assign("survivor", "r-survivor", "p/codex:a", i64::MAX);
            store.put_message(&a).unwrap();
            holds::insert(&store, a, "peer", 10).unwrap()
        };
        cancel(&d, "survivor", "local").unwrap();
        assert_eq!(events.try_recv().unwrap()["event"], "hold_closed");
        {
            let store = d.store.lock().unwrap();
            assert_eq!(
                holds::get(&store, hold.id).unwrap().unwrap().state,
                "declined"
            );
            let w = store.worker_by_assignment("survivor").unwrap().unwrap();
            assert_eq!(w.state, "cancelled");
            assert!(w.ended_at.is_some());
            assert!(reaped(&store).unwrap().1.is_empty());
        }
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }
}
