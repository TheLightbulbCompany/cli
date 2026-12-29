//! iroh for the Blood program, behind a small C interface. Only the transport is here: endpoints,
//! dials, connections and their streams, with the settings of `src/net/mod.rs` and `src/code.rs`. Who is
//! let in, what is sent and what it means are the caller's.
//!
//! Endpoints and connections are numbers. A stream is one end of a Unix socket pair whose bytes
//! are the stream's, so the caller waits on it as on any socket; its end of file is the peer's
//! finish, or the connection's end. (On Windows a socket cannot be handed over: a call that gives one
//! gives a port of 127.0.0.1 instead; the caller connects to it and names its own port in `lb_took`.) Every call may block except `lb_close`, `lb_who`, `lb_direct`,
//! `lb_addrs`, `lb_port`, `lb_home_up`, `lb_public`, `lb_sign`, `lb_verify`,
//! `lb_json` and `lb_lower`. Texts are UTF-8 with their length; lists are parted by commas.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use iroh::endpoint::{presets, Connection, ConnectionError, RecvStream, SendStream, VarInt};
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayConfig, RelayMode, RelayUrl, SecretKey, Watcher};
use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::net::{Shutdown, SocketAddr};
#[cfg(windows)]
use std::net::{TcpListener, TcpStream as Socket};
#[cfg(unix)]
use std::os::fd::{AsRawFd, IntoRawFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream as Socket;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use tokio::task::JoinSet;

#[derive(Clone)]
struct Conn {
    c: Connection,
    ep: i64,
    /// Told when the peer has everything of a stream we finished.
    acked: Arc<Notify>,
}

static NEXT: AtomicI64 = AtomicI64::new(1);
static ENDPOINTS: Mutex<Option<HashMap<i64, Endpoint>>> = Mutex::new(None);
static CONNS: Mutex<Option<HashMap<i64, Conn>>> = Mutex::new(None);
/// Where the number of each connection that came in is written.
static CAME: OnceLock<Socket> = OnceLock::new();

fn rt() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        // A Mac's sockets are told one by one (`quiet`); without either, a write to an end that closed ends us.
        #[cfg(all(unix, not(target_vendor = "apple")))]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("iroh")
            .enable_all()
            .build()
            .expect("threads for the transport")
    })
}
fn put<T>(all: &Mutex<Option<HashMap<i64, T>>>, v: T) -> i64 {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    all.lock().unwrap().get_or_insert_default().insert(n, v);
    n
}
fn get<T: Clone>(all: &Mutex<Option<HashMap<i64, T>>>, n: i64) -> Option<T> {
    all.lock().unwrap().as_ref()?.get(&n).cloned()
}
/// Runs `f` for at most `ms`, or as long as it takes when 0.
fn within<T>(ms: u64, f: impl Future<Output = Option<T>>) -> Option<T> {
    rt().block_on(async {
        if ms == 0 {
            return f.await;
        }
        tokio::time::timeout(Duration::from_millis(ms), f).await.ok()?
    })
}

/// # Safety
/// `p` is `n` readable bytes, or `n` is 0.
unsafe fn text<'a>(p: *const u8, n: usize) -> &'a str {
    std::str::from_utf8(bytes(p, n)).unwrap_or("")
}
unsafe fn bytes<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if n == 0 { &[] } else { std::slice::from_raw_parts(p, n) }
}
/// Copies `s` out when it fits; its length, or -1.
unsafe fn give(s: &[u8], out: *mut u8, room: usize) -> i64 {
    if s.len() > room {
        return -1;
    }
    std::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len());
    s.len() as i64
}
fn list<T: std::str::FromStr>(s: &str) -> Vec<T> {
    s.split(',').filter_map(|x| x.parse().ok()).collect()
}
/// As `net::relay_config`: iroh's own setting for its public relays, any other without address discovery.
fn relay_config(url: RelayUrl) -> RelayConfig {
    let public = iroh::defaults::prod::default_relay_map().get(&url);
    public.map_or_else(|| RelayConfig::new(url, None), |c| (*c).clone())
}

