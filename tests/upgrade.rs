//! A computer that runs `lightbulb` (this crate's program) gets `bloodline` (the Blood version, in
//! `$LIGHTBULB_TEST_BIN`): one of everything after it, none under the old name, the same key, and the
//! old command still works. Without `$LIGHTBULB_TEST_BIN` there is nothing to upgrade to.

mod common;

use common::{bin_exe, canonical, err, out, until, version, Env};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The Rust program.
const OLD: &str = env!("CARGO_BIN_EXE_lightbulb");
const EXE: &str = if cfg!(windows) { ".exe" } else { "" };

fn nothing_to_upgrade_to() -> bool {
    let none = std::env::var_os("LIGHTBULB_TEST_BIN").is_none();
    if none {
        eprintln!("skipped: no LIGHTBULB_TEST_BIN");
    }
    none
}

/// A home with every agent, each with something of its person's own.
fn agents(home: &Path) {
    for (file, text) in [
        (
            ".claude/settings.json",
            r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"say hi"}]}]}}"#,
        ),
        (
            ".claude.json",
            r#"{"mcpServers":{"mine":{"command":"mine"}}}"#,
        ),
        (
            ".codex/config.toml",
            "# mine\nmodel = \"gpt-5\"\n\n[mcp_servers.mine]\ncommand = \"mine\"\n",
        ),
        (
            ".cursor/cli-config.json",
            r#"{"version":1,"permissions":{"allow":["Shell(ls)"]}}"#,
        ),
        (
            ".grok/config.toml",
            "[permission]\nallow = [\"Bash(ls)\"]\n",
        ),
        (".config/opencode/opencode.json", r#"{"theme":"mine"}"#),
    ] {
        let p = home.join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

/// Every file of the agents in `home`, by name, with `home` itself out of its text.
fn settings(home: &Path) -> BTreeMap<String, String> {
    let mut all = BTreeMap::new();
    let mut todo: Vec<PathBuf> = [
        ".claude",
        ".codex",
        ".cursor",
        ".grok",
        ".config",
        ".claude.json",
    ]
    .iter()
    .map(|d| home.join(d))
    .collect();
    while let Some(p) = todo.pop() {
        if p.is_dir() {
            todo.extend(std::fs::read_dir(p).unwrap().map(|e| e.unwrap().path()));
        } else if let Ok(text) = std::fs::read_to_string(&p) {
            let name = p.strip_prefix(home).unwrap().to_str().unwrap();
            all.insert(name.replace('\\', "/"), text);
        }
    }
    all
}

/// `settings` without the backups, as a set of lines each, and without what may differ between a new
/// and an upgraded one: where an entry stands, how it is spaced and quoted, and the trust hashes, which
/// are of lines with the home folder in them.
fn lines(home: &Path) -> BTreeMap<String, Vec<String>> {
    let plain = |s: &str| s.replace(['\\', '/', '"', '\'', ' '], "");
    let at = plain(home.to_str().unwrap());
    let mut all = BTreeMap::new();
    for (name, text) in settings(home) {
        if name.ends_with("-backup") {
            continue;
        }
        let mut l: Vec<String> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| plain(l).replace(&at, "HOME"))
            .map(|l| match l.split_once("sha256:") {
                Some((start, _)) => format!("{start}sha256:"),
                None => l.trim_end_matches(',').to_string(),
            })
            .collect();
        l.sort();
        all.insert(name, l);
    }
    all
}

fn person(e: &Env, exe: &str, args: &[&str]) -> Output {
    let o = e.detached(&[&[exe], args].concat(), "");
    assert!(o.status.success(), "{args:?}: {}{}", out(&o), err(&o));
    o
}

/// What the scheduled task runs; it is UTF-16.
#[cfg(windows)]
fn task_xml(home: &Path) -> String {
    let xml = std::fs::read(home.join(r".lightbulb\connect\task.xml")).unwrap_or_default();
    let ascii = xml.iter().filter(|b| **b != 0);
    ascii.map(|b| *b as char).collect()
}

fn beside(canon: &Path, name: &str) -> PathBuf {
    canon.with_file_name(format!("{name}{EXE}"))
}

