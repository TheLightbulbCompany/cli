//! Private files, links, and received files on Windows.

use super::unsupported;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_SUCCESS, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
    GetTokenInformation, SetTokenInformation, TokenOwner, TokenUser, ACCESS_ALLOWED_ACE, ACL,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, INHERIT_ONLY_ACE, OBJECT_INHERIT_ACE,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SE_DACL_PROTECTED, TOKEN_ADJUST_DEFAULT, TOKEN_OWNER, TOKEN_QUERY,
    TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, GetFileInformationByHandle, GetFileType, GetVolumeInformationByHandleW,
    ReOpenFile, BY_HANDLE_FILE_INFORMATION, FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TYPE_DISK, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The computer's own account (the services that index, back up and scan files).
const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";

/// Creates `p` (and its parents) for this user only; one that exists is narrowed.
pub fn private_dir(p: &Path) -> io::Result<()> {
    let p = std::path::absolute(p)?;
    let missing: Vec<&Path> = p.ancestors().take_while(|a| !a.exists()).collect();
    for dir in missing.into_iter().rev() {
        match new_private_dir(dir) {
            // Another process made it meanwhile: `p` itself is narrowed below.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            r => r?,
        }
    }
    if !p.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    own_what_we_create();
    make_private(&p)
}

/// Creates the folder `p` for this user only; one that exists is an error, and its parent must
/// be there.
pub fn new_private_dir(p: &Path) -> io::Result<()> {
    own_what_we_create();
    let sd = Descriptor::parse(&private_to_us(true)?)?;
    let attributes = sd.attributes();
    let name = wide(p)?;
    // SAFETY: a NUL-terminated path, and a descriptor that lives across the call.
    if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // A disk that keeps no access list (FAT) ignores the one above: that is found here.
    make_private(p)
}

/// `make_private`'s work, and an error names the file it is about.
fn named<T>(p: &Path, r: io::Result<T>) -> io::Result<T> {
    r.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", p.display())))
}

/// Makes `p` (a folder or a file) this user's only; one that belongs to another account is an
/// error. A folder that was open to others is closed first, and then everything inside it is made
/// this user's only too: on Windows a file can be opened by its path whatever its folder allows.
/// Until all of that worked the folder is not private (`is_private`), and the next call starts over.
// ponytail: what another account already holds open stays open to it until it lets go.
pub fn make_private(p: &Path) -> io::Result<()> {
    let open = |access| open_acl(p, access);
    let f = open(READ_CONTROL)?;
    if !f.metadata()?.is_dir() {
        return named(p, narrow(open).map(drop));
    }
    if only_ours(&f, true)? {
        return Ok(());
    }
    named(p, can_be_ours(&f))?;
    let me = user_sid()?;
    // Without the computer's own account's entry: the mark of a folder not done yet.
    set(&open, &format!("O:{me}D:P(A;OICI;FA;;;{me})"))?;
    narrow_inside(p)?;
    set(&open, &private_to_us(true)?)?;
    check(&f, true)
}