/// The Ed25519 public key of `seed`. These three are the CLI's `src/identity.rs`, with the crate it uses.
/// # Safety
/// `seed` is 32 readable bytes, `out` 32 writable ones.
#[no_mangle]
pub unsafe extern "C" fn lb_public(seed: *const u8, out: *mut u8) {
    let key = SigningKey::from_bytes(bytes(seed, 32).try_into().unwrap());
    give(key.verifying_key().as_bytes(), out, 32);
}
/// Signs `n` bytes with `seed`.
/// # Safety
/// `seed` is 32 readable bytes, `msg` `n`; `out` is 64 writable ones.
#[no_mangle]
pub unsafe extern "C" fn lb_sign(seed: *const u8, msg: *const u8, n: usize, out: *mut u8) {
    let key = SigningKey::from_bytes(bytes(seed, 32).try_into().unwrap());
    give(&key.sign(bytes(msg, n)).to_bytes(), out, 64);
}
/// 1 when `sig` is `key`'s signature over the message, checked strictly; else 0, for anything malformed too.
/// # Safety
/// The three are readable for their lengths.
#[no_mangle]
pub unsafe extern "C" fn lb_verify(key: *const u8, key_n: usize, msg: *const u8, n: usize, sig: *const u8, sig_n: usize) -> i32 {
    let Ok(key) = bytes(key, key_n).try_into() else { return 0 };
    let (key, sig) = (VerifyingKey::from_bytes(key), Signature::from_slice(bytes(sig, sig_n)));
    matches!((key, sig), (Ok(k), Ok(s)) if k.verify_strict(bytes(msg, n), &s).is_ok()) as i32
}

/// Copies `s` out when it fits; the room it needs.
unsafe fn give_all(s: &[u8], out: *mut u8, room: usize) -> i64 {
    give(s, out, room);
    s.len() as i64
}
/// JSON text as the CLI reads it and writes it again (the last of a repeated key, its spelling of numbers), or -1.
/// A signature covers that text, so both programs must agree on it.
/// # Safety
/// `json` is `n` readable bytes; `out` is `room` writable ones.
#[no_mangle]
pub unsafe extern "C" fn lb_json(json: *const u8, n: usize, out: *mut u8, room: usize) -> i64 {
    match serde_json::from_slice::<serde_json::Value>(bytes(json, n)) {
        Ok(v) => give_all(v.to_string().as_bytes(), out, room),
        Err(_) => -1,
    }
}
/// `s` in lower case as the CLI has it: names that are the same this way are taken.
/// # Safety
/// `s` is `n` readable bytes; `out` is `room` writable ones.
#[no_mangle]
pub unsafe extern "C" fn lb_lower(s: *const u8, n: usize, out: *mut u8, room: usize) -> i64 {
    give_all(text(s, n).to_lowercase().as_bytes(), out, room)
}

/// A socket on which 8 bytes, big end first, come for each connection that came in. Once per process.
#[no_mangle]
pub extern "C" fn lb_events() -> i32 {
    hand_over(|ours| {
        ours.set_nonblocking(true)?;
        CAME.set(ours).map_err(|_| std::io::ErrorKind::AlreadyExists.into())
    })
    .unwrap_or(-1)
}

/// Gives `take` our end of a new socket; what names the other end to the caller.
#[cfg(unix)]
fn hand_over(take: impl FnOnce(Socket) -> std::io::Result<()>) -> std::io::Result<i32> {
    let (ours, theirs) = Socket::pair()?;
    quiet(&ours);
    quiet(&theirs);
    take(ours)?;
    Ok(theirs.into_raw_fd())
}

#[cfg(windows)]
type Take = Box<dyn FnOnce(Socket) -> std::io::Result<()> + Send>;
/// The ports the caller has not connected to yet, and who gets our end.
#[cfg(windows)]
static OFFERED: Mutex<Option<HashMap<i32, (TcpListener, Take)>>> = Mutex::new(None);

#[cfg(windows)]
fn hand_over(take: impl FnOnce(Socket) -> std::io::Result<()> + Send + 'static) -> std::io::Result<i32> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port() as i32;
    OFFERED.lock().unwrap().get_or_insert_default().insert(port, (l, Box::new(take)));
    Ok(port)
}

