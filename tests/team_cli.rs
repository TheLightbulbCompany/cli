//! The team verbs against the built binary: `invite`, `remove`, `leave`, and the roster the
//! daemon keeps across restarts.

use lightbulb::daemon::net_ops;
use lightbulb::identity::Identity;
use lightbulb::roster::{self, Entry, Kind};
use lightbulb::store::Store;
use serde_json::json;
use std::io::{Read, Write};
use std::process::Output;

mod common;
use common::named;

use common::{bin_exe, dialog, err, out, Env};

impl Env {
    /// A daemon that takes this test process for an agent.
    fn pinned() -> Env {
        let mut e = Env::new();
        e.pin = Some(common::this_pin());
        e
    }

    /// Seeds a two-member team "acme" before the daemon starts: this computer and aden's,
    /// founded by this computer or (`member`) by aden, admitting this one as "me".
    fn seed(&self, member: bool) {
        let me = Identity::load_or_create(self.state.path()).unwrap();
        let aden = Identity::load_or_create(tempfile::tempdir().unwrap().path()).unwrap();
        let (f, m, f_name, m_name) = if member {
            (&aden, &me, "aden", "me")
        } else {
            (&me, &aden, "prasiddha", "aden")
        };
        let g = net_ops::genesis(f, f_name, "mac", "acme", 1);
        let a = Entry::signed(
            f,
            vec![g.hash()],
            Kind::Admit,
            json!({"member": m.key, "name": m_name, "computer": "mbp", "person_id": m.key,
                   "kind": "computer", "role": "member"}),
            2,
        );
        let store = Store::open(&self.state.path().join("state.db")).unwrap();
        roster::accept(&store, &g, 10).unwrap();
        roster::accept(&store, &a, 10).unwrap();
    }

    /// The binary with `args`, run by a person (`detached`).
    fn run(&self, args: &[&str]) -> Output {
        let o = self.detached(&[[bin_exe()].as_slice(), args].concat(), "");
        if !o.status.success() {
            eprintln!("{args:?}: {}", err(&o)); // shown when the test fails
        }
        o
    }

