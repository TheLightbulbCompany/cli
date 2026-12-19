//! The member transport: a QUIC endpoint (iroh) whose key is this computer's member key, one
//! connection per member pair carrying one stream of `Frame`s, the membership gate, and delta
//! roster sync. Peers are found on the local network (mDNS, `config.lan`), this user's other
//! daemons on this computer over loopback (`local`, also `config.lan`), and through the
//! relays in effect (`relay`), which also carry a connection when no direct path exists
//! (ciphertext only: QUIC is end to end between the two member keys).
//!
//! Sync: each side's first frame is `hello {heads}`. A `hello` is answered with the entries
//! that are not ancestors of its heads (the whole log when none is known), parents first,
//! in `roster` pages; after every roster change each side pushes that delta against the
//! peer's last heads and a fresh `hello`. Applied entries go through `roster::accept` and
//! the daemon's one install (`net_ops::install`), like a local write.
//!
//! Mail: an `envelope` is checked and stored by `mail::receive` and answered with an `ack`;
//! later changes to it go back as `receipt`s. The sender's outbox (`outbox`) is flushed on
//! each `hello` and every second.
//!
//! Files: every stream after the first asks for one file (`files::serve`).

pub mod frames;
mod memsync;

use crate::daemon::{ipc, net_ops, Daemon, TeamState};
use crate::mail::{self, State};
use crate::memory;
use crate::roster::{self, Entry, Roster};
use crate::sessions::Key;
use crate::spark;
use crate::store::Store;
use crate::workers::{self, Taken};
use crate::Result;
use crate::{files, holds, identity, os, outbox, relay};
use frames::Frame;
use iroh::endpoint::{presets, Connection, VarInt};
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayMode, RelayUrl, SecretKey, Watcher};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};

/// Whether a peer's out-of-range memory head for our key was logged (`memory::saw`).
static ABSURD_HEAD: AtomicBool = AtomicBool::new(false);

pub const ALPN: &[u8] = b"lightbulb/1";
pub const JOIN_ALPN: &[u8] = b"lightbulb/join/1";
pub const PROTOCOL: u32 = 1;

/// A `roster` page closes before the next entry would take it past this (half the frame cap).
const PAGE_BYTES: usize = 512 * 1024;
const PAGE_ENTRIES: usize = 500;
/// Every member is redialed this often (through each relay too), within the 60 s cap.
const REDIAL: Duration = Duration::from_secs(30);
/// How long after a connection another one can still be the peer's crossing dial (`adopt`).
const CROSSING: Duration = Duration::from_secs(10);
/// Entries one connection may hold waiting for their parents.
const MAX_PENDING: usize = 10_000;
const JOIN_WAIT: Duration = Duration::from_secs(600);
const DIAL_WAIT: Duration = Duration::from_secs(30);

const NOT_MEMBER: u32 = 1;
/// The close code of a link that another connection from the same member replaced.
pub const SUPERSEDED: u32 = 2;

/// The debug knobs, read once (`Peers::knobs`); release builds take the defaults.
pub struct Knobs {
    /// `PROTOCOL`, or `LIGHTBULB_CONNECT_DEBUG_PROTOCOL`.
    pub protocol: u32,
    /// Addresses to dial members at without discovery: `LIGHTBULB_CONNECT_PEERS=<key>@<ip:port>,…`.
    peers: HashMap<String, Vec<SocketAddr>>,
    /// `LIGHTBULB_CONNECT_DEBUG_GATE_PAUSE_MS`: the gate holds `team` that long before adopting,
    /// so a test can land a removal in the window.
    gate_pause: Option<Duration>,
    /// `LIGHTBULB_CONNECT_DIALOG=<button>`: every OS dialog answers that button, in its turn,
    /// without a window (empty: answers `None`).
    pub dialog: Option<Option<String>>,
    /// How long a join request waits for its person (600 s), or
    /// `LIGHTBULB_CONNECT_DEBUG_JOIN_WAIT_S`.
    pub join_wait: Duration,
    /// How long a join keeps dialing while no member has answered (30 s): a computer that has
    /// just started may not reach anyone on its first pass. `LIGHTBULB_CONNECT_DEBUG_DIAL_WAIT_S`.
    pub dial_wait: Duration,
    /// The program that shows dialogs (`os::dialog_program`), or
    /// `LIGHTBULB_CONNECT_DEBUG_OSASCRIPT`.
    pub osascript: PathBuf,
    /// `LIGHTBULB_CONNECT_DEBUG_DROP_ACKS=1`: every `ack` that arrives is dropped.
    drop_acks: bool,
    /// How long the outbox keeps trying (`outbox::TTL_S`), or `LIGHTBULB_CONNECT_DEBUG_OUTBOX_S`.
    outbox_s: u64,
    /// `LIGHTBULB_CONNECT_DEBUG_RELAY_ONLY=1`: no direct (IP) transport, only the relays.
    pub(crate) relay_only: bool,
    /// `LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS=1`: no public relays when nothing else is
    /// set (direct only), so a test never reaches the internet.
    no_default_relays: bool,
    /// The Claude Code a worker runs (`claude` on `PATH` when none), or
    /// `LIGHTBULB_CONNECT_DEBUG_CLAUDE` (a fake harness).
    pub claude_program: Option<PathBuf>,
    /// The Codex a worker runs, or `LIGHTBULB_CONNECT_DEBUG_CODEX` (a fake harness).
    pub codex_program: Option<PathBuf>,
    /// The Cursor Agent a worker runs, or `LIGHTBULB_CONNECT_DEBUG_CURSOR` (a fake harness).
    pub cursor_program: Option<PathBuf>,
    /// The Grok CLI a worker runs, or `LIGHTBULB_CONNECT_DEBUG_GROK` (a fake harness).
    pub grok_program: Option<PathBuf>,
    /// The OpenCode a worker runs, or `LIGHTBULB_CONNECT_DEBUG_OPENCODE` (a fake harness).
    pub opencode_program: Option<PathBuf>,
}

impl Knobs {
    #[cfg(debug_assertions)]
    fn read() -> Knobs {
        let var = |name| std::env::var(name).ok();
        let mut peers: HashMap<String, Vec<SocketAddr>> = HashMap::new();
        for item in var("LIGHTBULB_CONNECT_PEERS")
            .unwrap_or_default()
            .split(',')
        {
            if let Some((key, addr)) = item.split_once('@') {
                if let Ok(a) = addr.parse() {
                    peers.entry(key.to_string()).or_default().push(a);
                }
            }
        }
        Knobs {
            protocol: var("LIGHTBULB_CONNECT_DEBUG_PROTOCOL")
                .and_then(|v| v.parse().ok())
                .unwrap_or(PROTOCOL),
            peers,
            gate_pause: var("LIGHTBULB_CONNECT_DEBUG_GATE_PAUSE_MS")
                .and_then(|v| v.parse().ok())
                .map(Duration::from_millis),
            dialog: var("LIGHTBULB_CONNECT_DIALOG").map(|b| Some(b).filter(|b| !b.is_empty())),
            join_wait: var("LIGHTBULB_CONNECT_DEBUG_JOIN_WAIT_S")
                .and_then(|v| v.parse().ok())
                .map_or(JOIN_WAIT, Duration::from_secs),
            dial_wait: var("LIGHTBULB_CONNECT_DEBUG_DIAL_WAIT_S")
                .and_then(|v| v.parse().ok())
                .map_or(DIAL_WAIT, Duration::from_secs),
            osascript: var("LIGHTBULB_CONNECT_DEBUG_OSASCRIPT")
                .map_or_else(os::dialog_program, Into::into),
            drop_acks: var("LIGHTBULB_CONNECT_DEBUG_DROP_ACKS").is_some_and(|v| v == "1"),
            outbox_s: var("LIGHTBULB_CONNECT_DEBUG_OUTBOX_S")
                .and_then(|v| v.parse().ok())
                .unwrap_or(outbox::TTL_S),
            relay_only: var("LIGHTBULB_CONNECT_DEBUG_RELAY_ONLY").is_some_and(|v| v == "1"),
            no_default_relays: var("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS")
                .is_some_and(|v| v == "1"),
            claude_program: var("LIGHTBULB_CONNECT_DEBUG_CLAUDE").map(Into::into),
            codex_program: var("LIGHTBULB_CONNECT_DEBUG_CODEX").map(Into::into),
            cursor_program: var("LIGHTBULB_CONNECT_DEBUG_CURSOR").map(Into::into),
            grok_program: var("LIGHTBULB_CONNECT_DEBUG_GROK").map(Into::into),
            opencode_program: var("LIGHTBULB_CONNECT_DEBUG_OPENCODE").map(Into::into),
        }
    }

    #[cfg(not(debug_assertions))]
    fn read() -> Knobs {
        Knobs {
            protocol: PROTOCOL,
            peers: HashMap::new(),
            gate_pause: None,
            dialog: None,
            join_wait: JOIN_WAIT,
            dial_wait: DIAL_WAIT,
            osascript: os::dialog_program(),
            drop_acks: false,
            outbox_s: outbox::TTL_S,
            relay_only: false,
            no_default_relays: false,
            claude_program: None,
            codex_program: None,
            cursor_program: None,
            grok_program: None,
            opencode_program: None,
        }
    }
}