/// The caller has connected to `port` from its own port `from`: only that connection is taken, never one
/// another program made. 0 when it is; `from` 0 takes the offer back.
#[cfg(windows)]
#[no_mangle]
pub extern "C" fn lb_took(port: i32, from: i32) -> i32 {
    let Some((l, take)) = OFFERED.lock().unwrap().as_mut().and_then(|m| m.remove(&port)) else { return -1 };
    let _in = rt().enter();
    // The caller's connection is there already, so this waits for nothing.
    while from > 0 {
        let Ok((s, peer)) = l.accept() else { return -1 };
        if peer.ip().is_loopback() && peer.port() as i32 == from {
            let _ = s.set_nodelay(true);
            return if take(s).is_ok() { 0 } else { -1 };
        }
    }
    -1
}

/// The iroh project's public relays.
/// # Safety
/// `out` is `room` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn lb_default_relays(out: *mut u8, room: usize) -> i64 {
    let urls: Vec<String> = iroh::defaults::prod::default_relay_map().urls::<Vec<_>>().iter().map(ToString::to_string).collect();
    give(urls.join(",").as_bytes(), out, room)
}

/// Binds an endpoint; its number, or -1. `flags`: 1 finds others on the local network, 2 uses relays alone.
/// # Safety
/// `secret` is 32 bytes; the texts are readable for their lengths.
#[no_mangle]
pub unsafe extern "C" fn lb_open(secret: *const u8, alpns: *const u8, alpns_n: usize, relays: *const u8, relays_n: usize, flags: u32) -> i64 {
    let secret = SecretKey::from_bytes(bytes(secret, 32).try_into().unwrap());
    let alpns = text(alpns, alpns_n).split(',').map(|a| a.as_bytes().to_vec()).collect();
    // Always a relay transport (an empty map is direct only), so a relay set later can be added.
    let map = list(text(relays, relays_n)).into_iter().map(relay_config);
    let mut b = Endpoint::builder(presets::Minimal)
        .proxy_from_env()
        .secret_key(secret)
        .alpns(alpns)
        .relay_mode(RelayMode::Custom(map.collect()));
    if flags & 2 != 0 {
        b = b.clear_ip_transports();
    }
    if flags & 1 != 0 {
        b = b.address_lookup(iroh_mdns_address_lookup::MdnsAddressLookup::builder());
    }
    let Some(ep) = within(0, async { b.bind().await.ok() }) else { return -1 };
    let n = put(&ENDPOINTS, ep.clone());
    rt().spawn(async move {
        while let Some(incoming) = ep.accept().await {
            tokio::spawn(async move {
                let Ok(accepting) = incoming.accept() else { return };
                let Ok(c) = accepting.await else { return };
                let id = put(&CONNS, Conn { c, ep: n, acked: Arc::default() });
                // Nobody listens, or too many wait already.
                let told = CAME.get().is_some_and(|mut s| s.write(&id.to_be_bytes()).is_ok_and(|n| n == 8));
                if !told {
                    close(id, 0, b"");
                }
            });
        }
    });
    n
}

/// Closes endpoint `ep` and its connections, and every wait on them.
#[no_mangle]
pub extern "C" fn lb_stop(ep: i64) {
    let e = ENDPOINTS.lock().unwrap().as_mut().and_then(|m| m.remove(&ep));
    if let Some(e) = e {
        within(3_000, async { Some(e.close().await) });
        if let Some(m) = CONNS.lock().unwrap().as_mut() {
            m.retain(|_, c| c.ep != ep);
        }
    }
}

/// The UDP port of `ep`, 0 when it has none.
#[no_mangle]
pub extern "C" fn lb_port(ep: i64) -> i32 {
    get(&ENDPOINTS, ep).and_then(|e| e.bound_sockets().first().map(|a| a.port() as i32)).unwrap_or(0)
}

/// The direct addresses of `ep` now.
/// # Safety
/// `out` is `room` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn lb_addrs(ep: i64, out: *mut u8, room: usize) -> i64 {
    let Some(e) = get(&ENDPOINTS, ep) else { return 0 };
    let all: Vec<String> = e.addr().ip_addrs().map(ToString::to_string).collect();
    give(all.join(",").as_bytes(), out, room)
}

