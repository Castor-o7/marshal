//! `marshal-shim roster`: print the roster as JSON for other programs.
//!
//! It only subscribes to queries. It registers no session, so reading the roster
//! doesn't change it and the reader doesn't appear on it.
//!
//! Each session's facts are split by who set them:
//!
//! - `recorded`: the daemon's record. myko fills `client_id` from the
//!   connection, and the daemon's hook listener writes a `WakeWatcher` while
//!   `/hook/wait` is held. But any connected client can also write either: it
//!   can SET a `WakeWatcher`, or SET another session's id and rebind it. So
//!   these are the daemon's record, not proof, and even when true they show a
//!   connection or a wait, not that the session behind it is working.
//! - `declared`: what the session's own software reports, including its machine,
//!   operator and `last_activity_at`. Any client can set these to anything.
//!
//! Beside the sessions, `refused_last_hour` lists what the daemon refused under
//! auth in the last hour, per principal and kind (MAR-160): an old client
//! that writes its row raw doesn't appear on the roster, and this says why.
//! Every field is the daemon's own. An empty list means none, or a daemon too
//! old to say: a daemon from before MAR-160 answers the query empty (MAR-163),
//! so `[]` doesn't prove nothing was refused. `null` means the daemon gave no
//! answer within `REFUSALS_GRACE`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::Utc;
use hyphae::Gettable;
use marshal_entities::{
    GetAllRefusals, GetAllSessionNicknames, GetAllSessions, GetAllWakeWatchers, Refusal, Session,
    SessionNickname, WakeWatcher, wake_state,
};
use myko::client::{ConnectionStatus, MykoClient, QueryMapWatch};
use serde_json::{Value, json};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);
/// How long, once the roster has come, to wait for the refusals. A daemon from
/// before MAR-160 does answer, empty (MAR-163); this bounds one that doesn't.
const REFUSALS_GRACE: Duration = Duration::from_secs(1);

fn view(
    sessions: &[Arc<Session>],
    nicknames: &[Arc<SessionNickname>],
    watchers: &[Arc<WakeWatcher>],
    refusals: Option<&[Arc<Refusal>]>,
    now_ms: i64,
) -> Value {
    let rows: Vec<Value> = sessions
        .iter()
        .map(|s| {
            let id = s.id.0.as_ref();
            let nickname = nicknames
                .iter()
                .find(|n| n.id.0.as_ref() == id)
                .map(|n| n.nickname.clone())
                .unwrap_or_else(|| marshal_entities::nickname(id));
            let waiting_until = watchers
                .iter()
                .find(|w| w.session() == id && w.until > now_ms)
                .map(|w| w.until);
            json!({
                "session_id": id,
                "nickname": nickname,
                "wake": wake_state(s, watchers, now_ms).as_str(),
                "recorded": {
                    // The row is bound to a connection. It can outlast that
                    // connection until the daemon's sweep reaps it.
                    "bound_to_connection": s.client_id.is_some(),
                    // MAR-118: when the status was set, stamped by the daemon's clock
                    // (a client's own value is ignored), and its age.
                    "current_task_at": s.current_task_at,
                    "current_task_age_s": marshal_entities::status_age_s(s, now_ms),
                    "waiting": waiting_until.is_some(),
                    "waiting_until": waiting_until,
                    // MAR-165: its last turn ended on its usage limit and it
                    // hasn't run since; `until` is the reset, when known.
                    "usage_limited": s.usage_limited_at.map(|since| serde_json::json!({
                        "since": since,
                        "until": s.usage_limited_until,
                    })),
                },
                "declared": {
                    "machine": s.host.as_ref().map(|h| h.name.as_str()),
                    "operator": s.operator,
                    "activity": s.activity,
                    "activity_at": s.activity_at,
                    "last_activity_at": s.last_activity_at,
                    "last_tool": s.last_tool,
                    "last_tool_at": s.last_tool_at,
                    "connected_at": s.connected_at,
                    "current_task": s.current_task,
                    "session_name": s.session_name,
                    "kind": s.kind,
                    "project": s.project,
                    "cwd": s.cwd,
                    "git_branch": s.git_branch,
                    // The shim's own pid; `agent_pid` is the agent's (MAR-150), "unknown" if
                    // its shim didn't say.
                    "pid": s.pid,
                    "agent_pid": marshal_entities::agent_pid_shown(s),
                    "channels_enabled": s.channels_enabled,
                    // MAR-114: since when its wait hook can't reach the daemon.
                    "waiter_unreachable_since": s.waiter_unreachable_since,
                    "harness": s.harness,
                    // MAR-119: the shim that registered it; "unknown" if it said none.
                    "shim": marshal_entities::shim_shown(s),
                    // MUS-3: a claimed role, which reaches this session by name.
                    "role": s.identity.as_deref().filter(|i| *i != "none"),
                },
            })
        })
        .collect();
    let refused = refusals.map(|refusals| {
        let mut refusals: Vec<&Arc<Refusal>> = refusals.iter().collect();
        refusals.sort_by(|a, b| b.last_at.cmp(&a.last_at).then(a.id.0.cmp(&b.id.0)));
        refusals
            .into_iter()
            .map(|r| {
                json!({
                    "principal": r.principal,
                    "kind": r.kind,
                    "count": r.count,
                    "since": r.since,
                    "last_at": r.last_at,
                    "advice": r.advice,
                })
            })
            .collect::<Vec<_>>()
    });
    json!({ "read_at": now_ms, "sessions": rows, "refused_last_hour": refused })
}

