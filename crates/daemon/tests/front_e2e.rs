//! MAR-102: what a web page can reach on a plain-mode daemon. `/myko/mcp` ran
//! submitted JavaScript with no credential, and neither port checked `Origin`,
//! so a page in the operator's browser could open the WebSocket or POST a
//! "simple" request. Runs the real `marshal-daemon`, in memory, on free ports.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(30);

struct Daemon {
    child: Child,
    state: tempfile::TempDir,
    public: SocketAddr,
    hooks: SocketAddr,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

const MCP_EXECUTE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"execute","arguments":{"code":"return 'EXECUTED';"}}}"#;

/// One request on a fresh connection; the status line's code and the whole reply.
fn request(addr: SocketAddr, head: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let text = if body.is_empty() {
        format!("{head}\r\nHost: {addr}\r\n\r\n")
    } else {
        format!(
            "{head}\r\nHost: {addr}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    s.write_all(text.as_bytes()).unwrap();
    let mut reply = Vec::new();
    let mut chunk = [0u8; 4096];
    // A 101 keeps the connection open, so read only until the head is in.
    while !reply.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => reply.extend_from_slice(&chunk[..n]),
        }
    }
    if !reply.starts_with(b"HTTP/1.1 101") {
        while let Ok(n) = s.read(&mut chunk) {
            if n == 0 {
                break;
            }
            reply.extend_from_slice(&chunk[..n]);
        }
    }
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let code = reply
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (code, reply)
}

fn ws_upgrade(origin: Option<&str>) -> String {
    let mut head = "GET /myko HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                    Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ=="
        .to_string();
    if let Some(origin) = origin {
        head.push_str(&format!("\r\nOrigin: {origin}"));
    }
    head
}

