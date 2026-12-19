#![cfg(windows)]
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use windows_spike::*;

const HELPER: &str = env!("CARGO_BIN_EXE_spike");

fn folder() -> PathBuf {
    let d = std::env::temp_dir().join(format!("spike-{}", unique()));
    fs::create_dir(&d).unwrap();
    d
}

#[test]
fn s5_reading_a_locked_file() {
    let path = folder().join("daemon.lock");
    fs::write(&path, "1234").unwrap();
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let ask = || {
        let o = Command::new(HELPER)
            .arg("read")
            .arg(&path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout)
            .replace("\r\n", " ")
            .replace('\n', " ")
    };
    f.lock().unwrap();
    let locked = ask();
    println!("S5: held by File::lock, another process: {locked}");
    println!(
        "S5: held, this process through a second handle: {}",
        code(&fs::read(&path))
    );
    println!(
        "S5: held, this process reads its size: {:?}",
        fs::metadata(&path).map(|m| m.len())
    );
    f.unlock().unwrap();
    let free = ask();
    println!("S5: after unlock, another process: {free}");
    f.lock_shared().unwrap();
    println!("S5: held by File::lock_shared, another process: {}", ask());
    assert!(free.contains("read=ok"));
    assert!(
        locked.contains("read=error 33"),
        "the lock does not stop a reader"
    );
}

#[test]
fn s9_the_downloaded_mark() {
    let url = "https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.sh";
    let d = folder();
    let mark = |f: &PathBuf| fs::read_to_string(format!("{}:Zone.Identifier", f.display()));
    let iwr = |shell: &str, f: &PathBuf| {
        let line = format!("$ProgressPreference='SilentlyContinue'; Invoke-WebRequest -UseBasicParsing -Uri {url} -OutFile '{}'", f.display());
        Command::new(shell)
            .args(["-NoProfile", "-Command", &line])
            .env_remove("PSModulePath")
            .status()
            .unwrap()
    };
    let mut marked = false;
    for (label, shell) in [
        ("curl.exe", ""),
        ("Invoke-WebRequest 5.1", "powershell.exe"),
        ("Invoke-WebRequest 7", "pwsh.exe"),
    ] {
        let f = d.join(format!("{}.exe", label.replace([' ', '.'], "-")));
        let ok = match shell {
            "" => Command::new(r"C:\Windows\System32\curl.exe")
                .args(["-fsSL", "-o"])
                .arg(&f)
                .arg(url)
                .status()
                .unwrap(),
            s => iwr(s, &f),
        };
        assert!(ok.success() && fs::metadata(&f).unwrap().len() > 1000);
        println!("S9: {label}: Zone.Identifier: {}", code(&mark(&f)));
        marked |= mark(&f).is_ok();
        // The control: this disk can hold the mark and this test can see it.
        fs::write(
            format!("{}:Zone.Identifier", f.display()),
            "[ZoneTransfer]\r\nZoneId=3\r\n",
        )
        .unwrap();
        assert!(mark(&f).unwrap().contains("ZoneId=3"));
    }
    println!("S9: a mark written by hand is found on the same files");
    assert!(!marked);
}

#[test]
fn s10_replacing_a_running_program() {
    let d = folder();
    let (exe, old, new) = (
        d.join("app.exe"),
        d.join("app.exe.old-1"),
        d.join("new.exe"),
    );
    fs::copy(HELPER, &exe).unwrap();
    fs::copy(HELPER, &new).unwrap();
    let mut running = Command::new(&exe).args(["sleep", "600"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    println!("S10: running, delete: {}", code(&fs::remove_file(&exe)));
    println!(
        "S10: running, open for writing: {}",
        code(&fs::OpenOptions::new().write(true).open(&exe))
    );
    println!(
        "S10: running, rename the new one over it: {}",
        code(&fs::rename(&new, &exe))
    );
    assert!(exe.exists() && new.exists());
    let (aside, into) = (fs::rename(&exe, &old), fs::rename(&new, &exe));
    println!(
        "S10: running, rename aside: {}, the new one into its name: {}",
        code(&aside),
        code(&into)
    );
    let o = Command::new(&exe).arg("version").output().unwrap();
    println!(
        "S10: the new one runs: {:?}, the old one still runs: {}",
        o.status.code(),
        running.try_wait().unwrap().is_none()
    );
    let early = fs::remove_file(&old);
    println!("S10: old one still running, delete it: {}", code(&early));
    running.kill().unwrap();
    running.wait().unwrap();
    let t = Instant::now();
    let mut first = None;
    while let Err(e) = fs::remove_file(&old) {
        first = first.or(e.raw_os_error());
        assert!(t.elapsed() < Duration::from_secs(10), "{e}");
        std::thread::sleep(Duration::from_millis(20));
    }
    println!(
        "S10: old one exited, deleted after {:?}, first error {first:?}",
        t.elapsed()
    );
    assert!(aside.is_ok() && into.is_ok() && o.status.success() && early.is_err() && !old.exists());
}
