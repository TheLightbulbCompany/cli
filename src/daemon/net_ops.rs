//! The network ops, reached from `ipc::handle`'s fallback arm.

use super::ipc::{refused, Caller, Response, BAD_REQUEST, INTERNAL, NOT_FOUND, UNKNOWN_OP};
use super::{Daemon, TeamState};
use crate::agents::caller;
use crate::identity::Identity;
use crate::net::frames::Frame;
use crate::roster::{self, Entry, Kind, Roster};
use crate::store::Store;
use crate::{os, ticket};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;

pub const NOT_ADMIN: &str = "not_admin";
pub const NOT_MEMBER: &str = "not_member";
/// `team.remove`'s refusal of the founder (it may leave, nobody removes it).
pub const FOUNDER: &str = "founder";

/// Every link is signed in this mode: joining with one is the approval (the word is the wire's
/// own, `ask` links of older builds are admitted the same way).
const LINK_MODE: &str = "open";

/// `team.invite`'s `mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Invite {
    /// This member's live link, minted when it has none. (`open`, the retired mode whose joins
    /// needed no Allow, is this one now: every invite admits without asking.)
    #[default]
    #[serde(alias = "open")]
    Reusable,
    /// A new link in place of the live one, ending every earlier link of this computer.
    New,
    /// A link for one join.
    Once,
}

impl Invite {
    fn once(self) -> bool {
        self == Invite::Once
    }
}

/// Who may run a team op: a person at the socket (not an agent) when `person_only`, and a
/// member of the network when `member` (else even a computer the team removed).
struct Gate {
    person_only: bool,
    member: bool,
}

fn gate(op: &str) -> Gate {
    Gate {
        person_only: matches!(op, "team.remove" | "team.invite_cancel"),
        member: matches!(op, "team.remove" | "team.invite" | "team.invite_cancel"),
    }
}

/// Removes member `key` as the person (the Remove button of an agent-approval notice).
pub fn remove_member(d: &Daemon, key: &str) {
    let mut team = d.team.lock().unwrap();
    let store = d.store.lock().unwrap();
    let ops = TeamOps {
        id: 0,
        daemon: d,
        team: &mut team,
        store: &store,
        now: super::ipc::now() as i64,
        agent: None,
    };
    if let Err(e) = ops.run(
        "team.remove",
        &json!({ "member": key }),
        Invite::default(),
        true,
    ) {
        eprintln!("team.remove: {e}");
    }
}

/// `agent`: the agent session asking for an invite, if it is one (`ipc::op`).
pub fn handle(
    id: u64,
    op: &str,
    body: &Value,
    daemon: &Daemon,
    caller: Caller,
    agent: Option<String>,
) -> Response {
    if op.starts_with("team.") {
        let invite = if op == "team.invite" {
            match serde_json::from_value::<Option<Invite>>(body["mode"].clone()) {
                Ok(i) => i.unwrap_or_default(),
                Err(_) => return Response::err(id, BAD_REQUEST),
            }
        } else {
            Invite::default()
        };
        // An agent's link is for one join, whatever it asked for; only a person mints the rest.
        let invite = if agent.is_some() {
            Invite::Once
        } else {
            invite
        };
        let gate = gate(op);
        // Removal needs a person at the socket, before any authority check; an invite (checked in
        // `ipc::op`), a join and an answer also take a resolved agent session (`Caller::actor`).
        if gate.person_only && !caller.is_person() {
            return refused(id, "not_a_person");
        }
        let mut team = daemon.team.lock().unwrap();
        let store = daemon.store.lock().unwrap();
        let ops = TeamOps {
            id,
            daemon,
            team: &mut team,
            store: &store,
            now: super::ipc::now() as i64,
            agent,
        };
        return match ops.run(op, body, invite, gate.member) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{op}: {e}");
                Response::err(id, INTERNAL)
            }
        };
    }
    match op {
        // `identity.get {}` -> who this computer is; its `person_id` is its own key.
        "identity.get" => {
            let t = daemon.team.lock().unwrap();
            let me = &daemon.identity.key;
            let name = super::user_name();
            Response::ok(
                id,
                json!({
                    "member_key": me,
                    "member_key_short": daemon.identity.short,
                    "name": name,
                    "computer": t.config.computer,
                    "person_id": t.roster.person_of(me),
                    "solo": t.roster.is_solo(me),
                }),
            )
        }
        // `relay.get {}` -> `{urls, source}`: the relays in effect and where they came
        // from (`config`, `team`, `default` or `none`); the snapshot `status` reads too.
        "relay.get" => Response::ok(id, json!(*daemon.peers.relays.lock().unwrap())),
        "relay.set" => relay_set(id, body, daemon, caller),
        "reload" if !caller.is_person() => super::ipc::refused(id, "not_a_person"),
        "reload" => match reload(daemon) {
            Ok(()) => Response::ok(id, json!({})),
            Err(e) => {
                eprintln!("reload: {e}");
                Response::err(id, INTERNAL)
            }
        },
        _ => Response::err(id, UNKNOWN_OP),
    }
}

