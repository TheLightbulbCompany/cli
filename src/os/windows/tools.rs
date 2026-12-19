//! Where the coding tools' programs are on Windows.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Folders to put on a harness's `PATH` beside the daemon's own: none. The installers put theirs
/// on the person's `PATH`, which the daemon has.
pub fn tool_dirs() -> Vec<PathBuf> {
    vec![]
}

/// The files a coding tool's installers make for its `program`, in the order to try: the tool's
/// own installer, then npm's.
pub fn tool_paths(home: &Path, program: &str) -> Vec<PathBuf> {
    let data = |var: &str, default: &str| {
        let set = std::env::var_os(var).filter(|v| !v.is_empty());
        set.map_or_else(|| home.join(default), PathBuf::from)
    };
    let local = data("LOCALAPPDATA", r"AppData\Local");
    let roaming = data("APPDATA", r"AppData\Roaming");
    paths(home, &local, &roaming, program)
}

/// `tool_paths` with `%LOCALAPPDATA%` and `%APPDATA%`. From each installer's script
/// (claude.ai/install.ps1, openai/codex scripts/install/install.ps1, cursor.com/install?win32=true,
/// x.ai/cli/install.ps1); OpenCode has none for Windows.
fn paths(home: &Path, local: &Path, roaming: &Path, program: &str) -> Vec<PathBuf> {
    let own = match program {
        "claude" => vec![home.join(r".local\bin\claude.exe")],
        "codex" => {
            let current = home.join(r".codex\packages\standalone\current");
            vec![
                local.join(r"Programs\OpenAI\Codex\bin\codex.exe"),
                current.join(r"bin\codex.exe"),
                current.join("codex.exe"),
            ]
        }
        "cursor-agent" => program_files(&local.join(r"cursor-agent\cursor-agent")),
        "grok" => vec![home.join(r".grok\bin\grok.exe")],
        _ => vec![],
    };
    let npm = roaming.join("npm").join(format!("{program}.cmd"));
    own.into_iter().chain([npm]).collect()
}

/// The folders of a `PATH` value to look for programs in: the absolute ones. `.` (or `\x`, `C:x`)
/// is wherever a process stands, such as a worker's folder: a teammate's repository.
pub fn path_dirs(path: &OsStr) -> Vec<PathBuf> {
    let dirs = std::env::split_paths(path);
    dirs.filter(|d| d.is_absolute()).collect()
}

/// The files that run as the program `p`, in order: `p.exe`, then `p.cmd` (npm's shim). Never `p`
/// itself: npm puts a shell script there.
pub fn program_files(p: &Path) -> Vec<PathBuf> {
    [".exe", ".cmd"]
        .map(|ext| {
            let mut file = p.as_os_str().to_owned(); // `with_extension` would cut `2.1.312`
            file.push(ext);
            file.into()
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tool_is_looked_for_where_its_installers_put_it() {
        let home = Path::new(r"C:\Users\Ana María O'Neil");
        let (local, roaming) = (home.join("L"), home.join("R"));
        for (program, want) in [
            (
                "claude",
                vec![r".local\bin\claude.exe", r"R\npm\claude.cmd"],
            ),
            (
                "codex",
                vec![
                    r"L\Programs\OpenAI\Codex\bin\codex.exe",
                    r".codex\packages\standalone\current\bin\codex.exe",
                    r".codex\packages\standalone\current\codex.exe",
                    r"R\npm\codex.cmd",
                ],
            ),
            (
                "cursor-agent",
                vec![
                    r"L\cursor-agent\cursor-agent.exe",
                    r"L\cursor-agent\cursor-agent.cmd",
                    r"R\npm\cursor-agent.cmd",
                ],
            ),
            ("grok", vec![r".grok\bin\grok.exe", r"R\npm\grok.cmd"]),
            ("opencode", vec![r"R\npm\opencode.cmd"]),
        ] {
            let want: Vec<PathBuf> = want.into_iter().map(|p| home.join(p)).collect();
            assert_eq!(paths(home, &local, &roaming, program), want, "{program}");
        }
    }

    #[test]
    fn a_relative_path_entry_is_no_place_for_a_program() {
        let path = r".;C:\a;;bin;\b;C:c;..\d;D:\e f";
        assert_eq!(
            path_dirs(OsStr::new(path)),
            [r"C:\a", r"D:\e f"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_program_is_an_exe_then_a_shim_and_a_version_is_no_extension() {
        assert_eq!(
            program_files(Path::new(r"C:\v\2.1.312")),
            [r"C:\v\2.1.312.exe", r"C:\v\2.1.312.cmd"].map(PathBuf::from)
        );
    }
}
