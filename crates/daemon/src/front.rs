//! What may reach the daemon's ports (MAR-102).
//!
//! myko serves more than the WebSocket on its port: an MCP endpoint
//! (`/myko/mcp`) whose `execute` tool runs submitted JavaScript, with no
//! credential in plain mode. And neither port looked at `Origin`, so a web page
//! in the operator's browser could open `ws://127.0.0.1:6155/myko` (browsers
//! apply no CORS to WebSockets) or POST a "simple" request (`text/plain`, no
//! preflight) to `/myko/mcp` or a hook endpoint, and it ran.
//!
//! So the daemon puts this front before myko's listener, in plain mode and
//! behind TLS alike. It reads the request head and forwards only a WebSocket
//! upgrade on myko's WebSocket path; everything else, `/myko/mcp` included, is
//! a 404, and the connection closes. Once upgraded, the connection is
//! WebSocket frames, so no second HTTP request can follow on it. The hook
//! listener (the daemon's own) applies the same `Origin` rule itself.
//!
//! myko itself listens on loopback behind the front, but a page in a browser on
//! the same machine can scan loopback ports with WebSockets. So myko's own
//! paths are secrets made fresh at each start ([`paths`]): its WebSocket is
//! not at `/myko` and its MCP endpoint at no path anyone knows. The front
//! rewrites `/myko` to the secret when it forwards; a direct connection to
//! myko's port on `/myko` or `/myko/mcp` finds nothing (404).
//!
//! The front also forwards the hook listener's endpoints (`/hook/*`, and
//! `/pair`) to it, unchanged (MAR-122), so a machine that can reach only the
//! WebSocket port has its hooks too, as Muster's gate gave it. They pass the
//! same `Origin` rule, and, like a message on an open WebSocket, a forwarded
//! hook request writes no journal line of its own (MAR-112): an agent posts one
//! per tool call. The hook listener's own port stays, for shims from before.
//!
//! The `Origin` rule: a request with no `Origin` is from a program (the shim,
//! Rally, curl), since browsers send one on every WebSocket upgrade and every
//! POST. A request with an `Origin` passes only if `MARSHAL_ALLOWED_ORIGINS`
//! (comma-separated, such as `https://marshal-01.lucid.host`) lists it, for the
//! browser console in `crates/ui`. Matching `Origin` against `Host` isn't
//! enough: under DNS rebinding a hostile name pointed at 127.0.0.1 makes them
//! match.

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The browser origins allowed in, comma-separated. Unset: none.
pub const ALLOWED_ORIGINS_ENV: &str = "MARSHAL_ALLOWED_ORIGINS";

/// The longest request head the front reads before refusing.
const MAX_HEAD: usize = 16 * 1024;

/// How long a client has to send its request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// The origins `MARSHAL_ALLOWED_ORIGINS` lists, read once.
pub fn allowed_origins() -> &'static [String] {
    static ALLOWED: OnceLock<Vec<String>> = OnceLock::new();
    ALLOWED.get_or_init(|| parse_origins(&std::env::var(ALLOWED_ORIGINS_ENV).unwrap_or_default()))
}

/// `MARSHAL_ALLOWED_ORIGINS`'s entries, normalised as [`normalise_origin`] does.
pub fn parse_origins(list: &str) -> Vec<String> {
    list.split(',')
        .map(normalise_origin)
        .filter(|o| !o.is_empty())
        .collect()
}

fn normalise_origin(origin: &str) -> String {
    origin.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Whether a request with this `Origin` header (`None`: none sent) may pass.
pub fn origin_allowed(origin: Option<&str>, allowed: &[String]) -> bool {
    match origin {
        None => true,
        Some(origin) => {
            let origin = normalise_origin(origin);
            origin != "null" && allowed.contains(&origin)
        }
    }
}

/// A request head's method, target and headers.
pub struct Head<'a> {
    pub method: &'a str,
    pub target: &'a str,
    headers: Vec<(&'a str, &'a str)>,
}

