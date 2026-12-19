//! Files on the envelope: only to a Spark address (`<member>/spark`), as an `assign` or a
//! `result`. A person stages them (`stage`, by sha256, 0600 in `<state>/files/`); the envelope
//! carries refs (`FileRef::wire`); the receiving computer fetches them once the message is
//! stored (`spark::release`, `fetch`), each on its own stream of the member connection; the
//! reader's `inbox` hands them over (`deliver_all`). Never opened or run here.

use crate::daemon::Daemon;
use crate::net::frames::{self, Frame};
use crate::store::{Message, Store};
use crate::{mail, net, os, Result};
use data_encoding::HEXLOWER;
use iroh::endpoint::Connection;
use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

/// At most this many files on one message.
pub const MAX_FILES: usize = 10;
/// At most this many bytes in one file (100 MiB).
pub const MAX_FILE_BYTES: u64 = 104_857_600;
/// At most this many bytes under `<state>/files`.
pub const MAX_STORE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// One file on an envelope: `"<sha256>:<size>:<name>"` on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    pub sha256: String,
    pub size: u64,
    pub name: String,
}

impl FileRef {
    /// `"<sha256: 64 lowercase hex>:<size>:<name>"`, split at the first two `:`; `None` for
    /// anything else, or a name that is not one safe file name (`name_ok`).
    pub fn parse(s: &str) -> Option<FileRef> {
        let mut parts = s.splitn(3, ':');
        let (sha256, size, name) = (parts.next()?, parts.next()?, parts.next()?);
        let digits = !size.is_empty() && size.bytes().all(|c| c.is_ascii_digit());
        if !is_sha(sha256) || !digits || !name_ok(name) {
            return None;
        }
        Some(FileRef {
            sha256: sha256.into(),
            size: size.parse().ok()?,
            name: name.into(),
        })
    }

    pub fn wire(&self) -> String {
        format!("{}:{}:{}", self.sha256, self.size, self.name)
    }
}

/// 64 lowercase hex digits.
fn is_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// One visible file name, never a path: 1..=255 bytes, no `/`, no leading `.` (no hidden
/// file such as `.zshenv`, and so not `.` or `..`), no control or invisible format characters
/// (which can disguise an extension), except the joiners U+200C and U+200D, which real Persian
/// and emoji names have.
fn name_ok(name: &str) -> bool {
    let format = |c: char| {
        matches!(c, '\u{061C}' | '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
    };
    (1..=255).contains(&name.len())
        && !name.contains('/')
        && !name.starts_with('.')
        && !name.chars().any(|c| c.is_control() || format(c))
}

/// `<state>/files` (there once `create_dir` made it).
pub fn dir(state: &Path) -> PathBuf {
    state.join("files")
}

/// `dir`, created 0700: before anything is written to it. On Windows a file is private only
/// through its folder, so a folder that cannot be made private is an error there; elsewhere each
/// file's own mode keeps it.
fn create_dir(state: &Path) -> std::io::Result<PathBuf> {
    let d = dir(state);
    let private = std::fs::create_dir_all(&d).and_then(|()| os::files::make_private(&d));
    if os::WINDOWS {
        private?;
    }
    Ok(d)
}

/// Opens `path` for reading without following a symlink there, and without waiting on a FIFO
/// (the caller checks what it opened).
fn open_nofollow(path: &Path) -> std::io::Result<File> {
    os::files::open_nofollow(path)
}

/// Copies the regular file at `path` (a symlink, directory or anything over `MAX_FILE_BYTES`
/// is refused) into the store as `<files>/<sha256>`, 0600, named `name` (default: its own).
pub fn stage(state: &Path, path: &Path, name: Option<&str>) -> Result<FileRef> {
    let name = match name {
        Some(n) => n.to_string(),
        None => path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("no file name")?
            .to_string(),
    };
    if !name_ok(&name) {
        return Err("bad file name".into());
    }
    let ok = |m: &std::fs::Metadata| m.file_type().is_file() && m.len() <= MAX_FILE_BYTES;
    if !ok(&std::fs::symlink_metadata(path)?) {
        return Err("not a regular file within the size cap".into());
    }
    let mut src = open_nofollow(path)?;
    // Checked again on what was opened: the path may have changed since.
    let m = src.metadata()?;
    if !os::files::is_plain(&src)? || !ok(&m) {
        return Err("not a regular file within the size cap".into());
    }
    let d = create_dir(state)?;
    let tmp = d.join(format!("{}.tmp", ulid::Ulid::generate()));
    let copied = (|| -> Result<FileRef> {
        let mut out =
            os::files::private(OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
        let mut hash = Sha256::new();
        let mut buf = vec![0; 64 * 1024];
        let mut size = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            // It grew while read.
            if size > MAX_FILE_BYTES {
                return Err("file over the size cap".into());
            }
            hash.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        // A file OneDrive still had to fetch is never sent cut.
        if os::WINDOWS && size < m.len() {
            return Err("only a part of the file could be read; open it once, then send it".into());
        }
        out.sync_all()?;
        let sha256 = HEXLOWER.encode(&hash.finalize());
        os::files::rename(&tmp, &d.join(&sha256))?;
        Ok(FileRef { sha256, size, name })
    })();
    if copied.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    copied
}

/// The refs `files` of a `kind` message to `to`: `unsupported` unless `to` is a Spark
/// address, `kind` an `assign` or `result`, at most `MAX_FILES`, each a valid ref within
/// `MAX_FILE_BYTES`. No files is always fine.
pub fn check(
    files: &[String],
    to: &str,
    kind: &str,
) -> std::result::Result<Vec<FileRef>, &'static str> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    if !crate::spark::is_spark(to)
        || !matches!(kind, "assign" | "result")
        || files.len() > MAX_FILES
    {
        return Err("unsupported");
    }
    files
        .iter()
        .map(|f| FileRef::parse(f).filter(|f| f.size <= MAX_FILE_BYTES))
        .collect::<Option<_>>()
        .ok_or("unsupported")
}

/// Whether the bytes under `<files>` plus `incoming` stay within `MAX_STORE_BYTES`.
pub fn room(state: &Path, incoming: u64) -> bool {
    let used: u64 = std::fs::read_dir(dir(state))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum();
    used.saturating_add(incoming) <= MAX_STORE_BYTES
}

/// Whether member `short`'s `incoming` files keep it within half the store: with each file
/// (once) of its messages whose copies are kept (`gc`), at its full size while the message
/// waits for it (`UNRELEASED`), else at what is on disk, its part included.
pub fn share_ok(
    store: &Store,
    state: &Path,
    short: &str,
    incoming: &[FileRef],
    now: i64,
) -> Result<bool> {
    let d = dir(state);
    let on_disk = |name: String| std::fs::symlink_metadata(d.join(name)).map_or(0, |m| m.len());
    let mut held: HashMap<String, u64> = HashMap::new();
    let mut hold = |sha: String, size: u64| {
        let n = held.entry(sha).or_default();
        *n = size.max(*n);
    };
    for f in incoming {
        hold(f.sha256.clone(), f.size);
    }
    let mut stmt = store.conn().prepare(&format!(
        "SELECT f.value, ({UNRELEASED}) FROM messages m, json_each(m.files) f \
         WHERE m.origin = ?1 AND (m.sent_at > ?2 OR ({UNRELEASED}) \
         OR EXISTS (SELECT 1 FROM mailbox b WHERE b.message_id = m.id))"
    ))?;
    let since = now - mail::HOLD_S as i64;
    let rows = stmt.query_map(params![format!("net:{short}"), since], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
    })?;
    for row in rows {
        let (wire, waits) = row?;
        let Some(f) = FileRef::parse(&wire) else {
            continue;
        };
        let size = if waits {
            f.size
        } else {
            on_disk(f.sha256.clone()) + on_disk(part_name(&f.sha256, short))
        };
        hold(f.sha256, size);
    }
    Ok(held.values().sum::<u64>() <= MAX_STORE_BYTES / 2)
}

