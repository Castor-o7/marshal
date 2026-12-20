//! MAR-166 end to end: a keyed send whose reply is lost is sent once more on
//! the shim's next connection and stored once; with the daemon gone it says
//! the result is unknown and names the key.
//!
//! A real myko server with Marshal's entities runs on its own runtime. The
//! shim's client reaches it through a proxy that can swallow what the server
//! sends and cut its connections, the way a Mac's sleep broke one on 12-20.

use super::*;
use hyphae::{Gettable, Materialize};
use marshal_entities::{GetAllSessions, Message};
use myko::{
    core::item::Eventable,
    server::{MykoServerContext, Persister},
};
use myko_server::{BlackholePersister, MykoServer};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct ServerHandle {
    ctx: MykoServerContext,
    shutdown: Option<std::sync::mpsc::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
    fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// A myko server on a free port, on its own runtime so a shutdown closes every
/// connection the way a daemon's exit does. The port can be taken between the
/// pick and the bind (MAR-21), so it's picked again then.
fn spawn_server() -> (ServerHandle, SocketAddr) {
    marshal_entities::link();
    let mut lost = Vec::new();
    for _ in 0..5 {
        let bind: SocketAddr = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("pick a free port");
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (failed_tx, failed_rx) = std::sync::mpsc::channel::<String>();
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<()>();
        let join = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build runtime");
            rt.block_on(async move {
                let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
                let server = Arc::new(
                    MykoServer::builder()
                        .with_bind_addr(bind)
                        .with_default_persister(blackhole)
                        .build(),
                );
                ready_tx.send(server.ctx()).expect("send ctx");
                tokio::select! {
                    r = server.run() => {
                        if let Err(e) = r {
                            let _ = failed_tx.send(e.to_string());
                        }
                    }
                    _ = tokio::task::spawn_blocking(move || {
                        let _ = shutdown_rx.recv();
                    }) => {}
                }
            });
        });
        let ctx = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server thread came up");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut why = None;
        while std::net::TcpStream::connect(bind).is_err() {
            if let Ok(e) = failed_rx.try_recv() {
                why = Some(e);
                break;
            }
            if Instant::now() >= deadline {
                why = Some("nothing listening".into());
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if why.is_none()
            && let Ok(e) = failed_rx.recv_timeout(Duration::from_millis(200))
        {
            why = Some(e);
        }
        match why {
            None => {
                return (
                    ServerHandle {
                        ctx,
                        shutdown: Some(shutdown_tx),
                        join: Some(join),
                    },
                    bind,
                );
            }
            Some(e) => {
                drop(shutdown_tx);
                let _ = join.join();
                lost.push(format!("{bind}: {e}"));
            }
        }
    }
    panic!("no free port held for the myko server: {lost:?}");
}

/// A TCP proxy to the server. `swallow_current` makes the connections open
/// now drop everything the server sends, as a connection whose far end is
/// asleep does; connections made after stay live. `cut` closes every
/// connection it holds, as the kernel does in the end. With a `delay`, what
/// the server sends arrives that much later, as from a loaded daemon.
struct Proxy {
    addr: SocketAddr,
    live: Live,
}

type Live = Arc<Mutex<Vec<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)>>>;

impl Proxy {
    async fn start(upstream: SocketAddr) -> Self {
        Self::start_delayed(upstream, Duration::ZERO).await
    }

