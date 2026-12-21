//! marshal-launch against a real `marshal-daemon --tls` (MAR-158).
//!
//! A `--tls` daemon has a self-signed certificate and wants a bearer on every
//! connection. Before MAR-158 the launcher's client had neither, so every
//! launch to one ended at "couldn't reach the Marshal daemon" (the TLS
//! rehearsal's part 5). Here the launcher finds the pin in `tls-pin` and the
//! bearer in `local-token`, as the shim does, through `marshal-tls`:
//! - the launch connects and the agent joins: a stand-in harness making
//!   Claude's hook calls through a real `marshal-shim`, over `https://`;
//! - with no `MARSHAL_BASE_URL`: the launcher's probe and the shim both find
//!   the hooks on the daemon's own port (MAR-161), not on 6156;
//! - the first task is sent, and the agent reads it through its hooks;
//! - the launcher's DeleteSession of its own row answers `deleted: true`
//!   (MAR-152 made it answer under auth; before, it went unanswered);
//! - stop hangs the harness up and its session-end hook clears its row;
//! - nothing was refused, and a client with no bearer is (so the test can't
//!   pass with auth off).
//!
//! The daemon and shim are this workspace's, from beside the `marshal-launch`
//! this test was built with (`cargo test --workspace` builds them), or
//! `MARSHAL_E2E_DAEMON` and `MARSHAL_E2E_SHIM`. Missing, the test skips, but
//! fails under CI. The daemon runs in memory on free 127.0.0.1 test ports,
//! never 6155/6156, with its own HOME.

#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyphae::Gettable;
use marshal_entities::{GetAllMessageReads, GetAllMessages, GetAllSessions};
use marshal_launch::tmux::Tmux;
use marshal_launch::{Adapter, Plan};
use myko::client::{ConnectionStatus, MykoClient};

use common::daemon::RealDaemon;

const WAIT: Duration = Duration::from_secs(30);