/// What the daemon knows of its connections; `ipc` (status) and later tasks read it.
#[derive(Default)]
pub struct Peers {
    live: Mutex<HashMap<String, Link>>,
    knobs: OnceLock<Knobs>,
    /// Poked by every roster install.
    pub changed: Notify,
    /// Woken (`notify_waiters`) whenever a member says `hello` in our protocol.
    pub connected: Notify,
    /// Poked when mail joins the outbox, or a receipt owed to a sender moves (a take, a read):
    /// the flush loop sends it now.
    pub outbox: Notify,
    /// Woken (`notify_waiters`) whenever a member's connection ends.
    pub disconnected: Notify,
    /// Woken (`notify_waiters`) whenever a member answers for mail sent it (`outbox::acked`).
    pub acked: Notify,
    /// The endpoint's UDP port.
    pub port: OnceLock<u16>,
    /// The endpoint, for the candidate side of a join.
    pub endpoint: OnceLock<Endpoint>,
    /// Frames dropped by `frames::from_peer_ok`, by kind.
    pub dropped: Mutex<std::collections::BTreeMap<&'static str, u64>>,
    /// The relays in effect (`relay::list`; the relay loop brings the endpoint after).
    pub relays: Mutex<relay::List>,
    /// Poked by `relays_changed`: the relay loop brings the endpoint to the list.
    pub relay_changed: Notify,
    /// `config.lan` at start.
    pub lan: OnceLock<bool>,
    /// The last mDNS probe's answer (`lan_probe`); `""` before the first.
    lan_probe: Mutex<&'static str>,
    /// Each member's direct addresses as it last told them (its `hello`, or the ticket for
    /// the inviter), kept in `ADDRS` across restarts.
    known: Mutex<HashMap<String, Vec<SocketAddr>>>,
}

/// Where `Peers::known` is kept, in the state dir.
const ADDRS: &str = "addrs.json";
/// The one rule for whose addresses are kept: the roster's members.
fn kept_key(roster: &Roster, key: &str) -> bool {
    roster.members.contains_key(key)
}

/// Writes `known` to `dir`'s `ADDRS`, mode 0600 (its folder is 0700; a file an older build
/// wrote 0644 is narrowed too).
fn save_known(dir: &std::path::Path, known: &HashMap<String, Vec<SocketAddr>>) {
    use std::io::Write;
    let Ok(b) = serde_json::to_vec(known) else {
        return;
    };
    let path = dir.join(ADDRS);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    let f = os::files::private(&mut options).open(&path);
    if let Ok(mut f) = f {
        let _ = os::files::make_private_open(&f);
        let _ = f.write_all(&b);
    }
}

/// The most direct addresses taken from a peer or a ticket.
pub const MAX_ADDRS: usize = 8;

/// `v` as direct addresses: IP literals with a port (never a host name), at most
/// `MAX_ADDRS`, none port 0, unspecified, multicast, loopback (ours come only from the
/// private local file) or the IPv4 broadcast, judged on the IPv4 inside an IPv4-mapped
/// IPv6 too; link-local stays (a real LAN path). `None` when any is not.
pub fn parse_addrs(v: &[String]) -> Option<Vec<SocketAddr>> {
    if v.len() > MAX_ADDRS {
        return None;
    }
    let ok = |a: &SocketAddr| {
        let ip = a.ip().to_canonical();
        let broadcast = ip == std::net::IpAddr::V4(std::net::Ipv4Addr::BROADCAST);
        a.port() != 0
            && !ip.is_unspecified()
            && !ip.is_multicast()
            && !ip.is_loopback()
            && !broadcast
    };
    v.iter()
        .map(|s| s.parse::<SocketAddr>().ok().filter(ok))
        .collect()
}

/// An outgoing frame, with whoever waits to hear it was written.
type Queued = (Frame, Option<tokio::sync::oneshot::Sender<()>>);

/// Frames one connection may have waiting for its writer.
// ponytail: counted in frames, not bytes: the ceiling is SEND_QUEUE x MAX_FRAME (1 MiB), 256 MiB
// per stalled peer, though its frames are mostly presence (~100 KB) and memory pages (≤512 KB),
// and a full queue closes the connection (memory pages first wait `memsync::PAGE_WAIT` for
// room). Budget bytes instead if a peer's queued bytes ever matter more than its frame count.
const SEND_QUEUE: usize = 256;

/// Free slots memory pages leave in a link's send queue, for the frames sent without waiting
/// (presence, acks, envelopes, receipts, heads): bulk sync queues at most 16 pages (≤8 MB),
/// enough to keep the writer busy, and never fills the queue the others close on.
// ponytail: a fixed 16-page bulk depth; budget bytes if pages ever need to queue deeper.
const HEADROOM: usize = SEND_QUEUE - 16;

