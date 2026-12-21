//! `ReadMessages` — server-side history fetch with composable filters.
//!
//! After-the-fact only: backlog, history, recap, catch-up after
//! disconnect, bulk-ack flows. Live notifications still flow through
//! `notifications/claude/channel` as messages arrive; clients don't
//! poll this to listen.
//!
//! Filters AND together. Server applies visibility checks first so
//! crafted filters can't leak unauthorised content. `mark_read` writes
//! `MessageRead` rows for the fetched set in the same transaction;
//! idempotent if the row already exists.

use std::sync::Arc;

use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    myko_command,
};
use serde::{Deserialize, Serialize};

use crate::{
    message::{GetAllMessages, Message, MessageId},
    message_offer::{GetAllMessageOffers, MessageOffer, offer_timeout_ms},
    message_read::{GetAllMessageReads, MessageRead},
    room::RoomId,
    room_member::{GetAllRoomMembers, RoomMember},
    session::{GetAllSessions, Session, SessionId, resolve_caller},
};

#[myko_command(ReadMessagesResult)]
pub struct ReadMessages {
    /// Filter to messages addressed to this room. Polymorphic id —
    /// `everyone`, `host:*`, `op:*`, `project:*`, or any ad-hoc room
    /// id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<RoomId>,

    /// Filter to messages from this sender (`from_session_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<SessionId>,

    /// Filter to messages addressed to this session_id (direct only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_session: Option<SessionId>,

    /// Restrict to messages addressed to me (direct OR via room
    /// membership). Combine with `unread` for the classic inbox view.
    #[serde(default)]
    pub inbox: bool,

    /// Restrict to messages I sent.
    #[serde(default)]
    pub sent: bool,

    /// Restrict to messages I haven't acked yet (no `MessageRead` row
    /// for me). An unread read is a queue: oldest first, and `limit` keeps
    /// the oldest (MAR-148). Every other read is newest first.
    #[serde(default)]
    pub unread: bool,

    /// `sent_at >= since` (millis). Useful for incremental catch-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,

    /// Cap on returned messages (default 50, max 500).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,

