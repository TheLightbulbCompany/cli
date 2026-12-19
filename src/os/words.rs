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
pub const LAN_BLOCKED: &str = FIREWALL_BLOCKS;

/// What `doctor` adds to `Local network` when Windows Firewall has a block rule for the program.
pub const FIREWALL_BLOCKS: &str = "Windows Firewall blocks direct connections; Lightbulb uses the relay. An administrator can allow lightbulb.exe in Windows Security.";

/// `doctor`'s `State folder` fix.
pub fn state_folder_fix(dir: &std::path::Path, setup: &str) -> String {
    if cfg!(windows) {
        setup.to_string()
    } else {
        format!("Run: chmod 700 {}", dir.display())
    }
}

/// Whether netsh's listing of a program's rules (`advfirewall firewall show rule`) holds an
/// enabled rule that blocks what comes in. ponytail: netsh's labels are in this computer's
/// language; where they are not English nothing matches and `doctor` says nothing.
pub fn firewall_blocks(netsh: &str) -> bool {
    let field = |rule: &str, name: &str| {
        rule.lines()
            .find_map(|l| l.trim().strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    netsh.split("Rule Name:").skip(1).any(|r| {
        field(r, "Enabled") == "Yes"
            && field(r, "Direction") == "In"
            && field(r, "Action") == "Block"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "\nRule Name:                            lightbulb.exe\n----------------------------------------------------------------------\nEnabled:                              Yes\nDirection:                            In\nProfiles:                             Public\nProgram:                              C:\\x\\lightbulb.exe\nAction:                               Block\n";

    #[test]
    fn a_block_rule_is_found_and_nothing_else_is() {
        assert!(firewall_blocks(RULE));
        assert!(firewall_blocks(&format!("Ok.\n{RULE}")));
        assert!(!firewall_blocks("No rules match the specified criteria."));
        assert!(!firewall_blocks(""));
        assert!(!firewall_blocks(&RULE.replace("Block", "Allow")));
        assert!(!firewall_blocks(&RULE.replace("Yes", "No")));
        assert!(!firewall_blocks(&RULE.replace("In\n", "Out\n")));
        // Allowed first, blocked second: a block still counts.
        let two = format!("{}{RULE}", RULE.replace("Block", "Allow"));
        assert!(firewall_blocks(&two));
    }

    #[test]
    fn what_windows_reads_names_no_other_system() {
        for s in [FIREWALL_BLOCKS, NO_ANSWER_HINT] {
            assert!(!s.is_empty());
        }
        if cfg!(windows) {
            let all = [NO_ANSWER_HINT, LAN_BLOCKED, FIREWALL_BLOCKS];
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
