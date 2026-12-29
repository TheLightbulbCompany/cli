//! Relay fallback: two computers that cannot reach each other directly talk through a relay
//! (iroh's own relay server, run here over plain HTTP on the loopback); a team's own relay,
//! which replaces the default.

use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use lightbulb::config::Config;
use lightbulb::relay;
use serde_json::{json, Value};
use std::net::Ipv4Addr;
use std::time::Duration;

mod common;
use common::named;

use common::{bin_exe, out, peers, person, seed_pair, session, until, Env};

/// A relay server on the loopback, at `port` (0: any), and its URL.
/// A fixed port can stay held for a moment after the last server on it shut down: retry.
async fn relay_server(port: u16) -> (Server, String) {
    let mut tries = 0;
    loop {
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, port)));
        match Server::spawn(config).await {
            Ok(server) => {
                let url = format!("http://{}", server.http_addr().unwrap());
                return (server, url);
            }
            Err(_) if port != 0 && tries < 50 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => panic!("relay server on port {port}: {e:#}"),
        }
    }
}

/// The debug knob that takes this daemon's direct (IP) transports away: relay only.
fn relay_only() -> (&'static str, String) {
    ("LIGHTBULB_CONNECT_DEBUG_RELAY_ONLY", "1".into())
}

/// `url` as the engine writes it (`RelayUrl`'s form: a trailing `/`).
fn canon(url: &str) -> String {
    relay::parse(url).unwrap().to_string()
}

fn online(e: &Env) -> bool {
    e.status()["peers"]["online"] == 1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_flow_via_relay_when_direct_is_blocked() {
    let (_server, url) = relay_server(0).await;
    let (a, b) = (Env::new(), Env::new());
    seed_pair(&a, &b);
    let cfg = format!("relay = \"{url}\"\n");
    b.daemon(false, &cfg, &[]);
    // A has no direct transport: every byte to or from it goes through the relay.
    a.daemon(false, &cfg, &[relay_only()]);
    until(30, "both online through the relay", || {
        online(&a) && online(&b)
    });
    until(30, "A's relay is up", || a.status()["relay"] == "ok");
    // B has direct transports, yet its only path to A is the relay: not counted as direct
    // (a direct link counts 1: `net_two`).
    let s = b.status();
    assert_eq!(
        (&s["peers"]["online"], &s["peers"]["direct"]),
        (&json!(1), &json!(0)),
        "{s}"
    );
    let (sa, sb) = (session(&a, "a1"), session(&b, "b1"));
    a.send(&sa, &sb, "via the relay", "r1", None);
    assert_eq!(b.take_one(&sb)["text"], "via the relay");
    // The relay saw only ciphertext: the log names no body either.
    let log = std::fs::read_to_string(a.state.path().join("daemon.log")).unwrap();
    assert!(!log.contains("via the relay"));
}

/// An HTTP proxy to any name's port on this computer; the names asked for.
async fn proxy() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let asked = std::sync::Arc::<std::sync::Mutex<Vec<String>>>::default();
    let seen = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut head = vec![];
                while !head.ends_with(b"\r\n\r\n") {
                    match s.read_u8().await {
                        Ok(b) => head.push(b),
                        Err(_) => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let mut words = head.split_whitespace();
                let (Some(how), Some(to)) = (words.next(), words.next()) else {
                    return;
                };
                // `CONNECT host:port`, else `GET http://host:port/path`.
                let to = to.trim_start_matches("http://");
                let to = to.split('/').next().unwrap().to_string();
                let port = to.rsplit(':').next().unwrap().parse::<u16>().unwrap();
                seen.lock().unwrap().push(to);
                let mut far = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                    .await
                    .unwrap();
                match how {
                    "CONNECT" => s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap(),
                    _ => far.write_all(head.as_bytes()).await.unwrap(),
                }
                let _ = tokio::io::copy_bidirectional(&mut s, &mut far).await;
            });
        }
    });
    (url, asked)
}

