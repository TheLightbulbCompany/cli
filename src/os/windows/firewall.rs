//! What Windows Firewall says of this program.

use super::service::output_within;
use super::{proc::quiet, system_program};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Enabled (1), inbound (1) and Block (4) are the values `Get-NetFirewallRule` holds, whatever
/// language the computer speaks.
const SCRIPT: &str =
    "$n = 0; Get-NetFirewallApplicationFilter -Program $env:LIGHTBULB_FIREWALL_EXE \
    -ErrorAction SilentlyContinue | Get-NetFirewallRule -ErrorAction SilentlyContinue | \
    ForEach-Object { if ([int]$_.Enabled -eq 1 -and [int]$_.Direction -eq 1 -and \
    [int]$_.Action -eq 4) { $n++ } }; $n";

/// Windows PowerShell, by its full path: nothing on PATH stands in for it.
fn powershell() -> PathBuf {
    let mut p = system_program("powershell");
    p.pop();
    p.extend(["WindowsPowerShell", "v1.0", "powershell.exe"]);
    p
}

/// Whether an enabled rule blocks what comes in to `exe`, by what its own filter names. A rule
/// for another program is not counted. No rule, an error or no answer in 10 s: false.
pub fn firewall_blocks(exe: &Path) -> bool {
    let mut c = Command::new(powershell());
    c.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("LIGHTBULB_FIREWALL_EXE", exe);
    output_within(quiet(&mut c), Duration::from_secs(10)).is_ok_and(|o| {
        o.status.success()
            && String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u32>()
                .is_ok_and(|n| n > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(script: &str, program: &Path) -> std::process::Output {
        Command::new(powershell())
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("LIGHTBULB_FIREWALL_EXE", program)
            .output()
            .unwrap()
    }

    /// A block rule that is removed when this goes, whatever happens after.
    struct Rule(String);
    impl Rule {
        fn block(name: &str, program: &Path) -> Rule {
            let rule = Rule(name.into());
            let o = run(
                &format!(
                    "New-NetFirewallRule -DisplayName '{name}' -Direction Inbound -Action Block \
                     -Program $env:LIGHTBULB_FIREWALL_EXE | Out-Null"
                ),
                program,
            );
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            rule
        }
    }
    impl Drop for Rule {
        fn drop(&mut self) {
            let gone = format!(
                "Remove-NetFirewallRule -DisplayName '{}' -ErrorAction SilentlyContinue",
                self.0
            );
            run(&gone, Path::new(""));
        }
    }

    /// GitHub's runners only: a rule needs an administrator, and is made on the computer.
    #[test]
    fn a_block_rule_for_this_program_is_found_and_one_for_another_is_not() {
        if std::env::var_os("GITHUB_ACTIONS").is_none() {
            return;
        }
        let id = std::process::id();
        let ours = PathBuf::from(format!(r"C:\lightbulb-fw-test\ours-{id}.exe"));
        let other = PathBuf::from(format!(r"C:\lightbulb-fw-test\other-{id}.exe"));
        assert!(!firewall_blocks(&ours));
        let _other = Rule::block(&format!("lightbulb-test-other-{id}"), &other);
        assert!(!firewall_blocks(&ours));
        assert!(firewall_blocks(&other));
        let _ours = Rule::block(&format!("lightbulb-test-ours-{id}"), &ours);
        assert!(firewall_blocks(&ours));
    }
}
