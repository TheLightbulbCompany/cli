//! What only Windows does, one concern a file. A body marked `windows: task N` is not written
//! yet: it says `Unsupported`, or the nearest answer its type allows.

mod dialog;
pub mod files;
mod firewall;
pub mod ipc;
pub mod proc;
mod process;
mod secret;
pub mod service;
mod tools;

pub use dialog::{ask_person, dialog_args, dialog_program};
pub use firewall::firewall_blocks;
pub use process::*;
pub use secret::*;
pub use service::{add_to_user_path, on_user_path};
pub use tools::*;

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx};
use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;

/// The system code page: how programs that predate Unicode, PowerShell 5.1 among them, read a file.
pub fn code_page() -> u32 {
    // SAFETY: takes nothing, only reads a setting.
    unsafe { windows_sys::Win32::Globalization::GetACP() }
}

fn unsupported<T>() -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

/// `%USERPROFILE%`, else the account's profile folder.
pub fn home_dir() -> Option<PathBuf> {
    std::env::home_dir()
}

/// The account's home directory, whatever the environment says.
pub fn passwd_home() -> Option<PathBuf> {
    files::with_user(|token, _| {
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        // SAFETY: a live token handle, and a buffer whose length is passed alongside it.
        if unsafe { GetUserProfileDirectoryW(token, buf.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(OsString::from_wide(&buf[..end]).into())
    })
    .ok()
}

/// The variable that names the home folder.
pub const HOME_VAR: &str = "USERPROFILE";

/// The program, as it is installed.
pub const PROGRAM: &str = "lightbulb.exe";
/// What is installed beside it: the starter (`bin/lightbulbw.rs`).
pub const HELPERS: &[&str] = &["lightbulbw.exe"];

/// This build's release asset (`install.ps1` picks the same one).
#[cfg(target_arch = "x86_64")]
pub const ASSET: &str = "lightbulb-windows-x86_64.zip";
#[cfg(target_arch = "aarch64")]
pub const ASSET: &str = "lightbulb-windows-arm64.zip";

/// The release key signs what is installed here (`cli::release_key`), not codesign.
pub const CODESIGNED: bool = false;

/// Nothing to check in the program itself (`CODESIGNED`).
pub fn verify_signature(_bin: &Path) -> crate::Result<()> {
    Ok(())
}

/// A worker ends with the daemon that started it (`proc::Group`).
pub const WORKERS_OUTLIVE_THE_DAEMON: bool = false;

/// Windows' own program `name`, by its full path: Git's `tar`, when it is first on PATH, opens
/// no zip.
pub fn system_program(name: &str) -> PathBuf {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut p = PathBuf::from(windows);
    p.extend(["System32", &format!("{name}.exe")]);
    p
}

/// `p` with links and `..` resolved, without the `\\?\` that programs and people do not expect;
/// it must exist.
pub fn resolve(p: &Path) -> io::Result<PathBuf> {
    Ok(without_verbatim(&std::fs::canonicalize(p)?))
}

fn without_verbatim(p: &Path) -> PathBuf {
    let mut parts = p.components();
    let Some(Component::Prefix(x)) = parts.next() else {
        return p.into();
    };
    let mut out = OsString::new();
    match x.kind() {
        Prefix::VerbatimDisk(d) => out.push(format!("{}:", char::from(d))),
        Prefix::VerbatimUNC(server, share) => {
            for s in [r"\\".as_ref(), server, r"\".as_ref(), share] {
                out.push(s);
            }
        }
        _ => return p.into(),
    }
    out.push(parts.as_path());
    out.into()
}

/// `secs` broken down in local time; `None` when there is none to be had. Asked of Windows, not
/// of C's `localtime`: that one takes `TZ` from the environment, where Git Bash puts a name it
/// cannot read.
pub fn local_tm(secs: i64) -> Option<libc::tm> {
    let ticks = u64::try_from(secs.checked_mul(10_000_000)?.checked_add(EPOCH as i64)?).ok()?;
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut t) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: pointers to locals; null is this computer's time zone.
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut t) != 0
    };
    let (y, m, d) = (t.wYear.into(), t.wMonth.into(), t.wDay.into());
    ok.then(|| libc::tm {
        tm_sec: t.wSecond.into(),
        tm_min: t.wMinute.into(),
        tm_hour: t.wHour.into(),
        tm_mday: d,
        tm_mon: m - 1,
        tm_year: y - 1900,
        tm_wday: t.wDayOfWeek.into(),
        tm_yday: day_of_year(y, m, d),
        tm_isdst: -1, // not told
    })
}