/// `reload {}` -> `{}`: re-reads `config.toml` into `TeamState`, and rebuilds the presence (a
/// session under a folder turned off leaves it). Every file the daemon reads at start and may
/// read again is re-read here. Person-only over the socket (`handle`).
pub fn reload(daemon: &Daemon) -> crate::Result<()> {
    let config = crate::config::Config::load(&daemon.dir)?;
    let off = super::canonical_off(&config);
    if daemon.team.lock().unwrap().set_config(config, off) {
        daemon.presence.notify_one();
    }
    Ok(())
}

/// `relay.set {url, local}` -> `{team}`: writes `config.toml: relay` (an empty or missing
/// `url` clears it); from a member, unless `local`, also the roster's
/// `meta {relay}`, so the whole team adopts it (`team: true`). In effect before the answer.
/// A person only: it moves where this computer's traffic goes.
fn relay_set(id: u64, body: &Value, daemon: &Daemon, caller: Caller) -> Response {
    if !caller.is_person() {
        return refused(id, "not_a_person");
    }
    let url = body["url"].as_str().unwrap_or_default().trim();
    if !url.is_empty() && crate::relay::parse(url).is_none() {
        return Response::err(id, BAD_REQUEST);
    }
    let mut team = daemon.team.lock().unwrap();
    let store = daemon.store.lock().unwrap();
    let me = &daemon.identity.key;
    let member = team.roster.members.contains_key(me);
    let elevated = member && body["local"] != true;
    match set_relay(daemon, &mut team, &store, url, elevated) {
        Ok(()) => {
            daemon.peers.relays_changed(&team);
            eprintln!("relay.set: {url:?} (team: {elevated})");
            Response::ok(id, json!({"team": elevated}))
        }
        Err(e) => {
            eprintln!("relay.set: {e}");
            Response::err(id, INTERNAL)
        }
    }
}

/// `config.toml: relay` = `url`, here and on disk; with `team`, the roster's `meta {relay}`.
fn set_relay(
    daemon: &Daemon,
    team: &mut TeamState,
    store: &Store,
    url: &str,
    meta: bool,
) -> crate::Result<()> {
    crate::config::Config::set(&daemon.dir, "relay", url)?;
    team.config.relay = Some(url.to_string());
    if meta {
        let now = super::ipc::now() as i64;
        write(daemon, team, store, Kind::Meta, json!({"relay": url}), now)?;
    }
    Ok(())
}

/// How long `team.leave` waits for a peer to take the `leave` entry.
const TELL_WAIT: Duration = Duration::from_secs(5);

