//! MAR-112: every connection to myko's port leaves a line in the journal, at
//! the default log level: who connected, what it said about `Origin`, and its
//! session once one registers; and who was refused, and why. Runs the real
//! `marshal-daemon`, in memory, on free ports, with `RUST_LOG` unset.

use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::SinkExt as _;
use marshal_entities::{Session, SessionId};
use myko::wire::{MEvent, MEventType, MykoMessage};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpSocket, TcpStream};
use tokio_tungstenite::tungstenite::Message;

const DEADLINE: Duration = Duration::from_secs(30);

struct Daemon {
    child: Child,
    state: tempfile::TempDir,
    public: SocketAddr,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn log(&self) -> String {
        std::fs::read_to_string(self.state.path().join("daemon.log")).unwrap_or_default()
    }

    /// The first log line holding every one of `parts`, waiting for it.
    async fn line_with(&self, parts: &[&str]) -> String {
        let started = Instant::now();
        while started.elapsed() < DEADLINE {
            if let Some(line) = self
                .log()
                .lines()
                .find(|l| parts.iter().all(|p| l.contains(p)))
            {
                return line.to_string();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no line with {parts:?} in the log:\n{}", self.log());
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start() -> Daemon {
    for _ in 0..3 {
        let state = tempfile::tempdir().unwrap();
        let public: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let hooks: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_marshal-daemon"))
            .env("MARSHAL_BIND", public.to_string())
            .env("MARSHAL_HOOK_BIND", hooks.to_string())
            .env("MARSHAL_STATE_DIR", state.path())
            .env("HOME", state.path().join("home"))
            // The default filter is what's under test.
            .env_remove("RUST_LOG")
            .env_remove("MARSHAL_ALLOWED_ORIGINS")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("MYKO_POSTGRES_URL")
            .env_remove("MARSHAL_PERSIST")
            .env_remove("MARSHAL_MYKO_BIND")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(state.path().join("daemon.log")).unwrap())
            .spawn()
            .expect("spawn marshal-daemon");
        let mut daemon = Daemon {
            child,
            state,
            public,
        };
        let started = Instant::now();
        while started.elapsed() < DEADLINE {
            if daemon.child.try_wait().unwrap().is_some() {
                break;
            }
            // Up once the sweeper runs: it's what names sessions.
            if daemon.log().contains("starting the cleanup sweeper")
                && TcpStream::connect(public).await.is_ok()
            {
                return daemon;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    panic!("marshal-daemon didn't start in 3 tries");
}

/// A connection to `to` from `from_ip`: every loopback address is this
/// machine's, so a test can stand for a second peer.
async fn connect_from(from_ip: &str, to: SocketAddr) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket
        .bind(format!("{from_ip}:0").parse().unwrap())
        .unwrap();
    socket.connect(to).await.expect("connect")
}

/// Send `head` on a fresh connection from `from_ip`; the connection's own
/// address and the status code answered.
async fn request(from_ip: &str, to: SocketAddr, head: &str) -> (SocketAddr, u16) {
    let mut s = connect_from(from_ip, to).await;
    let local = s.local_addr().unwrap();
    s.write_all(format!("{head}\r\nHost: {to}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut reply)).await;
    let reply = String::from_utf8_lossy(&reply);
    let code = reply
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (local, code)
}

const WS_UPGRADE: &str = "GET /myko HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                          Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==";

fn register(id: &str) -> String {
    let session = Session {
        id: SessionId(Arc::from(id)),
        client_id: None,
        agent_id: None,
        pid: 0,
        cwd: "/tmp".into(),
        git_branch: None,
        current_task: None,
        session_name: None,
        activity: None,
        activity_at: None,
        kind: None,
        connected_at: chrono::Utc::now().timestamp_millis(),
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
    };
    let event = MEvent::from_item(&session, MEventType::SET, &uuid::Uuid::new_v4().to_string());
    serde_json::to_string(&MykoMessage::Event(event)).unwrap()
}

/// The `#N` an accepted line gives its connection.
fn number_in(line: &str) -> String {
    line.split_whitespace()
        .find(|w| w.starts_with('#'))
        .unwrap_or_else(|| panic!("no #N in {line:?}"))
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_websocket_is_logged_with_its_peer_its_origin_and_its_session() {
    let d = start().await;
    let tcp = connect_from("127.0.0.2", d.public).await;
    let local = tcp.local_addr().unwrap().to_string();
    let (mut ws, response) =
        tokio_tungstenite::client_async(format!("ws://{}/myko", d.public), tcp)
            .await
            .expect("upgrade");
    assert_eq!(response.status(), 101);

    let accepted = d
        .line_with(&["[front] accepted #", &format!("from {local} (no Origin)")])
        .await;
    assert!(accepted.contains(" INFO "), "{accepted}");
    let number = number_in(&accepted);

    ws.send(Message::Text(register("mar112-session").into()))
        .await
        .unwrap();
    let named = d
        .line_with(&[&format!(
            "[front] {number} from {local} is session mar112-session"
        )])
        .await;
    assert!(named.contains(" INFO "), "{named}");

    ws.close(None).await.unwrap();
    drop(ws);
    let closed = d
        .line_with(&[&format!("[front] closed {number} from {local} after ")])
        .await;
    assert!(closed.ends_with("(session mar112-session)"), "{closed}");

    // MAR-100 holds: myko's own connection lines stay quiet.
    let log = d.log();
    assert!(!log.contains("Client connected"), "{log}");
    assert!(!log.contains("Client disconnected"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_refusal_is_logged_with_its_peer_and_its_reason() {
    let d = start().await;

    // A web page's upgrade: a warning naming the Origin.
    let (local, code) = request(
        "127.0.0.3",
        d.public,
        &format!("{WS_UPGRADE}\r\nOrigin: https://evil.example"),
    )
    .await;
    assert_eq!(code, 403);
    let line = d
        .line_with(&[&format!(
            r#"[front] refused {local}: GET /myko with Origin "https://evil.example", not on MARSHAL_ALLOWED_ORIGINS"#
        )])
        .await;
    assert!(line.contains(" WARN "), "{line}");

    // Not the WebSocket: info, with the Origin verdict.
    let (local, code) = request(
        "127.0.0.3",
        d.public,
        "POST /myko/mcp HTTP/1.1\r\nContent-Type: text/plain",
    )
    .await;
    assert_eq!(code, 404);
    let line = d
        .line_with(&[&format!(
            "[front] refused {local}: POST /myko/mcp (no Origin): only the WebSocket on /myko is served"
        )])
        .await;
    assert!(line.contains(" INFO "), "{line}");

    // A port check: connects and closes without a word.
    let probe = connect_from("127.0.0.3", d.public).await;
    let local = probe.local_addr().unwrap();
    drop(probe);
    d.line_with(&[&format!(
        "[front] refused {local}: it closed before sending a request"
    )])
    .await;

    // A second port check within the minute is left out (the sweep counts it
    // once the minute ends).
    let probe = connect_from("127.0.0.3", d.public).await;
    let second = probe.local_addr().unwrap();
    drop(probe);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!d.log().contains(&second.to_string()), "{}", d.log());
}
