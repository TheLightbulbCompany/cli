//! What Windows Firewall says of this program.

use super::service::output_within;
use super::{proc::quiet, system_program};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Inbound (1) and block (0) are the values `INetFwRule` holds, whatever language the computer
/// speaks. A rule Windows made itself often holds a lower-case path, and others hold
/// `%variables%`; `-eq` ignores case. The firewall's own object, not `Get-NetFirewall…`: those
/// first load a module, then ask for each rule's program apart, and took over 10 s on Windows on arm.
/// The action comes first: every look at a rule is a call, and few of the hundreds block.
const SCRIPT: &str = "$n = 0; (New-Object -ComObject HNetCfg.FwPolicy2).Rules | \
    Where-Object { $_.Action -eq 0 -and $_.Enabled -and $_.Direction -eq 1 -and \
    $_.ApplicationName -and [Environment]::ExpandEnvironmentVariables($_.ApplicationName) -eq \
    $env:LIGHTBULB_FIREWALL_EXE } | ForEach-Object { $n++ }; $n";

/// Windows PowerShell, by its full path: nothing on PATH stands in for it.
fn powershell() -> PathBuf {
    let mut p = system_program("powershell");
    p.pop();
    p.extend(["WindowsPowerShell", "v1.0", "powershell.exe"]);
    p
}

/// Whether an enabled rule blocks what comes in to `exe`, by what its own filter names. A rule
/// for another program is not counted. No rule, an error or no answer in 10 s: false.
/// Not known: whether a block set by company policy is among the rules this object lists.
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
        // The rules hold lower case, as Windows writes them; the question is in mixed case.
        let ours = PathBuf::from(format!(r"C:\LightBulb-FW-Test\Ours-{id}.exe"));
        let other = PathBuf::from(format!(r"C:\LightBulb-FW-Test\Other-{id}.exe"));
        let ask = |p: &Path| {
            let t = std::time::Instant::now();
            let found = firewall_blocks(p);
            println!("firewall_blocks took {:?}", t.elapsed());
            found
        };
        // How much of that is PowerShell's own start, and what the question itself says.
        let t = std::time::Instant::now();
        run("1", &ours);
        println!("PowerShell alone took {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let said = run(SCRIPT, &ours);
        println!("with no limit: {:?}, {said:?}", t.elapsed());
        assert!(!ask(&ours));
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        let _other = Rule::block(&format!("lightbulb-test-other-{id}"), &lower(&other));
        assert!(!ask(&ours));
        assert!(ask(&other));
        let _ours = Rule::block(&format!("lightbulb-test-ours-{id}"), &lower(&ours));
        assert!(ask(&ours));
    }
}
