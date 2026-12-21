//! Integration test: `marshal-shim claude-hook` — the Claude Code side of the
//! hook inbox. Drives the REAL binary against a fake `/hook/*` listener and
//! checks the request it sends and the `hookSpecificOutput` it prints, plus
//! that every hook the plugin ships answers for the event it is registered
//! under.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const HOOK_INPUT: &str = r#"{"session_id":"itest-claude","cwd":"/tmp/proj"}"#;
const HOOKS_JSON: &str = include_str!("../../../plugins/marshal-shim/hooks/hooks.json");

/// How long a hook or waiter a test started may take to exit (MAR-129). A
/// waiter retries for as long as it can't reach its daemon, so a test that
/// waited for one unbounded hung, with no loopback, instead of failing.
const EXIT_WITHIN: Duration = Duration::from_secs(30);

/// `child`'s output once it exits, or a panic (with it killed) after `within`.
fn output_within(mut child: std::process::Child, within: Duration) -> std::process::Output {
    let deadline = Instant::now() + within;
    while child.try_wait().expect("try_wait").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let out = child.wait_with_output().expect("wait after kill");
            panic!(
                "marshal-shim still running after {within:?}; it printed: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().expect("wait")
}

/// Accept one connection on `listener`, or panic within `within` (MAR-129).
fn accept_within(listener: &TcpListener, within: Duration) -> std::net::TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + within;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                listener.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "no client connected within {within:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
}

/// The first line `out` prints, or a panic after `within` (MAR-129).
fn first_line_within(out: std::process::ChildStdout, within: Duration) -> String {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufRead::read_line(&mut BufReader::new(out), &mut line);
        let _ = tx.send(line);
    });
    rx.recv_timeout(within)
        .unwrap_or_else(|_| panic!("nothing printed within {within:?}"))
}

/// What the fake listener saw: the request line and the body.
struct Seen {
    request_line: String,
    body: String,
}

/// Serve exactly one hook request, replying 200 with `reply`. Returns the base
/// URL to pass the shim and a receiver for what the request carried.
fn fake_hook_listener(reply: &'static str) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        let _ = tx.send(Seen {
            request_line: request_line.trim_end().to_string(),
            body: String::from_utf8(body).unwrap(),
        });
    });
    (base, rx)
}

/// Run `marshal-shim <args>` with the hook JSON on stdin; return stdout.
fn run_hook(args: &[&str], base: &str) -> String {
    run_hook_with_agent(args, base, None)
}

fn run_hook_with_agent(args: &[&str], base: &str, agent: Option<&str>) -> String {
    let mut command = support::shim(support::shared_home());
    command.env_remove("MARSHAL_AGENT_ID");
    if let Some(agent) = agent {
        command.env("MARSHAL_AGENT_ID", agent);
    }
    let mut child = command
        .args(args)
        .env("MARSHAL_BASE_URL", base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn marshal-shim claude-hook");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(HOOK_INPUT.as_bytes())
        .unwrap();
    let out = output_within(child, EXIT_WITHIN);
    assert!(out.status.success(), "claude-hook must exit 0");
    String::from_utf8(out.stdout).unwrap()
}

fn additional_context(stdout: &str, event: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("hook stdout is not JSON ({e}): {stdout:?}"));
    let out = &v["hookSpecificOutput"];
    assert_eq!(out["hookEventName"], event, "wrong hookEventName: {v}");
    out["additionalContext"].as_str().unwrap().to_string()
}

#[test]
fn prompt_submit_pulls_the_inbox_as_claude() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = fake_hook_listener(inbox);
    let stdout = run_hook(&["claude-hook", "prompt-submit"], &base);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();

    assert!(
        seen.request_line.starts_with("POST /hook/prompt-submit?"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.request_line.contains("harness=claude"),
        "{}",
        seen.request_line
    );
    let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(body["session_id"], "itest-claude");
    assert_eq!(body["cwd"], "/tmp/proj");
    assert_eq!(
        additional_context(&stdout, "UserPromptSubmit"),
        inbox.trim_end()
    );
}

#[test]
fn post_tool_use_reads_the_inbox_endpoint() {
    let (base, seen) = fake_hook_listener("<marshal_inbox count=\"1\">\n</marshal_inbox>");
    let stdout = run_hook(&["claude-hook", "post-tool-use"], &base);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(seen.request_line.starts_with("POST /hook/prompt-submit?"));
    additional_context(&stdout, "PostToolUse");
}