/// `team.leave {}` -> `{name, told}`: writes this computer's `leave` entry and sends it to the
/// online members, waiting up to 5 s for one to take it (it then drops the connection, as to
/// any computer no longer a member); `told` is false when none did. Then it forgets the team
/// and starts this computer's solo network. `person`: a person asked.
pub async fn leave(id: u64, daemon: &Daemon, person: bool) -> Response {
    if !person {
        return refused(id, "not_a_person");
    }
    let me = daemon.identity.key.clone();
    let left = {
        let mut team = daemon.team.lock().unwrap();
        let store = daemon.store.lock().unwrap();
        let r = &team.roster;
        let role = r.members.get(&me).map(|m| m.role);
        // Alone (or already removed), there is no one to tell.
        let tell = role.is_some() && !r.is_solo(&me);
        let (name, root_at) = (r.team_name.clone(), r.created_at);
        let now = super::ipc::now() as i64;
        let leave = json!({"member": me});
        let entry = match role {
            Some(_) => write(daemon, &mut team, &store, Kind::Leave, leave, now).map(Some),
            None => Ok(None),
        };
        entry.map(|e| (name, root_at, e.filter(|_| tell)))
    };
    let (name, root_at, entry) = match left {
        Ok(l) => l,
        Err(e) => {
            eprintln!("team.leave: {e}");
            return Response::err(id, INTERNAL);
        }
    };
    let told = match entry {
        Some(e) => tell(daemon, e).await,
        None => true,
    };
    let mut team = daemon.team.lock().unwrap();
    let store = daemon.store.lock().unwrap();
    let mut solo = || -> crate::Result<()> {
        store.clear_roster()?;
        // Stamped after the old root, so the new network never repeats its `team_id`.
        let now = super::ipc::now() as i64;
        let at = now.max(root_at + 1);
        let g = solo_genesis(&daemon.identity, &team.config.computer, at);
        roster::accept(&store, &g, now)?;
        install(daemon, &mut team, &store, roster::replay(&[g]))
    };
    match solo() {
        Ok(()) => Response::ok(id, json!({"name": name, "told": told})),
        Err(e) => {
            eprintln!("team.leave: {e}");
            Response::err(id, INTERNAL)
        }
    }
}

/// Sends `leave` to every online member (and to any that comes online meanwhile) until one
/// of them drops its connection, as it does once it has applied it: `false` after
/// `TELL_WAIT` without that.
async fn tell(daemon: &Daemon, leave: Entry) -> bool {
    let frame = Frame::Roster {
        entries: vec![leave],
        more: false,
    };
    let deadline = tokio::time::Instant::now() + TELL_WAIT;
    let mut sent: HashSet<String> = HashSet::new();
    loop {
        // Armed before looking, so a change between the look and the wait is not missed.
        let gone = daemon.peers.disconnected.notified();
        let came = daemon.peers.connected.notified();
        tokio::pin!(gone, came);
        gone.as_mut().enable();
        came.as_mut().enable();
        let online: HashSet<String> = daemon.peers.online().into_iter().collect();
        if sent.iter().any(|k| !online.contains(k)) {
            return true;
        }
        for k in &online {
            if !sent.contains(k) && daemon.peers.send(k, frame.clone()).is_ok() {
                sent.insert(k.clone());
            }
        }
        tokio::select! {
            _ = &mut gone => {}
            _ = &mut came => {}
            _ = tokio::time::sleep_until(deadline) => return false,
        }
    }
}

/// The genesis of a solo network: `me`, called `name`, the founder of a team `team_name`.
pub fn genesis(me: &Identity, name: &str, computer: &str, team_name: &str, at: i64) -> Entry {
    let body = json!({"member": me.key, "name": name, "computer": computer,
        "role": "founder", "ticket_id": "", "team_name": team_name});
    Entry::signed(me, vec![], Kind::Admit, body, at)
}

/// This computer's solo network (`genesis`), named for its user.
pub(crate) fn solo_genesis(me: &Identity, computer: &str, at: i64) -> Entry {
    let name = super::user_name();
    genesis(me, &name, computer, &name, at)
}

/// Rewrites Plan A's `team` row from `new` when its id, name or founder differs from `old`'s.
pub(crate) fn sync_team_row(store: &Store, old: &Roster, new: &Roster) -> crate::Result<()> {
    fn row(r: &Roster) -> (&str, &str, &str) {
        let founder = r.founder().map_or("", |m| m.key.as_str());
        (&r.team_id, &r.team_name, founder)
    }
    let (id, name, founder) = row(new);
    if row(old) != (id, name, founder) {
        store.set_team(id, name, founder, new.created_at)?;
    }
    Ok(())
}

