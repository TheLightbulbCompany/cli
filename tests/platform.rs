//! What differs between systems lives in `src/os`, and no test is closed to Windows in silence.
//! Reads the source, so it holds for every system whichever one runs it.

use std::path::Path;

/// Platform words that product code may hold only in `ALLOWED`: elsewhere it asks `os::`.
const WORDS: &[&str] = &[
    "target_os",
    "target_family",
    "libc::",
    "windows_sys::",
    "std::os::",
    "/bin/sh",
];
/// The system layer, the windowless starter, and the identity file's Keychain code.
const ALLOWED: &[&str] = &["src/os/", "src/bin/lightbulbw.rs", "src/identity.rs"];
/// Compiled on one system only, whole: a test there needs no reason of its own.
const ONE_SYSTEM: &[&str] = &["src/os/unix.rs", "src/os/macos.rs", "src/os/linux.rs"];
/// The only test file that may be closed to Windows as a whole.
const CLOSED: &str = "tests/perf.rs";
/// Why a test does not run on Windows, beside the attribute that closes it.
const REASON: &str = "unix only: ";
const MARKER: &str = concat!("windows", ": task");

/// Whether `line` is an attribute that leaves its item out on Windows.
fn closes(line: &str) -> bool {
    let line = line.split(" //").next().unwrap();
    let attribute = line.starts_with("#[cfg(") || line.starts_with("#![cfg(");
    let other = ["unix", "target_os"].iter().any(|w| line.contains(w));
    attribute
        && (line.contains("not(windows)")
            || other && !line.contains("windows") && !line.contains("not("))
}

/// Whether `line` asks for a system by name in a `cfg`.
fn asks(line: &str) -> bool {
    line.contains("cfg")
        && ["(windows", "(unix", " windows", " unix"]
            .iter()
            .any(|w| line.contains(w))
}

fn has_reason(line: &str) -> bool {
    (line.split_once(REASON)).is_some_and(|(_, why)| why.trim().len() >= 10)
}

/// What is wrong in the file `path` (`src/…` or `tests/…`, with `/`), by line.
fn faults(path: &str, text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = vec![];
    let mut fault = |n: usize, why: &str| found.push(format!("{path}:{}: {why}", n + 1));
    let free = ALLOWED.iter().any(|a| path.starts_with(a));
    let product = path.starts_with("src/") && !path.ends_with("/tests.rs") && !free;
    // The last line of the `cfg(test)` item around this one, as rustfmt closes it: at its indent.
    let mut test_until = None;
    // The attributes and comments just above this line.
    let mut above: Vec<&str> = vec![];
    for (n, line) in lines.iter().enumerate() {
        let code = line.trim_start();
        let indent = &line[..line.len() - code.len()];
        if code.contains(MARKER) {
            fault(n, "a test or a function left for later");
        }
        if code.starts_with("#![") && closes(code) && (path != CLOSED || !has_reason(code)) {
            fault(n, "a whole test file closed to Windows");
        }
        if code.starts_with("#[cfg(test") || code.starts_with("#[cfg(all(test") {
            let after = &lines[n + 1..];
            // A module's text may hold lines of another language at any indent: only its brace.
            let module = (after.iter().map(|l| l.trim_start()))
                .find(|l| !l.starts_with("#["))
                .is_some_and(|l| l.starts_with("mod "));
            let end = after.iter().position(|l| {
                (l.strip_prefix(indent)).is_some_and(|l| {
                    let last = !l.starts_with([' ', '#', '/']) && l.ends_with([';', '}']);
                    l.starts_with('}') || last && !module
                })
            });
            test_until = Some(end.map_or(lines.len(), |e| n + 1 + e)).max(test_until);
        }
        let in_test = test_until.is_some_and(|end| n <= end);
        if product && !in_test && !code.starts_with("//") {
            if let Some(w) = WORDS.iter().find(|w| code.contains(**w)) {
                fault(n, &format!("`{w}` outside src/os"));
            } else if asks(code) {
                fault(n, "a system's `cfg` outside src/os");
            }
        }
        if code.starts_with("#[ignore") && !code.contains(" = ") {
            fault(n, "an ignored test that does not say why");
        }
        if code.contains("cfg!(") && lines.get(n + 1).is_some_and(|l| l.trim() == "return;") {
            fault(n, "a test that returns before it checks anything");
        }
        if code.starts_with("#[") || code.starts_with("//") {
            above.push(code);
            continue;
        }
        let test = above
            .iter()
            .any(|a| a.starts_with("#[test]") || a.starts_with("#[tokio::test"));
        let module = code.starts_with("mod ") && !free;
        let closed = above.iter().any(|a| closes(a));
        let silent = closed && !above.iter().any(|a| has_reason(a));
        if (test || module) && silent && !ONE_SYSTEM.contains(&path) {
            fault(n, "closed to Windows with no `// unix only: <why>`");
        }
        above.clear();
    }
    found
}

