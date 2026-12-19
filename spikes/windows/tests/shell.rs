#![cfg(windows)]
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows_spike::{short_path, unique};

const JSON: &str = r#"{"a":"é"}"#;
const BASH: &str = r"C:\Program Files\Git\bin\bash.exe";

/// The ways tools start a hook line. Codex and Grok are copied from their source, 2026-12-19.
const WAYS: [&str; 9] = [
    "cmd /C, line as is",
    "cmd /C, line in quotes (Codex)",
    "cmd /C, quotes escaped (Grok, GROK_SHELL=cmd)",
    "powershell 5.1 -Command (Grok)",
    "powershell 5.1 -Command + exit lines (Codex)",
    "pwsh -Command (Grok)",
    "Git Bash, plain",
    "Git Bash, MSYS_NO_PATHCONV=1",
    "Git Bash, both switches (Grok)",
];

fn start(way: &str, line: &str) -> Command {
    let program = match &way[..3] {
        "cmd" => "cmd.exe",
        "pow" => "powershell.exe",
        "pws" => "pwsh.exe",
        _ => BASH,
    };
    let mut c = Command::new(program);
    // CREATE_NO_WINDOW, as Codex does: its own console, with the code page a person's has.
    c.creation_flags(0x0800_0000);
    c.env_remove("MSYS_NO_PATHCONV")
        .env_remove("MSYS2_ARG_CONV_EXCL");
    match way {
        "cmd /C, line as is" => c.raw_arg(format!("/C {line}")),
        "cmd /C, line in quotes (Codex)" => c.arg("/C").raw_arg(format!("\"{line}\"")),
        w if w.starts_with("cmd") => c.args(["/C", line]),
        w if w.contains("exit lines") => {
            let l = format!(
                "{line}\nif ($?) {{ exit 0 }}\nif ($LASTEXITCODE) {{ exit $LASTEXITCODE }}\nexit 1"
            );
            c.args(["-NoProfile", "-Command", &l])
        }
        w if w.starts_with("p") => {
            c.env_remove("PSModulePath")
                .args(["-NoProfile", "-NonInteractive", "-Command", line])
        }
        w => {
            if !w.contains("plain") {
                c.env("MSYS_NO_PATHCONV", "1");
            }
            if w.contains("both") {
                c.env("MSYS2_ARG_CONV_EXCL", "*");
            }
            c.args(["-c", line])
        }
    };
    c
}

/// (what echo.exe said, exit code, the rest of the output)
fn run(way: &str, line: &str, stdin: &[u8]) -> (String, i32, String) {
    let mut c = start(way, line);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin);
    let o = child.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let said = out
        .lines()
        .find(|l| l.starts_with("argv="))
        .unwrap_or("did not run")
        .to_string();
    let rest = format!(
        "{} {}",
        out.trim(),
        String::from_utf8_lossy(&o.stderr).trim()
    );
    (
        said,
        o.status.code().unwrap_or(-1),
        rest.chars().take(200).collect(),
    )
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn want() -> String {
    format!(r#"argv=["hook", "x", "y"] stdin={}"#, hex(JSON.as_bytes()))
}

fn echo_in(dir: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let exe = Path::new(dir).join("echo.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_spike"), &exe).unwrap();
    exe
}

#[test]
fn s8_the_shared_line_in_every_shell() {
    let mut bad = vec![];
    for dir in [
        r"C:\tmp\Ana O'Neil",
        r"C:\tmp\Ana María O'Neil",
        r"C:\tmp\O'Neil",
    ] {
        let exe = echo_in(dir);
        for flags in ["/d /c", "//d //c"] {
            let line = format!("cmd {flags} \"{}\" hook x y", exe.display());
            for way in WAYS {
                let (said, code, rest) = run(way, &line, JSON.as_bytes());
                let ok = said == want();
                println!(
                    "S8: {} | cmd {flags} | {way} | exit {code} | {}",
                    &dir[7..],
                    if ok {
                        "right".into()
                    } else {
                        format!("WRONG {said} :: {rest:?}")
                    }
                );
                if !ok && flags == "/d /c" && way != "Git Bash, plain" {
                    bad.push(way);
                }
            }
        }
        // The control: a quoted path alone.
        for way in ["powershell 5.1 -Command (Grok)", "Git Bash, plain"] {
            let (said, code, rest) = run(
                way,
                &format!("\"{}\" hook x y", exe.display()),
                JSON.as_bytes(),
            );
            println!(
                "S8: {} | quoted path alone | {way} | exit {code} | {said} :: {rest:?}",
                &dir[7..]
            );
        }
    }
    bad.sort();
    bad.dedup();
    println!("S8: ways that break `cmd /d /c`: {bad:?}");
    assert!(bad.iter().all(|w| w.contains("GROK_SHELL")), "{bad:?}");
}