#[test]
fn empty_inbox_prints_nothing() {
    let (base, _seen) = fake_hook_listener("");
    let stdout = run_hook(&["claude-hook", "prompt-submit"], &base);
    assert!(
        stdout.is_empty(),
        "empty inbox must add no context: {stdout:?}"
    );
}

#[test]
fn unreachable_daemon_prints_nothing_and_returns_promptly() {
    let started = Instant::now();
    // Port 1 on loopback: nothing listens, connect is refused.
    let stdout = run_hook(&["claude-hook", "prompt-submit"], "http://127.0.0.1:1");
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn silent_daemon_cannot_stall_a_claude_turn() {
    // Accepts the connection and never answers: the Claude timeout must bound it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let _hold = thread::spawn(move || {
        let conn = listener.accept();
        thread::sleep(Duration::from_secs(10));
        drop(conn);
    });
    let started = Instant::now();
    let stdout = run_hook(&["claude-hook", "prompt-submit"], &base);
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn shipped_hooks_answer_for_the_event_they_are_registered_under() {
    let hooks: serde_json::Value = serde_json::from_str(HOOKS_JSON).unwrap();
    let events = hooks["hooks"].as_object().unwrap();
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "PostToolUse",
        "SessionEnd",
    ] {
        assert!(events.contains_key(event), "hooks.json is missing {event}");
    }
    let mut waiter_events = Vec::new();
    for (event, groups) in events {
        for group in groups.as_array().unwrap() {
            for hook in group["hooks"].as_array().unwrap() {
                let command = hook["command"].as_str().unwrap();
                let mut words = command.split_whitespace();
                assert_eq!(words.next(), Some("marshal-shim"), "{command}");
                let args: Vec<&str> = words.collect();
                assert_eq!(args.first(), Some(&"claude-hook"), "{command}");

                // The waiter answers by exiting 2, not with JSON; it has its
                // own tests below.
                if args.get(1) == Some(&"wait") {
                    assert_eq!(hook["asyncRewake"], true, "{event}: {command}");
                    waiter_events.push(event.as_str());
                    continue;
                }
                // SessionEnd removes the session and gives Claude nothing back:
                // the daemon answers it with an empty body.
                if args.get(1) == Some(&"session-end") {
                    assert_eq!(event, "SessionEnd", "{command}");
                    let (base, seen) = fake_hook_listener("");
                    let stdout = run_hook(&args, &base);
                    assert!(stdout.is_empty(), "{stdout:?}");
                    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert!(
                        seen.request_line.starts_with("POST /hook/session-end?"),
                        "{}",
                        seen.request_line
                    );
                    continue;
                }

                let (base, _seen) = fake_hook_listener("<marshal_session/>");
                let stdout = run_hook(&args, &base);
                additional_context(&stdout, event);
            }
        }
    }
    waiter_events.sort_unstable();
    assert_eq!(waiter_events, ["SessionStart", "Stop"]);
}

/// A config dir of its own, so a test's waiter lock stays out of the real one.
fn temp_config(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("marshal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_waiter(base: &str, config: &std::path::Path) -> std::process::Child {
    let mut child = support::shim(support::shared_home())
        .args(["claude-hook", "wait"])
        .env("MARSHAL_AGENT_ID", " waiter/\"agent\nopaque ")
        .env("MARSHAL_BASE_URL", base)
        .env("XDG_CONFIG_HOME", config)
        .env("APPDATA", config)
        .env("MARSHAL_WAITER_LOCK_WAIT_SECS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn marshal-shim claude-hook wait");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(HOOK_INPUT.as_bytes())
        .unwrap();
    child
}

#[test]
fn waiter_prints_mail_to_stderr_and_exits_2() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = fake_hook_listener(inbox);
    let config = temp_config("waiter-mail");
    let out = output_within(spawn_waiter(&base, &config), EXIT_WITHIN);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();

    assert!(
        seen.request_line.starts_with("POST /hook/wait?"),
        "{}",
        seen.request_line
    );
    let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(body["agent_id"], "waiter/\"agent\nopaque");
    assert!(!seen.request_line.contains("agent_id"));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap().trim_end(),
        inbox.trim_end()
    );
}

/// Answers each of `count` connections with 403.
fn refusing_listener(count: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for _ in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        }
    });
    base
}

#[test]
fn a_refused_waiter_tells_the_session_once_per_cause() {
    let base = refusing_listener(2);
    let config = temp_config("waiter-refused");

    let first = output_within(spawn_waiter(&base, &config), EXIT_WITHIN);
    assert_eq!(first.status.code(), Some(2));
    let stderr = String::from_utf8(first.stderr).unwrap();
    assert!(stderr.contains("403"), "{stderr}");

    // Stop runs the hook again: no second wake, or it would loop.
    let second = output_within(spawn_waiter(&base, &config), EXIT_WITHIN);
    assert_eq!(second.status.code(), Some(0));
    assert!(second.stderr.is_empty());
}

