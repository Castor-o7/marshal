//! MAR-125, end to end against the real `marshal-daemon` and `marshal-shim`: a
//! shim whose roster row is bound to a connection that's gone registers again
//! within its self-check window, instead of waiting for the reap. And MAR-131:
//! a `marshal://messages` read made in that state is held until the shim is
//! registered again, not refused.
//!
//! That's the state a daemon restart leaves when the shim's registration on
//! reconnect is lost: the row replays with the old connection's `client_id`. The
//! test makes it directly, with a raw SET binding the row to a connection id no
//! client holds, as any client may in plain mode.

#![cfg(unix)]

mod support;

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use hyphae::Gettable;
use marshal_entities::{GetAllSessions, Session};
use myko::client::MykoClient;
use myko::entities::client::GetAllClients;
use myko::wire::{MEvent, MEventType};
use serde_json::{Value, json};

const SHIM: &str = env!("CARGO_BIN_EXE_marshal-shim");
const SESSION: &str = "self-check-e2e-0000-0000-000000000001";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Rig {
    dir: tempfile::TempDir,
    ws: u16,
    daemon: Child,
    shim: Option<(Child, ChildStdin)>,
    lines: Option<mpsc::Receiver<String>>,
    next_id: u64,
}

impl Rig {
    /// A daemon in memory on free loopback ports. A lost port race starts it
    /// again on new ones.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home/config")).unwrap();
        let bin = Path::new(SHIM).with_file_name("marshal-daemon");
        assert!(
            bin.exists(),
            "{} is missing: build the workspace first",
            bin.display()
        );
        let p = |s: &str| dir.path().join(s);
        for _ in 0..5 {
            let (ws, hook) = (free_port(), free_port());
            let log = std::fs::File::create(p("daemon.log")).unwrap();
            let mut daemon = Command::new(&bin)
                .env_remove("MARSHAL_BASE_URL")
                .env_remove("MARSHAL_DAEMON_ADDRESS")
                .env_remove("MYKO_ADDRESS")
                .env_remove("MYKO_POSTGRES_URL")
                .env_remove("MARSHAL_PERSIST")
                .env("XDG_CONFIG_HOME", p("home/config"))
                .env("HOME", p("home"))
                .env("MARSHAL_STATE_DIR", p("state"))
                .env("MARSHAL_HOST", "self-check")
                .env("MARSHAL_TLS", "0")
                .env("MARSHAL_BIND", format!("127.0.0.1:{ws}"))
                .env("MARSHAL_HOOK_BIND", format!("127.0.0.1:{hook}"))
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .expect("start marshal-daemon");
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline
                && daemon.try_wait().ok().flatten().is_none()
                && TcpStream::connect(("127.0.0.1", ws)).is_err()
            {
                thread::sleep(Duration::from_millis(100));
            }
            thread::sleep(Duration::from_millis(300));
            if daemon.try_wait().ok().flatten().is_none()
                && TcpStream::connect(("127.0.0.1", ws)).is_ok()
            {
                return Self {
                    dir,
                    ws,
                    daemon,
                    shim: None,
                    lines: None,
                    next_id: 0,
                };
            }
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        panic!(
            "marshal-daemon didn't come up; log:\n{}",
            std::fs::read_to_string(p("daemon.log")).unwrap_or_default()
        );
    }

    fn address(&self) -> String {
        format!("ws://127.0.0.1:{}", self.ws)
    }