/// Every `.rs` file under `dir`, by its path from the repository with `/`, and its text.
fn sources(root: &Path, dir: &Path, all: &mut Vec<(String, String)>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            sources(root, &p, all);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let from_root = p.strip_prefix(root).unwrap().to_str().unwrap();
            let name = from_root.replace(std::path::MAIN_SEPARATOR, "/");
            all.push((name, std::fs::read_to_string(&p).unwrap()));
        }
    }
}

#[test]
fn platform_code_stays_in_the_os_layer() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut all = vec![];
    for dir in ["src", "tests"] {
        sources(root, &root.join(dir), &mut all);
    }
    for known in ["src/os/windows/mod.rs", "tests/common/mod.rs", CLOSED] {
        assert!(all.iter().any(|(p, _)| p == known), "{known} was not read");
    }
    let found: Vec<_> = all.iter().flat_map(|(p, text)| faults(p, text)).collect();
    assert!(found.is_empty(), "\n{}\n", found.join("\n"));
}

/// The check above sees what it is for, with either line end.
#[test]
fn each_fault_is_seen() {
    let (src, test) = ("src/x.rs", "tests/x.rs");
    let closed = "#[cfg(unix)]\n#[test]\nfn f() {}\n";
    for (path, text) in [
        (src, "#[cfg(windows)]\nfn f() {}\n"),
        (src, "fn f() { if cfg!(unix) {} }\n"),
        (
            src,
            "#[cfg(any(target_arch = \"x86\", windows))]\nfn f() {}\n",
        ),
        (src, "fn f() { libc::getpid(); }\n"),
        (src, "#[cfg(test)]\nmod tests {\n}\nuse std::os::unix;\n"),
        (src, "#[cfg(test)]\nuse a::b;\nuse std::os::unix;\n"),
        (test, closed),
        (
            test,
            "#[test]\n#[cfg(target_os = \"macos\")] // unix only: no\nfn f() {}\n",
        ),
        (test, "#[cfg(not(windows))]\nmod all {\n}\n"),
        (
            test,
            "#![cfg(unix)] // unix only: there are no signals on Windows\n",
        ),
        (CLOSED, "#![cfg(unix)]\n"),
        (test, "#[test]\n#[ignore]\nfn f() {}\n"),
        (
            test,
            "#[test]\nfn f() {\n    if cfg!(windows) {\n        return;\n    }\n}\n",
        ),
        (test, concat!("// windows", ": task 9\n")),
        ("src/os/mod.rs", closed),
        (
            "src/os/mod.rs",
            "#[cfg(unix)] // not(windows)\n#[test]\nfn f() {}\n",
        ),
    ] {
        for text in [text.to_string(), text.replace('\n', "\r\n")] {
            assert_eq!(faults(path, &text).len(), 1, "{path}: {text}");
        }
    }
    for (path, text) in [
        (
            src,
            "#[cfg(test)]\nmod tests {\n    #[cfg(unix)]\n    use std::os::unix;\n}\n",
        ),
        ("src/os/mod.rs", "#[cfg(windows)]\nmod windows;\n"),
        ("src/os/unix.rs", closed),
        (
            test,
            "#[cfg(unix)] // unix only: there are no signals on Windows\n#[test]\nfn f() {}\n",
        ),
        (
            test,
            "#[cfg(any(target_os = \"macos\", windows))]\n#[test]\nfn f() {}\n",
        ),
        (
            test,
            "#[cfg(not(target_os = \"linux\"))]\n#[test]\nfn f() {}\n",
        ),
        (
            CLOSED,
            "#![cfg(unix)] // unix only: it measures the Unix builds\n",
        ),
    ] {
        assert_eq!(faults(path, text), [""; 0], "{path}: {text}");
    }
}
