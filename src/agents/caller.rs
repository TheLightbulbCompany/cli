//! Which agent ran this hook. The hook's ancestors are walked past shells to the first
//! real program; that program must be the agent the hook was configured for.

use crate::os::{self, Process};
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub enum CallerError {
    /// The first program above the hook is not the named agent.
    NotThatAgent,
    Lookup(String),
}

const SKIPPED: [&str; 6] = ["sh", "bash", "zsh", "fish", "dash", "env"];
/// Windows' own shells, and the programs that only hold a console for one.
const SKIPPED_ON_WINDOWS: [&str; 6] = [
    "cmd",
    "powershell",
    "pwsh",
    "conhost",
    "openconsole",
    "winpty",
];

fn skipped(path: &Path) -> bool {
    skipped_as(path, os::WINDOWS)
}

fn skipped_as(path: &Path, windows: bool) -> bool {
    if windows {
        let name = &*names(path).0;
        return SKIPPED.contains(&name) || SKIPPED_ON_WINDOWS.contains(&name);
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| SKIPPED.contains(&n))
}

/// A Windows path's file name without `.exe`, and the whole path with `/` for `\`, both
/// lowercase (Windows ignores case). What follows `.exe` goes too: a program that updates itself
/// while it runs is renamed aside (`claude.exe.old.1`) and is still that program.
fn names(path: &Path) -> (String, String) {
    let full = path.to_string_lossy().replace('\\', "/").to_lowercase();
    let file = full.rsplit('/').next().unwrap_or_default();
    let name = file.split(".exe").next().unwrap_or_default().to_string();
    (name, full)
}

/// The agent an executable is, by file name or install path.
pub fn classify(path: &Path) -> Option<&'static str> {
    classify_as(path, os::WINDOWS)
}

fn classify_as(path: &Path, windows: bool) -> Option<&'static str> {
    if windows {
        let (name, full) = names(path);
        // Grok also installs itself under these two names; elsewhere `agent.exe` is anyone's.
        if matches!(&*name, "agent" | "gork") && full.contains("/.grok/bin/") {
            return Some("grok");
        }
        return agent_named(&name, &full);
    }
    agent_named(path.file_name()?.to_str()?, &path.to_string_lossy())
}

/// The agent of a file name and the path it is in.
fn agent_named(name: &str, full: &str) -> Option<&'static str> {
    match name {
        // The npm install's native binary is `.../claude-code/bin/claude.exe`, on Linux too.
        "claude" | "claude.exe" => Some("claude"),
        "codex" => Some("codex"),
        "cursor-agent" => Some("cursor"),
        "grok" | "grok-native" => Some("grok"),
        // Spark's helper that wraps its brain's shell commands (11 bytes, fits Linux's `comm`).
        "spark-agent" => Some("spark"),
        // The npm install's native binary is `.../opencode-ai/bin/opencode.exe`, on macOS too.
        // Scoop has version 2 beside the first as `opencode2`.
        // Version 2 runs shell commands in `opencode-pty`, which outlives the server that began it.
        "opencode" | "opencode.exe" | "opencode2" | "opencode-pty" => Some("opencode"),
        // Cursor's CLI runs as `.../cursor-agent/versions/<v>/node`; Homebrew and Scoop keep it in
        // `.../cursor-cli/<v>/`.
        "node" if full.contains("/cursor-agent/") || full.contains("/cursor-cli/") => {
            Some("cursor")
        }
        // The Agent SDK's bundled CLI, run by Spark's brain.
        "node" if full.contains("/claude-agent-sdk/") => Some("claude"),
        // Claude's native binary is named by its version: `.../claude/versions/2.1.307`.
        _ if full.contains("/claude/versions/") => Some("claude"),
        _ if full.contains("/app-server-daemon/") => Some("codex"),
        _ => download_named(name),
    }
}

