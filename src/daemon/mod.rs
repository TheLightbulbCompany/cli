pub mod ipc;
pub mod net_ops;

use crate::agents::listing::{self, Listed};
use crate::agents::{claude, codex};
use crate::config::Config;
use crate::identity::Identity;
use crate::sessions::{self, Key, Tier};
use crate::{cli, dialog, frame, mail, net, os, paths, roster, store::Store, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify};

/// The team this computer is in, and its settings: replaced at runtime (join, leave, reload).
pub struct TeamState {
    /// The replayed roster, replaced by every write (`net_ops`), never replayed per op.
    pub roster: roster::Roster,
    pub config: Config,
    /// `config.folders_off`, as `folder` stored them (canonical): what `register` and the presence
    /// compare a session's folder with. Set with `config` (`set_config`).
    pub off: Vec<PathBuf>,
}

impl TeamState {
    /// Takes `config` and its canonical `off` (computed before the lock: `canonical` is a
    /// syscall); whether either changed (a folder may resolve anew with the file unchanged).
    pub fn set_config(&mut self, config: Config, off: Vec<PathBuf>) -> bool {
        let changed = self.config != config || self.off != off;
        self.off = off;
        self.config = config;
        changed
    }
}

/// `config.folders_off` as `folder` stored them (already canonical; lowercased again, a string
/// change), so the daemon makes no filesystem call on them: `TeamState::set_config`'s `off`.
pub fn canonical_off(config: &Config) -> Vec<PathBuf> {
    config
        .folders_off
        .iter()
        .map(|o| crate::presence::lower(o.clone()))
        .collect()
}

/// What every connection handler shares.
pub struct Daemon {
    /// The state dir.
    pub dir: PathBuf,
    pub store: Mutex<Store>,
    pub identity: Identity,
    pub team: Mutex<TeamState>,
    /// Where Claude Code's `.claude/` lives: `$LIGHTBULB_CONNECT_CLAUDE_HOME`, else the home dir.
    pub claude_home: PathBuf,
    /// Pushed to every `subscribe`d connection as `{"event": ...}` frames.
    pub events: broadcast::Sender<Value>,
    pub shutdown: Notify,
    /// Poked after every accepted `send`, so a waiting `inbox` looks again.
    pub mail: Notify,
    /// One lock per recipient key, held while its mail is pushed or taken.
    /// ponytail: never pruned (one entry per key ever written to); prune when keys churn.
    pub mailbox_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Keys whose last push failed (more recently than one succeeded).
    pub push_failed: Mutex<HashSet<String>>,
    /// The member connections (`net`).
    pub peers: net::Peers,
    /// The person's OS dialogs, one at a time.
    pub dialogs: dialog::Queue,
    /// `dialogs`' answers, for the task that routes them (admission, holds) to take.
    pub dialog_answers: Mutex<Option<dialog::Answers>>,
    /// What waits for the person's answer to an agent's `team.join` or `team.invite`, by dialog id
    /// (`admission::ask_person`).
    pub confirms: Mutex<HashMap<&'static str, tokio::sync::oneshot::Sender<Option<String>>>>,
    /// Ticket id -> the agent session that minted that link: when it is used, its person is
    /// told (Keep/Remove). In memory: a restart forgets the notice, never the invite.
    pub agent_invites: Mutex<HashMap<String, String>>,
    /// Which surface answered each join request and hold (`J<n>`/`H<n>` -> `dialog`/`cli`),
    /// for the log and for `approve`'s "already answered" (in memory: what a person asks
    /// right after).
    pub answered_by: Mutex<HashMap<String, &'static str>>,
    /// Poked on every roster install (`net_ops::install`): waiters look again.
    pub roster_changed: Notify,
    /// Held while a `team.join` runs: one at a time.
    pub joining: tokio::sync::Mutex<()>,
    /// The live invite-code listeners (`code`), at most a few.
    pub codes: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Poked on a local session change: the presence sender (`presence::run`) looks again.
    pub presence: Notify,
    /// The presence last built (`presence::run`), sent stamped after each `hello`.
    pub built: Mutex<Option<net::frames::Frame>>,
    /// Each member's latest presence (`peers_sessions` is its copy across restarts).
    pub latest: Mutex<HashMap<String, crate::presence::Latest>>,
    /// The network workers running here (`workers`).
    pub workers: crate::workers::Registry,
    /// Claude's own session listing, last read (`current`).
    pub listing: Arc<Mutex<ListingCache>>,
}

/// `claude agents --json --all` as last read; `rows` is `None` before the first read ends and
/// after one fails.
#[derive(Default)]
pub struct ListingCache {
    pub at: Option<Instant>,
    pub rows: Option<Vec<Listed>>,
    /// The unix second the last read began: what `rows` can know about.
    pub read_at: i64,
    /// A hook event that changes what the listing says since the last read began: read again
    /// sooner.
    pub dirty: bool,
    /// A read is running (at most one, on its own thread).
    pub refreshing: bool,
    /// The last read failed and has been logged: one line per streak.
    pub failing: bool,
    /// The read whose finished jobs have been written (`ipc::live_sessions`).
    pub recorded: Option<Instant>,
}

/// How often Claude's listing is read while a pid file says Claude is running and no hook has news.
const IDLE_READ: u64 = 30;
/// How long after a read began the next is due while a session waits: an approved long tool has
/// no hook to say so. From when it began, so the 5 s tick takes each one.
const WAITING_READ: i64 = 5;

/// Whether a session still waits as far as anyone knows: for a row a hook says waits
/// (`store::waiting_rows`), no read has begun since, or the last one says it waits too. Once a
/// newer read says otherwise it no longer shows as waiting, though the row says so until its next
/// hook: a long tool is not polled every 5 s for its whole run.
fn still_waits(waiting: &[(String, i64)], rows: Option<&[Listed]>, read_at: i64) -> bool {
    waiting.iter().any(|(conversation, seen_at)| {
        read_at <= *seen_at
            || rows.into_iter().flatten().any(|l| {
                l.conversation == *conversation
                    && (l.status.as_deref() == Some("waiting")
                        || l.state.as_deref() == Some("blocked"))
            })
    })
}

