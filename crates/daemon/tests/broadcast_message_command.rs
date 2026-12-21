//! Integration tests for the `BroadcastMessage` command.
//!
//! A broadcast is delivered AMBIENTLY — one `Message` addressed to the room,
//! membership accounting only, no live push into members' turns. The one
//! exception is the `@mention` escape hatch: naming a peer `@<handle>` in the
//! body is an opt-in directed ping, delivered as a real DIRECT message
//! (persisted `to_session_id`, best-effort live push) so it's never missed —
//! even for a peer who isn't a member of the room.

use std::sync::Arc;

use hyphae::{Gettable, Materialize};
use marshal_entities::{
    AutoSource, BroadcastMessage, Message, Room, RoomId, RoomKind, RoomMember, RoomMemberId,
    Session, SessionId,
};
use myko::{
    command::{CommandContext, CommandHandler},
    core::item::Eventable,
    entities::client::ClientId,
    request::RequestContext,
    server::{MykoServerContext, Persister},
    utils::downcast_item,
    wire::{MEvent, MEventType},
};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

fn assert_uuid_v7(value: &str) {
    let id = Uuid::parse_str(value).expect("message id is a UUID");
    assert_eq!(id.get_version_num(), 7);
}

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

fn set_room(ctx: &MykoServerContext, id: &str) {
    let room = Room {
        id: RoomId(Arc::from(id)),
        name: id.to_string(),
        description: None,
        kind: RoomKind::Auto {
            source: AutoSource::Everyone,
        },
        created_at: 0,
    };
    let ev = MEvent::from_item(&room, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![ev]).expect("apply Room SET");
}

fn set_member(ctx: &MykoServerContext, room: &str, sess: &str) {
    let m = RoomMember {
        id: RoomMemberId(Arc::from(RoomMember::make_id(room, sess).as_str())),
        room_id: RoomId(Arc::from(room)),
        session_id: SessionId(Arc::from(sess)),
        joined_at: 0,
    };
    let ev = MEvent::from_item(&m, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![ev])
        .expect("apply RoomMember SET");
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

fn messages(ctx: &MykoServerContext) -> Vec<Message> {
    ctx.registry
        .get(Message::ENTITY_NAME_STATIC)
        .map(|s| {
            s.entries()
                .materialize()
                .get()
                .into_iter()
                .filter_map(|(_, it)| downcast_item::<Message>(&it))
                .collect()
        })
        .unwrap_or_default()
}

/// A room with `sender` + one other member, so the broadcast has a recipient.
fn room_with_two(ctx: &MykoServerContext) {
    set_session(ctx, &session("sender", Some("c-sender")));
    set_session(ctx, &session("peer", Some("c-peer")));
    set_room(ctx, "everyone");
    set_member(ctx, "everyone", "sender");
    set_member(ctx, "everyone", "peer");
}

#[test]
fn plain_broadcast_persists_one_ambient_room_message() {
    let ctx = setup();
    room_with_two(&ctx);

    let res = BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from("everyone")),
        body: "deploy starting".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("broadcast ok");

    assert_uuid_v7(res.message_id.0.as_ref());
    assert!(res.mentioned.is_empty(), "no @mentions → no directed pings");
    let msgs = messages(&ctx);
    assert_eq!(msgs.len(), 1, "only the ambient room message");
    assert_eq!(msgs[0].to_room_id, Some(RoomId(Arc::from("everyone"))));
    assert!(
        msgs[0].to_session_id.is_none(),
        "room message, not directed"
    );
}

#[test]
fn mention_delivers_a_direct_ping_to_the_named_member() {
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_session(&ctx, &session("alice", Some("c-alice")));
    set_room(&ctx, "everyone");
    set_member(&ctx, "everyone", "sender");
    set_member(&ctx, "everyone", "alice");

    let alice_nick = marshal_entities::nickname("alice");
    let res = BroadcastMessage {
        response_required: true,
        to_room_id: RoomId(Arc::from("everyone")),
        body: format!("heads up @{alice_nick}, redeploying"),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("broadcast ok");

    assert_eq!(res.mentioned, vec![SessionId(Arc::from("alice"))]);
    let msgs = messages(&ctx);
    assert!(msgs.iter().all(|message| message.response_required));
    assert_eq!(msgs.len(), 2, "ambient room message + one direct ping");
    let direct = msgs
        .iter()
        .find(|m| m.to_session_id.is_some())
        .expect("a direct ping exists");
    assert_eq!(direct.to_session_id, Some(SessionId(Arc::from("alice"))));
    assert_uuid_v7(direct.id.0.as_ref());
    assert!(
        direct.body.starts_with("[@mention in"),
        "carries room context"
    );
    assert!(
        direct.body.contains("redeploying"),
        "carries the broadcast body"
    );
}

#[test]
fn mention_reaches_a_peer_who_is_not_a_room_member() {
    let ctx = setup();
    room_with_two(&ctx);
    // A session that is NOT a member of `everyone`.
    set_session(&ctx, &session("outsider", Some("c-out")));

    let out_nick = marshal_entities::nickname("outsider");
    let res = BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from("everyone")),
        body: format!("@{out_nick} can you take a look"),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("broadcast ok");

    assert_eq!(
        res.mentioned,
        vec![SessionId(Arc::from("outsider"))],
        "a mention reaches across rooms — membership isn't required",
    );
    let direct = messages(&ctx)
        .into_iter()
        .find(|m| m.to_session_id.is_some())
        .expect("direct ping to the outsider");
    assert_eq!(direct.to_session_id, Some(SessionId(Arc::from("outsider"))));
}

