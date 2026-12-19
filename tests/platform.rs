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
    "os::unix",
    "os::windows",
    "os::fd",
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

/// `text` by line, each attribute as one line (its comments last), with `//` for the lines it took.
fn joined(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    for n in 0..lines.len() {
        if !lines[n].trim_start().starts_with("#[") && !lines[n].starts_with("#![") {
            continue;
        }
        let (mut code, mut notes) = (String::new(), String::new());
        for m in n..lines.len() {
            let line = format!(" {}", lines[m]);
            let (c, note) = line.split_once(" //").unwrap_or((&line, ""));
            code += if m == n { &c[1..] } else { c.trim() };
            notes += note;
            if code.matches('[').count() == code.matches(']').count() {
                lines[n] = format!("{code} //{notes}");
                lines[n + 1..=m].fill("//".into());
                break;
            }
        }
    }
    lines
}

/// What stands between the commas of `list`, not those inside brackets.
fn parts(list: &str) -> Vec<&str> {
    let mut depth = 0;
    let all = list.split(|c| {
        depth += i32::from(c == '(') - i32::from(c == ')');
        c == ',' && depth == 0
    });
    all.map(str::trim).filter(|p| !p.is_empty()).collect()
}

/// A `cfg` predicate on Windows: 1 holds, -1 does not, 0 depends on something else.
fn on_windows(predicate: &str) -> i32 {
    if let Some((of, list)) = (predicate.strip_suffix(')')).and_then(|p| p.split_once('(')) {
        let each = parts(list).into_iter().map(on_windows);
        return match of {
            "not" => -each.sum::<i32>(),
            "all" => each.min().unwrap_or(1),
            _ => each.max().unwrap_or(-1),
        };
    }
    match predicate.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
        Some(("target_os" | "target_family", v)) => i32::from(v == "\"windows\"") * 2 - 1,
        _ => i32::from(predicate == "windows") - i32::from(predicate == "unix"),
    }
}

/// Whether `line` is an attribute that leaves its item out on Windows, or may ignore it.
fn closes(line: &str) -> bool {
    let code = line.split(" //").next().unwrap().trim();
    let inner = code.trim_start_matches(['#', '!', '[']).strip_suffix(")]");
    match inner.and_then(|i| i.split_once('(')) {
        Some(("cfg", predicate)) => on_windows(predicate.trim_end_matches(',')) < 0,
        Some(("cfg_attr", list)) => parts(list)[1..].iter().any(|a| a.starts_with("ignore")),
        _ => false,
    }
}