/// A connection's outgoing frames. A send finding the queue full refuses the frame and stops
/// the connection's writer, which closes it: the peer redials and resyncs, instead of a peer
/// that reads nothing growing our memory without bound.
#[derive(Clone)]
pub(crate) struct Tx {
    q: mpsc::Sender<Queued>,
    full: Arc<Notify>,
    /// Per author, the memory the peer is known to hold: its last heads, plus what was queued
    /// to it (`claim`). One per connection, so it goes when the connection does.
    held: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl Tx {
    fn new() -> (Tx, mpsc::Receiver<Queued>) {
        let (q, rx) = mpsc::channel(SEND_QUEUE);
        let full = Arc::new(Notify::new());
        let held = Arc::default();
        (Tx { q, full, held }, rx)
    }

    /// Stops the connection's writer, which closes it. A permit: the writer stops even when it
    /// is not waiting yet.
    fn close(&self) {
        self.full.notify_one();
    }

    /// Queues `item`; an error once the connection closed, or when its queue is full.
    pub(crate) fn send(&self, item: Queued) -> std::result::Result<(), ()> {
        match self.q.try_send(item) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.close();
                Err(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
        }
    }

    /// Queues `item` once the queue has more than `HEADROOM` free slots, waiting up to `wait`
    /// (a bulk sender, whose backlog may outrun a slow but reading link); past `wait` it closes
    /// the connection, as `send` on a full queue. Blocking threads only: it sleeps the thread.
    pub(crate) fn send_waiting(&self, item: Queued, wait: Duration) -> std::result::Result<(), ()> {
        let deadline = std::time::Instant::now() + wait;
        while self.q.capacity() <= HEADROOM {
            if self.q.is_closed() {
                return Err(());
            }
            if std::time::Instant::now() >= deadline {
                self.close();
                return Err(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.send(item)
    }

    /// Where memory pushed here starts, per author: past `theirs` (heads the peer just said)
    /// and past all known held or queued before. Marks `ours` as held before its pages are
    /// queued, so a second push (a repeated `MemoryHeads`, the memory loop) never queues them
    /// again; a page that fails closes the connection, and the mark goes with it.
    pub(crate) fn claim(
        &self,
        theirs: &BTreeMap<String, u64>,
        ours: &BTreeMap<String, u64>,
    ) -> BTreeMap<String, u64> {
        fn raise(held: &mut BTreeMap<String, u64>, heads: &BTreeMap<String, u64>) {
            for (a, n) in heads {
                let h = held.entry(a.clone()).or_default();
                *h = (*h).max(*n);
            }
        }
        let mut held = self.held.lock().unwrap();
        raise(&mut held, theirs);
        let from = held.clone();
        raise(&mut held, ours);
        from
    }
}

/// Writes what `tx` queues to `send` until a write fails or `tx` finds its queue full; `Err`
/// when it was full.
async fn write_queued(
    tx: &Tx,
    mut rx: mpsc::Receiver<Queued>,
    send: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> std::result::Result<(), ()> {
    let write = async {
        while let Some((f, done)) = rx.recv().await {
            if frames::write(send, &f).await.is_err() {
                return;
            }
            if let Some(done) = done {
                let _ = done.send(());
            }
        }
    };
    tokio::select! {
        _ = write => Ok(()),
        _ = tx.full.notified() => Err(()),
    }
}

struct Link {
    conn: Connection,
    tx: Tx,
    /// The member key that dialed this connection.
    dialer: String,
    /// When it was adopted.
    since: Instant,
    protocol: Protocol,
    /// Its last `hello` said it syncs memory.
    memory: bool,
    /// The heads last sent here (`MemoryHeads` goes out only when ours differ).
    heads_sent: Option<BTreeMap<String, u64>>,
}

/// What a link's peer said in its last `hello`.
enum Protocol {
    /// No `hello` yet.
    Unknown,
    /// Our protocol, with its heads as of then.
    Ok(Vec<String>),
    /// Another protocol (theirs): nothing more is served.
    Outdated(u32),
}

impl Peers {
    pub fn knobs(&self) -> &Knobs {
        self.knobs.get_or_init(Knobs::read)
    }

    /// Where to dial member `key`: its key, the knob's addresses for it, its loopback address
    /// when it runs on this computer (`local`), and every relay in
    /// effect (iroh tries them all, and upgrades to a direct path where it can).
    pub fn addr(&self, key: &str) -> Option<EndpointAddr> {
        let id = PublicKey::from_bytes(&identity::key_bytes(key)?).ok()?;
        let lan_on = self.lan.get() == Some(&true);
        let here = lan_on.then(|| local::addr(key)).flatten();
        let known = self.known.lock().unwrap().get(key).cloned();
        let addrs = self.knobs().peers.get(key).into_iter().flatten().copied();
        let a = addrs
            .chain(here)
            .chain(known.into_iter().flatten())
            .fold(EndpointAddr::new(id), |a, s| a.with_ip_addr(s));
        let relays = self.relays.lock().unwrap().urls.clone();
        Some(relays.into_iter().fold(a, |a, u| a.with_relay_url(u)))
    }

    /// The one entry for a relay change (start, `relay.set`, a roster install whose team relay
    /// changed): makes the list for `t` the one in effect at once
    /// (`relay.get`, tickets and dials read it), and pokes the relay loop for the endpoint.
    /// In memory only: no disk, no crypto.
    pub fn relays_changed(&self, t: &TeamState) {
        let mut new = relay::list(&t.config.relay, &t.roster.relay);
        if new.source == relay::Source::Default && self.knobs().no_default_relays {
            new = relay::List::default();
        }
        let mut l = self.relays.lock().unwrap();
        if (&new.urls, new.source) != (&l.urls, l.source) {
            log_relays(&new);
        }
        *l = new;
        drop(l);
        self.relay_changed.notify_one();
    }

    /// `"off"` (`config.lan = false`), else `lan_probe`'s answer: `"on"`, `"blocked"` (macOS
    /// refuses our mDNS: no Local Network permission) or `"no network"`. Until it is `"on"`
    /// each call probes again, so an Allow (or Wi-Fi coming back) shows at once.
    pub fn lan_status(&self) -> &'static str {
        if self.lan.get() != Some(&true) {
            return "off";
        }
        let mut last = self.lan_probe.lock().unwrap();
        if *last != "on" {
            *last = lan_probe();
        }
        *last
    }

    /// The first relay in effect, for a ticket's `relay_hint` (`""` when none, or the
    /// default: the joiner has the default too).
    pub fn relay_hint(&self) -> String {
        let l = self.relays.lock().unwrap();
        if l.source == relay::Source::Default {
            return String::new();
        }
        l.urls.first().map(|u| u.to_string()).unwrap_or_default()
    }

    /// This computer's direct addresses now, as a ticket or `hello` carries them.
    pub fn own_addrs(&self) -> Vec<String> {
        let Some(ep) = self.endpoint.get() else {
            return vec![];
        };
        let a = ep.addr();
        a.ip_addrs()
            .take(MAX_ADDRS)
            .map(|a| a.to_string())
            .collect()
    }

    /// What a ticket carries to be dialed: `relay_hint` and `own_addrs`.
    pub fn hints(&self) -> (String, Vec<String>) {
        (self.relay_hint(), self.own_addrs())
    }

    /// `key` told its direct addresses `addrs` (already checked, `parse_addrs`): kept for its
    /// dials, and saved when they changed. `key` itself is kept although not a member yet (a
    /// join's inviter); every other key by `kept_key`.
    pub fn learn(&self, dir: &std::path::Path, key: &str, addrs: Vec<SocketAddr>, roster: &Roster) {
        let mut known = self.known.lock().unwrap();
        if addrs.is_empty() || known.get(key) == Some(&addrs) {
            return;
        }
        known.insert(key.to_string(), addrs);
        known.retain(|k, _| k == key || kept_key(roster, k));
        save_known(dir, &known);
    }

    /// Drops (and saves the file without) every key `kept_key` refuses: after an install that
    /// took a member out, and at start.
    pub fn prune_known(&self, dir: &std::path::Path, roster: &Roster) {
        let mut known = self.known.lock().unwrap();
        let before = known.len();
        known.retain(|k, _| kept_key(roster, k));
        if known.len() != before {
            save_known(dir, &known);
        }
    }

    /// Loads `ADDRS` from `dir`, keeping the entries that check, then `prune_known`.
    fn load_known(&self, dir: &std::path::Path, roster: &Roster) {
        let read: HashMap<String, Vec<String>> = std::fs::read(dir.join(ADDRS))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let ok = read
            .into_iter()
            .filter_map(|(k, v)| Some((k, parse_addrs(&v)?)));
        *self.known.lock().unwrap() = ok.collect();
        self.prune_known(dir, roster);
    }

    /// `status.relay`: `none` without relays, `ok` while a home relay is connected, else
    /// `unreachable`.
    pub fn relay_status(&self) -> &'static str {
        if self.relays.lock().unwrap().urls.is_empty() {
            return "none";
        }
        let up = self
            .endpoint
            .get()
            .is_some_and(|e| e.home_relay_status().get().iter().any(|r| r.is_connected()));
        if up {
            "ok"
        } else {
            "unreachable"
        }
    }

    /// Members with a live connection that said `hello` in our protocol.
    pub fn online(&self) -> Vec<String> {
        let live = self.live.lock().unwrap();
        live.iter()
            .filter(|(_, l)| matches!(l.protocol, Protocol::Ok(_)))
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Whether member `key` is `online`.
    pub fn is_online(&self, key: &str) -> bool {
        let live = self.live.lock().unwrap();
        live.get(key)
            .is_some_and(|l| matches!(l.protocol, Protocol::Ok(_)))
    }

    /// For `status`, in one pass: how many members are online, how many of those are reached
    /// directly (their selected path is not a relay), and `(key, their protocol)` for each
    /// that needs an update, by key.
    pub fn status(&self) -> (usize, usize, Vec<(String, u32)>) {
        let live = self.live.lock().unwrap();
        let (mut online, mut direct) = (0, 0);
        let mut outdated = Vec::new();
        for (k, l) in live.iter() {
            match l.protocol {
                Protocol::Ok(_) => {
                    online += 1;
                    if l.conn.paths().iter().any(|p| p.is_selected() && p.is_ip()) {
                        direct += 1;
                    }
                }
                Protocol::Outdated(p) => outdated.push((k.clone(), p)),
                Protocol::Unknown => {}
            }
        }
        outdated.sort();
        (online, direct, outdated)
    }

    /// `f` on `member`'s link, once it said `hello` in our protocol.
    fn ok_link<R>(&self, member: &str, f: impl FnOnce(&Link) -> R) -> Option<R> {
        let live = self.live.lock().unwrap();
        live.get(member)
            .filter(|l| matches!(l.protocol, Protocol::Ok(_)))
            .map(f)
    }

    /// `member`'s connection, for a file stream of its own (`files::fetch`).
    pub fn conn_of(&self, member: &str) -> Option<Connection> {
        self.ok_link(member, |l| l.conn.clone())
    }

    /// Queues `f` on `member`'s connection; fails when it has none.
    pub fn send(&self, member: &str, f: Frame) -> Result<()> {
        match self.ok_link(member, |l| l.tx.send((f, None)).is_ok()) {
            Some(true) => Ok(()),
            Some(false) => Err("connection closed".into()),
            None => Err("not connected".into()),
        }
    }

    /// Counts a dropped frame of `kind` (`status`'s `dropped`).
    pub(crate) fn dropped(&self, kind: &'static str) {
        *self.dropped.lock().unwrap().entry(kind).or_default() += 1;
    }

    /// Takes `conn` (dialed by `dialer`) as `key`'s connection, unless the one held wins: of
    /// two that crossed, the one the lower member key dialed; else the newer. The loser is
    /// closed. A member dials only when it holds no link, so one that dials long after the link
    /// held came up has lost it (its daemon crashed): the held one is dead, whoever dialed it.
    fn adopt(&self, key: &str, me: &str, conn: &Connection, dialer: &str, tx: &Tx) -> bool {
        let lower = key.min(me);
        let mut live = self.live.lock().unwrap();
        if let Some(old) = live.get(key) {
            if old.dialer == lower && dialer != lower && old.since.elapsed() < CROSSING {
                return false;
            }
            old.conn.close(VarInt::from_u32(SUPERSEDED), b"superseded");
        }
        let link = Link {
            conn: conn.clone(),
            tx: tx.clone(),
            dialer: dialer.to_string(),
            since: Instant::now(),
            protocol: Protocol::Unknown,
            memory: false,
            heads_sent: None,
        };
        live.insert(key.to_string(), link);
        true
    }

    /// Whether `key`'s link is still `conn` and said `hello` in our protocol.
    fn speaks_ours(&self, key: &str, conn: &Connection) -> bool {
        current(&mut self.live.lock().unwrap(), key, conn)
            .is_some_and(|l| matches!(l.protocol, Protocol::Ok(_)))
    }

    /// The links that said `hello` in our protocol with `memory`.
    fn memory_links(&self) -> Vec<(String, Connection, Tx)> {
        let live = self.live.lock().unwrap();
        live.iter()
            .filter(|(_, l)| l.memory && matches!(l.protocol, Protocol::Ok(_)))
            .map(|(k, l)| (k.clone(), l.conn.clone(), l.tx.clone()))
            .collect()
    }

    /// Sends `ours` as `MemoryHeads` on `key`'s link unless it was the last heads sent there:
    /// a side says its heads once per change, so two sides never answer each other forever.
    fn send_heads(&self, key: &str, conn: &Connection, ours: &BTreeMap<String, u64>) {
        self.with_link(key, conn, |l| {
            if l.heads_sent.as_ref() != Some(ours) {
                l.heads_sent = Some(ours.clone());
                eprintln!("net: sent memory heads to {}", short(key));
                let heads = ours.clone();
                let _ = l.tx.send((Frame::MemoryHeads { heads }, None));
            }
        });
    }

    /// Whether `key`'s link is still `conn`, said `hello` in our protocol and syncs memory.
    fn speaks_memory(&self, key: &str, conn: &Connection) -> bool {
        current(&mut self.live.lock().unwrap(), key, conn)
            .is_some_and(|l| l.memory && matches!(l.protocol, Protocol::Ok(_)))
    }

    /// Runs `f` on `key`'s link if it is still `conn`.
    fn with_link(&self, key: &str, conn: &Connection, f: impl FnOnce(&mut Link)) {
        if let Some(l) = current(&mut self.live.lock().unwrap(), key, conn) {
            f(l);
        }
    }

    fn forget(&self, key: &str, conn: &Connection) {
        let mut live = self.live.lock().unwrap();
        if current(&mut live, key, conn).is_some() {
            live.remove(key);
            self.disconnected.notify_waiters();
        }
    }
}

/// `key`'s link, if it is still `conn`.
fn current<'a>(
    live: &'a mut HashMap<String, Link>,
    key: &str,
    conn: &Connection,
) -> Option<&'a mut Link> {
    live.get_mut(key)
        .filter(|l| l.conn.stable_id() == conn.stable_id())
}

/// A member's dialing: one in flight, and whether the last one failed (logged once, not
/// every 30 s).
#[derive(Default)]
struct DialState {
    dialing: bool,
    failed: bool,
}

/// One connection's incoming roster sync.
#[derive(Default)]
struct Incoming {
    /// The pages of the sync in progress.
    page: Vec<Entry>,
    /// Entries waiting for their parents.
    pending: Vec<Entry>,
    /// The roster heads at the last `apply`.
    tried: Vec<String>,
    /// A presence was stored from this connection: later ones must carry a newer `seq`.
    presence_stored: bool,
}

/// The running endpoint. Cheap to clone; the daemon's `Peers` hold the connection state.
#[derive(Clone)]
pub struct Net(Arc<Inner>);

struct Inner {
    endpoint: Endpoint,
    daemon: Arc<Daemon>,
    dials: Mutex<HashMap<String, DialState>>,
}

impl Net {
    /// Binds the endpoint (secret = the member key, the relays known without the network,
    /// mDNS when `config.lan`) and starts accepting, dialing every active member, and keeping
    /// the relay list.
    pub async fn start(daemon: Arc<Daemon>) -> Result<Net> {
        daemon
            .peers
            .load_known(&daemon.dir, &daemon.team.lock().unwrap().roster);
        let lan = {
            let t = daemon.team.lock().unwrap();
            for v in [&t.config.relay, &t.roster.relay].into_iter().flatten() {
                if !v.trim().is_empty() && relay::parse(v).is_none() {
                    eprintln!("relay: ignored {v:?} (not an https relay URL)");
                }
            }
            daemon.peers.relays_changed(&t);
            t.config.lan
        };
        let secret = SecretKey::from_bytes(&daemon.identity.signing.to_bytes());
        // Always a relay transport (an empty map is direct only), so a relay set later can be
        // added at runtime.
        let urls = daemon.peers.relays.lock().unwrap().urls.clone();
        let relay_only = daemon.peers.knobs().relay_only || (proxied() && !urls.is_empty());
        let map = urls.into_iter().map(relay_config);
        let mut b = Endpoint::builder(presets::Minimal)
            // A VM whose only way out is an HTTP proxy (UDP blocked) still reaches the relay.
            .proxy_from_env()
            .secret_key(secret)
            .alpns(vec![ALPN.to_vec(), JOIN_ALPN.to_vec()])
            .relay_mode(RelayMode::Custom(map.collect()));
        if relay_only {
            b = b.clear_ip_transports();
        }
        if lan {
            b = b.address_lookup(iroh_mdns_address_lookup::MdnsAddressLookup::builder());
        }
        let endpoint = b.bind().await?;
        let port = endpoint.bound_sockets().first().map_or(0, |a| a.port());
        let _ = daemon.peers.port.set(port);
        let _ = daemon.peers.lan.set(lan);
        if lan {
            local::publish(&daemon.identity.key, port);
            if daemon.peers.lan_status() == "blocked" {
                eprintln!("{}", os::words::LAN_BLOCKED);
            }
        }
        let _ = daemon.peers.endpoint.set(endpoint.clone());
        daemon.peers.knobs();
        let net = Net(Arc::new(Inner {
            endpoint,
            daemon,
            dials: Mutex::default(),
        }));
        tokio::spawn(net.clone().accept_loop());
        tokio::spawn(net.clone().keep_up());
        tokio::spawn(net.clone().flush_loop());
        tokio::spawn(net.clone().relay_loop());
        tokio::spawn(net.clone().memory_loop());
        Ok(net)
    }

    /// Brings the endpoint's relays to the list in effect (`peers.relays`) whenever
    /// `relays_changed` pokes. iroh keeps the connection to its home relay up itself (and the
    /// dial loop redials members through every relay), so this only changes which relays
    /// there are.
    async fn relay_loop(self) {
        let d = &self.0.daemon;
        // What the endpoint has.
        let mut applied = d.peers.relays.lock().unwrap().urls.clone();
        loop {
            tokio::select! {
                _ = d.peers.relay_changed.notified() => {}
                _ = self.0.endpoint.closed() => return,
            }
            let urls = d.peers.relays.lock().unwrap().urls.clone();
            if urls == applied {
                continue;
            }
            let ep = &self.0.endpoint;
            for u in applied.iter().filter(|u| !urls.contains(u)) {
                ep.remove_relay(u).await;
            }
            for u in urls.iter().filter(|u| !applied.contains(u)) {
                ep.insert_relay(u.clone(), Arc::new(relay_config(u.clone())))
                    .await;
            }
            applied = urls;
        }
    }

    pub async fn close(&self) {
        self.0.endpoint.close().await;
        // After the close, so the dial loop (which re-writes it) has stopped.
        if self.0.daemon.peers.lan.get() == Some(&true) {
            local::withdraw(&self.0.daemon.identity.key);
        }
    }

    /// Whether every task this endpoint started has ended (this handle is the last one).
    pub fn idle(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    async fn accept_loop(self) {
        while let Some(incoming) = self.0.endpoint.accept().await {
            let net = self.clone();
            tokio::spawn(async move {
                let Ok(accepting) = incoming.accept() else {
                    return;
                };
                let Ok(conn) = accepting.await else {
                    return;
                };
                if conn.alpn() == JOIN_ALPN {
                    crate::admission::serve(net.0.daemon.clone(), conn).await;
                } else {
                    let key = identity::key_of(conn.remote_id().as_bytes());
                    net.serve(conn, key, false).await;
                }
            });
        }
    }

    /// Dials every active member on start, after every roster change and every 30 s; after
    /// a change, closes the connections of members no longer active and pushes the change.
    /// Each round also re-writes the loopback address file (`local`): macOS deletes /tmp
    /// files nobody touched for 3 days. (The port is the endpoint's for its whole life.)
    async fn keep_up(self) {
        let d = &self.0.daemon;
        let mut tick = tokio::time::interval(REDIAL);
        loop {
            // A close wins over a ready tick, so no round writes the loopback file back after
            // `close` withdrew it.
            let changed = tokio::select! {
                biased;
                _ = self.0.endpoint.closed() => return,
                _ = tick.tick() => false,
                _ = d.peers.changed.notified() => true,
            };
            if d.peers.lan.get() == Some(&true) && !self.0.endpoint.is_closed() {
                local::publish(&d.identity.key, d.peers.port.get().copied().unwrap_or(0));
            }
            let to_dial = self.refresh(changed);
            for key in to_dial {
                tokio::spawn(self.clone().dial(key));
            }
        }
    }

    /// Each second our heads have moved (a local `remember`, or a page accepted from another
    /// peer), tells every memory peer (once per change, `send_heads`) and pushes it what it is
    /// not known to hold. A new link gets the same at its `hello`.
    async fn memory_loop(self) {
        let d = &self.0.daemon;
        let mut last = None;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = self.0.endpoint.closed() => return,
            }
            if !d.team.lock().unwrap().config.memory_sync {
                continue;
            }
            let dd = d.clone();
            let ours =
                tokio::task::spawn_blocking(move || memory::heads(&dd.store.lock().unwrap()));
            let Ok(Ok(ours)) = ours.await else { continue };
            if last.as_ref() == Some(&ours) {
                continue;
            }
            if last.replace(ours.clone()).is_none() {
                continue; // links up now were told at their `hello`
            }
            let dd = d.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for (key, conn, tx) in dd.peers.memory_links() {
                    dd.peers.send_heads(&key, &conn, &ours);
                    memsync::send_pages(&dd, &tx, &BTreeMap::new());
                }
            })
            .await;
        }
    }

    /// Sends what members are owed: on each `hello` every queued envelope of an online member,
    /// and on every `peers.outbox` poke (or each second) the envelopes due (`outbox::due`'s
    /// per-row backoff) and the receipts waiting; every 60 s (or the outbox knob, if shorter) expires what waited too long, here
    /// and in the outbox.
    async fn flush_loop(self) {
        let d = &self.0.daemon;
        let every = Duration::from_secs(d.peers.knobs().outbox_s.clamp(1, 60));
        let mut expired_at: Option<std::time::Instant> = None;
        loop {
            // Armed before the flush, so a `hello` during it is not missed.
            let connected = d.peers.connected.notified();
            tokio::pin!(connected);
            connected.as_mut().enable();
            let all = tokio::select! {
                _ = &mut connected => true,
                _ = d.peers.outbox.notified() => false,
                _ = tokio::time::sleep(Duration::from_secs(1)) => false,
                _ = self.0.endpoint.closed() => return,
            };
            let expire = expired_at.is_none_or(|t| t.elapsed() >= every);
            if expire {
                expired_at = Some(std::time::Instant::now());
            }
            match flush(d, all, expire) {
                Ok(wake) => (wake.iter()).for_each(|(k, _)| ipc::stored(d, k)),
                Err(e) => eprintln!("net: outbox: {e}"),
            }
            if expire {
                workers::tick(d, ipc::now() as i64); // a worker past its deadline stops
            }
        }
    }

    /// One sync section under `team`, then the peer table: returns the active
    /// members to dial.
    fn refresh(&self, changed: bool) -> Vec<String> {
        let d = &self.0.daemon;
        let team = d.team.lock().unwrap();
        let r = &team.roster;
        let mut live = d.peers.live.lock().unwrap();
        live.retain(|key, l| {
            let active = r.members.contains_key(key);
            if !active {
                eprintln!("net: closed {} (no longer a member)", short(key));
                // A removed member on a live link hears of it first (`removal_pages`).
                let told = match &l.protocol {
                    Protocol::Ok(heads) => removal_pages(r, key, heads),
                    _ => vec![],
                };
                if told.is_empty() {
                    l.conn.close(VarInt::from_u32(NOT_MEMBER), b"not a member");
                } else {
                    tokio::spawn(tell_then_close(l.conn.clone(), l.tx.clone(), told));
                }
            }
            active
        });
        if changed {
            // Peers with equal heads share one delta.
            let mut memo = HashMap::new();
            let (protocol, addrs) = (d.peers.knobs().protocol, d.peers.own_addrs());
            for l in live.values_mut() {
                let Protocol::Ok(heads) = &l.protocol else {
                    continue;
                };
                push_delta(&l.tx, r, heads, &mut memo, true);
                let _ = l.tx.send((
                    hello(r, protocol, addrs.clone(), team.config.memory_sync),
                    None,
                ));
                // After the push the peer holds all of ours: the next change sends only itself.
                l.protocol = Protocol::Ok(r.heads.clone());
            }
        }
        let mut dials = self.0.dials.lock().unwrap();
        r.members
            .keys()
            .filter(|k| **k != d.identity.key && !live.contains_key(*k))
            .filter(|k| {
                !std::mem::replace(&mut dials.entry((*k).clone()).or_default().dialing, true)
            })
            .cloned()
            .collect()
    }

    async fn dial(self, key: String) {
        let r = match self.0.daemon.peers.addr(&key) {
            Some(addr) => self.0.endpoint.connect(addr, ALPN).await.ok(),
            None => None,
        };
        // Logged when the outcome changes, not on every redial.
        let newly_failed = {
            let mut dials = self.0.dials.lock().unwrap();
            let s = dials.entry(key.clone()).or_default();
            s.dialing = false;
            !std::mem::replace(&mut s.failed, r.is_none()) && r.is_none()
        };
        match r {
            Some(conn) => self.serve(conn, key, true).await,
            None => {
                if newly_failed {
                    eprintln!("net: dial {}: failed", short(&key));
                }
            }
        }
    }

    /// One member connection, from the gate to its close.
    async fn serve(&self, conn: Connection, key: String, outgoing: bool) {
        let d = &self.0.daemon;
        let me = d.identity.key.as_str();
        let (tx, rx) = Tx::new();
        let dialer = if outgoing { me } else { key.as_str() };
        // The gate and the adoption are one section under `team`: a removal installed between
        // them would find nothing to close, and the ex-member's connection would be adopted.
        let refused: Option<(u32, &[u8])> = {
            let team = d.team.lock().unwrap();
            if key == me || !team.roster.members.contains_key(&key) {
                Some((NOT_MEMBER, b"not a member"))
            } else {
                if let Some(p) = d.peers.knobs().gate_pause {
                    std::thread::sleep(p);
                }
                if d.peers.adopt(&key, me, &conn, dialer, &tx) {
                    // The first frame, written once the stream is open.
                    let protocol = d.peers.knobs().protocol;
                    let addrs = d.peers.own_addrs();
                    let _ = tx.send((
                        hello(&team.roster, protocol, addrs, team.config.memory_sync),
                        None,
                    ));
                    None
                } else {
                    Some((SUPERSEDED, b"superseded"))
                }
            }
        };
        if let Some((code, reason)) = refused {
            if code == NOT_MEMBER {
                eprintln!("net: refused {} (not a member)", short(&key));
                // A removed member that dials in hears of it first (`tell_removed`).
                let r = d.team.lock().unwrap().roster.clone();
                if removal(&r, &key).is_some() && !outgoing {
                    return tell_removed(conn, r, key).await;
                }
            }
            conn.close(VarInt::from_u32(code), reason);
            return;
        }
        let streams = if outgoing {
            conn.open_bi().await
        } else {
            conn.accept_bi().await
        };
        if let Ok((mut send, mut recv)) = streams {
            eprintln!("net: connected {}", short(&key));
            let writer = async {
                if write_queued(&tx, rx, &mut send).await.is_err() {
                    eprintln!("net: {}: send queue full: closing", short(&key));
                }
            };
            let reader = async {
                let mut sync = Incoming::default();
                // After a `hello` of another protocol nothing more is served.
                let mut stale = false;
                while let Ok((f, raw)) = frames::read_raw(&mut recv).await {
                    if !stale {
                        stale = !self.on_frame(&key, &conn, f, raw, &mut sync, &tx);
                    }
                }
            };
            tokio::select! {
                _ = writer => {}
                _ = reader => {}
                _ = files::serve(d.clone(), key.clone(), conn.clone()) => {}
            }
        }
        // The peer took another connection from our key in this one's place: for a workspace's
        // sidecar, another process holding its key (the bridge counts these). A computer
        // daemon's event subscribers get it too, and ignore it like any event they do not know.
        if let Some(iroh::endpoint::ConnectionError::ApplicationClosed(c)) = conn.close_reason() {
            if c.error_code == VarInt::from_u32(SUPERSEDED) {
                let e = serde_json::json!({ "event": "superseded", "by_peer": short(&key) });
                let _ = d.events.send(e);
            }
        }
        d.peers.forget(&key, &conn);
        crate::presence::seen(d, &key);
        conn.close(VarInt::from_u32(0), b"");
        eprintln!("net: disconnected {}", short(&key));
    }

    /// Handles one frame from `key` (`raw`, its JSON as received); `false` once the peer
    /// speaks another protocol.
    fn on_frame(
        &self,
        key: &str,
        conn: &Connection,
        f: Frame,
        raw: serde_json::Value,
        sync: &mut Incoming,
        tx: &Tx,
    ) -> bool {
        let d = &self.0.daemon;
        let team = d.team.lock().unwrap();
        let Some(peer) = team.roster.members.get(key) else {
            return true; // the next refresh closes it
        };
        let short = peer.short.clone();
        let mut synced = false;
        let mut hello_ok = false;
        let (mut presence, mut envelope, mut answer) = (None, None, None);
        let (mut send_memory_heads, mut memory_heads, mut memory_entries) = (false, None, None);
        if let Err(why) = frames::from_peer_ok(&f, peer) {
            d.peers.dropped(f.kind());
            eprintln!("net: dropped a {} frame from {short} ({why})", f.kind());
        } else if let Frame::Hello {
            protocol: p,
            heads,
            addrs,
            memory,
        } = f
        {
            // A hint: bad ones are dropped, the hello is served.
            let addrs = parse_addrs(&addrs).unwrap_or_default();
            d.peers.learn(&d.dir, key, addrs, &team.roster);
            // ponytail: a hello costs O(log) under `team`, and a member may send them back to
            // back; rate-limit per connection if one does.
            if p != d.peers.knobs().protocol {
                eprintln!("net: {short} speaks protocol {p}");
                d.peers
                    .with_link(key, conn, |l| l.protocol = Protocol::Outdated(p));
                return false;
            }
            push_delta(tx, &team.roster, &heads, &mut HashMap::new(), false);
            d.peers.with_link(key, conn, |l| {
                l.protocol = Protocol::Ok(heads);
                l.memory = memory;
            });
            d.peers.connected.notify_waiters();
            hello_ok = true;
            send_memory_heads = memory && team.config.memory_sync;
        } else if let Frame::MemoryHeads { heads } = f {
            memory_heads = Some(heads);
        } else if let Frame::Memory { entries, .. } = f {
            memory_entries = Some(entries);
        } else if let Frame::Roster { entries, more } = f {
            sync.page.extend(entries);
            // A sync is applied once, at its last page (or when it alone would overflow).
            if !more || sync.page.len() >= MAX_PENDING {
                synced = !sync.page.is_empty();
                sync.pending.append(&mut sync.page);
            }
        } else if matches!(f, Frame::Presence { .. }) {
            presence = Some(f);
        } else if matches!(f, Frame::Envelope { .. }) {
            envelope = Some((f, raw));
        } else if matches!(f, Frame::ShareGrant { .. }) {
            // Retired with the desktop app's streams: an old peer's grant is decoded and ignored.
        } else if matches!(f, Frame::Ack { .. }) && d.peers.knobs().drop_acks {
            eprintln!("net: dropped an ack from {short} (debug)");
        } else if let Frame::Ack {
            id,
            state,
            reason,
            limit,
        }
        | Frame::Receipt {
            id,
            state,
            reason,
            limit,
        } = f
        {
            answer = Some((id, state, reason, limit));
        }
        // Waiting entries are retried after each sync, and when the roster changed: another
        // connection may have brought their parents.
        let due = !sync.pending.is_empty() && (synced || team.roster.heads != sync.tried);
        drop(team);
        // Outside `team`: ours may need a build (transcripts, git files: off the async
        // threads); storing theirs takes `store`.
        if hello_ok {
            let (d, tx, key, conn) = (d.clone(), tx.clone(), key.to_string(), conn.clone());
            tokio::task::spawn_blocking(move || {
                // Before the presence, so a peer without `memory` is proven to get none.
                if send_memory_heads {
                    match memory::heads(&d.store.lock().unwrap()) {
                        Ok(ours) => d.peers.send_heads(&key, &conn, &ours),
                        Err(e) => eprintln!("net: memory heads: {e}"),
                    }
                }
                let _ = tx.send((crate::presence::for_hello(&d), None));
            });
        }
        if let Some(theirs) = memory_heads.filter(|_| {
            d.team.lock().unwrap().config.memory_sync && d.peers.speaks_memory(key, conn)
        }) {
            let (d, tx) = (d.clone(), tx.clone());
            tokio::task::spawn_blocking(move || {
                // What the peer holds of ours numbers our next entry (`memory::saw`).
                if let Some(&n) = theirs.get(&d.identity.key) {
                    match memory::saw(&d.store.lock().unwrap(), &d.identity.key, n) {
                        Ok(true) => {}
                        // Said once per daemon: a peer repeats its heads.
                        Ok(false) if !ABSURD_HEAD.swap(true, Ordering::Relaxed) => {
                            eprintln!(
                                "net: ignored a peer's memory head for our key ({n}): out of range"
                            );
                        }
                        Ok(false) => {}
                        Err(e) => eprintln!("net: memory seen: {e}"),
                    }
                }
                // No answer with our own heads: they are sent when they change.
                memsync::send_pages(&d, &tx, &theirs);
            });
        }
        if let Some(entries) = memory_entries.filter(|_| {
            d.team.lock().unwrap().config.memory_sync && d.peers.speaks_memory(key, conn)
        }) {
            let (d, short) = (d.clone(), short.clone());
            tokio::task::spawn_blocking(move || memsync::store(&d, &short, &entries));
        }
        if let Some(p) = presence.filter(|_| d.peers.speaks_ours(key, conn)) {
            let first = !std::mem::replace(&mut sync.presence_stored, true);
            crate::presence::put(d, key, &p, ipc::now(), first);
        }
        if let Some((env, raw)) = envelope.filter(|_| d.peers.speaks_ours(key, conn)) {
            receive(d, key, &env, &raw, tx);
        }
        if let Some((id, state, reason, limit)) = answer {
            let store = d.store.lock().unwrap();
            let state = State::parse(&state).expect("checked by from_peer_ok");
            let (reason, limit) = (reason.as_deref(), limit.as_deref());
            match outbox::acked(&store, key, &id, state, reason, limit, ipc::now()) {
                Ok(Some(moved)) => {
                    eprintln!("net: {id} at {short}: {}", state.name());
                    d.peers.acked.notify_waiters();
                    if moved {
                        receipt_changed(d, &id, state.name(), reason);
                    }
                    // A decline closes the assignment now: its asker may be waiting on its inbox.
                    if moved && reason == Some("declined") {
                        let closed =
                            mail::expire_assignments(&store, &d.identity.short, ipc::now());
                        drop(store);
                        match closed {
                            Ok(woken) => woken.iter().for_each(|(k, _)| ipc::stored(d, k)),
                            Err(e) => eprintln!("net: close declined: {e}"),
                        }
                    }
                }
                Ok(None) => {
                    eprintln!("net: dropped an answer from {short} for {id} (not sent there)")
                }
                Err(e) => eprintln!("net: {id} at {short}: {e}"),
            }
        }
        if due {
            match apply(d, &mut sync.pending, &short) {
                Ok(heads) => sync.tried = heads,
                Err(e) => {
                    sync.tried.clear(); // what still waits is tried again at the next frame
                    eprintln!("net: applying roster from {short}: {e}");
                }
            }
        }
        true
    }
}