pub async fn run() -> Result<()> {
    marshal_entities::link();
    let client = MykoClient::new();
    // `_state` watches carry the daemon's first answer as its own signal, so an
    // empty roster is a fact once it's arrived, not a wait (MAR-57).
    let sessions = client.watch_query_map_state::<GetAllSessions>(GetAllSessions {});
    let nicknames =
        client.watch_query_map_state::<GetAllSessionNicknames>(GetAllSessionNicknames {});
    let watchers = client.watch_query_map_state::<GetAllWakeWatchers>(GetAllWakeWatchers {});
    let refusals = client.watch_query_map_state::<GetAllRefusals>(GetAllRefusals {});
    let address = crate::daemon_address();
    crate::tls_link::connect(&client, address.clone());

    let started = Instant::now();
    while !(sessions.ready().get() && nicknames.ready().get() && watchers.ready().get()) {
        if started.elapsed() > CONNECT_TIMEOUT {
            if matches!(
                client.connection_status_sync(),
                ConnectionStatus::Connected(_)
            ) {
                bail!("connected to {address}, but it sent no roster within {CONNECT_TIMEOUT:?}");
            }
            bail!("couldn't reach the daemon at {address} within {CONNECT_TIMEOUT:?}");
        }
        tokio::time::sleep(POLL).await;
    }

    let grace = Instant::now();
    while !refusals.ready().get() && grace.elapsed() < REFUSALS_GRACE {
        tokio::time::sleep(POLL).await;
    }
    let refusals = refusals.ready().get().then(|| values(&refusals));

    let mut sessions = values(&sessions);
    // A map has no order of its own: list sessions oldest connection first.
    sessions
        .sort_by(|a, b| (a.connected_at, a.id.0.as_ref()).cmp(&(b.connected_at, b.id.0.as_ref())));
    let output = view(
        &sessions,
        &values(&nicknames),
        &values(&watchers),
        refusals.as_deref(),
        Utc::now().timestamp_millis(),
    );
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn values<T: hyphae::CellValue>(watch: &QueryMapWatch<T>) -> Vec<Arc<T>> {
    watch.map().snapshot().into_iter().map(|(_, v)| v).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use marshal_entities::{HostInfo, SessionId, WakeWatcherId};

    fn session() -> Arc<Session> {
        Arc::new(Session {
            id: SessionId(Arc::from("a")),
            client_id: None,
            pid: 7,
            cwd: "/w".into(),
            git_branch: None,
            current_task: Some("anything at all".into()),
            session_name: None,
            activity: Some("idle".into()),
            activity_at: Some(3),
            kind: None,
            connected_at: 1,
            last_activity_at: Some(2),
            last_tool: None,
            last_tool_at: None,
            operator: Some("op".into()),
            host: Some(HostInfo {
                name: "host-a".into(),
                os: String::new(),
                arch: String::new(),
            }),
            project: None,
            channels_enabled: None,
            acks_pushes: None,
            current_task_at: None,
            agent_pid: None,
            shim_version: None,
            shim_commit: None,
            waiter_unreachable_since: None,
            last_heard_at: None,
            agent_id: None,
            harness: None,
            identity: None,
            usage_limited_at: None,
            usage_limited_until: None,
        })
    }

    #[test]
    fn claims_are_kept_apart_from_the_daemons_record() {
        let v = view(&[session()], &[], &[], Some(&[]), 100);
        let row = &v["sessions"][0];
        assert_eq!(v["read_at"], 100);
        assert_eq!(row["declared"]["machine"], "host-a");
        assert!(row["recorded"].get("machine").is_none());
        assert!(row["recorded"].get("operator").is_none());
        assert_eq!(row["declared"]["current_task"], "anything at all");
        assert_eq!(row["declared"]["last_activity_at"], 2);
        // MAR-58: when the activity last changed sits beside it, as a claim.
        assert_eq!(row["declared"]["activity"], "idle");
        assert_eq!(row["declared"]["activity_at"], 3);
        assert!(row["recorded"].get("activity_at").is_none());
        assert!(row["recorded"].get("current_task").is_none());
        assert!(row["recorded"].get("last_activity_at").is_none());
        // MAR-119: a shim that declared no version reads as unknown, never as current.
        assert_eq!(row["declared"]["shim"]["version"], "unknown");
        assert_eq!(row["declared"]["shim"]["commit"], "unknown");
    }

    /// MAR-118: the status's stamp is the daemon's record, with its age beside it.
    #[test]
    fn a_status_s_stamp_and_age_are_recorded() {
        let mut s = (*session()).clone();
        s.current_task_at = Some(40_000);
        s.shim_version = Some("0.61.0".into());
        let v = view(&[Arc::new(s)], &[], &[], Some(&[]), 100_500);
        let row = &v["sessions"][0];
        assert_eq!(row["recorded"]["current_task_at"], 40_000);
        assert_eq!(row["recorded"]["current_task_age_s"], 60);
        assert!(row["declared"].get("current_task_at").is_none());
        assert_eq!(row["declared"]["shim"]["version"], "0.61.0");
    }

    #[test]
    fn refusals_are_listed_newest_first_and_null_without_an_answer() {
        // MAR-160: the daemon's own fields only, newest first.
        let refusal = |principal: &str, kind: &str, last_at: i64| {
            Arc::new(Refusal {
                id: marshal_entities::RefusalId(Arc::from(format!("{kind}:{principal}"))),
                principal: principal.into(),
                kind: kind.into(),
                advice: marshal_entities::refusal_advice(kind).into(),
                count: 3,
                since: 10,
                last_at,
            })
        };
        let refusals = [
            refusal("laptop", marshal_entities::REFUSED_NOT_HELD, 40),
            refusal("unpaired", marshal_entities::REFUSED_RAW_SESSION_WRITE, 90),
        ];
        let v = view(&[session()], &[], &[], Some(&refusals), 100);
        let listed = v["refused_last_hour"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["principal"], "unpaired");
        assert_eq!(listed[0]["kind"], "raw-session-write");
        assert_eq!(listed[0]["count"], 3);
        assert!(
            listed[0]["advice"]
                .as_str()
                .unwrap()
                .contains("RegisterSession")
        );
        assert_eq!(listed[1]["principal"], "laptop");
        let none = view(&[session()], &[], &[], Some(&[]), 100);
        assert_eq!(
            none["refused_last_hour"],
            json!([]),
            "plain mode, or a daemon too old to say"
        );
        let old = view(&[session()], &[], &[], None, 100);
        assert!(
            old["refused_last_hour"].is_null(),
            "no answer within the grace"
        );
    }

    #[test]
    fn waiting_comes_from_a_current_watcher() {
        let watcher = |until| {
            Arc::new(WakeWatcher {
                id: WakeWatcherId(Arc::from("a")),
                until,
                session_id: None,
            })
        };
        let v = view(&[session()], &[], &[watcher(101)], Some(&[]), 100);
        assert_eq!(v["sessions"][0]["wake"], "waiting");
        assert_eq!(v["sessions"][0]["recorded"]["waiting_until"], 101);
        let v = view(&[session()], &[], &[watcher(100)], Some(&[]), 100);
        assert_eq!(v["sessions"][0]["wake"], "none");
        assert_eq!(v["sessions"][0]["recorded"]["waiting"], false);
    }
}
