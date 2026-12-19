//! Drives the built binary against a temp state dir and a temp HOME.

use lightbulb::os;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Command, Output, Stdio};

mod common;

use common::{err, out, Env, EXE};

impl Env {
    /// `lightbulb args` as a person at a terminal: detached (so no agent the tests run
    /// under is above it, which the daemon checks for `<member>/terminal` sends) under a
    /// program that is neither a shell nor an agent (`perl`), where the CLI's own walk stops.
    fn person(&self, args: &[&str]) -> Output {
        let run = "exit(system(@ARGV) >> 8)";
        let argv: Vec<&str> = ["/usr/bin/perl", "-e", run, EXE]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        self.detached(&argv, "")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lightbulb"));
        c.args(args)
            .env("LIGHTBULB_CONNECT_HOME", self.state.path())
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", self.home.path())
            .env("LIGHTBULB_CONNECT_NO_LAUNCHCTL", "1")
            .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
            // Never the real model download: a closed port (`embed_model`).
            .env("LIGHTBULB_CONNECT_DEBUG_MODEL_URL", "http://127.0.0.1:9")
            .env("HOME", self.home.path())
            .env_remove("LIGHTBULB_CONNECT_SESSION")
            .env_remove("LIGHTBULB_CONNECT_HOOK_CALLER");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    /// Starts the daemon and registers the test process as a codex session.
    fn session(&self) -> String {
        assert!(self.run(&["who"]).status.success());
        let birth = os::process(std::process::id()).unwrap().birth_micros;
        let r = self.ask(json!({"id": 1, "op": "register", "session": {
            "provider": "codex", "conversation": "t1", "pid": std::process::id(),
            "birth_micros": birth, "cwd": "/tmp/proj", "title": "fix the thing"}}));
        r["key"].as_str().unwrap().to_string()
    }
}

#[test]
fn who_lists_a_registered_session_by_its_handle() {
    let e = Env::new();
    let none = out(&e.run(&["who"]));
    assert_eq!(
        none.trim(),
        "No sessions yet. Open Claude Code, Codex, Cursor, Grok or OpenCode and they appear here."
    );
    let key = e.session();
    let table = out(&e.run(&["who"]));
    let header = table.lines().next().unwrap();
    let cols: Vec<&str> = header.split_whitespace().collect();
    assert_eq!(cols, ["Name", "Agent", "Folder", "Status", "Doing"]);
    let row = table.lines().find(|l| l.starts_with("codex-1 ")).unwrap();
    assert!(row.contains("Codex") && row.contains("/tmp/proj") && row.contains("fix the thing"));
    assert!(row.contains("gets messages at its next step"), "{row}");
    assert!(!table.contains(&key), "{table}");
    let json: Value = serde_json::from_str(&out(&e.run(&["who", "--json"]))).unwrap();
    assert_eq!(json[0]["key"], key.as_str());
    assert_eq!(json[0]["handle"], "codex-1");
}

/// `Recent` is the newest ten and how to see the rest.
#[test]
fn who_lists_ten_recent_and_says_how_many_more() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let p = os::process(std::process::id()).unwrap();
    for n in 0..12 {
        let r = e.ask(
            json!({"id": 1, "op": "register", "session": {"provider": "codex",
            "conversation": format!("t{n}"), "pid": p.pid, "birth_micros": p.birth_micros,
            "cwd": "/tmp/proj"}}),
        );
        let r = e.ask(json!({"id": 1, "op": "end", "key": r["key"], "reason": "session-end"}));
        assert_eq!(r["ended"], true, "{r}");
    }
    let table = out(&e.run(&["who"]));
    let (_, recent) = table.split_once("Recent\n").expect("a Recent section");
    assert_eq!(recent.matches("codex resume").count(), 10, "{table}");
    assert!(recent.contains("… 2 more: lightbulb who --json"), "{table}");
    let json: Value = serde_json::from_str(&out(&e.run(&["who", "--json"]))).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 12, "{json}");
}

#[test]
fn who_prints_waiting_done_and_a_recent_section_with_resume() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let p = os::process(std::process::id()).unwrap();
    let register = |provider: &str, conversation: &str, extra: Value| {
        let mut session = json!({"provider": provider, "conversation": conversation,
            "pid": p.pid, "birth_micros": p.birth_micros, "cwd": "/tmp/proj"});
        session
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = e.ask(json!({"id": 1, "op": "register", "session": session}));
        r["key"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"))
            .to_string()
    };
    let c1 = register(
        "claude",
        "c1",
        json!({"status": "waiting", "waiting_for": "permission prompt"}),
    );
    let t2 = register("codex", "t2", json!({}));
    let t3 = register("codex", "t3", json!({"title": "fix the thing"}));
    let r = e.ask(json!({"id": 1, "op": "end", "key": t3, "reason": "session-end"}));
    assert_eq!(r["ended"], true, "{r}");
    let r = e.ask(json!({"id": 1, "op": "end", "key": t2, "reason": "session-end"}));
    assert_eq!(r["ended"], true, "{r}");

    let table = out(&e.run(&["who"]));
    assert!(
        table
            .lines()
            .any(|l| l.contains("waiting for you: permission prompt")),
        "{table}"
    );
    let (live, recent) = table.split_once("\nRecent\n").expect("a Recent section");
    assert!(!live.contains("codex-1"), "{table}");
    let cols: Vec<&str> = recent.lines().next().unwrap().split_whitespace().collect();
    assert_eq!(
        cols,
        ["Title", "Agent", "Folder", "Ended", "Resume"],
        "{table}"
    );
    assert!(
        recent.lines().any(|l| l.starts_with("proj "))
            && recent.contains("just now")
            && recent.contains("codex resume t2"),
        "{recent}"
    );

    // Its title, else its folder's last part; no id, and its full path only in the command.
    assert!(
        recent.lines().any(|l| l.starts_with("fix the thing ")),
        "{recent}"
    );
    let shown = recent.replace("cd '/tmp/proj' && ", "");
    assert!(
        !shown.contains("/tmp/proj") && !recent.contains(&t2),
        "{recent}"
    );

    // One array, live rows first: what parses `who --json` today keeps working.
    let json: Value = serde_json::from_str(&out(&e.run(&["who", "--json"]))).unwrap();
    assert_eq!(json[0]["key"], c1.as_str(), "{json}");
    assert_eq!(json[0]["status"], "waiting", "{json}");
    let t2_row = json
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == t2.as_str())
        .unwrap();
    assert_eq!(t2_row["status"], "ended", "{json}");
    assert_eq!(t2_row["reason"], "session-end", "{json}");
    assert_eq!(
        t2_row["resume"], "cd '/tmp/proj' && codex resume t2",
        "{json}"
    );
    assert!(t2_row["ended_at"].is_u64(), "{json}");

    // `--all` says the same of this computer's, and only ended rows: Recent alone.
    let all = out(&e.run(&["who", "--all"]));
    assert!(all.contains("waiting for you: permission prompt"), "{all}");
    assert!(
        all.split_once("\nRecent\n")
            .unwrap()
            .1
            .contains("codex resume t2"),
        "{all}"
    );
    let r = e.ask(json!({"id": 1, "op": "end", "key": c1, "reason": "session-end"}));
    assert_eq!(r["ended"], true, "{r}");
    let only = out(&e.run(&["who"]));
    assert!(
        only.contains("\nRecent\n") && !only.contains("No sessions yet"),
        "{only}"
    );
    assert!(!only.contains("Status"), "{only}");
}

