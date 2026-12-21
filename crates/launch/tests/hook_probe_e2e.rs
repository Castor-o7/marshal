//! MAR-161: a launch whose agent's hooks couldn't reach the daemon fails at
//! once, naming the hook listener, before anything starts, rather than
//! waiting out the join.
//!
//! The shim sends its hooks to `MARSHAL_BASE_URL` when it's set, else to the
//! daemon's own port (its front serves hooks there, MAR-122), so the only
//! way a plain launch's hooks go elsewhere is that variable. This binary's one
//! test sets it, so no other launch test sees it.

#![cfg(unix)]

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::cell::{Cell, free_port};
use marshal_launch::tmux::Tmux;
use marshal_launch::{Adapter, MARSHAL_VERSION, Plan};

#[test]
fn a_hook_listener_the_agent_cant_reach_is_named_before_anything_starts() {
    let Some(server) = common::PrivateTmux::new("hook") else {
        return;
    };
    let cell = Cell::spawn();
    // Nothing listens on the hook base: the agent's hooks would go nowhere.
    let hook_port = free_port();
    // SAFETY: this binary's only test sets it, before it starts any thread
    // of its own.
    unsafe { std::env::set_var("MARSHAL_BASE_URL", format!("http://127.0.0.1:{hook_port}/")) };
    // The stub harness: the harness check comes before the hook check, and a
    // CI runner has no real `claude` on PATH.
    let stubs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stub-harness");
    let path = format!(
        "{}:{}",
        stubs.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let tmux = Tmux::new("tmux")
        .with_socket(&server.socket)
        .with_client_env("PATH", path)
        .with_shim(common::shim_at(MARSHAL_VERSION));
    let plan = Plan {
        harness: "claude".into(),
        cwd: env!("CARGO_MANIFEST_DIR").into(),
        name: "e2e-hook".into(),
        launch_address: cell.address.clone(),
        daemon_address: cell.address.clone(),
        timeout: Duration::from_secs(5),
        check: true,
        options: vec![],
        task: None,
        records: None,
    };
    let started = Instant::now();
    let err = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(marshal_launch::launch(&tmux, &plan))
        .unwrap_err();
    let err = format!("{err:#}");
    assert!(
        err.contains("hook listener")
            && err.contains(&format!("127.0.0.1:{hook_port}"))
            && err.contains("MARSHAL_HOOK_BIND")
            && err.contains("nothing was"),
        "{err}"
    );
    assert!(
        started.elapsed() < plan.timeout,
        "it waited out the timeout: {err}"
    );
    assert_eq!(tmux.status("e2e-hook").unwrap(), Some(false));
}