#[test]
fn s8_what_powershell_pipes() {
    let exe = echo_in(r"C:\tmp\pipe o'neil");
    let cmd = format!("cmd /d /c \"{}\" hook x y", exe.display());
    println!("S8: sent by every case below: {}", hex(JSON.as_bytes()));
    for way in ["powershell 5.1 -Command (Grok)", "pwsh -Command (Grok)"] {
        for (label, line) in [
            ("a string | cmd", format!("'{JSON}' | {cmd}")),
            (
                "its code page",
                format!(
                    "'' + [Console]::InputEncoding.CodePage + ' ' + $OutputEncoding.WebName; {cmd}"
                ),
            ),
            (
                "code page 65001, a string | cmd",
                format!("[Console]::InputEncoding = [Text.Encoding]::UTF8; '{JSON}' | {cmd}"),
            ),
            ("$input | cmd", format!("$input | {cmd}")),
            (
                "$OutputEncoding utf8, a string | cmd",
                format!("$OutputEncoding = [Text.Encoding]::UTF8; '{JSON}' | {cmd}"),
            ),
        ] {
            let (said, code, rest) = run(way, &line, JSON.as_bytes());
            println!(
                "S8: {way} | {label} | exit {code} | {said} {}",
                if said == "did not run" || label.contains("its") {
                    rest
                } else {
                    String::new()
                }
            );
        }
    }
}

#[test]
fn s8_characters_in_the_path() {
    // Prints only; Task 17's list of refused characters comes from here.
    let root = format!(r"C:\tmp\{}", unique());
    for c in "&^%$()`!,;=[]{}+~#@'é’”".chars() {
        for dir in [format!(r"{root}\a{c}b"), format!(r"{root}\a {c}b")] {
            let exe = echo_in(&dir);
            let line = format!("cmd /d /c \"{}\" hook x y", exe.display());
            let broken: Vec<&str> = [WAYS[0], WAYS[1], WAYS[3], WAYS[5], WAYS[8]]
                .into_iter()
                .filter(|w| run(w, &line, JSON.as_bytes()).0 != want())
                .collect();
            println!(
                "S8: path {:?}: {}",
                &dir[root.len()..],
                if broken.is_empty() {
                    "right everywhere".into()
                } else {
                    format!("broken in {broken:?}")
                }
            );
        }
    }
}

/// Forward slashes, and quotes only around a folder that needs them: `C:/Users/"Ana O'Neil"/x.exe`.
fn parts_quoted(path: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || ".-_~:".contains(c);
    let part = |p: &str| match p.chars().all(plain) {
        true => p.to_string(),
        false => format!("\"{p}\""),
    };
    path.split('\\').map(part).collect::<Vec<_>>().join("/")
}

fn broken(line: &str) -> Vec<&'static str> {
    let wrong = |w: &&str| run(w, line, JSON.as_bytes()).0 != want();
    WAYS.into_iter().filter(wrong).collect()
}

#[test]
fn s8_a_line_every_shell_takes() {
    for dir in [
        r"C:\tmp\Ana",
        r"C:\tmp\Maria-é_1.x",
        r"C:\tmp\Ольга",
        r"C:\tmp\李雷",
        r"C:\tmp\O'Neil",
        r"C:\tmp\Ana María O'Neil",
        r"C:\tmp\Ana María O'Neil\.lightbulb\connect\bin",
        r"C:\tmp\two words\and more",
    ] {
        let exe = echo_in(dir).display().to_string();
        let short = short_path(&exe).replace('\\', "/");
        let line = format!("{} hook x y", parts_quoted(&exe));
        let bad = broken(&line);
        println!("S8: `{line}`: broken in {bad:?}");
        println!(
            "S8: `{short} hook x y`: broken in {:?}",
            broken(&format!("{short} hook x y"))
        );
        // Grok's GROK_SHELL=cmd escapes every quote, so there only a line without any works.
        assert!(
            bad.iter()
                .all(|w| line.contains('"') && w.contains("GROK_SHELL")),
            "{bad:?}"
        );
    }
}

#[test]
fn s8_characters_in_the_line_every_shell_takes() {
    // Prints only; Task 17's list of refused characters comes from here.
    let root = format!(r"C:\tmp\{}", unique());
    for c in "&^%$()`!,;=[]{}+~#@'\u{2018}\u{2019}\u{201c}\u{201d}".chars() {
        for dir in [format!(r"{root}\a{c}b"), format!(r"{root}\a {c}b")] {
            let line = format!(
                "{} hook x y",
                parts_quoted(&echo_in(&dir).display().to_string())
            );
            let mut bad = broken(&line);
            bad.retain(|w| !w.contains("GROK_SHELL"));
            println!(
                "S8: parts quoted, path {:?}: broken in {bad:?}",
                &dir[root.len()..]
            );
        }
    }
    // Two percent signs around a real name: cmd puts the value in, quoted or not.
    let line = format!(
        "{} hook x y",
        parts_quoted(&echo_in(&format!(r"{root}\a%OS%b")).display().to_string())
    );
    println!(
        "S8: parts quoted, path \"a%OS%b\": broken in {:?}",
        broken(&line)
    );
}

#[test]
fn s8_where_the_hook_input_goes_in_plain_git_bash() {
    let exe = echo_in(r"C:\tmp\Ana O'Neil");
    let line = format!("cmd /d /c \"{}\" hook x y", exe.display());
    let json = r#"{"prompt":"say \"hi & echo RAN-%OS% & rem \""}"#.to_string() + "\n";
    for way in ["Git Bash, plain", "Git Bash, both switches (Grok)"] {
        let mut c = start(way, &line);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(json.as_bytes());
        let o = child.wait_with_output().unwrap();
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        println!(
            "S8: {way}: words of the hook input ran as a command: {} :: {out:?}",
            out.contains("RAN-Windows_NT")
        );
        assert_eq!(out.contains("RAN-Windows_NT"), way == "Git Bash, plain");
    }
}