/// The one post-write hook, for local writes and entries from peers alike: makes `new` the
/// cached roster, rewrites Plan A's `team` row if it changed, and tells `net` (which closes
/// the connections of members gone, dials new ones and pushes the change).
pub fn install(
    daemon: &Daemon,
    team: &mut TeamState,
    store: &Store,
    new: Roster,
) -> crate::Result<()> {
    sync_team_row(store, &team.roster, &new)?;
    let me = daemon.identity.key.as_str();
    // A removal of this computer, signed by an admin, that this install brings.
    let removed = removal_notice(&team.roster, &new, me);
    if !new.is_solo(me) {
        let _ = std::fs::remove_file(daemon.dir.join(REMOVED));
    }
    // A `remove` or `leave` of `k` that this install brings and replay applied (`ended`).
    let took = |k: &str| {
        new.log()
            .iter()
            .any(|(h, e)| new.ended.contains(h) && !team.roster.knows(h) && e.body["member"] == k)
    };
    let relay_changed = team.roster.relay != new.relay;
    // A removal or leave applied in this team (not a team left or joined, nor a member a fork's
    // resolution dropped): every subscriber hears of each member it took.
    if team.roster.team_id == new.team_id {
        for k in team
            .roster
            .members
            .keys()
            .filter(|k| !new.members.contains_key(*k) && took(k))
        {
            let _ = daemon
                .events
                .send(json!({"event": "member_removed", "member": k}));
        }
    }
    team.roster = new;
    daemon.peers.prune_known(&daemon.dir, &team.roster);
    daemon.peers.changed.notify_one();
    if relay_changed {
        // Logged once per value: an install changes it once.
        if let Some(v) = team.roster.relay.as_deref() {
            if !v.trim().is_empty() && crate::relay::parse(v).is_none() {
                eprintln!("relay: ignored the team's {v:?} (not an https relay URL)");
            }
        }
        daemon.peers.relays_changed(team);
    }
    daemon.roster_changed.notify_waiters();
    if let Some((notice, root_at)) = removed {
        return removed_here(daemon, team, store, notice, root_at);
    }
    Ok(())
}

/// The file that keeps `team` saying this computer was removed, until it is in a team again.
pub const REMOVED: &str = "removed.json";

#[derive(Serialize, Deserialize)]
pub struct Removed {
    pub team: String,
    pub by: String,
    pub at: i64,
}

/// The kept `Removed` notice, while this computer is on its own network after a removal.
pub fn removed_notice(daemon: &Daemon) -> Option<Removed> {
    serde_json::from_slice(&std::fs::read(daemon.dir.join(REMOVED)).ok()?).ok()
}

/// The notice for a removal of `me` that going from `old` to `new` brings (a `remove` of it
/// signed in this team, not known before), with `old`'s root time.
fn removal_notice(old: &Roster, new: &Roster, me: &str) -> Option<(Removed, i64)> {
    if old.team_id != new.team_id || !old.members.contains_key(me) || new.members.contains_key(me) {
        return None;
    }
    let (_, e) = new
        .log()
        .iter()
        .find(|(h, e)| e.kind == Kind::Remove && !old.knows(h) && e.body["member"] == me)?;
    let by = old.members.get(&e.signer).map(|m| m.name.clone());
    let notice = Removed {
        team: old.team_name.clone(),
        by: by.unwrap_or_else(|| crate::net::short(&e.signer).to_string()),
        at: e.at,
    };
    Some((notice, old.created_at))
}

/// This computer was removed (`install` saw the entry): mail still queued for the team is
/// refused (`not_member`) at once, the notice is kept for `team`, and the computer is on its
/// own network again, as after `leave`.
fn removed_here(
    daemon: &Daemon,
    team: &mut TeamState,
    store: &Store,
    notice: Removed,
    root_at: i64,
) -> crate::Result<()> {
    let now = super::ipc::now();
    crate::outbox::refuse_all(store, now, "not_member")?;
    eprintln!(
        "net: removed from \"{}\" by {}; on our own network again",
        notice.team, notice.by
    );
    store.clear_roster()?;
    let at = (now as i64).max(root_at + 1);
    let g = solo_genesis(&daemon.identity, &team.config.computer, at);
    roster::accept(store, &g, now as i64)?;
    install(daemon, team, store, roster::replay(&[g]))?;
    std::fs::write(daemon.dir.join(REMOVED), serde_json::to_vec(&notice)?)?;
    Ok(())
}