#[test]
fn a_refused_watch_says_so_on_stdout_where_monitor_sees_it() {
    let base = refusing_listener(1);
    let config = temp_config("watch-refused");
    let mut child = support::shim(support::shared_home())
        .args(["watch", "11111111-1111-4111-8111-111111111111", &base])
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn marshal-shim watch");
    let line = first_line_within(child.stdout.take().unwrap(), EXIT_WITHIN);
    let _ = child.kill();
    let _ = child.wait();
    assert!(line.contains("403"), "{line}");
}

#[test]
fn second_waiter_for_a_session_exits_quietly() {
    // Accepts the first waiter's connection and never answers, so it stays.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = temp_config("waiter-lock");
    let mut first = spawn_waiter(&base, &config);
    let _held = accept_within(&listener, EXIT_WITHIN);

    let second = output_within(spawn_waiter(&base, &config), EXIT_WITHIN);
    let _ = first.kill();
    let _ = first.wait();
    assert_eq!(second.status.code(), Some(0));
    assert!(second.stderr.is_empty());
}

/// A base URL nothing listens on.
fn dead_base() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn spawn_waiter_at(
    base: &str,
    config: &std::path::Path,
    lock_wait_secs: &str,
    env: &[(&str, &str)],
) -> std::process::Child {
    let mut child = support::shim(support::shared_home())
        .args(["claude-hook", "wait"])
        .env("MARSHAL_BASE_URL", base)
        .env("XDG_CONFIG_HOME", config)
        .env("APPDATA", config)
        .env("MARSHAL_WAITER_LOCK_WAIT_SECS", lock_wait_secs)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn marshal-shim claude-hook wait");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(HOOK_INPUT.as_bytes())
        .unwrap();
    child
}

fn wait_for(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < until, "{what}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_waiter_that_cant_reach_its_daemon_hands_over_to_a_newer_one() {
    // MAR-114: a waiter polling an address that no longer reaches the daemon
    // used to hold the session's lock for as long as the session lived, and
    // every later waiter gave up on the lock and exited 0.
    let config = temp_config("waiter-handover");
    let mut old = spawn_waiter_at(&dead_base(), &config, "0", &[]);
    let failing = config.join("marshal").join("waiter-itest-claude.failing");
    wait_for(
        "the failing waiter never recorded that it can't reach its daemon",
        Duration::from_secs(10),
        || failing.exists(),
    );

    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, _seen) = fake_hook_listener(inbox);
    let newer = output_within(spawn_waiter_at(&base, &config, "15", &[]), EXIT_WITHIN);
    assert_eq!(
        newer.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&newer.stderr)
    );
    assert!(String::from_utf8(newer.stderr).unwrap().ends_with(inbox));

    wait_for(
        "the failing waiter didn't hand over",
        Duration::from_secs(10),
        || old.try_wait().unwrap().is_some(),
    );
    let old = output_within(old, EXIT_WITHIN);
    assert_eq!(old.status.code(), Some(0));
    // Not delivering, it says what went wrong where Claude logs it.
    let said = String::from_utf8(old.stderr).unwrap();
    assert!(said.contains("retrying"), "{said}");
    assert!(said.contains("taking over"), "{said}");
    assert!(
        !config
            .join("marshal")
            .join("waiter-itest-claude.yield")
            .exists()
    );
    // The newer waiter reached its daemon, so the session isn't failing now.
    assert!(!failing.exists());
}