/// Days since 1 January of the same year.
fn day_of_year(y: i32, m: i32, d: i32) -> i32 {
    const BEFORE: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    BEFORE[m as usize - 1] + d - 1 + i32::from(leap && m > 2)
}

/// No permission here refuses a program the local network.
pub fn lan_refused(_e: &io::Error) -> bool {
    false
}

/// Whether an interface other than loopback would carry a multicast: Windows is asked which
/// address it would send one from (nothing is sent).
// ponytail: it asks about one route. With a VPN or a virtual switch (Hyper-V, WSL) that route can
// be theirs, and this says yes without a real local network; listing the adapters
// (`GetAdaptersAddresses`) and telling them apart would be the next step.
pub fn multicast_up() -> bool {
    use std::net::{Ipv4Addr, UdpSocket};
    let from = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|s| {
        s.connect(("224.0.0.251", 5353))?;
        s.local_addr()
    });
    from.is_ok_and(|a| !a.ip().is_loopback() && !a.ip().is_unspecified())
}

/// `%LOCALAPPDATA%\Lightbulb\local`, this user's only, where this user's daemons on this computer
/// find each other; one log line the first time it cannot be.
pub fn same_computer_dir() -> Option<PathBuf> {
    static OURS: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    static WARNED: std::sync::Once = std::sync::Once::new();
    if let Some(d) = OURS.get() {
        return Some(d.clone());
    }
    let local = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty());
    let local = local
        .map(PathBuf::from)
        .or_else(|| Some(passwd_home()?.join(r"AppData\Local")))?;
    let d = local.join(r"Lightbulb\local");
    if let Err(e) = files::private_dir(&d) {
        WARNED.call_once(|| {
            eprintln!(
                "net: {} cannot be kept private to this user ({e}); daemons on this computer are not found through it",
                d.display()
            )
        });
        return None;
    }
    Some(OURS.get_or_init(|| d).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verbatim_drive_or_share_is_rewritten() {
        for (from, to) in [
            (r"\\?\C:\a\b", r"C:\a\b"),
            (r"\\?\C:\", r"C:\"),
            (r"\\?\UNC\host\share\a", r"\\host\share\a"),
            (r"C:\a", r"C:\a"),
            (r"\\host\share\a", r"\\host\share\a"),
            (r"\\?\Volume{1}\a", r"\\?\Volume{1}\a"),
        ] {
            assert_eq!(without_verbatim(Path::new(from)), PathBuf::from(to));
        }
    }

    #[test]
    fn daemons_meet_in_a_private_folder() {
        let d = same_computer_dir().unwrap();
        assert!(d.ends_with(r"Lightbulb\local"), "{}", d.display());
        assert!(files::is_private(&d).unwrap());
    }

    #[test]
    fn local_time_is_the_wall_clock() {
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut wall = SYSTEMTIME::default();
        // SAFETY: one out pointer.
        unsafe { GetLocalTime(&mut wall) };
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
        let t = local_tm(now).unwrap();
        let minute = |y: i32, yday: i32, h: i32, m: i32| ((y * 366 + yday) * 24 + h) * 60 + m;
        let (y, m, d) = (wall.wYear.into(), wall.wMonth.into(), wall.wDay.into());
        let want = minute(
            y,
            day_of_year(y, m, d),
            wall.wHour.into(),
            wall.wMinute.into(),
        );
        let got = minute(t.tm_year + 1900, t.tm_yday, t.tm_hour, t.tm_min);
        assert!((got - want).abs() <= 1, "{got} {want}");
        assert_eq!((t.tm_mon + 1, t.tm_mday), (m, d));
        assert!(local_tm(i64::MAX).is_none());
    }

    #[test]
    fn days_are_counted_from_new_year() {
        assert_eq!(day_of_year(2023, 1, 1), 0);
        assert_eq!(day_of_year(2023, 3, 1), 59);
        assert_eq!(day_of_year(2024, 3, 1), 60);
        assert_eq!(day_of_year(2024, 12, 31), 365);
        assert_eq!(day_of_year(1900, 12, 31), 364);
    }
}