    async fn start_delayed(upstream: SocketAddr, delay: Duration) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let addr = listener.local_addr().expect("proxy addr");
        let live: Live = Arc::default();
        let live_for_accept = Arc::clone(&live);
        tokio::spawn(async move {
            while let Ok((inbound, _)) = listener.accept().await {
                let Ok(outbound) = tokio::net::TcpStream::connect(upstream).await else {
                    continue;
                };
                let swallow = Arc::new(AtomicBool::new(false));
                let swallow_for_task = Arc::clone(&swallow);
                let task = tokio::spawn(async move {
                    let (mut in_read, mut in_write) = inbound.into_split();
                    let (mut out_read, mut out_write) = outbound.into_split();
                    let up = tokio::io::copy(&mut in_read, &mut out_write);
                    // A delay line: each chunk is written `delay` after it came.
                    let (tx, mut rx) =
                        tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
                    let read = async {
                        let mut buf = vec![0_u8; 16 * 1024];
                        loop {
                            let n = match out_read.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => n,
                            };
                            if !swallow_for_task.load(Ordering::SeqCst) {
                                let due = tokio::time::Instant::now() + delay;
                                if tx.send((due, buf[..n].to_vec())).is_err() {
                                    return;
                                }
                            }
                        }
                    };
                    let write = async {
                        while let Some((due, bytes)) = rx.recv().await {
                            tokio::time::sleep_until(due).await;
                            if in_write.write_all(&bytes).await.is_err() {
                                return;
                            }
                        }
                    };
                    tokio::select! {
                        _ = up => {}
                        () = read => {}
                        () = write => {}
                    }
                });
                live_for_accept.lock().unwrap().push((task, swallow));
            }
        });
        Self { addr, live }
    }

    /// The connections open now go deaf; later ones don't.
    fn swallow_current(&self) {
        for (_, swallow) in self.live.lock().unwrap().iter() {
            swallow.store(true, Ordering::SeqCst);
        }
    }

    fn cut(&self) {
        for (task, _) in self.live.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

fn messages(ctx: &MykoServerContext) -> Vec<Arc<Message>> {
    ctx.registry
        .get(Message::ENTITY_NAME_STATIC)
        .map(|store| {
            store
                .entries()
                .materialize()
                .get()
                .iter()
                .filter_map(|(_, item)| myko::utils::downcast_item::<Message>(item).map(Arc::new))
                .collect()
        })
        .unwrap_or_default()
}

async fn wait_until(label: &str, limit: Duration, ready: impl Fn() -> bool) {
    if !wait_for(ready, limit, Duration::from_millis(25)).await {
        panic!("timed out waiting for: {label}");
    }
}

/// A shim's client and host at `addr` as `me`, re-registering on every
/// connection as the shim's `main` does, and a recipient `bravo` connected
/// straight to the server.
async fn connect(addr: SocketAddr, server: SocketAddr, me: &str) -> (Arc<ToolHost>, MykoClient) {
    let client = Arc::new(MykoClient::new());
    let host = Arc::new(ToolHost {
        client: Arc::clone(&client),
        pid: 1,
        cwd: "/repo".into(),
        is_codex: false,
        session: Arc::new(Mutex::new((*tests_session(me)).clone())),
        sessions_cell: client.watch_query::<GetAllSessions>(GetAllSessions {}),
        rooms_cell: Cell::new(vec![]).lock(),
        members_cell: Cell::new(vec![]).lock(),
        nicknames_cell: Cell::new(vec![]).lock(),
        wake_watchers_cell: Cell::new(vec![]).lock(),
        clients_cell: client.watch_query::<myko::entities::client::GetAllClients>(
            myko::entities::client::GetAllClients {},
        ),
    });
    let (session, for_resend) = (Arc::clone(&host.session), Arc::clone(&client));
    let guard = client.connection_status().subscribe(move |signal| {
        if let hyphae::Signal::Value(status) = signal
            && matches!(&**status, ConnectionStatus::Connected(_))
        {
            let snapshot = session.lock().unwrap().clone();
            crate::emit_session_set(&for_resend, &snapshot, &session);
        }
    });
    client.connection_status().own(guard);
    client.set_address(Some(format!("ws://{addr}")));

    let bravo = MykoClient::new();
    bravo.set_address(Some(format!("ws://{server}")));
    let bravo_session = Arc::new(Mutex::new((*tests_session("bravo")).clone()));
    let bravo_status = bravo.connection_status();
    wait_until("bravo connected", Duration::from_secs(8), || {
        matches!(bravo_status.get(), ConnectionStatus::Connected(_))
    })
    .await;
    let snapshot = bravo_session.lock().unwrap().clone();
    crate::emit_session_set(&bravo, &snapshot, &bravo_session);

    let sessions = host.sessions_cell.clone();
    let me = SessionId(Arc::from(me));
    wait_until("both sessions bound", Duration::from_secs(8), || {
        let rows = sessions.get();
        let bound = |id: &SessionId| rows.iter().any(|s| &s.id == id && s.client_id.is_some());
        bound(&me) && bound(&SessionId(Arc::from("bravo")))
    })
    .await;
    (host, bravo)
}

fn send_to_bravo(body: &str, key: &str) -> SendMessage {
    SendMessage {
        response_required: false,
        to_session_id: SessionId(Arc::from("bravo")),
        body: body.into(),
        as_session: None,
        idempotency_key: Some(key.into()),
    }
}

fn tests_session(id: &str) -> Arc<Session> {
    super::tests::session(id)
}

/// The 12-20 case: the daemon stores the send, its reply never arrives, and the
/// connection dies after the shim has given up waiting. The shim resends once
/// on its next connection, gets the stored message back as a real result,
/// and the store holds one message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_lost_with_its_connection_is_one_message_and_a_real_result() {
    let (server, server_addr) = spawn_server();
    let proxy = Proxy::start(server_addr).await;
    let (host, _bravo) = connect(proxy.addr, server_addr, "alpha").await;

    let wait = ReplyWait {
        reply: Duration::from_millis(800),
        connection: Duration::from_secs(5),
        poll: Duration::from_millis(25),
    };
    let cmd = send_to_bravo("hello from a sleeping Mac", "key-asleep");
    proxy.swallow_current();
    let started = Instant::now();
    let ctx = server.ctx.clone();
    let cutter = async {
        wait_until("the daemon stored the send", Duration::from_secs(5), || {
            messages(&ctx).len() == 1
        })
        .await;
        // The shim gives up on the reply first; then the connection dies.
        let past_reply = wait.reply + Duration::from_millis(200);
        tokio::time::sleep(past_reply.saturating_sub(started.elapsed())).await;
        proxy.cut();
    };
    let (sent, ()) = tokio::join!(send_keyed(&host, &cmd, "key-asleep", wait), cutter);

    let (result, resent) = sent.expect("a real result after one resend");
    let resent = resent.expect("it was resent");
    assert!(reply_lost(&resent.first_error), "{resent:?}");
    assert!(resent.wait.new_connection, "{resent:?}");
    assert!(resent.wait.waited < wait.connection, "{resent:?}");
    let stored = messages(&server.ctx);
    assert_eq!(stored.len(), 1, "one message in the store: {stored:?}");
    assert_eq!(result.message_id, stored[0].id);
    assert_eq!(stored[0].body, "hello from a sleeping Mac");
    let out = resent.to_json();
    assert_eq!(out["new_connection"], true);
    assert_eq!(out["connection_wait_limit_ms"], 5000);
    server.shutdown();
}

