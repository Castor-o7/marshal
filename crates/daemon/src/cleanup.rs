//! Periodic sweep that DELs abandoned sessions.
//!
//! Two session kinds, two liveness rules:
//!
//! - **WS shim sessions** (`client_id: Some`): live while that client id
//!   is in the live `Client` store. When the client drops, a `STALE_AFTER`
//!   grace covers reconnect blips, then the session is DEL'd. Tracking is
//!   in-memory (`disconnected_since`); daemon restart resets it, giving
//!   every reloaded session a fresh grace window. A session holding
//!   `/hook/wait` (a current `WakeWatcher`) isn't reaped while it waits, and
//!   its grace starts again when the wait ends (MAR-6).
//!
//! - **Pull/hook sessions** (`client_id: None`): an HTTP-MCP agent that
//!   registered via `/hook/session-register` or `/hook/session-start` has no
//!   WS client at all, so short-horizon elapsed time cannot distinguish a
//!   live, idle Codex TUI from a crashed one. The explicit
//!   `/hook/session-end` lifecycle hook owns clean removal, and the
//!   `PULL_STALE_AFTER` activity backstop reaps rows whose every hook signal
//!   has been silent for a day — without it, uncleanly-dead agents accrete
//!   durable sessions without bound (lv-6731).
//!   A row with no hook since it registered (no prompt, no tool) goes sooner,
//!   at the remote grace ([`Grace::unused_hook_row`], MAR-123): a hook whose
//!   agent never followed it. A pull session holding a wait, or a Codex
//!   bridge's wake path, is kept either way (MAR-6).

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use chrono::Utc;
use hyphae::{Gettable, Materialize};
use marshal_entities::{
    AutoSource, Message, MessageOffer, MessageRead, Room, RoomKind, RoomMember, Session,
    WakeWatcher,
};
use myko::{core::item::Eventable, server::MykoServerContext, utils::downcast_item};

/// How long a WS-shim session must be without a live client before DEL. Sized
/// to survive a WHOLE-FLEET reconnect after a daemon restart: on restart every
/// session replays from disk carrying a stale `client_id`, and the in-memory
/// `disconnected_since` map is empty, so all sessions enter the grace at once.
/// Too short and a slow-to-redial shim gets reaped — cascading its UNREAD
/// direct messages away (belongs_to(Session), review R5) — before it
/// reconnects to read them. 60s gives the fleet room to re-dial; a genuinely
/// dead session just lingers that long (and the roster's liveness fields show
/// it going stale).
pub const STALE_AFTER: Duration = Duration::from_secs(60);

/// The grace for a WS-shim session from another machine (MAR-109): one whose
/// attested `host.name` isn't this daemon's own. A laptop that sleeps drops its
/// socket and comes back minutes later; at 60 s it was reaped and re-registered
/// again and again. Measured on a1 (11-17 to 11-25, 168 reaps followed by a
/// return): the median gap from reap to return was 505 s and 96% came back
/// within this, so a sleeping Mac keeps its row. The cost: a remote session
/// that really died stays on the roster, stale, up to this long, and its unread
/// mail is kept until then. A local session still goes at [`STALE_AFTER`]: its
/// agent's process ends with it, so a longer wait only hides a crash.
/// `MARSHAL_REMOTE_GRACE_SECS` overrides it.
pub const REMOTE_STALE_AFTER: Duration = Duration::from_secs(20 * 60);

/// The environment variable that overrides [`REMOTE_STALE_AFTER`], in seconds.
pub const REMOTE_GRACE_ENV: &str = "MARSHAL_REMOTE_GRACE_SECS";

/// How long a WS-shim session without a live client is kept, by where it runs
/// (MAR-109).
#[derive(Clone, Debug)]
pub struct Grace {
    /// This daemon's host name, as the sessions on it declare theirs.
    pub local_host: String,
    /// The grace for a session from any other host.
    pub remote: Duration,
}

impl Grace {
    /// This machine's host name, and the remote grace from
    /// [`REMOTE_GRACE_ENV`] or [`REMOTE_STALE_AFTER`]. A value that isn't a
    /// whole number of seconds, or is under [`STALE_AFTER`], is ignored with a
    /// warning, since a remote grace shorter than the local one would only
    /// reap remote sessions faster.
    pub fn from_env() -> Self {
        let local_host = gethostname::gethostname().into_string().unwrap_or_default();
        let remote = remote_grace(std::env::var(REMOTE_GRACE_ENV).ok().as_deref());
        Self { local_host, remote }
    }

    /// The grace for `session`. It's keyed on the session's host name, which
    /// a paired machine's pairing attests (`attested_host`), never on the
    /// connection's peer address: through an SSH tunnel every remote client
    /// connects from 127.0.0.1. A session with no host, or one named as this
    /// machine (without case, and without a trailing `.local`), is local; so
    /// is the shim's `unknown`, since nothing says it's elsewhere.
    pub fn for_session(&self, session: &Session) -> Duration {
        let Some(host) = session.host.as_ref() else {
            return STALE_AFTER;
        };
        let name = bare_host(&host.name);
        if name.is_empty() || name == "unknown" || name == bare_host(&self.local_host) {
            STALE_AFTER
        } else {
            self.remote
        }
    }
}

impl Grace {
    /// How long a hook-only session that registered and has had no hook since
    /// is kept (MAR-123): the remote grace, 20 minutes unless
    /// [`REMOTE_GRACE_ENV`] says otherwise, for a local session too.
    ///
    /// Such a row has no connection whose loss could be timed: its only signal
    /// is its registration. That may be a hook whose agent never followed it
    /// (a phantom), or a session whose shim hasn't attached yet, or a Codex TUI
    /// opened and not yet given a prompt. [`STALE_AFTER`]'s 60 s would reap the
    /// last two while they're alive. The remote grace leaves room for them, and
    /// for a remote laptop's sleep as it does for a shim session. A live session
    /// reaped by it is repaired by its next hook, which registers it again, and
    /// keeps its direct mail, and its handle (frozen in `SessionNickname`)
    /// unless a successor with its identity has taken it meanwhile (MUS-3).
    pub fn unused_hook_row(&self) -> Duration {
        self.remote
    }
}

/// The remote grace [`REMOTE_GRACE_ENV`]'s value gives (MAR-109): whole
/// seconds of at least [`STALE_AFTER`], or [`REMOTE_STALE_AFTER`] when it's
/// unset or isn't that, with a warning.
fn remote_grace(value: Option<&str>) -> Duration {
    let Some(text) = value else {
        return REMOTE_STALE_AFTER;
    };
    match text.trim().parse::<u64>() {
        Ok(secs) if Duration::from_secs(secs) >= STALE_AFTER => Duration::from_secs(secs),
        _ => {
            log::warn!(
                "[cleanup] {REMOTE_GRACE_ENV}={text:?} isn't a number of seconds of at least {}; \
                 using {} s",
                STALE_AFTER.as_secs(),
                REMOTE_STALE_AFTER.as_secs()
            );
            REMOTE_STALE_AFTER
        }
    }
}

/// A host name to compare: lower case, without a trailing dot or `.local`.
/// A host name without case or a `.local` suffix, for comparing.
#[must_use]
pub fn bare_host(name: &str) -> String {
    let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
    name.strip_suffix(".local").unwrap_or(&name).to_owned()
}

/// The furthest ahead a `WakeWatcher`'s `until` may lie and still keep a
/// disconnected session (MAR-6). The hook listener writes `until` at most
/// `hooks::WAKE_WATCHER_TTL_MS` ahead. Any connected client can write a
/// watcher, so a record further out than that isn't the listener's, and it
/// mustn't keep a dead session forever.
const HELD_WAIT_HORIZON_MS: i64 = crate::hooks::WAKE_WATCHER_TTL_MS;

/// Activity backstop for pull/hook sessions (`client_id: None`). They have no
/// WS client whose loss marks them dead, and `SessionEnd` only fires on a
/// clean exit — a crashed or discarded Codex/hook agent leaves its row
/// forever, which is how production accumulated ~2M durable sessions
/// (lv-6731). A pull session with no hook signal for this long is reaped.
///
/// Safe by construction: every prompt-submit hook idempotently re-registers
/// the session (see `hooks::register_hook_session`), so a live TUI idle past
/// the backstop gets its row repaired on its next prompt. The cost of a
/// false-positive reap is small — the row comes back on the next hook, and
/// its direct messages and read marks survive the DEL — while the cost of no backstop is
/// unbounded store growth. Sized generously above any plausible think-time
/// gap of a live session.
pub const PULL_STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a session whose shim dropped is kept past its grace after its
/// last hook (MAR-139, the rest of muster's MUS-54): while the agent hooks
/// (every tool call fires PostToolUse), it's working, whatever its shim's
/// connection did. Muster's `KEPT_STALE_AFTER`.
pub const KEPT_STALE_AFTER: Duration = Duration::from_secs(10 * 60);

/// The dropped sessions the sweeper has said it's keeping, so it says so once
/// per drop, not every tick.
static KEPT_LOGGED: LazyLock<Mutex<HashSet<Arc<str>>>> = LazyLock::new(Default::default);