/// Whether `ep` is connected to its home relay.
#[no_mangle]
pub extern "C" fn lb_home_up(ep: i64) -> i32 {
    get(&ENDPOINTS, ep).is_some_and(|e| e.home_relay_status().get().iter().any(|r| r.is_connected())) as i32
}

/// Adds the relays `add` to `ep` and takes `remove` away.
/// # Safety
/// The texts are readable for their lengths.
#[no_mangle]
pub unsafe extern "C" fn lb_relays(ep: i64, add: *const u8, add_n: usize, remove: *const u8, remove_n: usize) {
    let Some(e) = get(&ENDPOINTS, ep) else { return };
    let (add, remove) = (list::<RelayUrl>(text(add, add_n)), list::<RelayUrl>(text(remove, remove_n)));
    within(10_000, async {
        for u in &remove {
            e.remove_relay(u).await;
        }
        for u in add {
            e.insert_relay(u.clone(), Arc::new(relay_config(u))).await;
        }
        Some(())
    });
}

/// Connects `ep` for `alpn` to the first of `keys` (32 bytes each) that answers, at every one of
/// `addrs` and `relays` at once and wherever `ep` finds it; the connection's number, or -1 when that
/// fails or `ms` passes (0: no limit of ours).
/// # Safety
/// The texts and `keys` are readable for their lengths.
#[no_mangle]
pub unsafe extern "C" fn lb_dial(ep: i64, keys: *const u8, keys_n: usize, addrs: *const u8, addrs_n: usize, relays: *const u8, relays_n: usize, alpn: *const u8, alpn_n: usize, ms: u64) -> i64 {
    let Some(e) = get(&ENDPOINTS, ep) else { return -1 };
    let (addrs, relays) = (list::<SocketAddr>(text(addrs, addrs_n)), list::<RelayUrl>(text(relays, relays_n)));
    let keys: Vec<PublicKey> = bytes(keys, keys_n).chunks_exact(32).filter_map(|k| PublicKey::from_bytes(k.try_into().unwrap()).ok()).collect();
    let alpn = bytes(alpn, alpn_n).to_vec();
    let got = within(ms, async {
        let mut tries = JoinSet::new();
        for k in keys {
            let at = addrs.iter().fold(EndpointAddr::new(k), |a, s| a.with_ip_addr(*s));
            let at = relays.iter().fold(at, |a, u| a.with_relay_url(u.clone()));
            let (e, alpn) = (e.clone(), alpn.clone());
            tries.spawn(async move { e.connect(at, &alpn).await.ok() });
        }
        while let Some(done) = tries.join_next().await {
            if let Ok(Some(c)) = done {
                return Some(c);
            }
        }
        None
    });
    got.map_or(-1, |c| put(&CONNS, Conn { c, ep, acked: Arc::default() }))
}

/// Whose connection `conn` is: the peer's key and what it is for (`alpn`, its length in
/// `alpn_n`); the number of our endpoint, or -1.
/// # Safety
/// `key` is 32 writable bytes, `alpn` 64.
#[no_mangle]
pub unsafe extern "C" fn lb_who(conn: i64, key: *mut u8, alpn: *mut u8, alpn_n: *mut u32) -> i64 {
    let Some(c) = get(&CONNS, conn) else { return -1 };
    give(c.c.remote_id().as_bytes(), key, 32);
    *alpn_n = give(c.c.alpn(), alpn, 64).max(0) as u32;
    c.ep
}

/// Whether `conn` goes straight to the peer now, not through a relay.
#[no_mangle]
pub extern "C" fn lb_direct(conn: i64) -> i32 {
    get(&CONNS, conn).is_some_and(|c| c.c.paths().iter().any(|p| p.is_selected() && p.is_ip())) as i32
}

/// A stream of `conn`, opened when `open` is 1, else the next the peer opens; its socket, or -1.
/// `bulk` 1: what it carries waits for the other streams, and it ends when nothing moves for 30 s.
#[no_mangle]
pub extern "C" fn lb_stream(conn: i64, open: i32, bulk: i32, ms: u64) -> i32 {
    let Some(c) = get(&CONNS, conn) else { return -1 };
    let got = within(ms, async {
        let (send, recv) = if open == 1 { c.c.open_bi().await.ok()? } else { c.c.accept_bi().await.ok()? };
        if bulk == 1 {
            let _ = send.set_priority(-1);
        }
        hand_over(move |ours| carry(c, send, recv, bulk == 1, ours)).ok()
    });
    got.unwrap_or(-1)
}