impl<'a> Head<'a> {
    /// Parse the text before the blank line. Lenient: a malformed head yields
    /// empty fields, which every check then refuses.
    pub fn parse(head: &'a str) -> Self {
        let mut lines = head.split("\r\n");
        let mut request = lines.next().unwrap_or("").split_whitespace();
        let method = request.next().unwrap_or("");
        let target = request.next().unwrap_or("");
        let headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim(), v.trim()))
            .collect();
        Self {
            method,
            target,
            headers,
        }
    }

    /// The first value of `name`, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| *v)
    }

    /// Every value of `name`: a client may repeat a header, and a second
    /// `Origin` mustn't slip past a check of the first.
    fn headers_named<'s>(&'s self, name: &'s str) -> impl Iterator<Item = &'a str> + 's {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| *v)
    }

    /// The target's path, without its query.
    pub fn path(&self) -> &'a str {
        self.target.split_once('?').map_or(self.target, |(p, _)| p)
    }
}

/// Why the front turned a request away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// An `Origin` not on the list: 403.
    Origin,
    /// Anything but a WebSocket upgrade on myko's path, `/myko/mcp` included: 404.
    NotServed,
}

impl Refusal {
    fn status(self) -> (u16, &'static str) {
        match self {
            Self::Origin => (403, "Forbidden"),
            Self::NotServed => (404, "Not Found"),
        }
    }
}

/// The `Origin` check alone, as the hook listener applies it: every `Origin`
/// header the request carries must pass.
pub fn check_origin(head: &Head<'_>, allowed: &[String]) -> Result<(), Refusal> {
    let mut origins = head.headers_named("origin").peekable();
    if origins.peek().is_none() {
        return Ok(());
    }
    if origins.all(|o| origin_allowed(Some(o), allowed)) {
        Ok(())
    } else {
        Err(Refusal::Origin)
    }
}

/// What the myko port forwards: a `GET` WebSocket upgrade on `ws_path`, from no
/// `Origin` or an allowed one.
pub fn check_myko(head: &Head<'_>, ws_path: &str, allowed: &[String]) -> Result<(), Refusal> {
    check_origin(head, allowed)?;
    let upgrade = head
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    if head.method == "GET" && head.path() == ws_path && upgrade {
        Ok(())
    } else {
        Err(Refusal::NotServed)
    }
}

/// The public WebSocket path clients dial (`MYKO_WS_PATH`, default `/myko`),
/// and the secret paths myko itself serves on behind the front.
/// The header a front puts on a hook request it passes on, naming the client
/// (MAR-133). Through a front, the hook listener's own peer is the front, on
/// loopback; it believes this header only from a loopback peer.
pub const PEER_HEADER: &str = "X-Marshal-Peer";

/// `buf` (a request whose head ends at `end`, as [`read_head`] found it) with
/// every `X-Marshal-Peer` the client sent removed and one naming `peer`
/// added, so a client can't name its own address (MAR-133).
///
/// The hook listener must keep parsing heads as [`Head::parse`] does and
/// serving one request per connection, or this strip can be bypassed: a line
/// this function and the listener split differently, or a second request on
/// a forwarded connection, would reach the listener with the client's header.
pub fn with_peer_header(buf: &[u8], end: usize, peer: SocketAddr) -> Vec<u8> {
    let head = String::from_utf8_lossy(&buf[..end]);
    let mut out = String::with_capacity(end + 64);
    for (i, line) in head.split("\r\n").enumerate() {
        let theirs = i > 0
            && line
                .split_once(':')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(PEER_HEADER));
        if !theirs {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    out.push_str(&format!("{PEER_HEADER}: {peer}\r\n\r\n"));
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(buf.get(end + 4..).unwrap_or_default());
    bytes
}

/// Pass one hook request from `client` to the hook listener at `upstream`
/// with [`PEER_HEADER`] set, and its reply back: the `--tls` hook port's
/// forwarder (MAR-133). No line for an accepted request (MAR-112).
pub async fn pass_hook<S: AsyncRead + AsyncWrite + Unpin>(
    mut client: S,
    peer: SocketAddr,
    upstream: SocketAddr,
) -> std::io::Result<()> {
    let (buf, end) = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "no request head",
            ));
        }
    };
    let mut inner = TcpStream::connect(upstream).await?;
    let _ = inner.set_nodelay(true);
    inner.write_all(&with_peer_header(&buf, end, peer)).await?;
    tokio::io::copy_bidirectional(&mut client, &mut inner).await?;
    Ok(())
}

