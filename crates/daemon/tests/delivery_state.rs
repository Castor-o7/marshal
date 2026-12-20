//! MAR-149: a send says how its message reaches the recipient, and the
//! sender's view tells "handed over" from "seen" (rugged-gull's M5, M6).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use marshal_entities::{
    ACK_OFFERED, AckMessages, ReadMessages, SendMessage, SendMessageResult, Session, SessionId,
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

/// Raw HTTP/1.1 POST (the listener replies `Connection: close`); returns the
/// response body.
fn http_post(addr: SocketAddr, target: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect hook listener");
    let req = format!(
        "POST {target} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).expect("write request");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read response");
    resp.split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("")
        .to_string()
}

fn wait_listening(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("hook listener never came up on {addr}");
}

fn start() -> (MykoServerContext, SocketAddr) {
    marshal_entities::link();
    daemon::link();
    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    Box::leak(Box::new(server));
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_session(&ctx, &session("busy", None));
    set_session(&ctx, &session("quiet", None));
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind hook listener");
    std_listener.set_nonblocking(true).unwrap();
    let addr: SocketAddr = std_listener.local_addr().unwrap();
    let listener_ctx = ctx.clone();
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).expect("hook listener");
            let (_running, stopping) = tokio::sync::watch::channel(false);
            let _ = daemon::http_listener::serve_until(listener, Arc::new(listener_ctx), stopping)
                .await;
        });
    });
    wait_listening(addr);
    (ctx, addr)
}

fn send(ctx: &MykoServerContext, to: &str, body: &str) -> SendMessageResult {
    SendMessage {
        response_required: false,
        to_session_id: SessionId(Arc::from(to)),
        body: body.into(),
        as_session: None,
        idempotency_key: None,
    }
    .execute(cmd_ctx(ctx, Some("c-sender")))
    .expect("send")
}

#[test]
fn a_send_carries_when_the_recipients_hooks_last_read_its_mail() {
    let (ctx, addr) = start();
    // The busy session's hook reads its (empty) inbox: it's heard.
    let before = chrono::Utc::now().timestamp_millis();
    http_post(addr, "/hook/prompt-submit", r#"{"session_id":"busy"}"#);
    let busy = send(&ctx, "busy", "to the busy one");
    let heard = busy
        .recipient_heard_at
        .expect("a heard recipient's send carries the time");
    assert!(
        heard >= before && heard <= busy.sent_at,
        "{heard} not in [{before}, {}]",
        busy.sent_at
    );
    // Nothing has read the quiet session's mail.
    let quiet = send(&ctx, "quiet", "to the quiet one");
    assert_eq!(quiet.recipient_heard_at, None);
}

#[test]
fn the_sender_sees_offered_then_read() {
    let (ctx, _addr) = start();
    let sent = send(&ctx, "busy", "handed over, then seen");
    let status = || {
        let view = ReadMessages {
            room: None,
            from: None,
            to_session: None,
            inbox: false,
            sent: true,
            unread: false,
            since: None,
            limit: None,
            as_session: Some(SessionId(Arc::from("sender"))),
        }
        .execute(cmd_ctx(&ctx, None))
        .expect("read sent")
        .messages
        .into_iter()
        .find(|m| m.message_id == sent.message_id)
        .expect("the sent message")
        .recipient
        .expect("a sender's view has the recipient's status");
        (view.offered, view.read)
    };
    assert_eq!(status(), (false, false), "stored, nothing more");
    let ack = |phase: Option<&str>| {
        AckMessages {
            message_ids: vec![sent.message_id.clone()],
            as_session: Some(SessionId(Arc::from("busy"))),
            phase: phase.map(str::to_owned),
        }
        .execute(cmd_ctx(&ctx, None))
        .expect("ack");
    };
    ack(Some(ACK_OFFERED));
    assert_eq!(
        status(),
        (true, false),
        "handed to its waiter, not yet seen"
    );
    ack(None);
    assert_eq!(status(), (false, true), "seen");
}
