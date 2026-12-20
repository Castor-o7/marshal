//! MAR-165: a session parked on its usage limit. Claude Code runs
//! `StopFailure` instead of Stop when a turn ends on an API error, so no
//! waiter is armed, and a wake that does arrive is queued in a session that
//! won't run it (jade-blenny's findings, 12-20: soaring-oasis and
//! sparkling-pronghorn were each offered mail once, which was never read).
//! The shim's `stop-failure` hook tells the daemon. Until the session runs
//! again, sends say `limited`, the roster's wake says so, and the waiter holds
//! the mail back, unoffered, for the first hook after.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use marshal_entities::{
    GetAllSessions, GetAllWakeWatchers, SendMessage, SendMessageResult, Session, SessionId,
    WakeState,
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

const RECIPIENT: &str = r#"{"session_id":"recipient","cwd":"/work/repo"}"#;

fn sender() -> Session {
    Session {
        id: SessionId(Arc::from("sender")),
        client_id: Some(ClientId(Arc::from("c-sender"))),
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

fn cmd_ctx(ctx: &MykoServerContext) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        Some(Arc::<str>::from("c-sender")),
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

fn send(ctx: &MykoServerContext, body: &str) -> SendMessageResult {
    SendMessage {
        response_required: false,
        to_session_id: SessionId(Arc::from("recipient")),
        body: body.into(),
        as_session: None,
        idempotency_key: None,
    }
    .execute(cmd_ctx(ctx))
    .expect("send to recipient")
}

fn request(target: &str, body: &str) -> String {
    format!(
        "POST {target} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn http_post(addr: SocketAddr, target: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect hook listener");
    s.write_all(request(target, body).as_bytes())
        .expect("write request");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read response");
    resp.split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("")
        .to_string()
}

/// Bring up a daemon context with the real hook listener and a seeded sender.
fn start() -> (MykoServerContext, SocketAddr) {
    let (ctx, addr, stop) = start_stoppable();
    // Never stopped: leak the sender so the listener keeps running.
    Box::leak(Box::new(stop));
    (ctx, addr)
}

fn start_stoppable() -> (
    MykoServerContext,
    SocketAddr,
    tokio::sync::watch::Sender<bool>,
) {
    marshal_entities::link();
    daemon::link();
    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    Box::leak(Box::new(server));
    let event = MEvent::from_item(&sender(), MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event]).expect("seed sender");

    // Bound here and handed to the listener, so no other process can take
    // the port between picking and binding it (MAR-21).
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind hook listener");
    std_listener.set_nonblocking(true).unwrap();
    let addr: SocketAddr = std_listener.local_addr().unwrap();
    let listener_ctx = ctx.clone();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).expect("hook listener");
            let _ =
                daemon::http_listener::serve_until(listener, Arc::new(listener_ctx), stop_rx).await;
        });
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while TcpStream::connect(addr).is_err() {
        assert!(Instant::now() < deadline, "hook listener never came up");
        thread::sleep(Duration::from_millis(25));
    }
    // Register the recipient so sends to it are routable.
    http_post(addr, "/hook/session-register?harness=claude", RECIPIENT);
    (ctx, addr, stop)
}

/// What the shim's `stop-failure` hook posts for the weekly limit seen in
/// chipper-chipmunk's and soaring-oasis's transcripts (MAR-165), the reset
/// read as 12-20 08:00 New York.
const RESETS_AT: i64 = 1_797_771_600_000;

fn stop_failure(addr: SocketAddr, error: &str) {
    let body = serde_json::json!({
        "session_id": "recipient",
        "error": error,
        "error_details": "",
        "last_assistant_message": "You've hit your weekly limit · resets Dec 20, 8am (America/New_York)",
        "until": RESETS_AT,
    });
    http_post(addr, "/hook/stop-failure", &body.to_string());
}

fn recipient(ctx: &MykoServerContext) -> Session {
    let all: Vec<Arc<Session>> = cmd_ctx(ctx).exec_query(GetAllSessions {}).unwrap();
    (*all
        .into_iter()
        .find(|s| s.id.0.as_ref() == "recipient")
        .expect("recipient"))
    .clone()
}

fn wake(ctx: &MykoServerContext) -> WakeState {
    let watchers = cmd_ctx(ctx).exec_query(GetAllWakeWatchers {}).unwrap();
    marshal_entities::wake_state(
        &recipient(ctx),
        &watchers,
        chrono::Utc::now().timestamp_millis(),
    )
}