/// Whether a read is due, `age` after the last ended (`None`: there has been none), `began_ago`
/// seconds after it began.
fn read_due(
    age: Option<Duration>,
    began_ago: i64,
    dirty: bool,
    running: bool,
    waits: bool,
) -> bool {
    let older = |s| age.is_none_or(|a| a > Duration::from_secs(s));
    (dirty && older(2))
        || older(60)
        || (running && older(IDLE_READ))
        || (waits && began_ago >= WAITING_READ)
}

/// Claude's listing as last read, at once: never runs `claude` here, and never holds the lock
/// across it. Starts a read when the last is older than 30 s, 5 s while a session waits
/// (`still_waits`), or 2 s after a hook event that changes what the listing says (`dirty`), or 60 s while no pid file says Claude is running (each
/// read costs about 0.2 s of CPU and a 155 MB spike); until the first ends, `None` (the pid
/// files). A failed read counts as a read: a hung `claude` is asked once per 30 s, or 60 s with
/// no pid file, so what this returns may be up to 60 s old. Ends of live rows do not wait for
/// it: they come from pid liveness on the 5 s tick. `None` when the Claude home is not `HOME` (a
/// test's): `claude` lists `HOME`'s sessions, not those.
pub(crate) fn current(daemon: &Daemon) -> Option<Vec<Listed>> {
    current_at(daemon).map(|(rows, _)| rows)
}

/// `current`, with the unix second that read began.
pub(crate) fn current_at(daemon: &Daemon) -> Option<(Vec<Listed>, i64)> {
    if os::home_dir().as_ref() != Some(&daemon.claude_home) {
        return None;
    }
    // A debug build (a test) never runs a `claude` it was not told to: never the person's real one.
    if cfg!(debug_assertions) && std::env::var_os("LIGHTBULB_CONNECT_DEBUG_LISTING").is_none() {
        return None;
    }
    let older = |at: Option<Instant>, s| at.is_none_or(|t| t.elapsed() > Duration::from_secs(s));
    // Reads each pid file and checks its process: only when it can matter, and off the lock
    // every session read takes.
    let at = daemon.listing.lock().unwrap().at;
    let running = older(at, IDLE_READ) && sessions::any_pid_file(&daemon.claude_home);
    let waiting = daemon.store.lock().unwrap().waiting_rows();
    let waiting = waiting.unwrap_or_default();
    let mut c = daemon.listing.lock().unwrap();
    let waits = still_waits(&waiting, c.rows.as_deref(), c.read_at);
    let began_ago = ipc::now() as i64 - c.read_at;
    let due = read_due(
        c.at.map(|t| t.elapsed()),
        began_ago,
        c.dirty,
        running,
        waits,
    );
    if !c.refreshing && due {
        let (cache, home) = (daemon.listing.clone(), daemon.claude_home.clone());
        let started = std::thread::Builder::new()
            .name("claude-listing".into())
            .spawn(move || refresh(&cache, &home));
        // Cleared at the start: a hook event during the read is news for the next one.
        c.refreshing = started.is_ok();
        c.dirty = c.dirty && started.is_err();
    }
    c.rows.clone().map(|rows| (rows, c.read_at))
}

/// Ends a refresh however it ends: a read that panics counts as a failed one, so the listing is
/// neither left stale nor stuck "refreshing".
struct Refreshed<'a> {
    cache: &'a Mutex<ListingCache>,
    rows: Option<Vec<Listed>>,
    began: i64,
}

impl Drop for Refreshed<'_> {
    fn drop(&mut self) {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.rows = self.rows.take();
        c.read_at = self.began;
        c.at = Some(Instant::now());
        c.refreshing = false;
    }
}

/// One read of the listing, its result swapped into `cache`.
fn refresh(cache: &Mutex<ListingCache>, home: &Path) {
    let mut done = Refreshed {
        cache,
        rows: None,
        began: ipc::now() as i64,
    };
    let exes = listing::candidates(home);
    done.rows = listing::read(&exes);
    let first_failure = {
        let mut c = cache.lock().unwrap();
        let first = done.rows.is_none() && !exes.is_empty() && !c.failing;
        c.failing = done.rows.is_none() && (c.failing || first);
        first
    };
    if first_failure {
        eprintln!("claude agents: no answer from {exes:?}; using the pid files");
    }
}

impl Daemon {
    pub fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.mailbox_locks
            .lock()
            .unwrap()
            .entry(key.into())
            .or_default()
            .clone()
    }
}

/// Pushes the mail waiting for `to` into its session, oldest first, when the session is push
/// tier. Each message is taken (`delivered`) only after its push succeeds; at the first failure
/// it and everything after it stay in the mailbox for the next hook or `check_inbox`, and the
/// session reads `next_step` until a push succeeds again. At-least-once: a push whose result is
/// unknown (a timeout after the agent took it) counts as failed and is pushed again on the next
/// send, or handed over by the next hook.
pub async fn deliver(daemon: Arc<Daemon>, to: Key) {
    let rows = daemon.store.lock().unwrap().sessions().unwrap_or_default();
    // The pid files name every push socket: no need to wait on Claude's listing here.
    let Some(session) = sessions::all(&rows, None, &daemon.claude_home, &daemon.identity.short)
        .into_iter()
        .find(|s| s.key == to && s.tier == Tier::Push)
    else {
        return;
    };
    let lock = daemon.key_lock(&to.0);
    loop {
        // One message per hold, so an `inbox` waits for at most one push.
        let _held = lock.lock().await;
        // The mail and the request id of the message it answers, under one store lock.
        let next = {
            let store = daemon.store.lock().unwrap();
            mail::waiting(&store, &to, ipc::now())
                .ok()
                .and_then(|w| w.into_iter().next())
                .map(|m| {
                    let parent = m.reply_to.as_deref();
                    let parent = parent.and_then(|id| store.message(id).ok().flatten());
                    (parent.map(|p| p.request_id), m)
                })
        };
        let Some((parent_rid, m)) = next else {
            return;
        };
        let framed = frame::framed_kind(
            &m.kind,
            &ipc::sender_label(&daemon, &m),
            &m.request_id,
            parent_rid.as_deref(),
            &m.meta,
            &m.body,
        );
        let pushed = match session.provider.as_str() {
            "claude" => claude::push(&session, &framed).await,
            _ => codex::push(&session, &framed).await,
        };
        if let Err(e) = pushed {
            eprintln!("push to {}: {}", to.0, e.0);
            daemon.push_failed.lock().unwrap().insert(to.0.clone());
            return;
        }
        daemon.push_failed.lock().unwrap().remove(&to.0);
        match mail::take_one(&daemon.store.lock().unwrap(), &to, &m.id, ipc::now()) {
            // Its `delivered` goes to the sender now, not on the flush loop's next tick.
            Ok(Some(_)) => daemon.peers.outbox.notify_one(),
            Ok(None) => return,
            Err(e) => {
                eprintln!("push to {}: {e}", to.0);
                return;
            }
        }
    }
}

