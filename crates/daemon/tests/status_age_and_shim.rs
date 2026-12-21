//! MAR-118 and MAR-119, against a real `CellServer` (no WS listener):
//!
//! - `SetSessionCurrentTask` stamps `current_task_at` with the daemon's clock, and clearing the
//!   status clears it. A registration keeps the stamp while the status is unchanged, stamps a new
//!   status, and ignores a client's own `current_task_at`.
//! - A registration records the shim's declared version and commit, and a later one from a shim
//!   that declares none leaves them unknown rather than keeping the old ones.
//! - MAR-150: likewise the agent's pid (`agent_pid`), kept beside the shim's own `pid`.

use std::sync::Arc;

use hyphae::{Gettable, Materialize};
use marshal_entities::{RegisterSession, Session, SessionId, SetSessionCurrentTask};
use myko::{
    command::{CommandContext, CommandHandler},
    core::item::Eventable,
    request::RequestContext,
    server::{MykoServerContext, Persister},
};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

fn setup() -> MykoServerContext {
    marshal_entities::link();
    daemon::link();
    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    let server: &'static MykoServer = Box::leak(Box::new(server));
    let _ = server;
    ctx
}

fn session(id: &str) -> Session {
    Session {
        id: SessionId(Arc::from(id)),
        client_id: None,
        agent_id: None,
        pid: 0,
        cwd: "/repo".into(),
        git_branch: None,
        current_task: None,
        session_name: None,
        activity: None,
        activity_at: None,
        kind: None,
        connected_at: 100,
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

fn cmd_ctx(ctx: &MykoServerContext, command: &str) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        None,
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    CommandContext::new(
        Arc::<str>::from(command),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

fn register(ctx: &MykoServerContext, s: Session) {
    RegisterSession { session: s }
        .execute(cmd_ctx(ctx, "RegisterSession"))
        .expect("register");
}

fn set_status(ctx: &MykoServerContext, id: &str, text: Option<&str>) {
    SetSessionCurrentTask {
        id: SessionId(Arc::from(id)),
        current_task: text.map(Arc::<str>::from),
    }
    .execute(cmd_ctx(ctx, "SetSessionCurrentTask"))
    .expect("set status");
}

fn row(ctx: &MykoServerContext, id: &str) -> Session {
    let store = ctx
        .registry
        .get(Session::ENTITY_NAME_STATIC)
        .expect("Session store");
    store
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, item)| myko::utils::downcast_item::<Session>(&item))
        .find(|s| s.id.0.as_ref() == id)
        .expect("the session's row")
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[test]
fn set_status_is_stamped_by_the_daemon_and_cleared_with_it() {
    let ctx = setup();
    register(&ctx, session("s"));
    assert_eq!(row(&ctx, "s").current_task_at, None, "no status, no stamp");

    let before = now_ms();
    set_status(&ctx, "s", Some("RAL-1: reading"));
    let after = now_ms();
    let s = row(&ctx, "s");
    assert_eq!(s.current_task.as_deref(), Some("RAL-1: reading"));
    let at = s.current_task_at.expect("stamped");
    assert!(
        (before..=after).contains(&at),
        "{before} <= {at} <= {after}"
    );

    set_status(&ctx, "s", None);
    let s = row(&ctx, "s");
    assert_eq!(s.current_task, None);
    assert_eq!(s.current_task_at, None, "cleared with the status");
}

#[test]
fn a_status_for_an_unknown_session_is_refused() {
    let ctx = setup();
    let refused = SetSessionCurrentTask {
        id: SessionId(Arc::from("nobody")),
        current_task: Some(Arc::from("x")),
    }
    .execute(cmd_ctx(&ctx, "SetSessionCurrentTask"));
    assert!(refused.is_err());
}

#[test]
fn a_registration_keeps_an_unchanged_status_s_stamp_and_never_takes_the_client_s() {
    let ctx = setup();
    // A client's own stamp, far in the past, is ignored: the daemon dates a new status.
    let mut first = session("s");
    first.current_task = Some("on the branch main".into());
    first.current_task_at = Some(1);
    let before = now_ms();
    register(&ctx, first.clone());
    let stamped = row(&ctx, "s")
        .current_task_at
        .expect("stamped at registration");
    assert!(stamped >= before, "the daemon's clock, not the client's 1");

    // The same status again (a shim reconnecting): the stamp stays, whatever the client sends.
    std::thread::sleep(std::time::Duration::from_millis(5));
    first.current_task_at = Some(now_ms() + 60_000);
    register(&ctx, first.clone());
    assert_eq!(row(&ctx, "s").current_task_at, Some(stamped));

    // A new status: stamped anew.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let mut changed = first.clone();
    changed.current_task = Some("RAL-2".into());
    register(&ctx, changed);
    let restamped = row(&ctx, "s").current_task_at.expect("stamped");
    assert!(restamped > stamped);

    // No status: no stamp.
    let mut none = first;
    none.current_task = None;
    register(&ctx, none);
    assert_eq!(row(&ctx, "s").current_task_at, None);
}

#[test]
fn the_shim_s_version_is_recorded_and_an_old_shim_s_is_unknown() {
    let ctx = setup();
    let mut new_shim = session("s");
    new_shim.shim_version = Some("0.61.0".into());
    new_shim.shim_commit = Some("ef81a734abcd".into());
    register(&ctx, new_shim);
    let s = row(&ctx, "s");
    assert_eq!(s.shim_version.as_deref(), Some("0.61.0"));
    assert_eq!(
        marshal_entities::shim_shown(&s),
        serde_json::json!({"version": "0.61.0", "commit": "ef81a734abcd"})
    );

    // The same session re-registered by a shim from before MAR-119, which sends neither: the
    // row says unknown, not the version the newer shim had.
    register(&ctx, session("s"));
    let s = row(&ctx, "s");
    assert_eq!(s.shim_version, None);
    assert_eq!(
        marshal_entities::shim_shown(&s),
        serde_json::json!({"version": "unknown", "commit": "unknown"})
    );
}

/// MAR-150: the agent's pid, as the shim declared it, is kept beside the shim's own; a setter
/// leaves it alone; a shim from before MAR-150 leaves it unknown; and it's `agentPid` on the wire.
#[test]
fn the_agent_s_pid_is_recorded_beside_the_shim_s_and_an_old_shim_s_is_unknown() {
    let ctx = setup();
    let mut new_shim = session("s");
    new_shim.pid = 4648;
    new_shim.agent_pid = Some(4574);
    register(&ctx, new_shim.clone());
    let s = row(&ctx, "s");
    assert_eq!((s.pid, s.agent_pid), (4648, Some(4574)));
    assert_eq!(
        marshal_entities::agent_pid_shown(&s),
        serde_json::json!(4574)
    );
    let wire = serde_json::to_value(&new_shim).unwrap();
    assert_eq!(wire["agentPid"], serde_json::json!(4574));
    assert_eq!(wire["pid"], serde_json::json!(4648));

    // A status set on the row doesn't touch it.
    set_status(&ctx, "s", Some("RAL-1"));
    assert_eq!(row(&ctx, "s").agent_pid, Some(4574));

    // Re-registered by a shim from before MAR-150, which sends none: unknown, not the old pid,
    // and a row without one deserializes.
    register(&ctx, session("s"));
    let s = row(&ctx, "s");
    assert_eq!(s.agent_pid, None);
    assert_eq!(
        marshal_entities::agent_pid_shown(&s),
        serde_json::json!("unknown")
    );
    let mut old_wire = serde_json::to_value(&s).unwrap();
    old_wire.as_object_mut().unwrap().remove("agentPid");
    let back: Session = serde_json::from_value(old_wire).expect("an old row");
    assert_eq!(back.agent_pid, None);
}

/// The plugins (pi, opencode, prime-agent) send `{id, currentTask}` under the id
/// `SetSessionCurrentTask`, as they did to the generated setter this replaces.
#[test]
fn the_hand_written_setter_keeps_the_wire_shape() {
    let parsed: SetSessionCurrentTask =
        serde_json::from_value(serde_json::json!({"id": "s", "currentTask": "x"}))
            .expect("the plugins' shape");
    assert_eq!(parsed.current_task.as_deref(), Some("x"));
    let cleared: SetSessionCurrentTask =
        serde_json::from_value(serde_json::json!({"id": "s", "currentTask": null})).unwrap();
    assert!(cleared.current_task.is_none());
}