/// The part of `sha256` that member `short` sends: its own, so one that sends other bytes
/// spoils no one else's.
fn part_name(sha256: &str, short: &str) -> String {
    format!("{sha256}.{short}.part")
}

/// Whether `<files>/<sha>` is here with `f.size` bytes.
pub fn have(state: &Path, f: &FileRef) -> bool {
    std::fs::symlink_metadata(dir(state).join(&f.sha256))
        .is_ok_and(|m| m.file_type().is_file() && m.len() == f.size)
}

/// Message `m`'s files for its reader, `[{sha256, name, size, path}]`: `deliver_all`, then,
/// when every file was delivered into `files_to`, `drop_copies` (as `ipc::inbox` does).
#[cfg(test)]
fn hand_over(
    store: &Store,
    state: &Path,
    m: &Message,
    files_to: Option<&Path>,
) -> Result<Vec<Value>> {
    let (out, delivered) = deliver_all(state, m, files_to);
    if delivered {
        drop_copies(store, state, m, &[])?;
    }
    Ok(out)
}

/// Message `m`'s files for its reader, with no store (run it off the async threads):
/// `[{sha256, name, size, path}]`, and whether every one was delivered into `files_to`. With
/// `files_to` (an existing directory), each is written to `<files_to>/<name>` (`<stem>
/// (n).<ext>` while that is taken; never through a symlink), under a name this system can hold,
/// and marked as downloaded; one that fails keeps the store path. `name` stays the sender's.
/// Without it, `path` is the store copy. A file not here (yet) has `path` null.
pub fn deliver_all(state: &Path, m: &Message, files_to: Option<&Path>) -> (Vec<Value>, bool) {
    let d = dir(state);
    let mut all = files_to.is_some();
    let mut out = vec![];
    for f in m.files.iter().filter_map(|f| FileRef::parse(f)) {
        let stored = d.join(&f.sha256);
        let path = match files_to {
            _ if !have(state, &f) => {
                all = false;
                None
            }
            None => Some(stored),
            Some(to) => match deliver(&stored, to, &f.name, os::files::mark_downloaded) {
                Ok(dest) => Some(dest),
                Err(e) => {
                    eprintln!("files: deliver {} of {}: {e}", f.sha256, m.id);
                    all = false;
                    Some(stored)
                }
            },
        };
        out.push(json!({
            "sha256": f.sha256, "name": f.name, "size": f.size,
            "path": path.map(|p| p.to_string_lossy().into_owned()),
        }));
    }
    (out, all)
}

/// Removes the store copies of `m`'s files that no other message needs now (`shared`), nor any
/// of `undelivered`: those taken with `m` whose reader was given store paths.
pub fn drop_copies(
    store: &Store,
    state: &Path,
    m: &Message,
    undelivered: &[&Message],
) -> Result<()> {
    let d = dir(state);
    let refs = |m: &Message| m.files.iter().filter_map(|f| FileRef::parse(f)).collect();
    let files: Vec<FileRef> = refs(m);
    let kept: Vec<FileRef> = undelivered.iter().flat_map(|m| refs(m)).collect();
    for f in files {
        if !kept.iter().any(|k| k.sha256 == f.sha256) && !shared(store, &m.id, &f.sha256)? {
            match std::fs::remove_file(d.join(&f.sha256)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Copies `stored` to a new file `name` (as `local_name` has it) in `to` (`<stem> (2).<ext>`,
/// `(3)` … while taken, the stem cut to stay within the system's 255): created fresh, so an
/// existing file or symlink there is never written (`fill`).
fn deliver(
    stored: &Path,
    to: &Path,
    name: &str,
    mark: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<PathBuf> {
    let name = &*os::files::local_name(name);
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && e.len() <= 32 => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let mut src = open_nofollow(stored)?;
    if !os::files::is_plain(&src)? {
        return Err("not a file".into());
    }
    for n in 1..10_000 {
        let dest = match n {
            1 => to.join(name),
            n => {
                let tail = format!(" ({n}){ext}");
                to.join(format!("{}{tail}", cut(stem, 255 - units(&tail))))
            }
        };
        let out = os::files::private(OpenOptions::new().write(true).create_new(true)).open(&dest);
        let out = match out {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Windows says access denied, not that it exists, where the name is a folder's.
            Err(_) if dest.symlink_metadata().is_ok() => continue,
            o => o?,
        };
        fill(&mut src, out, &dest, mark)?;
        return Ok(dest);
    }
    Err("no free name".into())
}

/// Copies `src` into the new file `out`, at `dest`. `mark`ed before its first byte: it has its
/// final name by now, and a copy cut off leaves it there. A disk that cannot hold the mark still
/// gets the file; a copy that fails leaves none.
fn fill(
    src: &mut impl std::io::Read,
    mut out: File,
    dest: &Path,
    mark: impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Err(e) = mark(dest) {
        eprintln!("files: {dest:?} is not marked as downloaded: {e}");
    }
    let copied = std::io::copy(src, &mut out);
    drop(out);
    if copied.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    copied.map(|_| ())
}

/// `s`'s length as a file name's is counted here: UTF-16 units on Windows, else bytes.
fn units(s: &str) -> usize {
    match os::WINDOWS {
        true => s.encode_utf16().count(),
        false => s.len(),
    }
}

/// As much of the start of `s` as is within `max` `units`.
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len();
    while units(&s[..end]) > max {
        end = s.floor_char_boundary(end - 1);
    }
    &s[..end]
}

/// Whether a message other than `id` still needs `sha`: one in a mailbox, a teammate's not yet
/// released to its (`UNRELEASED`), or one sent from this computer within `HOLD_S` (a teammate
/// may still fetch it, `may_serve`).
fn shared(store: &Store, id: &str, sha: &str) -> Result<bool> {
    let since = crate::daemon::ipc::now() as i64 - mail::HOLD_S as i64;
    Ok(store.conn().query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM messages m WHERE m.id != ?1 AND m.files LIKE ?2 \
             AND (EXISTS (SELECT 1 FROM mailbox b WHERE b.message_id = m.id) \
                  OR (m.origin LIKE 'net:%' AND {UNRELEASED}) \
                  OR (COALESCE(m.origin, 'local') = 'local' AND m.sent_at > ?3)))"
        ),
        params![id, format!("%\"{sha}:%"), since],
        |r| r.get(0),
    )?)
}

/// Deletes from `<files>` what no one needs at `now`: older than an hour (by mtime), listed by
/// no message sent within `HOLD_S` and by none in a mailbox. `.tmp`/`.part` files go by their
/// stem. How many went.
pub fn gc(store: &Store, state: &Path, now: i64) -> Result<usize> {
    let since = now - mail::HOLD_S as i64;
    let mut gone = 0;
    let entries = match std::fs::read_dir(dir(state)) {
        // No file was ever staged or fetched here.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        r => r?,
    };
    for e in entries {
        let e = e?;
        let name = e.file_name();
        let Some(stem) = name.to_str().map(|n| n.split('.').next().unwrap_or(n)) else {
            continue;
        };
        let mtime = e.metadata()?.modified()?;
        let age = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(now as u64);
        if age.duration_since(mtime).unwrap_or_default().as_secs() <= 3_600 {
            continue;
        }
        let needed: bool = store.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM messages m WHERE m.files LIKE ?1 \
             AND (m.sent_at > ?2 OR EXISTS (SELECT 1 FROM mailbox b WHERE b.message_id = m.id)))",
            params![format!("%\"{stem}:%"), since],
            |r| r.get(0),
        )?;
        // Anything that is not a file (a stray directory) is left, and the rest still go.
        if !needed && std::fs::remove_file(e.path()).is_ok() {
            gone += 1;
        }
    }
    Ok(gone)
}

