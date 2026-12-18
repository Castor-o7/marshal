//! Who connected to myko's port, in the journal (MAR-112).
//!
//! MAR-100 set myko's `ws_handler` target to warn. That quieted its
//! per-window statistics, and also its "Client connected" and "Client
//! disconnected" lines, the only record of a connection. Those lines named the
//! front's loopback address anyway, never the peer. So once MAR-100 was in,
//! the journal couldn't say whether a given address had connected at all.
//!
//! The front writes its own lines now, at info, which the default filter
//! keeps. Each connection gets a number, `#N`, so its lines can be read
//! together:
//!
//! - `[front] accepted #N from PEER (no Origin)`, or `(Origin "X", allowed)`:
//!   myko answered the upgrade with 101.
//! - `[front] #N from PEER is session SID`: a session registered on the
//!   connection. The cleanup sweeper asks every 3 s ([`sweep`]).
//! - `[front] closed #N from PEER after DUR`, with the session if one
//!   registered: only for a connection that named a session or lasted
//!   [`LONG_LIVED`]. A short probe that never registered gets the accepted
//!   line alone.
//! - `[front] refused PEER: REASON`: the front turned it away (an
//!   `Origin` not on the list, anything but the WebSocket path, no request
//!   head, a failed TLS handshake, a connection cap) or myko did (its status,
//!   such as 401 for a token it doesn't know).
//!
//! Why this doesn't bring back MAR-100's noise: that noise was myko's
//! per-window statistics (`ws_timing` alone about 9,600 lines an hour on
//! Murph). These lines are per connection, never per message, and a
//! connection is a shim, a probe or a browser tab: Murph's journal showed about
//! 185 connections an hour before MAR-100, at most about 430. Refusals, which
//! a scan or a flood could make many of, are limited per peer address and
//! kind: one line a minute, and a count of the rest.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use hyphae::{Gettable, Materialize};
use marshal_entities::Session;
use myko::{core::item::Eventable, server::MykoServerContext, utils::downcast_item};

/// A connection that lasted this long gets a closing line even if no session
/// registered on it.
pub const LONG_LIVED: Duration = Duration::from_secs(60);

/// Refusals from one peer address get one line per this window.
const REFUSAL_WINDOW: Duration = Duration::from_secs(60);

/// The most peer addresses the refusal limiter remembers. Past it, it forgets
/// the ones whose window has ended.
const REFUSAL_PEERS: usize = 4096;

/// What an accepted connection said about `Origin`.
pub fn origin_verdict(origin: Option<&str>) -> String {
    match origin {
        None => "no Origin".to_string(),
        Some(o) => format!("Origin {o:?}, allowed"),
    }
}

struct Open {
    number: u64,
    peer: SocketAddr,
    session: Option<Arc<str>>,
}

#[derive(Default)]
struct Table {
    /// Keyed by the front's own address on its connection to myko: the address
    /// myko records as the client's.
    open: HashMap<String, Open>,
}

fn table() -> &'static Mutex<Table> {
    static TABLE: OnceLock<Mutex<Table>> = OnceLock::new();
    TABLE.get_or_init(Mutex::default)
}

fn next_number() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Write `line` to the journal at `level`. Tests read the lines back.
fn emit(level: log::Level, line: String) {
    log::log!(level, "{line}");
    #[cfg(test)]
    tests::capture(&line);
}

fn info(line: String) {
    emit(log::Level::Info, line);
}

/// An accepted connection, from its accepted line to its closing one. Dropping
/// it writes the closing line when there is one to write.
pub struct Accepted {
    number: u64,
    peer: SocketAddr,
    inner: String,
    since: Instant,
}

/// Record and log a connection myko upgraded. `inner` is the front's address on
/// its connection to myko.
pub fn accepted(peer: SocketAddr, origin: Option<&str>, inner: SocketAddr) -> Accepted {
    let number = next_number();
    let inner = inner.to_string();
    table()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .open
        .insert(
            inner.clone(),
            Open {
                number,
                peer,
                session: None,
            },
        );
    info(format!(
        "[front] accepted #{number} from {peer} ({})",
        origin_verdict(origin)
    ));
    Accepted {
        number,
        peer,
        inner,
        since: Instant::now(),
    }
}