/// `dir`'s lock file (`lock_dir`). Whether an engine runs is whether this file is locked,
/// never the pid in it: the pid stays after an exit and may name any process by now.
pub(crate) fn lock_path(dir: &Path) -> PathBuf {
    dir.join("daemon.lock")
}

/// Whether, on Windows, the file this process was started from has been replaced or is gone since
/// the first call: an update puts the new program there while the old one runs.
fn replaced() -> bool {
    static FIRST: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    let now = || os::files::file_id(&std::env::current_exe().ok()?).ok();
    let first = *FIRST.get_or_init(now);
    os::WINDOWS && now() != first
}

/// `dir`'s `daemon.lock`, held (and our pid written in it) until the file drops: one daemon
/// per state dir. With `wait` it blocks until the holder is gone;
/// without, it fails at once. It also fails when we were `replaced` in the meantime.
pub(crate) fn lock_dir(dir: &Path, wait: bool) -> Result<File> {
    replaced(); // notes the file before the wait
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path(dir))?;
    if wait {
        lock.lock()?;
    } else if lock.try_lock().is_err() {
        return Err("already running: another engine holds this state dir".into());
    }
    if replaced() {
        return Err("this program was replaced by another; start that one".into());
    }
    os::proc::note_holder(dir, &lock)?;
    Ok(lock)
}

/// Set for a daemon that `ensure_running` started itself, on Windows: it waits `DIRECT_WAIT` for
/// the lock, not for ever. Whoever started it may be gone (an agent ends its hook after 5 s) and
/// cannot stop it; it would take over much later, perhaps after an update, as the old program.
const DIRECT_ENV: &str = "LIGHTBULB_CONNECT_DIRECT";
const DIRECT_WAIT: Duration = Duration::from_secs(3);

/// `lock_dir`, waiting up to `limit` for the holder to go.
fn lock_dir_within(dir: &Path, limit: Duration) -> Result<File> {
    let until = Instant::now() + limit;
    loop {
        match lock_dir(dir, false) {
            Err(_) if Instant::now() < until && !replaced() => {
                std::thread::sleep(Duration::from_millis(100))
            }
            r => return r,
        }
    }
}

/// Runs the daemon for `dir` until a `shutdown` op. While another daemon holds `daemon.lock`
/// it waits, touching nothing, and takes over when that one exits: so launchd's copy, started
/// while a spawned daemon serves, neither exits into a respawn loop nor serves twice. One started
/// directly on Windows gives up instead (`DIRECT_ENV`), and one whose program was replaced while
/// it waited runs the new one in its place.
pub async fn run(dir: &Path) -> Result<()> {
    // Blocks this (otherwise idle) thread; nothing else runs until the lock is ours.
    let lock = if os::WINDOWS && std::env::var_os(DIRECT_ENV).is_some() {
        lock_dir_within(dir, DIRECT_WAIT)
    } else {
        lock_dir(dir, true)
    };
    if lock.is_err() && replaced() {
        // At once, and as our child: what watches us (`lightbulbw`) watches it.
        let mut new = Command::new(std::env::current_exe()?);
        new.arg("daemon");
        return Err(os::proc::hand_over(new).into());
    }
    let _lock = lock?;
    // We hold the lock, so any socket file left behind is stale.
    let sock = dir.join(paths::SOCKET);
    let unlink = || match fs::remove_file(&sock) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    if os::WINDOWS {
        // At once: it names a pipe that is gone, and anyone may make one of that name by now.
        unlink()?;
    }
    let config = Config::load(dir)?;
    let (daemon, net) = boot(dir, config).await?;
    // Workers whose process went with the last daemon end; live ones are re-adopted.
    crate::workers::reap(&daemon);
    // The dialogs of the holds still open went with the last daemon.
    crate::holds::reraise(&daemon);
    crate::files::resume(&daemon);

    unlink()?;
    // The secret patterns compile now, not inside the first capture write the hook waits for.
    crate::memory::refuse_secret("");
    let listener = os::ipc::bind(&sock)?;
    tokio::spawn(crate::admission::route(daemon.clone()));
    cli::refresh_setup(dir);
    tokio::spawn(auto_update(daemon.clone(), dir.to_path_buf()));
    tokio::spawn(housekeeping(daemon.clone()));
    // SIGTERM (launchd's stop) and SIGINT end it like a `shutdown` op: the socket and the
    // loopback address file (`net::local`) are removed on the way out.
    let d = daemon.clone();
    tokio::spawn(async move {
        os::proc::stop_requested().await;
        d.shutdown.notify_one();
    });
    ipc::serve(listener, daemon).await;
    net.close().await;
    let _ = fs::remove_file(&sock);
    Ok(()) // `lock` drops here, after the socket is gone.
}

/// `boot`'s refusal when `identity.key` was replaced (or lost) under a kept `state.db`: the
/// team record is signed for the old key, which nothing here can sign as any more.
pub const KEY_MISMATCH: &str = "identity.key does not match this computer's team record. Run lightbulb leave, then join again with a new invite.";

/// Whether `roster` never knew `identity`'s key, as a member or a signer: `identity.key` is
/// not the key the team record was made for.
fn mismatched(identity: &Identity, roster: &roster::Roster) -> bool {
    let key = identity.key.as_str();
    !roster.members.contains_key(key)
        && !(roster.log().iter()).any(|(_, e)| e.signer == key || e.body["member"] == key)
}

/// `mismatched` for `dir` as it is on disk, for a caller that does not hold the lock: nothing
/// is written. No roster: `false`; a roster but no key: `true` (a start would make a key the
/// record never knew).
pub fn key_mismatch(dir: &Path) -> Result<bool> {
    if !dir.join("state.db").exists() {
        return Ok(false);
    }
    let entries = roster::entries(&Store::open(&dir.join("state.db"))?)?;
    if entries.is_empty() {
        return Ok(false);
    }
    if !crate::identity::exists(dir)? {
        return Ok(true);
    }
    Ok(mismatched(
        &Identity::load_or_create(dir)?,
        &roster::replay(&entries),
    ))
}

