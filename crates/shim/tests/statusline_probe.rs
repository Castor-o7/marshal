//! MAR-130: `marshal-shim statusline` used to open a bare TCP connection to the
//! daemon on every render as a reachability probe, which the front logs as a
//! refusal ("it closed before sending a request"). With a fresh heartbeat that
//! says how the shim's own link stands, it now opens none; without one (no
//! heartbeat, or a shim from before MAR-130), it still probes.

#![cfg(unix)]

mod support;

use std::{
    io::Write,
    net::TcpListener,
    process::Stdio,
    time::{Duration, Instant},
};

/// A loopback address nothing else in the suite dials. macOS configures only
/// 127.0.0.1 on lo0, so there the test keeps 127.0.0.1 and its small chance of
/// counting a stray redial.
#[cfg(not(target_os = "macos"))]
const COUNTING_HOST: &str = "127.0.0.2";
#[cfg(target_os = "macos")]
const COUNTING_HOST: &str = "127.0.0.1";

/// Run the statusline for `session` against a "daemon" that only counts
/// connections, and return what it printed and how many connections it made.
///
/// The listener is on [`COUNTING_HOST`], not 127.0.0.1 where it can be: other
/// tests' shims redial 127.0.0.1 ports their daemons have let go, and one that
/// lands on this listener's port would be counted as the statusline's.
fn render(home: &std::path::Path, session: &str, heartbeat: Option<&str>) -> (String, usize) {
    let daemon = TcpListener::bind((COUNTING_HOST, 0)).expect("bind the counting daemon");
    daemon.set_nonblocking(true).expect("nonblocking");
    let address = format!("ws://{}/myko", daemon.local_addr().unwrap());
    let config = home.join("config").join("marshal");
    std::fs::create_dir_all(&config).unwrap();
    let file = config.join(format!("health-{session}"));
    match heartbeat {
        Some(text) => std::fs::write(&file, text).unwrap(),
        None => {
            let _ = std::fs::remove_file(&file);
        }
    }

    let mut child = support::shim(home)
        .arg("statusline")
        .env("MARSHAL_DAEMON_ADDRESS", &address)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the statusline");
    let payload = format!(r#"{{"session_id":"{session}","workspace":{{"current_dir":"/"}}}}"#);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("statusline output");

    let mut connections = 0;
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        match daemon.accept() {
            Ok(_) => connections += 1,
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        connections,
    )
}

#[test]
fn a_fresh_heartbeat_with_its_link_state_means_no_probe() {
    let home = tempfile::tempdir().unwrap();
    let session = "aaaaaaaa-0000-4000-8000-0000000000a1";

    let (line, connections) = render(home.path(), session, Some("ok link=up"));
    assert_eq!(connections, 0, "the statusline opened a connection: {line}");
    assert!(!line.contains("UNREACHABLE"), "{line}");

    let (line, connections) = render(home.path(), session, Some("ok link=down"));
    assert_eq!(connections, 0, "{line}");
    assert!(
        line.contains("UNREACHABLE"),
        "a shim whose link is down: {line}"
    );
}

#[test]
fn without_a_link_state_it_still_probes() {
    let home = tempfile::tempdir().unwrap();
    let session = "aaaaaaaa-0000-4000-8000-0000000000a2";
    // A shim from before MAR-130.
    let (line, connections) = render(home.path(), session, Some("ok"));
    assert_eq!(connections, 1, "{line}");
    assert!(!line.contains("UNREACHABLE"), "{line}");
    // No heartbeat at all.
    let (_, connections) = render(home.path(), session, None);
    assert_eq!(connections, 1);
}