/// Signs `kind` over `team`'s heads and accepts it; the one replay after it becomes the
/// cached roster (`install`). Returns the entry. Under the `team` then `store` locks.
pub fn write(
    daemon: &Daemon,
    team: &mut TeamState,
    store: &Store,
    kind: Kind,
    body: Value,
    now: i64,
) -> crate::Result<Entry> {
    let e = Entry::signed(&daemon.identity, team.roster.heads.clone(), kind, body, now);
    roster::accept(store, &e, now)?;
    install(
        daemon,
        team,
        store,
        roster::replay(&roster::entries(store)?),
    )?;
    Ok(e)
}

/// One team op, under the `team` then `store` locks.
struct TeamOps<'a> {
    id: u64,
    daemon: &'a Daemon,
    team: &'a mut TeamState,
    store: &'a Store,
    now: i64,
    /// The agent session asking for an invite, if it is one.
    agent: Option<String>,
}

impl TeamOps<'_> {
    fn run(
        mut self,
        op: &str,
        body: &Value,
        invite: Invite,
        member: bool,
    ) -> crate::Result<Response> {
        let id = self.id;
        let identity = &self.daemon.identity;
        let me_key = identity.key.clone();
        let r = &self.team.roster;
        // Membership first: a computer the team no longer holds is `not_member`.
        if member && !r.members.contains_key(&me_key) {
            return Ok(Response::err(id, NOT_MEMBER));
        }
        // Only a person names itself: an agent's dialog says nothing of a name.
        let name = body["name"].as_str().filter(|_| self.agent.is_none());
        if let (Some(name), "team.invite") = (name.map(str::trim), op) {
            if !crate::admission::fits(name) {
                return Ok(refused(id, crate::admission::BAD_NAME));
            }
            let old = &r.members[&me_key].name;
            if r.is_solo(&me_key) && old != name {
                let mut meta = json!({"name": name});
                // A network starts out called after its founder.
                if r.team_name == *old {
                    meta["team_name"] = name.into();
                }
                self.write(Kind::Meta, meta)?;
            }
        }
        let r = &self.team.roster;
        let target = || {
            let who = body["member"].as_str()?;
            r.members.get(who).cloned().or_else(|| {
                let who = who.to_lowercase();
                r.members
                    .values()
                    .find(|m| m.name.to_lowercase() == who)
                    .cloned()
            })
        };
        Ok(match op {
            // `team.get {}` -> `{team_id, name, members, heads, live_invites}`, each member with
            // `online` (this computer always); `live_invites`: the `invite_id`s (never a link) of
            // this computer's invites that still work.
            "team.get" => {
                let online = self.daemon.peers.online();
                let members: Vec<Value> = r
                    .members
                    .values()
                    .map(|m| {
                        let mut v = json!(m);
                        v["online"] = (m.key == me_key || online.contains(&m.key)).into();
                        v
                    })
                    .collect();
                let live_invites: Vec<&String> = r
                    .links
                    .values()
                    .filter(|l| l.signer == me_key && l.expires_at > self.now)
                    .map(|l| &l.ticket_id)
                    .collect();
                Response::ok(
                    id,
                    json!({"team_id": r.team_id, "name": r.team_name, "members": members,
                        "live_invites": live_invites,
                        "heads": r.heads, "removed": removed_notice(self.daemon)}),
                )
            }
            // `team.invite {mode, name?, ttl_s?}` -> `{ticket, line, app_link, expires_at, replaced}`.
            // `reusable` (and `open`) reprint this member's live link of that mode, minting one if
            // none. `ttl_s` (seconds, above 0) is the longest the link may still last: a new link
            // lasts that long at most, and a live one that lasts longer is not reprinted (the new
            // link ends it).
            "team.invite" => {
                let mode = LINK_MODE;
                let ttl = body["ttl_s"].as_i64().filter(|s| *s > 0);
                let live = r
                    .links
                    .values()
                    .find(|l| {
                        !invite.once()
                            && l.signer == me_key
                            && !l.once
                            && l.mode == mode
                            && l.expires_at > self.now
                            && ttl.is_none_or(|s| l.expires_at <= self.now.saturating_add(s))
                    })
                    .cloned();
                let replaced = invite == Invite::New
                    && r.links
                        .values()
                        .any(|l| l.signer == me_key && l.expires_at > self.now);
                let t = match live {
                    Some(l) if invite != Invite::New => {
                        let hint = self.daemon.peers.hints();
                        let expires_at = l.expires_at;
                        ticket::sign(identity, r, l.ticket_id, l.secret, mode, expires_at, hint)
                    }
                    // `--new` ends every earlier link of this computer, `open` and once ones too.
                    _ => self.new_link(mode, invite.once(), invite == Invite::New, ttl)?,
                };
                if let Some(a) = &self.agent {
                    let mut m = self.daemon.agent_invites.lock().unwrap();
                    m.insert(t.ticket_id.clone(), a.clone());
                }
                let s = ticket::encode(&t);
                Response::ok(
                    id,
                    json!({"line": ticket::join_line(&s), "app_link": ticket::app_link(&s),
                        "link": ticket::web_link(&s),
                        "ticket": s, "invite_id": t.ticket_id, "expires_at": t.expires_at,
                        "replaced": replaced,
                        "mode": invite}),
                )
            }
            // `team.invite_cancel {invite_id}` -> `{}`: ends this computer's invite `invite_id`
            // (the `invite_id` of its `team.invite`), one-time or reusable; a used, ended or
            // unknown id is `not_found`.
            "team.invite_cancel" => {
                let open = body["invite_id"].as_str().is_some_and(|i| {
                    r.links
                        .get(i)
                        .is_some_and(|l| l.signer == me_key && l.expires_at > self.now)
                });
                if !open {
                    return Ok(Response::err(id, NOT_FOUND));
                }
                // ponytail: this is the `invite --new` route, which ends every live link of this
                // computer, not just this one. A per-link end entry if that cost shows. The link
                // that ends them is over as it is made: a cancel leaves no live link behind.
                self.new_link(LINK_MODE, false, true, Some(0))?;
                Response::ok(id, json!({}))
            }
            // `team.remove {member}` -> `{name, line}`: the removal ends every live link, so a
            // new one follows it.
            "team.remove" => {
                let Some(t) = target() else {
                    return Ok(Response::err(id, NOT_FOUND));
                };
                if t.key == me_key {
                    return Ok(Response::err(id, BAD_REQUEST));
                }
                // The founder is never removed (`roster::take`); it may leave.
                if t.role == roster::Role::Founder {
                    return Ok(Response::err(id, FOUNDER));
                }
                self.write(Kind::Remove, json!({"member": t.key}))?;
                let link = self.new_link(LINK_MODE, false, false, None)?;
                Response::ok(id, json!({"name": t.name, "line": ticket::line(&link)}))
            }
            _ => Response::err(id, UNKNOWN_OP),
        })
    }

    fn write(&mut self, kind: Kind, body: Value) -> crate::Result<Entry> {
        write(self.daemon, self.team, self.store, kind, body, self.now)
    }

    /// Mints a link of `mode` off the cached roster (signed into the roster, recorded in
    /// `team_link`; with `ends_all`, ending every earlier link of ours; `ttl` as `ticket::mint`
    /// takes it): its ticket.
    fn new_link(
        &mut self,
        mode: &str,
        once: bool,
        ends_all: bool,
        ttl: Option<i64>,
    ) -> crate::Result<ticket::Ticket> {
        let (t, hashed) = ticket::mint(
            &self.daemon.identity,
            &self.team.roster,
            mode,
            once,
            self.now,
            ttl,
            self.daemon.peers.hints(),
        );
        let mut body = ticket::link_body(&t, hashed.as_deref());
        if ends_all {
            body["ends_all"] = true.into();
        }
        self.write(Kind::Link, body)?;
        self.store.put_link(
            &t.ticket_id,
            &t.secret,
            hashed.as_deref(),
            mode,
            t.expires_at,
        )?;
        Ok(t)
    }
}

