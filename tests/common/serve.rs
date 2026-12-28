//! The service under test: `$LIGHTBULB_TEST_BIN daemon` when that is set, else this crate's own, in
//! this process.
use std::path::Path;

pub async fn run(home: &Path) -> Result<(), String> {
    let Ok(exe) = std::env::var("LIGHTBULB_TEST_BIN") else {
        return lightbulb::daemon::run(home)
            .await
            .map_err(|e| e.to_string());
    };
    let status = tokio::process::Command::new(exe)
        .arg("daemon")
        .env("LIGHTBULB_CONNECT_HOME", home)
        // Never the real one.
        .env("HOME", home)
        .env("LIGHTBULB_CONNECT_NO_LAUNCHCTL", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(status.to_string())
    }
}