/// `make_private` for everything inside the folder `p`, following no link. What is removed
/// meanwhile is skipped.
// ponytail: opens every file once, so a worker's folder with a large checkout in it takes a while,
// only the first time it is found open to others. Nothing is written down to go on from.
fn narrow_inside(p: &Path) -> io::Result<()> {
    for e in std::fs::read_dir(p)? {
        let e = e?;
        let inside = e.path();
        let done = narrow(|access| {
            OpenOptions::new()
                .access_mode(access)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&inside)
        });
        // Of what was opened: a link or a junction is no folder there.
        let done = done.and_then(|f| Ok(f.metadata()?.is_dir()));
        match named(&inside, done) {
            Ok(true) => match narrow_inside(&inside) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                r => r?,
            },
            Ok(false) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// `make_private` for an open file.
pub fn make_private_open(f: &File) -> io::Result<()> {
    narrow(|access| {
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        // SAFETY: a live file handle; the result is checked before it is owned.
        let h = unsafe { ReOpenFile(f.as_raw_handle(), access, share, 0) };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle that nothing else closes.
        Ok(unsafe { OwnedHandle::from_raw_handle(h) }.into())
    })
    .map(drop)
}

/// Whether `p` is this user's only, as `make_private` leaves it.
pub fn is_private(p: &Path) -> io::Result<bool> {
    only_ours(&open_acl(p, READ_CONTROL)?, true)
}

/// A file `o` creates is this user's only: it inherits that from its folder (`private_dir`).
pub fn private(o: &mut OpenOptions) -> &mut OpenOptions {
    o
}

/// `o` follows no link at the path itself (the caller checks what it opened: `is_plain`).
/// Opening a pipe or a device never waits here.
pub fn no_follow(o: &mut OpenOptions) -> &mut OpenOptions {
    o.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
}

/// Opens `p` for reading; a link there is not followed (the caller checks what it opened:
/// `is_plain`). Not read through `no_follow`'s handle: that one goes around the program that keeps
/// the file's content (OneDrive), and Windows does not say what a file not on this computer then
/// reads as. An ordinary open has the content fetched, or fails.
pub fn open_nofollow(p: &Path) -> io::Result<File> {
    let itself = no_follow(OpenOptions::new().read(true)).open(p)?;
    if !is_plain(&itself)? {
        return Ok(itself);
    }
    let f = File::open(p)?;
    // Not a link put there since.
    if id_of(&f)? != id_of(&itself)? {
        return Err(io::Error::other(
            "the file was replaced while it was opened",
        ));
    }
    Ok(f)
}

/// `o` never waits on a pipe or a device, as no open here does; a link is followed.
pub fn no_wait(o: &mut OpenOptions) -> &mut OpenOptions {
    o
}

/// Whether `f` is a regular file: on a disk, and neither a folder nor a link. A file OneDrive
/// keeps is one, though it is a reparse point: only a tag that stands for another name makes a
/// link (`FileType::is_file`).
pub fn is_plain(f: &File) -> io::Result<bool> {
    // SAFETY: a live file handle.
    if unsafe { GetFileType(f.as_raw_handle()) } != FILE_TYPE_DISK {
        return Ok(false);
    }
    Ok(f.metadata()?.is_file())
}

/// Moves `from` over `to`, waiting up to 2 s for another program (an antivirus, an editor, a
/// sync client) to let go of either.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let r = std::fs::rename(from, to);
        let held = r.as_ref().is_err_and(|e| {
            let code = e.raw_os_error().map(|c| c as u32);
            matches!(code, Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED))
        });
        if !held || Instant::now() >= until {
            return r;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The (volume, index) of the file at `p`: another file there has another id.
pub fn file_id(p: &Path) -> io::Result<(u64, u64)> {
    id_of(&open_acl(p, 0)?)
}

fn id_of(f: &File) -> io::Result<(u64, u64)> {
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a live file handle and one out pointer.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = u64::from(i.nFileIndexHigh) << 32 | u64::from(i.nFileIndexLow);
    Ok((i.dwVolumeSerialNumber.into(), index))
}

/// Opens `p` (a file or a folder) for `access` to the object itself, not to what it holds.
fn open_acl(p: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(p)
}

/// `p` for a call that takes a wide string, in the form that may be longer than 260 characters.
pub(super) fn wide(p: &Path) -> io::Result<Vec<u16>> {
    let p = std::path::absolute(p)?;
    let kind = match p.components().next() {
        Some(Component::Prefix(x)) => Some(x.kind()),
        _ => None,
    };
    let (prefix, skip) = match kind {
        Some(Prefix::Disk(_)) => (r"\\?\", 0),
        Some(Prefix::UNC(..)) => (r"\\?\UNC\", 2),
        _ => ("", 0),
    };
    let path = p.as_os_str().encode_wide().skip(skip);
    Ok(prefix.encode_utf16().chain(path).chain([0]).collect())
}

/// A security descriptor Windows allocated.
pub(super) struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    pub(super) fn parse(sddl: &str) -> io::Result<Descriptor> {
        let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut sd = null_mut();
        // SAFETY: a NUL-terminated string and one out pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Descriptor(sd))
    }

    /// For a call that creates something; valid while `self` lives.
    pub(super) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }

    /// Its owner and access list, inside `self`.
    fn parts(&self) -> io::Result<(PSID, *mut ACL)> {
        let (mut owner, mut acl, mut present, mut defaulted) = (null_mut(), null_mut(), 0, 0);
        // SAFETY: a valid descriptor and out pointers.
        let ok = unsafe {
            GetSecurityDescriptorOwner(self.0, &mut owner, &mut defaulted) != 0
                && GetSecurityDescriptorDacl(self.0, &mut present, &mut acl, &mut defaulted) != 0
        };
        match ok {
            true => Ok((owner, acl)),
            false => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: Windows allocated it for us to free, once.
        unsafe { LocalFree(self.0) };
    }
}

/// Full control for this user and the computer's own account, nothing inherited, this user the
/// owner; what is made inside a `folder` inherits it.
fn private_to_us(folder: bool) -> io::Result<String> {
    let (me, inherit) = (user_sid()?, if folder { "OICI" } else { "" });
    Ok(format!(
        "O:{me}D:P(A;{inherit};FA;;;{me})(A;{inherit};FA;;;SY)"
    ))
}

/// Makes what `open` opens (for the access it is given), not what is inside it, this user's only.
/// Gives what it opened.
fn narrow(open: impl Fn(u32) -> io::Result<File>) -> io::Result<File> {
    let f = open(READ_CONTROL)?;
    if !only_ours(&f, false)? {
        can_be_ours(&f)?;
        set(&open, &private_to_us(f.metadata()?.is_dir())?)?;
        check(&f, false)?;
    }
    Ok(f)
}

fn no_access_lists() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "this disk cannot keep a file private to one user",
    )
}

