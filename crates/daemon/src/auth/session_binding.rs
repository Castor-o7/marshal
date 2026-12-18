//! MAR-80: with auth on, a connection acts only as its own sessions.
//!
//! myko#129's provider authenticates a connection to a principal (a paired
//! machine's token, once MAR-24 is in) and asks an [`Authorizer`] about each
//! command and client event. [`SessionBinding`] wraps whatever authorizer the
//! provider installs and adds one rule: a principal may act only as the
//! sessions it registered. It's a library type. Nothing here touches the
//! daemon's startup, so with no provider (today's plain mode) nothing changes.
//!
//! What it checks, once the inner authorizer has allowed the request:
//!
//! - `RegisterSession`: the session's id is claimed for the caller. An id
//!   another principal holds is refused, so a session can't be taken over
//!   across principals. The same principal re-registering its id (a restart,
//!   MAR-9) is fine.
//! - A client's raw `Session` SET or DEL is refused outright (MAR-147), its
//!   own row or not: the commands (`RegisterSession`, the `SetSession*`
//!   setters, `LeaveSession`) are the only way a client writes a row, each
//!   under the daemon's Session write lock (MAR-136). Every current client
//!   sends one only as a fallback for a daemon without the command. myko sends
//!   a refused event no reply, so the journal says which command to use, one
//!   line per principal a minute.
//! - A command naming a session must name one the caller holds: `asSession`
//!   on SendMessage, BroadcastMessage, ReadMessages, AckMessages, JoinRoom and
//!   LeaveRoom, `id` on every `SetSession*` setter and on `LeaveSession`
//!   (MAR-143; the binding goes once its row has), and `id` on myko's
//!   generated `DeleteSession` and every id in `DeleteSessions` (MAR-141). A
//!   delete releases what it names. myko checks a command again just before
//!   running it, so a delete also passes for the principal whose own delete
//!   released the id moments before (MAR-152); without that, the holder's
//!   delete hung unanswered.
//! - A client event writing another session's row: a `Message` (as its
//!   sender), a `MessageRead`, a `RoomMember` or a `WakeWatcher`.
//! - `SessionIdentity`, `SessionNickname` and `Succession` are the daemon's
//!   own: no client may write them. (Declaring them `server_owned` upstream
//!   would refuse that in plain mode too. That's a MAR-15 question.)
//!
//! A refusal is [`AuthError::Forbidden`], which myko answers with a
//! `command-error` "permission denied" and leaves the connection open.
//!
//! Revocation passes through: `revision` and `session_revision` are the
//! inner authorizer's, so a bump there (MAR-24's unpair, a policy edit)
//! still reaches open connections and live subscriptions through the
//! wrapper. Reads (queries, views, reports) and subscriptions aren't checked
//! here; what a principal may read is the inner authorizer's business.
//!
//! Sessions registered through the hook listener (Codex, and Claude's
//! `/hook/session-start`) never pass through myko, so [`bind_local`] binds
//! them to a configured *local principal*: the daemon host's own token. Any
//! process on the daemon's machine holding that token can then act for every
//! hook-registered session. That's the trust plain mode gives all of
//! loopback today, made explicit, so on a shared machine the token file must
//! be owner-only (0600). With no local principal configured, hook-registered
//! sessions are unowned, and under auth nothing can act for them: it fails
//! closed. The hook listener itself (port 6156) is outside myko and isn't
//! covered here. That's MAR-81.
//!
//! A binding goes when its session does: the hook listener's session-end,
//! the cleanup sweep, `marshal-daemon forget`, a client's `LeaveSession` and
//! its own `DeleteSession(s)` all release it (a raw `Session` DEL is refused,
//! MAR-147), so the table can't grow without bound. A
//! released session's principal is remembered for a day, because succession
//! (MAR-83) asks about dead sessions: a successor takes over a predecessor
//! only within one principal, and [`same_principal`] answers from the live
//! and the remembered owners. Unknown on either side counts as different, so
//! a predecessor that died before a daemon restart can't be succeeded under
//! auth. Plain mode, with no binding installed, succeeds as before.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use marshal_entities::{
    Message, MessageRead, RoomMember, Session, SessionIdentity, SessionNickname, Succession,
    WakeWatcher,
};
use myko::core::item::Eventable;

use super::bindings_file;
use myko_auth::{
    AuthError, AuthenticatedIdentity, AuthorizationRequest, Authorizer, EventChange, OperationKind,
    Principal,
};
use serde_json::Value;

/// A principal as one string: issuer and subject, so two issuers' `alice`
/// stay apart.
#[must_use]
pub fn principal_key(principal: &Principal) -> String {
    format!("{}\u{0}{}", principal.issuer, principal.subject)
}

/// The bindings file's name, in the pairing store's directory (MAR-145).
pub const BINDINGS_FILE: &str = "bindings";

/// How long a released session's principal is remembered, for succession.
const FORMER_MS: i64 = 24 * 60 * 60 * 1000;

/// How long after a delete's check released a session the same principal's
/// delete of it still passes (MAR-152). myko authorizes a command twice, on
/// arrival and again just before it runs, and the first check of a delete
/// releases what it names, so the second finds nobody holding it. This covers
/// that gap, a command's wait in the queue, and nothing more.
const JUST_RELEASED_MS: i64 = 60 * 1000;

/// Which principal holds each session id, and held each released one.
///
/// MAR-145: with a file (see [`Table::persisted`]), both maps are written to
/// it after every change and read back at start, so a daemon restart doesn't
/// forget who holds what (MAR-83's gap: until each session's next hook, any
/// token could claim it, and its owner was then refused).
#[derive(Debug, Default)]
pub struct Table {
    owners: Mutex<HashMap<Arc<str>, String>>,
    former: Mutex<HashMap<Arc<str>, (String, i64)>>,
    /// Sessions a delete's own check released, by whom and when (MAR-152):
    /// for myko's second check of that same delete. Not kept in the file;
    /// any other release, or a claim, of the id ends it.
    deleted: Mutex<HashMap<Arc<str>, (String, i64)>>,
    file: Option<PathBuf>,
    /// One write at a time, each of the whole table, so the last one wins.
    saving: Mutex<()>,
    /// The last write failed: said once, and said again when one succeeds.
    write_failed: AtomicBool,
}

/// Who may claim a session whose row exists but whose holder isn't known:
/// one from before the bindings were kept (MAR-145).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Legacy {
    /// Only this principal (its key), the one the row's host names.
    Only(String),
    /// Nobody: the row's host names neither a paired machine nor this host.
    /// The value is the host, for the log line.
    Nobody(String),
}

type LegacyCheck = dyn Fn(&str) -> Option<Legacy> + Send + Sync;
static LEGACY: OnceLock<Box<LegacyCheck>> = OnceLock::new();

/// Install the daemon's answer to "who may claim this session, if its holder
/// isn't known?": `None` for a session with no row yet (a new one, which its
/// first claimer takes), else a [`Legacy`]. Once.
pub fn install_legacy_check(check: impl Fn(&str) -> Option<Legacy> + Send + Sync + 'static) {
    let _ = LEGACY.set(Box::new(check));
}

fn legacy(session: &str) -> Option<Legacy> {
    LEGACY.get().and_then(|check| check(session))
}

/// Who may claim a session nobody is known to hold, from its row's host
/// (MAR-145): this host's own principal if the host is this one, a paired
/// machine whose name it is, or nobody. Names compare without case or a
/// `.local` suffix, so a row from `a1.local` goes to the machine paired as
/// `a1`. A host session can declare any host name, but only a paired
/// machine's row has its name attested, so a row naming a machine goes to
/// that machine and never to this host.
#[must_use]
pub fn legacy_holder(
    row_host: Option<&str>,
    this_host: &str,
    paired: &[String],
    local: &str,
) -> Legacy {
    let host = row_host.map(crate::cleanup::bare_host).unwrap_or_default();
    if host.is_empty() {
        return Legacy::Nobody(String::new());
    }
    if let Some(machine) = paired.iter().find(|m| crate::cleanup::bare_host(m) == host) {
        return Legacy::Only(format!("{}\u{0}{machine}", crate::pairing::ISSUER));
    }
    if host == crate::cleanup::bare_host(this_host) {
        return Legacy::Only(local.to_owned());
    }
    Legacy::Nobody(host)
}

/// Who `key` is, for a log line: the machine's name, or the issuer and subject.
fn who_is(key: &str) -> String {
    key.replace('\u{0}', "/")
}

impl Table {
    fn lock(&self) -> MutexGuard<'_, HashMap<Arc<str>, String>> {
        self.owners.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `who` takes `session`, unless another principal already holds it. An
    /// anonymous caller (`None`) can't hold anything.
    fn claim(&self, who: Option<&str>, session: &str) -> Result<(), AuthError> {
        let who = who.ok_or(AuthError::Forbidden)?;
        {
            let mut owners = self.lock();
            match owners.get(session) {
                Some(owner) if owner != who => return Err(AuthError::Forbidden),
                Some(_) => return Ok(()),
                None => {}
            }
            // A row whose holder isn't known (from before the bindings were
            // kept) goes only to the principal its host names (MAR-145).
            match legacy(session) {
                Some(Legacy::Only(key)) if key != who => {
                    log::warn!(
                        "[auth] session {session} predates the kept bindings and its host names {}; \
                         refused for {}",
                        who_is(&key),
                        who_is(who)
                    );
                    return Err(AuthError::Forbidden);
                }
                Some(Legacy::Nobody(host)) => {
                    log::warn!(
                        "[auth] session {session} predates the kept bindings and its host {host:?} \
                         is neither a paired machine nor this host; refused for {} until it's \
                         forgotten (marshal-daemon forget)",
                        who_is(who)
                    );
                    return Err(AuthError::Forbidden);
                }
                _ => {}
            }
            owners.insert(Arc::from(session), who.to_owned());
        }
        self.deleted_lock().remove(session);
        self.save();
        Ok(())
    }