/// The name of the module that `code` opens or declares.
fn module(code: &str) -> Option<&str> {
    let mut words = code.split([';', '{']).next()?.split_whitespace().rev();
    let name = words.next()?;
    (words.next() == Some("mod")).then_some(name)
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
    let lines = joined(text);
    let mut found = vec![];
    let mut fault = |n: usize, why: &str| found.push(format!("{path}:{}: {why}", n + 1));
    let free = ALLOWED.iter().any(|a| path.starts_with(a));
    let product = path.starts_with("src/") && !path.ends_with("/tests.rs") && !free;
    // The last line of the `cfg(test)` item around this one, as rustfmt closes it: at its indent.
    let mut test_until = None;
    // The last line of the test function around this one.
    let mut body_until = 0;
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
            let opens = (after.iter().map(|l| l.trim_start()))
                .find(|l| !l.starts_with("#[") && !l.starts_with("//"))
                .is_some_and(|l| module(l).is_some() && l.contains('{'));
            let end = after.iter().position(|l| {
                let l = l.split(" //").next().unwrap();
                (l.strip_prefix(indent)).is_some_and(|l| {
                    let last = !l.starts_with([' ', '#', '/']) && l.ends_with([';', '}']);
                    l.starts_with('}') || last && !opens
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
        let close = format!("{indent}}}");
        let system = ["cfg!(", "::WINDOWS", "::MACOS"];
        if n < body_until && code.starts_with("if ") && system.iter().any(|s| code.contains(s)) {
            let after = lines[n + 1..].iter().take_while(|l| **l != close);
            let returns = |l: &str| l.contains("return;") || l.contains("return Ok(");
            if returns(code) || after.into_iter().any(|l| returns(l)) {
                fault(n, "a test that returns before it checks anything");
            }
        }
        if code.starts_with("#[") || code.starts_with("//") {
            above.push(code);
            continue;
        }
        let test = above
            .iter()
            .any(|a| a.starts_with("#[test]") || a.starts_with("#[tokio::test"));
        if test && !code.ends_with('}') {
            let end = lines[n..].iter().position(|l| *l == close);
            body_until = end.map_or(lines.len(), |e| n + e);
        }
        let own = |m| ONE_SYSTEM.contains(&&*format!("src/os/{m}.rs")) && code.ends_with(';');
        let module = module(code).is_some_and(|m| !own(m));
        let part = n < body_until && (code == "{" || code.starts_with("assert"));
        let closed = above.iter().any(|a| closes(a));
        let silent = closed && !above.iter().any(|a| has_reason(a));
        if (test || module || part) && silent && !ONE_SYSTEM.contains(&path) {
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
        (
            test,
            "#[test]\nfn f() {\n    if os::WINDOWS { return; }\n}\n",
        ),
        (
            test,
            "#[test]\nfn f() {\n    if !os::MACOS {\n        // Not here.\n        eprintln!(\"no\");\n        return;\n    }\n}\n",
        ),
        (
            test,
            "#[test]\nfn f() {\n    #[cfg(unix)]\n    {\n        g();\n    }\n}\n",
        ),
        (test, "#[cfg_attr(windows, ignore)]\n#[test]\nfn f() {}\n"),
        (
            test,
            "#[test]\n#[cfg_attr(windows, ignore = \"it fails there\")]\nfn f() {}\n",
        ),
        (
            test,
            "#[cfg(all(unix, not(target_os = \"linux\")))]\n#[test]\nfn f() {}\n",
        ),
        (test, "#![cfg(all(unix, not(target_os = \"linux\")))]\n"),
        (
            test,
            "#[cfg(not(any(windows, target_os = \"linux\")))]\n#[test]\nfn f() {}\n",
        ),
        (
            test,
            "#[cfg(not(target_os = \"windows\"))]\n#[test]\nfn f() {}\n",
        ),
        (
            test,
            "#[cfg(not(target_family = \"windows\"))]\n#[test]\nfn f() {}\n",
        ),
        (
            test,
            "#[cfg(any(\n    target_os = \"macos\", // a Mac\n    target_os = \"linux\",\n))]\n#[test]\nfn f() {}\n",
        ),
        (test, "#[cfg(unix)]\npub mod all {\n}\n"),
        (
            "src/os/mod.rs",
            "#[cfg(all(test, unix))]\nmod tests {\n}\n",
        ),
        ("src/os/mod.rs", "#[cfg(unix)]\nmod more;\n"),
        (
            src,
            "#[cfg(test)]\nmod tests; // below\nfn f() {\n    libc::getpid();\n}\n",
        ),
        (src, "use std::{fs, os::unix::fs::MetadataExt};\n"),
        (src, "#[cfg(any(\n    unix,\n    test\n))]\nfn f() {}\n"),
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
        (
            "src/os/mod.rs",
            "#[cfg(windows)]\nmod windows;\n#[cfg(unix)]\nmod unix;\n",
        ),
        (
            test,
            "#[cfg(all(\n    unix,\n    test\n))] // unix only: there are no signals on Windows\n#[test]\nfn f() {}\n",
        ),
        (
            test,
            "#[test]\nfn f() {\n    if os::WINDOWS {\n        g();\n    }\n    if h() {\n        return;\n    }\n}\n",
        ),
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
