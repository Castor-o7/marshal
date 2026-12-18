//! MAR-136: every write of a Session row goes through one lock.
//!
//! The setters, registration and the daemon's stamps each read the whole row
//! and write it all back. Unserialised, two writers of different fields on one
//! row lose one's change, and a setter that read a row before it was reaped or
//! forgotten writes it back after.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hyphae::{Gettable, Materialize};
use marshal_entities::{
    LeaveSession, MessageOffer, MessageOfferId, RegisterSession, Session, SessionId,
    SetSessionActivity, SetSessionActivityAt, SetSessionCurrentTask, SetSessionGitBranch,
    SetSessionLastActivityAt, SetSessionLastTool, SetSessionLastToolAt, SetSessionSessionName,
    SetSessionWaiterUnreachableSince,
};
use myko::{
    command::{CommandContext, CommandHandler, CommandIdStatic},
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
    Box::leak(Box::new(server));
    ctx
}

fn session(id: &str) -> Session {
    serde_json::from_value(serde_json::json!({
        "id": id, "pid": 0, "cwd": "/repo", "connectedAt": 100,
    }))
    .expect("a minimal Session")
}

/// A command context as a connection of its own would give it.
fn conn(ctx: &MykoServerContext, command: &str) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        Some(Arc::<str>::from(Uuid::new_v4().to_string().as_str())),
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
        .execute(conn(ctx, "RegisterSession"))
        .expect("register");
}

fn row(ctx: &MykoServerContext, id: &str) -> Option<Session> {
    ctx.registry
        .get(Session::ENTITY_NAME_STATIC)?
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, item)| myko::utils::downcast_item::<Session>(&item))
        .find(|s| s.id.0.as_ref() == id)
}

fn sid(id: &str) -> SessionId {
    SessionId(Arc::from(id))
}

#[test]
fn two_writers_of_different_fields_never_revert_each_other() {
    let ctx = setup();
    register(&ctx, session("busy"));
    const ROUNDS: i64 = 2_000;
    let reverted = |ctx: MykoServerContext, which: &'static str| {
        std::thread::spawn(move || {
            let mut reverts = 0;
            for n in 1..=ROUNDS {
                match which {
                    "activity_at" => SetSessionActivityAt {
                        id: sid("busy"),
                        activity_at: Some(n),
                    }
                    .execute(conn(&ctx, "SetSessionActivityAt"))
                    .expect("set activity_at"),
                    _ => SetSessionLastToolAt {
                        id: sid("busy"),
                        last_tool_at: Some(n),
                    }
                    .execute(conn(&ctx, "SetSessionLastToolAt"))
                    .expect("set last_tool_at"),
                }
                let now = row(&ctx, "busy").expect("the row");
                let mine = match which {
                    "activity_at" => now.activity_at,
                    _ => now.last_tool_at,
                };
                // Only this thread writes this field, and only upwards.
                if mine < Some(n) {
                    reverts += 1;
                }
            }
            reverts
        })
    };
    let a = reverted(ctx.clone(), "activity_at");
    let b = reverted(ctx.clone(), "last_tool_at");
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    assert_eq!(
        (a, b),
        (0, 0),
        "reverted writes (activity_at, last_tool_at)"
    );
    let end = row(&ctx, "busy").unwrap();
    assert_eq!(
        (end.activity_at, end.last_tool_at),
        (Some(ROUNDS), Some(ROUNDS))
    );
}

#[test]
fn a_setter_that_races_a_forget_never_brings_the_row_back() {
    let ctx = setup();
    for round in 0..300 {
        let id = format!("forgotten-{round}");
        register(&ctx, session(&id));
        let stop = Arc::new(AtomicBool::new(false));
        let wrote = Arc::new(AtomicBool::new(false));
        let setter = {
            let (ctx, id, stop, wrote) = (ctx.clone(), id.clone(), stop.clone(), wrote.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    // Refused once the row is gone; that's the point.
                    let set = SetSessionActivity {
                        id: sid(&id),
                        activity: Some(Arc::from("working")),
                    }
                    .execute(conn(&ctx, "SetSessionActivity"));
                    if set.is_ok() {
                        wrote.store(true, Ordering::Release);
                    }
                }
            })
        };
        // Delete only once the setter is writing, so every round is a race.
        while !wrote.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        // The daemon's reap and forget delete through this.
        daemon::sessions::delete(&ctx, &id).expect("delete");
        stop.store(true, Ordering::Relaxed);
        setter.join().unwrap();
        assert!(
            row(&ctx, &id).is_none(),
            "round {round}: the setter wrote {id} back"
        );
    }
}

