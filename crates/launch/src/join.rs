//! Waiting for a launched agent to join the roster, and the join proof.
//!
//! `agent_id` is self-asserted, so any session could present a launch's
//! `launch-<uuid>`. A row counts as the launched agent only if it also runs on
//! the host the adapter reported and in the folder it reported. That isn't
//! authentication, which upstream's trust model leaves to the mesh; it keeps a
//! stray or mistaken session from being taken for the launched one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use hyphae::Gettable;
use marshal_entities::{GetAllSessionNicknames, GetAllSessions, Session, SessionNickname};
use myko::client::{ConnectionStatus, MykoClient};

use crate::{Adapter, Launched};

/// How long to wait for the launcher's own connection to the daemon.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);

/// What the roster says about a launch.
#[derive(Debug, PartialEq)]
pub enum Join<'a> {
    /// A row carries the launch's id, on the reported host and in the reported folder.
    Joined(&'a Session),
    /// No row carries the launch's id yet. The strings say why any row that
    /// carried it was refused.
    Waiting(Vec<String>),
}

/// Whether two host names are the same machine. The shim reports the full
/// `gethostname` from its own registration but only the first label from its
/// hooks (`build-03.mesh` vs `build-03`), so names are compared by first label,
/// ignoring case.
pub fn same_host(a: &str, b: &str) -> bool {
    let first = |h: &str| {
        h.trim()
            .split('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let (a, b) = (first(a), first(b));
    !a.is_empty() && a == b
}

fn same_dir(a: &str, b: &str) -> bool {
    let trim = |s: &str| {
        let t = s.trim_end_matches('/');
        if t.is_empty() { "/" } else { t }.to_string()
    };
    trim(a) == trim(b)
}

/// Find the launched agent's row: `agent_id`, plus `host.name` and `cwd` from the adapter's report.
pub fn find<'a>(sessions: &'a [Arc<Session>], agent_id: &str, launched: &Launched) -> Join<'a> {
    find_on(sessions, agent_id, launched, None)
}

/// [`find`], also taking `also_host` for the launched host. Under pairing the
/// daemon names a paired machine's rows by its pairing name (MAR-85), which
/// needn't be its hostname, so a launch on this machine passes that name.
pub fn find_on<'a>(
    sessions: &'a [Arc<Session>],
    agent_id: &str,
    launched: &Launched,
    also_host: Option<&str>,
) -> Join<'a> {
    let mut refused = Vec::new();
    for s in sessions.iter().map(|s| s.as_ref()) {
        if s.agent_id.as_deref() != Some(agent_id) {
            continue;
        }
        let host = s.host.as_ref().map(|h| h.name.as_str());
        if !host.is_some_and(|h| {
            same_host(h, &launched.host) || also_host.is_some_and(|a| same_host(h, a))
        }) {
            refused.push(format!(
                "session {} carries this launch's id but runs on {}, not {}",
                s.id.0,
                host.unwrap_or("an unreported host"),
                launched.host
            ));
            continue;
        }
        if !same_dir(&s.cwd, &launched.cwd) {
            refused.push(format!(
                "session {} carries this launch's id but runs in {}, not {}",
                s.id.0, s.cwd, launched.cwd
            ));
            continue;
        }
        return Join::Joined(s);
    }
    Join::Waiting(refused)
}

/// The daemon-assigned nickname for `s`, or the computed one before it's assigned.
pub fn nickname_of(nicknames: &[Arc<SessionNickname>], s: &Session) -> String {
    nicknames
        .iter()
        .find(|n| n.id.0 == s.id.0)
        .map(|n| n.nickname.clone())
        .unwrap_or_else(|| marshal_entities::nickname(&s.id.0))
}

/// What to add to "couldn't reach the daemon" for a `wss://` address: the
/// pin or the bearer it went without, either of which a `--tls` daemon needs.
fn tls_hint(
    address: &str,
    no_pin: bool,
    has_bearer: bool,
    sources: &marshal_tls::Sources<'_>,
) -> String {
    if !address.starts_with("wss://") {
        return String::new();
    }
    let mut hint = Vec::new();
    if no_pin {
        hint.push(marshal_tls::no_pin_message(address, sources));
    }
    if !has_bearer {
        hint.push(format!(
            "no bearer token for {address}: pair this machine (`marshal-shim pair <code>`), \
             or set {}",
            marshal_tls::TOKEN_ENV
        ));
    }
    if hint.is_empty() {
        String::new()
    } else {
        format!(" ({})", hint.join("; "))
    }
}