/// Member `key`'s envelope: checked and stored (`mail::receive`), answered with an `ack`.
/// One whose `from` is not the member's own is dropped unanswered.
/// An `app_*` envelope (the retired relay of a hosted app's call) is dropped unanswered.
fn receive(d: &Arc<Daemon>, key: &str, env: &Frame, raw: &serde_json::Value, tx: &Tx) {
    let Frame::Envelope {
        id,
        to,
        kind,
        files,
        ..
    } = env
    else {
        return;
    };
    if kind.starts_with("app_") {
        d.peers.dropped("app");
        // Not `id` or `kind`: the peer chose them.
        return eprintln!("net: dropped an app envelope from {}", short(key));
    }
    let team = d.team.lock().unwrap();
    let Some(peer) = team.roster.members.get(key) else {
        return;
    };
    let short = &peer.short;
    let ack = |state: State, reason: Option<String>, limit: Option<String>| {
        let ack = Frame::Ack {
            id: id.clone(),
            state: state.name().into(),
            reason,
            limit,
        };
        let _ = tx.send((ack, None));
    };
    let store = d.store.lock().unwrap();
    let me = &d.identity.short;
    let now = ipc::now();
    match mail::receive(
        &store,
        env,
        Some(raw),
        peer,
        &team.roster,
        me,
        &team.config,
        now,
    ) {
        Ok(mail::Answer {
            state,
            reason,
            limit,
            fresh,
            taken,
            cancelled,
        }) => {
            eprintln!("net: envelope {id} from {short}: {}", state.name());
            ack(state, reason, limit);
            // A fresh worker's address has no mailbox: nothing to wake, only a follow-up.
            match (taken, cancelled) {
                (Some(Taken::Held { hold }), _) => {
                    if let Ok(Some(h)) = holds::get(&store, hold) {
                        holds::shown(d, &team, &store, &h);
                    }
                }
                (Some(Taken::Start), _) if spark::is_spark(to) => {
                    drop((store, team));
                    spark::release(d, id);
                }
                (Some(Taken::Start), _) => {
                    drop((store, team));
                    if let Err(e) = workers::start(d, id) {
                        eprintln!("net: worker for {id}: {e}");
                    }
                }
                (_, Some(assign)) => {
                    let by = short.to_string();
                    drop((store, team));
                    if let Err(e) = workers::cancel(d, &assign, &by) {
                        eprintln!("net: cancel for {assign}: {e}");
                    }
                }
                // Mail with files has no mailbox row yet (`mail::record`).
                _ if state == State::Stored && fresh && !files.is_empty() => {
                    drop((store, team));
                    spark::release(d, id);
                }
                _ if state == State::Stored => {
                    drop((store, team));
                    ipc::stored(d, &Key(to.clone()));
                }
                _ => {}
            }
        }
        Err(e) => eprintln!("net: dropped envelope {id} from {short}: {e}"),
    }
}