/// How long ago `session` last hooked, if it has since its client dropped at
/// `dropped_at_ms` and within [`KEPT_STALE_AFTER`] of `now_ms` (MAR-139).
fn hooking_since_the_drop(session: &Session, dropped_at_ms: i64, now_ms: i64) -> Option<i64> {
    let last = session.last_activity_at.max(session.last_tool_at)?;
    let ago = now_ms.saturating_sub(last);
    (last > dropped_at_ms && ago < KEPT_STALE_AFTER.as_millis() as i64).then_some(ago)
}

/// Messages older than this are pruned by `sweep_messages`, regardless of
/// recipient. A direct message outlives a DEL'd recipient (it comes back
/// under the same id), so this is the only thing that removes it. A broadcast
/// goes with its room, but broadcasts to the never-DEL'd
/// `everyone`/`op:`/`project:` rooms would otherwise accumulate forever
/// (review R6/D). DELing a Message cascades its `MessageRead` rows.
pub const MESSAGE_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Run the message-retention sweep every N session-sweeper ticks. The scan is
/// O(all messages); at one tick per `TICK_INTERVAL`, every 100 ticks (~5 min)
/// bounds growth without paying the scan each tick.
const MESSAGE_SWEEP_EVERY: u64 = 100;

/// How often the sweeper wakes up to check for stale sessions. Anything
/// roughly under `STALE_AFTER` is fine; the trade-off is reaction latency
/// (lower) vs. wake-ups per minute (higher).
pub const TICK_INTERVAL: Duration = Duration::from_secs(3);

/// How often [`run_sweeper_when_ready`] checks, before it starts, whether the
/// store has loaded.
const READY_POLL: Duration = Duration::from_millis(100);

/// Start the sweeper once `ready` says the store has loaded, on a task of its
/// own, and return. This is the only way to start it (MAR-19): the sweeper
/// drops memberships whose session isn't on the roster, so a sweep while myko
/// is still replaying Postgres would find a membership before its session
/// and drop it, on every restart. The daemon passes `MykoServer::is_ready`.
pub async fn run_sweeper_when_ready(ctx: MykoServerContext, ready: impl Fn() -> bool) {
    while !ready() {
        tokio::time::sleep(READY_POLL).await;
    }
    log::info!("marshal-daemon: the store is loaded; starting the cleanup sweeper");
    tokio::spawn(run_sweeper(ctx));
}

/// Run the sweeper forever. Started only by [`run_sweeper_when_ready`].
async fn run_sweeper(ctx: MykoServerContext) {
    let grace = Grace::from_env();
    log::info!(
        "marshal-daemon: a session's reconnect grace is {} s here ({}), {} s from another host",
        STALE_AFTER.as_secs(),
        grace.local_host,
        grace.remote.as_secs()
    );
    let mut disconnected_since: HashMap<Arc<str>, Instant> = HashMap::new();
    let mut interval = tokio::time::interval(TICK_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tick: u64 = 0;

    loop {
        interval.tick().await;
        sweep_once(&ctx, &mut disconnected_since, &grace);
        crate::succession::recheck_pending(
            &crate::succession::internal_ctx(&ctx),
            Utc::now().timestamp_millis(),
        );
        // After succession, which moves a dead predecessor's adhoc
        // memberships to its successor, and before the rooms, so a room its
        // last live member just left goes this tick (MAR-19).
        sweep_memberships(&ctx);
        sweep_rooms(&ctx);
        sweep_wake_watchers(&ctx);
        // MAR-160: what the binding refused this hour, for the roster.
        sweep_refusals(&ctx, Utc::now().timestamp_millis());
        // MAR-112: which session each open connection to myko's port carries.
        crate::conn_log::sweep(&ctx);
        // Prune old messages on the first tick (boot cleanup) and every
        // MESSAGE_SWEEP_EVERY ticks thereafter — not every tick (the scan is
        // O(all messages)).
        if tick.is_multiple_of(MESSAGE_SWEEP_EVERY) {
            sweep_messages(&ctx);
        }
        tick = tick.wrapping_add(1);
    }
}

/// A session that has left the roster leaves its rooms too (MAR-19, from
/// MUS-58). `del_by_id` doesn't cascade, so without this a reaped or ended
/// session stayed a member of every room it was in, `everyone` included, and
/// broadcasts counted it. A session that comes back is put back in its
/// auto-rooms by the `auto_rooms` saga on its next Session SET; an adhoc room
/// it had joined it must join again.
///
/// One exception: a reaped or ended session keeps its adhoc memberships for
/// `REMEMBER_REMOVED_MS` (24 h) after this daemon saw it go, unless a later
/// session has taken it over ([`crate::succession::keeps_rooms`]). Back under
/// the same id within that, it's in its rooms again and reads the mail sent
/// while it was gone (MAR-132); a successor gets them moved (MAR-19). Past the
/// window, or once taken over, they go. The window is in memory, so after a
/// daemon restart a session reaped before it is no longer known to have gone,
/// and its memberships go on the first sweep.
pub fn sweep_memberships(ctx: &MykoServerContext) {
    let (Some(members), Some(sessions)) = (
        ctx.registry.get(RoomMember::ENTITY_NAME_STATIC),
        ctx.registry.get(Session::ENTITY_NAME_STATIC),
    ) else {
        return;
    };
    let live: HashMap<Arc<str>, Session> = sessions
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(id, item)| downcast_item::<Session>(&item).map(|s| (id, s)))
        .collect();
    let rooms: HashMap<Arc<str>, Room> = ctx
        .registry
        .get(Room::ENTITY_NAME_STATIC)
        .map(|rooms| {
            rooms
                .entries()
                .materialize()
                .get()
                .into_iter()
                .filter_map(|(id, item)| downcast_item::<Room>(&item).map(|r| (id, r)))
                .collect()
        })
        .unwrap_or_default();
    let adhoc: HashSet<Arc<str>> = rooms
        .iter()
        .filter(|(_, r)| matches!(r.kind, RoomKind::Adhoc))
        .map(|(id, _)| id.clone())
        .collect();
    let mut awaiting: Option<HashSet<Arc<str>>> = None;
    for (id, item) in members.entries().materialize().get() {
        let Some(member) = downcast_item::<RoomMember>(&item) else {
            continue;
        };
        if let Some(session) = live.get(&member.session_id.0) {
            // A live session in an anchor room it no longer belongs in: an old `project:` room
            // from before it moved, or an `op:` room from before its operator changed (MAR-153).
            // The saga leaves them as a session's row changes; this covers rows it hasn't seen
            // change since, such as every worktree's room a long-lived session had joined.
            if let Some(room) = rooms.get(&member.room_id.0)
                && crate::auto_rooms::is_stale_anchor(session, room)
            {
                match ctx.del_by_id(RoomMember::ENTITY_NAME_STATIC, &id) {
                    Ok(()) => log::info!(
                        "[cleanup] {} left {}: no longer its {}",
                        member.session_id.0,
                        member.room_id.0,
                        if member.room_id.0.starts_with("op:") {
                            "operator"
                        } else {
                            "project"
                        }
                    ),
                    Err(e) => log::warn!("[cleanup] removing room member {id} failed: {e}"),
                }
            }
            continue;
        }
        if adhoc.contains(&member.room_id.0)
            && awaiting
                .get_or_insert_with(|| {
                    crate::succession::keeps_rooms(
                        &crate::succession::internal_ctx(ctx),
                        Utc::now().timestamp_millis(),
                    )
                })
                .contains(&member.session_id.0)
        {
            continue;
        }
        match ctx.del_by_id(RoomMember::ENTITY_NAME_STATIC, &id) {
            Ok(()) => log::info!(
                "[cleanup] {} left {}: no longer on the roster",
                member.session_id.0,
                member.room_id.0
            ),
            Err(e) => log::warn!("[cleanup] removing room member {id} failed: {e}"),
        }
    }
}

/// Remove wake watchers whose session has gone. They've already stopped counting,
/// or soon will, so this only keeps the store from growing.
fn sweep_wake_watchers(ctx: &MykoServerContext) {
    let (Some(watchers), Some(sessions)) = (
        ctx.registry.get(WakeWatcher::ENTITY_NAME_STATIC),
        ctx.registry.get(Session::ENTITY_NAME_STATIC),
    ) else {
        return;
    };
    let live: HashSet<Arc<str>> = sessions
        .entries()
        .materialize()
        .get()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    for (id, item) in watchers.entries().materialize().get() {
        // A bridge's record names its session; a held wait's is keyed by it (MAR-4).
        let session = downcast_item::<WakeWatcher>(&item)
            .map_or_else(|| id.clone(), |w| Arc::from(w.session()));
        if !live.contains(&session)
            && let Err(e) = ctx.del_by_id(WakeWatcher::ENTITY_NAME_STATIC, &id)
        {
            log::warn!("[cleanup] removing wake watcher {id} failed: {e}");
        }
    }
}