/// Whether a request is for the hook listener rather than myko (MAR-122).
pub fn is_hook_path(path: &str) -> bool {
    path.starts_with("/hook/") || path == "/pair"
}

/// The address to forward hook requests to: the hook listener's own, with an
/// unspecified address (it binds `0.0.0.0` in plain mode) made loopback.
pub fn hook_upstream(bound: SocketAddr) -> SocketAddr {
    let ip = match bound.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, bound.port())
}

pub struct Paths {
    /// What clients ask for, and the only path the front forwards.
    pub public_ws: String,
    /// myko's WebSocket path: the front rewrites `public_ws` to this.
    pub inner_ws: String,
    /// myko's MCP path: nothing forwards to it, and nobody knows it.
    pub inner_mcp: String,
}

/// This process's [`Paths`], made once per start.
pub fn paths() -> &'static Paths {
    static PATHS: OnceLock<Paths> = OnceLock::new();
    PATHS.get_or_init(|| Paths {
        public_ws: std::env::var("MYKO_WS_PATH").unwrap_or_else(|_| "/myko".into()),
        inner_ws: format!("/{}", uuid::Uuid::new_v4().simple()),
        inner_mcp: format!("/{}", uuid::Uuid::new_v4().simple()),
    })
}

/// `line` with myko's secret paths replaced by `/<secret>` (MAR-107). myko
/// names both in its startup line, and a debug or error line could echo one;
/// the log writer runs every line through this, so the journal never holds them.
pub fn redact(line: &str) -> std::borrow::Cow<'_, str> {
    let p = paths();
    if !line.contains(&p.inner_ws[1..]) && !line.contains(&p.inner_mcp[1..]) {
        return std::borrow::Cow::Borrowed(line);
    }
    // The bare 32 hex digits, so a path printed without its slash goes too.
    std::borrow::Cow::Owned(
        line.replace(&p.inner_ws[1..], "<secret>")
            .replace(&p.inner_mcp[1..], "<secret>"),
    )
}

/// A log writer that runs each formatted line through [`redact`] on its way to
/// stderr. tracing's formatter makes one writer per event and drops it after,
/// so each event is written whole, once.
pub struct RedactingStderr;

pub struct RedactingLine(Vec<u8>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for RedactingStderr {
    type Writer = RedactingLine;
    fn make_writer(&'a self) -> Self::Writer {
        RedactingLine(Vec::with_capacity(256))
    }
}

impl std::io::Write for RedactingLine {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for RedactingLine {
    fn drop(&mut self) {
        use std::io::Write as _;
        let text = String::from_utf8_lossy(&self.0);
        let _ = std::io::stderr().lock().write_all(redact(&text).as_bytes());
    }
}

/// `buf`'s request line with its target's path `public` replaced by `inner`,
/// the query kept; the rest of `buf` as it was. Only called on a head that
/// passed [`check_myko`], whose path is `public`.
fn rewrite_target(buf: &[u8], public: &str, inner: &str) -> Vec<u8> {
    let line_end = buf
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(buf.len());
    let line = String::from_utf8_lossy(&buf[..line_end]);
    let mut parts = line.splitn(3, ' ');
    let (method, target, version) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    let rest = target.strip_prefix(public).unwrap_or("");
    let mut out = format!("{method} {inner}{rest} {version}").into_bytes();
    out.extend_from_slice(&buf[line_end..]);
    out
}

/// Read up to and including the blank line ending the request head, and
/// whatever came with it. `Ok(None)`: the client closed first.
async fn read_head<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> std::io::Result<Option<(Vec<u8>, usize)>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(Some((buf, end)));
        }
        if buf.len() > MAX_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request head too long",
            ));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Check one connection's request head and, if it passes, forward the