#[test]
fn a_waiter_that_cant_reach_its_daemon_tells_the_session_once() {
    let config = temp_config("waiter-unreachable");
    let notice = [("MARSHAL_UNREACHABLE_NOTICE_SECS", "1")];
    let mut first = spawn_waiter_at(&dead_base(), &config, "0", &notice);
    let woke = Instant::now() + Duration::from_secs(20);
    while first.try_wait().unwrap().is_none() {
        if Instant::now() > woke {
            let _ = first.kill();
            panic!("the waiter never told the session it can't reach its daemon");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let first = output_within(first, EXIT_WITHIN);
    let stderr = String::from_utf8(first.stderr).unwrap();
    assert_eq!(first.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("can't reach its daemon"), "{stderr}");
    assert!(stderr.contains("won't repeat"), "{stderr}");

    // Stop starts the next waiter: still out of reach, but no second wake.
    let mut second = spawn_waiter_at(&dead_base(), &config, "0", &notice);
    thread::sleep(Duration::from_secs(8));
    assert!(
        second.try_wait().unwrap().is_none(),
        "the second waiter woke the session again"
    );
    second.kill().unwrap();
    let out = output_within(second, EXIT_WITHIN);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stderr.contains("won't repeat"), "{stderr}");
}

#[test]
fn mail_after_a_failed_poll_reaches_the_agent_without_the_waiters_diagnostics() {
    // Claude shows the agent a wait hook's stderr when it exits 2, so what a
    // waiter says about an earlier failure mustn't land in front of the inbox.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let inbox = "<marshal_inbox count=\"1\" ids=\"m1\">\n- from peer: hi\n</marshal_inbox>\n";
    thread::spawn(move || {
        // The first poll gets no answer at all.
        drop(listener.accept().unwrap());
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{inbox}",
            inbox.len()
        )
        .unwrap();
        // The offered ack, if it comes, is answered by closing.
        let _ = listener.accept();
    });
    let config = temp_config("waiter-quiet-delivery");
    let mut child = spawn_waiter_at(&base, &config, "0", &[]);
    wait_for(
        "the waiter never delivered",
        Duration::from_secs(20),
        || child.try_wait().unwrap().is_some(),
    );
    let out = output_within(child, EXIT_WITHIN);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(!stderr.contains("retrying"), "{stderr}");
    assert!(stderr.starts_with("<marshal_inbox"), "{stderr}");
}

fn boundary_listener(response: Vec<u8>, delay: Duration) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request);
        for byte in response {
            if stream.write_all(&[byte]).is_err() {
                break;
            }
            if !delay.is_zero() {
                thread::sleep(delay);
            }
        }
        drop(stream);
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                // On Windows a stream accepted from a non-blocking listener is
                // non-blocking too, so its read can fail with WouldBlock (MAR-63).
                stream.set_nonblocking(false).unwrap();
                let n = stream.read(&mut request).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&request[..n]).into_owned());
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    (base, rx)
}

#[test]
fn an_incomplete_reply_never_surfaces_or_acknowledges_mail() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nX-Marshal-Ack-V1: [\"m1\",\"m2\"]\r\n\r\npartial";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::ZERO);
    assert_eq!(run_hook(&["claude-hook", "prompt-submit"], &base), "");
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn a_trickled_reply_cannot_extend_the_whole_hook_deadline() {
    let raw =
        b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nX-Marshal-Ack-V1: [\"m1\"]\r\n\r\npartial";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::from_millis(80));
    let started = Instant::now();
    assert_eq!(run_hook(&["claude-hook", "prompt-submit"], &base), "");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn a_closed_monitor_pipe_leaves_delivered_mail_unacknowledged() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Marshal-Ack-V1: [\"m1\"]\r\n\r\nhello";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::ZERO);
    let mut child = support::shim(support::shared_home())
        .args(["watch", "boundary-test", &base, "--once"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert!(output_within(child, EXIT_WITHIN).status.success());
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn an_oversized_response_is_rejected_before_reading_its_body() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 262145\r\nX-Marshal-Ack-V1: [\"m1\"]\r\n\r\n";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::ZERO);
    assert_eq!(run_hook(&["claude-hook", "prompt-submit"], &base), "");
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn a_replacement_waiter_takes_over_after_the_old_process_releases_its_lock() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = temp_config("waiter-takeover");
    let mut old = spawn_waiter(&base, &config);
    let held = accept_within(&listener, EXIT_WITHIN);
    let mut replacement = support::shim(support::shared_home())
        .args(["claude-hook", "wait"])
        .env("MARSHAL_BASE_URL", &base)
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config)
        .env("MARSHAL_WAITER_LOCK_WAIT_SECS", "3")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    replacement
        .stdin
        .take()
        .unwrap()
        .write_all(HOOK_INPUT.as_bytes())
        .unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(replacement.try_wait().unwrap().is_none());
    old.kill().unwrap();
    old.wait().unwrap();
    drop(held);
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    let (mut stream, _) = loop {
        if let Ok(pair) = listener.accept() {
            // On Windows the accepted stream inherits the listener's
            // non-blocking mode, and the read below would fail with
            // WouldBlock (10035) before the request arrived (MAR-63).
            pair.0.set_nonblocking(false).unwrap();
            break pair;
        }
        assert!(
            Instant::now() < until,
            "replacement never acquired the released waiter lock"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let mut request = [0; 4096];
    assert!(stream.read(&mut request).unwrap() > 0);
    let reply = "<marshal_inbox/>";
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
    let out = output_within(replacement, EXIT_WITHIN);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(String::from_utf8(out.stderr).unwrap().trim(), reply);
}

#[test]
fn both_harness_hooks_transport_normalized_metadata_only_in_json_body() {
    for harness in ["codex-hook", "claude-hook"] {
        for value in [None, Some(""), Some(" \t "), Some(" agent/\"x\nopaque ")] {
            let (base, seen) = fake_hook_listener("");
            run_hook_with_agent(&[harness, "session-start"], &base, value);
            let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
            let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
            let expected = value.map(str::trim).filter(|s| !s.is_empty());
            assert_eq!(body["agent_id"].as_str(), expected);
            assert_eq!(body["session_id"], "itest-claude");
            assert_eq!(body["cwd"], "/tmp/proj");
            assert!(!seen.request_line.contains("agent_id"));
            assert!(!seen.request_line.contains("opaque"));
        }
    }
}

// ---- MAR-82: offered, then confirmed from the transcript -------------------

/// Serve `count` hook requests, answering each by its path: `/hook/wait` with
/// `wait_reply` and an ack header naming `ids`, `/hook/offers` with `ids` as a
/// JSON list, anything else empty. Sends what each request carried.
fn routed_listener(
    count: usize,
    wait_reply: &'static str,
    ids: &'static [&'static str],
) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for _ in 0..count {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            let ids_json = serde_json::to_string(ids).unwrap();
            let (headers, reply) = if request_line.starts_with("POST /hook/wait") {
                (
                    format!("X-Marshal-Ack-V1: {ids_json}\r\n"),
                    wait_reply.to_string(),
                )
            } else if request_line.starts_with("POST /hook/offers") {
                (String::new(), ids_json)
            } else {
                (String::new(), String::new())
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = tx.send(Seen {
                request_line: request_line.trim_end().to_string(),
                body: String::from_utf8(body).unwrap(),
            });
        }
    });
    (base, rx)
}