/// Every subscriber hears that envelope `id`'s receipt moved to `state`.
fn receipt_changed(d: &Daemon, id: &str, state: &str, reason: Option<&str>) {
    let e =
        serde_json::json!({"event": "receipt_changed", "id": id, "state": state, "reason": reason});
    let _ = d.events.send(e);
}

/// One flush (`Net::flush_loop`): with `all`, every queued envelope of an online member,
/// whatever its backoff; with `expire`, first what waited too long.
/// Returns the askers whose assignments just timed out, with each timeout result's id, for the
/// caller to wake (`ipc::stored` needs the `Arc`).
fn flush(d: &Daemon, all: bool, expire: bool) -> Result<Vec<(Key, String)>> {
    let now = ipc::now();
    let online = d.peers.online();
    let store = d.store.lock().unwrap();
    let mut wake = vec![];
    if expire {
        mail::expire(&store, now)?;
        match mail::expire_assignments(&store, &d.identity.short, now) {
            Ok(keys) => wake = keys,
            Err(e) => eprintln!("net: expire assignments: {e}"),
        }
        for id in outbox::expire(&store, now, d.peers.knobs().outbox_s)? {
            receipt_changed(d, &id, State::Expired.name(), Some("unreachable"));
        }
        holds::expire_here(d, &store, now as i64)?;
        mail::forget(&store)?;
    }
    let due = outbox::due(&store, &online, if all { u64::MAX } else { now })?;
    for (id, member, f) in due {
        if d.peers.send(&member, f).is_ok() {
            outbox::sent(&store, &id, now)?;
        }
    }
    for (member, f) in outbox::receipts(&store)? {
        let Frame::Receipt { id, state, .. } = &f else {
            continue;
        };
        let (id, state) = (id.clone(), state.clone());
        if online.contains(&member) && d.peers.send(&member, f).is_ok() {
            outbox::told(&store, &member, &id, &state)?;
        }
    }
    Ok(wake)
}