/// connection to myko at `upstream`; otherwise answer and close. Each
/// connection gets a journal line either way ([`crate::conn_log`], MAR-112).
pub async fn gate_and_forward<S: AsyncRead + AsyncWrite + Unpin>(
    mut client: S,
    peer: SocketAddr,
    upstream: SocketAddr,
    hooks: Option<SocketAddr>,
) -> std::io::Result<()> {
    use crate::conn_log::Kind;
    use crate::conn_log::{self, origin_verdict};
    let paths = paths();
    let ws_path = paths.public_ws.as_str();
    let (buf, end) = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => {
            conn_log::refused(
                "front",
                Kind::Closed,
                peer,
                "it closed before sending a request",
            );
            return Ok(());
        }
        Ok(Err(e)) => {
            conn_log::refused(
                "front",
                Kind::NoRequest,
                peer,
                &format!("an unreadable request ({e})"),
            );
            return Err(e);
        }
        Err(_) => {
            conn_log::refused(
                "front",
                Kind::NoRequest,
                peer,
                &format!("no request within {} s", HEAD_TIMEOUT.as_secs()),
            );
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "no request head",
            ));
        }
    };
    let text = String::from_utf8_lossy(&buf[..end]);
    let head = Head::parse(&text);
    let origin = head.header("origin");
    // A hook request goes to the hook listener (MAR-122), past the same
    // `Origin` rule; the rest is myko's WebSocket or nothing.
    let to_hooks = hooks.filter(|_| is_hook_path(head.path()));
    let verdict = match to_hooks {
        Some(_) => check_origin(&head, allowed_origins()),
        None => check_myko(&head, ws_path, allowed_origins()),
    };
    if let Err(refusal) = verdict {
        match refusal {
            Refusal::Origin => conn_log::refused(
                "front",
                Kind::Origin,
                peer,
                &format!(
                    "{} {} with Origin {:?}, not on MARSHAL_ALLOWED_ORIGINS",
                    head.method,
                    head.path(),
                    head.headers_named("origin")
                        .find(|o| !origin_allowed(Some(o), allowed_origins()))
                        .unwrap_or("")
                ),
            ),
            Refusal::NotServed => conn_log::refused(
                "front",
                Kind::NotServed,
                peer,
                &format!(
                    "{} {} ({}): only the WebSocket on {ws_path} is served",
                    head.method,
                    head.path(),
                    origin_verdict(origin)
                ),
            ),
        }
        let (code, reason) = refusal.status();
        let reply =
            format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        client.write_all(reply.as_bytes()).await?;
        let _ = client.shutdown().await;
        return Ok(());
    }
    // myko's answer decides which line this is: 101 is an accepted WebSocket;
    // anything else (401 for a token it doesn't know, under auth) a refusal.
    let what = format!(
        "{} {} ({})",
        head.method,
        head.path(),
        origin_verdict(origin)
    );
    if let Some(hooks) = to_hooks {
        return forward_hook(
            client,
            peer,
            hooks,
            &with_peer_header(&buf, end, peer),
            &what,
        )
        .await;
    }
    let mut inner = match TcpStream::connect(upstream).await {
        Ok(inner) => inner,
        Err(e) => {
            conn_log::refused(
                "front",
                Kind::Upstream,
                peer,
                &format!("{what}: myko couldn't be reached ({e})"),
            );
            return Err(e);
        }
    };
    let _ = inner.set_nodelay(true);
    inner
        .write_all(&rewrite_target(&buf, ws_path, &paths.inner_ws))
        .await?;
    let answer = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut inner)).await {
        Ok(Ok(Some(answer))) => answer,
        Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
            conn_log::refused(
                "front",
                Kind::Upstream,
                peer,
                &format!("{what}: myko didn't answer"),
            );
            let _ = client.shutdown().await;
            return Ok(());
        }
    };
    let (reply, reply_end) = answer;
    client.write_all(&reply).await?;
    let status = response_status(&reply[..reply_end]);
    let _accepted = if status == Some(101) {
        Some(conn_log::accepted(peer, origin, inner.local_addr()?))
    } else {
        let status = status.map_or_else(|| "no status".to_string(), |s| s.to_string());
        conn_log::refused(
            "front",
            Kind::Upstream,
            peer,
            &format!("{what}: myko answered {status}"),
        );
        None
    };
    tokio::io::copy_bidirectional(&mut client, &mut inner).await?;
    Ok(())
}