/// The daemon's start, under `dir`'s lock (the caller's): identity, store, the solo genesis on
/// first start, the team, the transport and the presence sender.
async fn boot(dir: &Path, config: Config) -> Result<(Arc<Daemon>, net::Net)> {
    let identity = Identity::load_or_create(dir)?;
    let store = Store::open(&dir.join("state.db"))?;
    let now = ipc::now() as i64;
    // The solo network's genesis, written once: a computer that has a roster keeps it.
    let mut entries = roster::entries(&store)?;
    if entries.is_empty() {
        let g = net_ops::solo_genesis(&identity, &config.computer, now);
        roster::accept(&store, &g, now)?;
        entries.push(g);
    }
    let mut roster = roster::replay(&entries);
    if mismatched(&identity, &roster) {
        return Err(KEY_MISMATCH.into());
    }
    // Known but no member: removed (a stop before `removed_here`'s new genesis, a fork that
    // dropped us, or a roster this build's rules no longer replay us into). On our own network
    // again, as `removed_here` leaves it.
    if !roster.members.contains_key(&identity.key) {
        crate::outbox::refuse_all(&store, now as u64, "not_member")?;
        store.clear_roster()?;
        let at = now.max(roster.created_at + 1);
        let g = net_ops::solo_genesis(&identity, &config.computer, at);
        roster::accept(&store, &g, now)?;
        roster = roster::replay(&[g]);
    }
    let team = TeamState {
        roster,
        off: canonical_off(&config),
        config,
    };
    net_ops::sync_team_row(&store, &roster::Roster::default(), &team.roster)?;
    let latest = crate::presence::load(&store);
    let peers = net::Peers::default();
    let (dialogs, answers) = dialog::Queue::new(peers.knobs().osascript.clone());
    dialogs.set_knob(peers.knobs().dialog.clone());
    let claude_home = (cfg!(debug_assertions)
        .then(|| std::env::var_os("LIGHTBULB_CONNECT_CLAUDE_HOME"))
        .flatten())
    .map(PathBuf::from)
    .or_else(os::home_dir)
    .ok_or("no home directory")?;
    let daemon = Arc::new(Daemon {
        dir: dir.to_path_buf(),
        store: Mutex::new(store),
        identity,
        team: Mutex::new(team),
        claude_home,
        events: broadcast::channel(256).0,
        shutdown: Default::default(),
        mail: Default::default(),
        mailbox_locks: Mutex::default(),
        push_failed: Mutex::default(),
        peers,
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
        latest: Mutex::new(latest),
        workers: Default::default(),
        listing: Default::default(),
    });
    // No join connection outlives a restart: its open requests are over.
    daemon.store.lock().unwrap().expire_joins(i64::MAX, now)?;
    let net = net::Net::start(daemon.clone()).await?;
    tokio::spawn(crate::presence::run(daemon.clone()));
    Ok((daemon, net))
}

/// Checks for a newer release ten minutes after the start and then daily (`cli::auto_update`).
/// An installed one ends the daemon, and the service manager starts the new binary; a failed
/// check logs one line and waits for the next day.
async fn auto_update(daemon: Arc<Daemon>, dir: PathBuf) {
    tokio::time::sleep(Duration::from_secs(600)).await;
    loop {
        // From the file each time: `update --auto off` reaches a running service.
        let on = crate::config::Config::load(&dir).is_ok_and(|c| cli::auto_update_on(&c));
        if on {
            let dir = dir.clone();
            match tokio::task::spawn_blocking(move || cli::auto_update(&dir)).await {
                Ok(Ok(true)) => {
                    idle(&daemon, os::WORKERS_OUTLIVE_THE_DAEMON).await;
                    return daemon.shutdown.notify_one();
                }
                Ok(Ok(false)) => {}
                Ok(Err(e)) => eprintln!("auto-update: {e}"),
                Err(_) => eprintln!("auto-update: the check failed"),
            }
        }
        tokio::time::sleep(Duration::from_secs(86_400)).await;
    }
}

