//! Starts the background service on Windows with no window: `lightbulbw.exe <args>` runs
//! `lightbulb.exe <args>` beside it, ends with its exit code, and takes it down when it is ended
//! itself. Nothing on other systems.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    std::process::exit(run().unwrap_or(1));
}

#[cfg(windows)]
fn run() -> std::io::Result<i32> {
    use lightbulb::{os, paths};
    use std::process::{Command, Stdio};
    let program = std::env::current_exe()?.with_file_name(os::PROGRAM);
    if !program.exists() {
        // An update is between its two renames, or was cut short there and left only the copy it
        // had put aside.
        std::thread::sleep(std::time::Duration::from_secs(2));
        os::proc::sweep_replaced(&program);
    }
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(paths::state_path().join("daemon.log"));
    let (out, err) = match log.and_then(|l| Ok((l.try_clone()?, l))) {
        Ok((out, err)) => (out.into(), err.into()),
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    let mut c = Command::new(program);
    c.args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    // The job ends with the last handle to it, `_job`: when this process does, however it does.
    let (mut child, _job) = os::proc::Group::spawn_std(&mut c)?;
    Ok(child.wait()?.code().unwrap_or(1))
}