impl Drop for Accepted {
    fn drop(&mut self) {
        let open = table()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .open
            .remove(&self.inner);
        let session = open.and_then(|o| o.session);
        let lasted = self.since.elapsed();
        if session.is_none() && lasted < LONG_LIVED {
            return;
        }
        let (number, peer) = (self.number, self.peer);
        let lasted = format_duration(lasted);
        info(match session {
            Some(sid) => {
                format!("[front] closed #{number} from {peer} after {lasted} (session {sid})")
            }
            None => format!("[front] closed #{number} from {peer} after {lasted}"),
        });
    }
}

/// `d` as the journal shows it: `42s`, `3m05s`, `2h14m`.
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// Why a connection was refused. Each kind has its own allowance in the
/// limiter, so a port probe can't hide an `Origin` refusal from the same
/// address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// It closed before sending a request (a port check, a scan).
    Closed,
    /// No request head within the timeout, or one too long to read.
    NoRequest,
    /// An `Origin` not on `MARSHAL_ALLOWED_ORIGINS`.
    Origin,
    /// Anything but a WebSocket upgrade on the WebSocket path.
    NotServed,
    /// myko answered with something other than 101, or not at all.
    Upstream,
    /// Over a connection cap (MAR-88).
    Cap,
    /// The TLS handshake failed.
    Handshake,
}

impl Kind {
    /// An `Origin` refusal is a warning, as it was before MAR-112: it's what a
    /// web page reaching for the daemon looks like. The rest are info.
    fn level(self) -> log::Level {
        match self {
            Self::Origin => log::Level::Warn,
            _ => log::Level::Info,
        }
    }
}

/// Log a refusal of a connection from `peer` on `listener` (`front` for
/// myko's port, `hook` for the hook port's TLS listener). One line per peer
/// address and [`Kind`] a minute; the next says how many were left out, and so
/// does [`flush_refusals`] if no next one comes. `what` says what was refused
/// and why.
pub fn refused(listener: &'static str, kind: Kind, peer: SocketAddr, what: &str) {
    if let Some(left_out) = refusal_limiter().admit((peer.ip(), listener, kind), Instant::now()) {
        let more = match left_out {
            0 => String::new(),
            n => format!(
                " ({n} more like it from {} left out of the log before this)",
                peer.ip()
            ),
        };
        emit(
            kind.level(),
            format!("[{listener}] refused {peer}: {what}{more}"),
        );
    }
}

/// Log the refusals the limiter left out whose minute has ended with no line
/// to carry their count. Called on each cleanup sweep.
pub fn flush_refusals() {
    for ((ip, listener, kind), n) in refusal_limiter().expired(Instant::now()) {
        emit(
            kind.level(),
            format!("[{listener}] refused {n} more from {ip} ({kind:?}), left out of the log"),
        );
    }
}

fn refusal_limiter() -> &'static Limiter {
    static LIMITER: OnceLock<Limiter> = OnceLock::new();
    LIMITER.get_or_init(Limiter::default)
}