    fn must_own(&self, who: Option<&str>, session: &str) -> Result<(), AuthError> {
        let who = who.ok_or(AuthError::Forbidden)?;
        if self.lock().get(session).is_some_and(|owner| owner == who) {
            Ok(())
        } else {
            Err(AuthError::Forbidden)
        }
    }

    /// For a delete (MAR-141, MAR-152): `who` holds `session`, or nobody does
    /// and `who`'s own delete released it within [`JUST_RELEASED_MS`]. The
    /// second is myko's re-check of that delete. A release by anything else
    /// (a revoke, a session end, the sweep) doesn't count, and once the id is
    /// claimed again the former holder can't delete it.
    fn may_delete(&self, who: Option<&str>, session: &str, now_ms: i64) -> Result<(), AuthError> {
        let who = who.ok_or(AuthError::Forbidden)?;
        let owners = self.lock();
        match owners.get(session) {
            Some(owner) if owner == who => return Ok(()),
            Some(_) => return Err(AuthError::Forbidden),
            None => {}
        }
        let deleted = self.deleted.lock().unwrap_or_else(PoisonError::into_inner);
        match deleted.get(session) {
            Some((owner, at))
                if owner == who && (0..=JUST_RELEASED_MS).contains(&(now_ms - at)) =>
            {
                Ok(())
            }
            _ => Err(AuthError::Forbidden),
        }
    }

    /// A delete's check releasing `session` (MAR-152): as [`Table::release`],
    /// and its holder's delete of it passes myko's second check.
    fn release_for_delete(&self, session: &str, now_ms: i64) {
        let owner = self.owner_of(session);
        self.release_at(session, now_ms);
        if let Some(owner) = owner {
            let mut deleted = self.deleted_lock();
            deleted.retain(|_, (_, at)| now_ms - *at <= JUST_RELEASED_MS);
            deleted.insert(Arc::from(session), (owner, now_ms));
        }
    }

    fn deleted_lock(&self) -> MutexGuard<'_, HashMap<Arc<str>, (String, i64)>> {
        self.deleted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forget who holds `session`, remembering who did for [`FORMER_MS`].
    /// True when someone held it.
    pub fn release(&self, session: &str) -> bool {
        self.release_at(session, chrono::Utc::now().timestamp_millis())
    }

    fn release_at(&self, session: &str, now_ms: i64) -> bool {
        self.deleted_lock().remove(session);
        let Some(owner) = self.lock().remove(session) else {
            return false;
        };
        {
            let mut former = self.former.lock().unwrap_or_else(PoisonError::into_inner);
            former.retain(|_, (_, at)| now_ms - *at <= FORMER_MS);
            former.insert(Arc::from(session), (owner, now_ms));
        }
        self.save();
        true
    }

    /// The table kept in `file`: read from it now, and written to it after
    /// every change. A file that's missing (a first start) or can't be read
    /// or parsed gives an empty table, said in the journal, never a refusal
    /// to start; rows nobody is known to hold then follow [`Legacy`].
    #[must_use]
    pub fn persisted(file: &Path) -> Self {
        let (owners, former) = match std::fs::read_to_string(file) {
            Ok(text) => match bindings_file::parse(&text) {
                Ok(maps) => {
                    log::info!(
                        "[auth] read {} session holders (and {} released ones) from {}",
                        maps.0.len(),
                        maps.1.len(),
                        file.display()
                    );
                    maps
                }
                Err(why) => {
                    log::error!(
                        "[auth] the session bindings file {} can't be parsed ({why}): no holders \
                         are known, so sessions from before this start go only to the machine \
                         their row names",
                        file.display()
                    );
                    Default::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                log::info!(
                    "[auth] no session bindings file at {} yet: sessions from before this start \
                     go only to the machine their row names",
                    file.display()
                );
                Default::default()
            }
            Err(e) => {
                log::error!(
                    "[auth] the session bindings file {} can't be read ({e}): no holders are \
                     known, so sessions from before this start go only to the machine their row \
                     names",
                    file.display()
                );
                Default::default()
            }
        };
        Self {
            owners: Mutex::new(owners),
            former: Mutex::new(former),
            file: Some(file.to_owned()),
            ..Self::default()
        }
    }

    /// Write the whole table to its file, if it has one. A failure is said,
    /// and the next write, of the whole table again, heals it.
    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let _one_at_a_time = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let owners = self.lock().clone();
        let former = self
            .former
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match bindings_file::write(file, &bindings_file::render(&owners, &former)) {
            Ok(()) => {
                if self.write_failed.swap(false, Ordering::Relaxed) {
                    log::info!(
                        "[auth] the session bindings file {} is written again",
                        file.display()
                    );
                }
            }
            Err(e) => {
                self.write_failed.store(true, Ordering::Relaxed);
                log::error!(
                    "[auth] couldn't write the session bindings file {} ({e}); the holders stand \
                     in memory, and the next change writes them all",
                    file.display()
                );
            }
        }
    }

    /// The key of whoever holds `session`, or held it within the last day.
    #[must_use]
    pub fn owner_or_former(&self, session: &str) -> Option<String> {
        self.owner_of(session).or_else(|| {
            self.former
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(session)
                .map(|(owner, _)| owner.clone())
        })
    }

    /// Whether `a` and `b` are, or were, one principal's. Unknown on either
    /// side is false.
    #[must_use]
    pub fn same_principal(&self, a: &str, b: &str) -> bool {
        matches!(
            (self.owner_or_former(a), self.owner_or_former(b)),
            (Some(x), Some(y)) if x == y
        )
    }

    /// The sessions a paired machine holds that `still_paired` no longer
    /// names, each with that machine (MAR-138). The local principal's
    /// sessions are never among them, whatever host they declare.
    #[must_use]
    pub fn held_by_unpaired(&self, still_paired: impl Fn(&str) -> bool) -> Vec<(Arc<str>, String)> {
        self.lock()
            .iter()
            .filter_map(|(session, owner)| {
                paired_machine(owner)
                    .filter(|machine| !still_paired(machine))
                    .map(|machine| (session.clone(), machine.to_owned()))
            })
            .collect()
    }

