//! The other process in each spike. As `echo.exe` it says what it was given.
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::process::{exit, Command, Stdio};
use std::time::Duration;
use windows_spike::*;

fn main() {
    let exe = std::env::current_exe().unwrap();
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| {
            a.into_string()
                .unwrap_or_else(|a| format!("not utf-16: {a:?}"))
        })
        .collect();
    if exe.file_stem().unwrap() == "echo" {
        let mut got = vec![];
        std::io::stdin().read_to_end(&mut got).unwrap();
        let hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
        println!("argv={args:?} stdin={hex}");
        exit(3);
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a[..] {
        ["sleep", secs] => std::thread::sleep(Duration::from_secs(secs.parse().unwrap())),
        ["exe"] => println!("{}", exe.display()),
        ["version"] => println!("{}", exe.file_name().unwrap().display()),
        ["desktop", file] => std::fs::write(file, desktop()).unwrap(),
        ["read", file] => {
            println!("read={}", code(&std::fs::read(file)));
            let f = OpenOptions::new().read(true).write(true).open(file);
            println!("open={}", code(&f));
            println!("try_lock={:?}", f.unwrap().try_lock());
        }
        ["pipes", ref names @ ..] => pipes(names),
        ["tasks", other] => tasks(other),
        ["sessions"] => sessions_seen(),
        ["parent", file] => std::fs::write(file, parent()).unwrap(),
        // Starts itself as `window <file>` with the given flags, prints its pid, stays until it is done.
        ["spawn", flags, file] => {
            let mut c = Command::new(exe)
                .args(["window", file])
                .creation_flags(flags.parse().unwrap())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            println!("{}", c.id());
            std::io::stdout().flush().unwrap();
            c.wait().unwrap();
        }
        ["window", file] => {
            use windows_sys::Win32::System::Console::GetConsoleWindow;
            use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
            std::thread::sleep(Duration::from_secs(2));
            // SAFETY: no arguments; a null window is answered with false.
            let (w, seen) = unsafe { (GetConsoleWindow(), IsWindowVisible(GetConsoleWindow())) };
            std::fs::write(
                file,
                format!("console_window={} visible={}", !w.is_null(), seen != 0),
            )
            .unwrap();
            std::thread::sleep(Duration::from_secs(6));
        }
        _ => panic!("what? {a:?}"),
    }
}

