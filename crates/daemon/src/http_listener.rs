//! marshal's own minimal plain-HTTP listener for the Claude Code
//! `/hook/*` endpoints.
//!
//! Deliberately separate from myko's listener. Stock myko serves
//! `/myko/mcp` (WS + HTTP MCP) on its own port and we do **not** fork it
//! to bolt on extra routes. The hooks need a dumb plain-HTTP endpoint a
//! curl one-liner POSTs raw hook JSON to, so marshal binds a second port
//! and shares the server's `Arc<MykoServerContext>` — same registry, same
//! event log, no second source of truth.
//!
//! The HTTP handling is intentionally tiny: HTTP/1.1, `Content-Length`
//! bodies only (curl `--data-binary @-` always sends one), one request
//! per connection, `Connection: close`. Hook bodies are a few hundred
//! bytes; anything fancier would be a dependency we don't need.

use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::watch;

use myko::server::MykoServerContext;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::hooks;

/// Hard cap on a hook request body. Claude Code hook payloads are small;
/// this only exists so a malformed/hostile `Content-Length` can't make us
/// allocate unboundedly.
const MAX_BODY: usize = 256 * 1024;

/// `/hook/wait` bounds: how long one long-poll is held when the caller names
/// no `timeout`, the most it may ask for, and how often the inbox is checked.
const WAIT_DEFAULT_SECS: u64 = 240;
const WAIT_MAX_SECS: u64 = 600;
const WAIT_POLL: Duration = Duration::from_millis(500);

/// Header on a wait the daemon ended because it's stopping, so the waiter can
/// back off quietly rather than report the daemon unreachable.
pub const RESTARTING_HEADER: &str = "X-Marshal-Restarting";

/// Run the hook listener forever. Spawn on a tokio task.
pub async fn run(bind: SocketAddr, ctx: Arc<MykoServerContext>) -> std::io::Result<()> {
    // Held for as long as the listener runs. Dropped, it would make every held
    // wait's `stopping.changed()` return at once, and the wait loop would spin.
    let (_never_stopping, stopping) = watch::channel(false);
    run_until(bind, ctx, stopping).await
}

/// [`run`], ending every held wait once `stopping` turns true, with an empty
/// reply marked by [`RESTARTING_HEADER`].
pub async fn run_until(
    bind: SocketAddr,
    ctx: Arc<MykoServerContext>,
    stopping: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind).await?;
    serve_until(listener, ctx, stopping).await
}

/// [`run_until`] on an already-bound listener, so a test can bind port 0 and
/// keep the port it got, with no window for another process to take it (MAR-21).
pub async fn serve_until(
    listener: TcpListener,
    ctx: Arc<MykoServerContext>,
    stopping: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let bind = listener.local_addr()?;
    log::info!("marshal hook listener on http://{bind} (/hook/*)");
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                log::warn!("[hook] accept error: {e}");
                continue;
            }
        };
        let ctx = ctx.clone();
        let stopping = stopping.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, peer, ctx, stopping).await {
                log::debug!("[hook] connection error: {e}");
            }
        });
    }
}