/// The status code on a response head's first line.
/// Pass a hook request to the hook listener, with [`PEER_HEADER`] set
/// (MAR-133), and its reply back.
/// No line for it: it's one per tool call (MAR-112). A `/hook/wait` is held
/// open for minutes, so nothing here waits on the reply.
async fn forward_hook<S: AsyncRead + AsyncWrite + Unpin>(
    mut client: S,
    peer: SocketAddr,
    hooks: SocketAddr,
    buf: &[u8],
    what: &str,
) -> std::io::Result<()> {
    let mut inner = match TcpStream::connect(hooks).await {
        Ok(inner) => inner,
        Err(e) => {
            crate::conn_log::refused(
                "front",
                crate::conn_log::Kind::Upstream,
                peer,
                &format!("{what}: the hook listener couldn't be reached ({e})"),
            );
            let reply =
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            client.write_all(reply.as_bytes()).await?;
            let _ = client.shutdown().await;
            return Ok(());
        }
    };
    let _ = inner.set_nodelay(true);
    inner.write_all(buf).await?;
    tokio::io::copy_bidirectional(&mut client, &mut inner).await?;
    Ok(())
}

fn response_status(head: &[u8]) -> Option<u16> {
    let line = head.split(|b| *b == b'\r').next()?;
    std::str::from_utf8(line)
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Plain mode's front: accept on `listener`, gate each connection, forward to
/// myko on `upstream`. Runs forever.
pub async fn serve_plain(listener: TcpListener, upstream: SocketAddr, hooks: Option<SocketAddr>) {
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                log::warn!("[front] accept error: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        tokio::spawn(async move {
            if let Err(e) = gate_and_forward(tcp, peer, upstream, hooks).await {
                log::debug!("[front] connection from {peer} ended: {e}");
            }
        });
    }
}