/// The launcher's view of the roster.
pub struct Roster {
    client: MykoClient,
    address: String,
    sessions: hyphae::Cell<Vec<Arc<Session>>, hyphae::CellImmutable>,
    nicknames: hyphae::Cell<Vec<Arc<SessionNickname>>, hyphae::CellImmutable>,
    /// This machine's pairing name, if it's paired: the host the daemon
    /// gives the rows of an agent launched here.
    paired_as: Option<String>,
}

/// A launched agent that joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    pub session_id: String,
    pub nickname: String,
}

impl Roster {
    /// Connect to the daemon at `address`, or say it couldn't, before anything starts.
    ///
    /// A `wss://` address to a `--tls` daemon goes through `marshal-tls`'s
    /// pinned tunnel with this machine's bearer, found as the shim finds them
    /// (MAR-158): the pin in `MARSHAL_TLS_PIN`, `tls-pin` or the pairing, the
    /// bearer in `MARSHAL_TOKEN`, the pairing or `local-token`.
    pub async fn connect(address: &str) -> Result<Self> {
        marshal_entities::link();
        // myko enables aws-lc-rs and marshal-tls ring, and rustls's
        // `builder()` panics with two providers unless one is installed.
        marshal_tls::install_provider();
        let sources = marshal_tls::Sources::system();
        let dial = match marshal_tls::dial(address, &sources) {
            Ok(dial) => dial,
            Err(e) => bail!("{e}, so nothing was started"),
        };
        // With no pin, a TLS proxy the system trusts still works; a `--tls`
        // daemon's self-signed certificate won't, and the timeout says why.
        let no_pin = matches!(dial, marshal_tls::Dial::NoPin(_));
        // The bearer only where it stays off the wire: over TLS or to this
        // host, as the shim decides (a plain daemon elsewhere checks none).
        let paired_as = marshal_tls::pairing(&sources)
            .map(|p| p.name)
            .filter(|n| !n.trim().is_empty());
        let bearer = dial
            .carries_bearer()
            .then(|| marshal_tls::bearer(&sources))
            .flatten();
        let dial = dial.address().to_string();
        let client = MykoClient::new();
        let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
        let nicknames = client.watch_query::<GetAllSessionNicknames>(GetAllSessionNicknames {});
        client.set_address(Some(dial));
        let has_bearer = match bearer {
            Some(token) => client.set_bearer_token(token).is_ok(),
            None => false,
        };
        let started = Instant::now();
        while !matches!(
            client.connection_status_sync(),
            ConnectionStatus::Connected(_)
        ) {
            if started.elapsed() > CONNECT_TIMEOUT {
                bail!(
                    "couldn't reach the Marshal daemon at {address} within {}s, so nothing was started{}",
                    CONNECT_TIMEOUT.as_secs(),
                    tls_hint(address, no_pin, has_bearer, &sources)
                );
            }
            tokio::time::sleep(POLL).await;
        }
        Ok(Self {
            client,
            address: address.to_string(),
            sessions,
            nicknames,
            paired_as,
        })
    }

    pub fn client(&self) -> &MykoClient {
        &self.client
    }