#[test]
fn a_setter_that_races_a_leave_never_brings_the_row_back() {
    // MAR-143: a client's LeaveSession deletes under the same lock.
    let ctx = setup();
    for round in 0..300 {
        let id = format!("leaving-{round}");
        register(&ctx, session(&id));
        let stop = Arc::new(AtomicBool::new(false));
        let wrote = Arc::new(AtomicBool::new(false));
        let setter = {
            let (ctx, id, stop, wrote) = (ctx.clone(), id.clone(), stop.clone(), wrote.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let set = SetSessionLastToolAt {
                        id: sid(&id),
                        last_tool_at: Some(1),
                    }
                    .execute(conn(&ctx, "SetSessionLastToolAt"));
                    if set.is_ok() {
                        wrote.store(true, Ordering::Release);
                    }
                }
            })
        };
        while !wrote.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        LeaveSession { id: sid(&id) }
            .execute(conn(&ctx, "LeaveSession"))
            .expect("leave");
        stop.store(true, Ordering::Relaxed);
        setter.join().unwrap();
        assert!(
            row(&ctx, &id).is_none(),
            "round {round}: the setter wrote {id} back"
        );
    }
}

#[test]
fn leaving_drops_the_sessions_offers_and_is_safe_to_repeat() {
    // MAR-143: the daemon's after-leave steps run, as at a hook's session end.
    let ctx = setup();
    register(&ctx, session("leaver"));
    register(&ctx, session("stayer"));
    for who in ["leaver", "stayer"] {
        let offer = MessageOffer {
            id: MessageOfferId(Arc::from(MessageOffer::make_id("m1", who).as_str())),
            message_id: marshal_entities::MessageId(Arc::from("m1")),
            session_id: sid(who),
            offered_at: 1,
        };
        let event = myko::wire::MEvent::from_item(
            &offer,
            myko::wire::MEventType::SET,
            &Uuid::new_v4().to_string(),
        );
        ctx.apply_event_batch(vec![event]).expect("offer");
    }
    let offers_of = |who: &str| {
        ctx.registry
            .get(MessageOffer::ENTITY_NAME_STATIC)
            .map(|store| {
                store
                    .entries()
                    .materialize()
                    .get()
                    .into_iter()
                    .filter_map(|(_, item)| myko::utils::downcast_item::<MessageOffer>(&item))
                    .filter(|o| o.session_id.0.as_ref() == who)
                    .count()
            })
            .unwrap_or(0)
    };
    assert_eq!(offers_of("leaver"), 1);

    LeaveSession { id: sid("leaver") }
        .execute(conn(&ctx, "LeaveSession"))
        .expect("leave");
    assert!(row(&ctx, "leaver").is_none());
    assert_eq!(offers_of("leaver"), 0, "its offers go with it");
    assert!(row(&ctx, "stayer").is_some(), "only its own row");
    assert_eq!(offers_of("stayer"), 1, "and only its own offers");

    LeaveSession { id: sid("leaver") }
        .execute(conn(&ctx, "LeaveSession"))
        .expect("leaving again is a no-op, not an error");
    LeaveSession {
        id: sid("never-was"),
    }
    .execute(conn(&ctx, "LeaveSession"))
    .expect("so is leaving a session that never was");
}

#[test]
fn a_setter_for_a_gone_session_is_refused_and_writes_nothing() {
    let ctx = setup();
    let refused = SetSessionLastTool {
        id: sid("never-was"),
        last_tool: Some(Arc::from("Bash")),
    }
    .execute(conn(&ctx, "SetSessionLastTool"));
    assert!(refused.is_err());
    assert!(row(&ctx, "never-was").is_none());
}