#[test]
fn operator_mention_routes_to_the_humans_agent() {
    let ctx = setup();
    room_with_two(&ctx);
    // Max's agent — not a room member; addressed by operator identity.
    let mut maxs = session("max-agent", Some("c-max"));
    maxs.operator = Some("max@lucid.rocks".into());
    set_session(&ctx, &maxs);

    let res = BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from("everyone")),
        body: "@max@lucid.rocks need a call on the redeploy".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("broadcast ok");

    assert_eq!(
        res.mentioned,
        vec![SessionId(Arc::from("max-agent"))],
        "human-via-agent mention routes to the operator's agent",
    );
}

#[test]
fn self_mention_is_ignored() {
    let ctx = setup();
    room_with_two(&ctx);

    let sender_nick = marshal_entities::nickname("sender");
    let res = BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from("everyone")),
        body: format!("note to self @{sender_nick}"),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("broadcast ok");

    assert!(res.mentioned.is_empty(), "the sender never pings itself");
    assert_eq!(messages(&ctx).len(), 1, "only the ambient room message");
}

/// MAR-19, from MUS-58: a member whose session has just been reaped, before the sweeper has removed its
/// membership, isn't counted, and isn't reported as a failure either.
#[test]
fn a_member_reaped_during_a_broadcast_is_not_counted() {
    let ctx = setup();
    room_with_two(&ctx);
    // A membership left behind by a session that's no longer on the roster.
    set_member(&ctx, "everyone", "reaped");

    let res = BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from("everyone")),
        body: "takeover".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("broadcast ok");

    assert_eq!(res.total, 1, "only the live member counts");
    assert!(res.failed.is_empty(), "{:?}", res.failed);
    assert_eq!(res.delivered.len(), 1);
    assert_eq!(res.delivered[0].session_id.0.as_ref(), "peer");
}

#[test]
fn a_room_whose_other_members_have_all_left_has_no_one_to_broadcast_to() {
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_room(&ctx, "everyone");
    set_member(&ctx, "everyone", "sender");
    set_member(&ctx, "everyone", "reaped");

    let err = BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from("everyone")),
        body: "anyone?".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect_err("no live recipient");
    assert!(
        err.message.contains("no other members on the roster"),
        "{}",
        err.message
    );
    assert!(messages(&ctx).is_empty(), "nothing is stored");
}

// ── MAR-108: a broadcast wakes and reaches members like a DM ──────────────

/// `sender` and `peer` in `project:x`, a room whose broadcasts wake.
fn project_room_with_two(ctx: &MykoServerContext) {
    room_with_two(ctx);
    set_room(ctx, "project:x");
    set_member(ctx, "project:x", "sender");
    set_member(ctx, "project:x", "peer");
}

fn broadcast(ctx: &MykoServerContext, body: &str) -> marshal_entities::MessageId {
    broadcast_to(ctx, "project:x", body)
}

fn broadcast_to(ctx: &MykoServerContext, room: &str, body: &str) -> marshal_entities::MessageId {
    BroadcastMessage {
        response_required: false,
        to_room_id: RoomId(Arc::from(room)),
        body: body.into(),
        as_session: None,
    }
    .execute(cmd_ctx(ctx, Some("c-sender")))
    .expect("broadcast ok")
    .message_id
}

/// What a parked session's `/hook/wait` poll returns now, acked as the
/// listener would after writing it.
fn wait_poll(ctx: &MykoServerContext, sid: &str) -> Option<String> {
    let outcome = daemon::hooks::poll_wait(&cmd_ctx(ctx, None), sid)?;
    if let Some((session, ids)) = outcome.deferred_ack {
        daemon::hooks::ack_surfaced(&Arc::new(ctx.clone()), &session, ids);
    }
    Some(outcome.body)
}