/// Whether `f`'s disk keeps access lists (FAT and exFAT do not). One that will not say counts as
/// keeping them: what is set is read back anyway (`check`).
fn keeps_access_lists(f: &File) -> bool {
    let mut flags = 0;
    // SAFETY: a live file handle, one out pointer, and no buffers.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    };
    ok == 0 || flags & FILE_PERSISTENT_ACLS != 0
}

/// An error when `f` belongs to an account that is neither this user nor the computer's: what it
/// holds is not this user's, and an owner can always let itself back in.
fn can_be_ours(f: &File) -> io::Result<()> {
    // It would give an owner that is nobody's.
    if !keeps_access_lists(f) {
        return Err(no_access_lists());
    }
    let (owner, ..) = security_of(f)?;
    match &*owner {
        ADMINISTRATORS | SYSTEM => Ok(()),
        o if o == user_sid()? => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "this belongs to another Windows account; move or delete it, then run this again",
        )),
    }
}

/// The access list and owner `sddl` gives, on what `open` opens.
fn set(open: &impl Fn(u32) -> io::Result<File>, sddl: &str) -> io::Result<()> {
    let sd = Descriptor::parse(sddl)?;
    let (owner, acl) = sd.parts()?;
    // The access list first: it gives this user the right to take the ownership.
    for (access, what, owner, acl) in [
        (
            READ_CONTROL | WRITE_DAC,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            acl.cast_const(),
        ),
        (WRITE_OWNER, OWNER_SECURITY_INFORMATION, owner, null()),
    ] {
        let f = open(access)?;
        // SAFETY: a live file handle; `owner` and `acl` are null or inside `sd`, which lives
        // across the call.
        let e = unsafe {
            SetSecurityInfo(
                f.as_raw_handle(),
                SE_FILE_OBJECT,
                what,
                owner,
                null_mut(),
                acl,
                null(),
            )
        };
        if e != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
    }
    Ok(())
}

