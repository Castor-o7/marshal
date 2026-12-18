//! MAR-123: a session registered by a hook alone, with no shim and no hook
//! since, used to stay on the roster for a day (`PULL_STALE_AFTER`): rugged-gull's
//! four phantoms from a1 (12-17) had to be `forget`-ed by hand. It now goes at
//! the remote grace. One that holds a wait, or whose Codex bridge watches for
//! it, stays (MAR-6), and so does one used after registering.
//!
//! Real hooks and the real sweeper, with the remote grace at its 60 s minimum,
//! so this test takes about a minute.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use marshal_entities::{GetAllSessions, WakeWatcher, WakeWatcherId};
use myko::{
    command::CommandContext,
    request::RequestContext,
    server::{MykoServerContext, Persister},
    wire::{MEvent, MEventType},
};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

fn setup() -> Arc<MykoServerContext> {
    marshal_entities::link();
    daemon::link();
    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    Box::leak(Box::new(server));
    Arc::new(ctx)
}

fn on_roster(ctx: &MykoServerContext) -> Vec<String> {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        None,
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    let cmd = CommandContext::new(
        Arc::<str>::from("test"),
        Arc::new(req),
        Arc::new(ctx.clone()),
    );
    let mut ids: Vec<String> = cmd
        .exec_query(GetAllSessions {})
        .unwrap_or_default()
        .iter()
        .map(|s| s.id.0.to_string())
        .collect();
    ids.sort();
    ids
}

fn hook(ctx: &Arc<MykoServerContext>, path: &str, body: &str) {
    daemon::hooks::dispatch(path, "harness=codex", body.as_bytes(), ctx)
        .unwrap_or_else(|| panic!("{path} is a hook"));
}

fn start(ctx: &Arc<MykoServerContext>, sid: &str) {
    hook(
        ctx,
        "/hook/session-start",
        &format!(r#"{{"session_id":"{sid}","cwd":"/repo"}}"#),
    );
}

/// A held `/hook/wait`'s record, as the listener writes it while it holds the
/// request (keyed by the session, `until` a TTL ahead).
fn hold_wait(ctx: &MykoServerContext, sid: &str) {
    let watcher = WakeWatcher {
        id: WakeWatcherId(Arc::from(sid)),
        until: chrono::Utc::now().timestamp_millis() + 110_000,
        session_id: None,
    };
    let event = MEvent::from_item(&watcher, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply WakeWatcher SET");
}

/// The sweeper does nothing until myko has a Client store; a live daemon
/// always has one.
fn a_client(ctx: &MykoServerContext) {
    let client = myko::entities::client::Client {
        id: myko::entities::client::ClientId(Arc::from("some-shim")),
        server_id: myko::entities::server::ServerId(Arc::from("srv")),
        address: None,
        windback: None,
    };
    let event = MEvent::from_item(&client, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply Client SET");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_registered_by_a_hook_alone_ages_out_unless_it_waits_or_was_used() {
    // SAFETY: set before the sweeper starts and read by it once; nothing else
    // in this test binary reads the environment concurrently.
    unsafe { std::env::set_var(daemon::cleanup::REMOTE_GRACE_ENV, "60") };
    let ctx = setup();
    a_client(&ctx);

    let phantom = "aaaaaaaa-0000-4000-8000-000000000001";
    let waiting = "bbbbbbbb-0000-4000-8000-000000000002";
    let bridged = "cccccccc-0000-4000-8000-000000000003";
    let used = "dddddddd-0000-4000-8000-000000000004";
    for sid in [phantom, waiting, bridged, used] {
        start(&ctx, sid);
    }
    hold_wait(&ctx, waiting);
    hook(
        &ctx,
        "/hook/bridge-watch",
        &format!(r#"{{"session_id":"{bridged}","watching":true,"bridge":"b1"}}"#),
    );
    // A prompt after registering: a session in use, now idle at its prompt.
    tokio::time::sleep(Duration::from_millis(20)).await;
    hook(
        &ctx,
        "/hook/prompt-submit",
        &format!(r#"{{"session_id":"{used}","cwd":"/repo","prompt":"hi"}}"#),
    );
    assert_eq!(on_roster(&ctx), [phantom, waiting, bridged, used]);

    let sweeper_ctx = (*ctx).clone();
    tokio::spawn(daemon::cleanup::run_sweeper_when_ready(sweeper_ctx, || {
        true
    }));

    // Well inside the grace, nothing goes.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(on_roster(&ctx), [phantom, waiting, bridged, used]);

    // Past it (60 s, plus a 3 s tick), the phantom goes and the rest stay.
    let deadline = Instant::now() + Duration::from_secs(70);
    while on_roster(&ctx).contains(&phantom.to_string()) {
        assert!(
            Instant::now() < deadline,
            "a session registered by a hook alone is still on the roster: {:?}",
            on_roster(&ctx)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(on_roster(&ctx), [waiting, bridged, used]);
}
