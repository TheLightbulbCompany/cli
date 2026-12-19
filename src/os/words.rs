//! Sentences a person reads where the systems differ. Windows has its own; macOS and Linux keep
//! the words they always had. None of these names another system's tools.

/// What `hook::no_answer` adds when the background service did not answer in time.
#[cfg(not(windows))]
pub const NO_ANSWER_HINT: &str =
    "If macOS is asking whether lightbulb may read a folder, click Allow, then try again.";
#[cfg(windows)]
pub const NO_ANSWER_HINT: &str = "Try again.";

/// What the daemon logs when the local network is refused to it.
#[cfg(not(windows))]
pub const LAN_BLOCKED: &str = "net: macOS refuses this program the local network, so computers on it cannot find this one. Allow lightbulb in System Settings > Privacy & Security > Local Network.";
#[cfg(windows)]
pub const LAN_BLOCKED: &str = "net: this program was refused a send to the local network, so computers on it may not find this one. Other routes still work.";

/// What `doctor` says of `Local network` when Windows Firewall blocks the program.
pub const FIREWALL_BLOCKS: &str = "Windows Firewall blocks lightbulb.exe, so teammates on the same network may not be found or connect directly. Other routes still work. An administrator can allow lightbulb.exe in Windows Security.";

/// What an administrator terminal on Windows reads when the scheduled task started no service.
pub const RAISED: &str = "The background service did not start, and Lightbulb does not start it with administrator rights. Run this again in a normal PowerShell window. Over SSH, sign in at that computer's screen first.";

/// `--help` text that names the service.
#[cfg(not(windows))]
pub const HELP_DAEMON: &str =
    "Run the per-computer daemon in the foreground, or install/remove its launchd job";
#[cfg(windows)]
pub const HELP_DAEMON: &str =
    "Run the per-computer daemon in the foreground, or install/remove its scheduled task";
#[cfg(not(windows))]
pub const HELP_INSTALL: &str = "Write the launchd job (and the `lightbulb` alias) and load it";
#[cfg(windows)]
pub const HELP_INSTALL: &str =
    "Make the scheduled task that starts the service at sign-in, and start it";
#[cfg(not(windows))]
pub const HELP_UNINSTALL: &str = "Stop the daemon and remove the launchd job; state is kept";
#[cfg(windows)]
pub const HELP_UNINSTALL: &str = "Stop the daemon and remove the scheduled task; state is kept";
#[cfg(not(windows))]
pub const HELP_DOCTOR: &str =
    "Check the daemon, state permissions, agent wiring, alias and launchd job";
#[cfg(windows)]
pub const HELP_DOCTOR: &str =
    "Check the daemon, key, state folder, agent wiring, command name and scheduled task";
#[cfg(not(windows))]
pub const HELP_EXECUTABLE: &str = "The engine binary the hooks, MCP entries and launchd job run (default: the canonical copy, ~/.lightbulb/connect/bin/lightbulb, which setup installs from this one)";
#[cfg(windows)]
pub const HELP_EXECUTABLE: &str = "The engine binary the hooks, MCP entries and scheduled task run (default: the canonical copy, %USERPROFILE%\\.lightbulb\\connect\\bin\\lightbulb.exe, which setup installs from this one)";

/// `doctor`'s `State folder` fix.
pub fn state_folder_fix(dir: &std::path::Path, setup: &str) -> String {
    if cfg!(windows) {
        setup.to_string()
    } else {
        format!("Run: chmod 700 {}", dir.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_lines_have_no_final_stop() {
        let all = [
            HELP_DAEMON,
            HELP_INSTALL,
            HELP_UNINSTALL,
            HELP_DOCTOR,
            HELP_EXECUTABLE,
        ];
        for s in all {
            // clap strips it from a doc comment, and keeps it here.
            assert!(!s.ends_with('.'), "{s}");
        }
    }

    #[test]
    fn what_windows_reads_names_no_other_system() {
        if cfg!(windows) {
            let all = [
                NO_ANSWER_HINT,
                LAN_BLOCKED,
                FIREWALL_BLOCKS,
                RAISED,
                HELP_DAEMON,
            ];
            for s in all.iter().map(|s| s.to_lowercase()) {
                for bad in ["macos", "keychain", "launchd", "chmod", "login item"] {
                    assert!(!s.contains(bad), "{s}");
                }
            }
            let fix = state_folder_fix(std::path::Path::new("x"), "Run: lightbulb setup");
            assert_eq!(fix, "Run: lightbulb setup");
        }
    }
}
