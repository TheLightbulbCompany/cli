//! The `<member>/spark` address: the person's Spark registers it (`register {app: "spark"}`),
//! any team member sends it requests (`assign`), and its results go back to the asker.

use crate::config::Config;
use crate::daemon::{ipc, Daemon};
use crate::mail::{self, State};
use crate::sessions::{self, Key};
use crate::store::{Message, Store};
use crate::workers::{self, Taken};
use crate::Result;
use rusqlite::OptionalExtension;
use std::sync::Arc;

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

/// Puts accepted request `message_id` in its recipient's mailbox (unless it is there already)
/// and wakes whoever waits on it.
pub fn release(d: &Arc<Daemon>, message_id: &str) {
    let put = || -> Result<Option<Key>> {
        let store = d.store.lock().unwrap();
        let Some(m) = store.message(message_id)? else {
            return Ok(None);
        };
        let queued = store
            .conn()
            .query_row(
                "SELECT 1 FROM mailbox WHERE message_id = ?1",
                [message_id],
                |_| Ok(()),
            )
            .optional()?;
        if queued.is_some() {
            return Ok(None);
        }
        store.put_mailbox(&m.to_key, &m.id, m.sent_at, i64::MAX)?;
        Ok(Some(Key(m.to_key)))
    };
    match put() {
        Ok(Some(to)) => ipc::stored(d, &to),
        Ok(None) => {}
        Err(e) => eprintln!("spark: release {message_id}: {e}"),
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