fn pipes(names: &[&str]) {
    println!("who: {}", who());
    let listed: Vec<String> = std::fs::read_dir(r"\\.\pipe\")
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const READ_CONTROL: u32 = 0x0002_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    for name in names {
        let open = |access| code(&OpenOptions::new().access_mode(access).open(name));
        println!(
            "{}: read+write={} read={} write={} attributes={} read_control={} add_instance={} listed={}",
            name.rsplit('-').next().unwrap(),
            open(GENERIC_READ | GENERIC_WRITE),
            open(GENERIC_READ),
            open(GENERIC_WRITE),
            open(FILE_READ_ATTRIBUTES),
            open(READ_CONTROL),
            code(&add_instance(name)),
            listed.iter().any(|l| name.ends_with(l.as_str())),
        );
    }
}

fn tasks(other: &str) {
    println!("who: {}", who());
    let me = my_sid();
    let task = format!("Lightbulb spike {me}");
    let logon = |who: &str| format!("<LogonTrigger><Enabled>true</Enabled>{who}</LogonTrigger>");
    let minute = "<TimeTrigger><Repetition><Interval>PT1M</Interval></Repetition><StartBoundary>2020-01-01T00:00:00</StartBoundary><Enabled>true</Enabled></TimeTrigger>";
    for (label, triggers) in [
        (
            "logon trigger naming itself + every minute",
            logon(&format!("<UserId>{me}</UserId>")) + minute,
        ),
        ("every minute only", minute.to_string()),
        ("logon trigger naming nobody", logon("")),
        (
            "logon trigger naming somebody else",
            logon(&format!("<UserId>{other}</UserId>")),
        ),
    ] {
        let xml = task_xml(
            &me,
            &triggers,
            "InteractiveToken",
            r"C:\Windows\System32\hostname.exe",
            "",
        );
        std::fs::write("task.xml", xml).unwrap();
        let (c, said) = schtasks(&["/Create", "/F", "/TN", &task, "/XML", "task.xml"]);
        println!("{label}: exit={c} said={said:?}");
        if c == 0 {
            let (_, back) = schtasks(&["/Query", "/TN", &task, "/XML"]);
            println!(
                "  stored: logon trigger={} for me={} minute={}",
                back.contains("<LogonTrigger>"),
                back.contains(&format!("<UserId>{me}</UserId>")),
                back.contains("PT1M")
            );
            let (_, list) = schtasks(&["/Query", "/TN", &task, "/V", "/FO", "LIST"]);
            for l in list.lines().filter(|l| {
                ["Status", "Next Run", "Logon Mode", "Last Result"]
                    .iter()
                    .any(|k| l.starts_with(k))
            }) {
                println!("  {l}");
            }
            println!("  delete: {:?}", schtasks(&["/Delete", "/F", "/TN", &task]));
        } else {
            let ps = format!("try {{ Register-ScheduledTask -TaskName '{task}' -Xml (Get-Content task.xml -Raw) -ErrorAction Stop | Out-Null; 'registered' }} catch {{ $_.FullyQualifiedErrorId }}");
            let o = Command::new("powershell")
                .args(["-NoProfile", "-Command", &ps])
                .output()
                .unwrap();
            println!(
                "  the number: {}",
                String::from_utf8_lossy(&o.stdout).trim()
            );
        }
    }
}

/// How `pid` looks from here.
fn look(pid: u32, name: &str) -> String {
    let open = open_limited(pid);
    let shown = open.as_ref().map_or_else(|_| code(&open), |p| p.clone());
    format!(
        "{name} ({pid}) session={:?} second opinion={:?} open={shown}",
        session_of(pid).map_err(|e| e.raw_os_error()),
        sessions().get(&pid)
    )
}

fn parent() -> String {
    let me = std::process::id();
    let all = processes();
    let up = all.iter().find(|p| p.0 == me).unwrap().1;
    let name = all
        .iter()
        .find(|p| p.0 == up)
        .map_or("(gone)", |p| p.2.as_str());
    format!(
        "me: session={:?}; parent: {}",
        session_of(me),
        look(up, name)
    )
}

fn sessions_seen() {
    println!("who: {}", who());
    let truth = sessions();
    let all = processes();
    let mut counts = std::collections::BTreeMap::<String, (u32, Vec<String>)>::new();
    let (mut unknown, mut wrong) = (0, 0);
    for (pid, _, name) in &all {
        let (api, real) = (session_of(*pid), truth.get(pid));
        unknown += real.is_none() as u32;
        wrong += api.as_ref().is_ok_and(|s| Some(s) != real) as u32;
        let place = if real == Some(&0) {
            "session 0"
        } else {
            "another session"
        };
        let row = counts
            .entry(format!(
                "{place}, open {}, session api {}",
                code(&open_limited(*pid)),
                code(&api)
            ))
            .or_default();
        row.0 += 1;
        row.1.push(name.clone());
    }
    for (what, (n, names)) in counts {
        let mut names = names;
        names.sort();
        names.dedup();
        println!("{what}: {n} e.g. {:?}", &names[..names.len().min(12)]);
    }
    println!("processes={} WTSEnumerateProcesses: does not know {unknown}, differs from ProcessIdToSessionId {wrong}", all.len());
    println!(
        "no such process: open={} session={}",
        code(&open_limited(0xFFFF_FFF0)),
        code(&session_of(0xFFFF_FFF0))
    );
    println!("my {}", parent());
    // A real parent in session 0: WMI starts this program again.
    let exe = std::env::current_exe().unwrap();
    let file = std::env::current_dir().unwrap().join("parent.txt");
    let ps = format!("(Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine='\"{}\" parent \"{}\"'}}).ReturnValue", exe.display(), file.display());
    let o = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .output()
        .unwrap();
    println!(
        "started by WMI: returned {:?} {}",
        String::from_utf8_lossy(&o.stdout).trim(),
        String::from_utf8_lossy(&o.stderr).trim()
    );
    for _ in 0..40 {
        if let Ok(s) = std::fs::read_to_string(&file) {
            if !s.is_empty() {
                return println!("child of WMI: {s}");
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("child of WMI: never answered");
}