/// Returns once ending the daemon ends no worker: at once where they outlive it, else when none
/// runs.
async fn idle(daemon: &Daemon, workers_outlive_us: bool) {
    // Unreadable is taken for busy: the new program also starts at the next sign-in.
    let busy = || (daemon.store.lock().unwrap().workers(true)).map_or(true, |w| !w.is_empty());
    while !workers_outlive_us && busy() {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Housekeeping, from the start: the vector backfill every minute, and the turns older than
/// `capture_turns_days` deleted once a day.
async fn housekeeping(daemon: Arc<Daemon>) {
    let mut pruned: Option<Instant> = None;
    loop {
        ipc::embed_missing(&daemon);
        let gc = crate::files::gc(
            &daemon.store.lock().unwrap(),
            &daemon.dir,
            ipc::now() as i64,
        );
        if let Err(e) = gc {
            eprintln!("files gc: {e}");
        }
        if pruned.is_none_or(|t| t.elapsed() >= Duration::from_secs(86_400)) {
            let days = Config::load(&daemon.dir).map_or(90, |c| c.capture_turns_days);
            let now = ipc::now() as i64;
            if let Err(e) = crate::capture::prune_turns(&daemon.store.lock().unwrap(), now, days) {
                eprintln!("prune turns: {e}");
            }
            pruned = Some(Instant::now());
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// This person's name: `$USER` (Windows sets `USERNAME` instead), else `me`.
pub fn user_name() -> String {
    let set = |name| std::env::var(name).ok().filter(|u| !u.is_empty());
    set("USER")
        .or_else(|| set("USERNAME").filter(|_| os::WINDOWS))
        .unwrap_or_else(|| "me".into())
}

/// Makes sure a daemon is listening on this user's socket, starting one if not. When the
/// service is installed (the default state dir), the system's service manager starts it, so
/// there is never a second owner; otherwise this binary spawns one.
pub fn ensure_running() -> Result<()> {
    ensure_running_within(Duration::from_secs(5))
}

/// `ensure_running`, waiting up to `wait` for the daemon to answer.
pub fn ensure_running_within(wait: Duration) -> Result<()> {
    let dir = paths::try_state_dir()?;
    let sock = dir.join(paths::SOCKET);
    if answers_ping(&sock) {
        return Ok(());
    }
    // A daemon would refuse at boot (`KEY_MISMATCH`): say so now, so a hook or the MCP
    // server does not wait out a start that cannot happen.
    if key_mismatch(&dir).unwrap_or(false) {
        return Err(KEY_MISMATCH.into());
    }
    let installed = std::env::var_os(paths::HOME_ENV).is_none()
        && os::home_dir().is_some_and(|h| os::service::installed(&h));
    let began = Instant::now();
    if let (true, Some(h)) = (installed, os::home_dir()) {
        // The task cannot run a program that an update cut short left only aside.
        for p in cli::programs(&h) {
            os::proc::restore_missing(&p);
        }
    }
    // From a terminal with more rights than the task's, only the task may start it: one started
    // directly would run with those rights, and so would every worker of its.
    let raised = installed && os::proc::raised();
    // A job launchd does not know (booted out) cannot be kickstarted: spawn instead.
    if installed && os::service::kick() {
        // Windows: 2 s of a hook's 5, so a daemon started directly still has its turn.
        let share = if os::WINDOWS && !raised {
            wait * 2 / 5
        } else {
            wait
        };
        let deadline = Instant::now() + share;
        let mut looked = 0;
        while Instant::now() < deadline {
            if answers_ping(&sock) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
            looked += 1;
            // Task Scheduler drops a start asked for while the last run is still ending.
            if os::WINDOWS && looked % 10 == 0 {
                os::service::kick();
            }
        }
        // Task Scheduler says yes to a start it then cannot make (nobody is signed in at the
        // screen, only over ssh): there, go on and spawn one.
        if !os::WINDOWS {
            return Err(format!(
                "{}'s daemon did not answer within {} s",
                os::service::KIND.unwrap_or_default(),
                wait.as_secs()
            )
            .into());
        }
    }
    if raised {
        return Err(os::words::RAISED.into());
    }
    let left = if os::WINDOWS {
        wait.saturating_sub(began.elapsed())
            .max(Duration::from_secs(1))
    } else {
        wait
    };
    ensure_running_at(&daemon_exe()?, &dir, left)
}

/// The binary a daemon is started from: for the real install (the default state dir) the
/// canonical one when it exists, never the caller's own: a hook of an old build still running
/// during an upgrade would otherwise start an old daemon, which then holds the lock against
/// the new one. A side-by-side state dir (`LIGHTBULB_CONNECT_HOME`) runs the caller's.
fn daemon_exe() -> Result<PathBuf> {
    let canonical = os::home_dir()
        .filter(|_| std::env::var_os(paths::HOME_ENV).is_none())
        .map(|h| cli::canonical(&h))
        .filter(|p| p.exists());
    Ok(match canonical {
        Some(p) => p,
        None => std::env::current_exe()?,
    })
}

/// `ensure_running` for an explicit binary and state dir (tests).
pub fn ensure_running_at(exe: &Path, dir: &Path, wait: Duration) -> Result<()> {
    let sock = dir.join(paths::SOCKET);
    if answers_ping(&sock) {
        return Ok(());
    }
    let deadline = Instant::now() + wait;
    let mut child = spawn_daemon(exe, dir)?;
    let mut up = false;
    while !up && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        up = answers_ping(&sock);
        // It lost the lock to a daemon that has since gone (one shutting
        // down when we looked): start another. try_wait reaps the loser.
        if !up && child.try_wait()?.is_some() {
            child = spawn_daemon(exe, dir)?;
        }
    }
    // A child that lost the lock to another daemon would wait for it forever: stop it, so
    // bursts of callers do not pile up waiting daemons.
    if up && os::proc::lock_holder(dir).is_some_and(|h| h != child.id()) {
        let _ = child.kill();
    }
    // Reap the last child whenever it exits, so a long-lived caller is not
    // left holding a zombie daemon.
    std::thread::spawn(move || child.wait());
    if up {
        Ok(())
    } else {
        Err(format!("daemon did not start within {} s", wait.as_secs()).into())
    }
}

fn spawn_daemon(exe: &Path, dir: &Path) -> Result<Child> {
    let log = File::options()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))?;
    let mut cmd = Command::new(std::path::absolute(exe)?);
    if os::WINDOWS {
        cmd.env(DIRECT_ENV, "1");
    }
    // The default folder needs no naming, and a daemon told its folder is not the installed one
    // (`cli::refresh_setup`, `cli::auto_update`).
    let default = std::env::var_os(paths::HOME_ENV).is_none() && dir == paths::state_path();
    if !os::WINDOWS {
        cmd.env(paths::HOME_ENV, dir);
    } else {
        // Windows keeps a process's current folder from being renamed or deleted: the daemon's is
        // its own, not the caller's project. So a relative name is spelled out first.
        let dir = std::path::absolute(dir)?;
        cmd.current_dir(&dir);
        if !default {
            cmd.env(paths::HOME_ENV, dir);
        }
    }
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    Ok(os::proc::spawn_detached(&mut cmd)?)
}

/// A bare connect can land in the backlog of a daemon that is shutting down,
/// so liveness is a ping answered.
fn answers_ping(sock: &Path) -> bool {
    let Ok(mut stream) = os::ipc::connect_blocking(sock) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut line = String::new();
    stream.write_all(b"{\"id\":0,\"op\":\"ping\"}\n").is_ok()
        && BufReader::new(stream).read_line(&mut line).is_ok()
        && line.contains("\"ok\":true")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{self, FileRef};
    use crate::mail::State;
    use crate::store::Message;
    use serde_json::json;

    /// A running daemon in a temp state dir (no local network).
    async fn booted() -> (tempfile::TempDir, Arc<Daemon>, net::Net) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            lan: false,
            relay: Some("http://127.0.0.1:9".into()),
            ..Config::default()
        };
        let (d, net) = boot(dir.path(), config).await.unwrap();
        (dir, d, net)
    }

    #[test]
    fn a_wait_for_the_lock_can_end() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_dir(dir.path(), false).unwrap();
        let began = Instant::now();
        let limit = Duration::from_millis(300);
        assert!(lock_dir_within(dir.path(), limit).is_err());
        assert!(began.elapsed() >= limit);
        drop(held);
        lock_dir_within(dir.path(), limit).unwrap();
    }

    /// A disk error can end the Stop's transaction at its reply (here a trigger does): the Stop
    /// fails whole, and the nudge is still there for the next one.
    #[tokio::test]
    async fn a_stop_the_disk_refused_spends_no_nudge() {
        let (_dir, d, _net) = booted().await;
        let ask = |op: &'static str, more: serde_json::Value| {
            let mut body = json!({"harness": "claude", "conversation": "c1"});
            let more = more.as_object().unwrap().clone();
            body.as_object_mut().unwrap().extend(more);
            let d = d.clone();
            async move { json!(ipc::op(1, op, &body, &d, ipc::Caller(None)).await) }
        };
        let call = json!({"cwd": "/tmp/proj", "tool": "Bash", "args": "ls"});
        let r = ask("capture.tool_call", call).await;
        assert_eq!(r["stored"], true, "{r}");
        let sql = |sql: &str| d.store.lock().unwrap().conn().execute_batch(sql).unwrap();
        sql("CREATE TEMP TRIGGER t BEFORE INSERT ON main.capture_turns \
             BEGIN SELECT RAISE(ROLLBACK, 'disk I/O error'); END");
        let stop = json!({"key": "k/claude:c1", "prompt_tokens": 7, "text": "done"});
        let r = ask("capture.stop", stop.clone()).await;
        assert_eq!(r["ok"], false, "{r}");
        sql("DROP TRIGGER t");
        // Only the nudge fails: none is given, and the rest is kept.
        sql(
            "CREATE TEMP TRIGGER t BEFORE UPDATE OF nudged ON main.capture_sessions \
             BEGIN SELECT RAISE(ABORT, 'no'); END",
        );
        let first = json!({"key": "k/claude:c1", "prompt_tokens": 5, "text": "first"});
        let r = ask("capture.stop", first).await;
        assert_eq!(
            (&r["ok"], &r["nudge"]),
            (&json!(true), &json!(false)),
            "{r}"
        );
        {
            let s = d.store.lock().unwrap();
            let all = crate::capture::sessions_since(&s, -1).unwrap();
            assert_eq!(all[0].prompt_tokens, Some(5));
            assert_eq!(crate::capture::turns(&s, &all[0].id).unwrap().len(), 1);
        }
        sql("DROP TRIGGER t");
        // And when that failure ends the transaction, the Stop fails whole.
        sql(
            "CREATE TEMP TRIGGER t BEFORE UPDATE OF nudged ON main.capture_sessions \
             BEGIN SELECT RAISE(ROLLBACK, 'disk I/O error'); END",
        );
        let lost = json!({"key": "k/claude:c1", "prompt_tokens": 9});
        let r = ask("capture.stop", lost).await;
        assert_eq!(r["ok"], false, "{r}");
        {
            let s = d.store.lock().unwrap();
            let all = crate::capture::sessions_since(&s, -1).unwrap();
            assert_eq!(all[0].prompt_tokens, Some(5));
        }
        sql("DROP TRIGGER t");
        let r = ask("capture.stop", stop).await;
        assert_eq!(r["nudge"], true, "{r}");
        let s = d.store.lock().unwrap();
        let all = crate::capture::sessions_since(&s, -1).unwrap();
        assert_eq!(all[0].prompt_tokens, Some(7));
    }

    #[tokio::test]
    async fn the_daily_update_waits_for_a_running_worker() {
        let (_dir, d, _net) = booted().await;
        let soon = Duration::from_millis(200);
        let ready = |outlive| tokio::time::timeout(soon, idle(&d, outlive));
        assert!(ready(false).await.is_ok(), "none runs");
        let w = crate::store::Worker {
            id: 0,
            assignment: "a1".into(),
            session: "m/claude:w1".into(),
            provider: "claude".into(),
            folder: "/f".into(),
            pid: None,
            started_at: 1,
            ended_at: None,
            state: "running".into(),
            by: None,
        };
        let id = d.store.lock().unwrap().insert_worker(&w).unwrap();
        assert!(ready(false).await.is_err(), "one runs");
        assert!(ready(true).await.is_ok(), "it goes on without the daemon");
        let ended = d.store.lock().unwrap().end_worker(id, "done", None, 2);
        assert!(ended.unwrap());
        assert!(ready(false).await.is_ok(), "it ended");
    }

    /// Message `id` from teammate `bbbbbbbbbbbb` to `d`'s Spark, listing `f`, stored at `at`.
    fn arrived(d: &Daemon, id: &str, f: &FileRef, at: i64) {
        let m = Message {
            id: id.into(),
            request_id: id.into(),
            from_key: "bbbbbbbbbbbb/spark".into(),
            to_key: format!("{}/spark", d.identity.short),
            kind: "assign".into(),
            origin: Some("net:bbbbbbbbbbbb".into()),
            sent_at: at,
            files: vec![f.wire()],
            ..Default::default()
        };
        let s = d.store.lock().unwrap();
        s.put_message(&m).unwrap();
        let (stored, at) = (State::Stored, at as u64);
        mail::advance(s.conn(), &m.from_key, id, stored, None, None, at).unwrap();
    }

    /// Message `id`'s receipt here, and whether it is in a mailbox.
    fn at(d: &Daemon, id: &str) -> (State, bool) {
        let s = d.store.lock().unwrap();
        let from = Key("bbbbbbbbbbbb/spark".into());
        let r = mail::receipt(&s, &from, id).unwrap().unwrap();
        let q = "SELECT EXISTS (SELECT 1 FROM mailbox WHERE message_id = ?1)";
        let queued = s.conn().query_row(q, [id], |r| r.get(0)).unwrap();
        (r.state, queued)
    }

    /// A file staged in `d`'s store, and one that is not there.
    fn here_and_missing(d: &Daemon) -> (FileRef, FileRef) {
        let src = d.dir.join("src");
        fs::write(&src, b"hello").unwrap();
        let here = files::stage(&d.dir, &src, None).unwrap();
        let sha256 = "a".repeat(64);
        let missing = FileRef {
            sha256,
            ..here.clone()
        };
        (here, missing)
    }

    #[tokio::test]
    async fn a_send_whose_staged_file_went_is_retryable() {
        let (_dir, d, _net) = booted().await;
        let (here, missing) = here_and_missing(&d);
        let send = |f: &FileRef| {
            let body = json!({"from": "desk", "to": "spark", "kind": "assign", "text": "x",
                "done_when": "y", "request_id": "r1"});
            ipc::send(1, &body, &d, ipc::Caller(None), Some(vec![f.wire()]))
        };
        let Err(r) = send(&missing) else {
            panic!("sent without its file");
        };
        assert_eq!((r.ok, &r.body["error"]), (false, &json!("internal")));
        assert_eq!(r.body["reason"], "file_gone");
        // Nothing was stored: the same request id goes on (refused only for want of a Spark).
        let Ok((_, r)) = send(&here) else {
            panic!("not routed");
        };
        assert_eq!(r.reason.as_deref(), Some("no_worker"));
    }

    #[tokio::test]
    async fn a_message_is_released_once_its_files_are_here_or_given_up() {
        let (_dir, d, _net) = booted().await;
        let (here, missing) = here_and_missing(&d);
        let now = ipc::now() as i64;
        arrived(&d, "here", &here, now);
        arrived(&d, "waits", &missing, now);
        arrived(&d, "old", &missing, now - mail::HOLD_S as i64 - 1);
        arrived(&d, "cancelled", &missing, now);
        let cancel = Message {
            id: "c".into(),
            request_id: "c".into(),
            from_key: "bbbbbbbbbbbb/spark".into(),
            to_key: format!("{}/spark", d.identity.short),
            kind: "cancel".into(),
            reply_to: Some("cancelled".into()),
            ..Default::default()
        };
        d.store.lock().unwrap().put_message(&cancel).unwrap();
        // Cancelled too, its file here by now: never handed over after its cancel.
        arrived(&d, "cancelled-here", &here, now);
        let cancel = Message {
            id: "c2".into(),
            request_id: "c2".into(),
            reply_to: Some("cancelled-here".into()),
            ..cancel
        };
        d.store.lock().unwrap().put_message(&cancel).unwrap();
        // What a daemon's start does.
        files::resume(&d);
        assert_eq!(at(&d, "here"), (State::Stored, true));
        assert_eq!(at(&d, "waits"), (State::Stored, false));
        assert_eq!(at(&d, "old"), (State::Expired, false));
        assert_eq!(at(&d, "cancelled"), (State::Expired, false));
        assert_eq!(at(&d, "cancelled-here"), (State::Expired, false));
        // A message already taken is not put back.
        let to = Key(format!("{}/spark", d.identity.short));
        mail::take(&d.store.lock().unwrap(), &to, now as u64).unwrap();
        crate::spark::release(&d, "here");
        assert_eq!(at(&d, "here"), (State::Delivered, false));
    }

    /// `m`, stored here and in no mailbox: as `take_assign` or `mail::record` leaves it before
    /// `spark::release`.
    fn unreleased(d: &Daemon, m: &Message) {
        let s = d.store.lock().unwrap();
        s.put_message(m).unwrap();
        mail::advance(s.conn(), &m.from_key, &m.id, State::Stored, None, None, 1).unwrap();
    }

    /// Message `id` of `kind` from `from` to `to`, answering `reply_to`.
    fn message(id: &str, kind: &str, from: &str, to: &str, reply_to: Option<&str>) -> Message {
        let net = from.starts_with("bbbbbbbbbbbb/");
        Message {
            id: id.into(),
            request_id: id.into(),
            from_key: from.into(),
            to_key: to.into(),
            kind: kind.into(),
            origin: Some(if net { "net:bbbbbbbbbbbb" } else { "local" }.into()),
            sent_at: ipc::now() as i64,
            reply_to: reply_to.map(Into::into),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_start_releases_once_what_a_stop_left_stored() {
        let (_dir, d, _net) = booted().await;
        let spark = format!("{}/spark", d.identity.short);
        let (desk, bob) = (format!("{}/desk", d.identity.short), "bbbbbbbbbbbb/spark");
        unreleased(&d, &message("net", "assign", bob, &spark, None));
        unreleased(&d, &message("local", "assign", &desk, &spark, None));
        unreleased(&d, &message("cancelled", "assign", bob, &spark, None));
        let cancel = message("c", "cancel", bob, &spark, Some("cancelled"));
        d.store.lock().unwrap().put_message(&cancel).unwrap();
        // Sent from here and stored on another computer: not this one's to release.
        unreleased(&d, &message("away", "assign", &desk, bob, None));
        files::resume(&d);
        files::resume(&d);
        let taken = |to: &str| -> Vec<String> {
            let to = Key(to.into());
            let got = mail::take(&d.store.lock().unwrap(), &to, ipc::now()).unwrap();
            got.into_iter().map(|m| m.id).collect()
        };
        assert_eq!(taken(&spark), ["net", "local"]);
        assert_eq!(at(&d, "cancelled"), (State::Expired, false));
        assert!(taken(bob).is_empty());
        // Taken: no later start hands it out again.
        files::resume(&d);
        assert!(taken(&spark).is_empty());
    }

    #[tokio::test]
    async fn a_result_whose_files_never_come_is_handed_over_at_the_deadline() {
        let (_dir, d, _net) = booted().await;
        let (here, missing) = here_and_missing(&d);
        let now = ipc::now() as i64;
        let (me, bob) = (format!("{}/spark", d.identity.short), "bbbbbbbbbbbb/spark");
        let put = |id: &str, deadline: i64, arrived: i64| {
            let ask = format!("ask-{id}");
            let mut a = message(&ask, "assign", &me, bob, None);
            a.meta.deadline_at = Some(deadline);
            unreleased(&d, &a);
            unreleased(
                &d,
                &Message {
                    body: "Thursday".into(),
                    sent_at: arrived,
                    files: vec![here.wire(), missing.wire()],
                    ..message(id, "result", bob, &me, Some(&ask))
                },
            );
        };
        // Time for the writes below, a second or two in all where the disk is slow.
        put("res", now + 6, now - 3_600);
        // Past its deadline but just arrived: its files get their chance.
        put("late", now - 60, now);
        files::resume(&d);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(at(&d, "res"), (State::Stored, false), "before the deadline");
        for _ in 0..100 {
            if at(&d, "res").1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(at(&d, "res"), (State::Stored, true));
        assert_eq!(at(&d, "late"), (State::Stored, false));
        let got = mail::take(&d.store.lock().unwrap(), &Key(me.clone()), ipc::now()).unwrap();
        assert_eq!((got.len(), got[0].body.as_str()), (1, "Thursday"));
        let (files, all) = files::deliver_all(&d.dir, &got[0], None);
        assert!(files[0]["path"].is_string() && files[1]["path"].is_null() && !all);
    }

    /// One thread, so the daemon's side stands still whenever this test does not await.
    #[tokio::test]
    async fn mail_stays_in_the_mailbox_until_its_files_are_copied() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (_dir, d, _net) = booted().await;
        // The readers are another program, which runs on while the daemon stands still: Windows
        // closes a dropped end only once the runtime it is on has run.
        let mut readers = tokio::runtime::Builder::new_multi_thread();
        let readers = readers.worker_threads(1).enable_all().build().unwrap();
        let readers: &'static _ = Box::leak(Box::new(readers)); // dropped here it would panic
        let (here, _) = here_and_missing(&d);
        let desk = Key(format!("{}/desk", d.identity.short));
        {
            let mut m = message("m", "result", "bbbbbbbbbbbb/spark", &desk.0, None);
            m.files = vec![here.wire()];
            let s = d.store.lock().unwrap();
            s.put_message(&m).unwrap();
            s.put_mailbox(&desk.0, "m", 1, i64::MAX).unwrap();
        }
        let out = tempfile::tempdir().unwrap();
        let sock = out.path().join("sock");
        let mut listener = os::ipc::bind(&sock).unwrap();
        let unread = || mail::unread(&d.store.lock().unwrap(), &desk, 1).unwrap();
        // An `inbox` call, its connection open.
        let mut call = async || {
            let at = sock.clone();
            let mine = readers.spawn(async move { os::ipc::connect(&at).await });
            let (mine, _) = tokio::join!(mine, async {
                let theirs = os::ipc::accept(&mut listener).await.unwrap();
                tokio::spawn(ipc::connection(theirs, d.events.subscribe(), d.clone()));
            });
            let mut mine = mine.unwrap().unwrap();
            let req = json!({"id": 1, "op": "inbox", "key": desk.0, "wait_secs": 1,
                "files_to": out.path()});
            let line = format!("{req}\n");
            mine.write_all(line.as_bytes()).await.unwrap();
            mine
        };
        // Until the file is copied; the daemon's side has not gone on from there.
        let copied = async |name: &str| {
            for _ in 0..500 {
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(20));
                if out.path().join(name).exists() {
                    return;
                }
            }
            panic!("never copied");
        };
        let answer = async |c: os::ipc::Stream| {
            let mut line = String::new();
            let mut c = tokio::io::BufReader::new(c);
            c.read_line(&mut line).await.unwrap();
            serde_json::from_str::<serde_json::Value>(&line).unwrap()["messages"].clone()
        };
        let first = call().await;
        copied("src").await;
        assert_eq!(unread(), 1, "taken before its files were handed over");
        // Its reader is gone: nothing is taken.
        drop(first);
        std::thread::sleep(Duration::from_millis(300));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(unread(), 1);
        // Two readers at once: one gets it, the other nothing.
        let one = call().await;
        copied("src (2)").await;
        let two = call().await;
        let (one, two) = tokio::join!(answer(one), answer(two));
        assert_eq!((&one[0]["id"], &two), (&json!("m"), &json!([])));
        assert!(one[0]["files"][0]["path"].is_string(), "{one}");
        assert_eq!(unread(), 0);
    }

    #[test]
    fn a_read_is_due_sooner_while_a_session_waits() {
        let secs = |s| Some(Duration::from_secs(s));
        let due =
            |age, began_ago, dirty, running, waits| read_due(age, began_ago, dirty, running, waits);
        assert!(due(None, 0, false, false, false), "the first read");
        assert!(!due(secs(59), 59, false, false, false));
        assert!(due(secs(61), 61, false, false, false));
        assert!(!due(secs(29), 29, false, true, false));
        assert!(due(secs(31), 31, false, true, false));
        assert!(!due(secs(1), 1, true, true, false));
        assert!(due(secs(3), 3, true, true, false));
        // Waiting: 5 s after the last read began, though it ended later.
        assert!(!due(secs(3), 4, false, true, true));
        assert!(due(secs(4), 5, false, true, true));
    }

    #[test]
    fn a_session_stops_waiting_once_a_newer_read_says_so() {
        let row = |status: &str, state: Option<&str>| Listed {
            conversation: "c".into(),
            pid: Some(1),
            kind: String::new(),
            status: Some(status.into()),
            waiting_for: None,
            state: state.map(String::from),
            job_id: None,
            name: None,
            cwd: String::new(),
            started_ms: 0,
        };
        let waiting = [("c".to_string(), 100)];
        assert!(!still_waits(&[], None, 0), "no row waits");
        // No read since the hook (strict, as `sessions::all` is).
        assert!(still_waits(&waiting, Some(&[row("busy", None)]), 100));
        assert!(still_waits(&waiting, None, 99));
        // A newer read: Claude's word.
        assert!(!still_waits(&waiting, Some(&[row("busy", None)]), 101));
        assert!(still_waits(&waiting, Some(&[row("waiting", None)]), 101));
        assert!(still_waits(
            &waiting,
            Some(&[row("busy", Some("blocked"))]),
            101
        ));
        // A failed read, or one without it, says nothing worth hammering Claude for.
        assert!(!still_waits(&waiting, None, 101));
        assert!(!still_waits(&waiting, Some(&[]), 101));
    }

    /// A read that panics counts as a failed one: the next look may start another.
    #[test]
    fn a_panicking_read_leaves_the_listing_usable() {
        let cache = Mutex::new(ListingCache {
            refreshing: true,
            rows: Some(vec![]),
            ..Default::default()
        });
        std::thread::scope(|s| {
            let read = s.spawn(|| {
                let _done = Refreshed {
                    cache: &cache,
                    rows: None,
                    began: 0,
                };
                panic!("the read");
            });
            assert!(read.join().is_err());
        });
        let c = cache.lock().unwrap();
        assert!(!c.refreshing && c.rows.is_none() && c.at.is_some());
    }
}