/// Whether member `member_short` may fetch `sha256` from here at `now`: a message sent from
/// this computer to one of its addresses lists it, within `HOLD_S`.
pub fn may_serve(store: &Store, member_short: &str, sha256: &str, now: i64) -> Result<bool> {
    // No LIKE pattern in either (`json_each` reads the refs themselves, whatever a name holds).
    if !member_short.bytes().all(|c| c.is_ascii_alphanumeric()) || !is_sha(sha256) {
        return Ok(false);
    }
    Ok(store.conn().query_row(
        "SELECT EXISTS (SELECT 1 FROM messages m, json_each(m.files) f \
         WHERE COALESCE(m.origin, 'local') = 'local' AND m.to_key LIKE ?1 \
         AND substr(f.value, 1, 65) = ?2 AND m.sent_at > ?3)",
        params![
            format!("{member_short}/%"),
            format!("{sha256}:"),
            now - mail::HOLD_S as i64
        ],
        |r| r.get(0),
    )?)
}

/// `fetch`'s error for bytes that do not hash to the file's sha.
pub const MISMATCH: &str = "hash mismatch";
/// Bytes read or written at a time.
const CHUNK: usize = 64 * 1024;
/// How long a peer has to ask on a stream it opened.
const ASK: Duration = Duration::from_secs(10);
/// How long a file stream may go without a byte moving.
const IDLE: Duration = Duration::from_secs(30);
/// The longest one fetch may take (the next goes on from its part).
const FETCH: Duration = Duration::from_secs(30 * 60);

/// Serves member `member_key`'s file streams on `conn`, one at a time, until it closes.
pub async fn serve(d: Arc<Daemon>, member_key: String, conn: Connection) {
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        // Mail goes first.
        let _ = send.set_priority(-1);
        // A stream that fails is the peer's to open again.
        let _ = answer(&d, &member_key, &mut send, &mut recv).await;
    }
}

/// Writes `f` within `limit`: a peer may never give the stream credit.
async fn write_within(
    send: &mut (impl AsyncWrite + Unpin),
    f: &Frame,
    limit: Duration,
) -> Result<()> {
    timeout(limit, frames::write(send, f)).await?
}

/// Answers one `FileGet` from `member_key`: `not_found` unless `may_serve` says it may have the
/// file, the file is here and `offset` is within it.
async fn answer(
    d: &Daemon,
    member_key: &str,
    send: &mut (impl AsyncWrite + Unpin),
    recv: &mut (impl AsyncRead + Unpin),
) -> Result<()> {
    let Frame::FileGet { sha256, offset } = timeout(ASK, frames::read(recv)).await?? else {
        return Err("not a file_get".into());
    };
    let Some((mut file, size)) = to_serve(d, member_key, &sha256).filter(|(_, n)| offset <= *n)
    else {
        let (size, refused) = (0, Some("not_found".into()));
        return write_within(send, &Frame::FileHead { size, refused }, IDLE).await;
    };
    let refused = None;
    write_within(send, &Frame::FileHead { size, refused }, IDLE).await?;
    file.seek(SeekFrom::Start(offset))?;
    let mut file = file.take(size - offset);
    let mut buf = vec![0; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        timeout(IDLE, send.write_all(&buf[..n])).await??;
    }
}

/// The store's file `sha256`, opened, and its size, if `member_key` is a member that may have it.
fn to_serve(d: &Daemon, member_key: &str, sha256: &str) -> Option<(File, u64)> {
    if !is_sha(sha256) {
        return None;
    }
    let team = d.team.lock().unwrap();
    let short = team.roster.members.get(member_key)?.short.clone();
    drop(team);
    let now = crate::daemon::ipc::now() as i64;
    if !may_serve(&d.store.lock().unwrap(), &short, sha256, now).ok()? {
        return None;
    }
    let file = open_nofollow(&dir(&d.dir).join(sha256)).ok()?;
    if !os::files::is_plain(&file).ok()? {
        return None;
    }
    let size = file.metadata().ok()?.len();
    Some((file, size))
}

/// Appends what `r` yields to `part` until it holds `size` bytes (nothing past them is read),
/// then renames it to `<sha256>` beside it, 0600, if that is what the whole of it hashes to; a
/// mismatch deletes it. A stream that ends or stalls leaves the part to go on from.
pub async fn receive_into(
    mut r: impl AsyncRead + Unpin,
    part: &Path,
    size: u64,
    sha256: &str,
) -> Result<()> {
    if size > MAX_FILE_BYTES {
        return Err("file over the size cap".into());
    }
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    let mut out = os::files::no_follow(os::files::private(&mut options)).open(part)?;
    if !os::files::is_plain(&out)? {
        return Err("not a file".into());
    }
    os::files::make_private_open(&out)?;
    let mut held = out.metadata()?.len();
    let mut buf = vec![0; CHUNK];
    while held < size {
        let want = (size - held).min(CHUNK as u64) as usize;
        let n = timeout(IDLE, r.read(&mut buf[..want])).await??;
        if n == 0 {
            return Err("the stream ended early".into());
        }
        out.write_all(&buf[..n])?;
        held += n as u64;
    }
    let sum = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        out.sync_all()?;
        out.rewind()?;
        let mut hash = Sha256::new();
        std::io::copy(&mut out, &mut hash)?;
        Ok(HEXLOWER.encode(&hash.finalize()))
    })
    .await??;
    if sum != sha256 {
        std::fs::remove_file(part)?;
        return Err(MISMATCH.into());
    }
    let (from, to) = (part.to_path_buf(), part.with_file_name(sha256));
    // It can wait for another program to let go of the file.
    Ok(tokio::task::spawn_blocking(move || os::files::rename(&from, &to)).await??)
}

