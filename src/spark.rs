//! The `<member>/spark` address: the person's Spark registers it (`register {app: "spark"}`),
//! any team member sends it requests (`assign`), and its results go back to the asker.

use crate::config::Config;
use crate::daemon::{ipc, Daemon};
use crate::files::{self, FileRef};
use crate::mail::{self, State};
use crate::sessions::{self, Key};
use crate::store::{Message, Store};
use crate::workers::{self, Taken};
use crate::Result;
use std::sync::Arc;
use std::time::Duration;

/// The name part of a Spark's address.
pub const ADDRESS: &str = "spark";

/// Whether `addr` is a Spark's address, `<member>/spark`.
pub fn is_spark(addr: &str) -> bool {
    sessions::split_addr(addr).is_some_and(|(_, rest)| rest == ADDRESS)
}

/// Whether `kind` from `from` to `to` goes even with network workers off: anything to a Spark
/// (its own rules decide), and a Spark's answers (`result`, `progress`, `cancel`) to anyone. A
/// Spark's `assign` to a coding session is not a Spark request.
pub fn exempt(kind: &str, from: &str, to: Option<&str>) -> bool {
    to.is_some_and(is_spark) || is_spark(from) && matches!(kind, "result" | "progress" | "cancel")
}

/// The one place a Spark request (`assign` to `<me_short>/spark`) is accepted: refused
/// `no_worker` while this computer's Spark is not registered (no row, or an ended one); else stored (deadline capped as a
/// worker's, `workers::put_capped`), receipt `stored`, and `Start` (the caller runs `release`).
/// Every roster member is accepted: the roster check before this is the membership check.
/// The caller holds the store lock and a transaction.
pub fn take_assign(
    store: &Store,
    config: &Config,
    me_short: &str,
    assign: &Message,
    now: i64,
) -> Result<Taken> {
    if store.session(&format!("{me_short}/{ADDRESS}"))?.is_none() {
        return Ok(Taken::Refused("no_worker"));
    }
    let a = workers::put_capped(store, config, assign, now)?;
    let at = now as u64;
    mail::advance(
        store.conn(),
        &a.from_key,
        &a.request_id,
        State::Stored,
        None,
        None,
        at,
    )?;
    Ok(Taken::Start)
}

/// How often a message's missing files are asked for again.
const RETRY: Duration = Duration::from_secs(30);

/// How long after it arrives a result waits for its files, at least: one that comes at (or past)
/// its ask's deadline still gets them.
const RESULT_GRACE_S: i64 = 300;

/// Puts stored message `message_id` in its recipient's mailbox (once) and wakes whoever waits
/// on it: at once when its files are here, else when they have been fetched from its sender,
/// tried every `RETRY` (`place` and `fetch_then_place` say until when). A stop, or a failed
/// write, before that is made good at the next start (`files::resume`).
pub fn release(d: &Arc<Daemon>, message_id: &str) {
    match place(d, message_id, false) {
        Ok(Some(m)) => {
            tokio::spawn(fetch_then_place(d.clone(), m));
        }
        Ok(None) => {}
        Err(e) => eprintln!("spark: release {message_id}: {e}"),
    }
}

/// One try at releasing `message_id`; the message when it still waits for files. The check that
/// they are here and the mailbox row are under one store lock, so no hand-over drops one in
/// between (`files::drop_copies`). An ask its asker cancelled is given up (`give_up`): the
/// cancel went ahead of it. A teammate's message waits for its files no longer once `HOLD_S` old,
/// or with `last`: an ask is given up, a result goes without them (its text is the answer).
fn place(d: &Arc<Daemon>, message_id: &str, last: bool) -> Result<Option<Message>> {
    let store = d.store.lock().unwrap();
    let Some(m) = store.message(message_id)? else {
        return Ok(None);
    };
    if !files::unreleased(&store, &m.id)? {
        return Ok(None);
    }
    let cancelled: bool = store.conn().query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE kind = 'cancel' AND reply_to = ?1)",
        [&m.id],
        |r| r.get(0),
    )?;
    let from_net = m.origin.as_deref().is_some_and(|o| o.starts_with("net:"));
    let mut refs = m.files.iter().filter_map(|f| FileRef::parse(f));
    let waits = from_net && !refs.all(|f| files::have(&d.dir, &f));
    let last = last || m.sent_at <= ipc::now() as i64 - mail::HOLD_S as i64;
    if cancelled || waits && last && m.kind != "result" {
        give_up(d, &store, &m)?;
        return Ok(None);
    }
    if waits && !last {
        return Ok(Some(m));
    }
    store.put_mailbox(&m.to_key, &m.id, m.sent_at, i64::MAX)?;
    drop(store);
    ipc::stored(d, &Key(m.to_key));
    Ok(None)
}