const OFFERED_ID: &str = "01a1c1f1-7ab6-7b93-b529-71d184728a5a";

fn offered_marker(config: &std::path::Path) -> std::path::PathBuf {
    config.join("marshal").join("offered-itest-claude")
}

/// A transcript holding the inbox block for `OFFERED_ID` as a record of
/// `record_type` (see `transcript.rs` for which types count).
fn transcript_with(dir: &std::path::Path, record_type: &str) -> std::path::PathBuf {
    let inbox = format!(
        "<marshal_inbox count=\"1\" ids=\"{OFFERED_ID}\">\n- from peer: hi\n</marshal_inbox>"
    );
    let record = match record_type {
        "enqueue" => {
            serde_json::json!({ "type": "queue-operation", "operation": "enqueue", "content": inbox })
        }
        other => {
            serde_json::json!({ "type": other, "message": { "role": "user", "content": inbox } })
        }
    };
    let path = dir.join("transcript.jsonl");
    std::fs::write(&path, format!("{record}\n")).unwrap();
    path
}

fn run_prompt_submit(base: &str, config: &std::path::Path, transcript: &std::path::Path) {
    let input = serde_json::json!({
        "session_id": "itest-claude",
        "cwd": "/tmp/proj",
        "transcript_path": transcript,
    })
    .to_string();
    let mut child = support::shim(support::shared_home())
        .args(["claude-hook", "prompt-submit"])
        .env("MARSHAL_BASE_URL", base)
        .env("XDG_CONFIG_HOME", config)
        .env("APPDATA", config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn marshal-shim claude-hook prompt-submit");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(output_within(child, EXIT_WITHIN).status.success());
}

fn requests(seen: &mpsc::Receiver<Seen>) -> Vec<Seen> {
    let mut all = Vec::new();
    while let Ok(s) = seen.recv_timeout(Duration::from_secs(2)) {
        all.push(s);
    }
    all
}

#[test]
fn the_waiter_acks_mail_it_hands_on_as_offered() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = routed_listener(2, inbox, &[OFFERED_ID]);
    let config = temp_config("waiter-offered");
    let out = output_within(spawn_waiter(&base, &config), EXIT_WITHIN);
    assert_eq!(out.status.code(), Some(2));

    let seen = requests(&seen);
    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("an ack");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert_eq!(ack["phase"], "offered", "{ack}");
    assert_eq!(ack["message_ids"][0], OFFERED_ID);
    assert!(
        offered_marker(&config).exists(),
        "the marker says to confirm later"
    );
}