/// A disk that cannot keep an access list is an error, never taken for private.
fn check(f: &File, whole: bool) -> io::Result<()> {
    match only_ours(f, whole)? {
        true => Ok(()),
        false => Err(no_access_lists()),
    }
}

/// `f`'s owner, its access list (null: everyone is let in), and the descriptor that list is in.
fn security_of(f: &File) -> io::Result<(String, *mut ACL, Descriptor)> {
    let (mut owner, mut acl, mut sd) = (null_mut(), null_mut::<ACL>(), null_mut());
    // SAFETY: a live file handle and out pointers.
    let e = unsafe {
        GetSecurityInfo(
            f.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut sd,
        )
    };
    if e != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    // `owner` and `acl` point into it.
    let sd = Descriptor(sd);
    let owner = match owner.is_null() {
        true => String::new(),
        false => sid_text(owner)?,
    };
    Ok((owner, acl, sd))
}

/// Whether `f`, opened with `READ_CONTROL`, belongs to this user, and gives this user all and
/// nobody else but the computer's own account anything. A folder must also pass that on to what
/// is made inside it. With `whole` (a folder asked about for itself, not as part of one) it must
/// take nothing from the folder it is in, and have the entry `make_private` adds last.
fn only_ours(f: &File, whole: bool) -> io::Result<bool> {
    let (owner, acl, sd) = security_of(f)?;
    let me = user_sid()?;
    if acl.is_null() || owner != me {
        return Ok(false);
    }
    let (mut control, mut revision) = (0, 0);
    // SAFETY: a valid descriptor and out pointers.
    if unsafe { GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let folder = f.metadata()?.is_dir();
    let whole = whole && folder;
    if whole && control & SE_DACL_PROTECTED == 0 {
        return Ok(false);
    }
    let (mut mine, mut systems) = (false, false);
    // SAFETY: not null (above), and inside `sd`.
    for i in 0..unsafe { (*acl).AceCount } {
        let mut ace: *mut c_void = null_mut();
        // SAFETY: a valid access list, an index within it, and one out pointer.
        if unsafe { GetAce(acl, i.into(), &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let ace: *const ACCESS_ALLOWED_ACE = ace.cast();
        // SAFETY: every entry starts with this header.
        let header = unsafe { (*ace).Header };
        // 0 is "allow". Any other kind is not ours.
        if header.AceType != 0 {
            return Ok(false);
        }
        // SAFETY: an "allow" entry is this struct, its SID starting at `SidStart`.
        let (mask, sid) = unsafe { ((*ace).Mask, &raw const (*ace).SidStart) };
        let who = sid_text(sid.cast_mut().cast())?;
        if who != me && who != SYSTEM {
            return Ok(false);
        }
        systems |= who == SYSTEM;
        let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
        let flags = u32::from(header.AceFlags) & (inherit | INHERIT_ONLY_ACE);
        mine |= who == me
            && mask & FILE_ALL_ACCESS == FILE_ALL_ACCESS
            && if folder {
                flags == inherit
            } else {
                flags & INHERIT_ONLY_ACE == 0
            };
    }
    Ok(mine && (systems || !whole))
}

/// The SID that owns `pipe`, an open end of a named pipe.
pub(super) fn pipe_owner(pipe: HANDLE) -> io::Result<String> {
    let (mut owner, mut sd) = (null_mut(), null_mut());
    // SAFETY: a live pipe handle and out pointers.
    let e = unsafe {
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        )
    };
    if e != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    // `owner` points into it.
    let _sd = Descriptor(sd);
    match owner.is_null() {
        true => Err(io::ErrorKind::PermissionDenied.into()),
        false => sid_text(owner),
    }
}

fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: a valid SID and one out pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut len = 0;
    // SAFETY: NUL-terminated, so every read is at or before its end.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` characters were just read there.
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    // SAFETY: Windows allocated it for us to free, once.
    unsafe { LocalFree(text.cast()) };
    Ok(s)
}

/// This user's SID (`S-1-5-21-…`): the same in an administrator terminal.
pub(super) fn user_sid() -> io::Result<&'static str> {
    static SID: OnceLock<String> = OnceLock::new();
    if let Some(s) = SID.get() {
        return Ok(s);
    }
    let s = with_user(|_, sid| sid_text(sid))?;
    Ok(SID.get_or_init(|| s))
}