/// Ends waiting message `m`: its receipt `expired`, its sender told.
fn give_up(d: &Daemon, store: &Store, m: &Message) -> Result<()> {
    let (conn, expired, now) = (store.conn(), State::Expired, ipc::now());
    mail::advance(conn, &m.from_key, &m.request_id, expired, None, None, now)?;
    d.peers.outbox.notify_one();
    Ok(())
}

/// How many times a file may arrive as other bytes before its message is given up.
const MAX_MISMATCHES: u32 = 3;

/// Fetches teammate message `m`'s files and `place`s it (`fetch_files`). A result waits for them
/// until its ask's deadline (no timeout tells its asker more once it is here), and at least
/// `RESULT_GRACE_S`; then it goes without those that are missing.
async fn fetch_then_place(d: Arc<Daemon>, m: Message) {
    if m.kind != "result" {
        return fetch_files(&d, &m).await;
    }
    let ask = m.reply_to.as_deref();
    let ask = ask.and_then(|id| d.store.lock().unwrap().message(id).ok().flatten());
    let deadline = ask.and_then(|a| a.meta.deadline_at).unwrap_or_default();
    let left = deadline.max(m.sent_at + RESULT_GRACE_S) - ipc::now() as i64;
    let left = Duration::from_secs(left.max(0) as u64);
    if tokio::time::timeout(left, fetch_files(&d, &m))
        .await
        .is_ok()
    {
        return;
    }
    while let Err(e) = place(&d, &m.id, true) {
        eprintln!("spark: release {}: {e}", m.id);
        tokio::time::sleep(RETRY).await;
    }
}

/// Fetches `m`'s files from its sender, `place`s it after each, until that is done with it. A file
/// that came as other bytes (asked for again at once) `MAX_MISMATCHES` times is given up: an
/// ask with it, a result once its others are here.
async fn fetch_files(d: &Arc<Daemon>, m: &Message) {
    let from = sessions::member_of(&m.from_key).unwrap_or_default();
    let mut refs: Vec<_> = (m.files.iter().filter_map(|f| FileRef::parse(f)))
        .map(|f| (f, 0))
        .collect();
    let mut said = String::new();
    loop {
        for i in 0..refs.len() {
            loop {
                let f = &refs[i].0;
                let member = d.team.lock().unwrap().roster.by_short(from).cloned();
                let fetched = match &member {
                    // Given up: not asked for, but `m` is still to be placed.
                    _ if refs[i].1 >= MAX_MISMATCHES => Ok(()),
                    Some(member) => files::fetch(d, &member.key, f).await,
                    None => Err("its sender is no member".into()),
                };
                let why = fetched.err().map(|e| e.to_string());
                let mismatch = why.as_deref() == Some(files::MISMATCH);
                if let Some(why) = why {
                    // Once per cause, not on every try.
                    let why = format!("files: {} of {}: {why}", f.sha256, m.id);
                    if why != said {
                        eprintln!("{why}");
                        said = why;
                    }
                }
                refs[i].1 += u32::from(mismatch);
                let spoiled = |(_, bad): &(FileRef, u32)| *bad >= MAX_MISMATCHES;
                let last = refs.iter().any(spoiled)
                    && (m.kind != "result"
                        || refs.iter().all(|r| spoiled(r) || files::have(&d.dir, &r.0)));
                match place(d, &m.id, last) {
                    Ok(None) => return,
                    Ok(Some(_)) => {}
                    Err(e) => eprintln!("spark: release {}: {e}", m.id),
                }
                // On a store error too: the next try is after `RETRY`.
                if !mismatch {
                    break;
                }
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spark_address_is_member_slash_spark() {
        assert!(is_spark("abc/spark"));
        assert!(!is_spark("spark"));
        assert!(!is_spark("abc/sparkle"));
        assert!(!is_spark("abc/codex:spark"));
    }
}