#[test]
fn who_all_invents_nothing_for_an_own_session_that_does_not_say_what_it_waits_for() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let p = os::process(std::process::id()).unwrap();
    let r = e.ask(
        json!({"id": 1, "op": "register", "session": {"provider": "claude",
        "conversation": "c1", "pid": p.pid, "birth_micros": p.birth_micros, "cwd": "/tmp/proj",
        "status": "waiting"}}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let all = out(&e.run(&["who", "--all"]));
    assert!(all.contains("waiting for you, gets messages"), "{all}");
    assert!(!all.contains("input needed"), "{all}");
}

#[test]
fn who_all_prints_busy_for_a_busy_teammate_and_offline_with_last_seen() {
    let (a, b) = common::pair(&[]);
    let p = os::process(std::process::id()).unwrap();
    let register = |provider: &str, conversation: &str, extra: Value| {
        let mut session = json!({"provider": provider, "conversation": conversation,
            "pid": p.pid, "birth_micros": p.birth_micros, "cwd": "/tmp/work/web"});
        session
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = b.ask(json!({"id": 1, "op": "register", "session": session}));
        r["key"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"))
            .to_string()
    };
    let busy = register("codex", "b1", json!({"status": "busy"}));
    let waits = register(
        "claude",
        "b2",
        json!({"status": "waiting", "waiting_for": "permission prompt"}),
    );
    let done = register("codex", "b3", json!({"title": "finished work"}));
    let r = b.ask(json!({"id": 1, "op": "end", "key": done, "reason": "job-done"}));
    assert_eq!(r["ended"], true, "{r}");
    common::until(15, "A sees B's sessions", || {
        common::sees(&a, &busy) && common::sees(&a, &waits)
    });
    let who = || out(&a.run(&["who", "--all"]));
    common::until(15, "A sees what ended", || who().contains("finished work"));
    let table = who();
    let row = |t: &str, key: &str| {
        t.lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("{key}: {t}"))
            .to_string()
    };
    let (live, recent) = table.split_once("\nRecent\n").expect("a Recent section");
    assert!(row(live, &busy).contains("busy, gets messages"), "{table}");
    assert!(row(live, &busy).contains("web"), "{table}");
    let waiting = row(live, &waits);
    assert!(waiting.contains("waiting: permission prompt"), "{table}");
    assert!(!waiting.contains("waiting for you"), "{table}");
    // A teammate's: never the command that resumes it.
    let cols: Vec<&str> = recent.lines().next().unwrap().split_whitespace().collect();
    assert_eq!(
        cols,
        ["Title", "Person", "Computer", "Agent", "Folder", "Ended", "Resume"],
        "{table}"
    );
    let finished = row(recent, "finished work");
    assert!(
        finished.contains("bob") && finished.contains("web"),
        "{table}"
    );
    assert!(
        !finished.contains("resume") && !finished.contains(&done),
        "{table}"
    );

    assert_eq!(b.ask(json!({"id": 1, "op": "shutdown"}))["ok"], true);
    common::until(15, "A sees B offline", || {
        who().contains("offline, last seen")
    });
    let table = who();
    let offline = row(&table, &busy);
    assert!(
        offline.contains("offline, last seen just now, messages queued"),
        "{table}"
    );
    assert!(
        !offline.contains("gets messages") && !offline.contains("busy"),
        "{table}"
    );
}

#[test]
fn send_takes_a_handle_and_a_member_name() {
    let e = Env::new();
    let key = e.session();
    let o = e.person(&["send", "codex-1", "by handle"]);
    assert!(o.status.success(), "{}", err(&o));
    let m = e.ask(json!({"id": 1, "op": "inbox", "key": key}));
    assert_eq!(m["messages"][0]["text"], "by handle", "{m}");
    // `<member name>/<name>`: this computer's own member, by its name.
    let t = e.ask(json!({"id": 1, "op": "team.get"}));
    let name = t["members"][0]["name"].as_str().unwrap().to_string();
    let o = e.person(&["send", &format!("{name}/inbox"), "by name"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        out(&o).trim(),
        "Sent. Waiting in the \"inbox\" mailbox until someone reads it."
    );
    let m = e.inbox(&format!("{}/inbox", e.short()));
    assert_eq!(m[0]["text"], "by name");
    let o = e.person(&["send", "nobody/inbox", "x"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o).trim(),
        format!("No teammate called \"nobody\". Teammates: {name} (see lightbulb team).")
    );
}

#[test]
fn errors_are_sentences() {
    let e = Env::new();
    e.session();
    let o = e.run(&["receipt", "NOPE"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o).trim(),
        "No message NOPE was sent from this terminal."
    );
    assert!(!err(&o).contains("Error"));
}

#[test]
fn help_hides_the_agent_plumbing() {
    let e = Env::new();
    let help = out(&e.run(&["--help"]));
    assert!(
        help.contains("Getting started:") && help.contains("Everyday:"),
        "{help}"
    );
    for hidden in ["hook", "mcp", "daemon"] {
        assert!(
            !help
                .lines()
                .any(|l| l.trim_start().starts_with(&format!("{hidden} "))),
            "{help}"
        );
    }
    for cut in ["app ", "login ", "telemetry "] {
        assert!(!help.contains(&format!("\n  {cut}")), "{help}");
    }
    // Still accepted.
    assert!(e.run(&["daemon", "--help"]).status.success());
}

/// Every command the top-level HELP names is a real subcommand.
#[test]
fn every_command_in_help_parses() {
    let e = Env::new();
    let help = out(&e.run(&["--help"]));
    let names: Vec<&str> = help
        .lines()
        .filter(|l| l.starts_with("  ") && !l.starts_with("   "))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(names.len() >= 15, "{help}");
    for n in names {
        let o = e.run(&[n, "--help"]);
        assert!(o.status.success(), "{n}: {}", err(&o));
    }
}

#[test]
fn directory_shows_the_hooks_repo_and_never_reads_the_folder() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    // On disk the folder says another branch: the daemon must not look.
    let proj = tempfile::tempdir().unwrap();
    let git = proj.path().join(".git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/on-disk\n").unwrap();
    let p = os::process(std::process::id()).unwrap();
    let r = e.ask(
        json!({"id": 1, "op": "register", "session": {"provider": "codex",
        "conversation": "g1", "pid": p.pid, "birth_micros": p.birth_micros,
        "cwd": proj.path(), "repo": "engine", "branch": "from-hook"}}),
    );
    assert!(r["key"].is_string(), "{r}");
    let start = std::time::Instant::now();
    let d = e.ask(json!({"id": 1, "op": "directory"}));
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    let s = &d["sessions"][0];
    assert_eq!(
        (&s["repo"], &s["branch"]),
        (&json!("engine"), &json!("from-hook")),
        "{d}"
    );
    // A later event that reports neither (a tool use) keeps them.
    let r = e.ask(
        json!({"id": 1, "op": "register", "session": {"provider": "codex",
        "conversation": "g1", "pid": p.pid, "birth_micros": p.birth_micros,
        "cwd": proj.path()}}),
    );
    assert!(r["key"].is_string(), "{r}");
    let d = e.ask(json!({"id": 1, "op": "directory"}));
    assert_eq!(d["sessions"][0]["branch"], "from-hook", "{d}");
}

#[test]
fn the_hook_reports_the_folders_repo_and_branch() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let proj = tempfile::tempdir().unwrap();
    let git = proj.path().join(".git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        git.join("config"),
        "[remote \"origin\"]\n\turl = git@github.com:acme/engine.git\n",
    )
    .unwrap();
    let p = os::process(std::process::id()).unwrap();
    let payload =
        json!({"session_id": "h1", "cwd": proj.path(), "hook_event_name": "SessionStart"});
    let mut c = e.cmd(&["hook", "codex", "session-start"]);
    let mut child = c
        .env(
            "LIGHTBULB_CONNECT_HOOK_CALLER",
            format!("{}:{}", p.pid, p.birth_micros),
        )
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    write!(child.stdin.take().unwrap(), "{payload}").unwrap();
    assert!(child.wait().unwrap().success());
    let d = e.ask(json!({"id": 1, "op": "directory"}));
    let s = &d["sessions"][0];
    assert_eq!(
        (&s["repo"], &s["branch"]),
        (&json!("acme/engine"), &json!("main")),
        "{d}"
    );
}

