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

/// Whether this computer's Spark (`<me_short>/spark`) is registered: its row exists, not ended.
pub fn registered(store: &Store, me_short: &str) -> Result<bool> {
    Ok(store.session(&format!("{me_short}/{ADDRESS}"))?.is_some())
}

/// The one place a Spark request (`assign` to `<me_short>/spark`) is accepted: refused
/// `no_worker` while this computer's Spark is not registered; else stored (deadline capped as a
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
    if !registered(store, me_short)? {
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

/// Puts stored message `message_id` in its recipient's mailbox (once) and wakes whoever waits
/// on it: at once when its files are here, else when they have been fetched from its sender,
/// tried every `RETRY` (`place` says until when).
pub fn release(d: &Arc<Daemon>, message_id: &str) {
    match place(d, message_id) {
        Ok(Some(m)) => {
            tokio::spawn(fetch_then_place(d.clone(), m));
        }
        Ok(None) => {}
        Err(e) => eprintln!("spark: release {message_id}: {e}"),
    }
}

/// One try at releasing `message_id`; the message when it still waits for files. The check that
/// they are here and the mailbox row are under one store lock, so no hand-over drops one in
/// between (`files::drop_copies`). It stops waiting (receipt `expired`, the sender told) once
/// `HOLD_S` old, or when its asker cancelled it.
fn place(d: &Arc<Daemon>, message_id: &str) -> Result<Option<Message>> {
    let store = d.store.lock().unwrap();
    let Some(m) = store.message(message_id)? else {
        return Ok(None);
    };
    if !files::unreleased(&store, &m.id)? {
        return Ok(None);
    }
    let from_net = m.origin.as_deref().is_some_and(|o| o.starts_with("net:"));
    let mut refs = m.files.iter().filter_map(|f| FileRef::parse(f));
    if from_net && !refs.all(|f| files::have(&d.dir, &f)) {
        let now = ipc::now();
        let cancelled: bool = store.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE kind = 'cancel' AND reply_to = ?1)",
            [&m.id],
            |r| r.get(0),
        )?;
        if !cancelled && m.sent_at > now as i64 - mail::HOLD_S as i64 {
            return Ok(Some(m));
        }
        let (conn, expired) = (store.conn(), State::Expired);
        mail::advance(conn, &m.from_key, &m.request_id, expired, None, None, now)?;
        d.peers.outbox.notify_one();
        return Ok(None);
    }
    store.put_mailbox(&m.to_key, &m.id, m.sent_at, i64::MAX)?;
    drop(store);
    ipc::stored(d, &Key(m.to_key));
    Ok(None)
}

/// Fetches teammate message `m`'s files from its sender, then `place`s it, until that is done
/// with it.
async fn fetch_then_place(d: Arc<Daemon>, m: Message) {
    let from = sessions::member_of(&m.from_key).unwrap_or_default();
    let mut said = String::new();
    loop {
        let member = d.team.lock().unwrap().roster.by_short(from).cloned();
        for f in m.files.iter().filter_map(|f| FileRef::parse(f)) {
            let Some(member) = &member else { break };
            if let Err(e) = files::fetch(&d, &member.key, &f).await {
                // Once per cause, not on every try.
                let why = format!("files: {} of {}: {e}", f.sha256, m.id);
                if why != said {
                    eprintln!("{why}");
                    said = why;
                }
            }
        }
        match place(&d, &m.id) {
            Ok(None) => return,
            Ok(Some(_)) => {}
            Err(e) => eprintln!("spark: release {}: {e}", m.id),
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