/// The daemon really gone: no reply, and no connection within the wait. The
/// shim doesn't resend, says the result is unknown, and names the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_the_daemon_gone_the_result_is_unknown_and_names_the_key() {
    let (server, server_addr) = spawn_server();
    let (host, _bravo) = connect(server_addr, server_addr, "alpha-2").await;
    server.shutdown();
    let status = host.client.connection_status();
    wait_until("the shim saw the daemon go", Duration::from_secs(8), || {
        !matches!(status.get(), ConnectionStatus::Connected(_))
    })
    .await;

    let wait = ReplyWait {
        reply: Duration::from_millis(500),
        connection: Duration::from_secs(1),
        poll: Duration::from_millis(25),
    };
    let cmd = send_to_bravo("hello to nobody", "key-gone");
    let error = send_keyed(&host, &cmd, "key-gone", wait)
        .await
        .expect_err("no reply, no connection");
    let text = error.message;
    assert!(
        text.starts_with("result unknown: it may already have been sent"),
        "{text}"
    );
    assert!(text.contains("idempotency_key `key-gone`"), "{text}");
    assert!(
        text.contains("no connection to the daemon came back within 1000 ms"),
        "{text}"
    );
    assert!(!text.contains("unresponsive"), "{text}");
}

// MAR-167: the watchdog.

