//! What only Windows does, one concern a file. A body marked `windows: task N` is not written
//! yet: it says `Unsupported`, or the nearest answer its type allows.

pub mod files;
pub mod ipc;
pub mod proc;
mod process;
mod secret;
mod tools;

pub use process::*;
pub use secret::*;
pub use tools::*;

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx};

fn unsupported<T>() -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

/// `%USERPROFILE%`, else the account's profile folder.
pub fn home_dir() -> Option<PathBuf> {
    std::env::home_dir()
}

/// The account's home directory, whatever the environment says.
// windows: task 14
pub fn passwd_home() -> Option<PathBuf> {
    None
}

/// launchd's name for this user's domain: only code for macOS asks.
// windows: task 14
pub fn uid() -> u32 {
    0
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

/// Whether an interface other than loopback is up and can multicast.
// windows: task 11
pub fn multicast_up() -> bool {
    false
}

/// The folder where this user's daemons on this computer find each other.
// windows: task 11
pub fn same_computer_dir() -> Option<PathBuf> {
    None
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