    /// The key (see [`principal_key`]) of whoever holds `session`.
    #[must_use]
    pub fn owner_of(&self, session: &str) -> Option<String> {
        self.lock().get(session).cloned()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// An [`Authorizer`] that lets a principal act only as its own sessions, on
/// top of whatever `inner` allows.
pub struct SessionBinding<A> {
    inner: A,
    local: Option<String>,
    table: Arc<Table>,
}

impl<A: Authorizer> SessionBinding<A> {
    /// Wrap `inner`. `local` is the daemon host's own principal, which
    /// hook-registered sessions are bound to; `None` leaves them unowned.
    pub fn new(inner: A, local: Option<&Principal>) -> Self {
        Self {
            inner,
            local: local.map(principal_key),
            table: Arc::default(),
        }
    }

    /// Keep the table in `file` (MAR-145): read it now, write it on change.
    #[must_use]
    pub fn persisted_in(mut self, file: &Path) -> Self {
        self.table = Arc::new(Table::persisted(file));
        self
    }

    #[must_use]
    pub fn table(&self) -> &Arc<Table> {
        &self.table
    }

    /// Make this the binding that the hook listener and the daemon's cleanup
    /// use, through the free functions [`bind_local`] and [`release`]. One
    /// per process: a later install replaces an earlier one.
    pub fn install(&self) {
        *installed() = Some(Installed {
            table: self.table.clone(),
            local: self.local.clone(),
        });
    }

    /// Bind a hook-registered session to the local principal. False when no
    /// local principal is configured, or another principal holds the id.
    pub fn bind_local(&self, session: &str) -> bool {
        bind_to_local(&self.table, self.local.as_deref(), session)
    }

    fn check(&self, who: Option<&str>, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        match request {
            AuthorizationRequest::Execute {
                kind: OperationKind::Command,
                operation,
                arguments,
            } => self.check_command(who, operation, arguments),
            AuthorizationRequest::ClientEvent {
                entity_type,
                change,
                proposed,
            } => self.check_event(who, entity_type, change, proposed),
            _ => Ok(()),
        }
    }

    fn check_command(
        &self,
        who: Option<&str>,
        operation: &str,
        arguments: &Value,
    ) -> Result<(), AuthError> {
        let field = |name: &str| arguments.get(name).and_then(Value::as_str);
        if operation == "RegisterSession" {
            if let Some(id) = arguments.pointer("/session/id").and_then(Value::as_str) {
                self.claim_logged(who, id, operation)?;
            }
            return Ok(());
        }
        if (operation.starts_with("SetSession") || operation == "LeaveSession")
            && let Some(id) = field("id")
        {
            self.must_own_logged(who, id, operation)?;
        }
        // MAR-141: myko generates these for Session, and they named no session
        // this checked, so any principal could delete any session. All or
        // nothing: one id the caller doesn't hold refuses the whole command.
        if operation == "DeleteSession" || operation == "DeleteSessions" {
            let ids: Vec<&str> = if operation == "DeleteSession" {
                field("id").into_iter().collect()
            } else {
                arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .map(|ids| ids.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default()
            };
            // MAR-152: myko checks a command again just before running it; by
            // then the first check has released these, so a delete accepts the
            // principal that just released them, not only the holder.
            let now_ms = chrono::Utc::now().timestamp_millis();
            for id in &ids {
                self.may_delete_logged(who, id, operation, now_ms)?;
            }
            for id in ids {
                self.table.release_for_delete(id, now_ms);
            }
            return Ok(());
        }
        if let Some(as_session) = field("asSession") {
            self.must_own_logged(who, as_session, operation)?;
        }
        Ok(())
    }

    fn check_event(
        &self,
        who: Option<&str>,
        entity_type: &str,
        change: EventChange,
        proposed: &Value,
    ) -> Result<(), AuthError> {
        let field = |name: &str| proposed.get(name).and_then(Value::as_str);
        if entity_type == Session::ENTITY_NAME_STATIC {
            // MAR-147: a row is written only through the commands, which take
            // the Session write lock, attest a paired machine's host (MAR-85)
            // and keep the fields the daemon writes.
            self.tally(who, marshal_entities::REFUSED_RAW_SESSION_WRITE);
            if let Some(line) = raw_refusal_line(who, change, field("id"), Instant::now()) {
                log::warn!("{line}");
            }
            return Err(AuthError::Forbidden);
        }
        if daemon_owned(entity_type) {
            return Err(AuthError::Forbidden);
        }
        let session = if entity_type == Message::ENTITY_NAME_STATIC {
            field("fromSessionId")
        } else if entity_type == MessageRead::ENTITY_NAME_STATIC
            || entity_type == RoomMember::ENTITY_NAME_STATIC
        {
            field("sessionId")
        } else if entity_type == WakeWatcher::ENTITY_NAME_STATIC {
            // A bridge's record names the session it wakes; a held wait's is
            // the session's own id.
            field("sessionId").or_else(|| field("id"))
        } else {
            None
        };
        match session {
            Some(session) => {
                let what = match change {
                    EventChange::Set => format!("a {entity_type} SET"),
                    EventChange::Delete => format!("a {entity_type} DEL"),
                };
                self.must_own_logged(who, session, &what)
            }
            None => Ok(()),
        }
    }

    /// Count a refusal for the roster (MAR-160).
    fn tally(&self, who: Option<&str>, kind: &'static str) {
        let shown = shown_principal(who, self.local.as_deref());
        tally_refusal(
            &REFUSAL_TALLY,
            shown,
            kind,
            chrono::Utc::now().timestamp_millis(),
        );
    }

    /// [`Table::must_own`], and a refusal in the journal (MAR-155).
    fn must_own_logged(
        &self,
        who: Option<&str>,
        session: &str,
        what: &str,
    ) -> Result<(), AuthError> {
        self.table.must_own(who, session).inspect_err(|_| {
            let held = self.table.owner_of(session).is_some();
            self.tally(who, marshal_entities::REFUSED_NOT_HELD);
            if let Some(line) = not_held_line(who, what, session, held, Instant::now()) {
                warn(line);
            }
        })
    }

    /// [`Table::may_delete`], and a refusal in the journal (MAR-155). The
    /// holder's own delete passes myko's second check (MAR-152), so it logs
    /// nothing.
    fn may_delete_logged(
        &self,
        who: Option<&str>,
        session: &str,
        what: &str,
        now_ms: i64,
    ) -> Result<(), AuthError> {
        self.table
            .may_delete(who, session, now_ms)
            .inspect_err(|_| {
                let held = self.table.owner_of(session).is_some();
                self.tally(who, marshal_entities::REFUSED_NOT_HELD);
                if let Some(line) = not_held_line(who, what, session, held, Instant::now()) {
                    warn(line);
                }
            })
    }

    /// [`Table::claim`], and a refusal in the journal when another principal
    /// holds the id (MAR-155). A row nobody is known to hold that its host
    /// gives to someone else has its own line already (MAR-145).
    fn claim_logged(&self, who: Option<&str>, session: &str, what: &str) -> Result<(), AuthError> {
        self.table.claim(who, session).inspect_err(|_| {
            let held_by_another = self
                .table
                .owner_of(session)
                .is_some_and(|owner| Some(owner.as_str()) != who);
            if held_by_another || who.is_none() {
                self.tally(who, marshal_entities::REFUSED_NOT_HELD);
            }
            if (held_by_another || who.is_none())
                && let Some(line) = not_held_line(who, what, session, true, Instant::now())
            {
                warn(line);
            }
        })
    }
}

impl<A: Authorizer> Authorizer for SessionBinding<A> {
    fn authorize(
        &self,
        identity: &AuthenticatedIdentity,
        request: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        self.inner.authorize(identity, request)?;
        let who = principal_key(&identity.principal);
        self.check(Some(&who), request)
    }

    fn authorize_anonymous(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        self.inner.authorize_anonymous(request)?;
        self.check(None, request)
    }

    // The provider reads these on the outermost authorizer to revoke open
    // connections and recheck subscriptions, so they must be the inner's.
    fn revision(&self) -> u64 {
        self.inner.revision()
    }

    fn session_revision(&self, identity: Option<&AuthenticatedIdentity>) -> u64 {
        self.inner.session_revision(identity)
    }
}

/// How often one principal's refusals of one kind are logged (MAR-147,
/// MAR-155).
const RAW_REFUSAL_WINDOW: Duration = Duration::from_secs(60);

/// Per principal: when its window began and how many were left out since.
type Refusals = LazyLock<Mutex<HashMap<String, (Instant, u64)>>>;

/// Refused raw Session events (MAR-147).
static RAW_REFUSALS: Refusals = LazyLock::new(Default::default);

/// Refused writes to a session the principal doesn't hold (MAR-155).
static NOT_HELD_REFUSALS: Refusals = LazyLock::new(Default::default);

/// `Some(n)`: log this refusal from `who`, and say `n` were left out before
/// it. `None`: leave it out. One line per principal a [`RAW_REFUSAL_WINDOW`];
/// past 1024 principals, ended windows are swept first.
fn admit_refusal(refusals: &Refusals, who: &str, now: Instant) -> Option<u64> {
    let mut seen = refusals.lock().unwrap_or_else(PoisonError::into_inner);
    if seen.len() >= 1024 {
        seen.retain(|_, (since, _)| now.duration_since(*since) < RAW_REFUSAL_WINDOW);
    }
    match seen.get_mut(who) {
        Some((since, left)) if now.duration_since(*since) < RAW_REFUSAL_WINDOW => {
            *left += 1;
            None
        }
        Some((since, left)) => {
            *since = now;
            Some(std::mem::take(left))
        }
        None => {
            seen.insert(who.to_owned(), (now, 0));
            Some(0)
        }
    }
}

/// A refusal's journal line; tests read them back through `conn_log`'s capture.
fn warn(line: String) {
    log::warn!("{line}");
    #[cfg(test)]
    crate::conn_log::tests::capture(&line);
}

fn left_out(n: u64) -> String {
    match n {
        0 => String::new(),
        n => format!(" ({n} more from it left out of the log before this)"),
    }
}

/// The journal line for a refused write to `session`, which `who` doesn't
/// hold (MAR-155), or `None` to leave it out (see [`admit_refusal`]). It names
/// who tried and what, so an operator sees a paired machine reaching for
/// another's session; like [`bind_to`], it doesn't name the holder.
fn not_held_line(
    who: Option<&str>,
    what: &str,
    session: &str,
    held: bool,
    now: Instant,
) -> Option<String> {
    let who = who.map_or_else(|| "an anonymous caller".to_owned(), who_is);
    let more = left_out(admit_refusal(&NOT_HELD_REFUSALS, &who, now)?);
    let holder = if held {
        "another principal holds it"
    } else {
        "nobody holds it"
    };
    Some(format!(
        "[auth] refused {what} on session {session} for {who}: {holder} (MAR-155){more}"
    ))
}

/// The journal line for a refused raw Session event, or `None` to leave it
/// out: one per principal a [`RAW_REFUSAL_WINDOW`], the next counting those
/// left out (a client retrying on every reconnect can't flood the journal).
fn raw_refusal_line(
    who: Option<&str>,
    change: EventChange,
    id: Option<&str>,
    now: Instant,
) -> Option<String> {
    let who = who.unwrap_or("an anonymous caller");
    let more = left_out(admit_refusal(&RAW_REFUSALS, who, now)?);
    let (what, instead) = match change {
        EventChange::Set => (
            "SET",
            "RegisterSession to register, or a SetSession* setter to change one field",
        ),
        EventChange::Delete => ("DEL", "LeaveSession to leave the roster"),
    };
    Some(format!(
        "[auth] refused a raw Session {what} for {} from {who}: a client writes a Session row \
         only through a command; use {instead} (MAR-147){more}",
        id.unwrap_or("(no id)")
    ))
}

/// How long a refusal counts on the roster (MAR-160).
pub const REFUSAL_HOUR_MS: i64 = 60 * 60 * 1000;

/// How often one row is rewritten while refusals keep coming.
const REFUSAL_WRITE_EVERY_MS: i64 = 60 * 1000;

/// At most this many principal and kind pairs, as the journal's limiter.
const REFUSAL_ROWS: usize = 1024;

/// The longest principal name shown; past it, the name is cut.
const SHOWN_MAX: usize = 64;

#[derive(Clone, Copy)]
struct Tallied {
    since: i64,
    last_at: i64,
    count: u64,
    written_at: Option<i64>,
    dirty: bool,
}

type Tally = Mutex<HashMap<(String, &'static str), Tallied>>;

/// Per (shown principal, kind): this hour's refusals (MAR-160).
static REFUSAL_TALLY: LazyLock<Tally> = LazyLock::new(Default::default);

/// The daemon's own name for a caller, for the roster: never anything the
/// caller sent. `unpaired` for no principal, `this host` for the local
/// principal, a paired machine's pairing name, else issuer/subject; cut to
/// [`SHOWN_MAX`] characters with control characters dropped.
fn shown_principal(who: Option<&str>, local: Option<&str>) -> String {
    let Some(key) = who else {
        return "unpaired".to_owned();
    };
    if local == Some(key) || key.ends_with(&format!("\u{0}{}", crate::pairing::LOCAL_NAME)) {
        return "this host".to_owned();
    }
    let name = paired_machine(key).map_or_else(|| who_is(key), str::to_owned);
    let mut shown: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(SHOWN_MAX)
        .collect();
    if name.chars().count() > SHOWN_MAX {
        shown.push('…');
    }
    shown
}

fn tally_lock(tally: &Tally) -> MutexGuard<'_, HashMap<(String, &'static str), Tallied>> {
    tally.lock().unwrap_or_else(PoisonError::into_inner)
}

/// This hour's count of `kind` for `shown`, if any (MAR-160; for tests).
#[must_use]
pub fn tallied(shown: &str, kind: &str) -> Option<u64> {
    tally_lock(&REFUSAL_TALLY)
        .iter()
        .find(|((s, k), _)| s == shown && *k == kind)
        .map(|(_, t)| t.count)
}

/// Count one refusal of `kind` for `shown`. Bounded: past [`REFUSAL_ROWS`]
/// pairs, pairs quiet for an hour go first, and a new one that still doesn't
/// fit isn't counted (the journal still says it).
fn tally_refusal(into: &Tally, shown: String, kind: &'static str, now_ms: i64) {
    let mut tally = tally_lock(into);
    if let Some(t) = tally.get_mut(&(shown.clone(), kind)) {
        if now_ms - t.since > REFUSAL_HOUR_MS {
            t.since = now_ms;
            t.count = 0;
        }
        t.count += 1;
        t.last_at = now_ms;
        t.dirty = true;
        return;
    }
    if tally.len() >= REFUSAL_ROWS {
        tally.retain(|_, t| now_ms - t.last_at <= REFUSAL_HOUR_MS);
        if tally.len() >= REFUSAL_ROWS {
            return;
        }
    }
    tally.insert(
        (shown, kind),
        Tallied {
            since: now_ms,
            last_at: now_ms,
            count: 1,
            written_at: None,
            dirty: true,
        },
    );
}

/// The row id for a principal's refusals of one kind.
#[must_use]
pub fn refusal_id(shown: &str, kind: &str) -> String {
    format!("{kind}:{shown}")
}

/// What the sweep should write now (MAR-160): rows changed since they were
/// last written, each at most once a [`REFUSAL_WRITE_EVERY_MS`], and the ids
/// of pairs quiet for an hour, which leave the tally and the store.
#[must_use]
pub fn refusals_due(now_ms: i64) -> (Vec<marshal_entities::Refusal>, Vec<String>) {
    due_from(&REFUSAL_TALLY, now_ms)
}

fn due_from(from: &Tally, now_ms: i64) -> (Vec<marshal_entities::Refusal>, Vec<String>) {
    let mut tally = tally_lock(from);
    let mut gone = Vec::new();
    tally.retain(|(shown, kind), t| {
        let keep = now_ms - t.last_at <= REFUSAL_HOUR_MS;
        if !keep {
            gone.push(refusal_id(shown, kind));
        }
        keep
    });
    let mut due = Vec::new();
    for ((shown, kind), t) in tally.iter_mut() {
        if t.dirty
            && t.written_at
                .is_none_or(|at| now_ms - at >= REFUSAL_WRITE_EVERY_MS)
        {
            t.dirty = false;
            t.written_at = Some(now_ms);
            due.push(marshal_entities::Refusal {
                id: marshal_entities::RefusalId(Arc::from(refusal_id(shown, kind))),
                principal: shown.clone(),
                kind: (*kind).to_owned(),
                advice: marshal_entities::refusal_advice(kind).to_owned(),
                count: t.count,
                since: t.since,
                last_at: t.last_at,
            });
        }
    }
    (due, gone)
}

/// The daemon's entities that no client may write: the nickname sagas and
/// succession keep them.
fn daemon_owned(entity_type: &str) -> bool {
    entity_type == SessionIdentity::ENTITY_NAME_STATIC
        || entity_type == SessionNickname::ENTITY_NAME_STATIC
        || entity_type == Succession::ENTITY_NAME_STATIC
        || entity_type == marshal_entities::Refusal::ENTITY_NAME_STATIC
}

/// The machine behind a principal key, when it's a paired machine's: the
/// subject of a `marshal-pairing` principal other than the local one.
fn paired_machine(key: &str) -> Option<&str> {
    let (issuer, subject) = key.split_once('\u{0}')?;
    (issuer == crate::pairing::ISSUER && subject != crate::pairing::LOCAL_NAME).then_some(subject)
}

fn bind_to_local(table: &Table, local: Option<&str>, session: &str) -> bool {
    let Some(local) = local else {
        log::warn!(
            "[auth] session {session} registered through the hook listener is unowned: no local \
             principal is configured, so under auth nothing can act for it"
        );
        return false;
    };
    bind_to(table, local, session)
}

/// Claim `session` for the principal `key`. False, and a line that names
/// neither the holder nor its other sessions, when another principal holds it.
fn bind_to(table: &Table, key: &str, session: &str) -> bool {
    match table.claim(Some(key), session) {
        Ok(()) => true,
        Err(_) => {
            log::warn!(
                "[auth] session {session} registered through the hook listener is held by another \
                 principal, so it isn't bound to this one"
            );
            false
        }
    }
}

struct Installed {
    table: Arc<Table>,
    local: Option<String>,
}

static INSTALLED: Mutex<Option<Installed>> = Mutex::new(None);

fn installed() -> MutexGuard<'static, Option<Installed>> {
    INSTALLED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bind a session the hook listener registered to the installed binding's
/// local principal. With no binding installed (plain mode) it's a no-op, and
/// false.
pub fn bind_local(session: &str) -> bool {
    let guard = installed();
    let Some(Installed { table, local }) = guard.as_ref() else {
        return false;
    };
    bind_to_local(table, local.as_deref(), session)
}

/// Bind a session the hook listener registered to `principal`, the verified
/// owner of the token the request carried (MAR-81). With no binding installed
/// (plain mode) it's a no-op, and false.
pub fn bind(session: &str, principal: &Principal) -> bool {
    let guard = installed();
    let Some(Installed { table, .. }) = guard.as_ref() else {
        return false;
    };
    bind_to(table, &principal_key(principal), session)
}

/// Whether `session` is held by a principal other than `principal` (MAR-81):
/// the check a hook makes before acting for a session it didn't register.
/// Unbound, or no binding installed, is false.
pub fn held_by_another(session: &str, principal: &Principal) -> bool {
    installed().as_ref().is_some_and(|Installed { table, .. }| {
        table
            .owner_of(session)
            .is_some_and(|owner| owner != principal_key(principal))
    })
}

/// Forget who held a session that has gone: ended, swept or forgotten. With
/// no binding installed it's a no-op, and false.
pub fn release(session: &str) -> bool {
    installed()
        .as_ref()
        .is_some_and(|Installed { table, .. }| table.release(session))
}

/// The sessions held by a paired machine that `paired` no longer names, each
/// with that machine (MAR-138). Empty with no binding installed (plain mode).
#[must_use]
pub fn held_by_unpaired(paired: &[String]) -> Vec<(Arc<str>, String)> {
    installed()
        .as_ref()
        .map_or_else(Vec::new, |Installed { table, .. }| {
            table.held_by_unpaired(|machine| paired.iter().any(|p| p == machine))
        })
}

/// For succession (MAR-83): whether two sessions are, or were, one
/// principal's. `None` with no binding installed (plain mode: succession is
/// unrestricted); `Some(false)` when either is unknown.
pub fn same_principal(a: &str, b: &str) -> Option<bool> {
    installed()
        .as_ref()
        .map(|Installed { table, .. }| table.same_principal(a, b))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use myko_auth::PrincipalKind;
    use serde_json::json;

    use super::*;

    /// An inner authorizer that allows everything, anonymous callers
    /// included, so each refusal below is the binding's own.
    struct AllowAll;

    impl Authorizer for AllowAll {
        fn authorize(
            &self,
            _identity: &AuthenticatedIdentity,
            _request: AuthorizationRequest<'_>,
        ) -> Result<(), AuthError> {
            Ok(())
        }

        fn authorize_anonymous(&self, _request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
            Ok(())
        }
    }

    fn principal(subject: &str) -> Principal {
        Principal {
            issuer: "test".into(),
            subject: subject.into(),
            kind: PrincipalKind::Agent,
        }
    }

    fn identity(subject: &str) -> AuthenticatedIdentity {
        AuthenticatedIdentity {
            user_id: None,
            principal: principal(subject),
            client_id: None,
            scopes: vec![],
            delegation: vec![],
            claims: Value::Null,
            expires_at: SystemTime::now() + Duration::from_secs(60),
        }
    }

    fn command<'a>(operation: &'a str, arguments: &'a Value) -> AuthorizationRequest<'a> {
        AuthorizationRequest::Execute {
            kind: OperationKind::Command,
            operation,
            arguments,
        }
    }

    fn event<'a>(
        entity_type: &'a str,
        change: EventChange,
        proposed: &'a Value,
    ) -> AuthorizationRequest<'a> {
        AuthorizationRequest::ClientEvent {
            entity_type,
            change,
            proposed,
        }
    }

    fn register(id: &str) -> Value {
        json!({ "session": { "id": id, "pid": 1, "cwd": "/w" } })
    }

    #[test]
    fn a_principal_holds_what_it_registers_and_nothing_else() {
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        assert_eq!(
            binding.table().owner_of("s1").as_deref(),
            Some(principal_key(&alice.principal).as_str())
        );
        let own = json!({ "id": "s1", "activity": "busy" });
        assert!(
            binding
                .authorize(&alice, command("SetSessionActivity", &own))
                .is_ok()
        );
        assert_eq!(
            binding.authorize(&bob, command("SetSessionActivity", &own)),
            Err(AuthError::Forbidden)
        );
        let as_s1 = json!({ "toSessionId": "s9", "body": "hi", "asSession": "s1" });
        assert!(
            binding
                .authorize(&alice, command("SendMessage", &as_s1))
                .is_ok()
        );
        assert_eq!(
            binding.authorize(&bob, command("SendMessage", &as_s1)),
            Err(AuthError::Forbidden)
        );
        // A command naming no session passes to the handler, which resolves
        // the caller from its connection.
        let plain = json!({ "toSessionId": "s9", "body": "hi" });
        assert!(
            binding
                .authorize(&bob, command("SendMessage", &plain))
                .is_ok()
        );
    }

    #[test]
    fn a_session_is_not_taken_over_across_principals_but_its_own_restart_is_fine() {
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        assert_eq!(
            binding.authorize(&bob, command("RegisterSession", &register("s1"))),
            Err(AuthError::Forbidden)
        );
        let row = json!({ "id": "s1", "pid": 2 });
        assert_eq!(
            binding.authorize(
                &bob,
                event(Session::ENTITY_NAME_STATIC, EventChange::Set, &row)
            ),
            Err(AuthError::Forbidden)
        );
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        // MAR-147: a raw SET is refused even for the holder's own row.
        assert_eq!(
            binding.authorize(
                &alice,
                event(Session::ENTITY_NAME_STATIC, EventChange::Set, &row)
            ),
            Err(AuthError::Forbidden)
        );
    }

    #[test]
    fn a_delete_and_a_revoke_release_a_binding_once_between_them() {
        // MAR-141 beside MAR-138: an allowed DeleteSession releases the
        // binding, so the revoke sweep no longer lists it; a second release
        // is a no-op and keeps who held it for succession.
        let binding = SessionBinding::new(AllowAll, None);
        let mut laptop = identity("laptop");
        laptop.principal.issuer = crate::pairing::ISSUER.into();
        laptop.principal.kind = PrincipalKind::Agent;
        for id in ["deleted", "revoked"] {
            assert!(
                binding
                    .authorize(&laptop, command("RegisterSession", &register(id)))
                    .is_ok()
            );
        }
        assert!(
            binding
                .authorize(
                    &laptop,
                    command("DeleteSession", &json!({ "id": "deleted" }))
                )
                .is_ok()
        );
        let unpaired = |_: &str| false;
        assert_eq!(
            binding.table().held_by_unpaired(unpaired),
            vec![(Arc::from("revoked"), "laptop".to_string())],
            "the deleted session left nothing for the revoke to release"
        );
        assert!(!binding.table().release("deleted"), "released once already");
        assert_eq!(
            binding.table().owner_or_former("deleted").as_deref(),
            Some(principal_key(&laptop.principal).as_str()),
            "the first release's record stands"
        );
        // The revoke's release, then a late delete from the same machine:
        // refused, since it holds nothing now (its token is refused anyway).
        assert!(binding.table().release("revoked"));
        assert!(binding.table().held_by_unpaired(unpaired).is_empty());
        assert_eq!(
            binding.authorize(
                &laptop,
                command("DeleteSession", &json!({ "id": "revoked" }))
            ),
            Err(AuthError::Forbidden)
        );
    }

    #[test]
    fn myko_rechecks_a_delete_and_only_its_own_release_lets_it_through() {
        // MAR-152: myko authorizes a command again just before running it.
        // The holder's DeleteSession passes both checks; the first releases.
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        for id in ["s1", "s2"] {
            assert!(
                binding
                    .authorize(&alice, command("RegisterSession", &register(id)))
                    .is_ok()
            );
        }
        let delete = json!({ "id": "s1" });
        assert!(
            binding
                .authorize(&alice, command("DeleteSession", &delete))
                .is_ok()
        );
        assert!(
            binding.table().owner_of("s1").is_none(),
            "the first check released it"
        );
        assert!(
            binding
                .authorize(&alice, command("DeleteSession", &delete))
                .is_ok(),
            "myko's second check of the same delete"
        );
        assert_eq!(
            binding.authorize(&bob, command("DeleteSession", &delete)),
            Err(AuthError::Forbidden),
            "only the principal that released it"
        );

        // Only within the window, and only until the id is claimed again.
        let key = principal_key(&alice.principal);
        let table = binding.table();
        table.release_for_delete("s2", 1_000);
        assert!(
            table
                .may_delete(Some(&key), "s2", 1_000 + JUST_RELEASED_MS)
                .is_ok()
        );
        assert_eq!(
            table.may_delete(Some(&key), "s2", 1_001 + JUST_RELEASED_MS),
            Err(AuthError::Forbidden),
            "a minute on, released is just released"
        );
        assert!(
            binding
                .authorize(&bob, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        assert_eq!(
            binding.authorize(&alice, command("DeleteSession", &delete)),
            Err(AuthError::Forbidden),
            "claimed again: the former holder's delete is refused"
        );
    }

    #[test]
    fn a_principal_leaves_only_as_a_session_it_holds() {
        // MAR-143: LeaveSession is checked like a setter. Its binding goes
        // once the row has (the daemon's after-leave steps), not here.
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        let leave = json!({ "id": "s1" });
        assert_eq!(
            binding.authorize(&bob, command("LeaveSession", &leave)),
            Err(AuthError::Forbidden)
        );
        assert_eq!(
            binding.authorize_anonymous(command("LeaveSession", &leave)),
            Err(AuthError::Forbidden)
        );
        assert!(
            binding
                .authorize(&alice, command("LeaveSession", &leave))
                .is_ok()
        );
        assert_eq!(
            binding.table().owner_of("s1").as_deref(),
            Some(principal_key(&alice.principal).as_str()),
            "authorising isn't leaving: the command may still fail"
        );
    }

    #[test]
    fn a_principal_deletes_only_the_sessions_it_holds() {
        // MAR-141: myko's generated DeleteSession / DeleteSessions.
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        for (who, id) in [(&alice, "a1"), (&alice, "a2"), (&bob, "b1")] {
            assert!(
                binding
                    .authorize(who, command("RegisterSession", &register(id)))
                    .is_ok()
            );
        }
        let one = |id: &str| json!({ "id": id });
        assert_eq!(
            binding.authorize(&bob, command("DeleteSession", &one("a1"))),
            Err(AuthError::Forbidden),
            "bob can't delete alice's session"
        );
        assert_eq!(
            binding.authorize(&alice, command("DeleteSession", &one("never-registered"))),
            Err(AuthError::Forbidden),
            "nor a session nobody holds"
        );
        assert_eq!(
            binding.authorize(
                &alice,
                command("DeleteSessions", &json!({ "ids": ["a2", "b1"] }))
            ),
            Err(AuthError::Forbidden),
            "one id she doesn't hold refuses the whole batch"
        );
        assert_eq!(
            binding.table().owner_of("a2").as_deref(),
            Some(principal_key(&alice.principal).as_str()),
            "a refused batch releases nothing"
        );
        assert_eq!(
            binding.authorize_anonymous(command("DeleteSession", &one("a1"))),
            Err(AuthError::Forbidden),
            "an anonymous caller holds nothing"
        );

        assert!(
            binding
                .authorize(&alice, command("DeleteSession", &one("a1")))
                .is_ok()
        );
        assert_eq!(
            binding.table().owner_of("a1"),
            None,
            "her delete releases it"
        );
        assert!(
            binding
                .authorize(&bob, command("DeleteSessions", &json!({ "ids": ["b1"] })))
                .is_ok()
        );
        assert_eq!(binding.table().owner_of("b1"), None);
    }

    #[test]
    fn client_events_name_a_session_the_caller_holds() {
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        let cases = [
            (
                Message::ENTITY_NAME_STATIC,
                json!({ "id": "m1", "fromSessionId": "s1" }),
            ),
            (
                MessageRead::ENTITY_NAME_STATIC,
                json!({ "id": "r1", "messageId": "m1", "sessionId": "s1" }),
            ),
            (
                RoomMember::ENTITY_NAME_STATIC,
                json!({ "id": "rm1", "sessionId": "s1" }),
            ),
            (
                WakeWatcher::ENTITY_NAME_STATIC,
                json!({ "id": "s1", "until": 1 }),
            ),
            (
                WakeWatcher::ENTITY_NAME_STATIC,
                json!({ "id": "bridge:s1", "sessionId": "s1", "until": 1 }),
            ),
        ];
        for (entity, proposed) in &cases {
            assert!(
                binding
                    .authorize(&alice, event(entity, EventChange::Set, proposed))
                    .is_ok(),
                "{entity}: its holder writes it"
            );
            assert_eq!(
                binding.authorize(&bob, event(entity, EventChange::Set, proposed)),
                Err(AuthError::Forbidden),
                "{entity}: another principal doesn't"
            );
        }
        // An entity that names no session is the inner authorizer's business.
        let room = json!({ "id": "room1", "name": "everyone" });
        assert!(
            binding
                .authorize(&bob, event("Room", EventChange::Set, &room))
                .is_ok()
        );
    }

    #[test]
    fn the_daemons_own_entities_are_refused_to_every_client() {
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        for entity in [
            SessionIdentity::ENTITY_NAME_STATIC,
            SessionNickname::ENTITY_NAME_STATIC,
            Succession::ENTITY_NAME_STATIC,
        ] {
            let row = json!({ "id": "s1" });
            assert_eq!(
                binding.authorize(&alice, event(entity, EventChange::Set, &row)),
                Err(AuthError::Forbidden),
                "{entity}"
            );
            assert_eq!(
                binding.authorize(&alice, event(entity, EventChange::Delete, &row)),
                Err(AuthError::Forbidden),
                "{entity}"
            );
        }
    }

    #[test]
    fn an_anonymous_caller_holds_nothing() {
        let binding = SessionBinding::new(AllowAll, None);
        assert_eq!(
            binding.authorize_anonymous(command("RegisterSession", &register("s1"))),
            Err(AuthError::Forbidden)
        );
        let as_s1 = json!({ "asSession": "s1" });
        assert_eq!(
            binding.authorize_anonymous(command("ReadMessages", &as_s1)),
            Err(AuthError::Forbidden)
        );
        assert!(binding.table().is_empty());
    }

    #[test]
    fn under_auth_a_raw_session_event_is_refused_and_every_command_still_works() {
        // MAR-147: each refused path.
        let local = principal("murph-local");
        let binding = SessionBinding::new(AllowAll, Some(&local));
        let alice = identity("alice");
        let bob = identity("bob");
        let host = identity("murph-local");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        let row = json!({ "id": "s1", "pid": 1, "cwd": "/w" });
        let fresh = json!({ "id": "never-registered", "pid": 1, "cwd": "/w" });
        for change in [EventChange::Set, EventChange::Delete] {
            for (who, what, proposed) in [
                (Some(&alice), "its own row", &row),
                (Some(&bob), "another's row", &row),
                (Some(&alice), "a row nobody holds", &fresh),
                (Some(&host), "the local principal", &row),
                (None, "an anonymous caller", &row),
            ] {
                let request = event(Session::ENTITY_NAME_STATIC, change, proposed);
                let answer = match who {
                    Some(who) => binding.authorize(who, request),
                    None => binding.authorize_anonymous(request),
                };
                assert_eq!(answer, Err(AuthError::Forbidden), "{change:?}: {what}");
            }
        }
        let no_id = json!({ "pid": 1 });
        assert_eq!(
            binding.authorize(
                &alice,
                event(Session::ENTITY_NAME_STATIC, EventChange::Set, &no_id)
            ),
            Err(AuthError::Forbidden),
            "nor one with no id"
        );
        assert_eq!(
            binding.table().owner_of("s1").as_deref(),
            Some(principal_key(&alice.principal).as_str()),
            "a refused raw event neither claims nor releases"
        );
        assert_eq!(binding.table().owner_of("never-registered"), None);

        // And each command path still works for the holder.
        for setter in [
            "SetSessionGitBranch",
            "SetSessionSessionName",
            "SetSessionActivity",
            "SetSessionActivityAt",
            "SetSessionLastActivityAt",
            "SetSessionLastTool",
            "SetSessionLastToolAt",
            "SetSessionWaiterUnreachableSince",
            "SetSessionCurrentTask",
        ] {
            assert!(
                binding
                    .authorize(&alice, command(setter, &json!({ "id": "s1" })))
                    .is_ok(),
                "{setter}"
            );
            assert_eq!(
                binding.authorize(&bob, command(setter, &json!({ "id": "s1" }))),
                Err(AuthError::Forbidden),
                "{setter} by another"
            );
        }
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        assert!(
            binding
                .authorize(&alice, command("LeaveSession", &json!({ "id": "s1" })))
                .is_ok()
        );
        assert!(
            binding
                .authorize(&alice, command("DeleteSession", &json!({ "id": "s1" })))
                .is_ok()
        );
        // Other entities' events are as before: a Message as its own sender.
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s2")))
                .is_ok()
        );
        let message = json!({ "id": "m1", "fromSessionId": "s2" });
        assert!(
            binding
                .authorize(
                    &alice,
                    event(Message::ENTITY_NAME_STATIC, EventChange::Set, &message)
                )
                .is_ok()
        );
    }

    #[test]
    fn a_refused_raw_session_event_is_logged_once_a_minute_per_principal() {
        let start = Instant::now();
        let line = |who: &str, change, at| raw_refusal_line(Some(who), change, Some("s9"), at);
        let first = line("mar147-carol", EventChange::Set, start).expect("the first is logged");
        assert!(
            first.contains("raw Session SET for s9 from mar147-carol"),
            "{first}"
        );
        assert!(first.contains("use RegisterSession to register"), "{first}");
        assert!(
            line(
                "mar147-carol",
                EventChange::Delete,
                start + Duration::from_secs(5)
            )
            .is_none()
        );
        assert!(
            line(
                "mar147-carol",
                EventChange::Set,
                start + Duration::from_secs(30)
            )
            .is_none()
        );
        let other = line(
            "mar147-dave",
            EventChange::Delete,
            start + Duration::from_secs(30),
        )
        .expect("another principal has its own minute");
        assert!(
            other.contains("use LeaveSession to leave the roster"),
            "{other}"
        );
        let next = line(
            "mar147-carol",
            EventChange::Delete,
            start + Duration::from_secs(61),
        )
        .expect("a new minute");
        assert!(
            next.contains("(2 more from it left out of the log before this)"),
            "{next}"
        );
        // A row with no id says so. Each principal here is this test's own:
        // the limiter is process-wide, and tests run in parallel.
        let bare =
            raw_refusal_line(Some("mar147-erin"), EventChange::Set, None, start).expect("logged");
        assert!(bare.contains("for (no id) from mar147-erin"), "{bare}");
    }

    #[test]
    fn a_refused_write_to_a_session_not_held_is_logged_once_a_minute_per_principal() {
        // MAR-155: each refused path says who tried, what, and on which session.
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("mar155-alice");
        let bob = identity("mar155-bob");
        let carol = identity("mar155-carol");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s155")))
                .is_ok()
        );
        assert_eq!(
            binding.authorize(
                &bob,
                command("SetSessionActivity", &json!({ "id": "s155" }))
            ),
            Err(AuthError::Forbidden)
        );
        let lines = crate::conn_log::tests::lines_with("mar155-bob");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("refused SetSessionActivity on session s155 for ")
                && lines[0].contains("another principal holds it (MAR-155)"),
            "{lines:?}"
        );
        assert!(
            !lines[0].contains("mar155-alice"),
            "the holder isn't named: {lines:?}"
        );
        // Bob's further refusals this minute, of any kind, are counted, not logged.
        let as_s155 = json!({ "asSession": "s155" });
        assert!(
            binding
                .authorize(&bob, command("SendMessage", &as_s155))
                .is_err()
        );
        assert!(
            binding
                .authorize(&bob, command("RegisterSession", &register("s155")))
                .is_err()
        );
        assert_eq!(crate::conn_log::tests::lines_with("mar155-bob").len(), 1);
        // Carol has her own minute; an event names its entity, and a session
        // nobody holds says so.
        let message = json!({ "id": "m155", "fromSessionId": "nobodys" });
        assert_eq!(
            binding.authorize(
                &carol,
                event(Message::ENTITY_NAME_STATIC, EventChange::Set, &message)
            ),
            Err(AuthError::Forbidden)
        );
        let lines = crate::conn_log::tests::lines_with("mar155-carol");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("refused a Message SET on session nobodys for ")
                && lines[0].contains("nobody holds it"),
            "{lines:?}"
        );
        // The holder's own writes log nothing.
        assert!(
            binding
                .authorize(
                    &alice,
                    command("SetSessionActivity", &json!({ "id": "s155" }))
                )
                .is_ok()
        );
        assert!(crate::conn_log::tests::lines_with("mar155-alice").is_empty());
    }

    #[test]
    fn a_refused_delete_is_logged_and_the_holders_rechecked_delete_is_not() {
        // MAR-155 beside MAR-152: myko checks a command twice, and the holder's
        // delete passes the second check after the first released the id.
        let binding = SessionBinding::new(AllowAll, None);
        let erin = identity("mar155-erin");
        let frank = identity("mar155-frank");
        assert!(
            binding
                .authorize(&erin, command("RegisterSession", &register("s-del")))
                .is_ok()
        );
        let delete = json!({ "id": "s-del" });
        assert_eq!(
            binding.authorize(&frank, command("DeleteSession", &delete)),
            Err(AuthError::Forbidden)
        );
        let lines = crate::conn_log::tests::lines_with("mar155-frank");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("refused DeleteSession on session s-del for ")
                && lines[0].contains("another principal holds it"),
            "{lines:?}"
        );
        for pass in ["first", "second (myko's re-check)"] {
            assert!(
                binding
                    .authorize(&erin, command("DeleteSession", &delete))
                    .is_ok(),
                "{pass}"
            );
        }
        assert!(
            crate::conn_log::tests::lines_with("mar155-erin").is_empty(),
            "the holder's delete logs nothing on either pass"
        );
    }

    #[test]
    fn the_roster_names_a_principal_only_by_the_daemons_own_name() {
        // MAR-160, condition 1: nothing the caller chose, unbounded.
        let pairing = |m: &str| format!("{}\u{0}{m}", crate::pairing::ISSUER);
        let local = pairing(crate::pairing::LOCAL_NAME);
        assert_eq!(shown_principal(None, Some(&local)), "unpaired");
        assert_eq!(shown_principal(Some(&local), Some(&local)), "this host");
        assert_eq!(shown_principal(Some(&local), None), "this host");
        assert_eq!(
            shown_principal(Some(&pairing("laptop")), Some(&local)),
            "laptop"
        );
        assert_eq!(shown_principal(Some("test\u{0}alice"), None), "test/alice");
        let long = pairing(&format!("{}\u{7}{}", "x".repeat(60), "y".repeat(60)));
        let shown = shown_principal(Some(&long), None);
        assert_eq!(shown.chars().count(), SHOWN_MAX + 1, "{shown}");
        assert!(shown.ends_with('…') && !shown.contains('\u{7}'), "{shown}");
    }

    #[test]
    fn a_refusal_tally_is_written_at_most_once_a_minute_and_goes_after_an_hour() {
        // MAR-160, condition 2, on a map of this test's own.
        let tally = Tally::default();
        let raw = marshal_entities::REFUSED_RAW_SESSION_WRITE;
        let held = marshal_entities::REFUSED_NOT_HELD;
        tally_refusal(&tally, "laptop".into(), raw, 1_000);
        tally_refusal(&tally, "laptop".into(), raw, 2_000);
        tally_refusal(&tally, "unpaired".into(), held, 3_000);
        let (due, gone) = due_from(&tally, 4_000);
        assert!(gone.is_empty());
        assert_eq!(due.len(), 2);
        let laptop = due.iter().find(|r| r.principal == "laptop").unwrap();
        assert_eq!(laptop.id.0.as_ref(), "raw-session-write:laptop");
        assert_eq!(
            (laptop.count, laptop.since, laptop.last_at),
            (2, 1_000, 2_000)
        );
        assert!(
            laptop.advice.contains("RegisterSession"),
            "{}",
            laptop.advice
        );
        // More within the minute: counted, not written until it's up.
        tally_refusal(&tally, "laptop".into(), raw, 30_000);
        assert!(due_from(&tally, 40_000).0.is_empty());
        let (due, _) = due_from(&tally, 64_000);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].count, 3);
        // Nothing new: nothing written.
        assert!(due_from(&tally, 200_000).0.is_empty());
        // A new hour restarts the count; an hour quiet, and the row goes.
        tally_refusal(&tally, "laptop".into(), raw, 2_000 + REFUSAL_HOUR_MS);
        let (due, gone) = due_from(&tally, 3_000 + REFUSAL_HOUR_MS + 1);
        assert_eq!(due[0].count, 1);
        assert_eq!(gone, vec!["not-held:unpaired".to_string()]);
        let (_, gone) = due_from(&tally, 3_000 + 2 * REFUSAL_HOUR_MS);
        assert_eq!(gone, vec!["raw-session-write:laptop".to_string()]);
    }

    #[test]
    fn the_refusal_tally_is_bounded() {
        let tally = Tally::default();
        let raw = marshal_entities::REFUSED_RAW_SESSION_WRITE;
        for n in 0..REFUSAL_ROWS {
            tally_refusal(&tally, format!("p{n}"), raw, 1_000);
        }
        tally_refusal(&tally, "one-too-many".into(), raw, 2_000);
        assert_eq!(tally_lock(&tally).len(), REFUSAL_ROWS);
        assert!(!tally_lock(&tally).contains_key(&("one-too-many".to_string(), raw)));
        // An hour on, the quiet ones make room.
        tally_refusal(&tally, "later".into(), raw, 2_000 + REFUSAL_HOUR_MS);
        assert_eq!(tally_lock(&tally).len(), 1);
    }

    #[test]
    fn each_kind_of_refusal_is_tallied_and_no_client_writes_the_rows() {
        // MAR-160, condition 3: MAR-147's raw writes and MAR-155's not-held
        // writes, as separate kinds; and condition 2, daemon-owned.
        let binding = SessionBinding::new(AllowAll, None);
        let owner = identity("mar160-owner");
        let raw_writer = identity("mar160-raw");
        let reacher = identity("mar160-reacher");
        assert!(
            binding
                .authorize(&owner, command("RegisterSession", &register("s160")))
                .is_ok()
        );
        let row = json!({ "id": "s160" });
        let raw = marshal_entities::REFUSED_RAW_SESSION_WRITE;
        let held = marshal_entities::REFUSED_NOT_HELD;
        for change in [EventChange::Set, EventChange::Delete] {
            assert!(
                binding
                    .authorize(
                        &raw_writer,
                        event(Session::ENTITY_NAME_STATIC, change, &row)
                    )
                    .is_err()
            );
        }
        assert_eq!(tallied("test/mar160-raw", raw), Some(2));
        assert_eq!(tallied("test/mar160-raw", held), None);
        for operation in ["SetSessionActivity", "LeaveSession", "DeleteSession"] {
            assert!(
                binding
                    .authorize(&reacher, command(operation, &row))
                    .is_err(),
                "{operation}"
            );
        }
        assert!(
            binding
                .authorize(&reacher, command("RegisterSession", &register("s160")))
                .is_err()
        );
        assert_eq!(tallied("test/mar160-reacher", held), Some(4));
        assert_eq!(
            tallied("test/mar160-owner", held),
            None,
            "the holder's own writes count nothing"
        );
        let forged = json!({ "id": "not-held:someone", "principal": "x", "kind": "x",
            "advice": "x", "count": 0, "since": 0, "lastAt": 0 });
        for change in [EventChange::Set, EventChange::Delete] {
            assert_eq!(
                binding.authorize(
                    &owner,
                    event(
                        marshal_entities::Refusal::ENTITY_NAME_STATIC,
                        change,
                        &forged
                    )
                ),
                Err(AuthError::Forbidden),
                "{change:?}"
            );
        }
    }

    #[test]
    fn a_not_held_line_counts_what_its_minute_left_out() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let line = |what, secs| not_held_line(Some("mar155-dave"), what, "s1", true, at(secs));
        assert!(line("SetSessionActivity", 0).is_some());
        assert!(line("LeaveSession", 10).is_none());
        assert!(line("a RoomMember SET", 59).is_none());
        let next = line("LeaveSession", 61).expect("a new minute");
        assert!(
            next.contains("refused LeaveSession on session s1 for mar155-dave"),
            "{next}"
        );
        assert!(
            next.contains("(2 more from it left out of the log before this)"),
            "{next}"
        );
        let anonymous = not_held_line(None, "JoinRoom", "s2", false, at(1 << 30))
            .expect("its own window: other tests' anonymous refusals are now");
        assert!(
            anonymous.contains("for an anonymous caller: nobody holds it"),
            "{anonymous}"
        );
    }

    #[test]
    fn a_binding_goes_with_its_session() {
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        let row = json!({ "id": "s1" });
        // Another principal can't end it.
        assert_eq!(
            binding.authorize(
                &bob,
                event(Session::ENTITY_NAME_STATIC, EventChange::Delete, &row)
            ),
            Err(AuthError::Forbidden)
        );
        // MAR-147: so can't its holder, by a raw DEL; it leaves with
        // LeaveSession, whose binding goes once the row has.
        assert_eq!(
            binding.authorize(
                &alice,
                event(Session::ENTITY_NAME_STATIC, EventChange::Delete, &row)
            ),
            Err(AuthError::Forbidden)
        );
        assert!(
            binding
                .authorize(&alice, command("LeaveSession", &row))
                .is_ok()
        );
        assert!(binding.table().release("s1"), "still held until then");
        // The daemon's own paths (session-end, the sweep, forget) release too.
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s2")))
                .is_ok()
        );
        assert!(binding.table().release("s2"));
        assert!(!binding.table().release("s2"));
        assert!(
            binding
                .authorize(&bob, command("RegisterSession", &register("s2")))
                .is_ok()
        );
    }

    #[test]
    fn hook_registered_sessions_belong_to_the_local_principal_or_to_nobody() {
        let local = principal("murph-local");
        let binding = SessionBinding::new(AllowAll, Some(&local));
        let local_conn = identity("murph-local");
        let alice = identity("alice");
        assert!(binding.bind_local("codex-1"));
        let own = json!({ "id": "codex-1", "activity": "busy" });
        assert!(
            binding
                .authorize(&local_conn, command("SetSessionActivity", &own))
                .is_ok()
        );
        assert_eq!(
            binding.authorize(&alice, command("SetSessionActivity", &own)),
            Err(AuthError::Forbidden),
            "a remote principal can't act for a hook-registered session"
        );
        // The local principal is just a principal: it can't act for a session
        // a remote one registered over myko.
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("s1")))
                .is_ok()
        );
        let theirs = json!({ "id": "s1", "activity": "busy" });
        assert_eq!(
            binding.authorize(&local_conn, command("SetSessionActivity", &theirs)),
            Err(AuthError::Forbidden)
        );
        assert!(
            !binding.bind_local("s1"),
            "nor does binding steal a held id"
        );

        let unconfigured = SessionBinding::new(AllowAll, None);
        assert!(!unconfigured.bind_local("codex-2"));
        let orphan = json!({ "id": "codex-2", "activity": "busy" });
        assert_eq!(
            unconfigured.authorize(&local_conn, command("SetSessionActivity", &orphan)),
            Err(AuthError::Forbidden),
            "with no local principal, a hook-registered session is nobody's"
        );
    }

    #[test]
    fn revocation_passes_through_the_wrapper() {
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Bumping(AtomicU64);
        impl Authorizer for Bumping {
            fn authorize(
                &self,
                _identity: &AuthenticatedIdentity,
                _request: AuthorizationRequest<'_>,
            ) -> Result<(), AuthError> {
                Ok(())
            }
            fn revision(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
            fn session_revision(&self, identity: Option<&AuthenticatedIdentity>) -> u64 {
                // Not derived from revision(), so a forwarded value is told
                // from the trait's default.
                self.revision() + if identity.is_some() { 1000 } else { 2000 }
            }
        }
        let binding = SessionBinding::new(Bumping(AtomicU64::new(7)), None);
        let alice = identity("alice");
        assert_eq!(binding.revision(), 7);
        assert_eq!(binding.session_revision(Some(&alice)), 1007);
        assert_eq!(binding.session_revision(None), 2007);
        // An unpair or a policy edit bumps the inner; the wrapper shows it.
        binding.inner.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(binding.revision(), 8);
        assert_eq!(binding.session_revision(Some(&alice)), 1008);
    }

    #[test]
    fn a_released_sessions_principal_is_remembered_for_succession() {
        let binding = SessionBinding::new(AllowAll, None);
        let alice = identity("alice");
        let bob = identity("bob");
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("old")))
                .is_ok()
        );
        assert!(
            binding
                .authorize(&alice, command("RegisterSession", &register("new")))
                .is_ok()
        );
        assert!(
            binding
                .authorize(&bob, command("RegisterSession", &register("other")))
                .is_ok()
        );
        let table = binding.table();
        assert!(table.same_principal("old", "new"));
        assert!(!table.same_principal("old", "other"));
        // The sweep releases the dead one before the late recheck asks.
        assert!(table.release_at("old", 1_000));
        assert!(table.owner_of("old").is_none());
        assert!(
            table.same_principal("old", "new"),
            "remembered after release"
        );
        assert!(!table.same_principal("old", "other"));
        assert!(
            !table.same_principal("old", "never-registered"),
            "unknown is different"
        );
        // A day later it's forgotten, when something else is released.
        assert!(
            binding
                .authorize(&bob, command("RegisterSession", &register("gone")))
                .is_ok()
        );
        assert!(table.release_at("gone", 1_000 + FORMER_MS + 1));
        assert!(table.owner_or_former("old").is_none());
        assert!(table.owner_or_former("gone").is_some());
    }

    // The one test of the process-wide install, so it can't race another.
    /// The installed binding is one per process, so the tests that install,
    /// read or clear it take turns (MAR-91): under parallel test threads, one
    /// test's "plain mode" teardown could clear it between another's install
    /// and release.
    static GLOBAL_BINDING: Mutex<()> = Mutex::new(());

    fn my_turn() -> MutexGuard<'static, ()> {
        GLOBAL_BINDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[test]
    fn the_installed_binding_serves_the_hook_listener_and_cleanup() {
        let _turn = my_turn();
        assert!(
            !bind_local("before-install"),
            "plain mode: nothing installed"
        );
        assert!(!release("before-install"));
        let local = principal("murph-local");
        let binding = SessionBinding::new(AllowAll, Some(&local));
        binding.install();
        assert!(bind_local("codex-3"));
        assert_eq!(
            binding.table().owner_of("codex-3").as_deref(),
            Some(principal_key(&local).as_str())
        );
        assert!(release("codex-3"));
        assert!(binding.table().is_empty());
        assert_eq!(
            same_principal("codex-3", "codex-3"),
            Some(true),
            "remembered"
        );
        assert_eq!(same_principal("codex-3", "nobody"), Some(false));
        *installed() = None;
        assert_eq!(same_principal("codex-3", "codex-3"), None, "plain mode");
    }

    #[test]
    fn a_row_nobody_is_known_to_hold_goes_to_the_machine_it_names() {
        let local = format!(
            "{}\u{0}{}",
            crate::pairing::ISSUER,
            crate::pairing::LOCAL_NAME
        );
        let paired = vec!["a1".to_string(), "desk".to_string()];
        let machine = |m: &str| Legacy::Only(format!("{}\u{0}{m}", crate::pairing::ISSUER));
        assert_eq!(
            legacy_holder(Some("a1"), "Murph", &paired, &local),
            machine("a1")
        );
        assert_eq!(
            legacy_holder(Some("A1.local"), "Murph", &paired, &local),
            machine("a1")
        );
        assert_eq!(
            legacy_holder(Some("murph"), "Murph", &paired, &local),
            Legacy::Only(local.clone())
        );
        assert_eq!(
            legacy_holder(Some("Murph.local."), "Murph", &paired, &local),
            Legacy::Only(local.clone())
        );
        assert_eq!(
            legacy_holder(Some("elsewhere"), "Murph", &paired, &local),
            Legacy::Nobody("elsewhere".into())
        );
        assert_eq!(
            legacy_holder(None, "Murph", &paired, &local),
            Legacy::Nobody(String::new())
        );
        // A paired machine named like this host still wins: its name is attested.
        let same = vec!["murph".to_string()];
        assert_eq!(
            legacy_holder(Some("murph"), "Murph", &same, &local),
            machine("murph")
        );
    }

    #[test]
    fn a_persisted_table_reads_back_what_it_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bindings");
        let laptop = format!("{}\u{0}laptop", crate::pairing::ISSUER);
        {
            let table = Table::persisted(&file);
            assert!(table.is_empty());
            table.claim(Some(&laptop), "s-1").unwrap();
            table.claim(Some(&laptop), "s-2").unwrap();
            assert!(table.release("s-2"));
        }
        let again = Table::persisted(&file);
        assert_eq!(again.owner_of("s-1").as_deref(), Some(laptop.as_str()));
        assert_eq!(again.owner_of("s-2"), None);
        assert_eq!(
            again.owner_or_former("s-2").as_deref(),
            Some(laptop.as_str())
        );
        // Damaged, it's empty, never half read.
        std::fs::write(&file, "v1\nheld\ts-1\n").unwrap();
        assert!(Table::persisted(&file).is_empty());
    }

    #[test]
    fn a_failed_write_heals_on_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "").unwrap();
        let laptop = format!("{}\u{0}laptop", crate::pairing::ISSUER);
        // Its directory is a file: every write fails, and the claims still stand.
        let table = Table::persisted(&blocker.join("bindings"));
        table.claim(Some(&laptop), "s-1").unwrap();
        assert!(table.write_failed.load(Ordering::Relaxed));
        assert_eq!(table.owner_of("s-1").as_deref(), Some(laptop.as_str()));
        // Moved somewhere writable, the next change writes the whole table.
        let table = Table {
            file: Some(dir.path().join("bindings")),
            ..Table::default()
        };
        table.claim(Some(&laptop), "s-1").unwrap();
        table.claim(Some(&laptop), "s-2").unwrap();
        let read = Table::persisted(&dir.path().join("bindings"));
        assert_eq!(read.len(), 2);
    }

    #[test]
    fn only_an_unpaired_machines_sessions_are_held_by_the_unpaired() {
        let machine = |name: &str| {
            principal_key(&Principal {
                issuer: crate::pairing::ISSUER.into(),
                subject: name.into(),
                kind: PrincipalKind::Agent,
            })
        };
        let table = Table::default();
        table.claim(Some(&machine("laptop")), "s-laptop").unwrap();
        table.claim(Some(&machine("desk")), "s-desk").unwrap();
        table
            .claim(Some(&machine(crate::pairing::LOCAL_NAME)), "s-host")
            .unwrap();
        table
            .claim(Some(&principal_key(&principal("laptop"))), "s-other-issuer")
            .unwrap();

        let still = |paired: &'static [&'static str]| move |m: &str| paired.contains(&m);
        assert!(
            table
                .held_by_unpaired(still(&["laptop", "desk"]))
                .is_empty()
        );
        assert_eq!(
            table.held_by_unpaired(still(&["desk"])),
            vec![(Arc::from("s-laptop"), "laptop".to_string())],
            "the laptop's session only: not the host's, nor another issuer's laptop"
        );
        let mut both = table.held_by_unpaired(still(&[]));
        both.sort();
        assert_eq!(
            both,
            vec![
                (Arc::from("s-desk"), "desk".to_string()),
                (Arc::from("s-laptop"), "laptop".to_string()),
            ]
        );
    }

    #[test]
    fn hook_registered_sessions_can_belong_to_a_paired_principal() {
        let _turn = my_turn();
        let laptop = Principal {
            issuer: "marshal-pairing".into(),
            subject: "laptop".into(),
            kind: PrincipalKind::Agent,
        };
        let desk = Principal {
            issuer: "marshal-pairing".into(),
            subject: "desk".into(),
            kind: PrincipalKind::Agent,
        };
        let binding = SessionBinding::new(AllowAll, None);
        binding.install();
        assert!(
            bind("s-laptop", &laptop),
            "a free session binds to the paired principal"
        );
        assert!(bind("s-laptop", &laptop), "binding it again is fine");
        assert!(!bind("s-laptop", &desk), "another principal can't take it");
        assert!(!bind_local("s-laptop"), "nor the local one");
        assert_eq!(
            binding.table().owner_of("s-laptop").as_deref(),
            Some(principal_key(&laptop).as_str())
        );
        assert!(held_by_another("s-laptop", &desk));
        assert!(!held_by_another("s-laptop", &laptop));
        assert!(!held_by_another("s-free", &desk), "unbound is nobody's");
        assert!(release("s-laptop"));
        assert!(bind("s-laptop", &desk), "released, it's free again");
        *installed() = None;
    }

    #[test]
    fn a_raw_session_set_is_refused_whatever_host_it_declares() {
        // MAR-85 refused a paired machine's raw SET that declared another
        // host; MAR-147 refuses every raw SET, so RegisterSession, which
        // attests the host, is the only way a row is written.
        fn identity(subject: &str) -> AuthenticatedIdentity {
            AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: crate::pairing::ISSUER.into(),
                    subject: subject.into(),
                    kind: PrincipalKind::Agent,
                },
                client_id: None,
                scopes: vec![],
                delegation: vec![],
                claims: json!({}),
                expires_at: SystemTime::now() + Duration::from_secs(60),
            }
        }
        let binding = SessionBinding::new(AllowAll, Some(&identity("(local)").principal));
        fn set(proposed: &serde_json::Value) -> AuthorizationRequest<'_> {
            AuthorizationRequest::ClientEvent {
                entity_type: Session::ENTITY_NAME_STATIC,
                change: EventChange::Set,
                proposed,
            }
        }
        let laptop = identity("laptop");
        let local = identity("(local)");
        for (who, row) in [
            (
                &laptop,
                json!({"id": "s-attest", "host": {"name": "forged"}}),
            ),
            (
                &laptop,
                json!({"id": "s-attest", "host": {"name": "laptop"}}),
            ),
            (&laptop, json!({"id": "s-attest"})),
            (
                &local,
                json!({"id": "s-local", "host": {"name": "anything"}}),
            ),
        ] {
            assert_eq!(
                binding.authorize(who, set(&row)),
                Err(AuthError::Forbidden),
                "{row}"
            );
        }
    }
}