async fn handle_conn(
    mut stream: TcpStream,
    peer: SocketAddr,
    ctx: Arc<MykoServerContext>,
    stopping: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];

    // Read until the end of headers.
    let header_end = loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            // Connection closed before a complete header block.
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_BODY + 8192 {
            return write_response(&mut stream, 413, "payload too large").await;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut rl = request_line.split_whitespace();
    let method = rl.next().unwrap_or("");
    let target = rl.next().unwrap_or("");

    let content_length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(MAX_BODY);

    // Body bytes already buffered past the header terminator, plus any
    // remainder up to Content-Length.
    let body_start = header_end + 4;
    let mut body: Vec<u8> = buf
        .get(body_start..)
        .map(|s| s.to_vec())
        .unwrap_or_default();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    // A browser's request carries an `Origin`; a hook's (curl, the shim) has none.
    // Only an origin `MARSHAL_ALLOWED_ORIGINS` lists gets in (MAR-102), so a web
    // page can't drive the hook endpoints with a "simple" cross-origin POST.
    if crate::front::check_origin(
        &crate::front::Head::parse(&head),
        crate::front::allowed_origins(),
    )
    .is_err()
    {
        log::warn!(
            "[hook] refused {method} {path}: its Origin isn't allowed (MARSHAL_ALLOWED_ORIGINS)"
        );
        return write_response(&mut stream, 403, "forbidden").await;
    }

    if method != "POST" {
        return write_response(&mut stream, 405, "method not allowed").await;
    }

    // Pairing (MAR-24): exchange a one-time invite for a token. Only with a
    // store, which the daemon has with --tls. Needs no token: it's how a
    // machine gets one.
    if path == "/pair" {
        return handle_pair(&mut stream, &body).await;
    }

    // With a pairing store (MAR-81), every hook request carries a token the
    // daemon knows: the host's own local token, or a paired machine's. Its
    // owner is the caller the handlers bind sessions to.
    let caller = match verify_caller(&head) {
        Ok(caller) => caller,
        Err(why) => {
            return write_response_with(&mut stream, 401, "WWW-Authenticate: Bearer\r\n", why)
                .await;
        }
    };

    let request = hooks::HookRequest {
        peer: Some(client_peer(peer, &head)),
        path: path.to_string(),
    };
    if path == "/hook/wait" {
        return handle_wait(stream, query, &body, &ctx, stopping, caller, request).await;
    }

    match hooks::with_request(request, || {
        hooks::with_caller(caller, || hooks::dispatch(path, query, &body, &ctx))
    }) {
        Some(outcome) if outcome.status != 200 => {
            write_response(&mut stream, outcome.status, &outcome.body).await
        }
        Some(outcome) => {
            // A caller that says it will ack (`ack=client`) gets the ids in
            // `X-Marshal-Ack-V1` and acks once it has printed the mail; until then a
            // lease keeps the mail from being offered twice, and it's offered
            // again if the ack never comes. Flushing the reply here doesn't prove
            // it arrived: the hook may be killed at its timeout, or a proxy hop
            // may drop it.
            let client_acks = query.split('&').any(|kv| kv == "ack=client");
            if client_acks && let Some((_, ids)) = &outcome.deferred_ack {
                let header = ack_header(ids);
                return write_response_with(&mut stream, 200, &header, &outcome.body).await;
            }
            write_response(&mut stream, 200, &outcome.body).await?;
            // At-least-once inbox: ack the surfaced messages ONLY after the
            // response was successfully written + flushed above. If that write
            // failed (curl gone / `--max-time` elapsed), the `?` bailed and we
            // never reach here, so the messages stay unread and re-surface next
            // turn — never acked-but-unseen.
            if let Some((session, ids)) = outcome.deferred_ack {
                hooks::ack_surfaced(&ctx, &session, ids);
            }
            Ok(())
        }
        None => write_response(&mut stream, 404, "not found").await,
    }
}

/// The client a request is from (MAR-133): the connection's peer, unless that
/// is loopback and the request names one in `X-Marshal-Peer`, which a front
/// on this host sets after removing any the client sent. From any other peer
/// the header is ignored, so a machine can't name another address; a process
/// on this host could, and is inside the loopback trust boundary already.
pub fn client_peer(peer: SocketAddr, head: &str) -> SocketAddr {
    if !peer.ip().is_loopback() {
        return peer;
    }
    crate::front::Head::parse(head)
        .header(crate::front::PEER_HEADER)
        .and_then(|v| v.parse().ok())
        .unwrap_or(peer)
}

/// The request's verified principal (MAR-81): `Ok(None)` with no pairing
/// store (plain mode, nothing to check against), `Ok(Some(..))` for a token
/// the store knows, and the reason otherwise.
fn verify_caller(head: &str) -> Result<Option<myko_auth::Principal>, &'static str> {
    let Some(store) = crate::pairing::store() else {
        return Ok(None);
    };
    let token = head
        .split("\r\n")
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("authorization"))
        .and_then(|(_, v)| v.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let Some(token) = token else {
        return Err(
            "the hook listener needs a token: the daemon host's local token (local-token in the \
             config directory) or this machine's pairing (marshal-shim pair)",
        );
    };
    let Some(name) = store.verify(token) else {
        return Err(
            "the hook listener doesn't know this token: pair again, or read the daemon \
                    host's current local-token",
        );
    };
    Ok(Some(myko_auth::Principal {
        issuer: crate::pairing::ISSUER.into(),
        subject: name,
        kind: myko_auth::PrincipalKind::Agent,
    }))
}

/// `POST /pair` with `{"invite": "<secret>"}`: a fresh token for the invite's
/// name, once. An unknown, spent or expired invite gets 401, and a daemon
/// with no pairing store (plain mode) 404.
async fn handle_pair(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    let Some(store) = crate::pairing::store() else {
        return write_response(stream, 404, "not found").await;
    };
    let secret = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("invite").and_then(|s| s.as_str()).map(str::to_string));
    let Some(secret) = secret.filter(|s| !s.is_empty()) else {
        return write_response(stream, 400, "expected {\"invite\": \"...\"}").await;
    };
    match store.redeem(&secret) {
        Ok(Some((name, token))) => {
            log::info!("[pairing] a machine paired as {name} with a one-time invite");
            let body = serde_json::json!({ "name": name, "token": token }).to_string();
            write_response(stream, 200, &body).await
        }
        Ok(None) => {
            log::warn!("[pairing] refused an unknown, spent or expired invite");
            write_response(stream, 401, "unknown, spent or expired invite").await
        }
        Err(e) => {
            log::warn!("[pairing] can't read the invites: {e}");
            write_response(stream, 500, "can't read the invites").await
        }
    }
}