type Key = (IpAddr, &'static str, Kind);

/// One line per key per [`REFUSAL_WINDOW`].
#[derive(Default)]
struct Limiter {
    peers: Mutex<HashMap<Key, (Instant, u64)>>,
}

impl Limiter {
    /// `Some(n)`: log this refusal, and say `n` were left out since the last
    /// one logged. `None`: leave it out.
    fn admit(&self, key: Key, now: Instant) -> Option<u64> {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        if peers.len() >= REFUSAL_PEERS {
            // Only those with nothing left to report, so no count is lost.
            peers.retain(|_, (since, n)| *n > 0 || now.duration_since(*since) < REFUSAL_WINDOW);
        }
        match peers.get_mut(&key) {
            Some((since, left_out)) if now.duration_since(*since) < REFUSAL_WINDOW => {
                *left_out += 1;
                None
            }
            Some((since, left_out)) => {
                let n = std::mem::take(left_out);
                *since = now;
                Some(n)
            }
            None => {
                peers.insert(key, (now, 0));
                Some(0)
            }
        }
    }

    /// Take the counts left out in windows that have ended. Their keys go:
    /// the next refusal from that peer is logged at once.
    fn expired(&self, now: Instant) -> Vec<(Key, u64)> {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::new();
        peers.retain(|key, (since, n)| {
            if now.duration_since(*since) < REFUSAL_WINDOW {
                return true;
            }
            if *n > 0 {
                out.push((*key, *n));
            }
            false
        });
        out
    }
}

/// For each open connection with no session yet: the session registered on it,
/// if any. `clients` are myko's `Client` rows as (client id, address), and
/// `sessions` the roster as (session id, client id).
fn match_sessions<'a>(
    unnamed: &HashSet<String>,
    clients: impl IntoIterator<Item = (Arc<str>, Arc<str>)>,
    sessions: impl IntoIterator<Item = (Arc<str>, Arc<str>)> + 'a,
) -> Vec<(String, Arc<str>)> {
    let by_client: HashMap<Arc<str>, String> = clients
        .into_iter()
        .filter(|(_, address)| unnamed.contains(address.as_ref()))
        .map(|(id, address)| (id, address.to_string()))
        .collect();
    if by_client.is_empty() {
        return Vec::new();
    }
    sessions
        .into_iter()
        .filter_map(|(sid, client)| by_client.get(&client).map(|inner| (inner.clone(), sid)))
        .collect()
}

/// What the cleanup sweep does here, every 3 s: name new sessions on open
/// connections, and report refusal counts left out.
pub fn sweep(ctx: &MykoServerContext) {
    name_sessions(ctx);
    flush_refusals();
}

/// Name the session on each open connection that has registered one since the
/// last call, and log it.
fn name_sessions(ctx: &MykoServerContext) {
    let unnamed: HashSet<String> = table()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .open
        .iter()
        .filter(|(_, o)| o.session.is_none())
        .map(|(inner, _)| inner.clone())
        .collect();
    if unnamed.is_empty() {
        return;
    }
    let (Some(clients), Some(sessions)) = (
        ctx.registry.get("Client"),
        ctx.registry.get(Session::ENTITY_NAME_STATIC),
    ) else {
        return;
    };
    let clients = clients
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(id, item)| {
            let client = downcast_item::<myko::entities::client::Client>(&item)?;
            Some((id, client.address.clone()?))
        });
    let sessions = sessions
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(id, item)| {
            let session = downcast_item::<Session>(&item)?;
            Some((id, session.client_id.as_ref()?.0.clone()))
        });
    let found = match_sessions(&unnamed, clients, sessions);
    record_sessions(found);
}

