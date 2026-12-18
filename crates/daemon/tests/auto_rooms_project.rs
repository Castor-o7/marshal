//! MAR-153: `project` follows the agent's live cwd, so a session whose project changes leaves its
//! old `project:` room, and the membership sweep takes a live session out of project rooms it
//! joined before (existing rows the saga hasn't seen change). Runs `DispatchAutoRooms` against an
//! in-memory daemon cell, as the saga does on each Session SET.

use std::collections::BTreeSet;
use std::sync::Arc;

use daemon::auto_rooms::DispatchAutoRooms;
use hyphae::{Gettable, Materialize};
use marshal_entities::{RoomMember, Session};
use myko::{
    command::{CommandContext, CommandHandler},
    core::item::Eventable,
    request::RequestContext,
    server::{MykoServerContext, Persister},
    wire::{MEvent, MEventType},
};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

fn setup() -> MykoServerContext {
    marshal_entities::link();
    daemon::link();
    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    Box::leak(Box::new(server));
    ctx
}

/// Built from JSON so only the fields this test cares about are named.
fn session(id: &str, project: Option<&str>) -> Session {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "pid": 0,
        "cwd": "/repo",
        "connectedAt": 100,
        "operator": "josh",
        "project": project,
    }))
    .expect("a session")
}

/// SETs the session, then runs the auto-rooms command for it, as the saga would.
fn set_and_dispatch(ctx: &MykoServerContext, s: &Session) {
    let event = MEvent::from_item(s, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply Session SET");
    let request = RequestContext::internal(
        Uuid::new_v4().to_string().into(),
        ctx.host_id,
        "auto-rooms-test",
    );
    let command = CommandContext::new(
        Arc::from("DispatchAutoRooms"),
        Arc::new(request),
        Arc::new(ctx.clone()),
    );
    DispatchAutoRooms {
        session_id: s.id.0.as_ref().to_string(),
    }
    .execute(command)
    .expect("auto rooms");
}

/// The rooms `session_id` is a member of.
fn rooms_of(ctx: &MykoServerContext, session_id: &str) -> BTreeSet<String> {
    let Some(store) = ctx.registry.get(RoomMember::ENTITY_NAME_STATIC) else {
        return BTreeSet::new();
    };
    store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, item)| myko::utils::downcast_item::<RoomMember>(&item))
        .filter(|m| m.session_id.0.as_ref() == session_id)
        .map(|m| m.room_id.0.to_string())
        .collect()
}

/// Puts `session_id` in `room` directly, as a row from before MAR-153 would be.
fn join_directly(ctx: &MykoServerContext, room: &str, session_id: &str) {
    use marshal_entities::{AutoSource, Room, RoomId, RoomKind, RoomMemberId};
    let basename = room.strip_prefix("project:").expect("a project room");
    let room_row = Room {
        id: RoomId(Arc::from(room)),
        name: room.to_owned(),
        description: None,
        kind: RoomKind::Auto {
            source: AutoSource::Project {
                basename: basename.to_owned(),
            },
        },
        created_at: 100,
    };
    let member = RoomMember {
        id: RoomMemberId(Arc::from(RoomMember::make_id(room, session_id).as_str())),
        room_id: RoomId(Arc::from(room)),
        session_id: marshal_entities::SessionId(Arc::from(session_id)),
        joined_at: 100,
    };
    ctx.apply_event_batch(vec![
        MEvent::from_item(&room_row, MEventType::SET, &Uuid::new_v4().to_string()),
        MEvent::from_item(&member, MEventType::SET, &Uuid::new_v4().to_string()),
    ])
    .expect("apply room and member");
}

#[test]
fn a_session_whose_project_changes_is_only_in_its_current_project_room() {
    let ctx = setup();
    set_and_dispatch(&ctx, &session("s", Some("rally")));
    set_and_dispatch(&ctx, &session("other", Some("rally")));
    assert_eq!(
        rooms_of(&ctx, "s"),
        BTreeSet::from([
            "everyone".to_owned(),
            "op:josh".to_owned(),
            "project:rally".to_owned()
        ])
    );

    // The agent moved to another repository: the session moves rooms.
    set_and_dispatch(&ctx, &session("s", Some("marshal")));
    assert_eq!(
        rooms_of(&ctx, "s"),
        BTreeSet::from([
            "everyone".to_owned(),
            "op:josh".to_owned(),
            "project:marshal".to_owned()
        ])
    );
    // Another session still in the old repository keeps its room.
    assert!(rooms_of(&ctx, "other").contains("project:rally"));

    // Out of any repository: no project room at all.
    set_and_dispatch(&ctx, &session("s", None));
    assert_eq!(
        rooms_of(&ctx, "s"),
        BTreeSet::from(["everyone".to_owned(), "op:josh".to_owned()])
    );
}

#[test]
fn the_sweep_takes_a_live_session_out_of_project_rooms_it_joined_before() {
    let ctx = setup();
    set_and_dispatch(&ctx, &session("s", Some("marshal")));
    // Rooms it joined from earlier worktrees, before sessions left them.
    join_directly(&ctx, "project:marshal-chipper-agentpid", "s");
    join_directly(&ctx, "project:rally-chipper-wglocal", "s");
    // Another session's room, in the project it's really in, is left alone.
    set_and_dispatch(&ctx, &session("other", Some("rally-chipper-wglocal")));
    assert!(rooms_of(&ctx, "s").contains("project:rally-chipper-wglocal"));

    daemon::cleanup::sweep_memberships(&ctx);
    assert_eq!(
        rooms_of(&ctx, "s"),
        BTreeSet::from([
            "everyone".to_owned(),
            "op:josh".to_owned(),
            "project:marshal".to_owned()
        ])
    );
    assert!(rooms_of(&ctx, "other").contains("project:rally-chipper-wglocal"));
}

/// The shim's `SetSessionProject` (MAR-153) changes the row under the Session lock, and the room
/// follows on the saga's next run; for an unknown session it's refused.
#[test]
fn set_session_project_moves_the_row_and_its_room() {
    let ctx = setup();
    set_and_dispatch(&ctx, &session("s", Some("rally")));
    let command = |name: &str| {
        let request = RequestContext::internal(
            Uuid::new_v4().to_string().into(),
            ctx.host_id,
            "auto-rooms-test",
        );
        CommandContext::new(Arc::from(name), Arc::new(request), Arc::new(ctx.clone()))
    };
    marshal_entities::SetSessionProject {
        id: marshal_entities::SessionId(Arc::from("s")),
        project: Some(Arc::from("marshal")),
    }
    .execute(command("SetSessionProject"))
    .expect("set project");
    DispatchAutoRooms {
        session_id: "s".into(),
    }
    .execute(command("DispatchAutoRooms"))
    .expect("auto rooms");
    assert!(rooms_of(&ctx, "s").contains("project:marshal"));
    assert!(!rooms_of(&ctx, "s").contains("project:rally"));

    let refused = marshal_entities::SetSessionProject {
        id: marshal_entities::SessionId(Arc::from("nobody")),
        project: Some(Arc::from("marshal")),
    }
    .execute(command("SetSessionProject"));
    assert!(refused.is_err());
}
