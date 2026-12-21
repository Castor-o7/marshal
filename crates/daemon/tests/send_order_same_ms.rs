//! MAR-162: messages sent in the same millisecond read back in the order they
//! were sent. MAR-148 ordered the inbox by `(sent_at, id)`, but every send
//! through the shim carries an idempotency key, and a keyed send's id is
//! derived from the key (UUIDv5), so within one millisecond the order was
//! the ids' hash order (rugged-gull saw 3, 5, 4, 6 in a mixed-version run).
//! The daemon now stamps a send sequence on each message, used as the
//! tie-break. The clock is fixed here, so every send shares one millisecond;
//! this binary is the only one that fixes it.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use marshal_entities::{
    GetAllMessages, Message, MessageId, ReadMessages, SendMessage, Session, SessionId,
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

const FIXED_MS: i64 = 1_797_000_000_000;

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

/// `n` keyed sends, as the shim makes them (a fresh key each), all in the
/// fixed millisecond.
fn keyed_burst(ctx: &MykoServerContext, n: usize) {
    for i in 1..=n {
        SendMessage {
            response_required: false,
            to_session_id: SessionId(Arc::from("recipient")),
            body: format!("seq {i};"),
            as_session: None,
            idempotency_key: Some(Uuid::new_v4().to_string()),
        }
        .execute(cmd_ctx(ctx, Some("c-sender")))
        .expect("send");
    }
}

fn seqs(body: &str) -> Vec<usize> {
    body.split("seq ")
        .skip(1)
        .filter_map(|rest| rest.split(';').next()?.parse().ok())
        .collect()
}

fn read(ctx: &MykoServerContext, unread: bool) -> Vec<usize> {
    let result = ReadMessages {
        room: None,
        from: None,
        to_session: Some(SessionId(Arc::from("recipient"))),
        inbox: false,
        sent: false,
        unread,
        since: None,
        limit: Some(100),
        as_session: Some(SessionId(Arc::from("recipient"))),
    }
    .execute(cmd_ctx(ctx, None))
    .expect("read");
    result.messages.iter().flat_map(|m| seqs(&m.body)).collect()
}

#[test]
fn a_keyed_burst_in_one_millisecond_reads_back_in_send_order() {
    marshal_entities::fix_message_clock(Some(FIXED_MS));
    let (ctx, addr) = start();
    keyed_burst(&ctx, 30);

    let stored: Vec<Arc<Message>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessages {})
        .unwrap();
    assert_eq!(stored.len(), 30);
    assert!(
        stored.iter().all(|m| m.sent_at == FIXED_MS),
        "one millisecond"
    );
    // Their ids alone don't give the send order: that's the bug.
    let mut by_id = stored.clone();
    by_id.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    let id_order: Vec<usize> = by_id.iter().flat_map(|m| seqs(&m.body)).collect();
    assert_ne!(
        id_order,
        (1..=30).collect::<Vec<_>>(),
        "keyed ids happened to sort in order"
    );

    // The unread inbox reads oldest first, the history newest first, and the
    // hook inbox delivers the first 20, then the rest, all in send order.
    assert_eq!(
        read(&ctx, true),
        (1..=30).collect::<Vec<_>>(),
        "unread read"
    );
    assert_eq!(
        read(&ctx, false),
        (1..=30).rev().collect::<Vec<_>>(),
        "history read"
    );
    let first = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert_eq!(
        seqs(&first),
        (1..=20).collect::<Vec<_>>(),
        "first block: {first}"
    );
    let second = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert_eq!(
        seqs(&second),
        (21..=30).collect::<Vec<_>>(),
        "second block: {second}"
    );
}

#[test]
fn the_send_sequence_increases_and_an_older_row_without_one_still_sorts() {
    let a = marshal_entities::next_send_seq();
    let b = marshal_entities::next_send_seq();
    assert!(b > a);
    // A row from a daemon before MAR-162 has no seq: it reads, and in its
    // millisecond it sorts before a sequenced one, then by id.
    let row = |id: &str, seq: Option<u64>| Message {
        response_required: false,
        id: MessageId(Arc::from(id)),
        from_session_id: SessionId(Arc::from("sender")),
        to_session_id: Some(SessionId(Arc::from("recipient"))),
        to_room_id: None,
        to_operator: None,
        body: String::new(),
        sent_at: FIXED_MS,
        from_kind: None,
        from_machine: None,
        seq,
    };
    let old: Message = serde_json::from_value(serde_json::json!({
        "id": "z-old", "fromSessionId": "sender", "toSessionId": "recipient",
        "body": "", "sentAt": FIXED_MS,
    }))
    .expect("a pre-MAR-162 row deserializes");
    assert_eq!(old.seq, None);
    let mut rows = [row("a-new", Some(b)), old, row("b-new", Some(a))];
    rows.sort_by(marshal_entities::send_order);
    let ids: Vec<&str> = rows.iter().map(|m| m.id.0.as_ref()).collect();
    assert_eq!(ids, ["z-old", "b-new", "a-new"]);
}