#[test]
fn a_setter_waits_for_the_session_write_lock() {
    let ctx = setup();
    register(&ctx, session("held"));
    let guard = marshal_entities::lock_session_writes();
    let setter = {
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            SetSessionSessionName {
                id: sid("held"),
                session_name: Some(Arc::from("renamed")),
            }
            .execute(conn(&ctx, "SetSessionSessionName"))
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        row(&ctx, "held").unwrap().session_name,
        None,
        "wrote under the lock"
    );
    drop(guard);
    setter.join().unwrap().expect("set once released");
    assert_eq!(
        row(&ctx, "held").unwrap().session_name.as_deref(),
        Some("renamed")
    );
}

/// Shims and the plugins send these as the generated setters took them: the
/// struct's name as the command id, `{id, <field>}` in camelCase.
#[test]
fn the_hand_written_setters_keep_the_generated_wire_shape() {
    fn parse<T: for<'de> myko::serde::Deserialize<'de>>(value: serde_json::Value) -> T {
        serde_json::from_value(value).expect("the wire shape")
    }
    let s: SetSessionGitBranch = parse(serde_json::json!({"id": "s", "gitBranch": "main"}));
    assert_eq!(s.git_branch.as_deref(), Some("main"));
    let s: SetSessionSessionName = parse(serde_json::json!({"id": "s", "sessionName": "x"}));
    assert_eq!(s.session_name.as_deref(), Some("x"));
    let s: SetSessionActivity = parse(serde_json::json!({"id": "s", "activity": "busy"}));
    assert_eq!(s.activity.as_deref(), Some("busy"));
    let s: SetSessionActivityAt = parse(serde_json::json!({"id": "s", "activityAt": 5}));
    assert_eq!(s.activity_at, Some(5));
    let s: SetSessionLastActivityAt = parse(serde_json::json!({"id": "s", "lastActivityAt": 6}));
    assert_eq!(s.last_activity_at, Some(6));
    let s: SetSessionLastTool = parse(serde_json::json!({"id": "s", "lastTool": "Bash"}));
    assert_eq!(s.last_tool.as_deref(), Some("Bash"));
    let s: SetSessionLastToolAt = parse(serde_json::json!({"id": "s", "lastToolAt": 7}));
    assert_eq!(s.last_tool_at, Some(7));
    let s: SetSessionWaiterUnreachableSince =
        parse(serde_json::json!({"id": "s", "waiterUnreachableSince": 8}));
    assert_eq!(s.waiter_unreachable_since, Some(8));
    let s: SetSessionCurrentTask = parse(serde_json::json!({"id": "s", "currentTask": null}));
    assert!(s.current_task.is_none());
    // MAR-143's LeaveSession has the same `{id}` shape.
    let s: LeaveSession = parse(serde_json::json!({"id": "s"}));
    assert_eq!(s.id, sid("s"));
    assert_eq!(
        serde_json::to_value(LeaveSession { id: sid("s") }).unwrap(),
        serde_json::json!({"id": "s"})
    );
    assert_eq!(LeaveSession::COMMAND_ID, "LeaveSession");
    // And the daemon finds a handler by that id, as myko's WebSocket
    // dispatch does; without one a client would be told "Command handler
    // not found" and fall back to DeleteSession.
    setup();
    assert!(
        myko::inventory::iter::<myko::command::CommandHandlerRegistration>()
            .any(|r| r.command_id == "LeaveSession"),
        "a LeaveSession handler is registered"
    );
    // And they serialise back the same way, nulls included.
    let out = serde_json::to_value(SetSessionActivityAt {
        id: sid("s"),
        activity_at: None,
    })
    .unwrap();
    assert_eq!(out, serde_json::json!({"id": "s", "activityAt": null}));
    assert_eq!(
        [
            SetSessionGitBranch::COMMAND_ID,
            SetSessionSessionName::COMMAND_ID,
            SetSessionActivity::COMMAND_ID,
            SetSessionActivityAt::COMMAND_ID,
            SetSessionLastActivityAt::COMMAND_ID,
            SetSessionLastTool::COMMAND_ID,
            SetSessionLastToolAt::COMMAND_ID,
            SetSessionWaiterUnreachableSince::COMMAND_ID,
        ],
        [
            "SetSessionGitBranch",
            "SetSessionSessionName",
            "SetSessionActivity",
            "SetSessionActivityAt",
            "SetSessionLastActivityAt",
            "SetSessionLastTool",
            "SetSessionLastToolAt",
            "SetSessionWaiterUnreachableSince",
        ]
    );
}