/// Accepts the waiting entries whose parents are known (`accept_ready`); one replay and install
/// after. Under `team`, then `store`. Returns the roster's heads after.
fn apply(d: &Daemon, pending: &mut Vec<Entry>, from: &str) -> Result<Vec<String>> {
    let mut team = d.team.lock().unwrap();
    let store = d.store.lock().unwrap();
    if accept_ready(&store, &team.roster, pending, from)? {
        let new = roster::replay(&roster::entries(&store)?);
        net_ops::install(d, &mut team, &store, new)?;
    }
    Ok(team.roster.heads.clone())
}

/// Stores the `pending` entries whose parents `roster` or the store now holds, in order, until
/// none is left that can be, in one commit: whether `roster` now lacks any. On an error nothing
/// was stored and all of them wait again.
fn accept_ready(
    store: &Store,
    roster: &Roster,
    pending: &mut Vec<Entry>,
    from: &str,
) -> Result<bool> {
    let now = ipc::now() as i64;
    let waiting = pending.clone();
    let mut stored: HashSet<String> = HashSet::new();
    // A disk error can end the transaction at any write; one after that would be its own commit.
    let ended = || store.conn().is_autocommit();
    let took = (|| {
        let tx = store.begin()?;
        loop {
            let before = pending.len();
            pending.retain(|e| {
                let known = |p: &String| roster.knows(p) || stored.contains(p);
                let ready = !ended() && e.parents.iter().all(known);
                if ready {
                    match roster::accept(store, e, now) {
                        // One the store held but memory does not: its install failed before.
                        Ok(new) => {
                            let hash = e.hash();
                            if new || !roster.knows(&hash) {
                                stored.insert(hash);
                            }
                        }
                        Err(err) => eprintln!("net: refused a roster entry from {from}: {err}"),
                    }
                }
                !ready
            });
            if ended() {
                return Err("the roster entries could not be written".into());
            }
            if pending.len() == before {
                break;
            }
        }
        Ok(tx.commit()?)
    })();
    if took.is_err() {
        *pending = waiting;
    }
    if pending.len() > MAX_PENDING {
        eprintln!(
            "net: dropped {} waiting entries from {from}",
            pending.len() - MAX_PENDING
        );
        pending.truncate(MAX_PENDING);
    }
    took.map(|()| !stored.is_empty())
}