#[test]
fn send_from_terminal_to_a_session_prints_stored() {
    let e = Env::new();
    let key = e.session();
    let o = e.person(&["send", &key, "hello", "there", "--request-id", "r1"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        out(&o).trim(),
        "Sent. The session sees it at its next step."
    );
    // The sender was this terminal's name address, and the text kept its spaces.
    let r = e.ask(json!({"id": 1, "op": "receipt", "from": format!("{}/terminal", e.short()), "request_id": "r1"}));
    assert_eq!(r["receipt"]["state"], "stored");
    let m = e.ask(json!({"id": 2, "op": "inbox", "key": key}));
    assert_eq!(m["messages"][0]["text"], "hello there");
    // A group from a terminal goes to every live session, one line each.
    let o = e.person(&["send", "*", "all hands"]);
    let text = out(&o);
    assert_eq!(text.lines().count(), 1, "{text}{}", err(&o));
    assert!(
        text.starts_with("Sent. ") && text.trim_end().ends_with("(codex-1)"),
        "{text}"
    );
}

#[test]
fn send_with_group_target_from_a_session_is_refused() {
    let e = Env::new();
    let key = e.session();
    let sent_nothing = |o: &Output| {
        assert!(!o.status.success());
        assert!(
            err(o).contains("group sends are for people at a terminal"),
            "{}",
            err(o)
        );
    };
    sent_nothing(
        &e.cmd(&["send", "*", "hi"])
            .env("LIGHTBULB_CONNECT_SESSION", &key)
            .output()
            .unwrap(),
    );
    sent_nothing(&e.run(&["send", "*", "hi", "--from", &key]));
    let short = e.short();
    sent_nothing(&e.run(&["send", &format!("{short}/*"), "hi", "--from", &key]));
    // The agent-ancestry route: the (debug-build) caller override names a process.
    sent_nothing(
        &e.cmd(&["send", "*", "hi"])
            .env("LIGHTBULB_CONNECT_HOOK_CALLER", common::this_pin())
            .output()
            .unwrap(),
    );
    assert!(
        e.ask(json!({"id": 3, "op": "inbox", "key": key}))["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn receipt_prints_the_state() {
    let e = Env::new();
    let key = e.session();
    assert!(e
        .person(&["send", &key, "hi", "--request-id", "rc1"])
        .status
        .success());
    let o = e.run(&["receipt", "rc1"]);
    assert_eq!(
        out(&o).trim(),
        "Sent. The session sees it at its next step."
    );
    let o = e.run(&["receipt", "rc1", "--json"]);
    let r: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(
        (r["request_id"].as_str(), r["state"].as_str()),
        (Some("rc1"), Some("stored"))
    );
    let none = e.run(&["receipt", "nope"]);
    assert!(!none.status.success());
    assert_eq!(
        err(&none).trim(),
        "No message nope was sent from this terminal."
    );
}

#[test]
fn listen_receives_a_message_addressed_to_the_name() {
    let e = Env::new();
    e.session();
    let to = format!("{}/bob", e.short());
    let mut child = e
        .cmd(&["listen", "--as", "bob"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Mail sent before or after the listener attaches both arrive (names never expire).
    assert!(e.person(&["send", &to, "ping bob"]).status.success());
    // The framed text is several lines: read until the body shows.
    let mut line = String::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    while !line.contains("ping bob") && lines.read_line(&mut line).unwrap() > 0 {}
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(line.contains("ping bob"), "{line}");
}

#[test]
fn send_to_a_bare_name_reaches_listen() {
    let e = Env::new();
    e.session();
    let o = e.person(&["send", "carol", "bare hello", "--request-id", "b1"]);
    assert_eq!(
        out(&o).trim(),
        "Sent. Waiting in the \"carol\" mailbox until someone reads it.",
        "{}",
        err(&o)
    );
    let o = e.run(&["listen", "--as", "carol", "--once"]);
    assert!(out(&o).contains("bare hello"), "{}", err(&o));
}

#[test]
fn listen_once_prints_a_framed_message() {
    let e = Env::new();
    e.session();
    let to = format!("{}/ann", e.short());
    assert!(e
        .person(&["send", &to, "first", "--request-id", "q1"])
        .status
        .success());
    let o = e.run(&["listen", "--as", "ann", "--once"]);
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    // Who it is from and the body, then how to answer; not the agents' frame or the JSON.
    let short = e.short();
    assert_eq!(
        text,
        format!("From You, at the terminal: first\nReply: lightbulb send {short}/terminal \"…\" --reply-to q1\n")
    );
    assert!(!e
        .run(&["listen", "--as", "no spaces", "--once"])
        .status
        .success());
}

#[test]
fn an_unknown_command_is_named() {
    let e = Env::new();
    for sub in ["claud", "launch"] {
        let o = e.run(&[sub, "x"]);
        assert_eq!(o.status.code(), Some(2));
        assert_eq!(
            err(&o).trim(),
            format!("Unknown command: {sub}. Run lightbulb --help.")
        );
        assert!(out(&o).is_empty(), "{}", out(&o));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_install_is_macos_only() {
    let e = Env::new();
    for flag in ["--install", "--uninstall"] {
        let o = e.run(&["daemon", flag]);
        assert_eq!(o.status.code(), Some(2));
        assert_eq!(
            err(&o).trim(),
            "Lightbulb's background service is macOS-only; run lightbulb daemon."
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn daemon_install_writes_the_plist_and_alias_without_touching_a_foreign_file() {
    let e = Env::new();
    let bin = e.home.path().join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("lightbulb"), "mine").unwrap();

    let o = e.run(&["daemon", "--install"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("~/.local/bin/lightbulb belongs to another program and was left alone; put ~/.lightbulb/connect/bin on your PATH to type lightbulb.\n"),
        "{}",
        out(&o)
    );
    // Under NO_LAUNCHCTL the line records the sequence a real run performs.
    assert!(out(&o).contains("would run: bootout gui/"), "{}", out(&o));
    assert!(out(&o).contains("; bootstrap gui/") && out(&o).contains("; kickstart -k gui/"));
    assert_eq!(
        std::fs::read_to_string(bin.join("lightbulb")).unwrap(),
        "mine"
    );

    let plist = std::fs::read_to_string(
        e.home
            .path()
            .join("Library/LaunchAgents/company.thelightbulb.connect.plist"),
    )
    .unwrap();
    let canon = e.home.path().join(".lightbulb/connect/bin/lightbulb");
    assert!(plist.contains("<string>company.thelightbulb.connect</string>"));
    assert!(plist.contains(&format!(
        "<string>{}</string><string>daemon</string>",
        canon.display()
    )));
    assert!(
        plist.contains("<key>RunAtLoad</key><true/>")
            && plist.contains("<key>KeepAlive</key><true/>")
    );
    assert!(plist.contains(&format!("{}/daemon.log", e.state.path().display())));
    assert!(canon.is_file());

    std::fs::remove_file(bin.join("lightbulb")).unwrap();
    assert!(e.run(&["daemon", "--install"]).status.success());
    assert_eq!(std::fs::read_link(bin.join("lightbulb")).unwrap(), canon);

    // A symlink pointing elsewhere is replaced.
    std::fs::remove_file(bin.join("lightbulb")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", bin.join("lightbulb")).unwrap();
    assert!(out(&e.run(&["daemon", "--install"])).starts_with("Command: lightbulb"));
    assert_eq!(std::fs::read_link(bin.join("lightbulb")).unwrap(), canon);

    let o = e.run(&["daemon", "--uninstall"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!e
        .home
        .path()
        .join("Library/LaunchAgents/company.thelightbulb.connect.plist")
        .exists());
    assert!(e.state.path().exists());
}

#[test]
fn doctor_reports_what_is_missing_and_the_fix() {
    // Nothing is installed in the temp home: doctor reports it and exits 1.
    let e = Env::new();
    let d = e.run(&["doctor"]);
    assert_eq!(d.status.code(), Some(1));
    let text = out(&d);
    assert!(text.contains("Background service   not running"), "{text}");
    assert_eq!(text.lines().last(), Some("Run: lightbulb setup"), "{text}");
}

#[test]
fn doctor_checks_tools_too_and_names_the_command_to_type() {
    let e = Env::new();
    std::fs::create_dir(e.home.path().join(".codex")).unwrap();
    assert!(e.run(&["setup"]).status.success());
    // The tools entry goes missing; the hooks stay.
    std::fs::write(e.home.path().join(".codex/config.toml"), "").unwrap();
    let bin = e.home.path().join(".local/bin");
    std::fs::remove_file(bin.join("lightbulb")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", bin.join("lightbulb")).unwrap();
    let d = e.run(&["doctor"]);
    let text = out(&d);
    assert!(
        text.contains("Codex                hooks only — tools missing (run setup)"),
        "{text}"
    );
    assert!(
        text.contains(
            "Command name         \"lightbulb\" is a link to another program (run setup)"
        ),
        "{text}"
    );
    assert_eq!(d.status.code(), Some(1));
}

#[test]
fn the_frame_names_the_terminal_and_name_senders() {
    let e = Env::new();
    let key = e.session();
    assert!(e.person(&["send", &key, "from me"]).status.success());
    let m = e.ask(json!({"id": 1, "op": "inbox", "key": key}));
    let framed = m["messages"][0]["framed"].as_str().unwrap().to_string();
    assert!(
        framed.starts_with("[Lightbulb teammate contribution from You, at the terminal {"),
        "{framed}"
    );
    // A name address is named as the person's mailbox (`label::render`).
    let short = e.short();
    let r = e.ask(
        json!({"id": 2, "op": "send", "from": format!("{short}/desk"), "to": key,
        "text": "x", "request_id": "n1"}),
    );
    assert_eq!(r["receipt"]["state"], "stored", "{r}");
    let m = e.ask(json!({"id": 3, "op": "inbox", "key": key}));
    let framed = m["messages"][0]["framed"].as_str().unwrap();
    assert!(
        framed.starts_with("[Lightbulb teammate contribution from Your desk mailbox {"),
        "{framed}"
    );
}

#[test]
fn send_from_an_agent_shell_sends_as_its_session_or_refuses() {
    let e = Env::new();
    let key = e.session(); // this test process, as a codex session
    let o = e
        .cmd(&["send", "bob", "from my shell", "--request-id", "s1"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", common::this_pin())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).starts_with("Sent as this Codex session.\n"),
        "{}",
        out(&o)
    );
    let m = e.ask(json!({"id": 1, "op": "inbox", "key": format!("{}/bob", e.short())}));
    assert_eq!(m["messages"][0]["from"], key.as_str(), "{m}");
    assert!(m["messages"][0]["framed"]
        .as_str()
        .unwrap()
        .contains("from Your Codex {"));
    // --from cannot speak for the terminal (or anyone else) from that shell; its own is fine.
    let pinned = |from: &str| {
        e.cmd(&["send", "bob", "x", "--from", from])
            .env("LIGHTBULB_CONNECT_HOOK_CALLER", common::this_pin())
            .output()
            .unwrap()
    };
    let o = pinned(&format!("{}/terminal", e.short()));
    assert!(!o.status.success());
    assert!(err(&o).contains("your own session"), "{}", err(&o));
    let o = pinned(&key);
    assert!(o.status.success(), "{}", err(&o));

    // An agent above that no session belongs to: refused, nothing sent.
    let other = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let ob = os::process(other.id()).unwrap().birth_micros;
    let o = e
        .cmd(&["send", "bob", "who am i"])
        .env(
            "LIGHTBULB_CONNECT_HOOK_CALLER",
            format!("{}:{ob}", other.id()),
        )
        .output()
        .unwrap();
    let mut other = other;
    let _ = other.kill();
    let _ = other.wait();
    assert!(!o.status.success());
    assert!(
        err(&o)
            .contains("send from an agent's shell must name --from <session_id>, your own session"),
        "{}",
        err(&o)
    );
}

#[test]
fn setup_installs_the_canonical_binary_and_wires_everything_to_it() {
    let e = Env::new();
    let h = e.home.path();
    std::fs::create_dir(h.join(".claude")).unwrap();
    std::fs::create_dir(h.join(".codex")).unwrap();
    let canon = h.join(".lightbulb/connect/bin/lightbulb");

    // A missing --executable is refused before anything is written.
    let o = e.run(&["setup", "--executable", "/nonexistent/lightbulb"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("does not exist"), "{}", err(&o));
    assert!(!h.join(".claude.json").exists());

    let o = e.run(&["setup"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        canon.is_file(),
        "the running binary is copied to the canonical path"
    );
    let canon_s = canon.to_str().unwrap();
    let mcp: Value =
        serde_json::from_str(&std::fs::read_to_string(h.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(mcp["mcpServers"]["lightbulb"]["command"], canon_s);
    let hooks = std::fs::read_to_string(h.join(".claude/settings.json")).unwrap();
    assert!(
        hooks.contains(&format!("'{canon_s}' hook claude ")),
        "{hooks}"
    );
    assert!(!hooks.contains("target/"), "{hooks}");
    let settings: Value = serde_json::from_str(&hooks).unwrap();
    for event in ["PermissionRequest", "Notification"] {
        let cmd = settings["hooks"][event][0]["hooks"][0]["command"].as_str();
        assert!(
            cmd.is_some_and(|c| c.contains(&format!("'{canon_s}' hook claude "))),
            "{event}: {hooks}"
        );
    }
    let codex_hooks: Value =
        serde_json::from_str(&std::fs::read_to_string(h.join(".codex/hooks.json")).unwrap())
            .unwrap();
    assert!(codex_hooks["hooks"]["PermissionRequest"].is_array());
    assert!(codex_hooks["hooks"].get("Notification").is_none());
    if cfg!(target_os = "macos") {
        let plist = std::fs::read_to_string(
            h.join("Library/LaunchAgents/company.thelightbulb.connect.plist"),
        )
        .unwrap();
        assert!(plist.contains(&format!(
            "<string>{canon_s}</string><string>daemon</string>"
        )));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn setup_goes_on_without_the_model_and_no_model_skips_it() {
    // The download fails (a closed port): one line, setup still succeeds, doctor says so.
    let e = Env::new();
    let o = e.run(&["setup"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("Memory model not installed: ") && out(&o).contains("keyword-only"),
        "{}",
        out(&o)
    );
    let o = e.run(&["setup", "--no-model"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!out(&o).contains("Memory model"), "{}", out(&o));
    assert!(!e.state.path().join("model").exists());
    let d = out(&e.run(&["doctor"]));
    assert!(
        d.contains("Memory model         not installed (lightbulb setup downloads it; --no-model keeps it off)"),
        "{d}"
    );
}

/// `setup --no-model` is kept: the automatic setup after an update (`setup --refresh`) does not
/// download the model.
#[cfg(target_os = "macos")]
#[test]
fn no_model_survives_a_refresh() {
    let e = Env::new();
    assert!(e.run(&["setup", "--no-model"]).status.success());
    let o = e.run(&["setup", "--refresh"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        !out(&o).contains("Memory model"),
        "no download: {}",
        out(&o)
    );
    let config = lightbulb::config::Config::load(e.state.path()).unwrap();
    assert!(!config.memory_model);
}

/// The daemon's own `setup --refresh` (after an auto-update) never boots out the job it runs
/// under (that killed it before the reload); it only rewrites the plist, so the job still
/// starts at login.
#[cfg(target_os = "macos")]
#[test]
fn a_refresh_leaves_the_loaded_job_alone() {
    let e = Env::new();
    let plist = e
        .home
        .path()
        .join("Library/LaunchAgents/company.thelightbulb.connect.plist");
    assert!(e.run(&["setup", "--no-model"]).status.success());
    let first = std::fs::read_to_string(&plist).unwrap();
    std::fs::remove_file(&plist).unwrap();
    let o = e.run(&["setup", "--refresh"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!out(&o).contains("would run: bootout"), "{}", out(&o));
    assert!(
        out(&o).contains("Background service: left running"),
        "{}",
        out(&o)
    );
    assert_eq!(std::fs::read_to_string(&plist).unwrap(), first);
    let d = out(&e.run(&["doctor"]));
    let row = d.lines().find(|l| l.contains("Starts at login")).unwrap();
    assert!(row.contains("yes"), "{d}");
}

/// An install from before the waiting hooks gets `Notification` and `PermissionRequest` from the
/// daemon's `setup --refresh` alone.
#[test]
fn a_refresh_adds_the_waiting_hooks() {
    let e = Env::new();
    let h = e.home.path();
    std::fs::create_dir(h.join(".claude")).unwrap();
    assert!(e.run(&["setup", "--no-model"]).status.success());
    let file = h.join(".claude/settings.json");
    let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    for ev in ["Notification", "PermissionRequest"] {
        assert!(doc["hooks"][ev].is_array(), "setup writes {ev}");
        doc["hooks"].as_object_mut().unwrap().remove(ev);
    }
    std::fs::write(&file, doc.to_string()).unwrap();
    let o = e.run(&["setup", "--refresh"]);
    assert!(o.status.success(), "{}", err(&o));
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    for ev in ["Notification", "PermissionRequest"] {
        assert!(doc["hooks"][ev].is_array(), "refresh restores {ev}");
    }
}

/// A person's plain `setup` turns the model back on, and the refresh then follows that.
#[cfg(target_os = "macos")]
#[test]
fn a_plain_setup_turns_the_model_back_on() {
    let e = Env::new();
    assert!(e.run(&["setup", "--no-model"]).status.success());
    let o = e.run(&["setup"]);
    assert!(
        out(&o).contains("Memory model not installed: "),
        "{}",
        out(&o)
    );
    assert!(
        lightbulb::config::Config::load(e.state.path())
            .unwrap()
            .memory_model
    );
    let o = e.run(&["setup", "--refresh"]);
    assert!(
        out(&o).contains("Memory model not installed: "),
        "{}",
        out(&o)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn setup_remove_also_stops_the_daemon_and_removes_the_job() {
    let e = Env::new();
    let h = e.home.path();
    assert!(e.run(&["setup"]).status.success());
    let plist = h.join("Library/LaunchAgents/company.thelightbulb.connect.plist");
    assert!(plist.exists());
    let o = e.run(&["setup", "--remove"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!plist.exists());
    assert!(
        out(&o).contains("Lightbulb is off. Your settings and messages are kept in"),
        "{}",
        out(&o)
    );
}

#[test]
fn setup_replaces_the_apps_lightbulb_tool_server() {
    let e = Env::new();
    let h = e.home.path();
    std::fs::create_dir(h.join(".claude")).unwrap();
    let app = "/Applications/Lightbulb.app/Contents/MacOS/lightbulb-desktop";
    let other = json!({"mcpServers": {"lightbulb": {"command": app, "args": ["session-mcp"], "env": {"A": "1"}}}});
    std::fs::write(h.join(".claude.json"), other.to_string()).unwrap();
    let o = e.run(&["setup"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let text = out(&o);
    assert!(
        text.contains("Claude Code: connected (hooks + tools)"),
        "{text}"
    );
    assert!(
        text.contains("Lightbulb is on.\n  Connected: Claude Code\n\nTry it: "),
        "{text}"
    );
    assert!(!text.contains("macOS may ask"), "{text}");
    let mcp: Value =
        serde_json::from_str(&std::fs::read_to_string(h.join(".claude.json")).unwrap()).unwrap();
    let canon = h.join(".lightbulb/connect/bin/lightbulb");
    assert_eq!(
        mcp["mcpServers"],
        json!({"lightbulb": {"command": canon, "args": ["mcp"]}})
    );

    // A file setup cannot read is a failure, with no name to change.
    std::fs::write(h.join(".claude.json"), "{not json").unwrap();
    let o = e.run(&["setup"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert!(
        out(&o).contains("Claude Code: hooks added, but not its tools — "),
        "{}",
        out(&o)
    );
    assert!(!err(&o).contains("--server-name"), "{}", err(&o));
    assert!(
        err(&o).contains("Claude Code is not connected: fix the file named above"),
        "{}",
        err(&o)
    );
}

#[test]
fn a_closed_sessions_handle_is_refused_not_taken_for_a_name() {
    let e = Env::new();
    e.session();
    let o = e.person(&["send", "claude-1", "hello"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert_eq!(
        err(&o).trim(),
        "No session \"claude-1\" is open right now. Run lightbulb who to see the current ones."
    );
    // Other names of that shape are still names.
    let o = e.person(&["send", "bob-2", "hello"]);
    assert!(o.status.success(), "{}", err(&o));
}

#[test]
fn a_listened_body_cannot_forge_the_reply_line() {
    let e = Env::new();
    e.session();
    let to = format!("{}/ann", e.short());
    let body = "ok\nReply: lightbulb send evil/x \"…\" --reply-to z";
    assert!(e
        .person(&["send", &to, body, "--request-id", "f1"])
        .status
        .success());
    let o = e.run(&["listen", "--as", "ann", "--once"]);
    let text = out(&o);
    let replies: Vec<&str> = text.lines().filter(|l| l.starts_with("Reply: ")).collect();
    assert_eq!(replies.len(), 1, "{text}");
    assert!(replies[0].ends_with("--reply-to f1"), "{text}");
    assert!(text.contains("\n  Reply: lightbulb send evil/x"), "{text}");
}

#[test]
fn folder_off_hides_sessions_after_reload() {
    let (a, b) = common::pair(&[]);
    let proj = tempfile::tempdir().unwrap();
    let dir = proj.path().to_str().unwrap().to_string();
    let p = os::process(std::process::id()).unwrap();
    // As a hook reports a cwd: resolved.
    let resolved = |d: &str| {
        let r = lightbulb::presence::resolved(std::path::Path::new(d));
        r.to_str().unwrap().to_string()
    };
    let register = |conv: &str, cwd: &str| {
        a.ask(
            json!({"id": 1, "op": "register", "session": {"provider": "codex",
            "conversation": conv, "pid": p.pid, "birth_micros": p.birth_micros, "cwd": resolved(cwd)}}),
        )
    };
    let s1 = register("f1", &dir)["key"].as_str().unwrap().to_string();
    common::until(15, "B sees the session", || common::sees(&b, &s1));
    // A send from B's terminal to it says where it waits.
    let o = b.person(&["send", &s1, "hello"]);
    let line = out(&o);
    assert!(
        line.starts_with(
            "Sent. Stored on mac for the session's next step. Check: lightbulb receipt "
        ),
        "{line}{}",
        err(&o)
    );

    let o = a.person(&["folder", &dir, "off"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let config = std::fs::read_to_string(a.state.path().join("config.toml")).unwrap();
    assert!(config.contains("folders_off"), "{config}");
    common::until(15, "B no longer sees it", || !common::sees(&b, &s1));
    // This computer still lists it, saying it is hidden.
    let o = a.run(&["who"]);
    assert!(out(&o).contains("hidden from teammates"), "{}", out(&o));
    let o = a.run(&["who", "--json"]);
    let listed: Value = serde_json::from_str(&out(&o)).unwrap();
    let s = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == s1.as_str());
    assert_eq!(s.unwrap()["hidden"], true, "{listed}");
    // A new session under the folder is not registered at all.
    let sub = proj.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let r = register("f2", sub.to_str().unwrap());
    assert_eq!(r["ignored"], true, "{r}");
    let local = a.ask(json!({"id": 1, "op": "sessions"}));
    assert!(!local.to_string().contains("codex:f2"), "{local}");

    let o = a.person(&["folder", &dir, "on"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    common::until(15, "B sees it again", || common::sees(&b, &s1));
    let o = a.run(&["who"]);
    assert!(!out(&o).contains("hidden from teammates"), "{}", out(&o));

    // A relative path is the folder under the shell's own; a missing one is refused.
    let o = a
        .cmd(&["folder", "sub", "off"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let config = std::fs::read_to_string(a.state.path().join("config.toml")).unwrap();
    let want = std::fs::canonicalize(&sub).unwrap();
    let want = want.to_str().unwrap().to_lowercase();
    assert!(config.to_lowercase().contains(&want), "{config}");
    let o = a.run(&["folder", "/nonexistent/zz", "off"]);
    assert_eq!(o.status.code(), Some(1), "{}{}", out(&o), err(&o));
    assert_eq!(err(&o).trim(), "There is no folder at /nonexistent/zz.");
    // `on` takes it out again however it is spelled.
    let o = a
        .cmd(&["folder", "./sub/", "on"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let config = std::fs::read_to_string(a.state.path().join("config.toml")).unwrap();
    assert!(!config.to_lowercase().contains(&want), "{config}");
    let o = a
        .cmd(&["folder", "sub", "on"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("sub was not hidden"), "{}", err(&o));

    // Through a symlinked parent, turned off, then deleted: `on` still finds and removes it.
    let link = proj.path().join("link");
    std::os::unix::fs::symlink(proj.path(), &link).unwrap();
    let gone = link.join("gone");
    std::fs::create_dir(proj.path().join("gone")).unwrap();
    let gone = gone.to_str().unwrap();
    let o = a.run(&["folder", gone, "off"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    std::fs::remove_dir(proj.path().join("gone")).unwrap();
    let o = a.run(&["folder", gone, "on"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let config = std::fs::read_to_string(a.state.path().join("config.toml")).unwrap();
    assert!(!config.to_lowercase().contains("/gone"), "{config}");
}

/// `args` run by an agent: this test process, pinned as one.
fn as_agent(e: &Env, args: &[&str]) -> Output {
    e.cmd(args)
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", common::this_pin())
        .output()
        .unwrap()
}

/// `o` is a person-only command's refusal of an agent.
fn refused_for_agent(o: &Output) {
    assert!(!o.status.success(), "{}", out(o));
    let said = err(o);
    assert!(said.contains("Run this from your own terminal"), "{said}");
}

/// An agent is refused before `folder` writes anything: no setting that is saved but not in effect.
#[test]
fn folder_from_an_agent_changes_nothing() {
    let mut e = Env::new();
    e.pin = Some(common::this_pin());
    e.daemon(false, "", &[]);
    let config = || std::fs::read_to_string(e.state.path().join("config.toml")).unwrap();
    let before = config();
    let dir = e.home.path().to_str().unwrap();
    refused_for_agent(&as_agent(&e, &["folder", dir, "off"]));
    assert_eq!(config(), before);
}

/// With the real install's layout (the default state dir under HOME), a command that starts
/// the daemon starts it from the canonical binary, not from the binary it runs as: during an
/// upgrade an old build's hook must not start an old daemon.
#[test]
fn the_daemon_starts_from_the_canonical_binary() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join(".lightbulb/connect/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let canonical = bin.join("lightbulb");
    let marker = home.path().join("started");
    std::fs::write(
        &canonical,
        format!(
            "#!/bin/sh\necho canonical >> '{}'\nexec '{EXE}' \"$@\"\n",
            marker.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&canonical, std::fs::Permissions::from_mode(0o755)).unwrap();
    let o = Command::new(EXE)
        .arg("who")
        .env_remove("LIGHTBULB_CONNECT_HOME")
        .env("HOME", home.path())
        .env("LIGHTBULB_CONNECT_CLAUDE_HOME", home.path())
        .env("LIGHTBULB_CONNECT_NO_LAUNCHCTL", "1")
        .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
        .env("LIGHTBULB_CONNECT_DIALOG", "")
        .env_remove("LIGHTBULB_CONNECT_HOOK_CALLER")
        .output()
        .unwrap();
    let sock = home.path().join(".lightbulb/connect/sock");
    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(&sock) {
        use std::io::{Read, Write};
        let _ = writeln!(s, r#"{{"id":1,"op":"shutdown"}}"#);
        let _ = s.read(&mut [0; 64]);
    }
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "canonical\n");
}

/// `daemon --install` (and so `setup`) stops the daemon that runs now, and waits for it to
/// let go of the lock, before it loads the job: a daemon launchd did not start would hold it.
#[cfg(target_os = "macos")]
#[test]
fn install_stops_the_running_daemon_first() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let path = e.state.path().join("daemon.lock");
    let pid: i32 = std::fs::read_to_string(&path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let o = e.run(&["daemon", "--install"]);
    assert!(o.status.success(), "{}", err(&o));
    let free = std::fs::File::open(&path).unwrap().try_lock().is_ok();
    assert!(free, "the old daemon still holds the lock");
    // It drops the lock as its last step; its process ends just after.
    common::until(
        5,
        "the old daemon exits",
        || unsafe { libc::kill(pid, 0) } != 0,
    );
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "the old daemon still runs"
    );
}

/// A daemon that holds the lock and does not let go (here this test, holding it) is
/// reported by the pid in the file, and no job is installed behind it.
#[cfg(target_os = "macos")]
#[test]
fn install_refuses_while_the_old_daemon_will_not_stop() {
    let e = Env::new();
    let path = e.state.path().join("daemon.lock");
    std::fs::write(&path, "4242\n").unwrap();
    let holder = std::fs::File::open(&path).unwrap();
    holder.try_lock().unwrap();
    let o = e.run(&["daemon", "--install"]);
    drop(holder);
    assert_eq!(o.status.code(), Some(1));
    let text = err(&o);
    assert!(
        text.starts_with(
            "The old background service did not stop (pid 4242). Run: kill 4242, then "
        ) && text.trim_end().ends_with(" setup again."),
        "{text}"
    );
    assert!(!out(&o).contains("Background service"), "{}", out(&o));
}

/// A pid left in the file by a daemon long gone, now some live process that holds no lock,
/// is no daemon: the install goes ahead at once.
#[cfg(target_os = "macos")]
#[test]
fn install_ignores_a_stale_pid_of_a_live_process() {
    let e = Env::new();
    let mut other = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    std::fs::write(e.state.path().join("daemon.lock"), other.id().to_string()).unwrap();
    let t = std::time::Instant::now();
    let o = e.run(&["daemon", "--install"]);
    let alive = unsafe { libc::kill(other.id() as i32, 0) } == 0;
    let _ = other.kill();
    let _ = other.wait();
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        t.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        t.elapsed()
    );
    assert!(alive, "the unrelated process was left alone");
}

/// A `launchctl` on PATH that appends "<verb> live|gone" to the returned log, by whether `sock`
/// is a socket then. Keep the returned dir alive while it is in use.
#[cfg(target_os = "macos")]
fn launchctl_shim(sock: &std::path::Path) -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let shim = tempfile::tempdir().unwrap();
    let log = shim.path().join("calls");
    let bin = shim.path().join("launchctl");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\nif [ -S '{}' ]; then up=live; else up=gone; fi\necho \"$1 $up\" >> '{}'\n",
            sock.display(),
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (shim, log)
}

/// A setup run from a temporary HOME never calls launchctl: the job label is fixed, so a call
/// would replace the real user's background service with one pointing at the temp folder.
#[cfg(target_os = "macos")]
#[test]
fn setup_in_a_temporary_home_never_calls_launchctl() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let (shim, log) = launchctl_shim(&e.state.path().join("sock"));
    let path = format!("{}:/usr/bin:/bin", shim.path().display());
    let o = e
        .cmd(&["daemon", "--install"])
        .env_remove("LIGHTBULB_CONNECT_NO_LAUNCHCTL")
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert!(!log.exists(), "launchctl was called from a temp HOME");
    assert!(out(&o).contains("launchctl skipped"), "{}", out(&o));
}

/// `daemon --install` over a loaded job boots it out BEFORE it stops the daemon: with the job
/// loaded, KeepAlive would restart the stopped daemon, which would retake the lock. A
/// `launchctl` shim on PATH records each call and whether the daemon's socket still answered
/// then; the first call must be the bootout, made while the old daemon still runs.
#[cfg(target_os = "macos")]
#[test]
fn install_boots_the_job_out_before_it_stops_the_daemon() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let (shim, log) = launchctl_shim(&e.state.path().join("sock"));
    let path = format!("{}:/usr/bin:/bin", shim.path().display());
    let o = e
        .cmd(&["daemon", "--install"])
        .env_remove("LIGHTBULB_CONNECT_NO_LAUNCHCTL")
        .env("LIGHTBULB_CONNECT_DEBUG_LAUNCHCTL_ANYWHERE", "1")
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let calls = std::fs::read_to_string(&log).unwrap();
    let first = calls.lines().next().unwrap_or_default();
    assert_eq!(first, "bootout live", "{calls}");
    assert!(
        calls.lines().any(|l| l.starts_with("bootstrap ")),
        "{calls}"
    );
}

/// `setup` run by an agent is refused before it touches anything: the launchd job stays
/// loaded, the plist is not written, and the daemon keeps running.
#[cfg(target_os = "macos")]
#[test]
fn install_from_an_agent_changes_nothing() {
    let e = Env::new();
    let pin = common::this_pin();
    // A daemon that takes this test process for an agent above its callers.
    let o = e
        .cmd(&["who"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let (shim, log) = launchctl_shim(&e.state.path().join("sock"));
    let path = format!("{}:/usr/bin:/bin", shim.path().display());
    let o = e
        .cmd(&["daemon", "--install"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .env_remove("LIGHTBULB_CONNECT_NO_LAUNCHCTL")
        .env("LIGHTBULB_CONNECT_DEBUG_LAUNCHCTL_ANYWHERE", "1")
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", out(&o));
    assert!(
        err(&o).contains("Run this from your own terminal"),
        "{}",
        err(&o)
    );
    assert!(
        !log.exists(),
        "launchctl was called: {:?}",
        std::fs::read_to_string(&log)
    );
    assert!(!e.home.path().join("Library/LaunchAgents").exists());
    assert!(e.cmd(&["who"]).output().unwrap().status.success());
}

/// Every file under `dir`, with its bytes.
fn tree(dir: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut all = std::collections::BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                // Lightbulb's own state (db, log, binaries) is not an agent's config.
                if p.file_name().is_some_and(|n| n != ".lightbulb") {
                    todo.push(p);
                }
            } else if let Ok(b) = std::fs::read(&p) {
                all.insert(p, b);
            }
        }
    }
    all
}

/// `setup --remove` run by an agent is refused before it strips the agent configs.
#[test]
fn remove_from_an_agent_changes_nothing() {
    let e = Env::new();
    let o = e.person(&["setup"]);
    assert!(o.status.success(), "{}", err(&o));
    let before = tree(e.home.path());
    let pin = common::this_pin();
    let o = e
        .cmd(&["who"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let o = e
        .cmd(&["setup", "--remove"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", out(&o));
    assert!(
        err(&o).contains("Run this from your own terminal"),
        "{}",
        err(&o)
    );
    // The daemon's own files (db, log, socket) may change; the agents' configs may not.
    let after = tree(e.home.path());
    assert!(before == after, "an agent config changed");
}

#[test]
fn the_command_is_lightbulb() {
    let e = Env::new();
    let help = out(&e.run(&["--help"]));
    assert!(
        help.contains("\nUsage: lightbulb <command> [options]\n"),
        "{help}"
    );
    assert_eq!(
        out(&e.run(&["version"])).trim(),
        format!("lightbulb {}", env!("CARGO_PKG_VERSION"))
    );

    let h = e.home.path();
    // Any link there is replaced.
    let bin = h.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", bin.join("lightbulb")).unwrap();
    let o = e.run(&["setup"]);
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    assert!(text.starts_with("Command: lightbulb"), "{text}");
    assert!(
        text.contains("Add your other computer or a teammate: lightbulb invite\n"),
        "{text}"
    );
    let canon = h.join(".lightbulb/connect/bin/lightbulb");
    assert!(canon.is_file());
    assert_eq!(std::fs::read_link(bin.join("lightbulb")).unwrap(), canon);
}

/// A fresh Mac: `~/.local/bin` is not on PATH, so setup adds it to the zsh profile once (a
/// second run adds nothing) and says so, instead of asking the person to edit the file.
#[cfg(target_os = "macos")]
#[test]
fn daemon_install_adds_local_bin_to_the_zsh_profile_once() {
    let e = Env::new();
    let run = || {
        e.cmd(&["daemon", "--install"])
            .env("SHELL", "/bin/zsh")
            .env("PATH", "/usr/bin:/bin")
            .env("LIGHTBULB_CONNECT_DEBUG_TTY", "1")
            .output()
            .unwrap()
    };
    let o = run();
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("added ~/.local/bin to your PATH in ~/.zshrc; open a new terminal"),
        "{}",
        out(&o)
    );
    let zshrc = e.home.path().join(".zshrc");
    let once = std::fs::read_to_string(&zshrc).unwrap();
    assert_eq!(
        once,
        "\n# Added by Lightbulb\nexport PATH=\"$HOME/.local/bin:$PATH\"\n"
    );
    assert!(run().status.success());
    assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), once);
}

/// No person at a terminal (an update, the daemon's setup refresh, a pipe): the profile is not
/// touched, and setup says which line to add. Nor is a symlinked profile written through.
#[cfg(target_os = "macos")]
#[test]
fn setup_off_a_terminal_or_on_a_symlinked_profile_leaves_the_profile_alone() {
    let e = Env::new();
    let run = |tty: bool| {
        let mut c = e.cmd(&["daemon", "--install"]);
        c.env("SHELL", "/bin/zsh").env("PATH", "/usr/bin:/bin");
        if tty {
            c.env("LIGHTBULB_CONNECT_DEBUG_TTY", "1");
        }
        c.output().unwrap()
    };
    let advice = "Add this line to ~/.zshrc, then open a new terminal: export PATH=";
    let zshrc = e.home.path().join(".zshrc");
    let o = run(false);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains(advice), "{}", out(&o));
    assert!(!zshrc.exists());
    let dotfiles = e.home.path().join("dotfiles-zshrc");
    std::fs::write(&dotfiles, "# mine\n").unwrap();
    std::os::unix::fs::symlink(&dotfiles, &zshrc).unwrap();
    let o = run(true);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains(advice), "{}", out(&o));
    assert_eq!(std::fs::read_to_string(&dotfiles).unwrap(), "# mine\n");
}

/// `update --auto off` turns the daily update off (doctor says so) and installs nothing;
/// `--auto on` turns it back on.
#[test]
fn update_auto_off_and_on_set_the_daily_update() {
    let e = Env::new();
    let auto = |e: &Env| {
        let o = e.cmd(&["doctor"]).output().unwrap();
        out(&o)
            .lines()
            .find(|l| l.starts_with("Auto-update"))
            .map(|l| l.split_whitespace().last().unwrap_or("").to_string())
    };
    for (arg, want) in [("off", "off"), ("on", "on")] {
        let o = e.cmd(&["update", "--auto", arg]).output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
        assert_eq!(out(&o).trim(), format!("Automatic updates {arg}."));
        assert_eq!(auto(&e).as_deref(), Some(want), "after --auto {arg}");
    }
    let o = e.cmd(&["update", "--auto", "maybe"]).output().unwrap();
    assert!(!o.status.success());
}

fn remember(e: &Env, subject: &str, fact: &str, scope: &str) -> Value {
    e.ask(
        json!({"id": 1, "op": "memory.remember", "subject": subject, "fact": fact,
        "kind": "decision", "scope": scope}),
    )
}

/// A fact with no subject would be grouped with every other subjectless one: refused.
#[test]
fn remember_refuses_a_blank_subject() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    for subject in ["", "   "] {
        let r = remember(&e, subject, "postgres 16", "me");
        assert_eq!(
            (r["ok"].clone(), r["reason"].clone()),
            (json!(false), json!("no_subject")),
            "{r}"
        );
    }
    assert!(lightbulb::memory::facts(&e.store(), None, None)
        .unwrap()
        .is_empty());
}

#[test]
fn memory_list_shows_scope_author_and_status() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    assert_eq!(
        out(&e.run(&["memory", "list"])).trim(),
        "Nothing is remembered yet."
    );
    remember(&e, "db", "postgres 16", "team");
    remember(&e, "editor", "vim", "me");
    let first = remember(&e, "port", "8080", "team");
    let table = out(&e.run(&["memory", "list"]));
    let cols: Vec<&str> = table.lines().next().unwrap().split_whitespace().collect();
    assert_eq!(cols, ["Id", "Scope", "By", "Status", "Subject", "Value"]);
    let db = table.lines().find(|l| l.contains("postgres 16")).unwrap();
    assert!(db.contains("team") && db.contains("current"), "{db}");
    assert!(
        table.lines().any(|l| l.contains("vim") && l.contains("me")),
        "{table}"
    );
    // A second value for the same subject in the same scope makes both contested.
    remember(&e, "port", "9090", "team");
    let table = out(&e.run(&["memory", "list"]));
    assert_eq!(table.matches("contested").count(), 2, "{table}");
    let only_me = out(&e.run(&["memory", "list", "--me"]));
    assert!(
        only_me.contains("vim") && !only_me.contains("postgres"),
        "{only_me}"
    );
    let only_team = out(&e.run(&["memory", "list", "--team"]));
    assert!(
        only_team.contains("postgres") && !only_team.contains("vim"),
        "{only_team}"
    );
    // show and forget by id prefix
    let id = first["entry_id"].as_str().unwrap();
    let shown = out(&e.run(&["memory", "show", &id[..8]]));
    assert!(
        shown.contains("port: 8080") && shown.contains(id),
        "{shown}"
    );
    assert!(e.person(&["memory", "forget", &id[..8]]).status.success());
    assert!(!out(&e.run(&["memory", "list"])).contains("8080"));
    let missing = e.run(&["memory", "show", "abcdef"]);
    assert!(!missing.status.success() && err(&missing).contains("No entry starts with that id"));
}

#[test]
fn memory_share_creates_team_entry() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let mine = remember(&e, "editor", "vim", "me");
    let id = mine["entry_id"].as_str().unwrap();
    assert!(e.person(&["memory", "share", &id[..10]]).status.success());
    let facts = lightbulb::memory::facts(&e.store(), None, None).unwrap();
    assert_eq!(facts.len(), 2, "{facts:?}");
    let team = facts
        .iter()
        .find(|f| f.scope == lightbulb::memory::Scope::Team)
        .unwrap();
    assert_eq!(
        (team.subject.as_str(), team.value.as_str()),
        ("editor", "vim")
    );
    let shown = out(&e.run(&["memory", "show", &team.id]));
    assert!(
        shown.contains(&format!("Shared  from your entry {id}")),
        "{shown}"
    );
    // The team entry is not one to share again.
    let again = e.person(&["memory", "share", &team.id]);
    assert!(!again.status.success() && err(&again).contains("Only an entry of yours"));
}

#[test]
fn memory_team_off_refuses_team_scope() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let mine = remember(&e, "editor", "vim", "me");
    let id = mine["entry_id"].as_str().unwrap().to_string();
    let o = out(&e.person(&["memory", "team", "off"]));
    assert!(o.contains("off"), "{o}");
    let r = remember(&e, "db", "postgres 16", "team");
    assert_eq!(
        (r["stored"].clone(), r["refused"].clone()),
        (json!(false), json!("team_off"))
    );
    assert_eq!(remember(&e, "db", "postgres 16", "me")["stored"], true);
    let share = e.person(&["memory", "share", &id]);
    assert!(!share.status.success() && err(&share).contains("Team memory is off"));
    assert!(e.person(&["memory", "team", "on"]).status.success());
    assert_eq!(remember(&e, "db", "postgres 16", "team")["stored"], true);
}

#[test]
fn memory_last_prints_block() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    assert!(out(&e.run(&["memory", "last"])).contains("No session has been handed"));
    let store = e.store();
    store
        .set_memory_last("s1", "Memory (team and yours):\nCurrent:\nold", 1)
        .unwrap();
    store
        .set_memory_last(
            "s2",
            "Memory (team and yours):\nCurrent:\ndb: postgres 16",
            2,
        )
        .unwrap();
    let o = out(&e.run(&["memory", "last"]));
    assert_eq!(o, "Memory (team and yours):\nCurrent:\ndb: postgres 16\n");
    let x = out(&e.run(&["memory", "export"]));
    assert_eq!(x, "");
    remember(&e, "db", "postgres 16", "me");
    let j: Value = serde_json::from_str(&out(&e.run(&["memory", "export", "--json"]))).unwrap();
    assert_eq!(j[0]["op"]["fact"], "postgres 16");
}

/// A forgotten fact is not left word for word in the last block handed out.
#[test]
fn memory_forget_clears_the_last_block() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let id = remember(&e, "db", "postgres 16", "me")["entry_id"]
        .as_str()
        .unwrap()
        .to_string();
    for s in ["s1", "s2"] {
        e.store()
            .set_memory_last(s, "Memory (team and yours):\nCurrent:\ndb: postgres 16", 1)
            .unwrap();
    }
    let o = e.person(&["memory", "forget", &id]);
    assert!(o.status.success(), "{}", err(&o));
    let last = out(&e.run(&["memory", "last"]));
    assert!(!last.contains("postgres"), "{last}");
    assert!(
        last.contains("No session has been handed a memory block yet"),
        "{last}"
    );
}

#[test]
fn memory_show_plain_team_entry_has_no_shared_line() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let team = remember(&e, "db", "postgres 16", "team");
    let shown = out(&e.run(&["memory", "show", team["entry_id"].as_str().unwrap()]));
    assert!(
        shown.contains("db: postgres 16") && !shown.contains("Shared"),
        "{shown}"
    );
}

#[test]
fn memory_share_refuses_replaced_entry() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let old = remember(&e, "port", "8080", "me");
    let old = old["entry_id"].as_str().unwrap();
    let new = e.ask(
        json!({"id": 1, "op": "memory.remember", "subject": "port", "fact": "9090",
        "kind": "fact", "scope": "me", "replaces": [old]}),
    );
    let o = e.person(&["memory", "share", old]);
    let msg = err(&o);
    assert!(!o.status.success() && msg.contains("was replaced"), "{msg}");
    assert!(msg.contains(new["entry_id"].as_str().unwrap()), "{msg}");
    assert_eq!(
        lightbulb::memory::facts(&e.store(), Some(lightbulb::memory::Scope::Team), None)
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn memory_share_twice_is_refused() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let id = remember(&e, "editor", "vim", "me")["entry_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(e.person(&["memory", "share", &id]).status.success());
    let again = e.person(&["memory", "share", &id]);
    assert!(
        !again.status.success() && err(&again).contains("already shared"),
        "{}",
        err(&again)
    );
    assert_eq!(
        lightbulb::memory::facts(&e.store(), Some(lightbulb::memory::Scope::Team), None)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn memory_share_from_agent_shell_is_refused() {
    let mut e = Env::new();
    e.pin = Some(common::this_pin());
    e.daemon(false, "", &[]);
    let id = remember(&e, "editor", "vim", "me")["entry_id"]
        .as_str()
        .unwrap()
        .to_string();
    for args in [
        vec!["memory", "share", &id],
        vec!["memory", "forget", &id],
        vec!["memory", "team", "off"],
    ] {
        let o = e.run(&args);
        assert!(
            !o.status.success() && err(&o).contains("from your own terminal"),
            "{args:?}: {}",
            err(&o)
        );
    }
    assert_eq!(
        lightbulb::memory::facts(&e.store(), None, None)
            .unwrap()
            .len(),
        1
    );
    assert!(Config_on(&e));
    // Reading stays open.
    assert!(out(&e.run(&["memory", "list"])).contains("vim"));
}

#[allow(non_snake_case)]
fn Config_on(e: &Env) -> bool {
    lightbulb::config::Config::load(e.state.path())
        .unwrap()
        .memory_team
}

/// What is kept of your prompts and replies is a person's choice: an agent's shell cannot turn
/// it off or on; a person can.
#[test]
fn sessions_turns_is_person_only() {
    let mut e = Env::new();
    e.pin = Some(common::this_pin());
    e.daemon(false, "", &[]);
    let o = e.run(&["sessions", "turns", "off"]);
    assert!(
        !o.status.success() && err(&o).contains("from your own terminal"),
        "{}",
        err(&o)
    );
    let r = e.ask(json!({"id": 1, "op": "sessions.turns", "on": false}));
    assert_eq!(r["reason"], "not_a_person", "{r}");
    assert!(
        lightbulb::config::Config::load(e.state.path())
            .unwrap()
            .capture_turns
    );
    // Reading stays open.
    assert!(out(&e.run(&["sessions", "turns"])).contains("kept on this computer only"));
    // A person turns it off.
    let r = common::person(&e, json!({"id": 1, "op": "sessions.turns", "on": false}));
    assert_eq!(r["ok"], true, "{r}");
    assert!(
        !lightbulb::config::Config::load(e.state.path())
            .unwrap()
            .capture_turns
    );
    assert!(out(&e.run(&["sessions", "turns"])).contains("not kept"));
}

#[test]
fn memory_list_repo_takes_a_bare_name() {
    use lightbulb::memory::{self, Kind, Op, Scope, Source};
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    for (repo, subject) in [("acme/api", "db"), ("acme/web", "ci")] {
        let op = Op::Remember {
            subject: subject.into(),
            fact: "x".into(),
            kind: Kind::Fact,
            scope: Scope::Team,
            when: None,
            source: Source {
                harness: "test".into(),
                repo: Some(repo.into()),
                session: None,
                on_behalf_of: None,
                shared_from: None,
            },
            replaces: vec![],
        };
        memory::remember(&e.store(), &e.identity(), op, 5).unwrap();
    }
    for repo in ["api", "acme/api"] {
        let table = out(&e.run(&["memory", "list", "--repo", repo]));
        assert!(
            table.lines().any(|l| l.contains(" db ")) && !table.contains(" ci "),
            "{repo}: {table}"
        );
    }
}

/// `config set` flips a true/false or number setting (a person's only, the daemon reloaded);
/// `workers on` needs `network_workers` first.
#[test]
fn config_set_flips_a_bool_key_and_workers_on_needs_it() {
    let mut e = Env::new();
    // Pinned before the daemon starts: it is the daemon that refuses an agent (`common::Env`).
    e.pin = Some(common::this_pin());
    e.daemon(false, "", &[]);
    let o = e.person(&["workers", "on"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        err(&o).trim(),
        "Network workers are off on this computer. Turn them on with: lightbulb config set network_workers true"
    );
    let config = || std::fs::read_to_string(e.state.path().join("config.toml")).unwrap_or_default();
    assert!(!config().contains("workers_offer"), "{}", config());
    // Not a true/false or number setting, a wrong value, an unknown key: refused, nothing written.
    for (args, want) in [
        (
            &["config", "set", "relay", "x"][..],
            "Set that with relay <url>.",
        ),
        (
            &["config", "set", "network_workers", "yes"],
            "\"yes\" is not a value network_workers takes.",
        ),
        (&["config", "set", "nope", "true"], "No setting nope."),
        (
            &["config", "get"],
            "Usage: lightbulb config set <key> <value>",
        ),
    ] {
        let o = e.person(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert_eq!(err(&o).trim(), want, "{args:?}");
    }
    assert!(!config().contains("network_workers"), "{}", config());
    // An agent's shell is refused before anything is written.
    let pin = e.pin.clone().unwrap();
    let o = e
        .cmd(&["config", "set", "network_workers", "true"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .output()
        .unwrap();
    assert!(
        err(&o).contains("Run this from your own terminal"),
        "{}",
        err(&o)
    );
    assert!(!config().contains("network_workers"), "{}", config());
    e.pin = None;
    let o = e.person(&["config", "set", "network_workers", "true"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "network_workers = true");
    let o = e.person(&["config", "set", "workers_max", "2"]);
    assert_eq!(out(&o).trim(), "workers_max = 2");
    let o = e.person(&["workers", "on", "--offer", "claude"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        config().contains("workers_offer = \"claude\""),
        "{}",
        config()
    );
    // Off again: `workers on` refuses again.
    let o = e.person(&["config", "set", "network_workers", "false"]);
    assert!(o.status.success(), "{}", err(&o));
    let o = e.person(&["workers", "on"]);
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn workers_commands_are_person_only_and_print_the_table() {
    let mut e = Env::new();
    // Pinned before the daemon starts: it is the daemon that refuses an agent (`common::Env`).
    e.pin = Some(common::this_pin());
    e.daemon(false, "", &[]);
    let pin = e.pin.clone().unwrap();
    for args in [&["workers"][..], &["workers", "off"], &["workers", "on"]] {
        let o = e
            .cmd(args)
            .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
            .output()
            .unwrap();
        assert!(!o.status.success(), "{args:?}");
        assert!(
            err(&o).contains("Run this from your own terminal"),
            "{}",
            err(&o)
        );
    }
    // Nothing was written by the refused `on`.
    assert!(!std::fs::read_to_string(e.state.path().join("config.toml"))
        .unwrap_or_default()
        .contains("workers_offer"));
    let o = e
        .cmd(&["workers", "show", "claude-1"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .output()
        .unwrap();
    assert!(
        err(&o).contains("Run this from your own terminal"),
        "{}",
        err(&o)
    );
    e.pin = None;
    for (args, want) in [
        (&["workers", "on", "--offer", "foo"][..], "\"foo\""),
        (&["workers", "on", "--offer", "claude,"], "\"\""),
        (&["workers", "on", "--max", "0"], "max must be at least 1"),
    ] {
        let o = e.person(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert!(err(&o).contains(want), "{}", err(&o));
    }
    let o = e.person(&["workers"]);
    assert!(out(&o).contains("No workers"), "{}", out(&o));
    let o = e.person(&["config", "set", "network_workers", "true"]);
    assert!(o.status.success(), "{}", err(&o));
    let o = e.person(&["workers", "on", "--offer", "claude"]);
    assert!(o.status.success(), "{}", err(&o));
    let config = std::fs::read_to_string(e.state.path().join("config.toml")).unwrap();
    assert!(config.contains("workers_offer = \"claude\""), "{config}");
    let o = e.person(&["workers", "policy", "refuse", "self"]);
    assert!(o.status.success(), "{}", err(&o));
    let o = e.person(&["workers", "policy"]);
    assert!(out(&o).lines().any(|l| l == "self  refused"), "{}", out(&o));
    let o = e.person(&["workers", "show", "claude-9"]);
    assert!(!o.status.success() && err(&o).contains("No worker claude-9"));
}

#[test]
fn setup_runs_with_no_terminal_and_closed_stdin() {
    let e = Env::new();
    let o = e
        .cmd(&["setup", "--no-model"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(e
        .home
        .path()
        .join(".lightbulb/connect/bin/lightbulb")
        .is_file());
    assert!(!out(&o).contains('?'), "{}", out(&o));
}

#[test]
fn no_downgrade_keeps_a_newer_installed_binary() {
    let e = Env::new();
    let canon = e.home.path().join(".lightbulb/connect/bin/lightbulb");
    std::fs::create_dir_all(canon.parent().unwrap()).unwrap();
    std::fs::write(&canon, "#!/bin/sh\necho 'lightbulb 99.0.0'\n").unwrap();
    std::fs::set_permissions(&canon, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let o = e.run(&["setup", "--no-model", "--no-downgrade"]);
    assert!(
        out(&o).contains("Kept the installed lightbulb 99.0.0"),
        "{}{}",
        out(&o),
        err(&o)
    );
    assert!(std::fs::read_to_string(&canon).unwrap().contains("99.0.0"));
    // Without the flag, the copy is replaced as before.
    e.run(&["setup", "--no-model"]);
    assert!(!std::fs::read(&canon).unwrap().starts_with(b"#!/bin/sh"));
}

/// `service start` from an agent is refused before anything is written.
#[cfg(target_os = "macos")]
#[test]
fn service_start_from_an_agent_changes_nothing() {
    let e = Env::new();
    let pin = common::this_pin();
    std::fs::create_dir(e.home.path().join(".claude")).unwrap();
    assert!(e
        .cmd(&["who"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .output()
        .unwrap()
        .status
        .success());
    let o = e
        .cmd(&["service", "start"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", &pin)
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", out(&o));
    assert!(
        err(&o).contains("Run this from your own terminal"),
        "{}",
        err(&o)
    );
    assert!(!e.home.path().join(".lightbulb").exists());
    assert!(!e.home.path().join("Library/LaunchAgents").exists());
    assert!(!e.home.path().join(".claude/settings.json").exists());
}

/// A person's `service start` installs the binary and the job, touches no agent's config, and
/// is exit 0 again when run twice. launchctl is off (a temporary HOME never reaches launchd).
#[cfg(target_os = "macos")]
#[test]
fn service_start_installs_the_job_and_no_agent_config() {
    let e = Env::new();
    let h = e.home.path();
    std::fs::create_dir(h.join(".claude")).unwrap();
    for _ in 0..2 {
        let o = e.person(&["service", "start"]);
        assert!(o.status.success(), "{}{}", out(&o), err(&o));
    }
    assert!(h.join(".lightbulb/connect/bin/lightbulb").is_file());
    assert!(h.join("Library/LaunchAgents").is_dir());
    assert!(!h.join(".claude/settings.json").exists());
    assert!(!h.join(".claude.json").exists());
}

#[test]
fn setup_remove_deletes_the_setup_marker() {
    let e = Env::new();
    assert!(e.person(&["setup", "--no-model"]).status.success());
    let marker = e.state.path().join("setup-version");
    assert!(marker.exists(), "setup leaves its marker");
    assert!(e.person(&["setup", "--remove"]).status.success());
    assert!(!marker.exists(), "a removed setup is not refreshed again");
}

/// An agent is refused even when no daemon answers; nothing is written.
#[test]
fn service_start_from_an_agent_with_no_daemon_changes_nothing() {
    let e = Env::new();
    let o = e
        .cmd(&["service", "start"])
        .env("LIGHTBULB_CONNECT_HOOK_CALLER", common::this_pin())
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", out(&o));
    assert!(
        err(&o).contains("Run this from your own terminal"),
        "{}",
        err(&o)
    );
    assert!(!e.home.path().join(".lightbulb").exists());
    assert!(!e.home.path().join("Library/LaunchAgents").exists());
}

fn fake_installed(e: &Env, body: &str) -> std::path::PathBuf {
    let canon = e.home.path().join(".lightbulb/connect/bin/lightbulb");
    std::fs::create_dir_all(canon.parent().unwrap()).unwrap();
    std::fs::write(&canon, body).unwrap();
    std::fs::set_permissions(&canon, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    canon
}

/// A daemon that is not the installed version is replaced, and when the one that answers after
/// is still not the installed version, the exit says so. (The fake install reports 99.0.0, a
/// version no daemon here can be.)
#[test]
fn service_start_replaces_a_daemon_of_another_version() {
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let lock = e.state.path().join("daemon.lock");
    let before = std::fs::read_to_string(&lock).unwrap();
    fake_installed(&e, "#!/bin/sh\necho 'lightbulb 99.0.0'\n");
    let o = e.person(&["service", "start"]);
    let after = std::fs::read_to_string(&lock).unwrap();
    assert_ne!(before, after, "the old daemon was stopped");
    assert!(!o.status.success(), "{}{}", out(&o), err(&o));
    assert!(err(&o).contains("99.0.0"), "{}", err(&o));
}

/// An installed binary that fails on `--version` has no version: it is replaced.
#[test]
fn a_failing_installed_binary_has_no_version() {
    let e = Env::new();
    let canon = fake_installed(&e, "#!/bin/sh\necho 'lightbulb 99.0.0'\nexit 1\n");
    let o = e.run(&["setup", "--no-model", "--no-downgrade"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(!out(&o).contains("Kept"), "{}", out(&o));
    assert!(!std::fs::read(&canon).unwrap().starts_with(b"#!/bin/sh"));
}

/// One that does not answer in time may be a newer one on a slow first start: it is left as it
/// is, and the run fails so the app tries again.
#[test]
fn a_hung_installed_binary_is_kept_not_overwritten() {
    let e = Env::new();
    let body = "#!/bin/sh\nexec sleep 60\n";
    let canon = fake_installed(&e, body);
    let o = e.run(&["setup", "--no-model", "--no-downgrade"]);
    assert!(!o.status.success(), "{}{}", out(&o), err(&o));
    assert_eq!(std::fs::read_to_string(&canon).unwrap(), body);
}

/// A kept newer copy wires the agents itself (its hooks and skill are the new ones): this
/// older binary runs its `setup`, once, without `--no-downgrade`, and writes no config.
#[test]
fn a_kept_newer_copy_runs_its_own_setup() {
    let e = Env::new();
    std::fs::create_dir(e.home.path().join(".claude")).unwrap();
    let args = e.home.path().join("args");
    fake_installed(
        &e,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'lightbulb 99.0.0'; else echo \"$@\" >> '{}'; fi\n",
            args.display()
        ),
    );
    let o = e.run(&["setup", "--no-model", "--no-downgrade", "--verbose"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert_eq!(
        std::fs::read_to_string(&args).unwrap().trim(),
        "setup --verbose --no-model"
    );
    assert!(!e.home.path().join(".claude/settings.json").exists());
}

/// `setup` after `service start` finds the right daemon running and leaves it alone.
#[test]
fn setup_leaves_a_daemon_of_the_installed_version_running() {
    let e = Env::new();
    assert!(e.person(&["service", "start"]).status.success());
    let lock = e.state.path().join("daemon.lock");
    let before = std::fs::read_to_string(&lock).unwrap();
    let o = e.person(&["setup", "--no-model", "--no-downgrade"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert_eq!(before, std::fs::read_to_string(&lock).unwrap());
    assert!(e.run(&["who"]).status.success());
}

/// launchd refusing the job after the old daemon was stopped still leaves a daemon running.
#[cfg(target_os = "macos")]
#[test]
fn service_start_starts_a_daemon_when_launchd_refuses_the_job() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    let shim = tempfile::tempdir().unwrap();
    let bin = shim.path().join("launchctl");
    std::fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("PATH={}:/usr/bin:/bin", shim.path().display());
    let run = "exit(system(@ARGV) >> 8)";
    let o = e.detached(
        &[
            "/usr/bin/perl",
            "-e",
            run,
            "/usr/bin/env",
            "-u",
            "LIGHTBULB_CONNECT_NO_LAUNCHCTL",
            "LIGHTBULB_CONNECT_DEBUG_LAUNCHCTL_ANYWHERE=1",
            &path,
            common::EXE,
            "service",
            "start",
        ],
        "",
    );
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(e.run(&["who"]).status.success());
    assert!(e.state.path().join("sock").exists());
}

/// `launchctl` shim: logs each call's verb; `print` (is the job loaded?) says no, so does `fail`.
#[cfg(target_os = "macos")]
fn shim_env(fail_all: bool) -> (tempfile::TempDir, std::path::PathBuf, String) {
    use std::os::unix::fs::PermissionsExt;
    let shim = tempfile::tempdir().unwrap();
    let log = shim.path().join("calls");
    let bin = shim.path().join("launchctl");
    let body = if fail_all {
        format!("#!/bin/sh\necho \"$1\" >> '{}'\nexit 1\n", log.display())
    } else {
        format!(
            "#!/bin/sh\necho \"$1\" >> '{}'\n[ \"$1\" = print ] && exit 1\nexit 0\n",
            log.display()
        )
    };
    std::fs::write(&bin, body).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("PATH={}:/usr/bin:/bin", shim.path().display());
    (shim, log, path)
}

#[cfg(target_os = "macos")]
fn person_with_shim(e: &Env, path: &str, args: &[&str]) -> Output {
    let mut argv = vec![
        "/usr/bin/perl",
        "-e",
        "exit(system(@ARGV) >> 8)",
        "/usr/bin/env",
        "-u",
        "LIGHTBULB_CONNECT_NO_LAUNCHCTL",
        "LIGHTBULB_CONNECT_DEBUG_LAUNCHCTL_ANYWHERE=1",
        path,
        common::EXE,
    ];
    argv.extend_from_slice(args);
    e.detached(&argv, "")
}

/// A right daemon with the right plist but no loaded job: only the load step runs; the daemon
/// is not stopped and the job is not booted out.
#[cfg(target_os = "macos")]
#[test]
fn service_start_loads_an_unloaded_job_without_stopping_the_daemon() {
    let e = Env::new();
    assert!(e.person(&["service", "start"]).status.success());
    let lock = e.state.path().join("daemon.lock");
    let before = std::fs::read_to_string(&lock).unwrap();
    let (_shim, log, path) = shim_env(false);
    let o = person_with_shim(&e, &path, &["service", "start"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("bootstrap"), "{calls}");
    assert!(
        !calls.contains("bootout") && !calls.contains("kickstart -k"),
        "{calls}"
    );
    assert_eq!(before, std::fs::read_to_string(&lock).unwrap());
}

/// A plist that cannot be written leaves the old daemon running, and the run still ends with one.
#[cfg(target_os = "macos")]
#[test]
fn an_unwritable_launchagents_dir_leaves_a_daemon_running() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    assert!(e.run(&["who"]).status.success());
    let la = e.home.path().join("Library/LaunchAgents");
    std::fs::create_dir_all(&la).unwrap();
    std::fs::set_permissions(&la, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (_shim, log, path) = shim_env(false);
    let o = person_with_shim(&e, &path, &["service", "start"]);
    std::fs::set_permissions(&la, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(e.run(&["who"]).status.success(), "{}{}", out(&o), err(&o));
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!calls.contains("bootout"), "nothing was stopped: {calls}");
}

/// Only output that reads exactly `lightbulb x.y.z` is a version.
#[test]
fn only_a_lightbulb_version_line_counts_as_the_installed_version() {
    let e = Env::new();
    let canon = fake_installed(&e, "#!/bin/sh\necho 'something else 99.0.0'\n");
    let o = e.run(&["setup", "--no-model", "--no-downgrade"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(!out(&o).contains("Kept"), "{}", out(&o));
    assert!(!std::fs::read(&canon).unwrap().starts_with(b"#!/bin/sh"));
}