/// A fresh once link for the code of a person's reusable invite to serve (`code::offer`): its
/// ticket.
pub(crate) fn code_link(daemon: &Daemon) -> crate::Result<ticket::Ticket> {
    let mut team = daemon.team.lock().unwrap();
    let store = daemon.store.lock().unwrap();
    let mut ops = TeamOps {
        id: 0,
        daemon,
        team: &mut team,
        store: &store,
        now: super::ipc::now() as i64,
        agent: None,
    };
    ops.new_link(LINK_MODE, true, false, None)
}

/// The session of the agent above `peer_pid`, as `<member>/<handle>`.
/// `agent` before it registers one. `None` when no agent is above `peer_pid`.
pub fn agent_session(store: &Store, peer_pid: u32) -> Option<String> {
    let (agent, _) = caller::ancestors_from(peer_pid)
        .filter_map(Result::ok)
        .find(|(_, is_agent)| *is_agent)?;
    let rows = store.sessions().ok()?;
    let found = rows.into_iter().find(|s| {
        s.pid == Some(agent.pid.into()) && s.birth_micros == i64::try_from(agent.birth_micros).ok()
    });
    Some(found.map_or("agent".into(), |s| {
        s.handle.map_or(s.key.clone(), |h| {
            format!("{}/{h}", s.key.split('/').next().unwrap_or_default())
        })
    }))
}