#[test]
fn a_later_hook_confirms_offered_mail_the_transcript_shows() {
    let (base, seen) = routed_listener(3, "", &[OFFERED_ID]);
    let config = temp_config("confirm-seen");
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    std::fs::write(offered_marker(&config), "").unwrap();
    let transcript = transcript_with(&config, "user");

    run_prompt_submit(&base, &config, &transcript);

    let seen = requests(&seen);
    assert!(
        seen.iter()
            .any(|s| s.request_line.starts_with("POST /hook/offers"))
    );
    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("a seen ack");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert_eq!(ack["message_ids"][0], OFFERED_ID);
    assert!(ack.get("phase").is_none(), "seen is a plain ack: {ack}");
    assert!(!offered_marker(&config).exists(), "nothing left to confirm");
}

#[test]
fn a_held_rewake_in_the_transcript_is_not_confirmed() {
    // Only the queue-operation enqueue is there: the model doesn't have it yet.
    let (base, seen) = routed_listener(2, "", &[OFFERED_ID]);
    let config = temp_config("confirm-held");
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    std::fs::write(offered_marker(&config), "").unwrap();
    let transcript = transcript_with(&config, "enqueue");

    run_prompt_submit(&base, &config, &transcript);

    let seen = requests(&seen);
    assert!(
        seen.iter()
            .any(|s| s.request_line.starts_with("POST /hook/offers")),
        "it must have looked, or this passes with confirming switched off"
    );
    assert!(
        !seen
            .iter()
            .any(|s| s.request_line.starts_with("POST /hook/ack")),
        "confirmed a held rewake"
    );
    assert!(offered_marker(&config).exists());
}

/// Run a waiter with `input` on stdin, as Claude Code starts one.
fn spawn_waiter_with(base: &str, config: &std::path::Path, input: &str) -> std::process::Child {
    let mut child = support::shim(support::shared_home())
        .args(["claude-hook", "wait"])
        .env("MARSHAL_BASE_URL", base)
        .env("XDG_CONFIG_HOME", config)
        .env("APPDATA", config)
        .env("MARSHAL_WAITER_LOCK_WAIT_SECS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn marshal-shim claude-hook wait");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child
}

fn wait_input(event: &str, transcript: &std::path::Path) -> String {
    wait_input_from(event, "startup", transcript)
}

fn wait_input_from(event: &str, source: &str, transcript: &std::path::Path) -> String {
    serde_json::json!({
        "session_id": "itest-claude",
        "cwd": "/tmp/proj",
        "hook_event_name": event,
        "source": source,
        "transcript_path": transcript,
    })
    .to_string()
}

#[test]
fn a_session_start_in_the_same_process_doesnt_take_back_offers() {
    // Claude Code fires SessionStart for `compact` and `clear` too, in the
    // same process, where a held rewake still lands at the turn's end:
    // withdrawing it then would show it twice. Only `startup` and `resume`
    // are a new process.
    for source in ["compact", "clear"] {
        let (base, seen) = routed_listener(3, "", &[OFFERED_ID]);
        let config = temp_config(&format!("no-withdraw-on-{source}"));
        std::fs::create_dir_all(config.join("marshal")).unwrap();
        std::fs::write(offered_marker(&config), "").unwrap();
        let transcript = transcript_with(&config, "enqueue");

        let mut waiter = spawn_waiter_with(
            &base,
            &config,
            &wait_input_from("SessionStart", source, &transcript),
        );
        let seen = requests(&seen);
        let _ = waiter.kill();
        let _ = waiter.wait();

        assert!(
            seen.iter()
                .any(|s| s.request_line.starts_with("POST /hook/offers")),
            "{source}: it must have looked"
        );
        assert!(
            !seen
                .iter()
                .any(|s| s.request_line.starts_with("POST /hook/ack")),
            "{source}: withdrew an offer in the same process"
        );
    }
}

#[test]
fn a_resumed_session_takes_back_offers_its_transcript_doesnt_show() {
    let (base, seen) = routed_listener(3, "", &[OFFERED_ID]);
    let config = temp_config("withdraw-on-resume");
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    std::fs::write(offered_marker(&config), "").unwrap();
    let transcript = transcript_with(&config, "enqueue");

    let mut waiter = spawn_waiter_with(
        &base,
        &config,
        &wait_input_from("SessionStart", "resume", &transcript),
    );
    let seen = requests(&seen);
    let _ = waiter.kill();
    let _ = waiter.wait();

    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("a withdrawal");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert_eq!(ack["phase"], "withdrawn", "{ack}");
}