    /// The roster as last seen.
    pub fn sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.get()
    }

    /// Wait for the launched agent's row. Fails early if the adapter says the
    /// launch has exited, and says what may still be running on a timeout.
    pub async fn wait(
        &self,
        adapter: &dyn Adapter,
        agent_id: &str,
        launched: &Launched,
        timeout: Duration,
    ) -> Result<Joined> {
        let started = Instant::now();
        let mut last_status = Instant::now();
        loop {
            let sessions = self.sessions.get();
            // A paired machine's own agent may carry its pairing name.
            let also = self
                .paired_as
                .as_deref()
                .filter(|_| same_host(&launched.host, &crate::tmux::this_host()));
            let refused = match find_on(&sessions, agent_id, launched, also) {
                Join::Joined(s) => {
                    return Ok(Joined {
                        session_id: s.id.0.to_string(),
                        nickname: nickname_of(&self.nicknames.get(), s),
                    });
                }
                Join::Waiting(refused) => refused,
            };
            if last_status.elapsed() >= Duration::from_secs(1) {
                last_status = Instant::now();
                if adapter.status(&launched.handle)? == Some(false) {
                    bail!(
                        "the agent at {} exited before joining the roster",
                        launched.r#where
                    );
                }
            }
            if started.elapsed() > timeout {
                let mut msg = format!(
                    "no session carrying {agent_id} joined the roster at {} from {} in {} within {}s.",
                    self.address,
                    launched.host,
                    launched.cwd,
                    timeout.as_secs()
                );
                for r in &refused {
                    msg.push_str(&format!(" Refused: {r}."));
                }
                msg.push_str(&format!(
                    " It may still be running at {} (a first-run prompt, such as trusting the folder, \
                     holds a session back until it's answered).",
                    launched.r#where
                ));
                if let Some(attach) = &launched.attach {
                    msg.push_str(&format!(" See it with `{attach}`."));
                }
                msg.push_str(&format!(
                    " Stop it with `marshal-launch stop {}`.",
                    launched.handle
                ));
                bail!(msg);
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use marshal_entities::{HostInfo, SessionId};

    #[test]
    fn an_unreachable_tls_daemon_says_what_was_missing() {
        let dir = std::path::PathBuf::from("/nonexistent/config");
        let none = |_: &str| None;
        let files = |name: &str| vec![dir.join("marshal").join(name)];
        let sources = marshal_tls::Sources {
            env: &none,
            files: &files,
        };
        assert_eq!(tls_hint("ws://h:6155", true, false, &sources), "");
        assert_eq!(tls_hint("wss://h:6155", false, true, &sources), "");
        assert_eq!(
            tls_hint("wss://h:6155", true, false, &sources),
            " (no TLS pin for wss://h:6155: set MARSHAL_TLS_PIN, or put the daemon's fingerprint \
             in /nonexistent/config/marshal/tls-pin; no bearer token for wss://h:6155: pair this \
             machine (`marshal-shim pair <code>`), or set MARSHAL_TOKEN)"
        );
    }

    fn row(id: &str, host: Option<&str>, cwd: &str, agent_id: Option<&str>) -> Arc<Session> {
        let mut v = serde_json::json!({
            "id": id,
            "pid": 1,
            "cwd": cwd,
            "connectedAt": 1,
        });
        if let Some(a) = agent_id {
            v["agentId"] = a.into();
        }
        let mut s: Session = serde_json::from_value(v).unwrap();
        s.host = host.map(|h| HostInfo {
            name: h.into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        });
        assert_eq!(s.id, SessionId(Arc::from(id)));
        Arc::new(s)
    }

    fn launched() -> Launched {
        Launched {
            handle: "h".into(),
            host: "build-03".into(),
            cwd: "/w/app".into(),
            r#where: "build-03 tmux:h".into(),
            attach: None,
        }
    }

    #[test]
    fn the_row_with_the_id_on_the_host_in_the_folder_has_joined() {
        let rows = [
            row("other", Some("build-03"), "/w/app", None),
            row("mine", Some("build-03"), "/w/app/", Some("launch-1")),
        ];
        match find(&rows, "launch-1", &launched()) {
            Join::Joined(s) => assert_eq!(s.id.0.as_ref(), "mine"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn hosts_match_by_first_label_as_the_hooks_report_them() {
        assert!(same_host("build-03.mesh", "build-03"));
        assert!(same_host("Build-03", "build-03.mesh.example"));
        assert!(!same_host("build-04", "build-03"));
        assert!(!same_host("", ""));
        let rows = [row("short", Some("build-03"), "/w/app", Some("launch-1"))];
        let mut l = launched();
        l.host = "build-03.mesh".into();
        assert!(matches!(find(&rows, "launch-1", &l), Join::Joined(_)));
    }

    #[test]
    fn the_right_id_from_another_host_or_folder_is_refused() {
        let rows = [
            row("elsewhere", Some("laptop"), "/w/app", Some("launch-1")),
            row("wrong-dir", Some("build-03"), "/w/other", Some("launch-1")),
            row("no-host", None, "/w/app", Some("launch-1")),
            row("other-launch", Some("build-03"), "/w/app", Some("launch-2")),
        ];
        match find(&rows, "launch-1", &launched()) {
            Join::Waiting(refused) => {
                assert_eq!(refused.len(), 3, "{refused:?}");
                assert!(refused[0].contains("laptop"));
                assert!(refused[1].contains("/w/other"));
                assert!(refused[2].contains("unreported host"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(find(&[], "launch-1", &launched()), Join::Waiting(vec![]));
    }

    #[test]
    fn a_paired_machines_agent_under_its_pairing_name_has_joined() {
        // Under pairing the daemon names the row by the pairing (MAR-85).
        let rows = [row("mine", Some("a1"), "/w/app", Some("launch-1"))];
        assert!(matches!(
            find(&rows, "launch-1", &launched()),
            Join::Waiting(_)
        ));
        match find_on(&rows, "launch-1", &launched(), Some("a1")) {
            Join::Joined(s) => assert_eq!(s.id.0.as_ref(), "mine"),
            other => panic!("{other:?}"),
        }
        let elsewhere = [row("theirs", Some("laptop"), "/w/app", Some("launch-1"))];
        assert!(matches!(
            find_on(&elsewhere, "launch-1", &launched(), Some("a1")),
            Join::Waiting(_)
        ));
    }
}