/// `/hook/wait`: hold the request until the session has an unread direct
/// message (respond with it, then ack) or `timeout` seconds pass (respond
/// empty). The caller sends nothing after its request, so the socket turning
/// readable means it went away — stop then, before a message is written into
/// a dead connection and acked as delivered.
async fn handle_wait(
    mut stream: TcpStream,
    query: &str,
    body: &[u8],
    ctx: &Arc<MykoServerContext>,
    mut stopping: watch::Receiver<bool>,
    caller: Option<myko_auth::Principal>,
    request: hooks::HookRequest,
) -> std::io::Result<()> {
    let begun = hooks::with_request(request, || {
        hooks::with_caller(caller, || hooks::begin_wait(query, body, ctx))
    });
    let (sid, cmd_ctx) = match begun {
        Ok(Some(pair)) => pair,
        Ok(None) => return write_response(&mut stream, 200, "").await,
        Err(refused) => return write_response(&mut stream, refused.status, &refused.body).await,
    };
    let secs = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("timeout="))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(WAIT_DEFAULT_SECS)
        .min(WAIT_MAX_SECS);
    let client_acks = query.split('&').any(|kv| kv == "ack=client");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    let mut probe = [0u8; 64];
    let restarting = format!("{RESTARTING_HEADER}: 1\r\n");
    loop {
        if *stopping.borrow() {
            // No end_wait here: the daemon is about to exit, and WakeWatcher
            // records aren't persisted, so the record goes with it.
            return write_response_with(&mut stream, 200, &restarting, "").await;
        }
        hooks::mark_waiting_now(&cmd_ctx, &sid);
        if let Some(outcome) = hooks::poll_wait(&cmd_ctx, &sid) {
            hooks::end_wait(&cmd_ctx, &sid);
            // A client that says it will ack does so once it has handed the
            // mail on, which a written response alone can't tell us.
            if client_acks {
                let ids = outcome.deferred_ack.map(|(_, ids)| ids).unwrap_or_default();
                let header = ack_header(&ids);
                return write_response_with(&mut stream, 200, &header, &outcome.body).await;
            }
            write_response(&mut stream, 200, &outcome.body).await?;
            if let Some((session, ids)) = outcome.deferred_ack {
                hooks::ack_surfaced(ctx, &session, ids);
            }
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return write_response(&mut stream, 200, "").await;
        }
        tokio::select! {
            _ = tokio::time::sleep(WAIT_POLL) => {}
            _ = stopping.changed() => {}
            _ = stream.read(&mut probe) => {
                hooks::end_wait(&cmd_ctx, &sid);
                return Ok(());
            }
        }
    }
}

pub(crate) fn ack_header(ids: &[marshal_entities::MessageId]) -> String {
    let ids: Vec<&str> = ids.iter().map(|id| id.0.as_ref()).collect();
    let encoded = serde_json::to_string(&ids)
        .expect("string list serializes")
        .replace('\u{7f}', "\\u007f");
    format!("X-Marshal-Ack-V1: {encoded}\r\n")
}

async fn write_response(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    write_response_with(stream, status, "", body).await
}

async fn write_response_with(
    stream: &mut TcpStream,
    status: u16,
    extra_headers: &str,
    body: &str,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n{extra_headers}\r\n",
        body.len(),
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

/// First index of `needle` in `haystack`, or `None`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::client_peer;
    use std::net::SocketAddr;

    const HEAD: &str = "POST /hook/session-start HTTP/1.1\r\nX-Marshal-Peer: 192.0.2.77:50406";

    #[test]
    fn a_lan_peer_cannot_name_another_address() {
        let lan: SocketAddr = "192.168.1.20:40000".parse().unwrap();
        assert_eq!(client_peer(lan, HEAD), lan);
    }

    #[test]
    fn the_front_on_loopback_names_the_client() {
        let front: SocketAddr = "127.0.0.1:51000".parse().unwrap();
        assert_eq!(
            client_peer(front, HEAD),
            "192.0.2.77:50406".parse().unwrap()
        );
        let v6: SocketAddr = "[::1]:51000".parse().unwrap();
        assert_eq!(client_peer(v6, HEAD), "192.0.2.77:50406".parse().unwrap());
    }

    #[test]
    fn loopback_without_a_usable_header_is_itself() {
        let local: SocketAddr = "127.0.0.1:51000".parse().unwrap();
        assert_eq!(client_peer(local, "POST /hook/x HTTP/1.1"), local);
        assert_eq!(
            client_peer(local, "POST /hook/x HTTP/1.1\r\nX-Marshal-Peer: nonsense"),
            local
        );
    }
}