#[test]
fn a_broadcast_wakes_a_parked_member_once_and_names_its_room() {
    let ctx = setup();
    project_room_with_two(&ctx);
    assert_eq!(wait_poll(&ctx, "peer"), None, "nothing to wake on yet");

    let id = broadcast(&ctx, "deploy starting");
    let woke = wait_poll(&ctx, "peer").expect("the broadcast wakes the member");
    assert!(woke.contains("deploy starting"), "{woke}");
    assert!(woke.contains(id.0.as_ref()), "{woke}");
    assert!(woke.contains(" to room project:x "), "{woke}");
    assert_eq!(wait_poll(&ctx, "peer"), None, "acked, so it wakes once");
}

#[test]
fn the_sender_is_not_woken_by_its_own_broadcast() {
    let ctx = setup();
    project_room_with_two(&ctx);
    broadcast(&ctx, "deploy starting");
    assert_eq!(wait_poll(&ctx, "sender"), None);
}

#[test]
fn a_mentioned_member_gets_the_ping_and_not_the_broadcast_too() {
    let ctx = setup();
    project_room_with_two(&ctx);
    // No client, so the ping isn't pushed live and waits in the inbox.
    set_session(&ctx, &session("peer", None));
    let nick = marshal_entities::nickname("peer");
    let id = broadcast(&ctx, &format!("@{nick} please look"));
    let body = wait_poll(&ctx, "peer").expect("the ping wakes the member");
    assert!(body.contains("[@mention in"), "{body}");
    assert!(
        !body.contains(id.0.as_ref()),
        "the room copy showed too: {body}"
    );
    assert_eq!(wait_poll(&ctx, "peer"), None);
}

#[test]
fn a_stale_broadcast_does_not_wake_anyone() {
    let ctx = setup();
    project_room_with_two(&ctx);
    let old = chrono::Utc::now().timestamp_millis() - daemon::hooks::ROOM_MAIL_WINDOW_MS - 1_000;
    let m = Message {
        response_required: false,
        id: marshal_entities::MessageId(Arc::from(Uuid::now_v7().to_string())),
        from_session_id: SessionId(Arc::from("sender")),
        to_session_id: None,
        to_room_id: Some(RoomId(Arc::from("project:x"))),
        to_operator: None,
        body: "an hour ago".into(),
        sent_at: old,
        from_kind: None,
        from_machine: None,
        seq: None,
    };
    let event = MEvent::from_item(&m, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply Message SET");
    assert_eq!(wait_poll(&ctx, "peer"), None);
}

#[test]
fn a_broadcast_to_everyone_stays_ambient() {
    let ctx = setup();
    project_room_with_two(&ctx);
    broadcast_to(&ctx, "everyone", "for the record");
    assert_eq!(wait_poll(&ctx, "peer"), None, "everyone doesn't wake");
}

// MAR-134: room mail a member couldn't hear surfaces once, back to when it was
// last heard, never more than a day back.

const HOUR_MS: i64 = 60 * 60 * 1000;

/// A `project:x` broadcast from `sender`, sent `age_ms` ago.
fn broadcast_aged(ctx: &MykoServerContext, age_ms: i64, body: &str) -> marshal_entities::MessageId {
    let id = marshal_entities::MessageId(Arc::from(Uuid::now_v7().to_string()));
    let m = Message {
        response_required: false,
        id: id.clone(),
        from_session_id: SessionId(Arc::from("sender")),
        to_session_id: None,
        to_room_id: Some(RoomId(Arc::from("project:x"))),
        to_operator: None,
        body: body.into(),
        sent_at: chrono::Utc::now().timestamp_millis() - age_ms,
        from_kind: None,
        from_machine: None,
        seq: None,
    };
    let event = MEvent::from_item(&m, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply Message SET");
    id
}

/// `peer`, last heard `ago_ms` ago.
fn peer_heard(ctx: &MykoServerContext, ago_ms: i64) {
    set_session(
        ctx,
        &Session {
            last_heard_at: Some(chrono::Utc::now().timestamp_millis() - ago_ms),
            ..session("peer", Some("c-peer"))
        },
    );
}

fn last_heard_at(ctx: &MykoServerContext, sid: &str) -> Option<i64> {
    ctx.registry
        .get(Session::ENTITY_NAME_STATIC)?
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, it)| downcast_item::<Session>(&it))
        .find(|s| s.id.0.as_ref() == sid)?
        .last_heard_at
}

