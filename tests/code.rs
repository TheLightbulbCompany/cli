//! The invite code: a join with four words over the code rendezvous, on a loopback relay.
#![cfg(unix)] // windows: task 11

mod common;

use common::{computer, dialog, members, person, until, Env};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayMode};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use lightbulb::code;
use serde_json::{json, Value};
use std::net::Ipv4Addr;

fn relay_only() -> (&'static str, String) {
    ("LIGHTBULB_CONNECT_DEBUG_RELAY_ONLY", "1".into())
}

async fn relay_server() -> (Server, String) {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.unwrap();
    let url = format!("http://{}", server.http_addr().unwrap());
    (server, url)
}

/// A founder and its invite's code.
fn inviter(url: &str) -> (Env, String, Value) {
    let a = Env::new();
    a.daemon(
        false,
        &format!("{}relay = \"{url}\"\n", computer("mac")),
        &[dialog("Allow"), relay_only()],
    );
    let r = person(&a, json!({"id": 1, "op": "team.invite"}));
    assert_eq!(r["ok"], true, "{r}");
    let code = r["code"].as_str().expect("an invite carries a code").into();
    (a, code, r)
}

fn joiner(url: &str, name: &str) -> Env {
    let b = Env::new();
    b.daemon(
        false,
        &format!("{}relay = \"{url}\"\n", computer(name)),
        &[relay_only()],
    );
    b
}

fn join(e: &Env, code: &str) -> Value {
    person(
        e,
        json!({"id": 1, "op": "team.join", "code": code, "name": "bob"}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_code_joins_once_and_a_second_try_or_a_wrong_code_fails() {
    let (_server, url) = relay_server().await;
    let (a, code, r) = inviter(&url);
    assert!(r["link"]
        .as_str()
        .unwrap()
        .starts_with("https://thelightbulb.company/j#"));
    assert!(!r["line"].as_str().unwrap().contains("NAME"));
    // Typed loosely: spaces and capitals.
    let b = joiner(&url, "mbp");
    let r = join(&b, &code.replace('-', " ").to_uppercase());
    assert_eq!(r["state"], "admitted", "{r}");
    until(10, "A lists B", || members(&a).len() == 2);
    // Used: a second computer gets nothing from the same code.
    let c = joiner(&url, "air");
    let r = join(&c, &code);
    assert_eq!(
        (r["state"].as_str(), r["reason"].as_str()),
        (Some("refused"), Some("no_code")),
        "{r}"
    );
    // Wrong: some other code, and a string that is no code at all.
    let other = (0..)
        .map(|_| code::generate())
        .find(|o| *o != code)
        .unwrap();
    for bad in [other.as_str(), "not a code"] {
        let r = join(&c, bad);
        assert_eq!(r["reason"], "no_code", "{r}");
        assert!(!r.to_string().contains(bad), "the answer repeats the code");
    }
}

/// An endpoint on the relay at `url`, and the address the inviter serves `code` at now.
async fn code_dialer(url: &str, code: &str) -> (Endpoint, EndpointAddr) {
    let relay: iroh::RelayUrl = url.parse().unwrap();
    let ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(
            [iroh::RelayConfig::new(relay.clone(), None)]
                .into_iter()
                .collect(),
        ))
        .bind()
        .await
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let to =
        EndpointAddr::new(code::secret(code, code::window(now)).public()).with_relay_url(relay);
    (ep, to)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_bad_callers_close_the_listener() {
    let (_server, url) = relay_server().await;
    let (_a, code, _) = inviter(&url);
    let (ep, addr) = code_dialer(&url, &code).await;
    let to = || addr.clone();
    let mut served = 0;
    for i in 0..7 {
        let Ok(Ok(conn)) = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            ep.connect(to(), code::ALPN),
        )
        .await
        else {
            assert!(i >= 5, "the listener closed after {i} callers");
            continue;
        };
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(b"let me in").await.unwrap();
        send.finish().unwrap();
        let got = recv.read_to_end(8192).await.unwrap_or_default();
        assert!(got.is_empty(), "a bad caller got an answer");
        served += 1;
    }
    assert_eq!(served, 5, "exactly five bad callers are answered");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_code_serves_a_single_use_link_of_its_own() {
    let (_server, url) = relay_server().await;
    let a = Env::new();
    a.daemon(
        false,
        &format!("{}relay = \"{url}\"\n", computer("mac")),
        &[dialog("Allow"), relay_only()],
    );
    let r = person(&a, json!({"id": 1, "op": "team.invite", "mode": "open"}));
    let code = r["code"].as_str().expect("a code").to_string();
    let printed = lightbulb::ticket::decode(r["ticket"].as_str().unwrap()).unwrap();
    // Take the ticket the code serves, as a joiner's `code::fetch` does.
    let (ep, addr) = code_dialer(&url, &code).await;
    let conn = ep.connect(addr, code::ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(b"ticket").await.unwrap();
    send.finish().unwrap();
    let served = String::from_utf8(recv.read_to_end(8192).await.unwrap()).unwrap();
    let t = lightbulb::ticket::decode(&served).unwrap();
    assert_eq!(t.mode, "open");
    assert_ne!(
        t.ticket_id, printed.ticket_id,
        "the code serves the printed link"
    );
    let name = members(&a)[0]["name"].as_str().unwrap().to_string();
    assert_eq!(
        (&t.inviter_name, &printed.inviter_name),
        (&Some(name.clone()), &Some(name))
    );
    let join_with = |e: &Env, name: &str| {
        person(
            e,
            json!({"id": 1, "op": "team.join", "ticket": served, "name": name}),
        )
    };
    let r = join_with(&joiner(&url, "mbp"), "bob");
    assert_eq!(r["state"], "admitted", "{r}");
    let r = join_with(&joiner(&url, "air"), "carol");
    assert_eq!(
        (r["state"].as_str(), r["reason"].as_str()),
        (Some("refused"), Some("bad_ticket")),
        "a second join with the code's link: {r}"
    );
}

/// An agent's invite prints a link and a code: one click, so one person, by either, and the
/// roster says whose agent invited them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_code_and_link_are_one_invite() {
    let (_server, url) = relay_server().await;
    let mut a = Env::new();
    a.pin = Some(common::this_pin());
    a.daemon(
        false,
        &format!("{}relay = \"{url}\"\n", computer("mac")),
        &[dialog("Invite"), relay_only()],
    );
    let me = std::process::id();
    let birth = lightbulb::os::process(me).unwrap().birth_micros;
    a.ask(
        json!({"id": 1, "op": "register", "session": {"provider": "claude",
        "conversation": "c1", "pid": me, "birth_micros": birth, "cwd": "/tmp"}}),
    );
    let name = members(&a)[0]["name"].clone();
    let r = a.ask(json!({"id": 1, "op": "team.invite", "name": "Riley"}));
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(members(&a)[0]["name"], name, "an agent names nobody");
    let live = || a.ask(json!({"id": 1, "op": "team.get"}))["live_invites"].clone();
    assert_eq!(live(), json!([r["invite_id"]]));
    let joined = join(&joiner(&url, "mbp"), r["code"].as_str().unwrap());
    assert_eq!(joined["state"], "admitted", "{joined}");
    assert_eq!(live(), json!([]));
    let by = |m: &Value| m["by"].as_str().is_some_and(|b| b.ends_with("/claude-1"));
    assert!(members(&a).iter().any(by), "{:?}", members(&a));
    let second = person(
        &joiner(&url, "air"),
        json!({"id": 1, "op": "team.join", "ticket": r["ticket"], "name": "carol"}),
    );
    assert_eq!(second["reason"], "bad_ticket", "{second}");
}