fn limit(ctx: &MykoServerContext) -> (Option<i64>, Option<i64>) {
    let r = recipient(ctx);
    (r.usage_limited_at, r.usage_limited_until)
}

#[test]
fn a_limited_session_is_said_so_and_its_mail_waits_unoffered_until_it_runs() {
    let (ctx, addr) = start();
    stop_failure(addr, "rate_limit");
    let (since, until) = limit(&ctx);
    assert!(since.is_some(), "marked limited");
    assert_eq!(until, Some(RESETS_AT));
    assert_eq!(wake(&ctx), WakeState::Limited);

    // A send says so.
    let sent = send(&ctx, "seq 1;");
    assert_eq!(sent.recipient_usage_limited_at, since);
    assert_eq!(sent.recipient_usage_limited_until, Some(RESETS_AT));

    // Its waiter doesn't spend a wake on it: the wait ends empty, and the
    // mail isn't offered.
    let held = http_post(addr, "/hook/wait?harness=claude&timeout=2", RECIPIENT);
    assert!(
        !held.contains("seq 1;"),
        "the waiter delivered into a limited session: {held}"
    );
    assert!(daemon::hooks::offered_ids(&Arc::new(ctx.clone()), "recipient").is_empty());

    // A keyed resend that finds the first copy says so too (MAR-166's
    // resend after a lost reply answers from the stored copy).
    let keyed = || {
        SendMessage {
            response_required: false,
            to_session_id: SessionId(Arc::from("recipient")),
            body: "keyed;".into(),
            as_session: None,
            idempotency_key: Some("k-limited".into()),
        }
        .execute(cmd_ctx(&ctx))
        .expect("keyed send")
    };
    let first = keyed();
    let again = keyed();
    assert_eq!(again.message_id, first.message_id);
    assert_eq!(again.recipient_usage_limited_at, since);
    assert_eq!(again.recipient_usage_limited_until, Some(RESETS_AT));

    // A second limit error doesn't move when it started.
    stop_failure(addr, "rate_limit");
    assert_eq!(limit(&ctx).0, since);

    // The session runs again (a Stop after a turn the API answered): the
    // limit clears, and the waiter delivers.
    http_post(addr, "/hook/turn-ended", r#"{"session_id":"recipient"}"#);
    assert_eq!(limit(&ctx), (None, None));
    assert_ne!(wake(&ctx), WakeState::Limited);
    let woke = http_post(addr, "/hook/wait?harness=claude&timeout=5", RECIPIENT);
    assert!(woke.contains("seq 1;"), "{woke}");
}

#[test]
fn the_first_prompt_after_the_limit_clears_it_and_surfaces_the_mail() {
    let (ctx, addr) = start();
    stop_failure(addr, "rate_limit");
    send(&ctx, "seq 2;");
    // The operator types, or Claude Code continues it: a prompt or a tool
    // call reaches the prompt-submit hook.
    let prompt = http_post(addr, "/hook/prompt-submit?harness=claude", RECIPIENT);
    assert!(prompt.contains("seq 2;"), "{prompt}");
    assert_eq!(limit(&ctx), (None, None));
    let sent = send(&ctx, "seq 3;");
    assert_eq!(sent.recipient_usage_limited_at, None);
}

/// A shim registers its session again on every new connection: a daemon
/// restart, a wake from sleep, a reconnect. Its row carries no limit (the
/// daemon owns that), so the registration must not clear it.
#[test]
fn a_shims_registration_doesnt_clear_the_limit() {
    let (ctx, addr) = start();
    stop_failure(addr, "rate_limit");
    let before = limit(&ctx);
    assert!(before.0.is_some());
    let mut row = recipient(&ctx);
    row.usage_limited_at = None;
    row.usage_limited_until = None;
    marshal_entities::RegisterSession { session: row }
        .execute(cmd_ctx(&ctx))
        .expect("re-register");
    assert_eq!(
        limit(&ctx),
        before,
        "the shim's registration cleared the limit"
    );
    assert_eq!(wake(&ctx), WakeState::Limited);
}

#[test]
fn only_a_rate_limit_parks_a_session() {
    let (ctx, addr) = start();
    stop_failure(addr, "server_error");
    assert_eq!(limit(&ctx), (None, None));
    assert_ne!(wake(&ctx), WakeState::Limited);
}