    /// Self-identified caller — whose inbox/sent view this is — for
    /// connectionless paths (HTTP-MCP agents, the daemon's `/hook/*`
    /// handlers reading on a session's behalf). WS shim callers omit it
    /// and the caller is derived from the connection. See `resolve_caller`.
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct ReadMessagesResult {
    pub messages: Vec<MessageView>,
    /// Number of messages that matched the filters before `limit`
    /// truncation — useful for "showing N of M" UX.
    pub total_matched: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct MessageView {
    pub message_id: MessageId,
    pub from_session_id: SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_session_id: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_room_id: Option<RoomId>,
    /// Set when the message was addressed to a human via their operator
    /// identity (see `Message::to_operator`) — the recipient agent surfaces
    /// these to its operator rather than treating them as peer chatter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_operator: Option<String>,
    #[serde(default)]
    pub response_required: bool,

    pub body: String,
    pub sent_at: i64,
    pub read_by_me: bool,
    /// On a direct message the caller sent: whether its recipient is still on the
    /// roster and has read it, so a sender can see mail that went unread when its
    /// recipient was reaped. The message itself is kept for the recipient's
    /// return. `None` on anything else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<RecipientStatus>,
    /// The sender's kind and machine as the daemon recorded them at send time
    /// (`Message::from_kind`, MAR-78): `"terminal"` for a `tell` from a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_machine: Option<String>,
    /// The daemon's send sequence (`Message::seq`, MAR-162), for ordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

/// [`send_order`] for message views: the hook inbox merges direct and room
/// mail as views and orders them with this.
#[must_use]
pub fn view_send_order(a: &MessageView, b: &MessageView) -> std::cmp::Ordering {
    (a.sent_at, a.seq, a.message_id.0.as_ref()).cmp(&(b.sent_at, b.seq, b.message_id.0.as_ref()))
}

impl MessageView {
    /// How this message's sender is named to its recipient (MAR-78).
    pub fn sender_label(&self, nickname: &str) -> String {
        crate::message::sender_label(
            self.from_kind.as_deref(),
            self.from_machine.as_deref(),
            nickname,
        )
    }
}

/// What the sender of a direct message can see about its recipient.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct RecipientStatus {
    /// The recipient's session is on the roster. `false` once it has been
    /// reaped or has ended.
    pub on_roster: bool,
    /// The recipient's read mark exists for this message. That isn't proof the
    /// recipient's agent saw it: for a recipient that doesn't ack its own pushes
    /// (`acks_pushes`), the daemon writes the mark as soon as a live push is
    /// queued on its connection, so `true` there can mean only "pushed".
    pub read: bool,
    /// Handed to the recipient (its waiter started a turn with it, MAR-82),
    /// and not yet confirmed in its transcript: on its way, not yet seen. Goes
    /// back to `false` when `read` turns `true`, or when the offer lapses and
    /// the message is offered again (MAR-149).
    #[serde(default)]
    pub offered: bool,
}

const DEFAULT_LIMIT: u32 = 50;

/// The order messages were sent in: by `sent_at`, then by the daemon's send
/// sequence (MAR-162), then by id. The sequence is what makes it total within
/// a millisecond: every send through the shim carries a key, and a keyed
/// send's id is derived from it (UUIDv5), so ids alone put same-millisecond
/// sends in no particular order. A row from an older daemon has no sequence
/// and sorts before a sequenced one in the same millisecond, then by id.
#[must_use]
pub fn send_order(a: &Message, b: &Message) -> std::cmp::Ordering {
    (a.sent_at, a.seq, a.id.0.as_ref()).cmp(&(b.sent_at, b.seq, b.id.0.as_ref()))
}
/// The most one read returns.
pub const MAX_LIMIT: u32 = 500;

impl CommandHandler for ReadMessages {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<Self::Result, CommandError> {
        unreachable!("ReadMessages::execute is server-only");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
        let me = resolve_caller(&ctx, &sessions, self.as_session.as_ref())?;

        let messages: Vec<Arc<Message>> = ctx.exec_query(GetAllMessages {})?;
        let memberships: Vec<Arc<RoomMember>> = ctx.exec_query(GetAllRoomMembers {})?;
        let reads: Vec<Arc<MessageRead>> = ctx.exec_query(GetAllMessageReads {})?;
        let offered_since = chrono::Utc::now().timestamp_millis() - offer_timeout_ms();
        let offers: Vec<Arc<MessageOffer>> = ctx
            .exec_query(GetAllMessageOffers {})
            .unwrap_or_default()
            .into_iter()
            .filter(|o| o.offered_at > offered_since)
            .collect();

        // Fast lookups for membership + read state.
        let my_rooms: std::collections::HashSet<RoomId> = memberships
            .iter()
            .filter(|m| m.session_id == me.id)
            .map(|m| m.room_id.clone())
            .collect();
        let my_join_times: std::collections::HashMap<RoomId, i64> = memberships
            .iter()
            .filter(|m| m.session_id == me.id)
            .map(|m| (m.room_id.clone(), m.joined_at))
            .collect();
        let my_reads: std::collections::HashSet<MessageId> = reads
            .iter()
            .filter(|r| r.session_id == me.id)
            .map(|r| r.message_id.clone())
            .collect();

        let limit = self
            .limit
            .map(|n| n.min(MAX_LIMIT))
            .unwrap_or(DEFAULT_LIMIT);

        // Visibility + filter pipeline.
        let visible: Vec<&Arc<Message>> = messages
            .iter()
            .filter(|m| {
                // Visibility: I sent it OR I'm direct recipient OR
                // I'm a current member of the room and joined before
                // it was sent.
                let is_sender = m.from_session_id == me.id;
                let is_direct_recipient = m.to_session_id.as_ref() == Some(&me.id);
                let is_room_member = m
                    .to_room_id
                    .as_ref()
                    .map(|r| my_rooms.contains(r) && joined_before(my_join_times.get(r), m.sent_at))
                    .unwrap_or(false);
                is_sender || is_direct_recipient || is_room_member
            })
            // Apply user filters (AND).
            .filter(|m| match &self.room {
                Some(r) => m.to_room_id.as_ref() == Some(r),
                None => true,
            })
            .filter(|m| match &self.from {
                Some(s) => &m.from_session_id == s,
                None => true,
            })
            .filter(|m| match &self.to_session {
                Some(s) => m.to_session_id.as_ref() == Some(s),
                None => true,
            })
            .filter(|m| !self.inbox || is_addressed_to_me(m, &me.id, &my_rooms))
            .filter(|m| !self.sent || m.from_session_id == me.id)
            .filter(|m| !self.unread || !my_reads.contains(&m.id))
            .filter(|m| match self.since {
                Some(since) => m.sent_at >= since,
                None => true,
            })
            .collect();

        let total_matched = visible.len() as u32;

        // MAR-148: unread mail is a queue, read in the order it was sent:
        // oldest first, and `limit` keeps the oldest, so the instruction a
        // burst refers to comes before the corrections that follow it. Any
        // other read is history, newest first. Ties within a millisecond go
        // by id (UUIDv7, ordered by creation), so the order is the store's
        // no longer.
        let mut sorted: Vec<&Arc<Message>> = visible.into_iter().collect();
        sorted.sort_by(|a, b| send_order(a, b));
        if !self.unread {
            sorted.reverse();
        }
        sorted.truncate(limit as usize);

        let views: Vec<MessageView> = sorted
            .iter()
            .map(|m| MessageView {
                message_id: m.id.clone(),
                from_session_id: m.from_session_id.clone(),
                to_session_id: m.to_session_id.clone(),
                to_room_id: m.to_room_id.clone(),
                to_operator: m.to_operator.clone(),
                response_required: m.response_required,
                body: m.body.clone(),
                sent_at: m.sent_at,
                read_by_me: my_reads.contains(&m.id),
                recipient: m
                    .to_session_id
                    .as_ref()
                    .filter(|_| m.from_session_id == me.id)
                    .map(|to| {
                        let read = reads
                            .iter()
                            .any(|r| r.message_id == m.id && &r.session_id == to);
                        RecipientStatus {
                            on_roster: sessions.iter().any(|s| &s.id == to),
                            read,
                            offered: !read
                                && offers
                                    .iter()
                                    .any(|o| o.message_id == m.id && &o.session_id == to),
                        }
                    }),
                from_kind: m.from_kind.clone(),
                from_machine: m.from_machine.clone(),
                seq: m.seq,
            })
            .collect();

        Ok(ReadMessagesResult {
            messages: views,
            total_matched,
        })
    }
}

/// How far back an unread room broadcast still wakes a member or shows at its
/// hooks (MAR-108). A broadcast is about now: one an hour old is stale, and
/// every session holds a backlog of broadcasts from before broadcasts woke
/// anyone, which the first hook after the upgrade would otherwise dump in.
/// Older ones stay readable with an explicit `marshal://messages` read. Direct
/// mail has no window. The daemon's hooks and the Codex bridge both use it.
pub const ROOM_MAIL_WINDOW_MS: i64 = 60 * 60 * 1000;

/// How far back a member that was deaf can catch up on room mail it missed
/// (MAR-134). Past this, room mail only shows on an explicit read.
pub const ROOM_MAIL_CATCH_UP_MS: i64 = 24 * 60 * 60 * 1000;

/// From when (unix ms, inclusive) unread room mail surfaces at a session's
/// hooks and wakes it (MAR-134): the last [`ROOM_MAIL_WINDOW_MS`], or, for a
/// session last heard before that, back to when it was last heard, so mail
/// sent while it was deaf surfaces once. Never further back than
/// [`ROOM_MAIL_CATCH_UP_MS`]. A session with no `last_heard_at` gets the plain
/// window.
///
/// Nothing this reaches back to was offered to the session before: the daemon
/// stamps `last_heard_at` with the time it read the mail it offers, and every
/// message it offered was sent no later than that. (Only one sent in that very
/// millisecond could show twice, which the inbox's at-least-once allows.)
/// Within the plain window, MAR-82's standing offers and the leases hold mail
/// back as before.
pub fn room_mail_since(now_ms: i64, last_heard_at: Option<i64>) -> i64 {
    let window = now_ms - ROOM_MAIL_WINDOW_MS;
    match last_heard_at {
        Some(heard) => heard.min(window).max(now_ms - ROOM_MAIL_CATCH_UP_MS),
        None => window,
    }
}

/// The room every session is in. A broadcast there stays ambient: it neither
/// wakes a member nor shows at its hooks (MAR-108, decided by the watchman).
/// Josh runs sessions outside any rally on the same daemon, and waking all of
/// them on every broadcast is the hijack upstream #47 fixed.
pub const AMBIENT_ROOM: &str = "everyone";

/// Whether a broadcast to `room` reaches its members like a direct message:
/// every room but [`AMBIENT_ROOM`] (`op:`, `project:` and ad-hoc rooms).
pub fn room_wakes(room: &RoomId) -> bool {
    room.0.as_ref() != AMBIENT_ROOM
}

fn joined_before(joined_at: Option<&i64>, sent_at: i64) -> bool {
    joined_at.map(|j| *j <= sent_at).unwrap_or(false)
}

fn is_addressed_to_me(
    message: &Message,
    me: &SessionId,
    my_rooms: &std::collections::HashSet<RoomId>,
) -> bool {
    if message.to_session_id.as_ref() == Some(me) {
        return true;
    }
    if let Some(room) = &message.to_room_id
        && my_rooms.contains(room)
    {
        return true;
    }
    false
}

#[cfg(test)]
mod room_mail_since_tests {
    use super::*;

    const H: i64 = 60 * 60 * 1000;

    #[test]
    fn the_window_reaches_back_to_when_a_session_was_last_heard_up_to_a_day() {
        let now = 100 * H;
        assert_eq!(room_mail_since(now, None), now - H, "never heard: the hour");
        assert_eq!(
            room_mail_since(now, Some(now - 60_000)),
            now - H,
            "heard lately"
        );
        assert_eq!(
            room_mail_since(now, Some(now - 3 * H)),
            now - 3 * H,
            "deaf 3 h"
        );
        assert_eq!(
            room_mail_since(now, Some(now - 30 * H)),
            now - 24 * H,
            "a day at most"
        );
        assert_eq!(
            room_mail_since(now, Some(now + H)),
            now - H,
            "a stamp ahead of now"
        );
    }
}