/// What this process and the ones it starts create belongs to this user from here on. In an
/// administrator terminal it would belong to the Administrators group.
fn own_what_we_create() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Refused: files there belong to the group, and the folder still gives this user all.
        let _ = with_user(|token, sid| {
            let owner = TOKEN_OWNER { Owner: sid };
            // SAFETY: a live token handle, and a struct of the size given.
            let ok = unsafe {
                SetTokenInformation(
                    token,
                    TokenOwner,
                    (&raw const owner).cast(),
                    size_of::<TOKEN_OWNER>() as u32,
                )
            };
            match ok {
                0 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            }
        });
    });
}

/// `f` of this process's token and the SID of the user it is for.
pub(super) fn with_user<T>(f: impl FnOnce(HANDLE, PSID) -> io::Result<T>) -> io::Result<T> {
    let mut token = null_mut();
    let access = TOKEN_QUERY | TOKEN_ADJUST_DEFAULT;
    // SAFETY: the current process's own pseudo handle, and one out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle that nothing else closes.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // Aligned for the struct, with room for it and the longest SID (68 bytes).
    let mut buf = [0u64; 16];
    let mut len = 0;
    // SAFETY: a live token handle; the buffer's size is passed alongside the pointer.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut len,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above filled a TOKEN_USER, whose SID is in `buf` too.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    f(token.as_raw_handle(), sid)
}

pub use crate::os::local_name::local_name;

/// Marks a delivered file as downloaded, as a browser does, so Windows asks before it runs. A
/// disk that keeps no streams (FAT) cannot hold the mark: an error.
pub fn mark_downloaded(p: &Path) -> io::Result<()> {
    let mut stream = p.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n")
}

/// Files have no permission bits here.
pub fn mode_of(_p: &Path) -> Option<u32> {
    None
}

/// Files have no permission bits here.
pub fn with_mode(o: &mut OpenOptions, _mode: u32) -> &mut OpenOptions {
    o
}

/// Whether `p` is a file: no permission bit says more here.
pub fn is_executable(p: &Path) -> bool {
    p.is_file()
}

/// Nothing to set: a file needs no permission bit to run here.
pub fn make_executable(_p: &Path) -> io::Result<()> {
    Ok(())
}

/// Whether this user owns `p`. Only a push into Claude Code asks, and none is tried here
/// (`PEER_PID`); an error refuses it.
pub fn is_ours(_p: &Path) -> io::Result<bool> {
    unsupported()
}

