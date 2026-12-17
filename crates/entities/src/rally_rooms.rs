//! Rally's rooms (MAR-110, paired with Rally's RAL-233): `SetRoomMembers` and
//! `CloseRoom`, for a room the rally's teams are put in and the watchman
//! broadcasts to. A broadcast to it wakes its members (MAR-108), where one to
//! `everyone` doesn't.
//!
//! Rally never acts as an agent's session (RAL-199), so it can't `JoinRoom`
//! for a team. Instead it says, from its own service session, who the room's
//! members are: `SetRoomMembers` creates the room if it's missing and makes
//! its membership exactly that set, so calling it again after a missed roster
//! change heals it. `CloseRoom` deletes the room and its members at the
//! rally's close.
//!
//! Only a caller whose own session is kind `service` and project `rally` may
//! call them, and only on a room id starting `rally:`, which `JoinRoom`
//! refuses to make. Kind and project are what a session declares when it
//! registers, so this guards against mistakes, not an attacker: any client
//! could register as Rally. On a loopback daemon that's the trust plain mode
//! gives everything already; under auth, gate it on the principal.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use myko::prelude::{EventPublishing as _, RequestScoped as _};
use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    myko_command,
};
use serde::{Deserialize, Serialize};

use crate::{
    room::{GetAllRooms, Room, RoomId, RoomKind},
    room_member::{GetAllRoomMembers, RoomMember, RoomMemberId},
    session::{GetAllSessions, SERVICE_KIND, Session, SessionId, resolve_caller},
};

/// The prefix of a Rally room's id, reserved so `JoinRoom` can't make one.
pub const RALLY_ROOM_PREFIX: &str = "rally:";

/// The project Rally's service session declares.
pub const RALLY_PROJECT: &str = "rally";

// ─── SetRoomMembers ────────────────────────────────────────────────────

#[myko_command(SetRoomMembersResult)]
pub struct SetRoomMembers {
    /// Exactly `rally:<id>`, used as given (not slugified).
    pub room_id: RoomId,
    /// The room's display name, set when the call creates it.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The room's members after the call: every session not listed leaves it.
    pub session_ids: Vec<SessionId>,
    /// Rally's own session, for a caller without a WS connection. See
    /// `resolve_caller`.
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct SetRoomMembersResult {
    pub room_id: RoomId,
    /// Whether this call created the room.
    pub created: bool,
    /// Sessions this call made members.
    pub added: Vec<SessionId>,
    /// Sessions this call took out of the room.
    pub removed: Vec<SessionId>,
    /// Listed sessions that aren't on the roster, so weren't added.
    pub skipped: Vec<SessionId>,
}

impl CommandHandler for SetRoomMembers {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<Self::Result, CommandError> {
        unreachable!("SetRoomMembers::execute is server-only");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
        rally_may_manage(&ctx, &sessions, self.as_session.as_ref(), &self.room_id)?;
        if self.name.trim().is_empty() {
            return Err(err(&ctx, "a Rally room needs a name"));
        }
        let rooms: Vec<Arc<Room>> = ctx.exec_query(GetAllRooms {})?;
        let memberships: Vec<Arc<RoomMember>> = ctx.exec_query(GetAllRoomMembers {})?;
        let now = Utc::now().timestamp_millis();

        let created = !rooms.iter().any(|r| r.id == self.room_id);
        if created {
            ctx.emit_set(&Room {
                id: self.room_id.clone(),
                name: self.name.clone(),
                description: self.description.clone(),
                kind: RoomKind::Adhoc,
                created_at: now,
            })?;
        }

        let on_roster: HashSet<&SessionId> = sessions.iter().map(|s| &s.id).collect();
        let current: Vec<&Arc<RoomMember>> = memberships
            .iter()
            .filter(|m| m.room_id == self.room_id)
            .collect();
        let mut wanted: Vec<SessionId> = Vec::new();
        let mut skipped: Vec<SessionId> = Vec::new();
        for id in &self.session_ids {
            if wanted.contains(id) || skipped.contains(id) {
                continue;
            }
            if on_roster.contains(id) {
                wanted.push(id.clone());
            } else {
                skipped.push(id.clone());
            }
        }