fn record_sessions(found: Vec<(String, Arc<str>)>) {
    let mut lines = Vec::new();
    {
        let mut table = table().lock().unwrap_or_else(PoisonError::into_inner);
        for (inner, sid) in found {
            if let Some(open) = table.open.get_mut(&inner)
                && open.session.is_none()
            {
                lines.push(format!(
                    "[front] #{} from {} is session {sid}",
                    open.number, open.peer
                ));
                open.session = Some(sid);
            }
        }
    }
    for line in lines {
        info(line);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(crate) fn capture(line: &str) {
        LINES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line.to_string());
    }

    /// The captured lines that mention `needle`: tests run in parallel, so
    /// each looks only for its own peer's address.
    pub(crate) fn lines_with(needle: &str) -> Vec<String> {
        LINES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|l| l.contains(needle))
            .cloned()
            .collect()
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn an_accepted_connection_is_named_then_closed_with_its_session() {
        let peer = addr("192.0.2.7:40001");
        let inner = addr("127.0.0.1:51001");
        let conn = accepted(peer, None, inner);
        let lines = lines_with("192.0.2.7:40001");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("[front] accepted #"), "{lines:?}");
        assert!(
            lines[0].ends_with("from 192.0.2.7:40001 (no Origin)"),
            "{lines:?}"
        );

        let unnamed: HashSet<String> = [inner.to_string()].into();
        let found = match_sessions(
            &unnamed,
            [
                (Arc::from("c-other"), Arc::from("127.0.0.1:9")),
                (Arc::from("c-1"), Arc::from("127.0.0.1:51001")),
            ],
            [
                (Arc::from("s-other"), Arc::from("c-other")),
                (Arc::from("s-1"), Arc::from("c-1")),
            ],
        );
        assert_eq!(found, vec![(inner.to_string(), Arc::from("s-1"))]);
        record_sessions(found.clone());
        // Named once: a second sweep finding it again writes nothing.
        record_sessions(found);
        drop(conn);

        let lines = lines_with("192.0.2.7:40001");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[1].ends_with("from 192.0.2.7:40001 is session s-1"),
            "{lines:?}"
        );
        assert!(lines[2].starts_with("[front] closed #"), "{lines:?}");
        assert!(lines[2].ends_with("after 0s (session s-1)"), "{lines:?}");
        // Every line carries the same number.
        let number = lines[0].split_whitespace().nth(2).unwrap().to_string();
        assert!(
            lines.iter().all(|l| l.contains(&format!("{number} "))),
            "{lines:?}"
        );
    }

    #[test]
    fn a_short_probe_gets_the_accepted_line_alone() {
        let conn = accepted(
            addr("192.0.2.8:40002"),
            Some("https://marshal-01.lucid.host"),
            addr("127.0.0.1:51002"),
        );
        drop(conn);
        let lines = lines_with("192.0.2.8:40002");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(r#"(Origin "https://marshal-01.lucid.host", allowed)"#),
            "{lines:?}"
        );
    }

    #[test]
    fn refusals_are_limited_per_peer_address_and_count_what_was_left_out() {
        let limiter = Limiter::default();
        let a = ("192.0.2.9".parse().unwrap(), "front", Kind::Closed);
        let b = ("192.0.2.10".parse().unwrap(), "front", Kind::Closed);
        let a_origin = (a.0, "front", Kind::Origin);
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        assert_eq!(limiter.admit(a, t0), Some(0));
        assert_eq!(limiter.admit(a, at(1)), None);
        assert_eq!(limiter.admit(a, at(2)), None);
        // Another address, or another kind from the same one, has its own.
        assert_eq!(limiter.admit(b, at(2)), Some(0));
        assert_eq!(limiter.admit(a_origin, at(2)), Some(0));
        assert_eq!(limiter.admit(a, t0 + REFUSAL_WINDOW), Some(2));
        assert_eq!(limiter.admit(a, t0 + REFUSAL_WINDOW), None);
        // With no next refusal to carry it, the sweep reports the count.
        assert_eq!(limiter.expired(t0 + 2 * REFUSAL_WINDOW), vec![(a, 1)]);
        assert_eq!(limiter.admit(a, t0 + 2 * REFUSAL_WINDOW), Some(0));
    }

    #[test]
    fn a_refusal_names_the_peer_and_the_reason() {
        refused(
            "front",
            Kind::Origin,
            addr("192.0.2.11:40003"),
            r#"GET /myko with Origin "https://evil.example", not allowed"#,
        );
        refused(
            "front",
            Kind::Origin,
            addr("192.0.2.11:40004"),
            "GET /myko again",
        );
        let lines = lines_with("192.0.2.11");
        assert_eq!(
            lines,
            vec![
                r#"[front] refused 192.0.2.11:40003: GET /myko with Origin "https://evil.example", not allowed"#
                    .to_string()
            ]
        );
    }

    #[test]
    fn durations_read_at_a_glance() {
        assert_eq!(format_duration(Duration::from_secs(42)), "42s");
        assert_eq!(format_duration(Duration::from_secs(185)), "3m05s");
        assert_eq!(
            format_duration(Duration::from_secs(2 * 3600 + 14 * 60 + 9)),
            "2h14m"
        );
    }
}
