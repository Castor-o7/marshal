//! MAR-124: a retry of a keyed send that was accepted is answered as that send,
//! before the rate limit is consulted, so configured limits never refuse it.
//! Its own binary: the allowances are installed once per process.

use std::sync::Arc;

use hyphae::{Gettable, Materialize};
use marshal_entities::{Message, SendMessage, Session, SessionId};
use myko::{
    command::{CommandContext, CommandHandler},
    core::item::Eventable,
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
    let server: &'static MykoServer = Box::leak(Box::new(server));
    let _ = server;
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
    let event = MEvent::from_item(s, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply Session SET");
}

/// Build a CommandContext as if the WS server had just dispatched a
/// command from the given client connection (`None` = no connection
/// identity, the HTTP-MCP / hook path).
fn cmd_ctx(ctx: &MykoServerContext, caller_client_id: Option<&str>) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        caller_client_id.map(Arc::<str>::from),
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    CommandContext::new(
        Arc::<str>::from("SendMessage"),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

fn message_count(ctx: &MykoServerContext) -> usize {
    ctx.registry
        .get(Message::ENTITY_NAME_STATIC)
        .map(|store| store.entries().materialize().get().len())
        .unwrap_or(0)
}

fn send(key: Option<&str>, body: &str) -> SendMessage {
    SendMessage {
        response_required: false,
        to_session_id: SessionId(Arc::from("recipient")),
        body: body.into(),
        as_session: None,
        idempotency_key: key.map(str::to_owned),
    }
}

#[test]
fn a_retry_of_an_accepted_send_is_never_rate_refused() {
    // One message, then one a minute: the first send spends the whole allowance.
    marshal_entities::rate::install(marshal_entities::rate::Config {
        session: marshal_entities::rate::Allowance::parse("1/1"),
        machine: None,
    });
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_session(&ctx, &session("recipient", None));

    let first = send(Some("k1"), "hi")
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect("the first send is within the allowance");

    // The retry (its reply was lost, say) finds the stored send, whatever the bucket holds.
    for _ in 0..3 {
        let retry = send(Some("k1"), "hi")
            .execute(cmd_ctx(&ctx, Some("c-sender")))
            .expect("a retry of an accepted send is not refused");
        assert_eq!(retry.message_id, first.message_id);
    }
    assert_eq!(message_count(&ctx), 1, "the retries stored nothing");

    // The limit is in force: a new send, keyed or not, is refused.
    let refused = send(Some("k2"), "another")
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect_err("a new keyed send is over the allowance");
    assert!(
        refused
            .message
            .contains("too many messages from this session"),
        "{}",
        refused.message
    );
    send(None, "unkeyed")
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect_err("an unkeyed send is over the allowance");
    assert_eq!(message_count(&ctx), 1);
}