/// Write the binding's refusal tally as `Refusal` rows (MAR-160): the ones
/// due, and remove those quiet for an hour, including rows a restart left
/// with no tally behind them. Plain mode refuses nothing, so writes nothing.
pub fn sweep_refusals(ctx: &MykoServerContext, now_ms: i64) {
    use marshal_entities::Refusal;
    use myko::prelude::EventPublishing as _;
    let (due, gone) = crate::auth::session_binding::refusals_due(now_ms);
    if !due.is_empty() {
        let internal = crate::succession::internal_ctx(ctx);
        for row in &due {
            if let Err(e) = internal.emit_set(row) {
                log::warn!("[cleanup] writing refusal row {} failed: {e:?}", row.id.0);
            }
        }
    }
    let mut stale: HashSet<Arc<str>> = gone.into_iter().map(Arc::from).collect();
    if let Some(rows) = ctx.registry.get(Refusal::ENTITY_NAME_STATIC) {
        for (id, item) in rows.entries().materialize().get() {
            if downcast_item::<Refusal>(&item)
                .is_some_and(|r| now_ms - r.last_at > crate::auth::session_binding::REFUSAL_HOUR_MS)
            {
                stale.insert(id);
            }
        }
    }
    for id in stale {
        if let Err(e) = ctx.del_by_id(Refusal::ENTITY_NAME_STATIC, &id) {
            log::debug!("[cleanup] removing refusal row {id}: {e}");
        }
    }
}

/// Prune messages older than `MESSAGE_TTL`. Direct messages don't cascade
/// with their recipient and the auto-rooms are never DEL'd, so this is what
/// keeps the store from growing without limit. `del_by_id` skips
/// relationship cascades, so the pruned messages' `MessageRead` rows are
/// swept separately (`sweep_orphan_reads`).
fn sweep_messages(ctx: &MykoServerContext) {
    prune_old_messages(ctx);
    sweep_orphan_reads(ctx);
    sweep_offers(ctx);
}

fn prune_old_messages(ctx: &MykoServerContext) {
    let Some(store) = ctx.registry.get(Message::ENTITY_NAME_STATIC) else {
        return;
    };
    let cutoff = Utc::now().timestamp_millis() - MESSAGE_TTL.as_millis() as i64;
    let mut to_delete: Vec<Arc<str>> = Vec::new();
    for (id, item) in store.entries().materialize().get() {
        if let Some(m) = downcast_item::<Message>(&item)
            && m.sent_at < cutoff
        {
            to_delete.push(id);
        }
    }
    if to_delete.is_empty() {
        return;
    }
    log::info!(
        "[cleanup] pruning {} message(s) older than {} days",
        to_delete.len(),
        MESSAGE_TTL.as_secs() / 86_400,
    );
    for id in to_delete {
        if let Err(e) = ctx.del_by_id(Message::ENTITY_NAME_STATIC, &id) {
            log::warn!("[cleanup] prune message {} failed: {}", id, e);
        }
    }
}

/// DEL every `MessageRead` whose message no longer exists: the ones a prune
/// left behind, and any orphaned another way. Read-state no longer cascades
/// on a session DEL, so this is what bounds it.
fn sweep_orphan_reads(ctx: &MykoServerContext) {
    let Some(read_store) = ctx.registry.get(MessageRead::ENTITY_NAME_STATIC) else {
        return;
    };
    // Reads first, then messages: a read is written after its message, so
    // every read in this snapshot has its message in the next one, and a
    // send landing mid-sweep never loses its read.
    let reads = read_store.entries().materialize().get();
    let messages: HashSet<Arc<str>> = ctx
        .registry
        .get(Message::ENTITY_NAME_STATIC)
        .map(|store| {
            store
                .entries()
                .materialize()
                .get()
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        })
        .unwrap_or_default();
    let mut to_delete: Vec<Arc<str>> = Vec::new();
    for (id, item) in reads {
        if let Some(read) = downcast_item::<MessageRead>(&item)
            && !messages.contains(&read.message_id.0)
        {
            to_delete.push(id);
        }
    }
    if to_delete.is_empty() {
        return;
    }
    log::info!(
        "[cleanup] dropping {} read mark(s) whose message is gone",
        to_delete.len()
    );
    for id in to_delete {
        if let Err(e) = ctx.del_by_id(MessageRead::ENTITY_NAME_STATIC, &id) {
            log::warn!("[cleanup] drop read mark {} failed: {}", id, e);
        }
    }
}

/// DEL every `MessageOffer` that no longer does anything (MAR-82): its message
/// is gone, or it's older than the offer timeout, after which it no longer
/// holds the mail back. That bounds the offers a prune, a succession (which
/// moves the mail and leaves the old session's offer) or a session that never
/// came back leave behind.
fn sweep_offers(ctx: &MykoServerContext) {
    let Some(offer_store) = ctx.registry.get(MessageOffer::ENTITY_NAME_STATIC) else {
        return;
    };
    // Offers first, then messages, as for reads.
    let offers = offer_store.entries().materialize().get();
    let messages: HashSet<Arc<str>> = ctx
        .registry
        .get(Message::ENTITY_NAME_STATIC)
        .map(|store| {
            store
                .entries()
                .materialize()
                .get()
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        })
        .unwrap_or_default();
    let expired_before =
        chrono::Utc::now().timestamp_millis() - marshal_entities::offer_timeout_ms();
    let mut to_delete: Vec<Arc<str>> = Vec::new();
    for (id, item) in offers {
        if let Some(offer) = downcast_item::<MessageOffer>(&item)
            && (!messages.contains(&offer.message_id.0) || offer.offered_at <= expired_before)
        {
            to_delete.push(id);
        }
    }
    if to_delete.is_empty() {
        return;
    }
    log::info!(
        "[cleanup] dropping {} offer(s) whose message is gone or that have lapsed",
        to_delete.len()
    );
    for id in to_delete {
        if let Err(e) = ctx.del_by_id(MessageOffer::ENTITY_NAME_STATIC, &id) {
            log::warn!("[cleanup] drop offer {} failed: {}", id, e);
        }
    }
}

/// GC pass: DEL auto-rooms that no longer earn their place — any `host:`
/// room (that anchor is retired; see `auto_rooms.rs`) and any auto-room that
/// has dropped to zero members (its anchoring sessions were all reaped, e.g.
/// the ~35 stale empties that accreted because room GC never existed).
/// `everyone` is permanent; adhoc rooms are user-owned and left alone.
/// DELing a Room cascades its RoomMember rows via `belongs_to(Room)`, so
/// live memberships never orphan.
fn sweep_rooms(ctx: &MykoServerContext) {
    let Some(room_store) = ctx.registry.get(Room::ENTITY_NAME_STATIC) else {
        return;
    };
    let Some(member_store) = ctx.registry.get(RoomMember::ENTITY_NAME_STATIC) else {
        return;
    };

    // Live member count per room id.
    let mut member_counts: HashMap<Arc<str>, usize> = HashMap::new();
    for (_id, item) in member_store.entries().materialize().get() {
        if let Some(m) = downcast_item::<RoomMember>(&item) {
            *member_counts.entry(m.room_id.0.clone()).or_default() += 1;
        }
    }

    let mut to_delete: Vec<Arc<str>> = Vec::new();
    for (id, item) in room_store.entries().materialize().get() {
        let Some(room) = downcast_item::<Room>(&item) else {
            continue;
        };
        // Only auto-rooms are GC'd; adhoc rooms are user-owned.
        let RoomKind::Auto { source } = &room.kind else {
            continue;
        };
        // The global room is permanent.
        if matches!(source, AutoSource::Everyone) {
            continue;
        }
        let is_host = matches!(source, AutoSource::Host { .. });
        let empty = member_counts.get(&room.id.0).copied().unwrap_or(0) == 0;
        if is_host || empty {
            to_delete.push(id);
        }
    }

    for id in to_delete {
        log::info!("[cleanup] DELing stale auto-room {}", id);
        if let Err(e) = ctx.del_by_id(Room::ENTITY_NAME_STATIC, &id) {
            log::warn!("[cleanup] del room {} failed: {}", id, e);
        }
    }
}

/// The sessions a successor has taken over (MAR-9): a Succession is keyed by
/// its predecessor's id. One of these is never kept past its grace (MAR-139),
/// so a dead row can't be both kept and succeeded.
fn succeeded(ctx: &MykoServerContext) -> HashSet<Arc<str>> {
    crate::succession::internal_ctx(ctx)
        .exec_query(marshal_entities::GetAllSuccessions {})
        .unwrap_or_default()
        .iter()
        .map(|s| s.id.0.clone())
        .collect()
}

