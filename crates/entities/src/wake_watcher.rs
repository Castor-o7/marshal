//! `WakeWatcher`: the daemon's record that a session can be woken: a held
//! `/hook/wait`, or a Codex bridge that can start a turn for it.
//!
//! This is separate from `Session`, which each session writes for itself. The
//! daemon's hook listener writes this one, but any connected client can also
//! write one, so it's the daemon's record, not proof.
//!
//! A session can have more than one wake path, and each path has a record of
//! its own (MAR-4), so ending one path leaves the others. A held `/hook/wait`'s
//! record has the session id as its `id` and no `session_id`, as all records
//! did before, so older readers still see Claude's waiters. A Codex bridge's
//! record has its own `id` (see [`WakeWatcher::bridge_id`]) and names its
//! session in `session_id`. Use [`WakeWatcher::session`] to find the session.

use std::sync::Arc;

use myko::myko_item;
use myko::prelude::{EventPublishing as _, Querying as _, RegistryScoped as _, RequestScoped as _};

use crate::Session;

#[myko_item]
pub struct WakeWatcher {
    /// When this record stops counting, in ms since the epoch. A waiter that
    /// vanishes without the daemon noticing stops counting by itself. Records
    /// aren't persisted, because a wait doesn't outlive the daemon.
    pub until: i64,
    /// The session this path can wake, when the record's `id` isn't that
    /// session's id: a Codex bridge's record (MAR-4). Absent on a held
    /// `/hook/wait`'s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<crate::SessionId>,
}

impl WakeWatcher {
    /// The session this record says can be woken.
    pub fn session(&self) -> &str {
        self.session_id
            .as_ref()
            .map_or(self.id.0.as_ref(), |s| s.0.as_ref())
    }

    /// The record id for one Codex bridge's wake path to `session`. `bridge`
    /// names the bridge process, so a bridge that has handed over wake
    /// leadership ends only its own record, not the new leader's.
    pub fn bridge_id(session: &str, bridge: &str) -> String {
        format!("{session}#bridge:{bridge}")
    }
}

/// Whether a message would wake a session, as far as Marshal can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeState {
    /// Observed (MAR-165): its last turn ended on its usage limit, through
    /// Claude Code's `StopFailure` hook, and it hasn't run since. It runs
    /// nothing until its usage resets and Claude Code continues it, or its
    /// operator prompts it, so a waiter it still holds can't wake it.
    Limited,
    /// Observed: the daemon has a current waiter for this session.
    Waiting,
    /// Declared: the session says it has a live channel. Not observed.
    Channel,
    /// Declared: its Claude wait hook can't reach the daemon (MAR-114), so
    /// nothing will wake it, though its MCP shim is connected. It'll see mail
    /// only if someone types to it, and its hooks may not deliver that either.
    Unreachable,
    /// Declared: it reports a turn in progress. Claude Code's wait hook starts
    /// again when the turn ends, so having no waiter now isn't a fault.
    Busy,
    /// No sign that a message would wake it. It'll see the mail on its next turn,
    /// if it has one.
    None,
}

impl WakeState {
    pub fn as_str(self) -> &'static str {
        match self {
            WakeState::Limited => "limited",
            WakeState::Waiting => "waiting",
            WakeState::Channel => "channel",
            WakeState::Unreachable => "unreachable",
            WakeState::Busy => "busy",
            WakeState::None => "none",
        }
    }
}

