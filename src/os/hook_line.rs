//! The line an agent's hook setting runs. On Windows each agent hands it to a shell of its own
//! choosing: `cmd`, Windows PowerShell, `pwsh` or Git Bash. The form here was measured to reach
//! the program, arguments and input untouched, in every one of them.
//!
//! Never a line that starts `cmd` with switches (`cmd /d /c ...`): Git Bash turns those into
//! folder names, `cmd` then opens as a prompt and runs words of the hook's input as commands.

/// What some Windows shell reads as more than a letter of a name, even between double quotes
/// (`“ ” „` are double quotes to PowerShell).
const REFUSED: [char; 8] = ['$', '%', '[', '`', '"', '“', '”', '„'];

/// `exe args` as a hook line here; `None` when no form of it is safe in every shell.
pub fn hook_line(exe: &str, args: &str) -> Option<String> {
    hook_line_as(exe, args, super::WINDOWS)
}

/// `hook_line` for Windows or not. Windows: forward slashes, and double quotes around just the
/// folder names that need them, `C:/Users/"Ana O'Neil"/x.exe` (PowerShell takes a path quoted
/// whole for a string, not a command).
pub(crate) fn hook_line_as(exe: &str, args: &str, windows: bool) -> Option<String> {
    if !windows {
        return Some(format!("{} {args}", crate::sessions::shell_quoted(exe)));
    }
    let path = exe.replace('\\', "/");
    // Only a path on a drive was measured: not a share (`//host/x`), nor `\\?\C:\x`.
    let (drive, rest) = path.split_once(":/")?;
    let on_a_drive = drive.len() == 1 && drive.starts_with(|c: char| c.is_ascii_alphabetic());
    if !on_a_drive || rest.contains(|c: char| REFUSED.contains(&c) || c.is_control()) {
        return None;
    }
    let plain = |c: char| c.is_alphanumeric() || ".-_~".contains(c);
    let part = |p: &str| match p.chars().all(plain) {
        true => p.to_string(),
        false => format!("\"{p}\""),
    };
    let parts: Vec<String> = rest.split('/').map(part).collect();
    Some(format!("{drive}:/{} {args}", parts.join("/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARGS: &str = "hook codex stop";

    fn line(exe: &str) -> Option<String> {
        hook_line_as(exe, ARGS, true)
    }

    #[test]
    fn the_shared_line_is_exact() {
        for (exe, want) in [
            (
                r"C:\Users\Ana María O'Neil\.lightbulb\connect\bin\lightbulb.exe",
                r#"C:/Users/"Ana María O'Neil"/.lightbulb/connect/bin/lightbulb.exe"#,
            ),
            (r"C:\Users\Ana\x.exe", "C:/Users/Ana/x.exe"),
            ("C:/Users/Ana/x.exe", "C:/Users/Ana/x.exe"),
            (r"C:\tmp\Maria-é_1.x~\x.exe", "C:/tmp/Maria-é_1.x~/x.exe"),
            (r"C:\tmp\Ольга\李雷\x.exe", "C:/tmp/Ольга/李雷/x.exe"),
            (
                r"C:\two words\and more\x.exe",
                r#"C:/"two words"/"and more"/x.exe"#,
            ),
            (r"D:\a&b\c;d\x.exe", r#"D:/"a&b"/"c;d"/x.exe"#),
            // A dash and quotes that PowerShell reads as its own.
            (r"C:\a–b\c’d\x.exe", r#"C:/"a–b"/"c’d"/x.exe"#),
        ] {
            assert_eq!(line(exe), Some(format!("{want} {ARGS}")), "{exe}");
        }
    }

    #[test]
    fn a_path_some_shell_misreads_has_no_line() {
        for c in REFUSED.into_iter().chain(['\n', '\r', '\0']) {
            assert_eq!(line(&format!(r"C:\a{c}b\x.exe")), None, "{c:?}");
            assert_eq!(line(&format!(r"C:\a {c}b\x.exe")), None, "{c:?}");
        }
        for exe in [
            r"\\host\share\x.exe",
            r"\\?\C:\a\x.exe",
            r"C:x.exe",
            "/opt/x",
            "x.exe",
            "CC:/x.exe",
            "",
        ] {
            assert_eq!(line(exe), None, "{exe}");
        }
    }

    #[test]
    fn elsewhere_the_whole_path_is_one_quoted_word() {
        assert_eq!(
            hook_line_as("/opt/it's $a/lightbulb", ARGS, false).as_deref(),
            Some(r"'/opt/it'\''s $a/lightbulb' hook codex stop")
        );
    }
}