fn sweep_once(
    ctx: &MykoServerContext,
    disconnected_since: &mut HashMap<Arc<str>, Instant>,
    grace: &Grace,
) {
    let Some(session_store) = ctx.registry.get(Session::ENTITY_NAME_STATIC) else {
        return;
    };
    let Some(client_store) = ctx.registry.get("Client") else {
        // No Client store yet (server still warming up). Treat all sessions
        // as "live" this tick — wait until we have the snapshot before
        // making delete decisions.
        return;
    };

    let live_client_ids: HashSet<Arc<str>> = client_store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .map(|(id, _)| id)
        .collect();

    let now = Instant::now();
    let now_ms = Utc::now().timestamp_millis();
    // MUS-3: what succession needs to tell a dead predecessor from a live one.
    let rows: Vec<(Arc<str>, Option<Arc<str>>)> = session_store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(id, item)| {
            downcast_item::<Session>(&item).map(|s| (id, s.client_id.as_ref().map(|c| c.0.clone())))
        })
        .collect();
    crate::succession::observe(&rows, &live_client_ids, now_ms);
    crate::succession::observe_bridges(&bridged_sessions(ctx, now_ms), now_ms);
    let held = held_waits(ctx, now_ms);
    // Each with the row as this sweep judged it (MAR-140).
    let mut to_delete: Vec<(Arc<str>, Session)> = Vec::new();
    let mut still_disconnected: HashSet<Arc<str>> = HashSet::new();

    for (id, item) in session_store.entries().materialize().get() {
        let Some(session) = downcast_item::<Session>(&item) else {
            continue;
        };

        match session.client_id.as_ref() {
            // Pull/hook session: no WS client by design, so short-horizon
            // elapsed time cannot tell a crashed client from a live idle TUI —
            // `SessionEnd` owns the prompt lifecycle and retaining the row
            // preserves nickname routing and unread direct messages while the
            // Codex process remains open. But an uncleanly-dead agent never
            // sends SessionEnd, so `PULL_STALE_AFTER` backstops it: reap when
            // every hook signal has been silent that long. A live TUI that
            // trips it is repaired on its next prompt (idempotent hook
            // re-registration).
            //
            // MAR-123: a row that registered and has had no hook since (no
            // prompt, no tool) goes much sooner, at the remote grace, on any
            // host. That's a hook whose agent never followed it: rugged-gull's
            // four phantoms from a1 (12-17) sat on the roster ~30 min, and
            // would have for a day. A row holding a wait, or with a Codex
            // bridge's wake path, is alive whatever its hooks say (MAR-6).
            None if held.contains(&id) => {}
            None => {
                let used = session.last_tool_at.is_some()
                    || session
                        .last_activity_at
                        .is_some_and(|at| at > session.connected_at);
                let limit = if used {
                    PULL_STALE_AFTER
                } else {
                    grace.unused_hook_row()
                };
                let last_signal_ms = [
                    session.last_activity_at,
                    session.last_tool_at,
                    Some(session.connected_at),
                ]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(0);
                if now_ms.saturating_sub(last_signal_ms) >= limit.as_millis() as i64 {
                    to_delete.push((id, session));
                }
            }
            // WS shim session bound to a live client: healthy.
            Some(cid) if live_client_ids.contains(&cid.0) => {
                disconnected_since.remove(&id);
            }
            // WS shim session whose client has gone, but which is holding
            // `/hook/wait`: the harness is alive and waiting for mail, so
            // keep it (MAR-6). Its grace starts again when the wait ends.
            Some(_) if held.contains(&id) => {
                disconnected_since.remove(&id);
            }
            // WS shim session whose client has gone: reconnect grace, longer
            // for a session from another host (MAR-109).
            //
            // MAR-139: past the grace, one that has hooked since the drop is
            // working (its agent's tools fire PostToolUse), so it's kept until
            // it has been silent for `KEPT_STALE_AFTER`, unless a successor
            // has taken it over.
            Some(_) => {
                still_disconnected.insert(id.clone());
                let first_seen = *disconnected_since.entry(id.clone()).or_insert(now);
                let gone_for = now.duration_since(first_seen);
                if gone_for >= grace.for_session(&session) {
                    let dropped_at_ms = now_ms - gone_for.as_millis() as i64;
                    let hooked = hooking_since_the_drop(&session, dropped_at_ms, now_ms)
                        .filter(|_| !succeeded(ctx).contains(&id));
                    match hooked {
                        Some(ago_ms) => {
                            let first = KEPT_LOGGED
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .insert(id.clone());
                            if first {
                                log::info!(
                                    "[cleanup] keeping session {id}: its shim dropped {}s ago, \
                                     but it hooked {}s ago",
                                    gone_for.as_secs(),
                                    ago_ms / 1000
                                );
                            }
                        }
                        None => to_delete.push((id, session)),
                    }
                }
            }
        }
    }

    // Drop tracking for sessions that no longer exist in the store (e.g.
    // someone DEL'd them out from under us).
    disconnected_since.retain(|id, _| still_disconnected.contains(id));
    KEPT_LOGGED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|id| still_disconnected.contains(id) && !to_delete.iter().any(|(d, _)| d == id));

    reap_chosen(ctx, to_delete, disconnected_since, now_ms);
    sweep_revoked(ctx, now_ms);
}

/// Reap the sessions a sweep chose, each only if its row is still the one the
/// sweep judged (MAR-140): a hook, a setter or a re-registration that landed
/// between the choice and the delete means it's alive, so it stays, and the
/// next sweep judges it afresh. The check and the delete are one step under
/// the Session write lock, so nothing can land between them.
fn reap_chosen(
    ctx: &MykoServerContext,
    chosen: Vec<(Arc<str>, Session)>,
    disconnected_since: &mut HashMap<Arc<str>, Instant>,
    now_ms: i64,
) {
    for (id, judged) in chosen {
        match crate::sessions::delete_if(ctx, &id, |row| *row == judged) {
            Ok(true) => log::info!("[cleanup] DELed abandoned session {}", id),
            Ok(false) => {
                log::info!(
                    "[cleanup] not reaping session {id}: it changed (or went) since this sweep chose it"
                );
                continue;
            }
            Err(e) => {
                log::warn!("[cleanup] del session {} failed: {}", id, e);
                continue;
            }
        }
        disconnected_since.remove(&id);
        after_drop(ctx, &id, now_ms);
    }
}

/// What goes with a session the sweeper deleted: its binding and its offers,
/// and (through succession and the membership sweep) its rooms. Its stored
/// mail stays.
fn after_drop(ctx: &MykoServerContext, id: &str, now_ms: i64) {
    // Seen go now, not on the next tick's observation, so this tick's
    // membership sweep already knows it may be taken over (MAR-19).
    crate::succession::record_removed(id, now_ms);
    crate::auth::session_binding::release(id);
    // Its offers go with it, as at SessionEnd (MAR-82): the mail was never
    // marked read, so it's unread for the session if it comes back, or,
    // by MAR-42, for its successor.
    drop_offers_of(ctx, id);
}

/// Drop at once the sessions of a machine that has been unpaired (MAR-138).
/// Its token is refused within a second, so its rows would otherwise sit on
/// the roster, looking live, until the reconnect grace ran out. Keyed on who
/// holds each session, not on the host a session declares: a local session
/// calling itself by the revoked machine's name stays. After a daemon
/// restart the holders are unknown until each session's next hook (MAR-83),
/// so a revoke then waits for the grace as before. Stored mail stays: paired
/// again, the machine is offered it on its first hook.
fn sweep_revoked(ctx: &MykoServerContext, now_ms: i64) {
    let Some(store) = crate::pairing::store() else {
        return;
    };
    // Unreadable, nobody is taken to be unpaired.
    let Ok(paired) = store.names() else {
        return;
    };
    for (id, machine) in crate::auth::session_binding::held_by_unpaired(&paired) {
        // Checked again under the Session write lock (MAR-140): paired again
        // since the read above, the machine keeps its sessions.
        let still_revoked = |_: &Session| store.names().is_ok_and(|now| !now.contains(&machine));
        match crate::sessions::delete_if(ctx, &id, still_revoked) {
            Ok(true) => {
                log::info!(
                    "[cleanup] dropped session {id}: its machine {machine}'s pairing was revoked"
                );
                after_drop(ctx, &id, now_ms);
            }
            // Gone already: forget who held it. Paired again: it stays bound.
            Ok(false) => {
                if !store.names().is_ok_and(|now| now.contains(&machine)) {
                    crate::auth::session_binding::release(&id);
                }
            }
            Err(e) => log::warn!("[cleanup] drop session {id} of revoked {machine} failed: {e}"),
        }
    }
}

/// DEL every `MessageOffer` made to `session` (MAR-82).
fn drop_offers_of(ctx: &MykoServerContext, session: &str) {
    let Some(store) = ctx.registry.get(MessageOffer::ENTITY_NAME_STATIC) else {
        return;
    };
    let ids: Vec<Arc<str>> = store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(id, item)| {
            downcast_item::<MessageOffer>(&item)
                .filter(|o| o.session_id.0.as_ref() == session)
                .map(|_| id)
        })
        .collect();
    for id in ids {
        if let Err(e) = ctx.del_by_id(MessageOffer::ENTITY_NAME_STATIC, &id) {
            log::warn!(
                "[cleanup] drop offer {} of reaped {} failed: {}",
                id,
                session,
                e
            );
        }
    }
}

/// Sessions a Codex bridge's current wake record names (MAR-54): a record
/// with its own `session_id` (a held `/hook/wait`'s has none) and an `until`
/// still ahead.
fn bridged_sessions(ctx: &MykoServerContext, now_ms: i64) -> HashSet<Arc<str>> {
    let Some(store) = ctx.registry.get(WakeWatcher::ENTITY_NAME_STATIC) else {
        return HashSet::new();
    };
    store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, item)| {
            let w = downcast_item::<WakeWatcher>(&item)?;
            let session = w.session_id.as_ref()?;
            (w.until > now_ms).then(|| session.0.clone())
        })
        .collect()
}