/// A hosted agent's computer: the only way out is an HTTP proxy, UDP goes nowhere, and names are
/// for the proxy to look up. The relay's name here is known to the proxy alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn behind_a_proxy_messages_go_through_it_to_the_relay() {
    let (server, _) = relay_server(0).await;
    let relay = format!("relay.invalid:{}", server.http_addr().unwrap().port());
    let (proxy, asked) = proxy().await;
    let (a, b) = (Env::new(), Env::new());
    seed_pair(&a, &b);
    let cfg = format!("relay = \"http://{relay}\"\n");
    b.daemon(false, &cfg, &[("HTTP_PROXY", proxy.clone())]);
    // A knows B's address, and does not use it.
    a.daemon(false, &cfg, &[("http_proxy", proxy), peers(&[&b])]);
    until(30, "both online through the proxy", || {
        online(&a) && online(&b)
    });
    until(30, "A's relay is up", || a.status()["relay"] == "ok");
    assert_eq!(a.status()["peers"]["direct"], 0);
    let asked = asked.lock().unwrap().clone();
    assert!(asked.iter().all(|h| *h == relay), "{asked:?}");
    let (sa, sb) = (session(&a, "a1"), session(&b, "b1"));
    a.send(&sa, &sb, "there", "r1", None);
    assert_eq!(b.take_one(&sb)["text"], "there");
    b.send(&sb, &sa, "and back", "r2", None);
    assert_eq!(a.take_one(&sa)["text"], "and back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_down_keeps_mail_queued() {
    // The relay comes back on this same port, so at the same URL.
    let (server, url) = relay_server(0).await;
    let port = server.http_addr().unwrap().port();
    let (a, b) = (Env::new(), Env::new());
    seed_pair(&a, &b);
    let cfg = format!("relay = \"{url}\"\n");
    b.daemon(false, &cfg, &[]);
    a.daemon(false, &cfg, &[relay_only()]);
    until(30, "both online through the relay", || {
        online(&a) && online(&b)
    });
    until(30, "A's relay is up", || a.status()["relay"] == "ok");

    server.shutdown().await.unwrap();
    until(30, "A sees the relay down", || {
        a.status()["relay"] == "unreachable"
    });
    let (sa, sb) = (session(&a, "a1"), session(&b, "b1"));
    assert_eq!(a.send(&sa, &sb, "later", "r1", None)["state"], "queued");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(a.state(&sa, "r1"), "queued");
    assert_eq!(b.unread(&sb), 0);

    let (_server, again) = relay_server(port).await;
    assert_eq!(again, url);
    until(90, "stored once the relay is back", || {
        a.state(&sa, "r1") == "stored"
    });
    assert_eq!(b.take_one(&sb)["text"], "later");
}

