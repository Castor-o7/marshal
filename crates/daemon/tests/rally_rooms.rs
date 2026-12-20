//! MAR-110: Rally's rooms. Rally's service session sets a `rally:` room's
//! members and closes it; nobody else may, and `JoinRoom` can't make one.

use std::sync::Arc;

use marshal_entities::{
    BroadcastMessage, CloseRoom, GetAllRoomMembers, GetAllRooms, JoinRoom, RoomId, Session,
    SessionId, SetRoomMembers, SetRoomMembersResult,
};
use myko::{
    command::{CommandContext, CommandHandler},
    entities::client::ClientId,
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

fn session(id: &str, client_id: Option<&str>) -> Session {
    Session {
        id: SessionId(Arc::from(id)),
        client_id: client_id.map(|c| ClientId(Arc::from(c))),
        agent_id: None,
        pid: 0,
        cwd: "/repo".into(),
        git_branch: None,
        current_task: None,
        session_name: None,
        activity: None,
        activity_at: None,
        kind: None,
        connected_at: 100,
        last_activity_at: None,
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
    }
}

fn set_session(ctx: &MykoServerContext, s: &Session) {
    let ev = MEvent::from_item(s, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![ev]).expect("apply Session SET");
}

fn cmd_ctx(ctx: &MykoServerContext, caller_client_id: Option<&str>) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        caller_client_id.map(Arc::<str>::from),
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    CommandContext::new(
        Arc::<str>::from("BroadcastMessage"),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

fn rally(ctx: &MykoServerContext) {
    let mut s = session("rally-svc", Some("c-rally"));
    s.kind = Some(marshal_entities::SERVICE_KIND.into());
    s.project = Some("rally".into());
    set_session(ctx, &s);
}

fn ids(v: &[&str]) -> Vec<SessionId> {
    v.iter().map(|s| SessionId(Arc::from(*s))).collect()
}

fn set_members(
    ctx: &MykoServerContext,
    caller: &str,
    room: &str,
    members: &[&str],
) -> Result<SetRoomMembersResult, String> {
    SetRoomMembers {
        room_id: RoomId(Arc::from(room)),
        name: "rally 0xF".into(),
        description: None,
        session_ids: ids(members),
        as_session: None,
    }
    .execute(cmd_ctx(ctx, Some(caller)))
    .map_err(|e| e.message)
}

fn members_of(ctx: &MykoServerContext, room: &str) -> Vec<String> {
    let mut v: Vec<String> = cmd_ctx(ctx, None)
        .exec_query(GetAllRoomMembers {})
        .unwrap()
        .iter()
        .filter(|m| m.room_id.0.as_ref() == room)
        .map(|m| m.session_id.0.to_string())
        .collect();
    v.sort();
    v
}

fn rooms(ctx: &MykoServerContext) -> Vec<String> {
    cmd_ctx(ctx, None)
        .exec_query(GetAllRooms {})
        .unwrap()
        .iter()
        .map(|r| r.id.0.to_string())
        .collect()
}

#[test]
fn rally_sets_a_rooms_members_declaratively() {
    let ctx = setup();
    rally(&ctx);
    for id in ["a", "b", "c"] {
        set_session(&ctx, &session(id, Some(&format!("c-{id}"))));
    }

    let first = set_members(&ctx, "c-rally", "rally:0xF", &["a", "b", "ghost", "a"]).unwrap();
    assert!(first.created);
    assert_eq!(
        first.room_id.0.as_ref(),
        "rally:0xF",
        "the id as given, not slugified"
    );
    assert_eq!(first.added, ids(&["a", "b"]));
    assert!(first.removed.is_empty());
    assert_eq!(first.skipped, ids(&["ghost"]));
    assert_eq!(members_of(&ctx, "rally:0xF"), ["a", "b"]);

    let again = set_members(&ctx, "c-rally", "rally:0xF", &["a", "b"]).unwrap();
    assert!(!again.created);
    assert!(
        again.added.is_empty() && again.removed.is_empty(),
        "{again:?}"
    );

    let changed = set_members(&ctx, "c-rally", "rally:0xF", &["b", "c"]).unwrap();
    assert_eq!(changed.added, ids(&["c"]));
    assert_eq!(changed.removed, ids(&["a"]));
    assert_eq!(members_of(&ctx, "rally:0xF"), ["b", "c"]);

    // Rally broadcasts to it without being a member.
    let sent = BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from("rally:0xF")),
        body: "rally opens".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-rally")))
    .unwrap();
    assert_eq!(sent.total, 2);
}

#[test]
fn rally_closes_its_room_and_a_repeat_is_harmless() {
    let ctx = setup();
    rally(&ctx);
    set_session(&ctx, &session("a", Some("c-a")));
    set_members(&ctx, "c-rally", "rally:0xF", &["a"]).unwrap();
    let close = || {
        CloseRoom {
            room_id: RoomId(Arc::from("rally:0xF")),
            as_session: None,
        }
        .execute(cmd_ctx(&ctx, Some("c-rally")))
        .unwrap()
        .closed
    };
    assert!(close());
    assert!(!rooms(&ctx).contains(&"rally:0xF".to_string()));
    assert!(members_of(&ctx, "rally:0xF").is_empty());
    assert!(!close());
}

#[test]
fn only_rally_manages_and_only_rally_rooms() {
    let ctx = setup();
    rally(&ctx);
    set_session(&ctx, &session("agent", Some("c-agent")));
    // An agent, even one in the rally project, isn't Rally's service session.
    let mut lookalike = session("lookalike", Some("c-lookalike"));
    lookalike.project = Some("rally".into());
    set_session(&ctx, &lookalike);
    for caller in ["c-agent", "c-lookalike"] {
        let refused = set_members(&ctx, caller, "rally:0xF", &["agent"]).unwrap_err();
        assert!(
            refused.contains("only Rally's service session"),
            "{refused}"
        );
        let refused = CloseRoom {
            room_id: RoomId(Arc::from("rally:0xF")),
            as_session: None,
        }
        .execute(cmd_ctx(&ctx, Some(caller)))
        .unwrap_err()
        .message;
        assert!(
            refused.contains("only Rally's service session"),
            "{refused}"
        );
    }
    for room in ["everyone", "project:marshal", "design", "rally:"] {
        let refused = set_members(&ctx, "c-rally", room, &["agent"]).unwrap_err();
        assert!(refused.contains("isn't a Rally room"), "{room}: {refused}");
    }
    assert!(!rooms(&ctx).iter().any(|r| r.starts_with("rally:")));
}

#[test]
fn join_room_cannot_make_a_rally_room() {
    let ctx = setup();
    set_session(&ctx, &session("agent", Some("c-agent")));
    let refused = JoinRoom {
        name: "rally:0xF".into(),
        description: None,
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-agent")))
    .unwrap_err()
    .message;
    assert!(refused.contains("reserved"), "{refused}");
}
