//! The name a received file gets on a Windows disk. What a teammate's computer calls it is not
//! to be trusted: Windows reads some names as devices, hidden streams, folders or other files.

use std::borrow::Cow;

/// The longest file name, in UTF-16 units (the wire's 255 bytes are never more).
const MAX: usize = 255;

/// `wire`, a name of at most 255 bytes, as one plain file name on Windows: `_` for each
/// character it refuses or reads as more than a letter (`:` starts a stream, `\` a folder), no
/// dot or space at the end (it drops them), and never a device (`con`, `NUL.tar.gz`). Two names
/// can give the same one: the caller numbers them.
pub fn local_name(wire: &str) -> Cow<'_, str> {
    let refused = |c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c);
    let mut name = Cow::Borrowed(wire);
    if wire.contains(refused) {
        name = wire.replace(refused, "_").into();
    }
    let kept = name.trim_end_matches(['.', ' ']).len();
    if kept == 0 {
        return "file".into();
    }
    if kept < name.len() {
        name.to_mut().truncate(kept);
    }
    if is_device(&name) {
        // With no room for one more, the `_` takes the first letter's place.
        let from = usize::from(name.encode_utf16().count() == MAX);
        name = format!("_{}", &name[from..]).into();
    }
    name
}

/// Whether Windows takes `name` for a device, whatever folder it is in: the part before its
/// first dot, without the spaces after it.
fn is_device(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    const ALONE: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if ALONE.iter().any(|d| base.eq_ignore_ascii_case(d)) {
        return true;
    }
    // `COM1`, and `COM¹`: Windows counts the superscript digits too.
    let port = |d: &str| {
        let (kind, n) = base.split_at_checked(3)?;
        let mut n = n.chars();
        let digit = matches!(n.next()?, '0'..='9' | '¹' | '²' | '³');
        Some(kind.eq_ignore_ascii_case(d) && digit && n.next().is_none())
    };
    port("COM") == Some(true) || port("LPT") == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_windows_can_hold() {
        for (wire, here) in [
            ("report.pdf", "report.pdf"),
            ("résumé 🎉.txt", "résumé 🎉.txt"),
            (" two  words.txt", " two  words.txt"),
            // Streams, folders, wildcards, control characters.
            ("a:b.txt", "a_b.txt"),
            ("x.txt:evil.exe", "x.txt_evil.exe"),
            ("x.txt::$DATA", "x.txt__$DATA"),
            ("q?*<>|\".md", "q______.md"),
            (r"a\..\x.bat", "a_.._x.bat"),
            (r"C:\Windows\x.dll", "C__Windows_x.dll"),
            (r"\\host\share\x", "__host_share_x"),
            ("a/b", "a_b"),
            ("a\u{1}b\u{7f}c\u{85}d", "a_b_c_d"),
            // Dots and spaces at the end.
            ("notes.txt. .", "notes.txt"),
            ("run.exe.", "run.exe"),
            ("run.exe ", "run.exe"),
            ("a:", "a_"),
            ("   ", "file"),
            (". .", "file"),
            ("", "file"),
            // Devices, with any extension, spaces and letter case.
            ("con", "_con"),
            ("Con .", "_Con"),
            ("NUL.tar.gz", "_NUL.tar.gz"),
            ("nul   .txt", "_nul   .txt"),
            ("com1.txt", "_com1.txt"),
            ("COM¹", "_COM¹"),
            ("lpt³.x.y", "_lpt³.x.y"),
            ("LPT9 .x", "_LPT9 .x"),
            ("PRN", "_PRN"),
            ("aux.h", "_aux.h"),
            ("CONOUT$", "_CONOUT$"),
            ("conin$.txt", "_conin$.txt"),
            // Not devices.
            ("console.log", "console.log"),
            ("com.txt", "com.txt"),
            ("COM10", "COM10"),
            ("COM⁴", "COM⁴"),
            ("com1x.txt", "com1x.txt"),
            ("x.con", "x.con"),
            ("nul_.txt", "nul_.txt"),
            ("NUL:", "NUL_"),
            ("日本1", "日本1"),
        ] {
            assert_eq!(local_name(wire), here, "{wire:?}");
            assert_eq!(local_name(here), here, "cleaned twice: {wire:?}");
        }
    }

    #[test]
    fn a_cleaned_name_still_fits() {
        let longest = format!("nul.{}.txt", "a".repeat(247));
        assert_eq!(longest.len(), 255);
        let got = local_name(&longest);
        assert!(got.starts_with("_ul.") && got.ends_with(".txt"), "{got}");
        assert_eq!(got.encode_utf16().count(), 255);
        let shorter = &longest[..254];
        assert_eq!(local_name(shorter), format!("_{shorter}"));
    }
}