/// A write to a socket whose other end is gone is an error, not a signal; the caller may not ignore those.
#[cfg(unix)]
fn quiet(s: &Socket) {
    let (on, wide): (libc::c_int, libc::c_int) = (1, 262_144);
    let set = |what, v: &libc::c_int| unsafe {
        libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, what, (v as *const libc::c_int).cast(), 4)
    };
    #[cfg(target_vendor = "apple")]
    set(libc::SO_NOSIGPIPE, &on);
    #[cfg(not(target_vendor = "apple"))]
    let _ = on;
    set(libc::SO_SNDBUF, &wide);
}

/// Moves bytes between a stream and `ours` until both ways ended.
fn carry(conn: Conn, mut send: SendStream, mut recv: RecvStream, bulk: bool, ours: Socket) -> std::io::Result<()> {
    let whole = ours.try_clone()?;
    ours.set_nonblocking(true)?;
    #[cfg(unix)]
    let (mut r, mut w) = tokio::net::UnixStream::from_std(ours)?.into_split();
    #[cfg(windows)]
    let (mut r, mut w) = tokio::net::TcpStream::from_std(ours)?.into_split();
    let c = conn.c.clone();
    tokio::spawn(async move {
        let mut buf = vec![0; 65_536];
        loop {
            let n = tokio::select! {
                n = r.read(&mut buf) => n.unwrap_or(0),
                _ = c.closed() => return,
            };
            if n == 0 {
                break;
            }
            let idle = Duration::from_secs(if bulk { 30 } else { 315_360_000 });
            let wrote = tokio::time::timeout(idle, send.write_all(&buf[..n])).await;
            if !matches!(wrote, Ok(Ok(()))) {
                // The caller's next write fails.
                let _ = whole.shutdown(Shutdown::Both);
                return;
            }
        }
        if send.finish().is_ok() && send.stopped().await.is_ok_and(|code| code.is_none()) {
            conn.acked.notify_one();
        }
    });
    tokio::spawn(async move {
        let mut buf = vec![0; 65_536];
        while let Ok(Some(n)) = recv.read(&mut buf).await {
            if w.write_all(&buf[..n]).await.is_err() {
                return;
            }
        }
        let _ = w.shutdown().await;
    });
    Ok(())
}

/// Waits until the peer has all of the stream of `conn` we finished; 1 when it does.
#[no_mangle]
pub extern "C" fn lb_acked(conn: i64, ms: u64) -> i32 {
    let Some(c) = get(&CONNS, conn) else { return 0 };
    within(ms, async {
        let acked = c.acked.notified();
        tokio::pin!(acked);
        tokio::select! {
            biased;
            _ = &mut acked => Some(()),
            // The peer may leave as soon as it has it all: what it acknowledged may still be told.
            _ = c.c.closed() => tokio::time::timeout(Duration::from_millis(200), acked).await.ok(),
        }
    })
    .is_some() as i32
}

/// Waits for `conn` to end: the code the peer closed it with, -1 when it ended otherwise, -2 when it has not.
#[no_mangle]
pub extern "C" fn lb_gone(conn: i64, ms: u64) -> i64 {
    let Some(c) = get(&CONNS, conn) else { return -1 };
    match within(ms, async { Some(c.c.closed().await) }) {
        Some(ConnectionError::ApplicationClosed(a)) => a.error_code.into_inner() as i64,
        Some(_) => -1,
        None => -2,
    }
}

fn close(conn: i64, code: u32, why: &[u8]) {
    let c = CONNS.lock().unwrap().as_mut().and_then(|m| m.remove(&conn));
    if let Some(c) = c {
        c.c.close(VarInt::from_u32(code), why);
    }
}
/// Closes `conn` and forgets its number.
/// # Safety
/// `why` is readable for its length.
#[no_mangle]
pub unsafe extern "C" fn lb_close(conn: i64, code: u32, why: *const u8, why_n: usize) {
    close(conn, code, bytes(why, why_n));
}