/// Fetches `f` from member `member_key` into the store, going on from the part an earlier try
/// left; nothing to do when it is here.
// ponytail: one file at a time per member (so one peer holds one stream and one part open, and
// never delays another's); by file if a big one ahead of a small one is ever felt.
pub async fn fetch(d: &Arc<Daemon>, member_key: &str, f: &FileRef) -> Result<()> {
    let one = d.key_lock(&format!("files:{member_key}"));
    let _one = one.lock().await;
    if have(&d.dir, f) {
        return Ok(());
    }
    let conn = d.peers.conn_of(member_key).ok_or("not connected")?;
    let part = create_dir(&d.dir)?.join(part_name(&f.sha256, net::short(member_key)));
    let mut offset = std::fs::symlink_metadata(&part).map_or(0, |m| m.len());
    if offset > f.size {
        std::fs::remove_file(&part)?;
        offset = 0;
    }
    if !room(&d.dir, f.size - offset) {
        return Err("no room".into());
    }
    let (mut send, mut recv) = timeout(IDLE, conn.open_bi()).await??;
    let sha256 = f.sha256.clone();
    write_within(&mut send, &Frame::FileGet { sha256, offset }, IDLE).await?;
    send.finish()?;
    match timeout(IDLE, frames::read(&mut recv)).await?? {
        Frame::FileHead {
            size,
            refused: None,
        } if size == f.size => {}
        Frame::FileHead { refused: None, .. } => return Err("another size".into()),
        _ => return Err("refused".into()),
    }
    timeout(FETCH, receive_into(recv, &part, f.size, &f.sha256)).await?
}

/// SQL: message `m` is stored here and not yet released to its mailbox (`spark::release`).
const UNRELEASED: &str = "NOT EXISTS (SELECT 1 FROM mailbox b WHERE b.message_id = m.id) \
    AND EXISTS (SELECT 1 FROM receipts r WHERE r.from_key = m.from_key \
                AND r.request_id = m.request_id AND r.state = 'stored')";

/// Whether message `id` is stored here and not yet released to its mailbox.
pub fn unreleased(store: &Store, id: &str) -> Result<bool> {
    Ok(store.conn().query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM messages m WHERE m.id = ?1 AND {UNRELEASED})"),
        [id],
        |r| r.get(0),
    )?)
}

