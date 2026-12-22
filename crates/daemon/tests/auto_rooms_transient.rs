//! MAR-101: a short-lived sender (`marshal-shim tell`'s `terminal` session, Rally's `service`
//! session) joins `everyone` only. Before, each send made the daemon create its `op:` and
//! `project:` rooms, and once the sender was deleted the room sweep deleted them again: on Murph,
//! `project:rally` and `op:someone` came and went on every Rally digest.

use std::collections::BTreeSet;
use std::sync::Arc;

use daemon::auto_rooms::DispatchAutoRooms;
use hyphae::{Gettable, Materialize};
use marshal_entities::{Room, RoomMember, Session};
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

fn session(id: &str, kind: Option<&str>) -> Session {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "pid": 0,
        "cwd": "/repo",
        "connectedAt": 100,
        "operator": "someone",
        "project": "rally",
        "kind": kind,
    }))
    .expect("a session")
}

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

fn ids<T: Clone + 'static>(
    ctx: &MykoServerContext,
    entity: &str,
    pick: impl Fn(&T) -> Option<String>,
) -> BTreeSet<String> {
    let Some(store) = ctx.registry.get(entity) else {
        return BTreeSet::new();
    };
    store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, item)| myko::utils::downcast_item::<T>(&item))
        .filter_map(|x| pick(&x))
        .collect()
}

fn rooms_of(ctx: &MykoServerContext, session_id: &str) -> BTreeSet<String> {
    ids::<RoomMember>(ctx, RoomMember::ENTITY_NAME_STATIC, |m| {
        (m.session_id.0.as_ref() == session_id).then(|| m.room_id.0.to_string())
    })
}

fn rooms(ctx: &MykoServerContext) -> BTreeSet<String> {
    ids::<Room>(ctx, Room::ENTITY_NAME_STATIC, |r| Some(r.id.0.to_string()))
}

#[test]
fn a_terminal_or_service_sender_joins_everyone_only() {
    let ctx = setup();
    set_and_dispatch(&ctx, &session("rally-digest@Murph", Some("service")));
    set_and_dispatch(&ctx, &session("tell-1", Some("terminal")));
    let everyone = BTreeSet::from(["everyone".to_owned()]);
    assert_eq!(rooms_of(&ctx, "rally-digest@Murph"), everyone);
    assert_eq!(rooms_of(&ctx, "tell-1"), everyone);
    assert_eq!(
        rooms(&ctx),
        everyone,
        "no op: or project: room is made for them"
    );
}

#[test]
fn an_agent_session_still_gets_its_operator_and_project_rooms() {
    let ctx = setup();
    for kind in [None, Some("interactive")] {
        let id = format!("agent-{kind:?}");
        set_and_dispatch(&ctx, &session(&id, kind));
        assert_eq!(
            rooms_of(&ctx, &id),
            BTreeSet::from([
                "everyone".to_owned(),
                "op:someone".to_owned(),
                "project:rally".to_owned()
            ])
        );
    }
}