fn wait_for(what: &str, daemon: &RealDaemon, mut ok: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ok() {
        assert!(
            started.elapsed() < WAIT,
            "{what} within {WAIT:?}. Daemon log:\n{}",
            daemon.log_text()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A workspace binary: `var` if it's set, else beside `marshal-launch`.
fn binary(var: &str, name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(var).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let beside = Path::new(env!("CARGO_BIN_EXE_marshal-launch")).with_file_name(name);
    if beside.is_file() {
        return Some(beside);
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{} is missing: CI runs `cargo test --workspace`, which builds it",
        beside.display()
    );
    eprintln!(
        "skipped: no {} (run `cargo build --workspace`, or set {var})",
        beside.display()
    );
    None
}

#[test]
fn a_launch_to_a_tls_daemon_joins_sends_its_first_task_and_returns() {
    let (Some(daemon_bin), Some(shim)) = (
        binary("MARSHAL_E2E_DAEMON", "marshal-daemon"),
        binary("MARSHAL_E2E_SHIM", "marshal-shim"),
    ) else {
        return;
    };
    let daemon = RealDaemon::start_tls(daemon_bin);
    let fingerprint = daemon
        .fingerprint
        .clone()
        .expect("--tls gives a fingerprint");

    let root =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("tls-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let cwd = root.join("work");
    let config = root.join("config");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    let cwd = std::fs::canonicalize(&cwd).unwrap();

    // This machine is the daemon's host: the pin in `tls-pin`, the bearer in
    // `local-token`, where the launcher and the agent's shim both read them.
    // No `daemon-address`: the plan names the daemon.
    std::fs::write(config.join("marshal/tls-pin"), format!("{fingerprint}\n")).unwrap();
    std::fs::copy(
        daemon.config.join("local-token"),
        config.join("marshal/local-token"),
    )
    .unwrap();

    // SAFETY: this test binary runs only this test, and sets these before it
    // starts any thread of its own; the tmux server and agent inherit them.
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", &config);
        // No MARSHAL_BASE_URL: the launcher's probe and the agent's shim find
        // the hooks themselves, on the daemon's own port through its front
        // (MAR-161). Setting it here once hid that the probe went to 6156.
        for k in [
            "MARSHAL_BASE_URL",
            "MARSHAL_HOST",
            "MARSHAL_TLS_PIN",
            "MARSHAL_TOKEN",
            "MARSHAL_DAEMON_ADDRESS",
            "MYKO_ADDRESS",
            "TMUX",
        ] {
            std::env::remove_var(k);
        }
    }
    let Some(server) = common::PrivateTmux::new("tls") else {
        return;
    };

    let stubs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hook-harness");
    let path = format!(
        "{}:{}",
        stubs.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let tmux = Tmux::new("tmux")
        .with_socket(&server.socket)
        .with_client_env("PATH", path)
        .with_client_env("MARSHAL_E2E_SHIM", shim.display().to_string())
        .with_shim(vec![shim.display().to_string()]);

    assert!(
        daemon.address.starts_with("wss://127.0.0.1:"),
        "{}",
        daemon.address
    );
    let plan = Plan {
        harness: "claude".into(),
        cwd: cwd.display().to_string(),
        name: "tls-agent".into(),
        launch_address: daemon.address.clone(),
        daemon_address: daemon.address.clone(),
        timeout: WAIT,
        check: true,
        options: vec![],
        task: Some("say ready".into()),
        records: Some(root.join("state/marshal/launches.json")),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome = rt
        .block_on(marshal_launch::launch(&tmux, &plan))
        .unwrap_or_else(|e| panic!("launch: {e:#}\nDaemon log:\n{}", daemon.log_text()));

    assert_eq!(
        outcome.launcher_row_deleted,
        Some(true),
        "the launcher's DeleteSession of its own row. Daemon log:\n{}",
        daemon.log_text()
    );

    // The joined row is the one the agent's hooks registered over https.
    let pane = server.pane("tls-agent");
    let session_id = outcome.joined.session_id.clone();
    assert!(
        pane.contains(&format!("[hook-harness {session_id} {} ", outcome.agent_id)),
        "{pane}"
    );

    // An observer of our own, through the same pinned tunnel and bearer.
    marshal_entities::link();
    let sources = marshal_tls::Sources::system();
    let dial = match marshal_tls::dial(&daemon.address, &sources).unwrap() {
        marshal_tls::Dial::Tunnel(dial) => dial,
        other => panic!("expected the pinned tunnel, got {other:?}"),
    };
    let client = MykoClient::new();
    let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
    let messages = client.watch_query::<GetAllMessages>(GetAllMessages {});
    let reads = client.watch_query::<GetAllMessageReads>(GetAllMessageReads {});
    client.set_address(Some(dial));
    client
        .set_bearer_token(marshal_tls::bearer(&sources).expect("local-token"))
        .unwrap();
    wait_for("the observer didn't connect", &daemon, || {
        matches!(
            client.connection_status_sync(),
            ConnectionStatus::Connected(_)
        )
    });

    // The first task: one direct message, read through the hooks.
    let message_id = outcome.task_message_id.clone().expect("a task was sent");
    wait_for("the first task wasn't stored", &daemon, || {
        messages.get().iter().any(|m| m.id.0.as_ref() == message_id)
    });
    let m: Arc<_> = messages
        .get()
        .iter()
        .find(|m| m.id.0.as_ref() == message_id)
        .cloned()
        .unwrap();
    assert_eq!(
        m.to_session_id.as_ref().map(|t| t.0.as_ref()),
        Some(session_id.as_str())
    );
    assert!(m.body.ends_with("] say ready"), "{}", m.body);
    wait_for("the agent didn't read its first task", &daemon, || {
        reads
            .get()
            .iter()
            .any(|r| r.message_id.0.as_ref() == message_id && r.session_id.0.as_ref() == session_id)
    });
    wait_for("the task didn't reach the agent's turn", &daemon, || {
        server.pane("tls-agent").contains("say ready")
    });
    // The launcher deleted its own row once it had sent (MAR-152).
    let sender = m.from_session_id.0.to_string();
    wait_for("the launcher's row stayed on the roster", &daemon, || {
        !sessions.get().iter().any(|s| s.id.0.as_ref() == sender)
    });

    // Stop hangs the harness up; its session-end hook clears the row.
    assert!(sessions.get().iter().any(|s| s.id.0.as_ref() == session_id));
    tmux.stop(&outcome.launched.handle).unwrap();
    wait_for("the agent's row wasn't cleared after stop", &daemon, || {
        !sessions.get().iter().any(|s| s.id.0.as_ref() == session_id)
    });
    assert_eq!(tmux.status("tls-agent").unwrap(), Some(false));

    // Nothing in the log says the launcher, the agent or the observer was
    // refused: a write (MAR-147, MAR-155), a kept binding (MAR-145), a hook
    // registration, or a connection.
    // RealDaemon's readiness probe opens each port and closes it, which the
    // front logs as a handshake ended at once ("tls handshake eof"); only
    // those lines are passed over.
    let log: String = daemon
        .log_text()
        .lines()
        .filter(|l| !l.ends_with("a TLS handshake that failed (tls handshake eof)"))
        .map(|l| format!("{l}\n"))
        .collect();
    for refusal in [
        "[auth] refused",
        "refused for",
        "held by another principal",
        "] refused ",
    ] {
        assert!(!log.contains(refusal), "{refusal:?} in the log:\n{log}");
    }

    // And auth is on: the same tunnel with no bearer doesn't connect.
    let stranger = MykoClient::new();
    stranger.set_address(Some(
        marshal_tls::dial(&daemon.address, &sources)
            .unwrap()
            .address()
            .to_string(),
    ));
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !matches!(
            stranger.connection_status_sync(),
            ConnectionStatus::Connected(_)
        ),
        "a client with no bearer connected. Daemon log:\n{}",
        daemon.log_text()
    );
    drop(stranger);

    drop(client);
    let _ = std::fs::remove_dir_all(&root);
}