        let mut added = Vec::new();
        for id in &wanted {
            if current.iter().any(|m| &m.session_id == id) {
                continue;
            }
            let member_id = RoomMember::make_id(self.room_id.0.as_ref(), id.0.as_ref());
            ctx.emit_set(&RoomMember {
                id: RoomMemberId(Arc::from(member_id.as_str())),
                room_id: self.room_id.clone(),
                session_id: id.clone(),
                joined_at: now,
            })?;
            added.push(id.clone());
        }
        let mut removed = Vec::new();
        for member in current {
            if !wanted.contains(&member.session_id) {
                ctx.emit_del(&**member)?;
                removed.push(member.session_id.clone());
            }
        }

        Ok(SetRoomMembersResult {
            room_id: self.room_id,
            created,
            added,
            removed,
            skipped,
        })
    }
}

// ─── CloseRoom ─────────────────────────────────────────────────────────

#[myko_command(CloseRoomResult)]
pub struct CloseRoom {
    /// Exactly `rally:<id>`.
    pub room_id: RoomId,
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct CloseRoomResult {
    /// Whether the room was there to close; `false` makes a repeat harmless.
    pub closed: bool,
}

impl CommandHandler for CloseRoom {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<Self::Result, CommandError> {
        unreachable!("CloseRoom::execute is server-only");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
        rally_may_manage(&ctx, &sessions, self.as_session.as_ref(), &self.room_id)?;
        let rooms: Vec<Arc<Room>> = ctx.exec_query(GetAllRooms {})?;
        let memberships: Vec<Arc<RoomMember>> = ctx.exec_query(GetAllRoomMembers {})?;
        for member in memberships.iter().filter(|m| m.room_id == self.room_id) {
            ctx.emit_del(&**member)?;
        }
        let room = rooms.iter().find(|r| r.id == self.room_id);
        if let Some(room) = room {
            ctx.emit_del(&**room)?;
        }
        Ok(CloseRoomResult {
            closed: room.is_some(),
        })
    }
}

// ─── Helpers ───────────────────────────────────────────────────────────

/// Whether a room id is a Rally room's.
pub fn is_rally_room(room_id: &str) -> bool {
    room_id
        .get(..RALLY_ROOM_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(RALLY_ROOM_PREFIX))
        && room_id.len() > RALLY_ROOM_PREFIX.len()
}

#[cfg(not(target_arch = "wasm32"))]
fn rally_may_manage(
    ctx: &CommandContext,
    sessions: &[Arc<Session>],
    as_session: Option<&SessionId>,
    room_id: &RoomId,
) -> Result<(), CommandError> {
    let caller = resolve_caller(ctx, sessions, as_session)?;
    let is_rally = caller.kind.as_deref() == Some(SERVICE_KIND)
        && caller.project.as_deref() == Some(RALLY_PROJECT);
    if !is_rally {
        return Err(err(
            ctx,
            "only Rally's service session (kind service, project rally) manages Rally rooms",
        ));
    }
    if !is_rally_room(room_id.0.as_ref()) {
        return Err(err(
            ctx,
            &format!(
                "'{}' isn't a Rally room: its id must start `{RALLY_ROOM_PREFIX}`",
                room_id.0.as_ref()
            ),
        ));
    }
    Ok(())
}

fn err(ctx: &CommandContext, message: &str) -> CommandError {
    CommandError {
        tx: ctx.tx().to_string(),
        command_id: ctx.command_id.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rally_room_id_has_the_prefix_and_something_after_it() {
        assert!(is_rally_room("rally:R-12"));
        assert!(is_rally_room("Rally:0xF"));
        assert!(!is_rally_room("rally:"));
        assert!(!is_rally_room("rally-R-12"));
        assert!(!is_rally_room("project:rally"));
        assert!(!is_rally_room("ra"));
    }
}