/// The shim's watchdog on `host`'s client, reconnecting to `addr`.
fn start_watchdog(host: &ToolHost, addr: SocketAddr) -> Arc<std::sync::atomic::AtomicU64> {
    let client = Arc::clone(&host.client);
    crate::watchdog::spawn(
        Arc::clone(&host.client),
        move || {
            client.set_address(None);
            client.set_address(Some(format!("ws://{addr}")));
        },
        crate::watchdog::Config::DEFAULT,
    )
}

/// The 12-20 case without the kernel's help: the connection goes deaf and is
/// never cut. The watchdog hears nothing for 5 s and reconnects, so the send's
/// one resend reaches the daemon: one message, a real result, one reconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deaf_connection_is_reconnected_and_the_send_recovers() {
    let (server, server_addr) = spawn_server();
    let proxy = Proxy::start(server_addr).await;
    let (host, _bravo) = connect(proxy.addr, server_addr, "alpha-wd").await;
    let reconnects = start_watchdog(&host, proxy.addr);
    // Past the connection's grace, with pongs arriving.
    tokio::time::sleep(crate::watchdog::Config::DEFAULT.grace + Duration::from_secs(1)).await;
    assert_eq!(reconnects.load(Ordering::SeqCst), 0, "a live connection");

    proxy.swallow_current();
    let wait = ReplyWait {
        reply: Duration::from_secs(2),
        connection: Duration::from_secs(6),
        poll: Duration::from_millis(25),
    };
    let cmd = send_to_bravo("hello down a deaf connection", "key-deaf");
    let (result, resent) = send_keyed(&host, &cmd, "key-deaf", wait)
        .await
        .expect("a real result after the watchdog's reconnect");
    let resent = resent.expect("it was resent");
    assert!(resent.wait.new_connection, "{resent:?}");
    assert_eq!(reconnects.load(Ordering::SeqCst), 1);
    let stored = messages(&server.ctx);
    assert_eq!(stored.len(), 1, "one message in the store: {stored:?}");
    assert_eq!(result.message_id, stored[0].id);
    server.shutdown();
}

/// The same deaf connection with no watchdog: the resend goes down it too, and
/// the caller is told the result is unknown. The limit MAR-167 closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_watchdog_a_deaf_connection_leaves_the_result_unknown() {
    let (server, server_addr) = spawn_server();
    let proxy = Proxy::start(server_addr).await;
    let (host, _bravo) = connect(proxy.addr, server_addr, "alpha-nowd").await;
    proxy.swallow_current();
    let wait = ReplyWait {
        reply: Duration::from_secs(2),
        connection: Duration::from_secs(6),
        poll: Duration::from_millis(25),
    };
    let cmd = send_to_bravo("hello down a deaf connection", "key-nowd");
    let error = send_keyed(&host, &cmd, "key-nowd", wait)
        .await
        .expect_err("no reply to either try");
    assert!(
        error.message.starts_with("result unknown"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("nor to one resend"),
        "{}",
        error.message
    );
    assert_eq!(messages(&server.ctx).len(), 1, "stored once all the same");
    server.shutdown();
}

/// A loaded daemon answering 3 s late, and a quiet connection answering at
/// once: each second's pong still arrives, so the watchdog never reconnects,
/// and a send on the late one gets its reply first time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_or_quiet_live_connection_is_never_reconnected() {
    let (server, server_addr) = spawn_server();
    let late = Proxy::start_delayed(server_addr, Duration::from_secs(3)).await;
    let quiet = Proxy::start(server_addr).await;
    let (late_host, _bravo) = connect(late.addr, server_addr, "alpha-late").await;
    let (quiet_host, _bravo2) = connect(quiet.addr, server_addr, "alpha-quiet").await;
    let late_reconnects = start_watchdog(&late_host, late.addr);
    let quiet_reconnects = start_watchdog(&quiet_host, quiet.addr);

    let started = Instant::now();
    let cmd = send_to_bravo("hello from under load", "key-late");
    let (_, resent) = send_keyed(&late_host, &cmd, "key-late", ReplyWait::DEFAULT)
        .await
        .expect("a late reply is a reply");
    assert!(resent.is_none(), "answered first time: {resent:?}");
    tokio::time::sleep(Duration::from_secs(15).saturating_sub(started.elapsed())).await;

    for (what, host, n) in [
        ("late", &late_host, &late_reconnects),
        ("quiet", &quiet_host, &quiet_reconnects),
    ] {
        assert_eq!(n.load(Ordering::SeqCst), 0, "{what}: no reconnect");
        assert!(
            matches!(
                host.client.connection_status_sync(),
                ConnectionStatus::Connected(_)
            ),
            "{what}: still connected"
        );
    }
    server.shutdown();
}