/// The relay going down takes nothing from two computers that also reach each other
/// directly (one network): they stay online, and a message sent after the outage is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_down_leaves_the_direct_path_working() {
    let (server, url) = relay_server(0).await;
    let (a, b) = (Env::new(), Env::new());
    seed_pair(&a, &b);
    let cfg = format!("relay = \"{url}\"\n");
    b.daemon(false, &cfg, &[]);
    a.daemon(false, &cfg, &[peers(&[&b])]);
    until(30, "A's relay is up", || a.status()["relay"] == "ok");
    until(30, "a direct link", || a.status()["peers"]["direct"] == 1);

    server.shutdown().await.unwrap();
    until(30, "A sees the relay down", || {
        a.status()["relay"] == "unreachable"
    });
    assert!(online(&a) && online(&b));
    let (sa, sb) = (session(&a, "a1"), session(&b, "b1"));
    a.send(&sa, &sb, "same network", "r1", None);
    assert_eq!(b.take_one(&sb)["text"], "same network");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn team_relay_from_meta_replaces_the_default() {
    let (_server, team_relay) = relay_server(0).await;
    let (a, b) = (Env::new(), Env::new());
    seed_pair(&a, &b);
    b.daemon(false, "", &[]);
    // A's daemon takes this test process for an agent (a person's requests come through
    // `person`).
    let me = std::process::id();
    let birth = lightbulb::os::process(me).unwrap().birth_micros;
    let pin = ("LIGHTBULB_CONNECT_HOOK_CALLER", format!("{me}:{birth}"));
    a.daemon(false, "", &[peers(&[&b]), pin]);
    until(10, "both online", || online(&a) && online(&b));
    let got = |e: &Env| e.ask(json!({"id": 1, "op": "relay.get"}));
    // Nothing set (and the tests' knob keeps the public relays away): direct only.
    assert_eq!(got(&a)["source"], "none");

    // The founder sets the team's relay: config here, `meta {relay}` for everyone.
    let r = person(&a, json!({"id": 1, "op": "relay.set", "url": team_relay}));
    assert_eq!(
        (r["ok"].as_bool(), r["team"].as_bool()),
        (Some(true), Some(true)),
        "{r}"
    );
    let config = Config::load(a.state.path()).unwrap();
    assert_eq!(config.relay.as_deref(), Some(team_relay.as_str()));
    // In effect at once: `relay.get` and a ticket minted right away.
    assert_eq!(got(&a)["source"], "config");
    let t = person(&a, json!({"id": 1, "op": "team.invite"}));
    let ticket = lightbulb::ticket::decode(t["ticket"].as_str().unwrap()).unwrap();
    assert_eq!(ticket.relay_hint, canon(&team_relay));
    until(10, "B adopts the team's relay", || {
        got(&b)["source"] == "team"
    });
    assert_eq!(got(&b)["urls"], json!([canon(&team_relay)]));
    until(30, "B reaches the team's relay", || {
        b.status()["relay"] == "ok"
    });
    // A teammate's ticket carries the relay in effect.
    let t = person(&b, json!({"id": 1, "op": "team.invite"}));
    let ticket = lightbulb::ticket::decode(t["ticket"].as_str().unwrap()).unwrap();
    assert_eq!(ticket.relay_hint, canon(&team_relay));
    // `--local`: the founder's own relay only; the team keeps its relay.
    let mine = "http://127.0.0.1:2";
    let r = person(
        &a,
        json!({"id": 1, "op": "relay.set", "url": mine, "local": true}),
    );
    assert_eq!(r["team"], false, "{r}");
    assert_eq!(got(&a)["urls"], json!([canon(mine)]));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(got(&b)["urls"], json!([canon(&team_relay)]));

    let roster = lightbulb::roster::replay(&lightbulb::roster::entries(&b.store()).unwrap());
    let l = relay::list(&None, &roster.relay);
    assert_eq!(
        (l.source, l.urls),
        (
            relay::Source::Team,
            vec![relay::parse(&team_relay).unwrap()]
        )
    );

    // `relay` alone prints the list and its source.
    let o = a.detached(&[bin_exe(), "relay"], "");
    assert_eq!(out(&o), format!("config  {}\n", canon(mine)));
    // An agent may not move the team's traffic.
    let r: Value = a.ask(json!({"id": 1, "op": "relay.set", "url": "http://x"}));
    assert_eq!(r["reason"], "not_a_person", "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_joiner_reaches_the_inviter_through_the_relay_hint_alone() {
    let (_server, url) = relay_server(0).await;
    let (a, c) = (Env::new(), Env::new());
    // A uses the relay; C knows no address of A's and has no relay of its own.
    a.daemon(
        false,
        &format!("relay = \"{url}\"\n"),
        &[("LIGHTBULB_CONNECT_DIALOG", "Allow".into())],
    );
    until(30, "A's relay is up", || a.status()["relay"] == "ok");
    let r = person(&a, json!({"id": 1, "op": "team.invite"}));
    let t = r["ticket"].as_str().unwrap().to_string();
    assert_eq!(
        lightbulb::ticket::decode(&t).unwrap().relay_hint,
        canon(&url)
    );
    c.daemon(false, "", &[relay_only()]);
    assert_eq!(c.status()["relay"], "none");
    let r = person(
        &c,
        json!({"id": 1, "op": "team.join", "ticket": t, "name": "carol", "kind": "computer"}),
    );
    assert_eq!(r["state"], "admitted", "{r}");
}

/// The hint a ticket carries with `list` in effect.
fn hint(list: relay::List) -> String {
    let p = lightbulb::net::Peers::default();
    *p.relays.lock().unwrap() = list;
    p.relay_hint()
}

#[test]
fn default_relays_are_used_when_nothing_is_configured() {
    // Nothing set: the iroh project's public relays, from the iroh crate.
    let l = relay::list(&None, &None);
    assert_eq!(l.source, relay::Source::Default);
    assert_eq!(l.urls, relay::default_urls());
    assert!(!l.urls.is_empty());
    assert!(l.urls.iter().all(|u| u
        .host_str()
        .is_some_and(|h| h.ends_with("relay.n0.iroh.link."))));
    // A ticket carries no hint for them: the joiner has the default too.
    assert_eq!(hint(l), "");
}

#[test]
fn team_relay_overrides_the_default() {
    let team = Some("https://team.example".to_string());
    let l = relay::list(&None, &team);
    assert_eq!(l.source, relay::Source::Team);
    assert_eq!(l.urls, [relay::parse("https://team.example").unwrap()]);
    // The founder's relay travels in the ticket's hint.
    assert_eq!(hint(l), canon("https://team.example"));
    let mine = Some("https://mine.example".to_string());
    assert_eq!(relay::list(&mine, &team).source, relay::Source::Config);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_clear_returns_to_the_default() {
    let (_server, url) = relay_server(0).await;
    let e = Env::new();
    // The default on: the knob that keeps the other tests off the internet is cleared.
    let on = ("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "0".to_string());
    let config = format!("relay = \"{url}\"\n");
    e.daemon(false, &config, &[on]);
    let o = e.detached(&[bin_exe(), "relay"], "");
    assert_eq!(out(&o), format!("config  {}\n", canon(&url)));
    let o = e.detached(&[bin_exe(), "relay", "--clear", "--local"], "");
    assert_eq!(
        out(&o),
        "Relay cleared for this computer. Back to the default: the iroh project's public relays.\n"
    );
    let o = e.detached(&[bin_exe(), "relay"], "");
    assert_eq!(
        out(&o),
        named(
            "default  the iroh project's public relays (aps1-1.relay.n0.iroh.link, \
             euc1-1.relay.n0.iroh.link, use1-1.relay.n0.iroh.link, usw1-1.relay.n0.iroh.link)\n\
             Set your own: lightbulb relay <url>\n"
        )
    );
    let o = e.detached(&[bin_exe(), "doctor"], "");
    assert!(
        out(&o).contains("\nRelay                default\n"),
        "{}",
        out(&o)
    );
    e.ask(json!({"id": 1, "op": "shutdown"}));
}