fn hello(r: &Roster, protocol: u32, addrs: Vec<String>, memory_sync: bool) -> Frame {
    Frame::Hello {
        protocol,
        heads: r.heads.clone(),
        addrs,
        memory: memory_sync,
    }
}

/// Answers a removed member's `hello` with the roster pages it lacks, the removal among them,
/// then refuses it: its install of them tells it it was removed (`net_ops::install`), and it
/// closes. Its `hello` is awaited 1 s, its close 3 s; the refusal follows whatever happened.
async fn tell_removed(conn: Connection, r: Roster, key: String) {
    let hello = async {
        let (send, mut recv) = conn.accept_bi().await.ok()?;
        match frames::read(&mut recv).await.ok()? {
            Frame::Hello { heads, .. } => Some((send, heads)),
            _ => None,
        }
    };
    let told = async {
        let (mut send, heads) = tokio::time::timeout(Duration::from_secs(1), hello)
            .await
            .ok()??;
        for f in removal_pages(&r, &key, &heads) {
            frames::write(&mut send, &f).await.ok()?;
        }
        Some(())
    };
    if told.await.is_some() {
        close_after_grace(&conn).await;
    }
    conn.close(VarInt::from_u32(NOT_MEMBER), b"not a member");
}

/// Waits up to 3 s for a told ex-member to close, then closes it as not a member.
async fn close_after_grace(conn: &Connection) {
    let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
    conn.close(VarInt::from_u32(NOT_MEMBER), b"not a member");
}

/// The hash of the last `remove` of `key` in `r`.
fn removal(r: &Roster, key: &str) -> Option<String> {
    let mut removes = r
        .log()
        .iter()
        .filter(|(_, e)| e.kind == roster::Kind::Remove && e.body["member"] == key);
    removes.next_back().map(|(h, _)| h.clone())
}

/// What a removed `key` at `heads` is told: the `remove` of it and those of its ancestors it
/// lacks, never anything after (later links and their secrets, later members).
fn removal_pages(r: &Roster, key: &str, heads: &[String]) -> Vec<Frame> {
    let Some(h) = removal(r, key) else {
        return vec![];
    };
    let mut upto = r.ancestors_of(&[&h]);
    upto.insert(h);
    let d = delta(r, heads);
    pages(d.into_iter().filter(|e| upto.contains(&e.hash())).collect())
}

/// Writes `told` on a live link (its writer, through `tx`), then waits up to 3 s for the
/// peer to close before closing it as not a member.
async fn tell_then_close(conn: Connection, tx: Tx, told: Vec<Frame>) {
    let mut last = None;
    for f in told {
        let (done, written) = tokio::sync::oneshot::channel();
        let _ = tx.send((f, Some(done)));
        last = Some(written);
    }
    if let Some(w) = last {
        let _ = tokio::time::timeout(Duration::from_secs(1), w).await;
    }
    close_after_grace(&conn).await;
    drop(tx);
}

/// Queues on `tx` the `roster` pages of what `heads` lacks (`memo` keeps them by heads); with
/// `quiet`, nothing when that is nothing.
fn push_delta(
    tx: &Tx,
    r: &Roster,
    heads: &[String],
    memo: &mut HashMap<Vec<String>, Vec<Frame>>,
    quiet: bool,
) {
    let frames = memo.entry(heads.to_vec()).or_insert_with(|| {
        let d = delta(r, heads);
        if quiet && d.is_empty() {
            vec![]
        } else {
            pages(d)
        }
    });
    for f in frames.iter() {
        let _ = tx.send((f.clone(), None));
    }
}

/// Of the roster's log (parents first), the entries that are neither `heads` nor their
/// ancestors; all of them when no head is known.
pub(crate) fn delta(r: &Roster, heads: &[String]) -> Vec<Entry> {
    let known: Vec<&String> = heads.iter().filter(|h| r.knows(h)).collect();
    let mut covered = r.ancestors_of(&known);
    covered.extend(known.into_iter().cloned());
    r.log()
        .iter()
        .filter(|(h, _)| !covered.contains(h))
        .map(|(_, e)| e.clone())
        .collect()
}

/// `entries` as `roster` frames in order: each closes before the next entry would take its
/// encoding past `PAGE_BYTES`, or at `PAGE_ENTRIES`; `more` on all but the last. At least one
/// frame, empty when there is nothing.
pub(crate) fn pages(entries: Vec<Entry>) -> Vec<Frame> {
    let empty = Frame::Roster {
        entries: vec![],
        more: false,
    };
    // `"more":false` is the longer spelling, so `base` bounds every page's overhead.
    let base = serde_json::to_vec(&empty).map_or(0, |v| v.len());
    let mut out: Vec<Vec<Entry>> = vec![vec![]];
    let mut size = base;
    for e in entries {
        // The entry and a comma.
        let n = serde_json::to_vec(&e).map_or(0, |v| v.len()) + 1;
        let cur = out.last().expect("one page");
        if !cur.is_empty() && (size + n > PAGE_BYTES || cur.len() == PAGE_ENTRIES) {
            out.push(vec![]);
            size = base;
        }
        size += n;
        out.last_mut().expect("one page").push(e);
    }
    let last = out.len() - 1;
    out.into_iter()
        .enumerate()
        .map(|(i, entries)| Frame::Roster {
            entries,
            more: i < last,
        })
        .collect()
}

/// Relay `url`: iroh's own config for one of its public relays (QUIC address discovery on);
/// any other without it (off in Phase 1: our relays serve HTTPS only).
pub(crate) fn relay_config(url: RelayUrl) -> iroh::RelayConfig {
    let public = iroh::defaults::prod::default_relay_map().get(&url);
    public.map_or_else(|| iroh::RelayConfig::new(url, None), |c| (*c).clone())
}

/// The relays in effect, in the log: their URLs and where they came from.
fn log_relays(l: &relay::List) {
    let source = serde_json::to_value(l.source).unwrap_or_default();
    let urls: Vec<String> = l.urls.iter().map(ToString::to_string).collect();
    eprintln!("relay: {source} {urls:?}");
}

pub(crate) fn short(key: &str) -> &str {
    key.get(..12).unwrap_or(key)
}