/// The messages to this computer's Spark (`to`) stored and not yet released, by id: those still
/// waiting for their files, and any a stop caught between the two.
fn pending(store: &Store, to: &str) -> Result<Vec<String>> {
    let mut stmt = store.conn().prepare(&format!(
        "SELECT m.id FROM messages m WHERE m.to_key = ?1 AND {UNRELEASED} ORDER BY m.rowid"
    ))?;
    let ids = stmt.query_map([to], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// At the daemon's start: releases, or goes on fetching for, every message still waiting
/// (`pending`).
pub fn resume(d: &Arc<Daemon>) {
    let to = format!("{}/{}", d.identity.short, crate::spark::ADDRESS);
    let ids = pending(&d.store.lock().unwrap(), &to);
    match ids {
        Ok(ids) => ids.iter().for_each(|id| crate::spark::release(d, id)),
        Err(e) => eprintln!("files: resume: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[cfg(windows)] // its runners may make links
    use std::os::windows::fs::symlink_file as symlink;

    fn setup() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("state.db")).unwrap();
        create_dir(d.path()).unwrap();
        (d, s)
    }

    fn ok_ref() -> FileRef {
        FileRef {
            sha256: "a".repeat(64),
            size: 3,
            name: "x.txt".into(),
        }
    }

    /// A file `name` holding `body` in `d`.
    fn src_with(d: &Path, name: &str, body: &[u8]) -> PathBuf {
        let p = d.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    /// Message `id` from this computer to `to`, listing `files`, sent at `at`.
    fn put(s: &Store, id: &str, to: &str, files: &[&FileRef], at: i64) -> Message {
        let m = Message {
            id: id.into(),
            request_id: id.into(),
            from_key: "aaaaaaaaaaaa/terminal".into(),
            to_key: to.into(),
            kind: "assign".into(),
            origin: Some("local".into()),
            sent_at: at,
            files: files.iter().map(|f| f.wire()).collect(),
            ..Default::default()
        };
        s.put_message(&m).unwrap();
        m
    }

    #[test]
    fn file_ref_round_trips_and_rejects_bad_names() {
        let f = FileRef {
            sha256: "a".repeat(64),
            size: 3,
            name: "r: 1.pdf".into(),
        };
        assert_eq!(FileRef::parse(&f.wire()), Some(f));
        for bad in [
            "../x",
            "a/b",
            ".",
            "..",
            "",
            "x\0y",
            "x\ny",
            ".zshenv",
            ".envrc",
            "\u{202E}fdp.exe",
            "a\u{200B}b",
            "a\u{200E}b",
            "\u{2066}x",
            "a\u{200F}b",
            "a\u{061C}b",
            "a\u{2060}b",
            "a\u{FEFF}b",
        ] {
            assert_eq!(
                FileRef::parse(&format!("{}:3:{bad}", "a".repeat(64))),
                None,
                "{bad:?}"
            );
        }
        // Real names: Persian (a zero-width non-joiner) and a joined emoji.
        for good in ["می\u{200C}خواهم.pdf", "👩\u{200D}💻.png"] {
            assert!(
                FileRef::parse(&format!("{}:3:{good}", "a".repeat(64))).is_some(),
                "{good:?}"
            );
        }
        let long = "n".repeat(256);
        assert_eq!(
            FileRef::parse(&format!("{}:3:{long}", "a".repeat(64))),
            None
        );
        assert_eq!(FileRef::parse(&format!("{}:3:x", "A".repeat(64))), None);
        assert_eq!(FileRef::parse(&format!("{}:3:x", "a".repeat(63))), None);
        assert_eq!(FileRef::parse(&format!("{}:+3:x", "a".repeat(64))), None);
        assert_eq!(FileRef::parse(&format!("{}::x", "a".repeat(64))), None);
    }

    #[test]
    fn stage_copies_hashes_and_refuses_big_or_non_regular_files() {
        let (d, _s) = setup();
        let state = d.path();
        let src = src_with(state, "notes.txt", b"hello");
        let f = stage(state, &src, None).unwrap();
        assert_eq!(
            f.sha256,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!((f.size, f.name.as_str()), (5, "notes.txt"));
        let stored = dir(state).join(&f.sha256);
        assert_eq!(std::fs::read(&stored).unwrap(), b"hello");
        #[cfg(unix)] // unix only: there are no modes on Windows
        {
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&stored), 0o600);
            assert_eq!(mode(&dir(state)), 0o700);
        }
        for p in [&stored, &dir(state)] {
            assert!(os::files::is_private(p).unwrap(), "{p:?}");
        }
        assert_eq!(
            stage(state, &src, Some("shown.md")).unwrap().name,
            "shown.md"
        );
        assert!(stage(state, &src, Some("../up")).is_err());
        let link = state.join("link");
        symlink(&src, &link).unwrap();
        assert!(stage(state, &link, None).is_err());
        assert!(stage(state, state, None).is_err(), "a directory");
        assert!(stage(state, &state.join("missing"), None).is_err());
        let big = state.join("big");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        assert!(stage(state, &big, None).is_err());
        // Nothing left half-written.
        let left: Vec<_> = std::fs::read_dir(dir(state)).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[cfg(windows)]
    #[test]
    fn stage_takes_a_file_whole_and_refuses_a_link() {
        let (d, _s) = setup();
        let state = d.path();
        let src = src_with(state, "notes.txt", b"hello");
        let f = stage(state, &src, None).unwrap();
        assert_eq!((f.sha256.as_str(), f.size), (HELLO_SHA, 5));
        assert_eq!(std::fs::read(dir(state).join(HELLO_SHA)).unwrap(), b"hello");
        let link = state.join("link");
        std::os::windows::fs::symlink_file(&src, &link).unwrap();
        for p in [&link, state, Path::new(r"\\.\NUL")] {
            assert!(stage(state, p, Some("x")).is_err(), "{p:?}");
        }
    }

    #[test]
    fn check_refuses_files_to_non_spark_non_assign_result_and_over_ten() {
        let one = vec![ok_ref().wire()];
        assert_eq!(check(&[], "m/codex:x", "message"), Ok(vec![]));
        assert_eq!(check(&one, "m/codex:x", "message"), Err("unsupported"));
        assert_eq!(check(&one, "m/codex:x", "assign"), Err("unsupported"));
        assert_eq!(check(&one, "m/spark", "assign"), Ok(vec![ok_ref()]));
        assert!(check(&one, "m/spark", "result").is_ok());
        for kind in ["progress", "cancel", "message"] {
            assert_eq!(check(&one, "m/spark", kind), Err("unsupported"), "{kind}");
        }
        assert!(check(&vec![ok_ref().wire(); 10], "m/spark", "assign").is_ok());
        assert_eq!(
            check(&vec![ok_ref().wire(); 11], "m/spark", "assign"),
            Err("unsupported")
        );
        assert_eq!(
            check(&["x".into()], "m/spark", "assign"),
            Err("unsupported")
        );
        let big = FileRef {
            size: MAX_FILE_BYTES + 1,
            ..ok_ref()
        };
        assert_eq!(
            check(&[big.wire()], "m/spark", "assign"),
            Err("unsupported")
        );
    }

    #[test]
    fn room_refuses_past_the_store_cap() {
        let (d, _s) = setup();
        let state = d.path();
        assert!(room(state, MAX_STORE_BYTES));
        assert!(!room(state, MAX_STORE_BYTES + 1));
        std::fs::File::create(dir(state).join("b".repeat(64)))
            .unwrap()
            .set_len(10)
            .unwrap();
        assert!(room(state, MAX_STORE_BYTES - 10));
        assert!(!room(state, MAX_STORE_BYTES - 9));
    }

    #[test]
    fn hand_over_moves_renames_on_collision_and_keeps_shared_copies() {
        let (d, s) = setup();
        let state = d.path();
        let out = tempfile::tempdir().unwrap();
        let out = out.path();
        let f = stage(state, &src_with(state, "report.pdf", b"pdf"), None).unwrap();
        assert!(have(state, &f));
        assert!(!have(
            state,
            &FileRef {
                size: 4,
                ..f.clone()
            }
        ));
        let now = crate::daemon::ipc::now() as i64;
        // Two messages from a teammate (so no local send keeps a copy), both still waiting.
        let theirs = |id: &str| {
            let mut m = put(&s, id, "aaaaaaaaaaaa/spark", &[&f], now);
            s.conn()
                .execute(
                    "UPDATE messages SET origin = 'net:bbbbbbbbbbbb' WHERE id = ?1",
                    [id],
                )
                .unwrap();
            m.origin = Some("net:bbbbbbbbbbbb".into());
            s.put_mailbox(&m.to_key, &m.id, now, i64::MAX).unwrap();
            m
        };
        let (m1, m2) = (theirs("m1"), theirs("m2"));
        std::fs::write(out.join("report.pdf"), b"mine").unwrap();
        s.conn()
            .execute("DELETE FROM mailbox WHERE message_id = 'm1'", [])
            .unwrap();
        let v = hand_over(&s, state, &m1, Some(out)).unwrap();
        assert_eq!(v[0]["path"], out.join("report (2).pdf").to_str().unwrap());
        assert_eq!(
            (v[0]["name"].as_str(), v[0]["size"].as_u64()),
            (Some("report.pdf"), Some(3))
        );
        assert_eq!(v[0]["sha256"], f.sha256);
        assert_eq!(std::fs::read(out.join("report (2).pdf")).unwrap(), b"pdf");
        assert_eq!(std::fs::read(out.join("report.pdf")).unwrap(), b"mine");
        assert!(dir(state).join(&f.sha256).exists(), "m2 still needs it");
        // Once m2's mailbox row is gone, its hand_over moves the store copy away.
        s.conn()
            .execute("DELETE FROM mailbox WHERE message_id = 'm2'", [])
            .unwrap();
        let v = hand_over(&s, state, &m2, Some(out)).unwrap();
        assert_eq!(v[0]["path"], out.join("report (3).pdf").to_str().unwrap());
        assert!(!dir(state).join(&f.sha256).exists());
        #[cfg(target_os = "macos")]
        // unix only: a Mac's mark; for Windows' see `a_file_is_marked_before_its_first_byte_and_a_failed_copy_leaves_none`
        {
            let o = std::process::Command::new("xattr")
                .args(["-p", "com.apple.quarantine"])
                .arg(out.join("report (3).pdf"))
                .output()
                .unwrap();
            let q = String::from_utf8_lossy(&o.stdout);
            assert!(
                q.starts_with("0081;") && q.trim_end().ends_with(";Lightbulb;"),
                "{q}"
            );
        }
        // Without `files_to`, the store path (nothing moves).
        let g = stage(state, &src_with(state, "g.txt", b"g"), None).unwrap();
        let m3 = put(&s, "m3", "aaaaaaaaaaaa/spark", &[&g], now);
        let v = hand_over(&s, state, &m3, None).unwrap();
        assert_eq!(v[0]["path"], dir(state).join(&g.sha256).to_str().unwrap());
        assert!(dir(state).join(&g.sha256).exists());
    }

    #[test]
    fn hand_over_copies_while_a_local_send_to_a_teammate_lists_the_sha() {
        let (d, s) = setup();
        let state = d.path();
        let out = tempfile::tempdir().unwrap();
        let f = stage(state, &src_with(state, "a.txt", b"a"), None).unwrap();
        let now = crate::daemon::ipc::now() as i64;
        let mine = put(&s, "m1", "aaaaaaaaaaaa/spark", &[&f], now);
        put(&s, "t1", "bbbbbbbbbbbb/spark", &[&f], now);
        hand_over(&s, state, &mine, Some(out.path())).unwrap();
        assert!(
            dir(state).join(&f.sha256).exists(),
            "the teammate may still fetch it"
        );
    }

    #[test]
    fn a_failed_file_keeps_its_store_path_and_every_store_copy() {
        let (d, s) = setup();
        let state = d.path();
        let out = tempfile::tempdir().unwrap();
        let ok = stage(state, &src_with(state, "ok.txt", b"ok"), None).unwrap();
        let bad = stage(state, &src_with(state, "bad.txt", b"bad"), None).unwrap();
        let unreadable = dir(state).join(&bad.sha256);
        #[cfg(unix)]
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Held by a program that shares it with nobody.
        #[cfg(windows)]
        let _held = {
            use std::os::windows::fs::OpenOptionsExt;
            let mut o = OpenOptions::new();
            o.read(true).share_mode(0).open(&unreadable).unwrap()
        };
        let m = put(&s, "m1", "aaaaaaaaaaaa/spark", &[&ok, &bad], 1);
        let v = hand_over(&s, state, &m, Some(out.path())).unwrap();
        assert_eq!(v[0]["path"], out.path().join("ok.txt").to_str().unwrap());
        assert_eq!(v[1]["path"], unreadable.to_str().unwrap());
        assert!(!out.path().join("bad.txt").exists(), "no half-written copy");
        assert!(
            dir(state).join(&ok.sha256).exists(),
            "kept until the whole message is delivered"
        );
    }

    #[test]
    fn a_renamed_copy_stays_within_255_bytes() {
        let (d, s) = setup();
        let state = d.path();
        let out = tempfile::tempdir().unwrap();
        let name = format!("{}.txt", "a".repeat(251));
        std::fs::write(out.path().join(&name), b"mine").unwrap();
        let f = stage(state, &src_with(state, "x", b"x"), Some(&name)).unwrap();
        let m = put(&s, "m1", "aaaaaaaaaaaa/spark", &[&f], 1);
        let v = hand_over(&s, state, &m, Some(out.path())).unwrap();
        let p = PathBuf::from(v[0]["path"].as_str().unwrap());
        let got = p.file_name().unwrap().to_str().unwrap();
        assert!(got.len() <= 255 && got.ends_with(" (2).txt"), "{got}");
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
    }

    #[cfg(unix)] // unix only: there are no FIFOs on Windows
    #[test]
    fn opening_a_fifo_never_hangs() {
        let d = tempfile::tempdir().unwrap();
        let fifo = d.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let opened = open_nofollow(&fifo).map(|f| f.metadata().unwrap().file_type().is_file());
            let _ = tx.send(opened.ok());
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(2));
        assert_eq!(got, Ok(Some(false)), "opened at once, and not a file");
    }

    #[test]
    fn hand_over_never_writes_through_a_symlink() {
        let (d, s) = setup();
        let state = d.path();
        let out = tempfile::tempdir().unwrap();
        let victim = state.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        symlink(&victim, out.path().join("x.txt")).unwrap();
        let f = stage(state, &src_with(state, "x.txt", b"x"), None).unwrap();
        let m = put(&s, "m1", "aaaaaaaaaaaa/spark", &[&f], 1);
        let v = hand_over(&s, state, &m, Some(out.path())).unwrap();
        assert_eq!(v[0]["path"], out.path().join("x (2).txt").to_str().unwrap());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    }

    /// A message whose files are called `names`, each of them holding its own name, handed over
    /// into `out`: the names they got there.
    fn handed(out: &Path, names: &[&str]) -> Vec<String> {
        let (d, s) = setup();
        let state = d.path();
        let staged = |n: &&str| {
            let src = src_with(state, "src", n.as_bytes());
            stage(state, &src, Some(n)).unwrap()
        };
        let files: Vec<FileRef> = names.iter().map(staged).collect();
        let refs: Vec<&FileRef> = files.iter().collect();
        let m = put(&s, "m1", "aaaaaaaaaaaa/spark", &refs, 1);
        let v = hand_over(&s, state, &m, Some(out)).unwrap();
        let written = |(v, sent): (&Value, &&str)| {
            assert_eq!(v["name"], *sent, "the sender's name is shown");
            let p = Path::new(v["path"].as_str().unwrap());
            assert_eq!(p.parent(), Some(out), "{v}");
            assert_eq!(std::fs::read(p).unwrap(), sent.as_bytes(), "{v}");
            p.file_name().unwrap().to_str().unwrap().to_string()
        };
        let got: Vec<String> = v.iter().zip(names).map(written).collect();
        // Those files and no others: nothing went to a stream, a device or another folder.
        let there = std::fs::read_dir(out).unwrap();
        let mut there: Vec<String> = there
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let mut sorted = got.clone();
        there.sort();
        sorted.sort();
        assert_eq!(there, sorted);
        got
    }

    /// Whether `p` has this system's mark of a download (Linux has none).
    fn is_marked(p: &Path) -> bool {
        if os::WINDOWS {
            return Path::new(&format!("{}:Zone.Identifier", p.display())).exists();
        }
        let mut xattr = std::process::Command::new("/usr/bin/xattr");
        xattr.args(["-p", "com.apple.quarantine"]).arg(p);
        cfg!(target_os = "linux") || xattr.output().unwrap().status.success()
    }

    /// A copy whose file has no mark when it starts could be opened without a warning.
    #[test]
    fn a_file_is_marked_before_its_first_byte_and_a_failed_copy_leaves_none() {
        struct Cut<'a>(&'a Path, usize);
        impl std::io::Read for Cut<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                assert!(is_marked(self.0));
                self.1 += 1;
                match self.1 {
                    1 => {
                        b[0] = b'x';
                        Ok(1)
                    }
                    _ => Err(std::io::ErrorKind::ConnectionReset.into()),
                }
            }
        }
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("run.exe");
        let out = File::create_new(&dest).unwrap();
        let mut src = Cut(&dest, 0);
        let mark = os::files::mark_downloaded;
        assert!(fill(&mut src, out, &dest, mark).is_err());
        assert_eq!(src.1, 2, "it failed after a byte was written");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        // What is written after the mark does not take it away.
        let stored = src_with(d.path(), "stored", b"x");
        let dest = deliver(&stored, d.path(), "x.txt", mark).unwrap();
        assert!(is_marked(&dest));
        assert_eq!(std::fs::read(&dest).unwrap(), b"x");
    }

    /// Also on a disk that keeps no extended attributes or streams (FAT).
    #[test]
    fn a_disk_without_streams_still_gets_the_file() {
        let d = tempfile::tempdir().unwrap();
        let stored = src_with(d.path(), "stored", b"x");
        let cannot = |_: &Path| Err(std::io::ErrorKind::Unsupported.into());
        let dest = deliver(&stored, d.path(), "x.txt", cannot).unwrap();
        assert_eq!(dest, d.path().join("x.txt"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"x");
    }

    #[cfg(unix)] // unix only: it is about the names that Windows refuses
    #[test]
    fn a_name_only_windows_refuses_is_kept() {
        let out = tempfile::tempdir().unwrap();
        let names = ["a:b.txt", "NUL", r"a\b", "x. .", "q?"];
        assert_eq!(handed(out.path(), &names), names);
    }

    #[cfg(windows)]
    #[test]
    fn the_message_still_shows_the_senders_name() {
        let out = tempfile::tempdir().unwrap();
        let sent = [
            "x.txt:evil.exe",
            "NUL.txt",
            r"a\..\x.bat",
            "run.exe. .",
            "é🎉",
        ];
        let got = handed(out.path(), &sent);
        assert_eq!(
            got,
            ["x.txt_evil.exe", "_NUL.txt", "a_.._x.bat", "run.exe", "é🎉"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn two_names_that_clean_to_one_do_not_collide() {
        let out = tempfile::tempdir().unwrap();
        assert_eq!(handed(out.path(), &["a:b", "a?b"]), ["a_b", "a_b (2)"]);
    }

    #[cfg(windows)]
    #[test]
    fn case_alone_is_a_collision() {
        let out = tempfile::tempdir().unwrap();
        let got = handed(out.path(), &["A.txt", "a.txt", "É.txt", "é.txt"]);
        assert_eq!(got, ["A.txt", "a (2).txt", "É.txt", "é (2).txt"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_long_name_is_cut_by_its_characters() {
        let out = tempfile::tempdir().unwrap();
        // 252 bytes, 84 characters: far from full.
        let name = format!("{}.txt", "語".repeat(82));
        let numbered = format!("{} (2).txt", "語".repeat(82));
        std::fs::write(out.path().join(&name), "mine").unwrap();
        let d = tempfile::tempdir().unwrap();
        let stored = src_with(d.path(), "stored", b"x");
        let dest = deliver(&stored, out.path(), &name, |_| Ok(())).unwrap();
        assert_eq!(dest, out.path().join(numbered));
        // A device's name as long as a name may be.
        let name = format!("NUL.{}.txt", "a".repeat(247));
        for _ in 0..2 {
            let dest = deliver(&stored, out.path(), &name, os::files::mark_downloaded).unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"x");
            let got = dest.file_name().unwrap().to_str().unwrap();
            assert!(got.len() == 255 && got.ends_with(".txt"), "{got}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_received_file_is_marked_downloaded() {
        let out = tempfile::tempdir().unwrap();
        handed(out.path(), &["run.exe"]);
        let p = out.path().join("run.exe");
        let mark = format!("{}:Zone.Identifier", p.display());
        assert_eq!(
            std::fs::read(mark).unwrap(),
            b"[ZoneTransfer]\r\nZoneId=3\r\n"
        );
        assert_eq!(
            std::fs::read(&p).unwrap(),
            b"run.exe",
            "its bytes are its own"
        );
    }

    #[cfg(windows)]
    #[test]
    fn delivery_never_goes_through_a_junction_or_link() {
        let (d, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (folder, gone) = (d.path().join("folder"), d.path().join("gone"));
        std::fs::create_dir(&folder).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([&out.path().join("j.txt"), &folder])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        // A link to nothing yet: writing through it would make its target.
        symlink(&gone, out.path().join("l.txt")).unwrap();
        let stored = src_with(d.path(), "stored", b"x");
        for (name, got) in [("j.txt", "j (2).txt"), ("l.txt", "l (2).txt")] {
            let dest = deliver(&stored, out.path(), name, os::files::mark_downloaded)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(dest, out.path().join(got));
        }
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        assert!(!gone.exists());
    }

    #[test]
    fn gc_keeps_referenced_and_young_files() {
        let (d, s) = setup();
        let state = d.path();
        let now = crate::daemon::ipc::now() as i64;
        let stage_one = |body: &[u8]| stage(state, &src_with(state, "f", body), None).unwrap();
        let (kept, young, old, waiting) = (
            stage_one(b"1"),
            stage_one(b"2"),
            stage_one(b"3"),
            stage_one(b"4"),
        );
        let tmp = dir(state).join("x.tmp");
        std::fs::write(&tmp, b"t").unwrap();
        let two_hours_ago = |p: &Path| {
            let t = std::time::UNIX_EPOCH + Duration::from_secs(now as u64 - 7_200);
            let f = OpenOptions::new().write(true).open(p).unwrap();
            f.set_modified(t).unwrap();
        };
        for f in [&kept, &old, &waiting] {
            two_hours_ago(&dir(state).join(&f.sha256));
        }
        two_hours_ago(&tmp);
        // Sent recently; and one long ago but still in a mailbox.
        put(&s, "m1", "aaaaaaaaaaaa/spark", &[&kept], now);
        let w = put(&s, "m2", "aaaaaaaaaaaa/spark", &[&waiting], 1);
        s.put_mailbox(&w.to_key, &w.id, 1, i64::MAX).unwrap();
        assert_eq!(gc(&s, state, now).unwrap(), 2);
        let there = |f: &FileRef| dir(state).join(&f.sha256).exists();
        assert!(there(&kept) && there(&young) && there(&waiting));
        assert!(!there(&old) && !tmp.exists());
        // Past `HOLD_S`, the sent one goes too (and the young one is old by then).
        assert_eq!(gc(&s, state, now + mail::HOLD_S as i64 + 1).unwrap(), 2);
        assert!(!there(&kept) && !there(&young) && there(&waiting));
    }

    #[test]
    fn may_serve_only_to_the_member_it_was_sent_to() {
        let (_d, s) = setup();
        let f = ok_ref();
        let sha = f.sha256.clone();
        let now = 1_000;
        put(&s, "m1", "bbbbbbbbbbbb/spark", &[&f], now);
        assert!(may_serve(&s, "bbbbbbbbbbbb", &sha, now).unwrap());
        assert!(!may_serve(&s, "cccccccccccc", &sha, now).unwrap());
        assert!(!may_serve(&s, "bbbbbbbbbbbb", &sha, now + mail::HOLD_S as i64 + 1).unwrap());
        assert!(!may_serve(&s, "bbbbbbbbbbbb", &"c".repeat(64), now).unwrap());
        assert!(
            !may_serve(&s, "bbbbbbbbbbbb", "%", now).unwrap(),
            "no LIKE pattern"
        );
        // A file merely named after another sha does not open that one.
        let other = "d".repeat(64);
        let named = FileRef {
            name: other.clone(),
            ..ok_ref()
        };
        put(&s, "m2", "bbbbbbbbbbbb/spark", &[&named], now);
        assert!(!may_serve(&s, "bbbbbbbbbbbb", &other, now).unwrap());
        let quoted = FileRef {
            name: format!("x\"{other}:3:y"),
            ..ok_ref()
        };
        put(&s, "m3", "bbbbbbbbbbbb/spark", &[&quoted], now);
        assert!(!may_serve(&s, "bbbbbbbbbbbb", &other, now).unwrap());
        // A message that arrived from a teammate is not ours to serve.
        s.conn()
            .execute("UPDATE messages SET origin = 'net:bbbbbbbbbbbb'", [])
            .unwrap();
        assert!(!may_serve(&s, "bbbbbbbbbbbb", &sha, now).unwrap());
    }

    #[test]
    fn a_message_without_files_stores_null() {
        let (_d, s) = setup();
        put(&s, "m1", "b/spark", &[], 1);
        let raw: Option<String> = s
            .conn()
            .query_row("SELECT files FROM messages WHERE id = 'm1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(raw, None);
        let f = ok_ref();
        put(&s, "m2", "b/spark", &[&f], 1);
        assert_eq!(s.message("m2").unwrap().unwrap().files, vec![f.wire()]);
    }

    const HELLO_SHA: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    #[tokio::test]
    async fn receive_into_resumes_from_the_part_and_checks_the_hash() {
        let (d, _s) = setup();
        let state = d.path();
        let (part, part2) = (dir(state).join("1.part"), dir(state).join("2.part"));
        std::fs::write(&part, b"hel").unwrap();
        receive_into(&b"lo"[..], &part, 5, HELLO_SHA).await.unwrap();
        let stored = dir(state).join(HELLO_SHA);
        assert_eq!(std::fs::read(&stored).unwrap(), b"hello");
        #[cfg(unix)] // unix only: there are no modes on Windows
        {
            let mode = std::fs::metadata(&stored).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(os::files::is_private(&stored).unwrap());
        assert!(!part.exists());
        std::fs::remove_file(&stored).unwrap();
        std::fs::write(&part2, b"hel").unwrap();
        assert!(receive_into(&b"LO"[..], &part2, 5, HELLO_SHA)
            .await
            .is_err());
        assert!(!part2.exists() && !stored.exists());
    }

    #[tokio::test]
    async fn receive_into_keeps_a_cut_part_and_reads_no_more_than_the_size() {
        let (d, _s) = setup();
        let part = dir(d.path()).join("1.part");
        assert!(receive_into(&b"hel"[..], &part, 5, HELLO_SHA)
            .await
            .is_err());
        assert_eq!(std::fs::read(&part).unwrap(), b"hel", "kept to resume");
        // What a peer sends past the size is never read.
        let mut more = &b"lo and a lot more"[..];
        receive_into(&mut more, &part, 5, HELLO_SHA).await.unwrap();
        assert_eq!(more, b" and a lot more");
        let over = receive_into(&b"x"[..], &part, MAX_FILE_BYTES + 1, HELLO_SHA).await;
        assert!(over.is_err() && !part.exists());
        // Never through a symlink.
        let victim = d.path().join("victim");
        std::fs::write(&victim, b"").unwrap();
        symlink(&victim, &part).unwrap();
        assert!(receive_into(&b"hello"[..], &part, 5, HELLO_SHA)
            .await
            .is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"");
    }

    /// `m`, as it arrived from teammate `bbbbbbbbbbbb` with receipt `state`.
    fn from_net(s: &Store, m: &Message, state: mail::State) {
        s.conn()
            .execute(
                "UPDATE messages SET origin = 'net:bbbbbbbbbbbb' WHERE id = ?1",
                [&m.id],
            )
            .unwrap();
        mail::advance(
            s.conn(),
            &m.from_key,
            &m.request_id,
            state,
            None,
            None,
            m.sent_at as u64,
        )
        .unwrap();
    }

    #[test]
    fn one_member_holds_at_most_half_the_store() {
        let (d, s) = setup();
        let state = d.path();
        let to = "aaaaaaaaaaaa/spark";
        let now = crate::daemon::ipc::now() as i64;
        let file = |c: char, n: usize| FileRef {
            sha256: format!("{c}{n:063}"),
            size: MAX_FILE_BYTES,
            name: "x".into(),
        };
        let ten = |c: char| (0..10).map(|n| file(c, n)).collect::<Vec<_>>();
        let fits = |short: &str, f: &[FileRef]| share_ok(&s, state, short, f, now).unwrap();
        let bob = "bbbbbbbbbbbb";
        assert!(fits(bob, &ten('a')), "a full message fits");
        // Expected: stored here, not fetched yet.
        let waits = ten('a');
        let m = put(&s, "m1", to, &waits.iter().collect::<Vec<_>>(), now);
        from_net(&s, &m, mail::State::Stored);
        assert!(!fits(bob, &[file('b', 0)]));
        assert!(fits(bob, &[file('a', 0)]), "the same file counts once");
        assert!(fits("cccccccccccc", &ten('b')), "another member's share");
        // Given up: only what is on disk counts, a part too.
        from_net(&s, &m, mail::State::Expired);
        assert!(fits(bob, &[file('b', 0)]));
        let sized = |name: String| {
            let f = File::create(dir(state).join(name)).unwrap();
            f.set_len(MAX_FILE_BYTES).unwrap();
        };
        (0..9).for_each(|n| sized(file('a', n).sha256));
        sized(format!("{}.{bob}.part", file('a', 9).sha256));
        assert!(!fits(bob, &[file('b', 0)]));
        assert!(fits("cccccccccccc", &ten('b')));
    }

    #[tokio::test]
    async fn a_frame_a_peer_never_takes_is_given_up() {
        // One byte of credit, never read.
        let (mut tx, _rx) = tokio::io::duplex(1);
        let (size, refused) = (0, None);
        let f = Frame::FileHead { size, refused };
        let wrote = write_within(&mut tx, &f, Duration::from_millis(50));
        let wrote = timeout(Duration::from_secs(5), wrote).await;
        assert!(wrote.expect("given up").is_err());
    }

    #[test]
    fn pending_lists_what_is_stored_and_not_released() {
        let (_d, s) = setup();
        let f = ok_ref();
        let to = "aaaaaaaaaaaa/spark";
        let stored = mail::State::Stored;
        from_net(&s, &put(&s, "waiting", to, &[&f], 1), stored);
        from_net(&s, &put(&s, "no-files", to, &[], 1), stored);
        from_net(&s, &put(&s, "refused", to, &[&f], 1), mail::State::Refused);
        let placed = put(&s, "placed", to, &[&f], 1);
        from_net(&s, &placed, stored);
        s.put_mailbox(to, &placed.id, 1, i64::MAX).unwrap();
        from_net(&s, &put(&s, "taken", to, &[&f], 1), mail::State::Delivered);
        put(&s, "mine", "bbbbbbbbbbbb/spark", &[&f], 1);
        assert_eq!(pending(&s, to).unwrap(), ["waiting", "no-files"]);
    }

    #[test]
    fn a_copy_stays_while_a_teammates_message_waits_for_its_files() {
        let (d, s) = setup();
        let state = d.path();
        let f = stage(state, &src_with(state, "a.txt", b"a"), None).unwrap();
        let to = "aaaaaaaaaaaa/spark";
        let m1 = put(&s, "m1", to, &[&f], 1);
        let m2 = put(&s, "m2", to, &[&f], 1);
        from_net(&s, &m1, mail::State::Delivered);
        from_net(&s, &m2, mail::State::Stored);
        drop_copies(&s, state, &m1, &[]).unwrap();
        assert!(have(state, &f), "m2 is not released yet");
        from_net(&s, &m2, mail::State::Delivered);
        drop_copies(&s, state, &m1, &[]).unwrap();
        assert!(!have(state, &f));
    }

    #[test]
    fn a_copy_stays_while_another_message_of_the_batch_was_not_delivered() {
        let (d, s) = setup();
        let state = d.path();
        let f = stage(state, &src_with(state, "a.txt", b"a"), None).unwrap();
        let g = stage(state, &src_with(state, "b.txt", b"b"), None).unwrap();
        let to = "aaaaaaaaaaaa/spark";
        let m1 = put(&s, "m1", to, &[&f, &g], 1);
        let m2 = put(&s, "m2", to, &[&f], 1);
        drop_copies(&s, state, &m1, &[&m2]).unwrap();
        assert!(have(state, &f), "m2's reader was given the store path");
        assert!(!have(state, &g));
    }
}