#[test]
fn setup_over_lightbulb_leaves_one_of_everything_and_the_old_command_works() {
    if nothing_to_upgrade_to() {
        return;
    }
    let (e, fresh) = (Env::new(), Env::new());
    let home = e.home.path();
    agents(home);
    agents(fresh.home.path());
    person(&fresh, bin_exe(), &["setup", "--no-model"]);

    person(&e, OLD, &["setup", "--no-model"]);
    let before = settings(home);
    assert!(
        before[".claude.json"].contains("\"lightbulb\""),
        "{before:?}"
    );
    assert_eq!(e.status()["version"], env!("CARGO_PKG_VERSION"));
    let key = e.identity().key;

    let o = person(&e, bin_exe(), &["setup", "--no-model"]);
    for agent in ["Claude Code", "Codex", "Cursor", "Grok CLI", "OpenCode"] {
        assert!(
            out(&o).contains(&format!("{agent}: connected (hooks + tools)")),
            "{}",
            out(&o)
        );
    }
    // What a computer has that never had the old one.
    assert_eq!(lines(home), lines(fresh.home.path()));
    for (name, text) in settings(home) {
        assert!(
            !name.contains("lightbulb") || name.ends_with(".lightbulb-backup"),
            "{name}"
        );
        if !name.ends_with("-backup") {
            let left = text.replace(".lightbulb", "").to_lowercase();
            assert!(!left.contains("lightbulb"), "{name}: {left}");
        }
    }
    // The files as they were before the first setup are still that.
    assert_eq!(
        settings(home)[".codex/config.toml.lightbulb-backup"],
        before[".codex/config.toml.lightbulb-backup"]
    );
    assert!(!settings(home)
        .keys()
        .any(|n| n.ends_with(".bloodline-backup") && n.starts_with(".codex/config")));

    // The same computer to its team, and one service: the new one.
    assert_eq!(e.identity().key, key);
    assert_eq!(e.status()["version"], version());
    let canon = canonical(home);
    #[cfg(target_os = "macos")] // unix only: Windows' is below
    {
        let jobs: Vec<_> = std::fs::read_dir(home.join("Library/LaunchAgents"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(jobs, ["company.thelightbulb.connect.plist"]);
    }
    #[cfg(windows)]
    {
        let task = task_xml(home);
        assert!(
            task.contains("bloodlinew.exe") && !task.contains("lightbulbw.exe"),
            "{task}"
        );
        assert!(!beside(&canon, "lightbulbw").exists());
    }

    // The old command, where hooks of running sessions and other programs look for it.
    let old = beside(&canon, "lightbulb");
    let old = old.to_str().unwrap();
    assert_eq!(
        out(&person(&e, old, &["--version"])).trim(),
        format!("lightbulb {}", version())
    );
    assert_eq!(
        out(&person(&e, old, &["who"])),
        out(&person(&e, bin_exe(), &["who"]))
    );
    #[cfg(unix)]
    for name in ["lightbulb", "bloodline"] {
        let short = home.join(".local/bin").join(name);
        assert_eq!(
            std::fs::canonicalize(short).unwrap(),
            std::fs::canonicalize(&canon).unwrap()
        );
    }

    // Again, by either name, and by an app that still brings the old program: nothing changes.
    let done = settings(home);
    person(&e, bin_exe(), &["setup", "--no-model"]);
    assert_eq!(settings(home), done);
    person(&e, old, &["setup", "--no-model"]);
    assert_eq!(settings(home), done);
    let o = person(&e, OLD, &["setup", "--no-downgrade"]);
    let kept = format!("Kept the installed lightbulb {}", version());
    assert!(out(&o).contains(&kept), "{}", out(&o));
    assert_eq!(settings(home), done);
    assert_eq!(
        std::fs::read(&canon).unwrap(),
        std::fs::read(bin_exe()).unwrap()
    );
    assert_eq!(
        std::fs::read(old).unwrap(),
        std::fs::read(bin_exe()).unwrap()
    );
    assert_eq!(e.status()["version"], version());

    // That app also starts the service with the old program, each time it opens: still one job, the same one.
    #[cfg(target_os = "macos")] // unix only: launchd's job; Windows' task is below
    {
        let jobs = || {
            let dir = std::fs::read_dir(home.join("Library/LaunchAgents")).unwrap();
            let mut all: Vec<_> = dir
                .map(|f| {
                    let f = f.unwrap();
                    (f.file_name(), std::fs::read_to_string(f.path()).unwrap())
                })
                .collect();
            all.sort();
            all
        };
        let had = jobs();
        let o = person(&e, OLD, &["service", "start"]);
        assert!(!out(&o).contains("launchctl"), "{}", out(&o));
        assert_eq!(jobs(), had);
        assert_eq!(e.status()["version"], version());
    }
    // On Windows it cannot make its task again (its starter is gone), says so, and leaves the service running.
    #[cfg(windows)]
    {
        let had = task_xml(home);
        person(&e, OLD, &["service", "start"]);
        assert_eq!(task_xml(home), had);
        assert_eq!(e.status()["version"], version());
    }

    // Removed: nothing of ours is left in what the agents read.
    person(&e, bin_exe(), &["setup", "--remove"]);
    for (name, text) in settings(home) {
        let text = text.to_lowercase();
        let ours = text.contains("bloodline") || text.contains("lightbulb");
        assert!(name.ends_with("-backup") || !ours, "{name}: {text}");
    }
    assert!(settings(home)[".claude/settings.json"].contains("say hi"));
}

/// `setup --remove` of the new program over a computer only the old one set up.
/// A newer Spark brings this program and, on a computer `lightbulb` set up, runs its `service start`
/// and never its `setup`.
#[test]
fn service_start_alone_takes_over_from_lightbulb() {
    if nothing_to_upgrade_to() {
        return;
    }
    let e = Env::new();
    let home = e.home.path();
    agents(home);
    person(&e, OLD, &["setup", "--no-model"]);
    assert_eq!(e.status()["version"], env!("CARGO_PKG_VERSION"));
    let (key, before) = (e.identity().key, settings(home));

    let o = person(&e, bin_exe(), &["service", "start"]);
    assert!(
        out(&o).contains("Background service: running."),
        "{}{}",
        out(&o),
        err(&o)
    );
    // One service, the new one; the same computer to its team; the coding tools as setup left them.
    assert_eq!(e.status()["version"], version());
    assert_eq!(e.identity().key, key);
    assert_eq!(settings(home), before);
    let old = beside(&canonical(home), "lightbulb");
    assert_eq!(
        out(&person(&e, old.to_str().unwrap(), &["--version"])).trim(),
        format!("lightbulb {}", version())
    );
    #[cfg(target_os = "macos")] // unix only: launchd's job; Windows has a task
    {
        let jobs: Vec<_> = std::fs::read_dir(home.join("Library/LaunchAgents"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(jobs, ["company.thelightbulb.connect.plist"]);
    }
    // The older app opens after it: nothing for its copy to do.
    person(&e, OLD, &["service", "start"]);
    assert_eq!(e.status()["version"], version());
}

#[test]
fn remove_takes_out_what_lightbulb_wrote() {
    if nothing_to_upgrade_to() {
        return;
    }
    let e = Env::new();
    agents(e.home.path());
    person(&e, OLD, &["setup", "--no-model"]);
    let canon = canonical(e.home.path());
    std::fs::copy(bin_exe(), &canon).unwrap();
    person(&e, canon.to_str().unwrap(), &["setup", "--remove"]);
    for (name, text) in settings(e.home.path()) {
        assert!(
            name.ends_with("-backup") || !text.contains("lightbulb"),
            "{name}: {text}"
        );
    }
}

/// An older version's automatic update puts the new program in the old one's place and starts it as its
/// service: that one sets the rest up by itself.
#[test]
fn the_old_ones_automatic_update_ends_in_the_new_one() {
    if nothing_to_upgrade_to() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    agents(home);
    let cmd = |exe: &Path, args: &[&str]| {
        let mut c = Command::new(exe);
        c.args(args)
            .env_remove("LIGHTBULB_CONNECT_HOME")
            .env_remove("LIGHTBULB_CONNECT_HOOK_CALLER")
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("LIGHTBULB_CONNECT_CLAUDE_HOME", home)
            .env("LIGHTBULB_CONNECT_NO_LAUNCHCTL", "1")
            .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
            .env("LIGHTBULB_CONNECT_DEBUG_MODEL_URL", "http://127.0.0.1:9")
            .env("LIGHTBULB_CONNECT_DIALOG", "")
            .stdin(Stdio::null());
        c
    };
    let run = |exe: &Path, args: &[&str]| cmd(exe, args).output().unwrap();
    let state = home.join(".lightbulb").join("connect");
    let stop = || {
        use std::io::{Read, Write};
        if let Ok(mut s) = lightbulb::os::ipc::connect_blocking(&state.join("sock")) {
            let _ = writeln!(s, r#"{{"id":1,"op":"shutdown"}}"#);
            let _ = s.read(&mut [0; 64]);
        }
        until(10, "the service ends", || {
            lightbulb::os::ipc::connect_blocking(&state.join("sock")).is_err()
        });
    };
    let o = run(Path::new(OLD), &["setup", "--no-model"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    stop();

    let canon = canonical(home);
    let old = beside(&canon, "lightbulb");
    let swap = |from: &Path, to: &Path| {
        let new = to.with_extension("new");
        std::fs::copy(from, &new).unwrap();
        // Windows can hold a program's file for a moment after it ended.
        until(10, "the old program is replaced", || {
            std::fs::rename(&new, to).is_ok()
        });
    };
    swap(Path::new(bin_exe()), &old);
    #[cfg(windows)]
    swap(
        &Path::new(bin_exe()).with_file_name("bloodlinew.exe"),
        &beside(&canon, "lightbulbw"),
    );
    let service = cmd(&old, &["daemon"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The service's own entry is the last thing setup writes.
    until(90, "it has set itself up", || {
        #[cfg(windows)]
        return task_xml(home).contains("bloodlinew.exe");
        // Elsewhere there is no such entry (Linux) or it stays as it was (macOS): every agent then.
        #[cfg(unix)]
        settings(home)
            .iter()
            .all(|(n, t)| n.ends_with("-backup") || !t.contains("lightbulb/connect/bin/lightbulb"))
    });
    let mcp = &settings(home)[".claude.json"];
    assert!(
        mcp.contains("\"bloodline\"") && !mcp.contains("\"lightbulb\""),
        "{mcp}"
    );
    let hooks = &settings(home)[".claude/settings.json"];
    assert!(
        hooks.contains("bloodline") && !hooks.contains("connect/bin/lightbulb"),
        "{hooks}"
    );
    assert!(canon.is_file());
    stop();
    let _ = { service }.wait();
}

/// `lightbulb update`, the only way on Linux: the old program checks the new release and puts it in its own
/// place, and that one sets the rest up.
#[cfg(target_os = "linux")] // unix only: a Mac's and Windows' releases carry more, see above
#[test]
fn the_old_ones_update_command_ends_in_the_new_one() {
    use ed25519_dalek::{Signer, SigningKey};
    use lightbulb::cli::ASSET;
    use sha2::{Digest, Sha256};
    if nothing_to_upgrade_to() {
        return;
    }
    let (e, rel) = (Env::new(), tempfile::tempdir().unwrap());
    let (home, rel) = (e.home.path(), rel.path());
    agents(home);
    person(&e, OLD, &["setup", "--no-model"]);
    let key = e.identity().key;
    assert_eq!(e.status()["version"], env!("CARGO_PKG_VERSION"));

    // The release, under the old names: that is what the old program takes.
    let program = rel.join("lightbulb");
    std::fs::copy(bin_exe(), &program).unwrap();
    let mut tar = Command::new("tar");
    tar.arg("-C").arg(rel).args(["-czf"]).arg(rel.join(ASSET));
    assert!(tar.arg("lightbulb").status().unwrap().success());
    let signer = SigningKey::from_bytes(&[7; 32]);
    let hex = |b: &[u8]| data_encoding::HEXLOWER.encode(b);
    let sum = hex(&Sha256::digest(std::fs::read(rel.join(ASSET)).unwrap()));
    let sum = format!("{sum}  {ASSET}\n");
    let sig = signer.sign(sum.as_bytes()).to_bytes();
    std::fs::write(rel.join(format!("{ASSET}.sha256")), sum).unwrap();
    std::fs::write(rel.join(format!("{ASSET}.sha256.sig")), sig).unwrap();
    std::fs::write(rel.join("latest"), format!("v{}\n", version())).unwrap();

    let old = beside(&canonical(home), "lightbulb");
    let base = format!("LIGHTBULB_RELEASE_BASE=file://{}", rel.display());
    let key_is = format!(
        "LIGHTBULB_RELEASE_KEY={}",
        hex(signer.verifying_key().as_bytes())
    );
    let argv = ["/usr/bin/env", &base, &key_is, old.to_str().unwrap()];
    let o = e.detached(&[&argv[..], &["update"]].concat(), "");
    assert!(o.status.success(), "{}{}", out(&o), err(&o));

    // One service, the new one, and the same computer to its team.
    assert_eq!(e.status()["version"], version());
    assert_eq!(e.identity().key, key);
    for p in [&old, &canonical(home)] {
        assert_eq!(std::fs::read(p).unwrap(), std::fs::read(bin_exe()).unwrap());
    }
    for (name, text) in settings(home) {
        assert!(
            name.ends_with("-backup") || !text.contains("connect/bin/lightbulb"),
            "{name}: {text}"
        );
    }
}

/// The running job is taken out of launchd before it goes in again, and 0.12.0's, which had another name, for good.
#[cfg(target_os = "macos")] // unix only: there is no launchd on Windows, whose test is below
#[test]
fn the_old_launchd_job_is_booted_out() {
    use std::os::unix::fs::PermissionsExt;
    if nothing_to_upgrade_to() {
        return;
    }
    let e = Env::new();
    person(&e, OLD, &["setup", "--no-model"]);
    let agents = e.home.path().join("Library/LaunchAgents");
    std::fs::write(agents.join("company.thelightbulb.bloodline.plist"), "").unwrap();
    // Stands in for launchctl: it notes each call, and has no job loaded.
    let shim = tempfile::tempdir().unwrap();
    let log = shim.path().join("calls");
    let bin = shim.path().join("launchctl");
    let body = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\n[ \"$1\" != print ]\n",
        log.display()
    );
    std::fs::write(&bin, body).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("PATH={}:/usr/bin:/bin", shim.path().display());
    let setup = || {
        let _ = std::fs::remove_file(&log);
        let env = [
            "/usr/bin/env",
            "-u",
            "LIGHTBULB_CONNECT_NO_LAUNCHCTL",
            "LIGHTBULB_CONNECT_DEBUG_LAUNCHCTL_ANYWHERE=1",
            &path,
        ];
        let argv = [&env[..], &[bin_exe(), "setup", "--no-model"]].concat();
        let o = e.detached(&argv, "");
        assert!(o.status.success(), "{}{}", out(&o), err(&o));
        std::fs::read_to_string(&log).unwrap()
    };
    let calls = setup();
    let at = |what: &str| {
        calls
            .lines()
            .position(|l| l.starts_with(what) && l.contains("company.thelightbulb"))
    };
    for job in ["connect", "bloodline"] {
        let end = format!("/company.thelightbulb.{job}");
        assert!(
            calls
                .lines()
                .any(|l| l.starts_with("bootout") && l.ends_with(&end)),
            "{calls}"
        );
    }
    assert!(at("bootout").unwrap() < at("bootstrap").unwrap(), "{calls}");
    assert!(
        calls.lines().any(
            |l| l.starts_with("bootstrap") && l.ends_with("company.thelightbulb.connect.plist")
        ),
        "{calls}"
    );
    assert!(!agents.join("company.thelightbulb.bloodline.plist").exists());
    assert!(!setup().contains("bootout"), "a second run stops nothing");
}

/// With Task Scheduler itself, in this account's own home: only on a GitHub runner.
#[cfg(windows)]
#[test]
fn the_real_old_task_gives_way_to_the_new_one() {
    if nothing_to_upgrade_to() {
        return;
    }
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        eprintln!("skipped: it would replace this account's own Lightbulb");
        return;
    }
    let run = |exe: &str, args: &[&str]| {
        let mut c = Command::new(exe);
        c.args(args)
            .env_remove("LIGHTBULB_CONNECT_HOME")
            .env("LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS", "1")
            .env("LIGHTBULB_CONNECT_DEBUG_MODEL_URL", "http://127.0.0.1:9")
            .stdin(Stdio::null());
        let o = c.output().unwrap();
        assert!(o.status.success(), "{args:?}: {}{}", out(&o), err(&o));
        o
    };
    let tasks = || {
        let mut c = Command::new(lightbulb::os::system_program("schtasks"));
        let o = c.args(["/Query", "/FO", "CSV", "/NH"]).output().unwrap();
        let mut names: Vec<String> = out(&o)
            .lines()
            .filter_map(|l| l.split('"').nth(1))
            .filter(|n| {
                n.contains("S-1-") && (n.starts_with(r"\Lightbulb") || n.starts_with(r"\Bloodline"))
            })
            .map(|n| n.split(' ').next().unwrap().to_string())
            .collect();
        names.dedup();
        names
    };
    let home = lightbulb::os::passwd_home().unwrap();
    let canon = canonical(&home);
    run(OLD, &["setup", "--no-model"]);
    assert_eq!(tasks(), [r"\Lightbulb"]);
    run(bin_exe(), &["setup", "--no-model"]);
    assert_eq!(tasks(), [r"\Bloodline"]);
    assert!(!beside(&canon, "lightbulbw").exists());
    // The service that runs is the new program, started by the new task.
    let pid = lightbulb::os::proc::lock_holder(&home.join(r".lightbulb\connect")).unwrap();
    let serves = lightbulb::os::process(pid).unwrap();
    let resolve = |p: &Path| lightbulb::os::resolve(p).unwrap();
    assert_eq!(resolve(&serves.executable), resolve(&canon));
    run(beside(&canon, "lightbulb").to_str().unwrap(), &["who"]);
    run(canon.to_str().unwrap(), &["setup", "--remove"]);
    assert!(tasks().is_empty());
}
