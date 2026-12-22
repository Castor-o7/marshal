//! Daemon-side reactive auto-room maintenance.
//!
//! Every `Session` SET fires this saga, which ensures that the
//! anchor-rooms derived from the session's identity exist and that
//! the session is a member of them. The anchor kinds:
//!
//! - `everyone`              — singleton, every session always a member.
//! - `op:<operator>`         — when `Session.operator` is populated.
//! - `project:<basename>`    — when `Session.project` is populated
//!   (the shim resolves it from `git rev-parse --git-common-dir`: the
//!   repository's name, the same from any linked worktree of it, MAR-156;
//!   a remote's repository name when the repository has one, so a separate
//!   clone in a team-named folder reads as its repository too, MAR-159).
//!
//! `host:<name>` is intentionally NOT an anchor. One agent per node made
//! it a singleton in almost every case, host isn't a coordination axis
//! (it's already on each session's roster row), and it dominated the
//! auto-room count with dead weight. The GC in `cleanup.rs` reaps any
//! host rooms left over from older daemons.
//!
//! Idempotent: re-emitting a Room SET that's identical to the existing
//! row is a no-op for the registry, and the composite-id RoomMember
//! rows survive a re-SET unchanged. So the saga can fire freely on
//! every Session SET without producing churn in the event log.
//!
//! The saga runs as a `DispatchAutoRooms` server-internal command (the
//! pattern mirrors `DedupeNicknameSaga` → `DedupeNicknames`).

use std::sync::Arc;

use chrono::Utc;
use marshal_entities::{
    AutoSource, GetAllRoomMembers, GetAllRooms, Room, RoomId, RoomKind, RoomMember, RoomMemberId,
    Session,
};
use myko::prelude::EventPublishing as _;
use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    myko_command,
    prelude::myko_saga,
    saga::{SagaContext, SagaHandler},
    wire::{MEvent, MEventType},
};

/// Force-link the saga registrations from this module against
/// dead-code elimination.
pub fn link() {}

// ─── Saga ───────────────────────────────────────────────────────────────────

#[myko_saga]
pub struct AutoRoomSaga;

impl SagaHandler for AutoRoomSaga {
    type EventItem = Session;
    type Command = DispatchAutoRooms;
    const EVENT_TYPE: MEventType = MEventType::SET;

    fn handle(session: Session, _event: MEvent, _ctx: Arc<SagaContext>) -> Option<Self::Command> {
        Some(DispatchAutoRooms {
            session_id: session.id.0.as_ref().to_string(),
        })
    }
}

// ─── Command ────────────────────────────────────────────────────────────────

/// Server-internal command that ensures the four auto-rooms anchored
/// on a session's identity exist, and that the session is a member of
/// each. Pure idempotent reconciliation: missing room → SET; missing
/// membership → SET; nothing missing → no-op.
#[myko_command]
pub struct DispatchAutoRooms {
    pub session_id: String,
}

impl CommandHandler for DispatchAutoRooms {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        // Find the session row this saga was triggered by. If it's
        // gone (DEL'd between the SET and our run), bail — the saga
        // is responsible for live identity, not stale state.
        let sessions: Vec<Arc<Session>> = ctx.exec_query(marshal_entities::GetAllSessions {})?;
        let Some(session) = sessions
            .iter()
            .find(|s| s.id.0.as_ref() == self.session_id.as_str())
            .cloned()
        else {
            return Ok(());
        };

        let rooms: Vec<Arc<Room>> = ctx.exec_query(GetAllRooms {})?;
        let memberships: Vec<Arc<RoomMember>> = ctx.exec_query(GetAllRoomMembers {})?;
        let now = Utc::now().timestamp_millis();

        // Compute the desired anchor-rooms for this session.
        let mut anchors: Vec<(RoomId, String, AutoSource)> = vec![(
            RoomId(Arc::from("everyone")),
            "everyone".to_string(),
            AutoSource::Everyone,
        )];
        // A short-lived sender (a `tell` from a terminal, Rally's digest) joins `everyone` only:
        // its `op:` and `project:` rooms would be made for one send and swept once it's deleted
        // (MAR-101: on Murph, `project:rally` and `op:<user>` came and went with every digest).
        let transient = marshal_entities::is_transient_sender(&session);
        if !transient
            && let Some(op) = session.operator.as_ref()
            && !op.is_empty()
        {
            let id = format!("op:{op}");
            anchors.push((
                RoomId(Arc::from(id.as_str())),
                id,
                AutoSource::Operator { name: op.clone() },
            ));
        }
        if !transient
            && let Some(project) = session.project.as_ref()
            && !project.is_empty()
        {
            let id = format!("project:{project}");
            anchors.push((
                RoomId(Arc::from(id.as_str())),
                id,
                AutoSource::Project {
                    basename: project.clone(),
                },
            ));
        }

        for (room_id, name, source) in anchors {
            // Ensure the Room entity exists (idempotent SET).
            let already_room = rooms.iter().any(|r| r.id == room_id);
            if !already_room {
                ctx.emit_set(&Room {
                    id: room_id.clone(),
                    name,
                    description: None,
                    kind: RoomKind::Auto { source },
                    created_at: now,
                })?;
            }

            // Ensure the membership row exists.
            let member_id = RoomMember::make_id(room_id.0.as_ref(), session.id.0.as_ref());
            let already_member = memberships
                .iter()
                .any(|m| m.id.0.as_ref() == member_id.as_str());
            if !already_member {
                ctx.emit_set(&RoomMember {
                    id: RoomMemberId(Arc::from(member_id.as_str())),
                    room_id: room_id.clone(),
                    session_id: session.id.clone(),
                    joined_at: now,
                })?;
            }
        }

        // A session's operator can change, and its old `op:` room shouldn't keep reaching it
        // (MAR-50, from muster's MUS-40); nor, now that `project` follows the agent's live cwd,
        // its old `project:` room (MAR-153). A room left empty falls to the room sweep.
        for member in stale_anchor_memberships(&session, &rooms, &memberships) {
            ctx.emit_del(&*member)?;
        }

        Ok(())
    }
}

/// Whether `room` is an anchor room `session` no longer belongs in:
/// - an `op:` room other than its operator's, once it has one (MAR-50);
/// - a `project:` room other than its current project's, or any `project:` room once it has no
///   project, so a session that moved to another repository (or out of one) stops hearing the old
///   one's broadcasts (MAR-153).
///
/// A transient sender joins no anchor room but `everyone`, so its `project:` rooms are stale too.
pub fn is_stale_anchor(session: &Session, room: &Room) -> bool {
    match &room.kind {
        RoomKind::Auto {
            source: AutoSource::Operator { name },
        } => session
            .operator
            .as_deref()
            .filter(|op| !op.is_empty())
            .is_some_and(|operator| name != operator),
        RoomKind::Auto {
            source: AutoSource::Project { basename },
        } => {
            marshal_entities::is_transient_sender(session)
                || session.project.as_deref().filter(|p| !p.is_empty()) != Some(basename.as_str())
        }
        _ => false,
    }
}

/// This session's memberships of anchor rooms it no longer belongs in ([`is_stale_anchor`]).
pub fn stale_anchor_memberships(
    session: &Session,
    rooms: &[Arc<Room>],
    memberships: &[Arc<RoomMember>],
) -> Vec<Arc<RoomMember>> {
    let is_stale_room = |room_id: &RoomId| {
        rooms
            .iter()
            .any(|room| room.id == *room_id && is_stale_anchor(session, room))
    };
    memberships
        .iter()
        .filter(|m| m.session_id == session.id && is_stale_room(&m.room_id))
        .cloned()
        .collect()
}