/// The agent of a program under the name of its download (`codex-x86_64-pc-windows-msvc`,
/// `grok-macos-aarch64`): the plain name is then only a link to it. By its start, since Linux's
/// `comm` keeps 15 letters. Only names seen in the tools' own releases, installers and packages.
fn download_named(name: &str) -> Option<&'static str> {
    let starts = |all: &[&str]| all.iter().any(|s| name.starts_with(s));
    // What follows `s` is a version.
    let version = |s| {
        let rest = name.strip_prefix(s);
        rest.is_some_and(|r: &str| r.starts_with(|c: char| c.is_ascii_digit()))
    };
    let codex = [
        "codex-x86_64",
        "codex-aarch64",
        "codex-command-r",
        "codex-app-serve",
        "codex-exec-serv",
        "codex-code-mode",
    ];
    if starts(&codex) {
        return Some("codex");
    }
    // `grok-thin` starts Grok in its sandbox on Windows. Homebrew's Grok is `agent-host-<version>-…`.
    let grok = starts(&["grok-macos-", "grok-linux-", "grok-windows-"]) || name == "grok-thin";
    (grok || version("grok-") || version("agent-host-")).then_some("grok")
}

/// The process of `agent` that ran this hook.
pub fn identify(agent: &str) -> Result<Process, CallerError> {
    identify_in(agent, &ancestors()?)
}

/// The agent process above this one, whichever agent it is (the MCP server's caller).
pub fn identify_any() -> Result<Process, CallerError> {
    first_program(&ancestors()?)
        .filter(|p| classify(&p.executable).is_some())
        .cloned()
        .ok_or(CallerError::NotThatAgent)
}

/// Whether the walk up from here ended at a real program that is not an agent, and not at
/// pid 1 (a detached command reparented to launchd shows nothing about who started it; on
/// Windows its parent is gone, which the walk gives as pid 0) or a failed lookup. Only then is
/// a person at a terminal the likely caller.
// ponytail: this gate stops accidents, not a hostile agent (same-uid ceiling: it can detach,
// rename a wrapper, or edit this binary's environment).
pub fn walked_to_a_person() -> bool {
    reaches_a_person(ancestors_from(std::process::id()).skip(1))
}

/// `walked_to_a_person` over a given walk, nearest first.
fn reaches_a_person(walk: impl Iterator<Item = Result<(Process, bool), CallerError>>) -> bool {
    for step in walk {
        let Ok((p, agent)) = step else { return false };
        if agent || p.pid <= 1 {
            return false;
        }
        if !skipped(&p.executable) {
            return true;
        }
    }
    false
}

/// This process's ancestors, nearest first, up to and including the first non-shell.
fn ancestors() -> Result<Vec<Process>, CallerError> {
    let mut chain = vec![];
    for step in ancestors_from(std::process::id()).skip(1) {
        let (p, _) = step?;
        let done = !skipped(&p.executable);
        chain.push(p);
        if done {
            break;
        }
    }
    Ok(chain)
}

/// `pid`, then each of its ancestors up to pid 1, nearest first, each with whether it is an
/// agent. A failed lookup ends the walk. In debug builds the process `CALLER_ENV` pins is an
/// agent too.
pub fn ancestors_from(pid: u32) -> impl Iterator<Item = Result<(Process, bool), CallerError>> {
    ancestors_pinned(pid, crate::hook::pinned_caller().and_then(Result::ok))
}

/// `ancestors_from`, with `pinned` (pid + birth) the process that counts as an agent.
pub(crate) fn ancestors_pinned(
    pid: u32,
    pinned: Option<Process>,
) -> impl Iterator<Item = Result<(Process, bool), CallerError>> {
    let mut next = Some(os::process(pid));
    std::iter::from_fn(move || {
        let p = match next.take()? {
            Ok(p) => p,
            Err(e) => return Some(Err(CallerError::Lookup(e.to_string()))),
        };
        if is_wsl(&p.executable, os::WINDOWS) {
            return Some(Err(CallerError::Lookup("started from Linux (WSL)".into())));
        }
        if p.pid > 1 {
            next = Some(os::parent_of(&p).and_then(above));
        }
        let agent = classify(&p.executable).is_some()
            || pinned
                .as_ref()
                .is_some_and(|a| a.pid == p.pid && a.birth_micros == p.birth_micros);
        Some(Ok((p, agent)))
    })
}