fn start(env: &[(&str, &str)]) -> Daemon {
    for _ in 0..3 {
        let state = tempfile::tempdir().unwrap();
        let public: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let hooks: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_marshal-daemon"))
            .envs(env.iter().copied())
            .env("MARSHAL_BIND", public.to_string())
            .env("MARSHAL_HOOK_BIND", hooks.to_string())
            .env("MARSHAL_STATE_DIR", state.path())
            .env("HOME", state.path().join("home"))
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
            hooks,
        };
        let started = Instant::now();
        while started.elapsed() < DEADLINE {
            if daemon.child.try_wait().unwrap().is_some() {
                break;
            }
            // Up once the front forwards an upgrade to myko.
            if TcpStream::connect(public).is_ok() && request(public, &ws_upgrade(None), "").0 == 101
            {
                return daemon;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    panic!("marshal-daemon didn't start in 3 tries");
}

#[test]
fn a_web_page_reaches_neither_mcp_nor_the_websocket_nor_the_hooks() {
    let d = start(&[]);

    // /myko/mcp: not served at all, whatever the content type or origin.
    for ct in [
        "text/plain",
        "application/x-www-form-urlencoded",
        "application/json",
    ] {
        let (code, reply) = request(
            d.public,
            &format!("POST /myko/mcp HTTP/1.1\r\nContent-Type: {ct}"),
            MCP_EXECUTE,
        );
        assert_eq!(code, 404, "{ct}: {reply}");
        assert!(!reply.contains("EXECUTED"), "{reply}");
    }
    let (code, reply) = request(
        d.public,
        "POST /myko/mcp HTTP/1.1\r\nContent-Type: text/plain\r\nOrigin: https://evil.example",
        MCP_EXECUTE,
    );
    assert_eq!(code, 403, "{reply}");

    // The WebSocket: a program (no Origin) gets in; a page doesn't.
    assert_eq!(request(d.public, &ws_upgrade(None), "").0, 101);
    assert_eq!(
        request(d.public, &ws_upgrade(Some("https://evil.example")), "").0,
        403
    );
    assert_eq!(request(d.public, &ws_upgrade(Some("null")), "").0, 403);

    // The hooks: the same Origin rule.
    let offers = r#"{"session_id":"00000000-0000-4000-8000-000000000001"}"#;
    let (code, reply) = request(
        d.hooks,
        "POST /hook/offers HTTP/1.1\r\nContent-Type: text/plain\r\nOrigin: https://evil.example",
        offers,
    );
    assert_eq!(code, 403, "{reply}");
    let (code, reply) = request(d.hooks, "POST /hook/offers HTTP/1.1", offers);
    assert_eq!(code, 200, "{reply}");

    // MAR-122: the hooks through the WebSocket port, under the same rule.
    let (code, reply) = request(
        d.public,
        "POST /hook/offers HTTP/1.1\r\nContent-Type: text/plain\r\nOrigin: https://evil.example",
        offers,
    );
    assert_eq!(code, 403, "{reply}");
    let (code, reply) = request(d.public, "POST /hook/offers HTTP/1.1", offers);
    assert_eq!(code, 200, "{reply}");
    // Only the hook paths: anything else on that port is still a 404.
    let (code, _) = request(d.public, "POST /hookish HTTP/1.1", offers);
    assert_eq!(code, 404);
    let (code, _) = request(d.public, "GET /hook HTTP/1.1", "");
    assert_eq!(code, 404);
}

#[test]
fn an_origin_the_operator_lists_gets_the_websocket_and_no_more() {
    let d = start(&[("MARSHAL_ALLOWED_ORIGINS", "https://console.example")]);
    assert_eq!(
        request(d.public, &ws_upgrade(Some("https://console.example")), "").0,
        101
    );
    assert_eq!(
        request(d.public, &ws_upgrade(Some("https://evil.example")), "").0,
        403
    );
    // Listed or not, MCP isn't served.
    let (code, _) = request(
        d.public,
        "POST /myko/mcp HTTP/1.1\r\nContent-Type: text/plain\r\nOrigin: https://console.example",
        MCP_EXECUTE,
    );
    assert_eq!(code, 404);
}

impl Daemon {
    /// myko's own loopback address, behind the front, from the startup line.
    fn myko(&self) -> SocketAddr {
        let log = std::fs::read_to_string(self.state.path().join("daemon.log")).unwrap();
        let rest = log
            .split("(myko on ws://")
            .nth(1)
            .unwrap_or_else(|| panic!("no myko address in the log:\n{log}"));
        rest.split([',', ' ']).next().unwrap().parse().unwrap()
    }
}

#[test]
fn myko_s_own_port_serves_nothing_at_the_known_paths() {
    // A page on this machine can scan loopback ports, so myko's port behind
    // the front must answer neither /myko nor /myko/mcp: its paths are secrets
    // made at each start.
    let d = start(&[]);
    let myko = d.myko();
    assert_ne!(myko, d.public);
    assert_eq!(request(myko, &ws_upgrade(None), "").0, 404);
    let (code, reply) = request(
        myko,
        "POST /myko/mcp HTTP/1.1\r\nContent-Type: text/plain",
        MCP_EXECUTE,
    );
    assert_eq!(code, 404, "{reply}");
    assert!(!reply.contains("EXECUTED"), "{reply}");
    // Through the front, the WebSocket still works.
    assert_eq!(request(d.public, &ws_upgrade(None), "").0, 101);

    // MAR-107: myko's startup line names both paths; the log never holds them.
    let log = std::fs::read_to_string(d.state.path().join("daemon.log")).unwrap();
    let gateway = log
        .lines()
        .find(|l| l.contains("Myko gateway"))
        .unwrap_or_else(|| panic!("no gateway line in the log:\n{log}"));
    assert!(gateway.contains("/<secret>"), "{gateway}");
    let hex_run = |l: &str| {
        l.as_bytes()
            .windows(32)
            .any(|w| w.iter().all(u8::is_ascii_hexdigit))
    };
    assert!(!hex_run(gateway), "{gateway}");
}

/// MAR-133: a hook through the front is logged with its client's address,
/// not the front's loopback one, and an `X-Marshal-Peer` the client wrote
/// itself is replaced, so it can't name another address.
#[test]
fn a_hook_through_the_front_names_its_client_whatever_it_claims() {
    let d = start(&[]);
    let mut s = TcpStream::connect(d.public).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let client = s.local_addr().unwrap();
    let body = r#"{"session_id":"mar-133-spoof","cwd":"/tmp/mar-133"}"#;
    write!(
        s,
        "POST /hook/prompt-submit?host=elsewhere HTTP/1.1\r\nHost: {}\r\n\
         X-Marshal-Peer: 203.0.113.9:1\r\nContent-Length: {}\r\n\r\n{body}",
        d.public,
        body.len()
    )
    .unwrap();
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");

    let log_path = d.state.path().join("daemon.log");
    let started = Instant::now();
    let line = loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if let Some(line) = log.lines().find(|l| l.contains("mar-133-spoof")) {
            break line.to_string();
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no new-session line:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        line.contains(&format!("[hook] new session from {client}")),
        "{line}"
    );
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        !log.contains("203.0.113.9"),
        "the client's own header was believed:\n{log}"
    );
}