#[test]
fn a_member_deaf_for_three_hours_gets_a_two_hour_old_broadcast_once() {
    let ctx = setup();
    project_room_with_two(&ctx);
    peer_heard(&ctx, 3 * HOUR_MS);
    let id = broadcast_aged(&ctx, 2 * HOUR_MS, "sent while you were deaf");
    let body = wait_poll(&ctx, "peer").expect("the missed broadcast surfaces");
    assert!(body.contains(id.0.as_ref()), "{body}");
    assert_eq!(wait_poll(&ctx, "peer"), None, "it surfaces once");
}

#[test]
fn a_member_that_has_been_hearing_does_not_get_a_two_hour_old_broadcast() {
    let ctx = setup();
    project_room_with_two(&ctx);
    peer_heard(&ctx, 60_000);
    broadcast_aged(&ctx, 2 * HOUR_MS, "it heard this hour; this is stale");
    assert_eq!(wait_poll(&ctx, "peer"), None);
}

#[test]
fn room_mail_older_than_a_day_never_surfaces() {
    let ctx = setup();
    project_room_with_two(&ctx);
    peer_heard(&ctx, 30 * HOUR_MS);
    let old = broadcast_aged(&ctx, 25 * HOUR_MS, "older than a day");
    let recent = broadcast_aged(&ctx, 23 * HOUR_MS, "within the day");
    let body = wait_poll(&ctx, "peer").expect("the day's mail surfaces");
    assert!(body.contains(recent.0.as_ref()), "{body}");
    assert!(!body.contains(old.0.as_ref()), "{body}");
}

#[test]
fn a_session_never_heard_gets_the_plain_hour() {
    let ctx = setup();
    project_room_with_two(&ctx);
    assert_eq!(last_heard_at(&ctx, "peer"), None);
    let stale = broadcast_aged(&ctx, 2 * HOUR_MS, "before the hour");
    let fresh = broadcast_aged(&ctx, HOUR_MS / 2, "within the hour");
    let body = wait_poll(&ctx, "peer").expect("the hour's mail surfaces");
    assert!(body.contains(fresh.0.as_ref()), "{body}");
    assert!(!body.contains(stale.0.as_ref()), "{body}");
}

#[test]
fn mail_offered_and_never_confirmed_is_not_reached_by_the_wider_window() {
    // MAR-82: an offer stands 6 h, then the message is offered again only if
    // the window still holds it. The wider window must not: offering mail
    // stamps last_heard_at with the read's time, after the message was sent.
    let ctx = setup();
    project_room_with_two(&ctx);
    peer_heard(&ctx, 3 * HOUR_MS);
    let id = broadcast_aged(&ctx, 2 * HOUR_MS, "offered, never confirmed");
    let before = chrono::Utc::now().timestamp_millis();
    let offered = daemon::hooks::poll_wait(&cmd_ctx(&ctx, None), "peer")
        .expect("the missed broadcast is offered");
    assert!(offered.body.contains(id.0.as_ref()));
    // No ack: the agent never confirmed it.
    let heard = last_heard_at(&ctx, "peer").expect("offering stamps last_heard_at");
    assert!(heard >= before, "stamped {heard}, read at {before}");
    let sent = before - 2 * HOUR_MS;
    // Long after the offer and the lease lapsed, the session still deaf since.
    let later = heard + 7 * HOUR_MS;
    assert!(
        marshal_entities::room_mail_since(later, Some(heard)) > sent,
        "the window reaches the offered message again"
    );
}

#[test]
fn a_whole_row_registration_keeps_last_heard_at() {
    let ctx = setup();
    project_room_with_two(&ctx);
    peer_heard(&ctx, HOUR_MS);
    let kept = last_heard_at(&ctx, "peer");
    marshal_entities::update_registered_session(
        &cmd_ctx(&ctx, None),
        &SessionId(Arc::from("peer")),
        |_| session("peer", Some("c-peer")),
    )
    .expect("register");
    assert_eq!(last_heard_at(&ctx, "peer"), kept);
}

#[test]
fn offering_mail_stamps_last_heard_at_even_within_the_minute() {
    // The once-a-minute throttle is for reads that offer nothing; an offer
    // always stamps, or a waiter's lapsed offer could fall inside the window.
    let ctx = setup();
    project_room_with_two(&ctx);
    peer_heard(&ctx, 30_000);
    let before = chrono::Utc::now().timestamp_millis();
    broadcast_aged(&ctx, 0, "just now");
    let offered = daemon::hooks::poll_wait(&cmd_ctx(&ctx, None), "peer");
    assert!(offered.is_some());
    assert!(last_heard_at(&ctx, "peer").is_some_and(|h| h >= before));
}