/// Whether a person, not an agent, is at the other end of the socket: no process from
/// `peer_pid` up to pid 1 is an agent. Fails closed: a lookup that fails is no person.
/// In debug builds, the process `CALLER_ENV` names counts as an agent.
// ponytail: same-uid ceiling as `caller::walked_to_a_person` (a detached agent passes).
pub fn person_only(peer_pid: u32) -> bool {
    no_agent(caller::ancestors_from(peer_pid))
}

fn no_agent(
    mut walk: impl Iterator<Item = Result<(os::Process, bool), caller::CallerError>>,
) -> bool {
    walk.all(|step| step.is_ok_and(|(_, agent)| !agent))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    /// Spawns `exe args`; returns it and the first stdout line that is a pid.
    fn child_of(exe: &std::path::Path, args: &[&str]) -> (std::process::Child, u32) {
        first_pid(Command::new(exe).args(args))
    }
    fn first_pid(c: &mut Command) -> (std::process::Child, u32) {
        let mut p = c.stdout(Stdio::piped()).spawn().unwrap();
        let pid = BufReader::new(p.stdout.take().unwrap())
            .lines()
            .find_map(|l| l.ok()?.trim().parse().ok())
            .unwrap();
        (p, pid)
    }
    #[cfg(unix)]
    fn kill(pid: u32) {
        // SAFETY: a plain signal to a pid this test started.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    #[cfg(windows)]
    fn kill(pid: u32) {
        let kill = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output();
        assert!(kill.unwrap().status.success());
    }

    /// A process whose parent is gone, so that no agent is above it.
    #[cfg(unix)]
    fn orphan() -> u32 {
        let (mut sh, sleep) = child_of("/bin/sh".as_ref(), &["-c", "sleep 30 & echo $!"]);
        sh.wait().unwrap();
        sleep
    }
    #[cfg(windows)]
    fn orphan() -> u32 {
        let (mut cmd, pid) = first_pid(&mut sleeper_in_cmd(r#"start "" /b "#));
        cmd.wait().unwrap();
        pid
    }

    /// `cmd` running `before` and a program that says its pid and sleeps.
    #[cfg(windows)]
    fn sleeper_in_cmd(before: &str) -> Command {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.raw_arg(format!(
            r#"/d /s /c "{before}"{}" --exact os::windows::process::tests::says_its_pid_and_sleeps --ignored --nocapture""#,
            std::env::current_exe().unwrap().display()
        ));
        c
    }

    /// What ran the shell above `child` (on Windows), or `child` itself.
    fn runner_of(child: u32) -> std::path::PathBuf {
        let above = os::parent(child).unwrap();
        match os::WINDOWS {
            true => os::parent_of(&above).unwrap().0.executable,
            false => above.executable,
        }
    }

    /// This test binary copied as the program `name`.
    fn copied(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir
            .path()
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        (dir, exe)
    }

    #[test]
    fn an_unresolved_caller_is_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        assert_eq!(super::super::ipc::Caller(None).actor(&store), None);
        // Pid 1 is launchd or init.
        #[cfg(unix)] // unix only: Windows has no launchd or init
        assert_eq!(
            super::super::ipc::Caller(Some(1)).actor(&store).as_deref(),
            Some("local")
        );
    }

    #[test]
    fn person_only_accepts_people_and_refuses_agents() {
        let person_walk = |pid, pin| no_agent(caller::ancestors_pinned(pid, pin));
        #[cfg(unix)] // unix only: Windows has no launchd or init
        assert!(person_only(1));
        // What ends a chain on Windows, and no process there.
        #[cfg(windows)]
        assert!(!person_only(0));
        assert!(!person_walk(999_999, None));

        // No agent above: on Unix a `sleep` reparented to pid 1 once its `sh` exits.
        // ponytail: the test's own ancestry may hold one (run under Claude Code), so detach.
        let sleep = orphan();
        assert!(person_walk(sleep, None));
        // The pinned process counts as an agent; a stale pin (another birth) does not.
        let pin = os::process(sleep).unwrap();
        assert!(!person_walk(sleep, Some(pin.clone())));
        let stale = os::Process {
            birth_micros: pin.birth_micros + 1,
            ..pin
        };
        assert!(person_walk(sleep, Some(stale)));
        kill(sleep);

        // An agent above: this test binary installed as `claude` (a copied system binary is
        // killed on launch), running `sleep_under_me`, so `sleep`'s parent is `claude`.
        let (_dir, agent) = copied("claude");
        let (mut claude, child) = child_of(
            &agent,
            &[
                "--exact",
                "daemon::net_ops::tests::sleep_under_me",
                "--ignored",
                "--nocapture",
            ],
        );
        // Refused for the agent above it, not for a failed lookup.
        assert_eq!(caller::classify(&runner_of(child)), Some("claude"));
        assert!(!person_walk(child, None));
        kill(child);
        claude.wait().unwrap();
    }

    #[test]
    fn a_spark_agent_above_is_no_person() {
        let (_dir, agent) = copied("spark-agent");
        let (mut spark, child) = child_of(
            &agent,
            &[
                "--exact",
                "daemon::net_ops::tests::sleep_under_me",
                "--ignored",
                "--nocapture",
            ],
        );
        assert_eq!(caller::classify(&runner_of(child)), Some("spark"));
        assert!(!no_agent(caller::ancestors_pinned(child, None)));
        kill(child);
        spark.wait().unwrap();
    }

    /// A same-uid process that made itself non-dumpable (`cua-spacesd`) hides its `exe`: it is
    /// named instead, so its step resolves (not an agent), and the same process installed as
    /// `claude` is still caught by that name.
    #[cfg(target_os = "linux")] // unix only: PR_SET_DUMPABLE, which hides an exe, is Linux's
    #[test]
    fn a_hidden_same_uid_process_is_named() {
        let args = [
            "--exact",
            "daemon::net_ops::tests::nondumpable_sleep",
            "--ignored",
            "--nocapture",
        ];
        let first = |pid| caller::ancestors_pinned(pid, None).next().unwrap();
        let me = std::env::current_exe().unwrap();
        let (mut hidden, pid) = child_of(&me, &args);
        let (p, agent) = first(pid).unwrap();
        assert!(!agent, "{p:?}");
        // Root reads the link anyway; anyone else gets the name.
        if std::fs::read_link(format!("/proc/{pid}/exe")).is_err() {
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap();
            assert_eq!(p.executable, std::path::Path::new(comm.trim_end()));
        }
        kill(pid);
        hidden.wait().unwrap();

        // `cp`, not `fs::copy`: a write fd held here races a parallel test's fork (ETXTBSY).
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("claude");
        assert!(Command::new("cp")
            .arg(&me)
            .arg(&agent)
            .status()
            .unwrap()
            .success());
        let (mut claude, pid) = child_of(&agent, &args);
        let (p, agent) = first(pid).unwrap();
        assert!(agent, "{p:?}");
        assert!(!no_agent(caller::ancestors_pinned(pid, None)));
        kill(pid);
        claude.wait().unwrap();
    }

    #[cfg(target_os = "linux")] // unix only: PR_SET_DUMPABLE, which hides an exe, is Linux's
    #[test]
    #[ignore = "a helper the test above runs: non-dumpable, prints its pid, sleeps"]
    fn nondumpable_sleep() {
        // SAFETY: a plain prctl on this process.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) }, 0);
        println!("{}", std::process::id());
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    #[ignore = "a helper the test above runs as an agent"]
    fn sleep_under_me() {
        #[cfg(windows)]
        sleeper_in_cmd("").status().unwrap();
        #[cfg(unix)]
        let mut sleep = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        #[cfg(unix)]
        println!("{}", sleep.id());
        #[cfg(unix)]
        sleep.wait().unwrap();
    }
}