#[test]
fn a_new_session_start_takes_back_offers_its_transcript_doesnt_show() {
    // A crash or kill left an offer standing for this session id: on its
    // next SessionStart, mail its transcript doesn't show is withdrawn, to be
    // offered again now rather than in 6 h.
    let (base, seen) = routed_listener(3, "", &[OFFERED_ID]);
    let config = temp_config("withdraw-on-start");
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    std::fs::write(offered_marker(&config), "").unwrap();
    let transcript = transcript_with(&config, "enqueue");

    let mut waiter = spawn_waiter_with(&base, &config, &wait_input("SessionStart", &transcript));
    let seen = requests(&seen);
    let _ = waiter.kill();
    let _ = waiter.wait();

    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("a withdrawal");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert_eq!(ack["phase"], "withdrawn", "{ack}");
    assert_eq!(ack["message_ids"][0], OFFERED_ID);
}

#[test]
fn a_stop_waiter_doesnt_take_back_offers() {
    // At Stop the session is the same process: an unseen offer may still be
    // held for its next turn, so it stays.
    let (base, seen) = routed_listener(3, "", &[OFFERED_ID]);
    let config = temp_config("no-withdraw-on-stop");
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    std::fs::write(offered_marker(&config), "").unwrap();
    let transcript = transcript_with(&config, "enqueue");

    let mut waiter = spawn_waiter_with(&base, &config, &wait_input("Stop", &transcript));
    let seen = requests(&seen);
    let _ = waiter.kill();
    let _ = waiter.wait();

    assert!(
        seen.iter()
            .any(|s| s.request_line.starts_with("POST /hook/offers"))
    );
    assert!(
        !seen
            .iter()
            .any(|s| s.request_line.starts_with("POST /hook/ack"))
    );
}

#[test]
fn the_waiter_doesnt_hand_on_mail_its_transcript_already_shows() {
    // An offer whose `seen` was lost: the transcript has it, so it's
    // confirmed, and the session isn't shown it twice.
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = routed_listener(3, inbox, &[OFFERED_ID]);
    let config = temp_config("waiter-precheck");
    let transcript = transcript_with(&config, "user");

    let mut waiter = spawn_waiter_with(&base, &config, &wait_input("Stop", &transcript));
    let seen = requests(&seen);
    let _ = waiter.kill();
    let out = output_within(waiter, EXIT_WITHIN);

    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("a seen ack");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert!(ack.get("phase").is_none(), "{ack}");
    assert_ne!(out.status.code(), Some(2), "it handed the mail on again");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("from peer"),
        "it handed the mail on again"
    );
}

#[test]
fn with_no_marker_a_hook_doesnt_ask_about_offers() {
    let (base, seen) = routed_listener(1, "", &[OFFERED_ID]);
    let config = temp_config("confirm-none");
    let transcript = transcript_with(&config, "user");

    run_prompt_submit(&base, &config, &transcript);

    let seen = requests(&seen);
    assert!(
        !seen
            .iter()
            .any(|s| s.request_line.starts_with("POST /hook/offers"))
    );
}

// ---- MAR-84: Codex's hook, offered then confirmed from its rollout file ----

/// As `routed_listener`, but `/hook/prompt-submit` (the Codex hook's inbox
/// endpoint) gets `inbox` and the ack header naming `ids`.
fn prompt_listener(
    count: usize,
    inbox: &'static str,
    ids: &'static [&'static str],
) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for _ in 0..count {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            let ids_json = serde_json::to_string(ids).unwrap();
            let (headers, reply) = if request_line.starts_with("POST /hook/prompt-submit") {
                (
                    format!("X-Marshal-Ack-V1: {ids_json}\r\n"),
                    inbox.to_string(),
                )
            } else if request_line.starts_with("POST /hook/offers") {
                (String::new(), ids_json)
            } else {
                (String::new(), String::new())
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = tx.send(Seen {
                request_line: request_line.trim_end().to_string(),
                body: String::from_utf8(body).unwrap(),
            });
        }
    });
    (base, rx)
}

/// The Codex tests' own session id, so a Claude test's marker can't be read
/// as theirs.
const CODEX_SESSION: &str = "itest-codex";

fn codex_marker(config: &std::path::Path) -> std::path::PathBuf {
    config
        .join("marshal")
        .join(format!("offered-{CODEX_SESSION}"))
}

