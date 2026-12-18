//! MAR-125, end to end against the real `marshal-daemon` and `marshal-shim`: a
//! shim whose roster row is bound to a connection that's gone registers again
//! within its self-check window, instead of waiting for the reap.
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
use std::thread;
use std::time::{Duration, Instant};

use hyphae::Gettable;
use marshal_entities::{GetAllSessions, Session};
use myko::client::MykoClient;
use myko::entities::client::GetAllClients;
use myko::wire::{MEvent, MEventType};
use serde_json::json;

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
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        // Drain its stdout so it never blocks writing.
        thread::spawn(move || for _ in BufReader::new(stdout).lines().map_while(Result::ok) {});
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "self-check-e2e", "version": "0"}}});
        writeln!(stdin, "{init}").unwrap();
        stdin.flush().unwrap();
        self.shim = Some((child, stdin));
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
        let live =
            || -> HashSet<String> { clients.get().iter().map(|c| c.id.0.to_string()).collect() };
        // The shim registers, bound to its live connection.
        wait_for(Duration::from_secs(20), "the shim registered", || {
            binding(&sessions.get(), &live()).is_some_and(|(_, is_live)| is_live)
        })
        .await;
        let (first, _) = binding(&sessions.get(), &live()).unwrap();

        // Its row is bound to a connection that's gone, as a lost registration
        // after a daemon restart leaves it. myko binds a raw SET to the
        // connection it came on, so a second connection sends it and closes.
        let stale = sessions
            .get()
            .iter()
            .find(|s| s.id.0.as_ref() == SESSION)
            .unwrap()
            .as_ref()
            .clone();
        let before: HashSet<String> = live();
        let other = MykoClient::new();
        other.set_address(Some(rig.address()));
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
            || binding(&sessions.get(), &live()).is_some_and(|(bound, _)| bound != first),
        )
        .await;
        let (gone, _) = binding(&sessions.get(), &live()).unwrap();
        other.set_address(None);
        drop(other);
        wait_for(
            Duration::from_secs(10),
            "the second connection closed",
            || !live().contains(&gone),
        )
        .await;
        let staled = Instant::now();

        // The self-check sees the binding names no live connection and registers
        // again: two 5 s ticks, well inside the 60 s local reap.
        wait_for(Duration::from_secs(20), "the shim registered again", || {
            binding(&sessions.get(), &live())
                .is_some_and(|(bound, is_live)| bound != gone && is_live)
        })
        .await;
        let (again, _) = binding(&sessions.get(), &live()).unwrap();
        assert_eq!(again, first, "bound to the shim's own connection again");
        eprintln!("repaired in {:?}", staled.elapsed());
    });
}