    fn team_id(&self) -> String {
        self.ask(json!({"id": 1, "op": "status"}))["team"]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Stops the daemon and waits until it has let go of its lock.
    fn stop(&self) {
        let mut s = common::connect(self).unwrap();
        writeln!(s, r#"{{"id":1,"op":"shutdown"}}"#).unwrap();
        let _ = s.read_to_end(&mut vec![]);
        let lock = std::fs::File::open(self.state.path().join("daemon.lock")).unwrap();
        lock.lock().unwrap();
    }

    fn entries(&self) -> Vec<Entry> {
        roster::entries(&Store::open(&self.state.path().join("state.db")).unwrap()).unwrap()
    }
}

fn line_start() -> String {
    named("lightbulb join '")
}
const HEADER: &str =
    "If the code doesn't work, send this line (or paste it on your other computer):\n";

/// What `invite` printed before the code (a notice, or nothing), and the join command at the
/// end; the code and the page link come between, for the same invite (at most 6 lines).
fn invite_parts(o: &std::process::Output) -> (String, String) {
    let text = out(o);
    assert!(text.lines().count() <= 7, "{text}");
    let (before, rest) = text.split_once(HEADER).unwrap_or_else(|| panic!("{text}"));
    let lines: Vec<&str> = rest.lines().collect();
    let [line] = lines[..] else { panic!("{text}") };
    let ticket = line
        .strip_prefix(line_start().as_str())
        .and_then(|t| t.strip_suffix('\''))
        .unwrap_or_else(|| panic!("{text}"));
    let mut before: Vec<&str> = before.lines().collect();
    let link = before.pop().unwrap_or_default();
    // The page link carries the ticket in runs with a `.` between (`ticket::web_link`).
    let sent = link
        .strip_prefix("Or send this link:  https://thelightbulb.company/j#")
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(sent.replace('.', ""), ticket, "{text}");
    let code = before.pop().unwrap_or_default();
    assert!(
        code.starts_with("Already have it:  ") && code.contains(" join "),
        "{text}"
    );
    let install = before.pop().unwrap_or_default();
    let words = code
        .split_whitespace()
        .nth(5)
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(
        install,
        named(&format!("New to Lightbulb? This installs it and joins:  curl -fsSL https://thelightbulb.company/install.sh | sh -s -- join {words}")),
        "{text}"
    );
    let notice = before.iter().map(|l| format!("{l}\n")).collect::<String>();
    (notice, line.to_string())
}

/// The join command `invite` printed.
fn printed_link(o: &std::process::Output) -> String {
    invite_parts(o).1
}

#[test]
fn invite_reprints_the_same_link_until_new() {
    let e = Env::new();
    let first = printed_link(&e.run(&["invite"]));
    assert!(first.starts_with(&line_start()), "{first}");
    assert_eq!(printed_link(&e.run(&["invite"])), first);
    let (notice, line) = invite_parts(&e.run(&["invite", "--new"]));
    assert_eq!(
        notice,
        "Every earlier invite from this computer stopped working.\n"
    );
    assert!(line != first, "{line}");
    assert_eq!(printed_link(&e.run(&["invite"])), line);
    let (once, _) = invite_parts(&e.run(&["invite", "--once"]));
    assert!(once.starts_with("One-time invite, expires "), "{once}");
    assert!(once.ends_with(" UTC.\n"), "{once}");
    // The once link leaves the reusable one alone.
    assert_eq!(printed_link(&e.run(&["invite"])), line);
}

#[test]
fn a_plain_member_opens_links_but_cannot_remove_the_founder() {
    // A team founded elsewhere by aden, which admitted this computer as a plain member.
    let e = Env::new();
    e.seed(true);
    let team = out(&e.run(&["team"]));
    assert!(
        team.starts_with("Team \"acme\" — 2 computers\n  You ("),
        "{team}"
    );
    assert!(team.contains("  aden · "), "{team}");
    assert!(
        team.ends_with(&named("Invite someone: lightbulb invite\n")),
        "{team}"
    );
    // The two seeded entries: no genesis over a joined team.
    assert_eq!(e.entries().len(), 2);
    // Every network is flat: any member makes an open link; nobody removes the founder.
    let r = common::person(&e, json!({"id": 1, "op": "team.invite", "mode": "open"}));
    assert_eq!(r["ok"], true, "{r}");
    let o = e.run(&["remove", "aden"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o).trim(),
        "aden started this team and cannot be removed. It can leave the team itself."
    );
    assert!(out(&e.run(&["team"])).contains("  aden · "));
    assert!(
        e.entries().iter().all(|x| x.kind != Kind::Remove),
        "no remove entry written"
    );
}

#[test]
fn remove_and_leave_from_an_agent_shell_are_refused() {
    let e = Env::pinned();
    e.seed(false);
    assert!(e.run(&["team"]).status.success()); // starts the pinned daemon
    let before = e.entries();
    for req in [
        json!({"op": "team.remove", "member": "aden"}),
        json!({"op": "team.leave"}),
    ] {
        let mut req = req;
        req["id"] = 1.into();
        let r = e.ask(req.clone());
        assert_eq!(
            (r["error"].as_str(), r["reason"].as_str()),
            (Some("bad_request"), Some("not_a_person")),
            "{req}"
        );
    }
    assert_eq!(e.entries(), before);
}

#[test]
fn an_agent_invite_is_always_one_time() {
    let e = Env::pinned();
    e.seed(false);
    e.daemon(false, "", &[dialog("Invite")]);
    for mode in ["reusable", "once", "new"] {
        let r = e.ask(json!({"id": 1, "op": "team.invite", "mode": mode}));
        assert_eq!(r["ok"], true, "{mode}: {r}");
        assert_eq!(r["mode"], "once", "{mode}: {r}");
    }
}

/// Don't invite, and no dialog at all (`""`: no screen, Linux, a timeout): nothing is made, and
/// the live link is not shown. The agent is told what its person must do.
#[test]
fn an_agent_gets_no_invite_without_its_persons_click() {
    for button in ["Don't invite", ""] {
        let e = Env::pinned();
        e.seed(false);
        e.daemon(false, "", &[dialog(button)]);
        common::invite(&e, "reusable");
        let before = e.entries();
        for mode in ["reusable", "once", "new"] {
            let r = e.ask(json!({"id": 1, "op": "team.invite", "mode": mode}));
            assert_eq!(r["reason"], "not_a_person", "{button:?} {mode}: {r}");
            assert!(r["ticket"].is_null(), "{r}");
        }
        let o = e
            .base_cmd(std::process::Command::new(bin_exe()))
            .arg("invite")
            .output()
            .unwrap();
        assert_eq!((o.status.code(), out(&o)), (Some(1), String::new()));
        let said = err(&o);
        assert!(
            said.contains("Run this from your own terminal")
                && said.contains(&named(
                    "Ask your person to run lightbulb invite themselves."
                )),
            "{said}"
        );
        assert_eq!(e.entries(), before, "{button:?}");
    }
}

#[test]
fn a_person_may_still_mint_reusable_and_once_links() {
    let e = Env::new();
    assert!(e.run(&["team"]).status.success());
    for mode in ["reusable", "once"] {
        let r = common::person(&e, json!({"id": 1, "op": "team.invite", "mode": mode}));
        assert_eq!(
            (r["ok"].as_bool(), r["mode"].as_str()),
            (Some(true), Some(mode)),
            "{r}"
        );
    }
}

#[test]
fn restart_keeps_the_team_and_writes_no_second_genesis() {
    let e = Env::new();
    assert!(e.run(&["team"]).status.success());
    let id = e.team_id();
    assert_eq!(id.len(), 64);
    e.stop();
    assert!(e.run(&["team"]).status.success());
    assert_eq!(e.team_id(), id);
    // The genesis, not a second one.
    assert_eq!(e.entries().len(), 1);
}

#[test]
fn leave_locally_recreates_a_solo_network() {
    let e = Env::new();
    let link = printed_link(&e.run(&["invite"]));
    let id = e.team_id();
    let no = e.detached(&[bin_exe(), "leave"], "n\n");
    assert!(no.status.success());
    assert_eq!(e.team_id(), id);

    let o = e.detached(&[bin_exe(), "leave"], "y\n");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        out(&o),
        "Leave \"prasiddha\"? Your computer stops connecting. Messages already stored here stay. [y/N] \
         Left \"prasiddha\". This computer is on its own network again.\n"
    );
    assert_ne!(e.team_id(), id);
    assert_eq!(e.entries().len(), 1);
    let links: i64 = rusqlite::Connection::open(e.state.path().join("state.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM team_link", [], |r| r.get(0))
        .unwrap();
    assert_eq!(links, 0);
    let fresh = printed_link(&e.run(&["invite"]));
    assert!(fresh.starts_with(&line_start()) && fresh != link);
}

#[test]
fn remove_text() {
    // This computer founded "acme" and admitted aden.
    let e = Env::new();
    e.seed(false);
    let old = printed_link(&e.run(&["invite"]));
    let o = out(&e.run(&["remove", "aden"]));
    let line = o
        .strip_prefix(
            "Removed aden. New connections and new messages from it are blocked. The old invite stopped working; send this line instead: ",
        )
        .unwrap_or_else(|| panic!("{o}"))
        .trim_end();
    assert!(line.starts_with(&line_start()) && line != old, "{o}");
    assert_eq!(printed_link(&e.run(&["invite"])), line);
    assert!(!out(&e.run(&["team"])).contains("aden"));
}

#[test]
fn founder_whose_only_other_member_is_offline_can_leave() {
    let e = Env::new();
    assert!(e.run(&["team"]).status.success());
    e.stop();
    let me = Identity::load_or_create(e.state.path()).unwrap();
    let bridge = Identity::load_or_create(tempfile::tempdir().unwrap().path()).unwrap();
    let g = e.entries().remove(0);
    let a = Entry::signed(
        &me,
        vec![g.hash()],
        Kind::Admit,
        json!({"member": bridge.key, "name": "bridge", "computer": "cloud", "role": "member"}),
        2,
    );
    roster::accept(
        &Store::open(&e.state.path().join("state.db")).unwrap(),
        &a,
        10,
    )
    .unwrap();
    let o = e.detached(&[bin_exe(), "leave"], "y\n");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(e.entries().len(), 1);
}

#[test]
fn a_computer_outside_the_roster_is_told_so() {
    // A team aden founded that never admitted this computer: its key is not the record's, so
    // the daemon will not start (as after a replaced identity.key).
    let e = Env::new();
    let aden = Identity::load_or_create(tempfile::tempdir().unwrap().path()).unwrap();
    let g = net_ops::genesis(&aden, "aden", "mac", "acme", 1);
    let store = Store::open(&e.state.path().join("state.db")).unwrap();
    roster::accept(&store, &g, 10).unwrap();
    let o = e.run(&["remove", "aden"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(err(&o).trim(), named(lightbulb::daemon::KEY_MISMATCH));
}

#[test]
fn a_replaced_identity_key_refuses_to_start_until_leave() {
    let (a, b) = (Env::new(), Env::new());
    common::seed_pair(&a, &b);
    // A new identity.key under the kept state.db: the team record is for the old one.
    std::fs::remove_file(a.state.path().join("identity.key")).unwrap();
    let line = named("identity.key does not match this computer's team record. Run lightbulb leave, then join again with a new invite.\n");
    let run = |args: &[&str], stdin: &str| {
        let mut c = a.base_cmd(std::process::Command::new(bin_exe()));
        c.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = c.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let t = std::time::Instant::now();
        let o = child.wait_with_output().unwrap();
        (o, t.elapsed())
    };
    let (o, _) = run(&["daemon"], "");
    assert_eq!((o.status.code(), err(&o)), (Some(1), line.to_string()));
    // Any command says why at once, with no start to wait out.
    let (o, took) = run(&["team"], "");
    assert_eq!((o.status.code(), err(&o)), (Some(1), line.to_string()));
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    // A hook (which always exits 0) does not stall its agent either.
    let end = r#"{"session_id":"s1","hook_event_name":"SessionEnd","cwd":"/tmp"}"#;
    let (o, took) = run(&["hook", "claude", "session-end"], end);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        err(&o).contains("identity.key does not match"),
        "{}",
        err(&o)
    );
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    // `leave` works without the daemon; then this computer starts on its own network.
    let o = a.detached(&[bin_exe(), "leave"], "y\n");
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(out(&o).ends_with("Left \"acme\". This computer is on its own network again.\n"));
    a.daemon(false, "", &[]);
    let t = a.ask(json!({"id": 1, "op": "team.get"}));
    assert_eq!(t["members"].as_array().unwrap().len(), 1, "{t}");
}

#[test]
fn doctor_names_a_replaced_identity_key() {
    let (a, b) = (Env::new(), Env::new());
    common::seed_pair(&a, &b);
    std::fs::remove_file(a.state.path().join("identity.key")).unwrap();
    let line = named("identity.key does not match this computer's team record. Run lightbulb leave, then join again with a new invite.");
    let o = a.run(&["doctor"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert_eq!(out(&o).matches(line.as_str()).count(), 1, "{}", out(&o));
}

#[test]
fn a_removal_found_at_start_makes_a_solo_network_not_a_key_error() {
    // B's store holds A's removal of B but never made B's own genesis (a stop in between).
    let (a, b) = (Env::new(), Env::new());
    let [_, admit] = common::seed_pair(&a, &b);
    let gone = json!({"member": b.identity().key});
    let r = Entry::signed(&a.identity(), vec![admit.hash()], Kind::Remove, gone, 3);
    roster::accept(&b.store(), &r, 10).unwrap();
    b.daemon(false, "", &[]);
    let t = b.ask(json!({"id": 1, "op": "team.get"}));
    let ms = t["members"].as_array().unwrap();
    assert_eq!(
        (ms.len(), &ms[0]["key"]),
        (1, &json!(b.identity().key)),
        "{t}"
    );
}