/// A free loopback port for myko behind the front, when `MARSHAL_MYKO_BIND`
/// doesn't name one. myko binds it itself, so another program could take it
/// in between; startup then fails and the service restarts.
pub fn pick_loopback(ipv6: bool) -> std::io::Result<SocketAddr> {
    let any = if ipv6 { "[::1]:0" } else { "127.0.0.1:0" };
    std::net::TcpListener::bind(any)?.local_addr()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_hook_request_names_its_client_and_never_the_one_the_client_wrote() {
        let req = "POST /hook/prompt-submit HTTP/1.1\r\nHost: h\r\nX-Marshal-Peer: 203.0.113.9:1\r\n\
                   x-marshal-peer: 10.9.9.9:2\r\nContent-Length: 2\r\n\r\n{}";
        let end = req.find("\r\n\r\n").unwrap();
        let peer: SocketAddr = "192.0.2.77:50406".parse().unwrap();
        let out = String::from_utf8(with_peer_header(req.as_bytes(), end, peer)).unwrap();
        assert!(
            !out.contains("203.0.113.9") && !out.contains("10.9.9.9"),
            "{out}"
        );
        assert_eq!(out.matches("X-Marshal-Peer").count(), 1, "{out}");
        assert!(
            out.starts_with("POST /hook/prompt-submit HTTP/1.1\r\nHost: h\r\n"),
            "{out}"
        );
        assert!(
            out.ends_with("Content-Length: 2\r\nX-Marshal-Peer: 192.0.2.77:50406\r\n\r\n{}"),
            "{out}"
        );
    }

    /// The front on 6155, plain or TLS: `tls.rs` hands its decrypted stream
    /// to this same `gate_and_forward`, so one test covers both (MAR-133).
    #[tokio::test]
    async fn the_websocket_ports_front_replaces_a_hooks_claimed_peer() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = upstream.local_addr().unwrap();
        let seen = tokio::spawn(async move {
            let (mut s, _) = tokio::time::timeout(Duration::from_secs(10), upstream.accept())
                .await
                .expect("the front never connected")
                .unwrap();
            let mut got = Vec::new();
            let mut chunk = [0u8; 1024];
            while !String::from_utf8_lossy(&got).ends_with("{}") {
                let n = s.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&chunk[..n]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(got).unwrap()
        });
        let (mut client, server) = tokio::io::duplex(4096);
        let peer: SocketAddr = "198.51.100.4:3333".parse().unwrap();
        let unused: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let front = tokio::spawn(gate_and_forward(server, peer, unused, Some(at)));
        client
            .write_all(
                b"POST /hook/prompt-submit HTTP/1.1\r\nX-MARSHAL-PEER: 203.0.113.9:1\r\n\
                  Content-Length: 2\r\n\r\n{}",
            )
            .await
            .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(10), seen)
            .await
            .unwrap()
            .unwrap();
        assert!(
            got.contains("X-Marshal-Peer: 198.51.100.4:3333\r\n"),
            "{got}"
        );
        assert!(!got.contains("203.0.113.9"), "{got}");
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(10), front).await;
    }

    #[tokio::test]
    async fn the_tls_hook_forwarder_names_the_client_too() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = upstream.local_addr().unwrap();
        let seen = tokio::spawn(async move {
            let (mut s, _) = tokio::time::timeout(Duration::from_secs(10), upstream.accept())
                .await
                .expect("the forwarder never connected")
                .unwrap();
            let mut got = Vec::new();
            let mut chunk = [0u8; 1024];
            while !String::from_utf8_lossy(&got).ends_with("{}") {
                let n = s.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&chunk[..n]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(got).unwrap()
        });
        let (mut client, server) = tokio::io::duplex(4096);
        let peer: SocketAddr = "192.0.2.5:4242".parse().unwrap();
        let pass = tokio::spawn(pass_hook(server, peer, at));
        client
            .write_all(
                b"POST /hook/session-start HTTP/1.1\r\nX-Marshal-Peer: 203.0.113.9:1\r\n\
                  Content-Length: 2\r\n\r\n{}",
            )
            .await
            .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(10), seen)
            .await
            .unwrap()
            .unwrap();
        assert!(got.contains("X-Marshal-Peer: 192.0.2.5:4242\r\n"), "{got}");
        assert!(!got.contains("203.0.113.9"), "{got}");
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(10), pass).await;
    }

    use super::*;

    const WS: &str =
        "GET /myko HTTP/1.1\r\nHost: 127.0.0.1:6155\r\nUpgrade: websocket\r\nConnection: Upgrade";

    fn allowed() -> Vec<String> {
        parse_origins(" https://Marshal-01.lucid.host/ , ")
    }

    #[test]
    fn a_program_s_websocket_upgrade_passes() {
        assert_eq!(check_myko(&Head::parse(WS), "/myko", &[]), Ok(()));
        let with_query = WS.replace("/myko ", "/myko?x=1 ");
        assert_eq!(check_myko(&Head::parse(&with_query), "/myko", &[]), Ok(()));
    }

    #[test]
    fn myko_s_answer_says_whether_the_connection_was_accepted() {
        // MAR-112: 101 is an accepted line; anything else, a refusal.
        assert_eq!(
            response_status(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket"),
            Some(101)
        );
        assert_eq!(response_status(b"HTTP/1.1 401 Unauthorized"), Some(401));
        assert_eq!(response_status(b"garbage"), None);
        assert_eq!(response_status(b""), None);
    }

    #[test]
    fn a_foreign_origin_is_refused_and_a_listed_one_passes() {
        let evil = format!("{WS}\r\nOrigin: https://evil.example");
        assert_eq!(
            check_myko(&Head::parse(&evil), "/myko", &allowed()),
            Err(Refusal::Origin)
        );
        let null = format!("{WS}\r\nOrigin: null");
        assert_eq!(
            check_myko(&Head::parse(&null), "/myko", &allowed()),
            Err(Refusal::Origin)
        );
        let listed = format!("{WS}\r\norigin: https://marshal-01.lucid.host");
        assert_eq!(
            check_myko(&Head::parse(&listed), "/myko", &allowed()),
            Ok(())
        );
        // A second Origin can't hide behind an allowed first one.
        let twice = format!("{listed}\r\nOrigin: https://evil.example");
        assert_eq!(
            check_myko(&Head::parse(&twice), "/myko", &allowed()),
            Err(Refusal::Origin)
        );
    }

    #[test]
    fn mcp_and_every_other_request_is_not_served() {
        for head in [
            "POST /myko/mcp HTTP/1.1\r\nHost: x\r\nContent-Type: text/plain",
            "GET /myko/mcp HTTP/1.1\r\nHost: x\r\nUpgrade: websocket",
            "GET /myko HTTP/1.1\r\nHost: x",
            "POST /myko HTTP/1.1\r\nHost: x\r\nUpgrade: websocket",
            "GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket",
            "OPTIONS /myko/mcp HTTP/1.1\r\nHost: x",
            "",
        ] {
            assert_eq!(
                check_myko(&Head::parse(head), "/myko", &[]),
                Err(Refusal::NotServed),
                "{head:?}"
            );
        }
    }

    #[test]
    fn the_forwarded_head_names_the_secret_path_and_keeps_the_rest() {
        let head = b"GET /myko?token=1 HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\n\r\nleftover";
        let out = rewrite_target(head, "/myko", "/abc123");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "GET /abc123?token=1 HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\n\r\nleftover"
        );
    }

    #[test]
    fn the_secret_paths_are_myko_valid_and_differ() {
        let p = paths();
        for path in [&p.inner_ws, &p.inner_mcp] {
            assert!(path.starts_with('/') && path.len() == 33, "{path}");
            assert!(path[1..].chars().all(|c| c.is_ascii_hexdigit()), "{path}");
        }
        assert_ne!(p.inner_ws, p.inner_mcp);
        assert_ne!(p.inner_ws, p.public_ws);
    }

    #[test]
    fn redaction_removes_both_secrets_with_or_without_the_slash() {
        let p = paths();
        let line = format!(
            "Myko gateway: ws://127.0.0.1:1{} | MCP: {} and bare {}",
            p.inner_ws,
            p.inner_mcp,
            &p.inner_ws[1..]
        );
        let out = redact(&line);
        assert!(!out.contains(&p.inner_ws[1..]), "{out}");
        assert!(!out.contains(&p.inner_mcp[1..]), "{out}");
        assert_eq!(
            out,
            "Myko gateway: ws://127.0.0.1:1/<secret> | MCP: /<secret> and bare <secret>"
        );
        assert!(matches!(
            redact("nothing here"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn the_hook_check_is_the_origin_rule_alone() {
        let plain = Head::parse("POST /hook/wait HTTP/1.1\r\nHost: x");
        assert_eq!(check_origin(&plain, &[]), Ok(()));
        let evil =
            Head::parse("POST /hook/wait HTTP/1.1\r\nHost: x\r\nOrigin: http://localhost:3000");
        assert_eq!(check_origin(&evil, &[]), Err(Refusal::Origin));
    }
}
