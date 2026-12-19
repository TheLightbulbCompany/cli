//! Secrets sealed to this Windows account.

use std::io;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// What sealed bytes start with: the way they were sealed.
const MARK: &[u8] = b"LBK1";

/// `b` as it is kept on disk: only this account, on this computer, opens it (`unseal`).
pub fn seal(b: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = blob(&[])?;
    // SAFETY: `blob(b)` points at `b`, which lives across the call; `out` is for Windows to fill.
    let ok = unsafe {
        CryptProtectData(
            &blob(b)?,
            null(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok([MARK, &take(out)].concat())
}

/// What `seal` was given. Bytes it did not make are an error, never taken as they are.
pub fn unseal(b: &[u8]) -> io::Result<Vec<u8>> {
    let refused = |why: String| {
        io::Error::other(format!(
            "Windows could not open this computer's key. It opens only for the Windows account that made it. Run lightbulb leave, then join again with a new invite. ({why})"
        ))
    };
    let sealed = b
        .strip_prefix(MARK)
        .ok_or_else(|| refused("not a sealed key".into()))?;
    let mut out = blob(&[])?;
    // SAFETY: as in `seal`.
    let ok = unsafe {
        CryptUnprotectData(
            &blob(sealed)?,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if ok == 0 {
        return Err(refused(io::Error::last_os_error().to_string()));
    }
    Ok(take(out))
}

fn blob(b: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(b.len()).map_err(io::Error::other)?,
        pbData: b.as_ptr().cast_mut(), // only read
    })
}

/// The bytes Windows put in `out`, whose memory is wiped and freed.
fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    // SAFETY: a call that succeeded filled `cbData` bytes there, which nothing else uses.
    let there = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
    let b = there.to_vec();
    for x in there {
        // SAFETY: a byte of that memory; volatile, so that the write is not left out.
        unsafe { std::ptr::write_volatile(x, 0) };
    }
    // SAFETY: Windows allocated it for us to free, once.
    unsafe { LocalFree(out.pbData.cast()) };
    b
}