/// Under Codex the shim owns no session: the caller is named by `asSession`,
/// and the shim's own row is a placeholder. A resend goes straight on the new
/// connection, without waiting on the placeholder's registration or sending
/// the placeholder to the daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn under_codex_the_resend_names_its_session_and_registers_no_placeholder() {
    let (server, server_addr) = spawn_server();
    let proxy = Proxy::start(server_addr).await;
    // The Codex hook registers the real session; here a client of its own.
    let (_hook_side, _bravo) = connect(server_addr, server_addr, "codex-real").await;

    let client = Arc::new(MykoClient::new());
    let host = ToolHost {
        client: Arc::clone(&client),
        pid: 1,
        cwd: "/repo".into(),
        is_codex: true,
        session: Arc::new(Mutex::new((*tests_session("codex-placeholder")).clone())),
        sessions_cell: client.watch_query::<GetAllSessions>(GetAllSessions {}),
        rooms_cell: Cell::new(vec![]).lock(),
        members_cell: Cell::new(vec![]).lock(),
        nicknames_cell: Cell::new(vec![]).lock(),
        wake_watchers_cell: Cell::new(vec![]).lock(),
        clients_cell: client.watch_query::<myko::entities::client::GetAllClients>(
            myko::entities::client::GetAllClients {},
        ),
    };
    client.set_address(Some(format!("ws://{}", proxy.addr)));
    let status = client.connection_status();
    wait_until("the codex shim connected", Duration::from_secs(8), || {
        matches!(status.get(), ConnectionStatus::Connected(_))
    })
    .await;

    let wait = ReplyWait {
        reply: Duration::from_millis(800),
        connection: Duration::from_secs(5),
        poll: Duration::from_millis(25),
    };
    let mut cmd = send_to_bravo("hello from codex", "key-codex");
    cmd.as_session = Some(SessionId(Arc::from("codex-real")));
    proxy.swallow_current();
    let started = Instant::now();
    let ctx = server.ctx.clone();
    let cutter = async {
        wait_until("the daemon stored the send", Duration::from_secs(5), || {
            messages(&ctx).len() == 1
        })
        .await;
        let past_reply = wait.reply + Duration::from_millis(200);
        tokio::time::sleep(past_reply.saturating_sub(started.elapsed())).await;
        proxy.cut();
    };
    let (sent, ()) = tokio::join!(send_keyed(&host, &cmd, "key-codex", wait), cutter);

    let (result, resent) = sent.expect("a real result after one resend");
    assert!(resent.is_some_and(|r| r.wait.new_connection));
    // Not held for the placeholder's registration (5 s).
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    let stored = messages(&server.ctx);
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(result.message_id, stored[0].id);
    assert_eq!(stored[0].from_session_id.0.as_ref(), "codex-real");
    let rows = ctx
        .registry
        .get(Session::ENTITY_NAME_STATIC)
        .map(|store| {
            store
                .entries()
                .materialize()
                .get()
                .iter()
                .filter_map(|(_, item)| myko::utils::downcast_item::<Session>(item))
                .map(|s| s.id.0.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert!(
        !rows.iter().any(|id| id == "codex-placeholder"),
        "the placeholder was registered: {rows:?}"
    );
    server.shutdown();
}