/// The parent `os::parent_of` gave, unless the chain ends at an id that a later process has and
/// that process is an agent: after a clock set back an agent looks later than what it started.
fn above((parent, instead): (Process, Option<PathBuf>)) -> crate::Result<Process> {
    match instead.as_deref().and_then(classify) {
        Some(agent) => Err(format!("a later {agent} has its parent's id").into()),
        None => Ok(parent),
    }
}

/// Whether a Windows program carries over what Linux (WSL) starts: who asked is on that side,
/// where nothing here can see whether it was an agent. (`os::process` refuses a distribution's own
/// launcher, `ubuntu.exe`, which no name list can cover.)
fn is_wsl(path: &Path, windows: bool) -> bool {
    let (name, full) = names(path);
    windows
        && (matches!(&*name, "wsl" | "wslg" | "wslhost" | "wslrelay")
            || full.ends_with("/system32/bash.exe"))
}

/// Whether `path` is Cursor: its CLI (`classify`) or the editor app and its helpers.
pub fn is_cursor(path: &Path) -> bool {
    is_cursor_as(path, os::WINDOWS)
}

fn is_cursor_as(path: &Path, windows: bool) -> bool {
    classify_as(path, windows) == Some("cursor")
        || if windows {
            names(path).0 == "cursor"
        } else {
            path.to_string_lossy().contains("/Cursor.app/")
        }
}

/// Whether the program that ran this hook is Cursor, which also runs `~/.claude/settings.json`
/// hooks: the first program above it, or (debug builds) the process `CALLER_ENV` pins.
pub fn fired_by_cursor() -> bool {
    let first = match crate::hook::pinned_caller() {
        Some(pinned) => pinned.ok().and_then(|p| os::process(p.pid).ok()),
        None => ancestors().ok().and_then(|a| first_program(&a).cloned()),
    };
    first.is_some_and(|p| is_cursor(&p.executable))
}

fn first_program(ancestors: &[Process]) -> Option<&Process> {
    ancestors.iter().find(|p| !skipped(&p.executable))
}