/// A link needs a privilege here: the install folder goes on PATH instead.
pub fn symlink(_target: &Path, _link: &Path) -> io::Result<()> {
    unsupported()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::resolve;
    use std::path::PathBuf;
    use std::process::Command;

    /// What PowerShell says of `p`: its owner, whether it takes nothing from its folder, and
    /// its entries.
    fn acl(p: &Path) -> (String, bool, Vec<String>) {
        const ASK: &str = "$ErrorActionPreference = 'Stop'; \
            $sid = [Security.Principal.SecurityIdentifier]; \
            $a = Get-Acl -LiteralPath $env:LB_PATH; \
            $a.GetOwner($sid).Value; $a.AreAccessRulesProtected; \
            $a.GetAccessRules($true, $true, $sid) | % { \
            \"$($_.IdentityReference.Value) $($_.AccessControlType) $($_.FileSystemRights)\" }";
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", ASK])
            .env("LB_PATH", p)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let mut lines = text.lines().map(|l| l.trim().to_string());
        let (owner, protected) = (lines.next().unwrap(), lines.next().unwrap());
        let mut entries: Vec<String> = lines.collect();
        entries.sort();
        (owner, protected == "True", entries)
    }

    /// This user's SID, as Windows' own program says it.
    fn me() -> String {
        let out = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.trim().rsplit('"').nth(1).unwrap().into()
    }

    fn ours() -> Vec<String> {
        let mut v = vec![
            format!("{} Allow FullControl", me()),
            format!("{SYSTEM} Allow FullControl"),
        ];
        v.sort();
        v
    }

    #[test]
    fn a_wide_path_has_the_long_form() {
        for (from, to) in [
            (r"C:\a\b", r"\\?\C:\a\b"),
            (r"C:/a/../b", r"\\?\C:\b"),
            (r"\\host\share\a", r"\\?\UNC\host\share\a"),
            (r"\\?\C:\a", r"\\?\C:\a"),
            (r"\\?\UNC\host\share\a", r"\\?\UNC\host\share\a"),
        ] {
            let got = wide(Path::new(from)).unwrap();
            assert_eq!(String::from_utf16(&got).unwrap(), format!("{to}\0"));
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("made");
        let name = wide(&p).unwrap();
        // SAFETY: a NUL-terminated path and no attributes.
        assert_ne!(unsafe { CreateDirectoryW(name.as_ptr(), null()) }, 0);
        assert!(p.is_dir());
    }

    #[test]
    fn a_private_folder_is_only_ours() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("parent").join("state");
        private_dir(&p).unwrap();
        for d in [&p, &dir.path().join("parent")] {
            assert_eq!(acl(d), (me(), true, ours()));
            assert!(is_private(d).unwrap());
        }
        let f = p.join("file");
        std::fs::write(&f, "x").unwrap();
        assert!(is_private(&f).unwrap());
        assert_eq!(acl(&f), (me(), false, ours()));
        let open = OpenOptions::new().append(true).open(&f).unwrap();
        make_private_open(&open).unwrap();
        // Once more, as every start does.
        private_dir(&p).unwrap();
        // A file where the folder should be.
        assert!(private_dir(&f).is_err());
    }

    /// The runner is an administrator with a full token: what it makes would belong to
    /// `BUILTIN\Administrators`.
    #[test]
    fn an_admin_terminal_leaves_files_owned_by_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state");
        private_dir(&p).unwrap();
        let f = p.join("file");
        std::fs::write(&f, "x").unwrap();
        for p in [&p, &f] {
            assert_eq!(acl(p).0, me());
        }
    }

    #[test]
    fn a_folder_others_can_read_is_not_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state");
        private_dir(&p).unwrap();
        let grant = |p: &Path| {
            let out = Command::new("icacls")
                .arg(p)
                .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        grant(&p);
        let f = p.join("file");
        std::fs::write(&f, "x").unwrap();
        assert!(!is_private(&p).unwrap());
        assert!(!is_private(&f).unwrap());
        make_private(&p).unwrap();
        assert!(is_private(&p).unwrap());
        // What was inside is repaired with it.
        assert!(is_private(&f).unwrap());
        assert_eq!(acl(&f).2, ours());
        // A file of its own, by path and opened.
        let out = dir.path().join("out");
        std::fs::write(&out, "x").unwrap();
        let everyone = |p: &Path| {
            let out = Command::new("icacls")
                .arg(p)
                .args(["/grant", "*S-1-1-0:R"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(!is_private(p).unwrap());
        };
        everyone(&out);
        make_private(&out).unwrap();
        assert!(is_private(&out).unwrap());
        everyone(&out);
        make_private_open(&File::open(&out).unwrap()).unwrap();
        assert!(is_private(&out).unwrap());
    }

    fn icacls(p: &Path, args: &[&str]) {
        let out = Command::new("icacls").arg(p).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[test]
    fn what_was_inside_an_open_folder_is_closed_too() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state");
        let sub = p.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        for f in [p.join("own-entry"), sub.join("deep")] {
            std::fs::write(&f, "x").unwrap();
            icacls(&f, &["/inheritance:d", "/grant", "*S-1-1-0:F"]);
        }
        // A link out of the folder is not followed.
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let theirs = outside.join("theirs");
        std::fs::write(&theirs, "x").unwrap();
        for p in [&outside, &theirs] {
            icacls(p, &["/grant", "*S-1-1-0:R"]);
        }
        let before = (acl(&outside), acl(&theirs));
        junction(&p.join("link"), &outside);
        private_dir(&p).unwrap();
        assert!(is_private(&p).unwrap());
        for f in [p.join("own-entry"), sub.join("deep")] {
            assert_eq!(acl(&f).2, ours());
            assert_eq!(acl(&f).0, me());
        }
        assert_eq!((acl(&outside), acl(&theirs)), before);
        // Anything made there from now on is private too.
        std::fs::write(sub.join("new"), "x").unwrap();
        assert!(is_private(&sub.join("new")).unwrap());
    }

    #[test]
    fn a_folder_of_another_account_is_refused() {
        // The "local service" account.
        const OTHER: [&str; 2] = ["/setowner", "*S-1-5-19"];
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("theirs");
        std::fs::create_dir(&p).unwrap();
        icacls(&p, &OTHER);
        assert!(private_dir(&p).is_err());
        assert_eq!(acl(&p).0, "S-1-5-19", "nothing is changed");
        // One of this user's that holds a file of theirs: refused each time, never private.
        let p = dir.path().join("ours");
        std::fs::create_dir(&p).unwrap();
        let f = p.join("theirs");
        std::fs::write(&f, "x").unwrap();
        icacls(&f, &OTHER);
        for _ in 0..2 {
            let e = private_dir(&p).unwrap_err().to_string();
            assert_eq!(
                e,
                format!(
                    "{}: this belongs to another Windows account; move or delete it, then run this again",
                    f.display()
                )
            );
            assert!(!is_private(&p).unwrap());
        }
        std::fs::remove_file(&f).unwrap();
        private_dir(&p).unwrap();
        assert!(is_private(&p).unwrap());
    }

    #[test]
    fn a_rename_waits_for_a_file_held_open() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        // Held as a program does that lets nobody delete it.
        let hold = || {
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&to)
                .unwrap()
        };
        let held = hold();
        let started = Instant::now();
        assert!(rename(&from, &to).is_err());
        let took = started.elapsed();
        assert!(
            took >= Duration::from_secs(2) && took < Duration::from_secs(4),
            "{took:?}"
        );
        assert_eq!(std::fs::read(&from).unwrap(), b"new", "nothing is lost");
        drop(held);
        let held = hold();
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            drop(held);
        });
        rename(&from, &to).unwrap();
        letting_go.join().unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        // What is not there is no reason to wait.
        let started = Instant::now();
        assert!(rename(&from, &to).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// A junction at `link` to the folder `target`; unlike a link it needs no privilege.
    fn junction(link: &Path, target: &Path) {
        let out = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[test]
    fn resolve_gives_no_verbatim_prefix() {
        assert_eq!(
            resolve(Path::new(r"C:\Windows\..\Windows")).unwrap(),
            PathBuf::from(r"C:\Windows")
        );
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("target"), dir.path().join("link"));
        std::fs::create_dir(&target).unwrap();
        junction(&link, &target);
        let resolved = resolve(&link).unwrap();
        assert_eq!(resolved, resolve(&target).unwrap());
        assert!(!resolved.to_string_lossy().starts_with(r"\\"));
    }

    #[test]
    fn no_follow_refuses_a_link_and_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        std::fs::write(at("file"), "x").unwrap();
        std::fs::create_dir(at("folder")).unwrap();
        std::os::windows::fs::symlink_file(at("file"), at("link")).unwrap();
        junction(&at("junction"), &at("folder"));
        let plain = |p: &Path| {
            no_follow(OpenOptions::new().read(true))
                .open(p)
                .and_then(|f| is_plain(&f))
                .unwrap_or(false)
        };
        assert!(plain(&at("file")));
        for p in ["link", "junction", "folder"] {
            assert!(!plain(&at(p)), "{p}");
        }
        assert!(!plain(Path::new(r"\\.\NUL")));
        // Followed, the link is the file.
        let f = no_wait(OpenOptions::new().read(true)).open(at("link"));
        assert!(is_plain(&f.unwrap()).unwrap());
    }

    /// Makes the file `p` a reparse point with `tag`, which no program here keeps.
    fn mark(p: &Path, tag: u32) {
        use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        // The tag, no content, and whose it is: any GUID, for a tag that is not Microsoft's.
        let mut b = tag.to_le_bytes().to_vec();
        b.extend([0; 4]);
        b.extend([7; 16]);
        let f = no_follow(OpenOptions::new().write(true)).open(p).unwrap();
        let mut n = 0;
        // SAFETY: a live file handle, a buffer with its length, and no overlapped call.
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                b.as_ptr().cast(),
                b.len() as u32,
                null_mut(),
                0,
                &mut n,
                null_mut(),
            )
        };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    }

    /// As OneDrive's files are: a reparse point that is no link. OneDrive itself is on the hand
    /// list.
    #[test]
    fn a_kept_file_is_a_file_and_one_nobody_can_fetch_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, link) = (dir.path().join("kept"), dir.path().join("link"));
        for p in [&kept, &link] {
            std::fs::write(p, "content").unwrap();
        }
        mark(&kept, 0x0000_1234);
        // The bit of a tag that stands for another name.
        mark(&link, 0x2000_1234);
        let itself = |p: &Path| no_follow(OpenOptions::new().read(true)).open(p).unwrap();
        assert!(is_plain(&itself(&kept)).unwrap());
        assert!(!is_plain(&itself(&link)).unwrap());
        // Its keeper is not running: refused, never read as it lies on the disk.
        println!("{}", open_nofollow(&kept).unwrap_err());
        assert!(!is_plain(&open_nofollow(&link).unwrap()).unwrap());
    }

    #[test]
    fn open_nofollow_reads_a_file_whole_and_gives_no_link_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        let text = "content ".repeat(10_000);
        std::fs::write(at("file"), &text).unwrap();
        // Its content comes through a filter from now on, as a cloud file's does.
        let out = Command::new("compact")
            .args(["/c", "/exe:lzx"])
            .arg(at("file"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let f = open_nofollow(&at("file")).unwrap();
        assert!(is_plain(&f).unwrap());
        assert!(io::read_to_string(f).unwrap() == text);
        std::os::windows::fs::symlink_file(at("file"), at("link")).unwrap();
        std::fs::create_dir(at("folder")).unwrap();
        junction(&at("junction"), &at("folder"));
        for p in ["link", "junction", "folder"] {
            let plain = open_nofollow(&at(p)).and_then(|f| is_plain(&f));
            assert!(!plain.unwrap_or(false), "{p}");
        }
    }

    #[test]
    fn a_long_path_opens() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir
            .path()
            .join("x".repeat(100))
            .join("y".repeat(100))
            .join("z".repeat(100));
        private_dir(&p).unwrap();
        assert!(is_private(&p).unwrap());
        let (f, g) = (p.join("f"), p.join("g"));
        std::fs::write(&f, "x").unwrap();
        rename(&f, &g).unwrap();
        assert_eq!(std::fs::read(&g).unwrap(), b"x");
        assert!(resolve(&g).unwrap().ends_with("g"));
    }

    #[test]
    fn a_replaced_file_has_another_id() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "x").unwrap();
        let id = file_id(&a).unwrap();
        assert_eq!(file_id(&a).unwrap(), id);
        assert_ne!(file_id(&b).unwrap(), id);
        rename(&b, &a).unwrap();
        assert_ne!(file_id(&a).unwrap(), id);
    }
}