fn run_codex_prompt_submit(
    base: &str,
    config: &std::path::Path,
    transcript: Option<&std::path::Path>,
) {
    let input = serde_json::json!({
        "session_id": CODEX_SESSION,
        "turn_id": "turn-1",
        "transcript_path": transcript,
        "cwd": "/tmp/proj",
        "hook_event_name": "UserPromptSubmit",
        "model": "gpt-5",
        "permission_mode": "default",
        "prompt": "go",
    })
    .to_string();
    let mut child = support::shim(support::shared_home())
        .args(["codex-hook", "prompt-submit"])
        .env("MARSHAL_BASE_URL", base)
        .env("XDG_CONFIG_HOME", config)
        .env("APPDATA", config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn marshal-shim codex-hook prompt-submit");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
}

/// A Codex rollout: the inbox block for `OFFERED_ID` as a developer
/// `response_item`, then `after` (constructed, from Codex's source at
/// `rust-v0.163.0`; see `transcript.rs`).
fn rollout_with(dir: &std::path::Path, after: &[serde_json::Value]) -> std::path::PathBuf {
    let inbox = format!(
        "<marshal_inbox count=\"1\" ids=\"{OFFERED_ID}\">\n- from peer: hi\n</marshal_inbox>"
    );
    let mut lines = vec![serde_json::json!({
        "timestamp": "t", "type": "response_item",
        "payload": { "type": "message", "role": "developer",
                     "content": [{ "type": "input_text", "text": inbox }] }
    })];
    lines.extend(after.iter().cloned());
    let path = dir.join("rollout.jsonl");
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(&path, text).unwrap();
    path
}

fn assistant_line() -> serde_json::Value {
    serde_json::json!({
        "timestamp": "t", "type": "response_item",
        "payload": { "type": "message", "role": "assistant",
                     "content": [{ "type": "output_text", "text": "ok" }] }
    })
}

#[test]
fn a_codex_hook_with_a_rollout_acks_its_mail_offered() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = prompt_listener(2, inbox, &[OFFERED_ID]);
    let config = temp_config("codex-offered");
    let rollout = rollout_with(&config, &[]);

    run_codex_prompt_submit(&base, &config, Some(&rollout));

    let seen = requests(&seen);
    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("an ack");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert_eq!(ack["phase"], "offered", "{ack}");
    assert!(codex_marker(&config).exists());
}

#[test]
fn a_codex_hook_with_no_rollout_reads_at_once_and_says_so() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = prompt_listener(2, inbox, &[OFFERED_ID]);
    let config = temp_config("codex-no-rollout");

    run_codex_prompt_submit(&base, &config, None);

    let seen = requests(&seen);
    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("an ack");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert!(ack.get("phase").is_none(), "{ack}");
    assert_eq!(ack["rollout"], false, "{ack}");
    assert!(!codex_marker(&config).exists());
}

#[test]
fn a_codex_hook_confirms_mail_the_model_answered_after() {
    let (base, seen) = prompt_listener(3, "", &[OFFERED_ID]);
    let config = temp_config("codex-confirm");
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    std::fs::write(codex_marker(&config), "").unwrap();
    let rollout = rollout_with(&config, &[assistant_line()]);

    run_codex_prompt_submit(&base, &config, Some(&rollout));

    let seen = requests(&seen);
    assert!(
        seen.iter()
            .any(|s| s.request_line.starts_with("POST /hook/offers"))
    );
    let ack = seen
        .iter()
        .find(|s| s.request_line.starts_with("POST /hook/ack"))
        .expect("a seen ack");
    let ack: serde_json::Value = serde_json::from_str(&ack.body).unwrap();
    assert_eq!(ack["message_ids"][0], OFFERED_ID);
    assert!(ack.get("phase").is_none(), "{ack}");
}

#[test]
fn a_codex_turn_that_stopped_before_the_model_isnt_confirmed() {
    // The context is in the rollout, but no model output follows it.
    let (base, seen) = prompt_listener(2, "", &[OFFERED_ID]);
    let config = temp_config("codex-stopped");
    std::fs::create_dir_all(config.join("marshal")).unwrap();
    std::fs::write(codex_marker(&config), "").unwrap();
    let rollout = rollout_with(&config, &[]);

    run_codex_prompt_submit(&base, &config, Some(&rollout));

    let seen = requests(&seen);
    assert!(
        seen.iter()
            .any(|s| s.request_line.starts_with("POST /hook/offers"))
    );
    assert!(
        !seen
            .iter()
            .any(|s| s.request_line.starts_with("POST /hook/ack")),
        "confirmed a turn the model never ran"
    );
}