/// Whether an mDNS send goes out: `"on"`; `"blocked"` when it is refused with
/// `EHOSTUNREACH` while an interface that can multicast is up, which is what macOS answers
/// every multicast of a program without the Local Network permission; `"no network"` when no
/// such interface is up (Wi-Fi off gives the same error; on Windows the send may even pass, so
/// there the interfaces are asked either way). iroh's mDNS lookup only logs a
/// refusal (at `tracing` level, which this daemon does not print), so without this the daemon
/// is deaf to the LAN and says nothing. The probe is a 12-byte mDNS header with no questions:
/// nobody answers it.
fn lan_probe() -> &'static str {
    let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") else {
        return "on";
    };
    let r = s.send_to(&[0; 12], "224.0.0.251:5353");
    let refused = r.is_err_and(|e| os::lan_refused(&e));
    if !refused && !os::WINDOWS {
        return "on";
    }
    match (os::multicast_up(), refused) {
        (true, true) => "blocked",
        (true, false) => "on",
        (false, _) => "no network",
    }
}

/// This user's daemons on this computer, found over loopback: each writes
/// `<dir>/<member key>` = `127.0.0.1:<port>` at start and removes it at close. Loopback needs
/// no Local Network permission and no multicast, so two daemons on one Mac connect even when
/// mDNS cannot. A wrong or stale address costs one failed path, nothing more: iroh checks the
/// member key on every connection.
mod local {
    use crate::os::{
        files::{private, rename},
        same_computer_dir as dir,
    };
    use std::net::SocketAddr;

    /// `127.0.0.1:<port> <pid>`, mode 0600, written beside it and renamed into place, so a
    /// reader never sees it empty or half written.
    pub fn publish(key: &str, port: u16) {
        use std::io::Write;
        let Some(d) = dir() else {
            return;
        };
        let pid = std::process::id();
        let tmp = d.join(format!(".{key}.{pid}.tmp"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        let f = private(&mut options).open(&tmp);
        let written = f.and_then(|mut f| write!(f, "127.0.0.1:{port} {pid}"));
        if written.is_err() || rename(&tmp, &d.join(key)).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub fn withdraw(key: &str) {
        if let Some(d) = dir() {
            let _ = std::fs::remove_file(d.join(key));
        }
    }

    /// `key`'s address, unless the daemon that wrote it is gone (a crash leaves the file).
    pub fn addr(key: &str) -> Option<SocketAddr> {
        let s = std::fs::read_to_string(dir()?.join(key)).ok()?;
        let (addr, pid) = s.split_once(' ')?;
        let pid: u32 = pid.trim().parse().ok()?;
        crate::os::process(pid).ok()?;
        addr.parse().ok()
    }
}

/// Whether this computer reaches the internet through an HTTP(S) proxy (the variables iroh's
/// `proxy_from_env` reads). Such a network (a hosted agent's VM) intercepts UDP, so a direct
/// path there only breaks a connection the relay was carrying: use the relays alone, when
/// there are any.
pub(crate) fn proxied() -> bool {
    ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk error can end the transaction at one entry (here a trigger does): none of the page
    /// is stored, and all of it waits for the next try.
    #[test]
    fn roster_entries_the_disk_refused_wait_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let id = crate::identity::Identity::load_or_create(dir.path()).unwrap();
        let g = net_ops::genesis(&id, "ann", "mac", "acme", 1);
        roster::accept(&store, &g, 1).unwrap();
        let roster = roster::replay(&roster::entries(&store).unwrap());
        let entry = |name: &str| {
            let body = serde_json::json!({ "name": name });
            Entry::signed(&id, vec![g.hash()], roster::Kind::Meta, body, 2)
        };
        let page = vec![entry("one"), entry("two"), entry("three")];
        let sql = |sql: &str| store.conn().execute_batch(sql).unwrap();
        sql(
            "CREATE TEMP TRIGGER t BEFORE INSERT ON main.roster WHEN NEW.entry LIKE '%two%' \
             BEGIN SELECT RAISE(ROLLBACK, 'disk I/O error'); END",
        );
        let mut pending = page.clone();
        assert!(accept_ready(&store, &roster, &mut pending, "ann").is_err());
        assert_eq!(pending, page);
        assert_eq!(roster::entries(&store).unwrap().len(), 1, "stored in part");
        sql("DROP TRIGGER t");
        assert!(accept_ready(&store, &roster, &mut pending, "ann").unwrap());
        assert!(pending.is_empty());
        assert_eq!(roster::entries(&store).unwrap().len(), 4);
        // Held on disk but not in memory, as after an install that failed: sent again, it counts.
        assert!(accept_ready(&store, &roster, &mut page.clone(), "ann").unwrap());
        let roster = roster::replay(&roster::entries(&store).unwrap());
        assert!(!accept_ready(&store, &roster, &mut page.clone(), "ann").unwrap());
    }

    #[tokio::test]
    async fn a_peer_that_reads_nothing_is_cut_off_at_a_full_queue() {
        let (tx, rx) = Tx::new();
        // The peer's end, never read: the writer blocks once 64 bytes are in flight.
        let (mut ours, _theirs) = tokio::io::duplex(64);
        let writer = tokio::spawn({
            let tx = tx.clone();
            async move { write_queued(&tx, rx, &mut ours).await }
        });
        let frame = || {
            (
                Frame::MemoryHeads {
                    heads: BTreeMap::new(),
                },
                None,
            )
        };
        let mut queued = 0;
        while tx.send(frame()).is_ok() {
            queued += 1;
            assert!(queued <= SEND_QUEUE + 64, "the queue never filled");
            tokio::task::yield_now().await;
        }
        assert!(queued >= SEND_QUEUE);
        let stopped = tokio::time::timeout(Duration::from_secs(5), writer).await;
        assert_eq!(stopped.expect("the writer stopped").unwrap(), Err(()));
        // Once the writer is gone, sends fail instead of queueing.
        assert!(tx.send(frame()).is_err());
    }

    fn page() -> Queued {
        let f = Frame::Memory {
            entries: vec![],
            more: true,
        };
        (f, None)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn memory_pages_wait_for_a_slow_reader_past_the_queue() {
        let (tx, rx) = Tx::new();
        let (mut ours, mut theirs) = tokio::io::duplex(64);
        let writer = tokio::spawn({
            let tx = tx.clone();
            async move { write_queued(&tx, rx, &mut ours).await }
        });
        const PAGES: usize = 3 * SEND_QUEUE;
        const CONTROL: usize = 50;
        // A peer that reads, a millisecond per frame: far slower than the pages are made.
        let reader = tokio::spawn(async move {
            for _ in 0..PAGES + CONTROL {
                frames::read_raw(&mut theirs).await.unwrap();
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let sent = tokio::task::spawn_blocking({
            let tx = tx.clone();
            move || (0..PAGES).all(|_| tx.send_waiting(page(), memsync::PAGE_WAIT).is_ok())
        });
        // Frames sent without waiting (presence, acks) find room while the pages wait.
        let mut while_paging = 0;
        for _ in 0..CONTROL {
            tokio::time::sleep(Duration::from_millis(5)).await;
            while_paging += usize::from(!sent.is_finished());
            let heads = Frame::MemoryHeads {
                heads: BTreeMap::new(),
            };
            assert!(
                tx.send((heads, None)).is_ok(),
                "a control frame was refused"
            );
        }
        assert!(
            while_paging > CONTROL / 2,
            "the pages were done: {while_paging}"
        );
        assert!(sent.await.unwrap(), "a page was refused");
        tokio::time::timeout(Duration::from_secs(10), reader)
            .await
            .expect("the peer got every page")
            .unwrap();
        assert!(!writer.is_finished(), "the link was closed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn memory_pages_to_a_peer_that_reads_nothing_close_it_after_the_wait() {
        let (tx, rx) = Tx::new();
        let (mut ours, _theirs) = tokio::io::duplex(64);
        let writer = tokio::spawn({
            let tx = tx.clone();
            async move { write_queued(&tx, rx, &mut ours).await }
        });
        let wait = Duration::from_millis(100);
        let sent = tokio::task::spawn_blocking(move || {
            (0..2 * SEND_QUEUE)
                .take_while(|_| tx.send_waiting(page(), wait).is_ok())
                .count()
        });
        let sent = sent.await.unwrap();
        // The pages stop short of the headroom, plus what the writer took off the queue.
        assert!(
            (SEND_QUEUE - HEADROOM..SEND_QUEUE).contains(&sent),
            "{sent} sent"
        );
        let stopped = tokio::time::timeout(Duration::from_secs(5), writer).await;
        assert_eq!(stopped.expect("the writer stopped").unwrap(), Err(()));
    }

    #[test]
    fn memory_queued_on_a_link_is_not_claimed_again() {
        let (tx, _rx) = Tx::new();
        let heads = |n| BTreeMap::from([("a".to_string(), n)]);
        // The peer says it holds 3 of our 10: paging starts past 3, and 10 is marked.
        assert_eq!(tx.claim(&heads(3), &heads(10)), heads(3));
        // The same heads again (a repeated `MemoryHeads`), or the memory loop's push: nothing
        // is paged again.
        assert_eq!(tx.claim(&heads(3), &heads(10)), heads(10));
        assert_eq!(tx.claim(&BTreeMap::new(), &heads(10)), heads(10));
        // A new entry: only it.
        assert_eq!(tx.claim(&BTreeMap::new(), &heads(11)), heads(10));
        // A new connection knows nothing yet.
        let (tx, _rx) = Tx::new();
        assert_eq!(tx.claim(&heads(3), &heads(11)), heads(3));
    }
}