/// Work out a session's wake state. Pure, so each reader gets the same answer.
pub fn wake_state(session: &Session, watchers: &[Arc<WakeWatcher>], now_ms: i64) -> WakeState {
    if session.usage_limited_at.is_some() {
        return WakeState::Limited;
    }
    let waiting = watchers
        .iter()
        .any(|w| w.session() == session.id.0.as_ref() && w.until > now_ms);
    if waiting {
        WakeState::Waiting
    } else if session.client_id.is_some() && session.channels_enabled == Some(true) {
        WakeState::Channel
    } else if session.waiter_unreachable_since.is_some() {
        WakeState::Unreachable
    } else if session.activity.as_deref() == Some("busy") {
        WakeState::Busy
    } else {
        WakeState::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionId;
    use myko::entities::client::ClientId;

    fn session(id: &str) -> Session {
        Session {
            id: SessionId(Arc::from(id)),
            client_id: None,
            agent_id: None,
            pid: 0,
            cwd: String::new(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: None,
            activity_at: None,
            kind: None,
            connected_at: 0,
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
        }
    }

    fn watcher(id: &str, until: i64) -> Arc<WakeWatcher> {
        Arc::new(WakeWatcher {
            id: WakeWatcherId(Arc::from(id)),
            until,
            session_id: None,
        })
    }

    fn bridge_watcher(session: &str, bridge: &str, until: i64) -> Arc<WakeWatcher> {
        Arc::new(WakeWatcher {
            id: WakeWatcherId(Arc::from(WakeWatcher::bridge_id(session, bridge))),
            until,
            session_id: Some(crate::SessionId(Arc::from(session))),
        })
    }

    #[test]
    fn a_session_parked_on_its_usage_limit_is_limited_whatever_else_it_holds() {
        let mut s = session("s");
        s.usage_limited_at = Some(1);
        s.activity = Some("busy".into());
        let held = [watcher("s", i64::MAX)];
        assert_eq!(wake_state(&s, &held, 0), WakeState::Limited);
        assert_eq!(WakeState::Limited.as_str(), "limited");
        s.usage_limited_at = None;
        assert_eq!(wake_state(&s, &held, 0), WakeState::Waiting);
    }

    #[test]
    fn a_bridge_record_counts_for_the_session_it_names() {
        let w = bridge_watcher("a", "b1", 101);
        assert_eq!(w.session(), "a");
        assert_eq!(
            wake_state(&session("a"), std::slice::from_ref(&w), 100),
            WakeState::Waiting
        );
        assert_eq!(wake_state(&session("b1"), &[w], 100), WakeState::None);
    }

    #[test]
    fn a_hook_wait_record_is_keyed_by_its_session_as_before() {
        let w = watcher("a", 101);
        assert_eq!(w.session(), "a");
        let json = serde_json::to_value(&*w).unwrap();
        assert!(json.get("sessionId").is_none() && json.get("session_id").is_none());
    }

    #[test]
    fn a_current_waiter_counts_and_an_expired_one_does_not() {
        let s = session("a");
        assert_eq!(
            wake_state(&s, &[watcher("a", 101)], 100),
            WakeState::Waiting
        );
        assert_eq!(wake_state(&s, &[watcher("a", 100)], 100), WakeState::None);
    }

    #[test]
    fn another_sessions_waiter_does_not_count() {
        assert_eq!(
            wake_state(&session("a"), &[watcher("b", 101)], 100),
            WakeState::None
        );
    }

    #[test]
    fn a_channel_needs_a_connection() {
        let mut s = session("a");
        s.channels_enabled = Some(true);
        assert_eq!(wake_state(&s, &[], 0), WakeState::None);
        s.client_id = Some(ClientId(Arc::from("c")));
        assert_eq!(wake_state(&s, &[], 0), WakeState::Channel);
    }

    #[test]
    fn a_session_whose_waiter_cant_reach_the_daemon_is_unreachable_not_none() {
        // MAR-114: a1's session showed "none", which reads as "not waiting
        // right now", when its waiter was polling an address that no longer
        // reached the daemon.
        let mut s = session("a");
        s.client_id = Some(ClientId(Arc::from("c")));
        s.activity = Some("idle".into());
        assert_eq!(wake_state(&s, &[], 0), WakeState::None);
        s.waiter_unreachable_since = Some(1);
        assert_eq!(wake_state(&s, &[], 0), WakeState::Unreachable);
        assert_eq!(WakeState::Unreachable.as_str(), "unreachable");
        // Its hooks can't deliver during a turn either, so busy doesn't hide it.
        s.activity = Some("busy".into());
        assert_eq!(wake_state(&s, &[], 0), WakeState::Unreachable);
        // A waiter that does reach the daemon (one that took over) wins.
        assert_eq!(
            wake_state(&s, &[watcher("a", 101)], 100),
            WakeState::Waiting
        );
    }

    #[test]
    fn a_busy_session_is_not_reported_as_unwakeable() {
        let mut s = session("a");
        s.activity = Some("busy".into());
        assert_eq!(wake_state(&s, &[], 0), WakeState::Busy);
    }
}
