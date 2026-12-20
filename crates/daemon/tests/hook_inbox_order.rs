//! MAR-148: the inbox is a queue, read in the order it was sent (rugged-gull's
//! M4). A burst of mail comes back oldest first across blocks, ties within a
//! millisecond go by id, and mail already offered (MAR-82) can't hide what
//! came after it.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use marshal_entities::{
    GetAllMessages, Message, MessageId, MessageOffer, MessageOfferId, ReadMessages, SendMessage,
    Session, SessionId,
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
        agent_pid: None,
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
    set_session(&ctx, &session("recipient", None));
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

/// Send `seq 1` … `seq n` as fast as the loop goes, so many share a millisecond.
fn burst(ctx: &MykoServerContext, n: usize) {
    for i in 1..=n {
        SendMessage {
            response_required: false,
            to_session_id: SessionId(Arc::from("recipient")),
            body: format!("seq {i};"),
            as_session: None,
            idempotency_key: None,
        }
        .execute(cmd_ctx(ctx, Some("c-sender")))
        .expect("send");
    }
}

/// The `seq N` numbers in a block, in the order they appear.
fn seqs(body: &str) -> Vec<usize> {
    body.split("seq ")
        .skip(1)
        .filter_map(|rest| rest.split(';').next()?.parse().ok())
        .collect()
}

#[test]
fn a_burst_is_read_oldest_first_across_blocks() {
    let (ctx, addr) = start();
    burst(&ctx, 25);
    let stored: Vec<Arc<Message>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessages {})
        .unwrap();
    let mut by_ms = std::collections::HashMap::<i64, usize>::new();
    for m in &stored {
        *by_ms.entry(m.sent_at).or_default() += 1;
    }
    eprintln!("25 sends in {} distinct milliseconds", by_ms.len());

    let first = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert_eq!(
        seqs(&first),
        (1..=20).collect::<Vec<_>>(),
        "first block: {first}"
    );
    assert!(first.contains("count=\"20\" remaining=\"5\""), "{first}");
    let second = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert_eq!(
        seqs(&second),
        (21..=25).collect::<Vec<_>>(),
        "second block: {second}"
    );
    assert!(!second.contains("remaining="), "{second}");
}

#[test]
fn mail_already_offered_does_not_hide_what_came_after_it() {
    let (ctx, addr) = start();
    burst(&ctx, 25);
    let mut stored: Vec<Arc<Message>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessages {})
        .unwrap();
    stored.sort_by(|a, b| marshal_entities::send_order(a, b));
    // The oldest twenty were handed to the waiter and not yet confirmed.
    let now = chrono::Utc::now().timestamp_millis();
    for m in stored.iter().take(20) {
        let offer = MessageOffer {
            id: MessageOfferId(Arc::from(MessageOffer::make_id(
                m.id.0.as_ref(),
                "recipient",
            ))),
            message_id: MessageId(m.id.0.clone()),
            session_id: SessionId(Arc::from("recipient")),
            offered_at: now,
        };
        let ev = MEvent::from_item(&offer, MEventType::SET, &Uuid::new_v4().to_string());
        ctx.apply_event_batch(vec![ev]).expect("offer");
    }
    let body = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert_eq!(seqs(&body), (21..=25).collect::<Vec<_>>(), "{body}");
    assert!(!body.contains("remaining="), "{body}");
}

#[test]
fn a_history_read_stays_newest_first_and_an_unread_one_keeps_the_oldest() {
    let (ctx, _addr) = start();
    burst(&ctx, 25);
    let read = |unread: bool| {
        ReadMessages {
            room: None,
            from: None,
            to_session: Some(SessionId(Arc::from("recipient"))),
            inbox: false,
            sent: false,
            unread,
            since: None,
            limit: Some(5),
            as_session: Some(SessionId(Arc::from("recipient"))),
        }
        .execute(cmd_ctx(&ctx, None))
        .expect("read")
        .messages
        .iter()
        .map(|m| m.body.clone())
        .collect::<String>()
    };
    assert_eq!(seqs(&read(true)), vec![1, 2, 3, 4, 5]);
    assert_eq!(seqs(&read(false)), vec![25, 24, 23, 22, 21]);
}