/// Sessions with a held wait that counts now: a `WakeWatcher` whose `until`
/// is in the future but within `HELD_WAIT_HORIZON_MS`.
/// A Codex bridge's wake path counts as well: its record names the session in
/// `session_id`, and the listener writes it with the same `until`.
fn held_waits(ctx: &MykoServerContext, now_ms: i64) -> HashSet<Arc<str>> {
    let Some(store) = ctx.registry.get(WakeWatcher::ENTITY_NAME_STATIC) else {
        return HashSet::new();
    };
    store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, item)| {
            let w = downcast_item::<WakeWatcher>(&item)?;
            let ahead = w.until.saturating_sub(now_ms);
            (ahead > 0 && ahead <= HELD_WAIT_HORIZON_MS).then(|| Arc::from(w.session()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use marshal_entities::{
        Message, MessageId, MessageRead, MessageReadId, RoomId, RoomMemberId, SessionId,
    };
    use myko::{
        server::Persister,
        wire::{MEvent, MEventType},
    };
    use myko_server::{BlackholePersister, MykoServer};
    use std::collections::HashSet;
    use uuid::Uuid;

    fn setup() -> MykoServerContext {
        marshal_entities::link();
        crate::link();
        let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
        let server = MykoServer::builder()
            .with_default_persister(blackhole)
            .build();
        let ctx = server.ctx();
        Box::leak(Box::new(server));
        ctx
    }

    fn set_hook_session(ctx: &MykoServerContext, id: &str, last_activity_at: i64) {
        let session = Session {
            id: SessionId(Arc::from(id)),
            client_id: None,
            agent_id: None,
            pid: 0,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: None,
            activity_at: None,
            kind: None,
            connected_at: 0,
            last_activity_at: Some(last_activity_at),
            last_tool: None,
            last_tool_at: None,
            operator: None,
            host: None,
            project: None,
            channels_enabled: None,
            acks_pushes: None,
            current_task_at: None,
            agent_pid: None,
            shim_version: None,
            shim_commit: None,
            waiter_unreachable_since: None,
            last_heard_at: None,
            harness: None,
            identity: None,
            usage_limited_at: None,
            usage_limited_until: None,
        };
        let event = MEvent::from_item(&session, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![event])
            .expect("apply hook Session SET");
    }

    fn session_ids(ctx: &MykoServerContext) -> HashSet<String> {
        ctx.registry
            .get(Session::ENTITY_NAME_STATIC)
            .map(|store| {
                store
                    .entries()
                    .materialize()
                    .get()
                    .into_iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn sweep_preserves_idle_hook_sessions_within_the_backstop() {
        let ctx = setup();
        set_hook_session(&ctx, "idle-codex", Utc::now().timestamp_millis());

        sweep_once(&ctx, &mut HashMap::new(), &grace());

        assert!(
            session_ids(&ctx).contains("idle-codex"),
            "short-horizon elapsed time cannot distinguish a live idle Codex TUI from a crash"
        );
    }

    /// Seed a Client row so the sweeper's warm-up gate (no Client store yet ⇒
    /// no delete decisions) sees a live snapshot, as in production.
    fn set_client(ctx: &MykoServerContext, id: &str) {
        let client = myko::entities::client::Client {
            id: myko::entities::client::ClientId(Arc::from(id)),
            server_id: myko::entities::server::ServerId(Arc::from("srv")),
            address: None,
            windback: None,
        };
        let ev = MEvent::from_item(&client, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev]).expect("apply Client SET");
    }

    fn set_ws_session(ctx: &MykoServerContext, id: &str, client: &str) {
        set_ws_session_on(ctx, id, client, None);
    }

    /// The grace the tests run with: this daemon is `Murph`, and the remote
    /// grace is the default.
    fn grace() -> Grace {
        Grace {
            local_host: "Murph".into(),
            remote: REMOTE_STALE_AFTER,
        }
    }

    fn host(name: &str) -> Option<marshal_entities::HostInfo> {
        Some(marshal_entities::HostInfo {
            name: name.into(),
            os: "macos".into(),
            arch: "aarch64".into(),
        })
    }

    /// A WS session on `host`.
    fn set_ws_session_on(
        ctx: &MykoServerContext,
        id: &str,
        client: &str,
        host: Option<marshal_entities::HostInfo>,
    ) {
        let session = Session {
            id: SessionId(Arc::from(id)),
            client_id: Some(myko::entities::client::ClientId(Arc::from(client))),
            agent_id: None,
            pid: 0,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: None,
            activity_at: None,
            kind: None,
            connected_at: 0,
            last_activity_at: None,
            last_tool: None,
            last_tool_at: None,
            operator: None,
            host,
            project: None,
            channels_enabled: None,
            acks_pushes: None,
            current_task_at: None,
            agent_pid: None,
            shim_version: None,
            shim_commit: None,
            waiter_unreachable_since: None,
            last_heard_at: None,
            harness: None,
            identity: None,
            usage_limited_at: None,
            usage_limited_until: None,
        };
        let event = MEvent::from_item(&session, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![event])
            .expect("apply WS Session SET");
    }

    /// A row as `/hook/session-start` leaves it when nothing follows (MAR-123):
    /// registered at `at`, active then, and no hook since.
    fn set_registered_only(ctx: &MykoServerContext, id: &str, at: i64, host: Option<&str>) {
        let session = Session {
            id: SessionId(Arc::from(id)),
            client_id: None,
            agent_id: None,
            pid: 0,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            current_task_at: None,
            session_name: None,
            activity: None,
            activity_at: None,
            kind: None,
            connected_at: at,
            last_activity_at: Some(at),
            last_tool: None,
            last_tool_at: None,
            operator: None,
            host: host.map(|name| marshal_entities::HostInfo {
                name: name.into(),
                os: "linux".into(),
                arch: "x86_64".into(),
            }),
            project: None,
            channels_enabled: None,
            acks_pushes: None,
            agent_pid: None,
            shim_version: None,
            shim_commit: None,
            waiter_unreachable_since: None,
            last_heard_at: None,
            harness: None,
            identity: None,
            usage_limited_at: None,
            usage_limited_until: None,
        };
        let event = MEvent::from_item(&session, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![event])
            .expect("apply hook Session SET");
    }

    #[test]
    fn a_hook_row_never_used_after_registering_goes_at_the_remote_grace() {
        let ctx = setup();
        set_client(&ctx, "ws-client");
        let now = Utc::now().timestamp_millis();
        let past = now - REMOTE_STALE_AFTER.as_millis() as i64 - 1_000;
        let within = now - REMOTE_STALE_AFTER.as_millis() as i64 + 60_000;
        set_registered_only(&ctx, "phantom-local", past, Some("Murph"));
        set_registered_only(&ctx, "phantom-a1", past, Some("a1"));
        set_registered_only(&ctx, "phantom-no-host", past, None);
        set_registered_only(&ctx, "just-opened", within, Some("Murph"));
        // Registered as long ago, but a prompt or a tool followed: a session
        // in use, idle at its prompt, which keeps the day-long backstop.
        set_hook_session(&ctx, "used-then-idle", past + 5_000);

        sweep_once(&ctx, &mut HashMap::new(), &grace());

        let ids = session_ids(&ctx);
        for gone in ["phantom-local", "phantom-a1", "phantom-no-host"] {
            assert!(
                !ids.contains(gone),
                "{gone} is past the remote grace with no hook since registering"
            );
        }
        assert!(
            ids.contains("just-opened"),
            "within the grace, a fresh registration stays"
        );
        assert!(
            ids.contains("used-then-idle"),
            "a row used after registering waits for PULL_STALE_AFTER"
        );
    }

    #[test]
    fn a_never_used_hook_row_with_a_wait_or_a_bridge_is_kept() {
        let ctx = setup();
        set_client(&ctx, "ws-client");
        let now = Utc::now().timestamp_millis();
        let past = now - REMOTE_STALE_AFTER.as_millis() as i64 - 1_000;
        set_registered_only(&ctx, "waiting", past, Some("a1"));
        set_registered_only(&ctx, "bridged", past, Some("Murph"));
        set_registered_only(&ctx, "wait-ended", past, Some("Murph"));
        // MAR-6: a held `/hook/wait`; a Codex bridge's wake path; and a wait
        // that ended, which keeps nothing.
        set_held_wait(&ctx, "waiting", now + 30_000);
        let bridge = WakeWatcher {
            id: marshal_entities::WakeWatcherId(Arc::from(WakeWatcher::bridge_id("bridged", "b1"))),
            until: now + 30_000,
            session_id: Some(SessionId(Arc::from("bridged"))),
        };
        ctx.apply_event_batch(vec![MEvent::from_item(
            &bridge,
            MEventType::SET,
            &Uuid::new_v4().to_string(),
        )])
        .expect("apply bridge WakeWatcher SET");
        set_held_wait(&ctx, "wait-ended", now - 1_000);

        sweep_once(&ctx, &mut HashMap::new(), &grace());

        let ids = session_ids(&ctx);
        assert!(
            ids.contains("waiting"),
            "a hook-only session holding its wait is alive (MAR-6)"
        );
        assert!(
            ids.contains("bridged"),
            "a bridge's wake path keeps its session"
        );
        assert!(
            !ids.contains("wait-ended"),
            "a wait that ended keeps nothing"
        );
    }

    #[test]
    fn a_never_used_hook_row_follows_the_configured_remote_grace() {
        let ctx = setup();
        set_client(&ctx, "ws-client");
        let now = Utc::now().timestamp_millis();
        set_registered_only(&ctx, "ninety-seconds-ago", now - 90_000, Some("Murph"));
        let short = Grace {
            local_host: "Murph".into(),
            remote: Duration::from_secs(60),
        };
        sweep_once(&ctx, &mut HashMap::new(), &short);
        assert!(!session_ids(&ctx).contains("ninety-seconds-ago"));
    }

    /// A held `/hook/wait`'s record: keyed by the session id, as the hook
    /// listener writes it.
    fn set_held_wait(ctx: &MykoServerContext, session: &str, until: i64) {
        let watcher = WakeWatcher {
            id: marshal_entities::WakeWatcherId(Arc::from(session)),
            until,
            session_id: None,
        };
        let event = MEvent::from_item(&watcher, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![event])
            .expect("apply WakeWatcher SET");
    }

    /// Sweep `id` as a WS session whose client dropped longer ago than the
    /// grace, and say whether it survived.
    fn survives_a_drop_past_the_grace(ctx: &MykoServerContext, id: &str) -> bool {
        let dropped = Instant::now()
            .checked_sub(STALE_AFTER + Duration::from_secs(1))
            .expect("monotonic clock is past the grace");
        let mut disconnected_since = HashMap::from([(Arc::<str>::from(id), dropped)]);
        sweep_once(ctx, &mut disconnected_since, &grace());
        session_ids(ctx).contains(id)
    }

    /// `id`, a WS session whose client dropped `dropped_ago` before now, and
    /// which last hooked at `hooked_at` (unix ms).
    fn dropped_and_hooked(ctx: &MykoServerContext, id: &str, hooked_at: Option<i64>) {
        set_ws_session(ctx, id, "gone-client");
        let mut row = session_row(ctx, id);
        row.last_activity_at = hooked_at;
        let event = MEvent::from_item(&row, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![event])
            .expect("apply Session SET");
    }

    fn session_row(ctx: &MykoServerContext, id: &str) -> Session {
        ctx.registry
            .get(Session::ENTITY_NAME_STATIC)
            .expect("Session store")
            .entries()
            .materialize()
            .get()
            .into_iter()
            .filter_map(|(_, item)| downcast_item::<Session>(&item))
            .find(|s| s.id.0.as_ref() == id)
            .expect("the row")
    }

    /// Sweep with `id`'s client dropped `gone` ago.
    fn sweep_dropped(ctx: &MykoServerContext, id: &str, gone: Duration) -> bool {
        let dropped = Instant::now().checked_sub(gone).expect("clock past it");
        let mut disconnected_since = HashMap::from([(Arc::<str>::from(id), dropped)]);
        sweep_once(ctx, &mut disconnected_since, &grace());
        session_ids(ctx).contains(id)
    }

    #[test]
    fn a_dropped_session_that_hooked_since_is_kept_past_its_grace() {
        // MAR-139: the agent is mid-turn (PostToolUse) though its shim dropped.
        let ctx = setup();
        set_client(&ctx, "other-client");
        let now = Utc::now().timestamp_millis();
        dropped_and_hooked(&ctx, "working", Some(now - 5_000));
        assert!(sweep_dropped(&ctx, "working", STALE_AFTER * 2));
    }

    #[test]
    fn a_kept_session_silent_for_ten_minutes_is_reaped() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        let now = Utc::now().timestamp_millis();
        let silent = KEPT_STALE_AFTER.as_millis() as i64 + 1_000;
        // Hooked after the drop (15 min ago), then silent for over 10 min.
        dropped_and_hooked(&ctx, "went-quiet", Some(now - silent));
        assert!(!sweep_dropped(
            &ctx,
            "went-quiet",
            Duration::from_secs(15 * 60)
        ));
    }

    #[test]
    fn a_dropped_session_with_no_hook_since_the_drop_is_reaped_at_its_grace() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        let now = Utc::now().timestamp_millis();
        // Last hooked before its client dropped two minutes ago.
        dropped_and_hooked(&ctx, "idle", Some(now - 3 * 60_000));
        assert!(!sweep_dropped(&ctx, "idle", Duration::from_secs(2 * 60)));
    }

    #[test]
    fn a_succeeded_session_is_never_kept() {
        // A successor took it over (MAR-9): one dead row can't be both kept
        // and succeeded.
        let ctx = setup();
        set_client(&ctx, "other-client");
        let now = Utc::now().timestamp_millis();
        dropped_and_hooked(&ctx, "taken-over", Some(now - 5_000));
        let succession = marshal_entities::Succession {
            id: marshal_entities::SuccessionId(Arc::from("taken-over")),
            to_session_id: "successor".into(),
            nickname: "nick".into(),
            key: "cwd:claude|/repo|op|Murph".into(),
            reason: "test".into(),
            at: now,
            alias: None,
            alias_until: None,
            told: false,
            handed_over: Vec::new(),
        };
        let event = MEvent::from_item(&succession, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![event])
            .expect("apply Succession SET");
        assert!(!sweep_dropped(&ctx, "taken-over", STALE_AFTER * 2));
    }

    #[test]
    fn keeping_a_session_is_logged_once_per_drop() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        let now = Utc::now().timestamp_millis();
        dropped_and_hooked(&ctx, "logged-once", Some(now - 5_000));
        let dropped = Instant::now().checked_sub(STALE_AFTER * 2).unwrap();
        let mut disconnected_since = HashMap::from([(Arc::<str>::from("logged-once"), dropped)]);
        sweep_once(&ctx, &mut disconnected_since, &grace());
        sweep_once(&ctx, &mut disconnected_since, &grace());
        sweep_once(&ctx, &mut disconnected_since, &grace());
        assert!(session_ids(&ctx).contains("logged-once"));
        assert!(
            KEPT_LOGGED.lock().unwrap().contains("logged-once"),
            "the keep is remembered as logged"
        );
        // Back on a live client: the next drop is a new one, said again.
        set_ws_session(&ctx, "logged-once", "other-client");
        sweep_once(&ctx, &mut disconnected_since, &grace());
        assert!(!KEPT_LOGGED.lock().unwrap().contains("logged-once"));
    }

    /// `id`'s row as the store holds it now.
    fn row_now(ctx: &MykoServerContext, id: &str) -> Option<Session> {
        ctx.registry
            .get(Session::ENTITY_NAME_STATIC)?
            .entries()
            .materialize()
            .get()
            .into_iter()
            .filter_map(|(_, item)| downcast_item::<Session>(&item))
            .find(|s| s.id.0.as_ref() == id)
    }

    #[test]
    fn a_session_written_after_the_sweep_chose_it_is_not_reaped() {
        // MAR-140: the sweep judged it dead, then a hook landed (as
        // `/hook/post-tool-use` writes last_tool_at) before the delete.
        let ctx = setup();
        set_ws_session(&ctx, "hooked-late", "gone-client");
        let judged = row_now(&ctx, "hooked-late").expect("row");
        let mut hooked = judged.clone();
        hooked.last_tool_at = Some(Utc::now().timestamp_millis());
        let event = MEvent::from_item(&hooked, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![event])
            .expect("apply Session SET");

        let mut disconnected_since = HashMap::new();
        reap_chosen(
            &ctx,
            vec![(Arc::from("hooked-late"), judged)],
            &mut disconnected_since,
            Utc::now().timestamp_millis(),
        );
        assert_eq!(
            row_now(&ctx, "hooked-late").and_then(|r| r.last_tool_at),
            hooked.last_tool_at,
            "a row that changed since the sweep chose it stays, as written"
        );
    }

    #[test]
    fn a_session_unchanged_since_the_sweep_chose_it_is_reaped() {
        let ctx = setup();
        set_ws_session(&ctx, "still-dead", "gone-client");
        let judged = row_now(&ctx, "still-dead").expect("row");
        reap_chosen(
            &ctx,
            vec![(Arc::from("still-dead"), judged)],
            &mut HashMap::new(),
            Utc::now().timestamp_millis(),
        );
        assert!(row_now(&ctx, "still-dead").is_none());
    }

    #[test]
    fn a_session_gone_since_the_sweep_chose_it_is_left_alone() {
        let ctx = setup();
        set_ws_session(&ctx, "ended", "gone-client");
        let judged = row_now(&ctx, "ended").expect("row");
        crate::sessions::delete(&ctx, "ended").expect("session end");
        assert!(
            !crate::sessions::delete_if(&ctx, "ended", |_| true).expect("no error"),
            "nothing to delete"
        );
        reap_chosen(
            &ctx,
            vec![(Arc::from("ended"), judged)],
            &mut HashMap::new(),
            Utc::now().timestamp_millis(),
        );
        assert!(row_now(&ctx, "ended").is_none());
    }

    #[test]
    fn sweep_keeps_a_dropped_session_holding_its_wait() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        set_ws_session(&ctx, "waiting", "gone-client");
        set_held_wait(&ctx, "waiting", Utc::now().timestamp_millis() + 60_000);

        let dropped = Instant::now()
            .checked_sub(STALE_AFTER + Duration::from_secs(1))
            .unwrap();
        let mut disconnected_since = HashMap::from([(Arc::<str>::from("waiting"), dropped)]);
        sweep_once(&ctx, &mut disconnected_since, &grace());

        assert!(
            session_ids(&ctx).contains("waiting"),
            "a session holding /hook/wait must survive its WS dropping past the grace (MAR-6)"
        );
        assert!(
            disconnected_since.is_empty(),
            "the grace starts again once the wait ends"
        );
    }

    #[test]
    fn sweep_reaps_a_dropped_session_with_no_current_wait() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        set_ws_session(&ctx, "no-wait", "gone-client");
        set_ws_session(&ctx, "lapsed", "gone-client");
        set_held_wait(&ctx, "lapsed", Utc::now().timestamp_millis() - 1);

        assert!(!survives_a_drop_past_the_grace(&ctx, "no-wait"));
        assert!(
            !survives_a_drop_past_the_grace(&ctx, "lapsed"),
            "a wait that has stopped counting keeps nothing"
        );
    }

    /// Sweep `id` as a WS session whose client dropped `ago`, and say whether
    /// it survived.
    fn survives_a_drop(ctx: &MykoServerContext, id: &str, ago: Duration) -> bool {
        let dropped = Instant::now()
            .checked_sub(ago)
            .expect("monotonic clock is past it");
        let mut disconnected_since = HashMap::from([(Arc::<str>::from(id), dropped)]);
        sweep_once(ctx, &mut disconnected_since, &grace());
        session_ids(ctx).contains(id)
    }

    const PAST_LOCAL: Duration = Duration::from_secs(61);
    const PAST_REMOTE: Duration = Duration::from_secs(20 * 60 + 1);

    /// MAR-109: a session from another host outlasts the local grace, as a
    /// sleeping laptop needs, and goes once the remote grace has passed.
    #[test]
    fn a_remote_session_gets_the_longer_grace() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        set_ws_session_on(&ctx, "mac", "gone-client", host("a1"));
        assert!(survives_a_drop(&ctx, "mac", PAST_LOCAL), "kept past 60 s");
        assert!(
            survives_a_drop(&ctx, "mac", Duration::from_secs(19 * 60)),
            "kept at 19 min"
        );
        assert!(
            !survives_a_drop(&ctx, "mac", PAST_REMOTE),
            "gone past 20 min"
        );
    }

    /// MAR-109: a session on this host, however it spells the name, or with no
    /// host or the shim's `unknown`, still goes at 60 s.
    #[test]
    fn a_local_session_keeps_the_60_second_grace() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        for (id, on) in [
            ("same", host("Murph")),
            ("lower", host("murph")),
            ("dot-local", host("MURPH.local")),
            ("no-host", None),
            ("unknown", host("unknown")),
        ] {
            set_ws_session_on(&ctx, id, "gone-client", on);
            assert!(!survives_a_drop(&ctx, id, PAST_LOCAL), "{id} is local");
        }
        // `a1.local` is a1, which isn't this host.
        set_ws_session_on(&ctx, "mac-local", "gone-client", host("a1.local"));
        assert!(survives_a_drop(&ctx, "mac-local", PAST_LOCAL));
    }

    /// MAR-109, after A1: the Mac comes in through an SSH tunnel, so its
    /// client's peer address is 127.0.0.1, as a local one's is. The grace
    /// follows the session's host, not the peer, so it's still remote.
    #[test]
    fn a_remote_host_through_a_loopback_tunnel_is_still_remote() {
        let ctx = setup();
        let tunnelled = myko::entities::client::Client {
            id: myko::entities::client::ClientId(Arc::from("via-tunnel")),
            server_id: myko::entities::server::ServerId(Arc::from("srv")),
            address: Some(Arc::from("127.0.0.1:52344")),
            windback: None,
        };
        let ev = MEvent::from_item(&tunnelled, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev]).expect("apply Client SET");
        set_ws_session_on(&ctx, "mac", "via-tunnel", host("a1"));
        set_ws_session_on(&ctx, "local", "via-tunnel", host("Murph"));
        // Connected: both healthy, whatever the grace.
        let mut since = HashMap::new();
        sweep_once(&ctx, &mut since, &grace());
        assert!(session_ids(&ctx).contains("mac") && since.is_empty());

        // The tunnel drops: the Mac's session gets the remote grace, the local
        // one on the same loopback peer the local grace.
        ctx.del_by_id("Client", "via-tunnel")
            .expect("DEL the client");
        assert!(survives_a_drop(&ctx, "mac", PAST_LOCAL));
        assert!(!survives_a_drop(&ctx, "local", PAST_LOCAL));
        assert!(!survives_a_drop(&ctx, "mac", PAST_REMOTE));
    }

    #[test]
    fn the_remote_grace_can_be_set_but_not_below_the_local_one() {
        assert_eq!(remote_grace(None), REMOTE_STALE_AFTER);
        assert_eq!(remote_grace(Some("1800")), Duration::from_secs(1800));
        assert_eq!(remote_grace(Some(" 600 ")), Duration::from_secs(600));
        assert_eq!(remote_grace(Some("60")), STALE_AFTER);
        for bad in ["30", "ten", "", "-5", "1.5"] {
            assert_eq!(remote_grace(Some(bad)), REMOTE_STALE_AFTER, "{bad:?}");
        }
    }

    /// MAR-82: a reaped session's offers are dropped with it, as at
    /// SessionEnd, and another session's are left.
    #[test]
    fn a_reaped_session_takes_its_offers_with_it() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        set_ws_session(&ctx, "crashed", "gone-client");
        let now = Utc::now().timestamp_millis();
        set_message(&ctx, "m", now - 1_000);
        set_offer(&ctx, "m", "crashed", now - 1_000);
        set_offer(&ctx, "m", "someone-else", now - 1_000);

        assert!(!survives_a_drop_past_the_grace(&ctx, "crashed"));

        assert_eq!(
            offer_ids(&ctx),
            HashSet::from(["m::someone-else".to_string()])
        );
    }

    #[test]
    fn sweep_ignores_a_wait_record_further_out_than_the_listener_writes() {
        let ctx = setup();
        set_client(&ctx, "other-client");
        set_ws_session(&ctx, "forged", "gone-client");
        let far = Utc::now().timestamp_millis() + HELD_WAIT_HORIZON_MS + 60_000;
        set_held_wait(&ctx, "forged", far);

        assert!(
            !survives_a_drop_past_the_grace(&ctx, "forged"),
            "a client-written record can't keep a dead session forever"
        );
    }

    #[test]
    fn sweep_reaps_hook_sessions_past_the_activity_backstop() {
        let ctx = setup();
        set_client(&ctx, "ws-client");
        let stale = Utc::now().timestamp_millis() - PULL_STALE_AFTER.as_millis() as i64 - 60_000;
        set_hook_session(&ctx, "dead-codex", stale);
        set_hook_session(&ctx, "live-codex", Utc::now().timestamp_millis());

        sweep_once(&ctx, &mut HashMap::new(), &grace());

        let ids = session_ids(&ctx);
        assert!(
            !ids.contains("dead-codex"),
            "a pull session silent past PULL_STALE_AFTER is unboundedly-retained garbage (lv-6731)"
        );
        assert!(ids.contains("live-codex"));
    }

    fn set_room(ctx: &MykoServerContext, id: &str, kind: RoomKind) {
        let room = Room {
            id: RoomId(Arc::from(id)),
            name: id.to_string(),
            description: None,
            kind,
            created_at: 0,
        };
        let ev = MEvent::from_item(&room, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev]).expect("apply Room SET");
    }

    fn set_member(ctx: &MykoServerContext, room_id: &str, session_id: &str) {
        let member = RoomMember {
            id: RoomMemberId(Arc::from(RoomMember::make_id(room_id, session_id).as_str())),
            room_id: RoomId(Arc::from(room_id)),
            session_id: SessionId(Arc::from(session_id)),
            joined_at: 0,
        };
        let ev = MEvent::from_item(&member, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev])
            .expect("apply RoomMember SET");
    }

    fn room_ids(ctx: &MykoServerContext) -> HashSet<String> {
        ctx.registry
            .get(Room::ENTITY_NAME_STATIC)
            .map(|s| {
                s.entries()
                    .materialize()
                    .get()
                    .into_iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn sweep_reaps_host_and_empty_auto_rooms_and_spares_the_rest() {
        let ctx = setup();

        // Survives: the global room, always.
        set_room(
            &ctx,
            "everyone",
            RoomKind::Auto {
                source: AutoSource::Everyone,
            },
        );
        set_member(&ctx, "everyone", "sess-a");
        // Reaped: a host room, even with a live member (anchor retired).
        set_room(
            &ctx,
            "host:node1",
            RoomKind::Auto {
                source: AutoSource::Host {
                    name: "node1".into(),
                },
            },
        );
        set_member(&ctx, "host:node1", "sess-a");
        // Survives: a project room with members.
        set_room(
            &ctx,
            "project:live",
            RoomKind::Auto {
                source: AutoSource::Project {
                    basename: "live".into(),
                },
            },
        );
        set_member(&ctx, "project:live", "sess-a");
        // Reaped: a project room whose sessions were all reaped (0 members).
        set_room(
            &ctx,
            "project:stale",
            RoomKind::Auto {
                source: AutoSource::Project {
                    basename: "stale".into(),
                },
            },
        );
        // Survives: an adhoc room even when empty — user-owned lifecycle.
        set_room(&ctx, "design-sync", RoomKind::Adhoc);

        sweep_rooms(&ctx);

        let ids = room_ids(&ctx);
        assert!(ids.contains("everyone"), "global room must survive");
        assert!(
            ids.contains("project:live"),
            "populated project room must survive"
        );
        assert!(ids.contains("design-sync"), "empty adhoc room must survive");
        assert!(!ids.contains("host:node1"), "host room must be reaped");
        assert!(
            !ids.contains("project:stale"),
            "empty auto-room must be reaped"
        );
    }

    fn member_ids(ctx: &MykoServerContext) -> HashSet<String> {
        ctx.registry
            .get(RoomMember::ENTITY_NAME_STATIC)
            .map(|s| {
                s.entries()
                    .materialize()
                    .get()
                    .into_iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// MAR-19: a session that ends leaves every room it was in, `everyone`
    /// included, and an auto-room it was the last member of goes on the same
    /// tick.
    #[test]
    fn a_session_off_the_roster_leaves_its_rooms() {
        let ctx = setup();
        set_hook_session(&ctx, "live", Utc::now().timestamp_millis());
        set_hook_session(&ctx, "gone", Utc::now().timestamp_millis());
        set_room(
            &ctx,
            "everyone",
            RoomKind::Auto {
                source: AutoSource::Everyone,
            },
        );
        set_room(
            &ctx,
            "project:gone-only",
            RoomKind::Auto {
                source: AutoSource::Project {
                    basename: "gone-only".into(),
                },
            },
        );
        set_room(&ctx, "design-sync", RoomKind::Adhoc);
        set_member(&ctx, "everyone", "live");
        set_member(&ctx, "everyone", "gone");
        set_member(&ctx, "project:gone-only", "gone");
        set_member(&ctx, "design-sync", "gone");

        // The session ends; its memberships stay until the sweeper runs.
        ctx.del_by_id(Session::ENTITY_NAME_STATIC, "gone")
            .expect("DEL session");
        sweep_memberships(&ctx);
        sweep_rooms(&ctx);

        let members = member_ids(&ctx);
        assert_eq!(
            members,
            HashSet::from([RoomMember::make_id("everyone", "live")]),
            "everyone lists only live sessions, and the ended one is in no room"
        );
        let rooms = room_ids(&ctx);
        assert!(rooms.contains("everyone"));
        assert!(rooms.contains("design-sync"), "an empty adhoc room stays");
        assert!(
            !rooms.contains("project:gone-only"),
            "an emptied auto-room goes"
        );
    }

    /// MAR-19: nothing is swept until the store has loaded. A membership
    /// whose session hasn't replayed yet stays; once ready, the sweeper runs.
    #[tokio::test]
    async fn the_sweeper_waits_for_the_store_to_load() {
        let ctx = setup();
        set_hook_session(&ctx, "live", Utc::now().timestamp_millis());
        set_room(&ctx, "design-sync", RoomKind::Adhoc);
        set_member(&ctx, "design-sync", "not-replayed-yet");
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ready.clone();
        let started = tokio::spawn(run_sweeper_when_ready(ctx.clone(), move || {
            flag.load(std::sync::atomic::Ordering::SeqCst)
        }));

        // The sweeper's first tick is immediate, so an ungated start would
        // have dropped the membership by now.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            member_ids(&ctx).contains(&RoomMember::make_id("design-sync", "not-replayed-yet")),
            "swept before the store had loaded"
        );

        ready.store(true, std::sync::atomic::Ordering::SeqCst);
        started.await.expect("the sweeper starts once ready");
        let mut gone = false;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if member_ids(&ctx).is_empty() {
                gone = true;
                break;
            }
        }
        assert!(gone, "once the store had loaded, the sweeper ran");
    }

    fn set_message(ctx: &MykoServerContext, id: &str, sent_at: i64) {
        let msg = Message {
            response_required: false,
            id: MessageId(Arc::from(id)),
            from_session_id: SessionId(Arc::from("sender")),
            to_session_id: Some(SessionId(Arc::from("recipient"))),
            to_room_id: None,
            to_operator: None,
            body: "hi".into(),
            sent_at,
            from_kind: None,
            from_machine: None,
            seq: None,
        };
        let ev = MEvent::from_item(&msg, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev]).expect("apply Message SET");
    }

    fn message_ids(ctx: &MykoServerContext) -> HashSet<String> {
        ctx.registry
            .get(Message::ENTITY_NAME_STATIC)
            .map(|s| {
                s.entries()
                    .materialize()
                    .get()
                    .into_iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn set_read(ctx: &MykoServerContext, message_id: &str, session_id: &str) {
        let read = MessageRead {
            id: MessageReadId(Arc::from(MessageRead::make_id(message_id, session_id))),
            message_id: MessageId(Arc::from(message_id)),
            session_id: SessionId(Arc::from(session_id)),
            read_at: 1,
        };
        let ev = MEvent::from_item(&read, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev])
            .expect("apply MessageRead SET");
    }

    fn read_ids(ctx: &MykoServerContext) -> HashSet<String> {
        ctx.registry
            .get(MessageRead::ENTITY_NAME_STATIC)
            .map(|s| {
                s.entries()
                    .materialize()
                    .get()
                    .into_iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `del_by_id` skips relationship cascades, so a pruned message's reads,
    /// and reads whose message is gone some other way, must be swept here.
    #[test]
    fn sweep_messages_drops_reads_whose_message_is_gone() {
        let ctx = setup();
        let now = chrono::Utc::now().timestamp_millis();
        set_message(&ctx, "old", now - MESSAGE_TTL.as_millis() as i64 - 1);
        set_message(&ctx, "recent", now - 1_000);
        set_read(&ctx, "old", "recipient");
        set_read(&ctx, "recent", "recipient");
        set_read(&ctx, "never-existed", "recipient");

        sweep_messages(&ctx);

        assert_eq!(
            read_ids(&ctx),
            HashSet::from(["recent::recipient".to_string()])
        );
    }

    fn set_offer(ctx: &MykoServerContext, message_id: &str, session_id: &str, offered_at: i64) {
        let offer = marshal_entities::MessageOffer {
            id: marshal_entities::MessageOfferId(Arc::from(
                marshal_entities::MessageOffer::make_id(message_id, session_id),
            )),
            message_id: MessageId(Arc::from(message_id)),
            session_id: SessionId(Arc::from(session_id)),
            offered_at,
        };
        let ev = MEvent::from_item(&offer, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev])
            .expect("apply MessageOffer SET");
    }

    fn offer_ids(ctx: &MykoServerContext) -> HashSet<String> {
        ctx.registry
            .get(marshal_entities::MessageOffer::ENTITY_NAME_STATIC)
            .map(|s| {
                s.entries()
                    .materialize()
                    .get()
                    .into_iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// MAR-82: an offer is swept once its message is gone, or once it's older
    /// than the offer timeout, when it no longer holds the mail back. The one
    /// a succession leaves on the old session goes the same way.
    #[test]
    fn sweep_messages_drops_offers_that_no_longer_do_anything() {
        let ctx = setup();
        let now = chrono::Utc::now().timestamp_millis();
        set_message(&ctx, "old", now - MESSAGE_TTL.as_millis() as i64 - 1);
        set_message(&ctx, "recent", now - 1_000);
        set_offer(&ctx, "old", "recipient", now - 1_000);
        set_offer(&ctx, "never-existed", "recipient", now - 1_000);
        set_offer(
            &ctx,
            "recent",
            "lapsed",
            now - marshal_entities::offer_timeout_ms() - 1,
        );
        set_offer(&ctx, "recent", "recipient", now - 1_000);

        sweep_messages(&ctx);

        assert_eq!(
            offer_ids(&ctx),
            HashSet::from(["recent::recipient".to_string()])
        );
    }

    #[test]
    fn sweep_messages_prunes_old_and_keeps_recent() {
        let ctx = setup();
        let now = chrono::Utc::now().timestamp_millis();
        // Older than the TTL → pruned.
        set_message(&ctx, "old", now - MESSAGE_TTL.as_millis() as i64 - 1);
        // Well within the TTL → kept.
        set_message(&ctx, "recent", now - 1_000);

        sweep_messages(&ctx);

        let ids = message_ids(&ctx);
        assert!(
            !ids.contains("old"),
            "message older than the TTL must be pruned"
        );
        assert!(ids.contains("recent"), "recent message must survive");
    }
}