/// `identify` over a given ancestor list, nearest first.
pub fn identify_in(agent: &str, ancestors: &[Process]) -> Result<Process, CallerError> {
    first_program(ancestors)
        .filter(|p| classify(&p.executable) == Some(agent))
        .cloned()
        .ok_or(CallerError::NotThatAgent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, exe: &str) -> Process {
        Process {
            pid,
            birth_micros: pid.into(),
            executable: PathBuf::from(exe),
        }
    }

    #[cfg(unix)] // unix only: Mac paths; Windows' are in `cursor_is_its_cli_or_its_app_on_windows`
    #[test]
    fn cursor_is_its_cli_or_its_app() {
        for path in [
            "/Users/u/.local/bin/cursor-agent",
            "/Users/u/.local/share/cursor-agent/versions/x/node",
            "/Applications/Cursor.app/Contents/MacOS/Cursor",
            "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper (Plugin).app/Contents/MacOS/Cursor Helper (Plugin)",
        ] {
            assert!(is_cursor(Path::new(path)), "{path}");
        }
        for path in [
            "/Users/u/.local/bin/claude",
            "/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal",
        ] {
            assert!(!is_cursor(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn classify_table() {
        for (path, agent) in [
            ("/opt/homebrew/bin/claude", Some("claude")),
            (
                "/Users/u/.local/share/claude/versions/2.1.307",
                Some("claude"),
            ),
            ("/usr/local/bin/codex", Some("codex")),
            (
                "/Users/u/.codex/app-server-daemon/bin/codex-app-server",
                Some("codex"),
            ),
            ("/Users/u/.local/bin/cursor-agent", Some("cursor")),
            (
                "/Users/u/.local/share/cursor-agent/versions/2026.10.1/node",
                Some("cursor"),
            ),
            ("/usr/local/bin/node", None),
            ("/Users/u/.grok/bin/grok", Some("grok")),
            ("/Users/u/.grok/bin/grok-native", Some("grok")),
            (
                "/opt/homebrew/lib/node_modules/opencode-ai/bin/opencode.exe",
                Some("opencode"),
            ),
            ("/Users/u/.opencode/bin/opencode", Some("opencode")),
            ("/Applications/Spark.app/Contents/Helpers/spark-agent", Some("spark")),
            (
                "/Applications/Spark.app/Contents/Resources/app/node_modules/@anthropic-ai/claude-agent-sdk/vendor/node",
                Some("claude"),
            ),
            ("/Applications/Spark.app/Contents/MacOS/Spark", None),
            ("/bin/zsh", None),
            ("/usr/bin/python3", None),
            ("/Applications/Cursor.app/Contents/MacOS/Cursor", None),
        ] {
            assert_eq!(classify(Path::new(path)), agent, "{path}");
        }
    }

    /// A download keeps its build's name, and what a package manager calls by the plain name is
    /// often a link to it. Seen in OpenAI's releases, x.ai's installers and Homebrew's casks.
    #[test]
    fn a_build_under_its_downloads_name_is_its_agent() {
        for (name, agent) in [
            ("codex-aarch64-apple-darwin", Some("codex")),
            ("codex-x86_64-apple-darwin", Some("codex")),
            ("codex-x86_64-unknown-linux-musl", Some("codex")),
            ("codex-aarch64-unknown-linux-musl", Some("codex")),
            // As Linux' `comm` cuts them.
            ("codex-aarch64-u", Some("codex")),
            ("codex-x86_64-un", Some("codex")),
            ("codex-command-runner", Some("codex")),
            ("codex-command-r", Some("codex")),
            ("codex-app-server-aarch64-apple-darwin", Some("codex")),
            ("codex-exec-server-x86_64-unknown-linux-musl", Some("codex")),
            ("codex-code-mode-host-aarch64-apple-darwin", Some("codex")),
            ("codex-app-serve", Some("codex")),
            ("opencode-pty", Some("opencode")),
            ("grok-macos-aarch64", Some("grok")),
            ("grok-linux-x86_64", Some("grok")),
            ("grok-linux-x86_", Some("grok")),
            ("grok-1.0.67", Some("grok")),
            ("agent-host-2.0.25-macos-aarch64", Some("grok")),
            ("agent-host-2.0.", Some("grok")),
            ("codex-notes", None),
            ("codexbar", None),
            ("grok-notes", None),
            ("ngrok", None),
            ("agent-host", None),
        ] {
            let path = format!("/x/{name}");
            assert_eq!(classify_as(Path::new(&path), false), agent, "{path}");
            let path = format!(r"C:\x\{name}.exe");
            assert_eq!(classify_as(Path::new(&path), true), agent, "{path}");
        }
        let brew = "/opt/homebrew/Caskroom/cursor-cli/2026.12.15-99da7c2/dist-package/node";
        assert_eq!(classify(Path::new(brew)), Some("cursor"));
    }

    /// Every agent by its Windows path, on any system.
    #[test]
    fn classify_table_on_windows() {
        for (path, agent) in [
            (r"C:\Users\a\.local\bin\claude.exe", Some("claude")),
            (r"C:\x\CLAUDE.EXE", Some("claude")),
            (r"C:\Users\a\.local\bin\claude.exe.old.1766", Some("claude")),
            (r"C:\Users\a\.codex\x\codex.exe", Some("codex")),
            (
                r"C:\Users\a\AppData\Local\cursor-agent\versions\1\node.exe",
                Some("cursor"),
            ),
            // winget's, which `codex` there only links to.
            (
                r"C:\Users\a\AppData\Local\Microsoft\WinGet\Packages\OpenAI.Codex_x\codex-x86_64-pc-windows-msvc.exe",
                Some("codex"),
            ),
            (r"C:\x\codex-aarch64-pc-windows-msvc.exe", Some("codex")),
            (r"C:\x\codex-command-runner.exe", Some("codex")),
            (r"C:\x\codex-notes.exe", None),
            // Scoop's.
            (
                r"C:\Users\a\scoop\apps\cursor-cli\2026.12.15-99da7c2\node.exe",
                Some("cursor"),
            ),
            (r"C:\x\grok-1.0.116-windows-x86_64.exe", Some("grok")),
            (r"C:\Users\a\.grok\bin\grok-thin.exe", Some("grok")),
            (r"C:\x\opencode2.exe", Some("opencode")),
            (r"C:\Users\a\.grok\bin\grok.exe", Some("grok")),
            (r"C:\Users\a\.grok\bin\agent.exe", Some("grok")),
            (r"C:\Users\a\.grok\bin\gork.exe", Some("grok")),
            (r"C:\x\opencode.exe", Some("opencode")),
            (
                r"C:\Program Files\Spark\resources\spark-agent.exe",
                Some("spark"),
            ),
            (
                r"C:\x\node_modules\@anthropic-ai\claude-agent-sdk\node.exe",
                Some("claude"),
            ),
            (r"C:\Program Files\nodejs\node.exe", None),
            (r"C:\x\agent.exe", None),
            (r"C:\Windows\explorer.exe", None),
            (r"C:\Users\a\AppData\Local\Programs\cursor\Cursor.exe", None),
            // The end of a chain.
            ("", None),
        ] {
            assert_eq!(classify_as(Path::new(path), true), agent, "{path}");
        }
        // Only Windows reads a path so.
        assert_eq!(classify_as(Path::new("/x/CLAUDE.EXE"), false), None);
        assert_eq!(classify_as(Path::new("/x/.grok/bin/agent"), false), None);
    }

    #[test]
    fn windows_shells_are_skipped() {
        for name in [
            "cmd",
            "powershell",
            "pwsh",
            "conhost",
            "openconsole",
            "winpty",
            "sh",
            "bash",
            "zsh",
            "dash",
            "env",
        ] {
            for file in [
                format!(r"C:\x y\{name}.exe"),
                format!(r"C:\x y\{}.EXE", name.to_uppercase()),
            ] {
                assert!(skipped_as(Path::new(&file), true), "{file}");
            }
        }
        for file in ["WindowsTerminal.exe", "Code.exe", ""] {
            assert!(!skipped_as(Path::new(file), true), "{file}");
        }
        assert!(!skipped_as(Path::new("/bin/cmd"), false));
        assert!(!skipped_as(Path::new("/bin/BASH"), false));
    }

    #[test]
    fn cursor_is_its_cli_or_its_app_on_windows() {
        for path in [
            r"C:\Users\a\AppData\Local\Programs\Cursor\Cursor.exe",
            r"C:\Users\a\AppData\Local\cursor-agent\versions\1\node.exe",
        ] {
            assert!(is_cursor_as(Path::new(path), true), "{path}");
        }
        for path in [
            r"C:\Users\a\.local\bin\claude.exe",
            r"C:\x\WindowsTerminal.exe",
        ] {
            assert!(!is_cursor_as(Path::new(path), true), "{path}");
        }
    }

    #[test]
    fn a_later_agent_with_the_parents_id_is_no_end() {
        let end = || p(0, "");
        assert!(above((end(), Some("/x/claude".into()))).is_err());
        assert_eq!(above((end(), Some("/x/cargo".into()))).unwrap(), end());
        assert_eq!(above((end(), None)).unwrap(), end());
        assert_eq!(above((p(9, "/x/claude"), None)).unwrap().pid, 9);
    }

    #[test]
    fn what_wsl_carries_over_is_no_persons() {
        for path in [
            r"C:\Program Files\WSL\wsl.exe",
            r"C:\Program Files\WSL\wslg.exe",
            r"C:\Windows\System32\wslhost.exe",
            r"C:\WINDOWS\system32\bash.exe",
        ] {
            assert!(is_wsl(Path::new(path), true), "{path}");
        }
        assert!(!is_wsl(
            Path::new(r"C:\Program Files\Git\usr\bin\bash.exe"),
            true
        ));
        assert!(!is_wsl(Path::new("/x/wsl"), false));
    }

    #[test]
    fn only_a_program_above_the_shells_is_a_person() {
        let step = |pid, exe| Ok((p(pid, exe), false));
        let failed = || Err(CallerError::Lookup("refused".into()));
        let person =
            |walk: Vec<Result<(Process, bool), CallerError>>| reaches_a_person(walk.into_iter());
        assert!(person(vec![step(10, "/bin/bash"), step(11, "/x/Terminal")]));
        // Only shells, and then the end: nothing says who started them.
        for end in [0, 1] {
            assert!(!person(vec![step(10, "/bin/bash"), step(end, "")]));
        }
        assert!(!person(vec![step(10, "/bin/bash")]));
        assert!(!person(vec![step(10, "/bin/bash"), failed()]));
        assert!(!person(vec![failed()]));
        assert!(!person(vec![Ok((p(10, "/x/claude"), true))]));
    }

    #[test]
    fn identify_in_skips_shells_and_stops_at_the_first_program() {
        let chain = [
            p(10, "/bin/sh"),
            p(11, "/usr/bin/env"),
            p(12, "/opt/homebrew/bin/fish"),
            p(13, "/Users/u/.grok/bin/grok"),
            p(14, "/opt/homebrew/bin/claude"),
        ];
        assert_eq!(identify_in("grok", &chain), Ok(chain[3].clone()));
        assert_eq!(
            identify_in("claude", &chain),
            Err(CallerError::NotThatAgent)
        );
        // The first program is not an agent: stop there, never look past it.
        let chain = [p(10, "/bin/bash"), p(11, "/usr/bin/make"), p(12, "/x/grok")];
        assert_eq!(identify_in("grok", &chain), Err(CallerError::NotThatAgent));
        assert_eq!(
            identify_in("grok", &[p(1, "/bin/zsh")]),
            Err(CallerError::NotThatAgent)
        );
    }

    #[test]
    fn identify_refuses_a_hook_run_under_the_wrong_agent() {
        // Run by hand from a shell inside a Claude session, asked for grok.
        let chain = [
            p(20, "/bin/zsh"),
            p(21, "/Users/u/.local/share/claude/versions/2.1.307"),
        ];
        assert_eq!(identify_in("grok", &chain), Err(CallerError::NotThatAgent));
        assert_eq!(identify_in("claude", &chain), Ok(chain[1].clone()));
    }

    #[test]
    fn identify_accepts_opencode_and_refuses_it_for_another_agent() {
        let chain = [
            p(40, "/bin/zsh"),
            p(
                41,
                "/opt/homebrew/lib/node_modules/opencode-ai/bin/opencode.exe",
            ),
        ];
        assert_eq!(identify_in("opencode", &chain), Ok(chain[1].clone()));
        assert_eq!(identify_in("grok", &chain), Err(CallerError::NotThatAgent));
        let claude = [p(50, "/opt/homebrew/bin/claude")];
        assert_eq!(
            identify_in("opencode", &claude),
            Err(CallerError::NotThatAgent)
        );
    }

    #[test]
    fn identify_accepts_cursor_node_binary_path() {
        let chain = [p(30, "/Users/u/.local/share/cursor-agent/versions/x/node")];
        assert_eq!(identify_in("cursor", &chain), Ok(chain[0].clone()));
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn identify_walks_the_real_tree() {
        // The test runner is no agent.
        assert_eq!(identify("grok"), Err(CallerError::NotThatAgent));
        assert_eq!(identify_any(), Err(CallerError::NotThatAgent));
    }

    #[test]
    fn the_npm_claude_binary_is_claude() {
        let npm = "/usr/local/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe";
        assert_eq!(classify(Path::new(npm)), Some("claude"));
    }
}

/// Git Bash, which Claude Code uses on Windows: its programs replace each other without `exec`,
/// so a Windows parent can be gone while the agent above it still runs.
#[cfg(all(test, windows))]
mod git_bash {
    use super::*;
    use crate::daemon::net_ops::person_only;
    use std::process::Command;
    use std::time::{Duration, Instant};

    const GIT: &str = r"C:\Program Files\Git";

    #[test]
    #[ignore = "a helper the tests below run as an agent: runs LB_BASH in Git Bash"]
    fn runs_bash() {
        let _ = Command::new(format!(r"{GIT}\bin\bash.exe"))
            .args(["-c", &std::env::var("LB_BASH").unwrap()])
            .status();
    }

    #[test]
    #[ignore = "a helper the tests below run: writes its pid to LB_PID, sleeps"]
    fn sleeper() {
        let to = PathBuf::from(std::env::var("LB_PID").unwrap());
        std::fs::write(to.with_extension("new"), std::process::id().to_string()).unwrap();
        std::fs::rename(to.with_extension("new"), &to).unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    /// The command line of the ignored test `name` of this binary, for bash.
    fn helper(name: &str) -> String {
        let me = std::env::current_exe().unwrap();
        let me = me.display().to_string().replace('\\', "/");
        format!("'{me}' --exact agents::caller::git_bash::{name} --ignored --nocapture")
    }

    /// Starts `c`, which somewhere starts `sleeper`; whether that passes as a person, and its
    /// whole chain with Git's own table of its processes.
    fn asked(c: &mut Command, dir: &Path) -> (bool, String) {
        let file = dir.join("pid");
        let _ = std::fs::remove_file(&file);
        let mut top = c.env("LB_PID", &file).spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        let pid: u32 = loop {
            if let Ok(t) = std::fs::read_to_string(&file) {
                break t.parse().unwrap();
            }
            assert!(Instant::now() < until, "{c:?} started no sleeper");
            std::thread::sleep(Duration::from_millis(50));
        };
        let person = person_only(pid);
        let mut said = String::new();
        for step in ancestors_from(pid) {
            said += &match step {
                Ok((p, agent)) => format!(
                    "  {} {} {} agent={agent}\n",
                    p.pid,
                    p.executable.display(),
                    p.birth_micros
                ),
                Err(e) => format!("  {e:?}\n"),
            };
        }
        let ps = Command::new(format!(r"{GIT}\usr\bin\ps.exe"))
            .arg("-a")
            .output();
        said += &String::from_utf8_lossy(&ps.unwrap().stdout);
        for pid in [pid, top.id()] {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .output();
        }
        top.wait().unwrap();
        (person, said)
    }

    /// `asked` of the bash command `line`, run by a program called `name`.
    fn under(name: &str, line: &str) -> (bool, String) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(name);
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        std::fs::write(dir.path().join("x.sh"), helper("sleeper") + "\necho end\n").unwrap();
        let mut c = Command::new(&exe);
        c.args(["--exact", "agents::caller::git_bash::runs_bash"])
            .args(["--ignored", "--nocapture"])
            .env("LB_BASH", line)
            .current_dir(dir.path());
        asked(&mut c, dir.path())
    }

    fn forms() -> Vec<String> {
        let s = helper("sleeper");
        vec![
            s.clone(),
            format!("eval \"{s}\" < /dev/null && pwd -P"),
            "bash x.sh".into(),
            "bash x.sh; echo end".into(),
            format!("env A=1 {s}"),
            format!("timeout 10 {s}"),
            format!("env A=1 timeout 10 bash -c \"{s}; echo end\""),
            format!("({s}) | cat"),
            format!("nohup {s}"),
            format!("exec {s}"),
        ]
    }

    #[test]
    fn an_agent_in_git_bash_is_no_person() {
        let mut passed = vec![];
        for line in forms() {
            let (person, chain) = under("claude.exe", &line);
            println!("claude.exe: {line}\n person={person}\n{chain}");
            if person {
                passed.push(line);
            }
        }
        assert!(passed.is_empty(), "these pass as a person: {passed:#?}");
    }

    /// What that costs a person: Git Bash's own window, and a shell started by a shell.
    #[test]
    fn a_person_in_git_bash() {
        let line = helper("sleeper");
        let (person, chain) = under("terminal.exe", &line);
        assert!(person, "{chain}");
        let (person, chain) = under("terminal.exe", "bash x.sh; echo end");
        assert!(!person, "{chain}");
        let dir = tempfile::tempdir().unwrap();
        let mut c = Command::new(format!(r"{GIT}\usr\bin\mintty.exe"));
        c.args(["-e", "/usr/bin/bash", "-l", "-c", &(line + "; echo end")]);
        let (person, chain) = asked(&mut c, dir.path());
        assert!(!person, "{chain}");
    }
}