    /// The real shim as Claude spawns it, for `SESSION`, initialized over MCP.
    fn start_shim(&mut self) {
        let home = self.dir.path().join("home");
        let mut child = support::shim(support::shared_home())
            .env_remove("MARSHAL_BASE_URL")
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("HOME", &home)
            .env("MARSHAL_HOST", "self-check")
            .env("MARSHAL_DAEMON_ADDRESS", self.address())
            .env("CLAUDE_CODE_SESSION_ID", SESSION)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn marshal-shim");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        // Read its stdout as it comes, so it never blocks writing.
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        self.shim = Some((child, stdin));
        self.lines = Some(lines);
        self.rpc(
            "initialize",
            json!({"protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "self-check-e2e", "version": "0"}}),
        )
        .expect("MCP initialize");
    }

    /// One MCP request to the shim, and its result or its error.
    fn rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let (_, stdin) = self.shim.as_mut().expect("the shim runs");
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{req}").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
        let lines = self.lines.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let line = lines
                .recv_timeout(left)
                .map_err(|_| format!("no reply to {method}"))?;
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["id"] == json!(id) {
                if let Some(err) = msg.get("error") {
                    return Err(format!("{method}: {err}"));
                }
                return Ok(msg["result"].clone());
            }
        }
        Err(format!("no reply to {method}"))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some((mut child, _)) = self.shim.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// Our row's binding, and whether it names a live connection.
fn binding(sessions: &[Arc<Session>], live: &HashSet<String>) -> Option<(String, bool)> {
    let row = sessions.iter().find(|s| s.id.0.as_ref() == SESSION)?;
    let bound = row.client_id.as_ref()?.0.to_string();
    let is_live = live.contains(&bound);
    Some((bound, is_live))
}

async fn wait_for(within: Duration, what: &str, ok: impl Fn() -> bool) {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{what} within {within:?}");
}

/// Wait for the shim to register, then bind its row to a second connection and
/// close that one, as a lost registration after a daemon restart leaves the row.
/// myko binds a raw SET to the connection it came on. Returns the shim's own
/// connection id and the gone one.
async fn stale_the_row(
    address: &str,
    sessions: &dyn Fn() -> Vec<Arc<Session>>,
    live: &dyn Fn() -> HashSet<String>,
) -> (String, String) {
    wait_for(Duration::from_secs(20), "the shim registered", || {
        binding(&sessions(), &live()).is_some_and(|(_, is_live)| is_live)
    })
    .await;
    let (first, _) = binding(&sessions(), &live()).unwrap();
    let stale = sessions()
        .iter()
        .find(|s| s.id.0.as_ref() == SESSION)
        .unwrap()
        .as_ref()
        .clone();
    let before: HashSet<String> = live();
    let other = MykoClient::new();
    other.set_address(Some(address.to_string()));
    wait_for(
        Duration::from_secs(10),
        "the second connection is live",
        || live().len() > before.len(),
    )
    .await;
    other
        .send_event(MEvent::from_item(&stale, MEventType::SET, "self-check-e2e"))
        .expect("send the row on the second connection");
    wait_for(
        Duration::from_secs(10),
        "the row bound to the second connection",
        || binding(&sessions(), &live()).is_some_and(|(bound, _)| bound != first),
    )
    .await;
    let (gone, _) = binding(&sessions(), &live()).unwrap();
    other.set_address(None);
    drop(other);
    wait_for(
        Duration::from_secs(10),
        "the second connection closed",
        || !live().contains(&gone),
    )
    .await;
    (first, gone)
}

#[test]
fn a_row_bound_to_a_gone_connection_is_registered_again_within_seconds() {
    let mut rig = Rig::new();
    rig.start_shim();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        marshal_entities::link();
        let client = MykoClient::new();
        let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
        let clients = client.watch_query::<GetAllClients>(GetAllClients {});
        client.set_address(Some(rig.address()));
        let rows = || sessions.get();
        let live =
            || -> HashSet<String> { clients.get().iter().map(|c| c.id.0.to_string()).collect() };
        let (first, gone) = stale_the_row(&rig.address(), &rows, &live).await;
        let staled = Instant::now();

        // The self-check sees the binding names no live connection and registers
        // again: two 5 s ticks, well inside the 60 s local reap.
        wait_for(Duration::from_secs(20), "the shim registered again", || {
            binding(&rows(), &live()).is_some_and(|(bound, is_live)| bound != gone && is_live)
        })
        .await;
        let (again, _) = binding(&rows(), &live()).unwrap();
        assert_eq!(again, first, "bound to the shim's own connection again");
        eprintln!("repaired in {:?}", staled.elapsed());
    });
}

/// MAR-131: the daemon finds whose mail to read by the connection's binding, so
/// a read while the row is bound to a gone connection was refused
/// `[unregistered]`. It's held until the shim is registered again, then read.
#[test]
fn a_messages_read_while_unregistered_is_held_not_refused() {
    let mut rig = Rig::new();
    rig.start_shim();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    marshal_entities::link();
    let client = MykoClient::new();
    let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
    let clients = client.watch_query::<GetAllClients>(GetAllClients {});
    client.set_address(Some(rig.address()));
    let rows = || sessions.get();
    let live = || -> HashSet<String> { clients.get().iter().map(|c| c.id.0.to_string()).collect() };
    let (first, _) = rt.block_on(stale_the_row(&rig.address(), &rows, &live));

    // At once, well before the self-check's two 5 s ticks could repair it.
    let asked = Instant::now();
    let read = rig.rpc(
        "resources/read",
        json!({"uri": "marshal://messages?inbox=true"}),
    );
    let took = asked.elapsed();
    let read = read.unwrap_or_else(|e| panic!("the read was refused, not held: {e}"));
    let text = read["contents"][0]["text"].as_str().unwrap_or_default();
    let body: Value = serde_json::from_str(text).expect("the read is JSON");
    assert!(body.get("messages").is_some(), "an inbox came back: {body}");
    assert!(
        took < Duration::from_secs(6),
        "held no longer than the registration wait: {took:?}"
    );
    let (bound, is_live) = binding(&rows(), &live()).unwrap();
    assert!(
        is_live && bound == first,
        "the shim registered again to read"
    );
    eprintln!("read after {took:?}");
}
