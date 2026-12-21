//! marshal-shim — stdio MCP server backed by a MykoClient.
//!
//! On startup the shim:
//! 1. connects MykoClient to MARSHAL_DAEMON_ADDRESS (default
//!    ws://localhost:6155),
//! 2. SETs a `Session` entity describing this Claude session,
//! 3. registers `on_command::<NotifyChannel>` so daemon-pushed notifications
//!    (currently: peer messages via `MessageNotifySaga`) are forwarded as
//!    `notifications/claude/channel` MCP events,
//! 4. serves stdio MCP with a curated tool surface backed by the MykoClient.

mod activity;

/// This shim's version, recorded on its session's row for the roster (MAR-119).
pub(crate) const SHIM_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The commit this shim was built from, when its build set `MARSHAL_BUILD_COMMIT`
/// (MAR-119): `MARSHAL_BUILD_COMMIT=$(git rev-parse --short=12 HEAD) cargo build`.
/// `None` for a build that didn't, so the roster says unknown rather than guess.
pub(crate) fn shim_commit() -> Option<String> {
    option_env!("MARSHAL_BUILD_COMMIT")
        .map(str::trim)
        .filter(|commit| !commit.is_empty())
        .map(str::to_owned)
}
mod channels;
mod codex_bridge;
mod codex_hook;
mod codex_setup;
mod doctor;
mod link;
mod mcp;
mod roster_read;
mod session_discovery;
mod spawn;
mod spawn_manage;
mod spawn_team;
mod statusline;
mod terminal_send;
mod tls_link;
mod tools;
mod transcript;
mod watchdog;

use anyhow::{Context, Result};
use chrono::Utc;
use hyphae::{Gettable, Watchable};
use marshal_entities::{
    AckMessages, AckMessagesResult, GetAllSessions, HostInfo, MessageId, NotifyChannel, Session,
    SessionId,
};
use mcp::ServerConfig;
use myko::{
    client::{ConnectionStatus, MykoClient},
    wire::{MEvent, MEventType},
};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use uuid::Uuid;

const DEFAULT_DAEMON_ADDRESS: &str = "ws://localhost:6155";

/// Env var that overrides the daemon WebSocket URL. Set this to point
/// the shim at a daemon other than the default `ws://localhost:6155` —
/// e.g. a daemon on another host or a non-default port. The plugin's
/// `.mcp.json` plumbs this through with `${MARSHAL_DAEMON_ADDRESS}`
/// substitution, so a user-shell `export` is enough to reach Claude
/// Code's spawned shim. The legacy `MYKO_ADDRESS` name is honored as
/// a fallback so existing setups don't break on upgrade.
const ADDRESS_ENV: &str = "MARSHAL_DAEMON_ADDRESS";
const ADDRESS_ENV_LEGACY: &str = "MYKO_ADDRESS";

/// Publisher ticks (5s each) our own session may be absent from the roster before
/// we conclude the registration was lost and re-SET. Two ticks (~10s) is long
/// enough that a just-sent SET has propagated, short enough that a dropped one
/// heals quickly instead of leaving the session write-blocked indefinitely.
const ROSTER_MISS_TICKS: u32 = 2;

/// Filename the shim reads from a per-user config dir when neither
/// `MARSHAL_DAEMON_ADDRESS` nor `MYKO_ADDRESS` is set in the
/// environment. The file contains a single line: the daemon URL.
///
/// Why: env-var propagation across shells (VS Code terminal, dev-channels
/// plugin spawn, Git Bash, cmd.exe) is fragile — a user-level env var set
/// after a parent process started isn't seen by that process or its
/// children. A file at a fixed path the operator owns is read fresh on
/// every shim startup, so it works regardless of how the shim was
/// invoked.
///
/// Search order, first match wins:
/// 1. Linux/macOS: `$XDG_CONFIG_HOME/marshal/daemon-address`, then
///    `$HOME/.config/marshal/daemon-address`.
/// 2. Windows: `%APPDATA%\marshal\daemon-address`, then
///    `%PROGRAMDATA%\marshal\daemon-address`.
const ADDRESS_FILE: &str = "daemon-address";

fn main() -> Result<()> {
    // Before anything builds a rustls config (see `tls_link::install_provider`).
    tls_link::install_provider();
    // Subcommands are dispatched BEFORE the async runtime is built so the
    // statusline (invoked on every Claude render) and the deploy smoke
    // test never pay for tokio / WS / MCP init. This is why both live as
    // subcommands of the one binary instead of separate artifacts that
    // would have to be built, deployed, and kept in lockstep.
    //
    // `--check` is the deploy role's idempotency smoke test ("does the
    // installed binary run on this host"). `statusline` renders Claude
    // Code's status prefix from stdin.
    let mut argv = std::env::args().skip(1);
    match argv.next().as_deref() {
        Some("-h" | "--help") => {
            print!("{}", usage());
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("marshal-shim {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--check") if argv.next().is_none() => {
            println!("ok");
            return Ok(());
        }
        // Read-only health check: is this binary the one on PATH, does the
        // daemon accept a connection, and is Claude Code wired to Marshal.
        // Exits non-zero if any check fails. See `doctor`.
        Some("doctor") if argv.next().is_none() => {
            return tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("building tokio runtime")?
                .block_on(doctor::run());
        }
        Some("statusline") if argv.next().is_none() => {
            statusline::render();
            return Ok(());
        }
        // Codex hook bridge (cross-platform, no shell): Codex runs
        // `marshal-shim codex-hook session-start|prompt-submit [base-url]` from
        // its `[hooks]` config. Also runs runtime-free — a single blocking POST
        // to the daemon's /hook/* endpoint. See `codex_hook`.
        Some("codex-hook") => {
            let ep = argv.next().unwrap_or_else(|| "prompt-submit".to_string());
            let base = argv.next();
            codex_hook::run(&ep, base.as_deref());
            return Ok(());
        }
        // Claude Code hook bridge: the same bridge, run from the plugin's
        // `hooks/hooks.json` as `marshal-shim claude-hook
        // session-start|prompt-submit|post-tool-use`. It pulls unread direct
        // messages into the turn, so a session launched without the channels
        // flag still receives them. `claude-hook wait` is the asyncRewake
        // waiter that wakes an idle session when mail arrives.
        Some("claude-hook") => {
            let ep = argv.next().unwrap_or_else(|| "prompt-submit".to_string());
            let base = argv.next();
            if ep == "wait" {
                codex_hook::wait_hook(base.as_deref());
            } else if ep == "stop-failure" {
                codex_hook::stop_failure_hook(base.as_deref());
            } else {
                codex_hook::run_for(codex_hook::Harness::Claude, &ep, base.as_deref());
            }
            return Ok(());
        }
        // Live inbox without the channels flag: Claude runs `marshal-shim watch
        // <session_id>` under its Monitor tool, and each message the daemon
        // hands back is printed as a Monitor event that wakes the session.
        // `--once` exits after one delivery, for a background Bash command.
        Some("watch") => {
            let mut args: Vec<String> = argv.by_ref().collect();
            let once = args.iter().any(|a| a == "--once");
            args.retain(|a| a != "--once");
            let mut args = args.into_iter();
            let sid = args
                .next()
                .context("usage: marshal-shim watch <session_id> [base-url] [--once]")?;
            let base = args.next();
            codex_hook::watch(&sid, base.as_deref(), once);
            return Ok(());
        }
        // Message the marshal from a terminal, outside any session. See
        // `terminal_send`.
        Some("all") => {
            let body = argv.collect::<Vec<_>>().join(" ");
            return run_terminal_send(terminal_send::Target::All, body);
        }
        Some("tell") => {
            let target = argv
                .next()
                .context("usage: marshal-shim tell <team, nickname or session id> <message>")?;
            let body = argv.collect::<Vec<_>>().join(" ");
            return run_terminal_send(terminal_send::Target::Named(target), body);
        }
        // Print the roster as JSON for other programs. See `roster_read`.
        // Pairing with a `--tls` daemon (MAR-24).
        Some("pair") => {
            let code = match argv.next() {
                Some(code) => code,
                None => {
                    let mut code = String::new();
                    std::io::stdin().read_line(&mut code)?;
                    code
                }
            };
            println!("{}", tls_link::pair_with_code(&code)?);
            return Ok(());
        }
        Some("pairing") if argv.next().is_none() => {
            match tls_link::load_pairing() {
                Some(pairing) => println!("{}", pairing.masked()),
                None => println!("this machine isn't paired"),
            }
            return Ok(());
        }
        Some("unpair") if argv.next().is_none() => {
            if tls_link::remove_pairing()? {
                println!("removed this machine's pairing");
            } else {
                println!("this machine isn't paired");
            }
            return Ok(());
        }
        Some("roster") if argv.next().is_none() => {
            return tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("building tokio runtime")?
                .block_on(roster_read::run());
        }
        // Start a Claude Code or Codex session in tmux and wait for it to join
        // the roster. See `spawn`.
        Some("spawn") => {
            let rest: Vec<String> = argv.collect();
            return spawn::run(&rest);
        }
        // Start a team of sessions from a TOML file. See `spawn_team`.
        Some("spawn-team") => {
            let rest: Vec<String> = argv.collect();
            return spawn_team::run(&rest);
        }
        // One-shot cross-platform setup: wire marshal into a Codex install
        // (CLI / IDE / desktop app) by writing the config.toml + AGENTS.md
        // managed blocks. For laptops / the desktop app where there's no
        // Ansible. See `codex_setup`.
        Some("codex-setup") => {
            let rest: Vec<String> = argv.collect();
            codex_setup::run(&rest)?;
            return Ok(());
        }
        // Opt-in Codex launcher with real idle-session wakeups. It starts the
        // managed Codex app-server, runs the local marshal bridge, then attaches
        // the normal Codex TUI to that shared server. See `codex_bridge`.
        Some("codex-run") => {
            let rest: Vec<String> = argv.collect();
            codex_bridge::run_codex(&rest)?;
            return Ok(());
        }
        // Long-lived local half of Codex live delivery. Normally started by
        // `codex-run`; exposed as a subcommand so services and tests can run it
        // independently.
        Some("codex-bridge") => {
            let rest: Vec<String> = argv.collect();
            return tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("building tokio runtime")?
                .block_on(codex_bridge::run(&rest));
        }
        Some(other) => {
            anyhow::bail!("unknown argument: {other} (try 'marshal-shim --help')");
        }
        None => {}
    }

    // Only the MCP-server path needs async. `#[tokio::main]` defaults to a
    // multi-thread runtime with all features; build the same explicitly so
    // the subcommands above stay runtime-free.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?
        .block_on(serve())
}

/// The `--help` text: the subcommands dispatched in `main`, and how the
/// default MCP-server mode finds the daemon.
fn usage() -> String {
    format!(
        "marshal-shim {version}
Connects an agent session to the Marshal daemon.

Usage: marshal-shim [COMMAND]

With no command, serves MCP on stdio for the agent session that started it.

Commands:
  doctor        Check this machine's setup and say how to fix what's wrong (read-only)
  statusline    Render the Claude Code status line prefix from stdin
  claude-hook   Forward a Claude hook, or wait for mail:
                claude-hook <session-start|prompt-submit|post-tool-use|wait> [base-url]
  watch         Print live mail: watch <session_id> [base-url] [--once]
  codex-hook    Forward a Codex hook to the daemon:
                codex-hook <session-start|session-end|prompt-submit|pre-tool-use|post-tool-use> [base-url]
  codex-setup   Wire Marshal into a Codex install (codex-setup --help for options)
  codex-run     Start Codex with Marshal live delivery
  codex-bridge  Run the Codex live-delivery bridge on its own (codex-run starts it)
  tell          Message a team, nickname or session from a terminal:
                tell <team, nickname or session id> <message>
  all           Message every session from a terminal: all <message>
  roster        Print the roster as JSON
  spawn         Start a session in tmux and wait for it to join:
                spawn <claude|codex> [--cwd <dir>] [--name <tmux session>] [--timeout <secs>]
                      [--task <text>] [--window]
                spawn list | attach <name> | stop <name>   (sessions spawn started)
  spawn-team    Start a team from a TOML file and give each member its task:
                spawn-team <team.toml> [--timeout <secs>]

Options:
  --check        Print \"ok\" and exit (install smoke test)
  -h, --help     Print this help and exit
  -V, --version  Print the version and exit

Daemon address, first match wins: the marshal/{ADDRESS_FILE} file in the
per-user config directory, then {ADDRESS_ENV}, then {ADDRESS_ENV_LEGACY},
then {DEFAULT_DAEMON_ADDRESS}.
",
        version = env!("CARGO_PKG_VERSION"),
    )
}

fn run_terminal_send(target: terminal_send::Target, body: String) -> Result<()> {
    anyhow::ensure!(!body.trim().is_empty(), "there's no message to send");
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?
        .block_on(terminal_send::run(target, body))
}

async fn serve() -> Result<()> {
    // Capture the spawner's pid FIRST — before any other startup work — so
    // the parent-death watchdog below baselines against the real spawner.
    // Captured later, a spawner that died during our own startup would have
    // already reparented us and the watchdog would baseline against the
    // subreaper instead, never firing.
    #[cfg(unix)]
    let initial_ppid = unsafe { libc::getppid() };

    init_logging();
    marshal_entities::link();

    // Resolution order, first match wins:
    //   1. config file at the per-user well-known path
    //   2. MARSHAL_DAEMON_ADDRESS env var
    //   3. legacy MYKO_ADDRESS env var
    //   4. compiled-in localhost default
    //
    // Config file BEFORE env (inverted from the usual env-wins convention)
    // because the shim's parent process tree is brittle on Windows: a
    // VS Code instance launched before fleet config was finalized
    // captures stale user-env values at start, and every terminal (and
    // every Claude.exe, and every shim) downstream of it inherits those
    // stale values. Claude Code's `.claude.json` mcpServers env block
    // does not reliably override inherited env in its stdio MCP spawn,
    // so env-wins meant a leaked value from a stale parent shadowed the
    // role-deployed per-host config file. Config-wins makes the file the
    // per-host source of truth; env becomes a deliberate one-off
    // override the operator can apply by deleting the file.
    let daemon_address = daemon_address();

    log::info!("[marshal-shim] connecting to {daemon_address}");

    let client = Arc::new(MykoClient::new());

    // Register on_command::<NotifyChannel> *before* we connect, so daemon-
    // pushed notifications that arrive between Session-SET and MCP-init are
    // buffered into a channel rather than dropped. The drain task that
    // forwards buffered notifications onto stdout is spawned later, once
    // the MCP `Notifier` exists.
    let (notify_tx, notify_rx) = mpsc::unbounded_channel::<NotifyChannel>();
    let notify_tx_oncmd = notify_tx.clone();
    let notify_guard = client.on_command::<NotifyChannel, _>(move |cmd, _responder| {
        let _ = notify_tx_oncmd.send(cmd);
    });
    Box::leak(Box::new(notify_guard));

    // Local session metadata.
    let cwd = std::env::current_dir()
        .context("getting cwd")?
        .display()
        .to_string();
    let pid = std::process::id();
    let git_branch = detect_git_branch(&cwd);
    let project = detect_project_basename(&cwd);
    let operator = detect_operator(&cwd);
    let host = detect_host();

    // Harness selection. Claude Code (default) discovers its canonical
    // session_id from `~/.claude` transcripts; Codex from its `~/.codex`
    // rollout store — Codex hands the id to neither its MCP servers nor this
    // shim (openai/codex#19937), so both harnesses learn it out-of-band from
    // disk. Set `MARSHAL_HARNESS=codex` in the `[mcp_servers.marshal].env`
    // block. Adopting the same id the daemon's `/hook/*` endpoints receive
    // keeps shim + hooks on a single Session row; we hard-fail rather than
    // register under a synthetic id and silently break peer routing.
    let is_codex = std::env::var("MARSHAL_HARNESS")
        .map(|h| h.eq_ignore_ascii_case("codex"))
        .unwrap_or(false);

    let (session_id, git_branch) = if is_codex {
        // Codex harness: the shim does NOT own identity. Codex never tells its
        // MCP servers which session they serve (openai/codex#19937), and disk
        // discovery is unreliable (spawn-vs-write race, resume, same-cwd
        // concurrency) — inferring an id gets peer attribution wrong, which
        // breaks reply routing. So under Codex the shim registers NO Session
        // and never sends with an inferred id: the daemon's SessionStart hook
        // registers the authoritative Session (Codex hands the hook the real
        // id) and injects it, and the agent passes it back as `asSession` on
        // write tools, which the shim forwards. This id is a local placeholder
        // that is never published to the daemon (registration is skipped
        // below), present only to satisfy the shared `ToolHost` shape.
        (
            SessionId(std::sync::Arc::from(format!("codex-shim-{pid}"))),
            git_branch,
        )
    } else {
        match session_discovery::resolve(&cwd) {
            Some(sid) => (sid, git_branch),
            None => anyhow::bail!(
                "could not discover Claude Code session_id from ~/.claude/projects/*/*.jsonl \
                 (cwd={cwd}); refusing to start under a synthetic id"
            ),
        }
    };

    // Resolve whether this session can actually RECEIVE live peer messages —
    // i.e. whether claude was launched with the channels flag. There is no
    // in-band MCP signal for this, so it's read from the parent cmdline
    // (blocking; Windows shells out to Get-CimInstance once). Reported to the
    // daemon on the Session so SendMessage can report delivered_live HONESTLY
    // (a flag-off recipient is queued to its inbox, never claimed as live).
    // `None` = parent unreadable (legacy/unknown). The user-facing RECV-OFF
    // warning does NOT depend on this startup read — the statusline detects
    // live on every render, which is race-free across resume. Codex has no
    // channels flag and delivers inbound via hooks, so it's simply unknown.
    let channels_enabled = if is_codex {
        None
    } else {
        tokio::task::spawn_blocking(channels::detect)
            .await
            .unwrap_or(None)
    };

    // Live fields from Claude's per-PID manifest: the session name (its
    // `/rename` value or auto-title), the busy/idle/shell activity, and the
    // interactive/bg kind. The publisher loop re-reads them — event-driven via
    // the manifest fs-watch below, tick as backstop — so a mid-session rename
    // or turn-state flip lands on the roster. Codex has no such manifest → None
    // (its identity is hook-owned).
    let manifest = if is_codex {
        None
    } else {
        session_discovery::parent_pid().and_then(session_discovery::manifest_fields)
    };
    let session_name = manifest.as_ref().and_then(|m| m.name.clone());
    let activity = manifest.as_ref().and_then(|m| m.activity.clone());
    let activity_at = session_discovery::activity_at(
        activity.as_deref(),
        manifest.as_ref().and_then(|m| m.status_updated_at),
        Utc::now().timestamp_millis(),
    );
    let kind = manifest.and_then(|m| m.kind);

    let session = Session {
        id: session_id.clone(),
        client_id: None,
        agent_id: codex_hook::agent_id_from_env(),
        pid,
        cwd: cwd.clone(),
        git_branch: git_branch.clone(),
        current_task: default_current_task(&cwd, git_branch.as_deref()),
        session_name,
        activity,
        activity_at,
        kind,
        connected_at: Utc::now().timestamp_millis(),
        last_activity_at: None,
        last_tool: None,
        last_tool_at: None,
        operator: Some(operator.clone()),
        host: Some(host.clone()),
        project: project.clone(),
        channels_enabled,
        // The drain task below acks each direct push once it is written to
        // Claude, so the daemon can leave it unread until then.
        acks_pushes: (!is_codex).then_some(true),
        current_task_at: None,
        // MAR-150: the agent's own pid, since `pid` is this shim's.
        agent_pid: session_discovery::parent_pid(),
        shim_version: Some(SHIM_VERSION.to_string()),
        shim_commit: shim_commit(),
        waiter_unreachable_since: None,
        last_heard_at: None,
        // MUS-3: the same harness and identity the hooks report, since this
        // SET replaces the row the hooks wrote.
        harness: Some(if is_codex { "codex" } else { "claude" }.to_string()),
        identity: std::env::var("MARSHAL_IDENTITY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
        usage_limited_at: None,
        usage_limited_until: None,
    };
    let session = Arc::new(Mutex::new(session));

    // Open the long-lived `GetAll*` subscriptions BEFORE we connect so
    // they're primed by the time the WS handshake completes — tools and
    // resources that snapshot them (roster, rooms, send_message
    // recipient resolution) don't race the server's first response.
    let sessions_cell = client.watch_query::<GetAllSessions>(GetAllSessions {});
    let rooms_cell =
        client.watch_query::<marshal_entities::GetAllRooms>(marshal_entities::GetAllRooms {});
    let members_cell = client
        .watch_query::<marshal_entities::GetAllRoomMembers>(marshal_entities::GetAllRoomMembers {});
    let nicknames_cell = client.watch_query::<marshal_entities::GetAllSessionNicknames>(
        marshal_entities::GetAllSessionNicknames {},
    );
    // The daemon's live connections (it doesn't persist them), for the
    // registration self-check: a row bound to a connection that's gone is a
    // lost registration (MAR-125).
    let clients_cell = client.watch_query::<myko::entities::client::GetAllClients>(
        myko::entities::client::GetAllClients {},
    );
    let wake_watchers_cell = client.watch_query::<marshal_entities::GetAllWakeWatchers>(
        marshal_entities::GetAllWakeWatchers {},
    );

    // Mirror this session's daemon-ASSIGNED nickname to a per-session config
    // file so the runtime-free statusline (a daemon-less subcommand) shows the
    // SAME handle peers address — the daemon salts a nickname on collision, so
    // the statusline's local `nickname()` would otherwise mis-route.
    //
    // The write is REACTIVE: a subscription on the nickname view wakes the
    // writer the instant the assignment lands, so after a (re)connect the
    // statusline shows the salted handle immediately (bounded only by the WS
    // round-trip) rather than up to a poll interval later. A slow backstop tick
    // also runs so the writer re-reads the id and follows a canonical-id drift
    // (compact/clear), and as a safety net for any missed notification.
    let nicknames_for_mirror = nicknames_cell.clone();
    let session_for_mirror = Arc::clone(&session);
    let mirror_wake = Arc::new(tokio::sync::Notify::new());
    let mirror_wake_sub = Arc::clone(&mirror_wake);
    let nickname_mirror_guard = nicknames_cell.subscribe(move |_| mirror_wake_sub.notify_one());
    nicknames_cell.own(nickname_mirror_guard);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut written: Option<String> = None;
        loop {
            // Wake on either the assignment view changing (reactive, immediate)
            // or the backstop tick (drift-follow + missed-notification safety).
            tokio::select! {
                _ = interval.tick() => {}
                _ = mirror_wake.notified() => {}
            }
            let sid = session_for_mirror.lock().unwrap().id.clone();
            let assigned = nicknames_for_mirror
                .get()
                .iter()
                .find(|n| n.id.0.as_ref() == sid.0.as_ref())
                .map(|n| n.nickname.clone());
            if let Some(nick) = assigned
                && written.as_deref() != Some(nick.as_str())
            {
                write_assigned_nickname(sid.0.as_ref(), &nick);
                written = Some(nick);
            }
        }
    });

    // Re-SET our Session on every connect. The daemon holds session state
    // in-memory, so a daemon restart drops every roster entry; we have to
    // re-publish on reconnect or peers can't see us anymore. This also
    // handles the initial connection — the subscriber fires synchronously
    // the moment the WebSocket opens.
    let session_for_resend = Arc::clone(&session);
    let client_for_resend = Arc::clone(&client);
    let conn_guard = client.connection_status().subscribe(move |signal| {
        if let hyphae::Signal::Value(status) = signal {
            match &**status {
                ConnectionStatus::Connected(addr) => {
                    // Under Codex the shim owns no Session (the SessionStart
                    // hook registers the authoritative one) — so skip the
                    // re-SET, which would publish the placeholder id.
                    if is_codex {
                        log::info!("[marshal-shim] connected to {addr} (codex: no self-register)");
                    } else {
                        log::info!("[marshal-shim] connected to {addr} — (re)sending session");
                        let snapshot = session_for_resend.lock().unwrap().clone();
                        emit_session_set(&client_for_resend, &snapshot, &session_for_resend);
                    }
                }
                ConnectionStatus::Disconnected => {
                    log::warn!("[marshal-shim] disconnected");
                }
                _ => {}
            }
        }
    });
    client.connection_status().own(conn_guard);

    // All queries / handlers / connection subscribers are registered.
    // Now it's safe to start the WS handshake.
    tls_link::connect(&client, daemon_address.clone());

    // MAR-167: a connection that looks up but on which nothing, not even a
    // pong, has arrived for a few seconds is dropped and made again, so a
    // send's one resend (MAR-166) reaches a live daemon.
    let client_for_watchdog = Arc::clone(&client);
    let watchdog_reconnects = watchdog::spawn(
        Arc::clone(&client),
        move || {
            client_for_watchdog.set_address(None);
            tls_link::connect(&client_for_watchdog, daemon_address.clone());
        },
        watchdog::Config::DEFAULT,
    );

    // Parent-death watchdog — defense in depth beside the exit-on-EOF path.
    // Stdin EOF is the primary death signal, but it never arrives when a
    // duplicated pipe fd survives in some other process, or when a long-lived
    // app-server keeps holding the stdin of a finished conversation's server.
    // Our spawner dying reparents us; once that happens no MCP client can
    // ever reach us again, so fold into the same deregister+exit path.
    #[cfg(unix)]
    {
        // A ppid of 1 at process start means the spawner is already gone (or
        // this is a deliberately daemonized launch): reparenting is
        // undetectable there, so the watchdog would either misfire or never
        // fire — skip and rely on the exit-on-EOF path alone.
        if initial_ppid > 1 {
            let client_for_watchdog = Arc::clone(&client);
            let session_for_watchdog = Arc::clone(&session);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    let ppid = unsafe { libc::getppid() };
                    if ppid != initial_ppid {
                        log::warn!(
                            "[marshal-shim] parent {initial_ppid} exited (reparented to {ppid}); shutting down"
                        );
                        deregister_and_exit(&client_for_watchdog, &session_for_watchdog, is_codex);
                    }
                }
            });
        }
    }

    let host = Arc::new(tools::ToolHost {
        client: Arc::clone(&client),
        pid,
        cwd: cwd.clone(),
        is_codex,
        session: Arc::clone(&session),
        sessions_cell,
        rooms_cell,
        members_cell,
        nicknames_cell,
        wake_watchers_cell,
        clients_cell,
    });

    // Clone: the liveness publisher below also needs the host (for the roster
    // cell it uses to verify our own registration landed).
    let handler = Arc::new(tools::CoordHandler {
        host: Arc::clone(&host),
    });

    // Inbound-delivery differs by harness: Claude gets a live channel push,
    // Codex gets the hook-injected <marshal_inbox> block (it has no server→model
    // push). Describe the one this agent actually gets.
    let inbound_line = if is_codex {
        "Inbound direct messages appear as an injected `<marshal_inbox>` block."
    } else {
        "Inbound direct messages arrive as `notifications/claude/channel` events."
    };
    // Identity line is harness-aware. Under Codex the shim owns no session id
    // (its `session_id` here is a placeholder), so asserting it would tell the
    // agent the WRONG identity — defer to the authoritative <marshal_session>
    // block the SessionStart hook injects. Claude's shim owns the real id.
    let identity_line = if is_codex {
        format!(
            "You are a marshal-connected Codex session in {cwd}. Use the id from \
             <marshal_session> as `asSession` on writes and `?asSession=` on \
             caller-relative reads."
        )
    } else {
        format!("You are marshal session {} in {cwd}.", session_id.0)
    };
    let config = ServerConfig {
        name: "marshal-shim".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        instructions: format!(
            "{identity_line} Marshal supports coordination with sibling coding-agent sessions.\n\
             \n\
             Read state via `marshal://` resources; write via Marshal tools.\n\
             \n\
             Address peers by nickname, session id, or id prefix. Address a human \
             by the operator email on the roster; it routes to their most-active \
             agent. A push or inbox entry marked for your operator is addressed to \
             a human: relay it to them; do not act on it or answer for them.\n\
             {coordination}\n\
             \n\
             {inbound_line}",
            coordination = marshal_entities::COORDINATION_GUIDANCE,
        ),
        tools: tools::tools_def(is_codex),
        resources: tools::resources_def(is_codex),
    };

    // Event-driven git-branch refresh. A checkout/switch rewrites the repo's
    // `.git/HEAD`; an OS fs-watch on it pushes the new branch to the roster the
    // moment it changes — no polling, no per-tick git spawn. The operator's own
    // statusline already recomputes the branch per render; this keeps PEERS'
    // roster view current too. The debouncer is leaked to live for the process
    // lifetime; the callback reads the live session id (so it follows an id
    // reconcile) and only pushes when the branch actually changed.
    //
    // MAR-153: the agent's live cwd (its hooks report it on the row) can leave
    // the launch directory, so the watcher reads the branch where the agent is
    // now (`followed`), not where it started; the publisher loop below follows
    // the moves.
    let followed = Arc::new(Mutex::new(cwd.clone()));
    if let Some(head_dir) = repo_toplevel(&cwd).and_then(|top| resolve_git_head_dir(&top)) {
        use notify_debouncer_mini::{DebounceEventResult, new_debouncer, notify::RecursiveMode};
        let client_for_watch = Arc::clone(&client);
        let session_for_watch = Arc::clone(&session);
        let followed_for_watch = Arc::clone(&followed);
        let mut last_branch = git_branch.clone(); // startup value is already SET
        match new_debouncer(
            std::time::Duration::from_millis(200),
            move |result: DebounceEventResult| {
                let touched_head = matches!(&result, Ok(events)
                    if events.iter().any(|e| e.path.file_name().is_some_and(|n| n == "HEAD")));
                if !touched_head {
                    return;
                }
                let cwd_for_watch = followed_for_watch.lock().unwrap().clone();
                let current = detect_git_branch(&cwd_for_watch);
                if current == last_branch {
                    return;
                }
                let previous_branch = std::mem::replace(&mut last_branch, current.clone());
                let (id, followed) = {
                    let s = session_for_watch.lock().unwrap();
                    let followed = followed_current_task(
                        &cwd_for_watch,
                        previous_branch.as_deref(),
                        current.as_deref(),
                        s.current_task.as_deref(),
                    );
                    (s.id.clone(), followed)
                };
                let arc_branch = current.as_deref().map(Arc::<str>::from);
                let _ = client_for_watch.send_command::<marshal_entities::SetSessionGitBranch, ()>(
                    &marshal_entities::SetSessionGitBranch {
                        id,
                        git_branch: arc_branch,
                    },
                );
                if let Some(task) = &followed {
                    let _ = client_for_watch
                        .send_command::<marshal_entities::SetSessionCurrentTask, ()>(
                            &marshal_entities::SetSessionCurrentTask {
                                id: session_for_watch.lock().unwrap().id.clone(),
                                current_task: task.as_deref().map(Arc::<str>::from),
                            },
                        );
                }
                if let Ok(mut s) = session_for_watch.lock() {
                    s.git_branch = current;
                    if let Some(task) = followed {
                        s.current_task = task;
                    }
                }
                log::info!(
                    "[marshal-shim] git branch changed -> {last_branch:?}; pushed to roster"
                );
            },
        ) {
            Ok(mut debouncer) => match debouncer
                .watcher()
                .watch(&head_dir, RecursiveMode::NonRecursive)
            {
                Ok(()) => {
                    log::info!(
                        "[marshal-shim] watching {} for branch changes",
                        head_dir.display()
                    );
                    Box::leak(Box::new(debouncer));
                }
                Err(e) => log::warn!("[marshal-shim] HEAD watch failed: {e}"),
            },
            Err(e) => log::warn!("[marshal-shim] git watcher init failed: {e}"),
        }
    }

    // Activity tracker: bumped by the MCP dispatcher on each request and
    // start/end-bracketed around tools/call. The roster-publish loop uses
    // it to keep `Session.last_activity_at` / `last_tool` / `last_tool_at`
    // current upstream.
    let activity = Arc::new(activity::Activity::new());

    // Roster liveness publisher: every 5s, dispatch the three liveness
    // setters with the current snapshot. The cadence is a deliberate
    // compromise — per-tool-call would flood the daemon, while a
    // longer interval would lag the staleness-detection signal.
    // Setter dispatch is cheap (single command, server-side write) so
    // 5s × ~12/min × ~hours of session is negligible.
    //
    // The publisher also keeps the local `session` mirror in sync so
    // a reconnect re-SET (which sends the full Session entity by
    // design) reflects the latest liveness values rather than
    // clobbering them with stale defaults.
    let activity_for_publish = Arc::clone(&activity);
    let client_for_publish = Arc::clone(&client);
    let watchdog_for_publish = Arc::clone(&watchdog_reconnects);
    let session_for_publish = Arc::clone(&session);
    // The live roster we already subscribe to — ground truth for whether our own
    // registration actually landed (see the self-check in the publisher loop).
    let host_for_publish = Arc::clone(&host);
    let followed_for_publish = Arc::clone(&followed);
    // The parent `claude` pid is stable for this shim's lifetime; we poll its
    // live per-PID manifest to detect canonical-id drift (compact/clear).
    // Codex has no per-PID session manifest, and its SessionStart hook
    // (matcher covers startup|resume|clear|compact) re-registers the Session
    // on drift — so shim-side self-heal is a no-op under the Codex harness.
    let parent_pid_for_publish = if is_codex {
        None
    } else {
        session_discovery::parent_pid()
    };

    // Event-driven manifest refresh. Claude rewrites ~/.claude/sessions/<pid>.json
    // on every turn-state flip (busy↔idle) and `/rename`; an fs-watch wakes the
    // publisher the instant it changes, so `activity` and `session_name` track in
    // near real time rather than only on the 5s backstop tick. Watch the whole
    // sessions dir (the file is atomically replaced on write); extra wakes from
    // sibling sessions are cheap no-ops — the loop re-reads OURS and diffs before
    // pushing. Codex has no manifest → no watch. Debouncer leaked for the process
    // lifetime, matching the HEAD watcher above.
    let manifest_wake = Arc::new(tokio::sync::Notify::new());
    if !is_codex && let Some(dir) = session_discovery::sessions_dir() {
        use notify_debouncer_mini::{DebounceEventResult, new_debouncer, notify::RecursiveMode};
        let wake = Arc::clone(&manifest_wake);
        match new_debouncer(
            std::time::Duration::from_millis(150),
            move |_r: DebounceEventResult| wake.notify_one(),
        ) {
            Ok(mut debouncer) => {
                match debouncer.watcher().watch(&dir, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        log::info!(
                            "[marshal-shim] watching {} for turn-state changes",
                            dir.display()
                        );
                        Box::leak(Box::new(debouncer));
                    }
                    Err(e) => log::warn!("[marshal-shim] manifest watch failed: {e}"),
                }
            }
            Err(e) => log::warn!("[marshal-shim] manifest watcher init failed: {e}"),
        }
    }
    let manifest_wake_for_publish = Arc::clone(&manifest_wake);

    tokio::spawn(async move {
        // Under Codex the shim owns no Session, so there is nothing to publish
        // liveness for — the SessionStart / UserPromptSubmit hooks bump the
        // authoritative Session's activity. Skip the whole publisher.
        if is_codex {
            return;
        }
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Cache the last-pushed values so we only dispatch setters
        // that actually changed — keeps the daemon's event log from
        // accumulating no-op SETs every tick.
        let mut pushed_activity_at: Option<i64> = None;
        let mut pushed_tool: Option<String> = None;
        let mut pushed_tool_at: Option<i64> = None;
        // Seed from the value SET at registration so an unchanged name is
        // never re-pushed; only an actual `/rename` dispatches a setter.
        let mut pushed_session_name: Option<String> =
            session_for_publish.lock().unwrap().session_name.clone();
        let mut pushed_activity: Option<String> =
            session_for_publish.lock().unwrap().activity.clone();
        // The `activity_at` (MAR-58) last pushed with it, seeded the same way;
        // not `pushed_activity_at`, which tracks `last_activity_at`.
        let mut pushed_activity_changed_at: Option<i64> =
            session_for_publish.lock().unwrap().activity_at;
        // MAR-114: whether this session's wait hook can reach the daemon, as
        // its waiter's marker says. Seeded from registration (none).
        let mut pushed_waiter_unreachable: Option<i64> =
            session_for_publish.lock().unwrap().waiter_unreachable_since;
        // Consecutive ticks our own session was absent from the roster.
        let mut missing_from_roster: u32 = 0;
        // MAR-153: the HEAD file of the repository the agent is in now, found
        // when its cwd last moved, read each tick for the branch.
        let mut followed_head: Option<std::path::PathBuf> = {
            let start = followed_for_publish.lock().unwrap().clone();
            repo_toplevel(&start).and_then(|top| resolve_git_head_dir(&top))
        };
        loop {
            // Wake on the 5s backstop tick OR the instant the manifest changes
            // (turn-state flip / rename), whichever comes first.
            tokio::select! {
                _ = interval.tick() => {}
                _ = manifest_wake_for_publish.notified() => {}
            }

            // Self-heal canonical-id drift. On a compact/clear, Claude re-mints
            // this session's id but keeps the same process + MCP shim running,
            // so our inherited CLAUDE_CODE_SESSION_ID env is frozen at the OLD
            // id. Claude DOES keep its per-PID manifest current, so we poll it:
            // if the canonical id moved, DEL the stale Session and re-SET under
            // the new id. The re-SET also refreshes the client_id binding from
            // the live connection — which is what unblocks send_message without
            // a manual `/mcp reconnect`.
            if let Some(current_canonical) =
                parent_pid_for_publish.and_then(session_discovery::canonical_session_id)
            {
                let registered = session_for_publish.lock().unwrap().id.clone();
                if current_canonical != registered {
                    log::warn!(
                        "[marshal-shim] canonical session id drifted {} -> {}; re-registering",
                        registered.0,
                        current_canonical.0
                    );
                    let refreshed = {
                        let mut sess = session_for_publish.lock().unwrap();
                        emit_session_leave(&client_for_publish, &sess);
                        sess.id = current_canonical.clone();
                        sess.clone()
                    };
                    emit_session_set(&client_for_publish, &refreshed, &session_for_publish);
                }
            }

            // Self-verifying registration. The drift check above depends on
            // Claude's per-PID manifest, which can silently return None, and the
            // re-SET on connect is fire-and-forget with no ack or retry. Either
            // hole leaves this session off the roster indefinitely — READS keep
            // working (they need no roster membership) while every write fails
            // "caller has no session on the roster", which reads as "marshal is
            // half-broken" rather than "I'm unregistered". The roster we already
            // subscribe to is ground truth, so check it directly and re-publish.
            {
                let (me, channels_enabled) = {
                    let s = session_for_publish.lock().unwrap();
                    (s.id.clone(), s.channels_enabled)
                };
                let sessions = host_for_publish.sessions_cell.get();
                let empty = sessions.is_empty();
                let present =
                    registered_on_roster(&sessions, &host_for_publish.clients_cell.get(), &me);
                // Health word for the statusline. "ok" when we're on the roster (or it
                // hasn't synced yet — the statusline's own daemon probe covers a real
                // outage); "unregistered" when the roster is populated but we're absent
                // — the send-blocked state a passive reader can't otherwise see. The
                // file mtime (rewritten here every tick) is the "shim alive" heartbeat.
                //
                // MAR-130: and whether this shim's own link to the daemon is up,
                // so the statusline reads reachability here instead of opening
                // a bare TCP connection to the daemon on every render, which the
                // front logs as a refusal.
                let linked = matches!(
                    client_for_publish.connection_status_sync(),
                    ConnectionStatus::Connected(_)
                );
                write_health(
                    me.0.as_ref(),
                    &health_line(
                        if present || empty {
                            "ok"
                        } else {
                            "unregistered"
                        },
                        linked,
                        watchdog_for_publish.load(std::sync::atomic::Ordering::Relaxed),
                    ),
                );
                // Live-channel state for the statusline's `no live channel` warning —
                // a DISTINCT signal from health/registration: a fully-registered
                // session can still be flag-off (forked/resumed launches bypass the
                // wrapper), which silently drops live delivery. Static per session
                // (detected once at startup); rewritten here keyed to the CURRENT id so
                // it follows a canonical-id reconcile.
                write_channels(me.0.as_ref(), channels_enabled);
                let (next, resend) = roster_miss_step(missing_from_roster, empty, present);
                missing_from_roster = next;
                if resend {
                    log::warn!(
                        "[marshal-shim] session {} absent from roster — re-SETting",
                        me.0
                    );
                    let snapshot = session_for_publish.lock().unwrap().clone();
                    emit_session_set(&client_for_publish, &snapshot, &session_for_publish);
                }
            }

            // Target the CURRENT id (it may have just been reconciled above) so
            // liveness setters never write to a stale/dead session row.
            let session_id_for_publish = session_for_publish.lock().unwrap().id.clone();

            // MAR-153: follow the agent's live cwd. Its hooks write `cwd` on the
            // row as the agent moves; the shim, on the same machine, resolves
            // which repository that is (the daemon can't, for a remote shim)
            // and keeps `project` and `git_branch` with it, so the roster and
            // the `project:` rooms say where the agent is working now.
            let row_cwd = host_for_publish
                .sessions_cell
                .get()
                .iter()
                .find(|s| s.id == session_id_for_publish)
                .map(|s| s.cwd.clone())
                .filter(|c| !c.is_empty());
            let mut moved_project: Option<Option<String>> = None;
            if let Some(row_cwd) = row_cwd {
                let previous = followed_for_publish.lock().unwrap().clone();
                // Only a directory that exists here: the shim can't resolve one
                // that doesn't (a hook's fixture path, a directory since
                // removed), and "not a repository" would wrongly drop the
                // project and its room. Looked at again each tick, a stat.
                if row_cwd != previous && std::path::Path::new(&row_cwd).is_dir() {
                    let at = row_cwd.clone();
                    let (top, project) = tokio::task::spawn_blocking(move || {
                        (repo_toplevel(&at), repo_project(&at))
                    })
                    .await
                    .unwrap_or((None, None));
                    followed_head = top.as_deref().and_then(resolve_git_head_dir);
                    *followed_for_publish.lock().unwrap() = row_cwd.clone();
                    log::info!("[marshal-shim] the agent moved to {row_cwd} (project {project:?})");
                    if let Ok(mut s) = session_for_publish.lock() {
                        // A re-registration carries the place the agent is now.
                        s.cwd = row_cwd;
                    }
                    moved_project = Some(project);
                }
            }
            let place = {
                let s = session_for_publish.lock().unwrap();
                (s.project.clone(), s.git_branch.clone())
            };
            let changes = place_changes(
                &place,
                moved_project,
                followed_head.as_deref().map(head_branch),
            );
            if let Some(project) = changes.project {
                let _ = client_for_publish.send_command::<marshal_entities::SetSessionProject, ()>(
                    &marshal_entities::SetSessionProject {
                        id: session_id_for_publish.clone(),
                        project: project.as_deref().map(Arc::<str>::from),
                    },
                );
                if let Ok(mut s) = session_for_publish.lock() {
                    s.project = project;
                }
            }
            if let Some(branch) = changes.git_branch {
                let _ = client_for_publish
                    .send_command::<marshal_entities::SetSessionGitBranch, ()>(
                        &marshal_entities::SetSessionGitBranch {
                            id: session_id_for_publish.clone(),
                            git_branch: branch.as_deref().map(Arc::<str>::from),
                        },
                    );
                if let Ok(mut s) = session_for_publish.lock() {
                    s.git_branch = branch;
                }
            }

            // Follow mid-session manifest changes (same file the drift check
            // above reads): the `/rename` name and the live busy/idle activity.
            // One read, push each field only when it actually changed.
            let manifest = parent_pid_for_publish.and_then(session_discovery::manifest_fields);
            let current_session_name = manifest.as_ref().and_then(|m| m.name.clone());
            let status_updated_at = manifest.as_ref().and_then(|m| m.status_updated_at);
            let current_activity = manifest.and_then(|m| m.activity);
            if pushed_session_name != current_session_name {
                let arc_name = current_session_name.as_deref().map(Arc::<str>::from);
                let _ = client_for_publish
                    .send_command::<marshal_entities::SetSessionSessionName, ()>(
                        &marshal_entities::SetSessionSessionName {
                            id: session_id_for_publish.clone(),
                            session_name: arc_name,
                        },
                    );
                if let Ok(mut s) = session_for_publish.lock() {
                    s.session_name = current_session_name.clone();
                }
                pushed_session_name = current_session_name;
            }
            match session_discovery::activity_push(
                pushed_activity.as_deref(),
                pushed_activity_changed_at,
                current_activity.as_deref(),
                status_updated_at,
                Utc::now().timestamp_millis(),
            ) {
                session_discovery::ActivityPush::Nothing => {}
                session_discovery::ActivityPush::ActivityAndTime(activity_at) => {
                    let arc_activity = current_activity.as_deref().map(Arc::<str>::from);
                    log_if_refused(
                        "activity",
                        client_for_publish
                            .send_command::<marshal_entities::SetSessionActivity, ()>(
                                &marshal_entities::SetSessionActivity {
                                    id: session_id_for_publish.clone(),
                                    activity: arc_activity,
                                },
                            ),
                    );
                    // MAR-58: when it changed, pushed right after the activity
                    // itself. A failure is logged, not retried: the next change
                    // or re-register sends it again, and a moment's skew between
                    // the two fields is acceptable.
                    push_activity_at(&client_for_publish, &session_id_for_publish, activity_at);
                    if let Ok(mut s) = session_for_publish.lock() {
                        s.activity = current_activity.clone();
                        s.activity_at = activity_at;
                    }
                    pushed_activity = current_activity;
                    pushed_activity_changed_at = activity_at;
                }
                session_discovery::ActivityPush::TimeOnly(at) => {
                    // The same activity, set again since the last read (a flip
                    // and back): only its time moves.
                    push_activity_at(&client_for_publish, &session_id_for_publish, Some(at));
                    if let Ok(mut s) = session_for_publish.lock() {
                        s.activity_at = Some(at);
                    }
                    pushed_activity_changed_at = Some(at);
                }
            }

            // The waiter can't report its own trouble: its hooks are what
            // can't reach the daemon. This connection can, so it says so.
            let waiter_unreachable =
                codex_hook::waiter_failing_since(session_id_for_publish.0.as_ref());
            if pushed_waiter_unreachable != waiter_unreachable {
                log_if_refused(
                    "waiter_unreachable_since",
                    client_for_publish
                        .send_command::<marshal_entities::SetSessionWaiterUnreachableSince, ()>(
                            &marshal_entities::SetSessionWaiterUnreachableSince {
                                id: session_id_for_publish.clone(),
                                waiter_unreachable_since: waiter_unreachable,
                            },
                        ),
                );
                if let Ok(mut s) = session_for_publish.lock() {
                    s.waiter_unreachable_since = waiter_unreachable;
                }
                pushed_waiter_unreachable = waiter_unreachable;
            }

            let last_activity_at = activity_for_publish.last_activity_ms();
            let last_activity_at = if last_activity_at > 0 {
                Some(last_activity_at)
            } else {
                None
            };
            let last_tool = activity_for_publish.last_tool_name();
            let last_tool_at = activity_for_publish.last_tool_ms();
            let last_tool_at = if last_tool_at > 0 {
                Some(last_tool_at)
            } else {
                None
            };

            if pushed_activity_at != last_activity_at {
                let _ = client_for_publish
                    .send_command::<marshal_entities::SetSessionLastActivityAt, ()>(
                        &marshal_entities::SetSessionLastActivityAt {
                            id: session_id_for_publish.clone(),
                            last_activity_at,
                        },
                    );
                pushed_activity_at = last_activity_at;
            }
            if pushed_tool != last_tool {
                let arc_tool = last_tool.as_deref().map(Arc::<str>::from);
                let _ = client_for_publish
                    .send_command::<marshal_entities::SetSessionLastTool, ()>(
                        &marshal_entities::SetSessionLastTool {
                            id: session_id_for_publish.clone(),
                            last_tool: arc_tool,
                        },
                    );
                pushed_tool = last_tool.clone();
            }
            if pushed_tool_at != last_tool_at {
                let _ = client_for_publish
                    .send_command::<marshal_entities::SetSessionLastToolAt, ()>(
                        &marshal_entities::SetSessionLastToolAt {
                            id: session_id_for_publish.clone(),
                            last_tool_at,
                        },
                    );
                pushed_tool_at = last_tool_at;
            }

            // Mirror to the local Session so reconnect re-SETs
            // include the latest liveness values.
            if let Ok(mut sess) = session_for_publish.lock() {
                sess.last_activity_at = last_activity_at;
                sess.last_tool = last_tool.clone();
                sess.last_tool_at = last_tool_at;
            }
        }
    });

    let notify_rx = Mutex::new(Some(notify_rx));
    let client_for_acks = Arc::clone(&client);
    let served = mcp::serve_stdio(config, handler, Arc::clone(&activity), move |notifier| {
        // Spawn a task that drains the NotifyChannel buffer and emits each
        // one onto stdout via the MCP writer. The buffer accumulated any
        // notifications that fired before MCP init.
        if let Some(mut rx) = notify_rx.lock().ok().and_then(|mut g| g.take()) {
            tokio::spawn(async move {
                while let Some(cmd) = rx.recv().await {
                    forward_push(&notifier, &client_for_acks, cmd);
                }
            });
            log::info!("[marshal-shim] notification drain task started");
        }
    })
    .await;

    // Stdin EOF: our MCP client is gone and no one will ever speak to us
    // again. Take our roster row down now (the daemon's staleness sweep is
    // only a lagging backstop) and exit the process.
    if let Err(e) = &served {
        log::warn!("[marshal-shim] MCP serve ended with error: {e}");
    }
    log::info!("[marshal-shim] stdin closed; deregistering and exiting");
    deregister_and_exit(&client, &session, is_codex);
}

/// Hand a daemon push to Claude. A direct message or @mention ping is acked
/// once it has been written and flushed to Claude's stdin: the daemon leaves
/// a direct message unread until then (our Session sets `acks_pushes`), so
/// one that never gets this far comes back in the next inbox pull. A failed
/// write, or an ack that doesn't land, leaves it unread; showing it twice
/// beats losing it. A flushed line is not proof Claude showed it (Claude may
/// stop reading and die with it in the pipe), but MCP notifications have no
/// ack, so this is as far as the shim can see. A mention ping is a direct message too, so acking it keeps
/// the per-turn inbox from showing it again. Any other push is passed on
/// without an ack.
fn forward_push(notifier: &mcp::Notifier, client: &Arc<MykoClient>, cmd: NotifyChannel) {
    let kind = cmd.meta.get("kind").and_then(serde_json::Value::as_str);
    let acked_message_id = matches!(kind, Some("new_message" | "mention"))
        .then(|| {
            cmd.meta
                .get("message_id")
                .and_then(serde_json::Value::as_str)
        })
        .flatten()
        .map(|id| MessageId(Arc::from(id)));
    let Some(message_id) = acked_message_id else {
        notifier.channel(cmd.content, cmd.meta);
        return;
    };
    let written = notifier.channel_written(cmd.content, cmd.meta);
    let client = Arc::clone(client);
    tokio::spawn(async move {
        if written.await.is_err() {
            log::warn!(
                "[marshal-shim] push {} not written to Claude; left unread",
                message_id.0
            );
            return;
        }
        // Fire-and-forget like the liveness setters: a lost ack leaves the
        // message unread, which the next inbox pull repairs.
        let _ = client.send_command::<AckMessages, AckMessagesResult>(&AckMessages {
            message_ids: vec![message_id],
            as_session: None,
            phase: None,
        });
    });
}

/// Best-effort roster deregistration followed by a hard process exit.
///
/// `std::process::exit` (not a plain return) is deliberate. Returning would
/// drop the tokio runtime, whose Drop blocks on in-flight blocking-pool work
/// (tokio's stdin reader among it), and the MykoClient's OS threads would
/// keep reconnecting regardless — the process would outlive its session
/// indefinitely. Orphaned shims accumulated by the hundreds on agent exec
/// hosts until the memcg OOM killer took out unrelated services (netbird
/// included); exiting unconditionally here is one half of that fix, the
/// bounded writer drain in `mcp::serve` is the other.
fn deregister_and_exit(client: &MykoClient, session: &Arc<Mutex<Session>>, is_codex: bool) -> ! {
    // Under Codex the shim owns no Session (the SessionStart hook registers
    // the authoritative one) — nothing to deregister.
    if !is_codex && let Ok(guard) = session.lock() {
        let snapshot = guard.clone();
        // Its answer (or the fallback) first, then one beat for the client's
        // write thread to flush the last frame.
        let _ = emit_session_leave(client, &snapshot).recv_timeout(LEAVE_ANSWER);
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::process::exit(0);
    }
    std::process::exit(0);
}

/// SET our Session entity. Used both on initial connect and on every
/// subsequent reconnect (the daemon's in-memory store loses everything
/// when it restarts, so we have to re-publish or peers can't see us).
/// The server auto-populates `client_id` from the WS connection.
/// One tick of the roster self-check. Given the running miss count and what the
/// roster snapshot says, return `(next_miss_count, should_re_SET)`.
///
/// An empty roster means "not synced yet / disconnected", never "we're gone" —
/// concluding otherwise would re-SET on every startup before the first sync.
/// Firing resets the counter so a persistently-failing SET retries once per full
/// window instead of once per tick.
fn roster_miss_step(misses: u32, roster_empty: bool, present: bool) -> (u32, bool) {
    if roster_empty || present {
        return (0, false);
    }
    let n = misses + 1;
    if n >= ROSTER_MISS_TICKS {
        (0, true)
    } else {
        (n, false)
    }
}

/// Whether the roster has our row and it's bound to a live connection. A row with
/// no `client_id` doesn't count: the daemon finds a caller by that binding, so
/// every write would fail "no session on the roster" while the row looks fine. A
/// hook that read the roster just before our SET landed can leave such a row.
///
/// Nor does a row bound to a connection that's gone (MAR-125): after a daemon
/// restart every row replays with its old `client_id`, so a registration lost on
/// reconnect looked intact until the reap (20 min for a remote host). myko never
/// tells a client its own connection's id, so the test is that the binding is
/// among the daemon's live connections (`live_clients`, which it doesn't
/// persist). An empty list is one not read yet, and then a binding is enough.
pub(crate) fn registered_on_roster(
    sessions: &[Arc<Session>],
    live_clients: &[Arc<myko::entities::client::Client>],
    me: &SessionId,
) -> bool {
    sessions.iter().any(|s| {
        &s.id == me
            && s.client_id.as_ref().is_some_and(|bound| {
                live_clients.is_empty() || live_clients.iter().any(|c| c.id == *bound)
            })
    })
}

pub(crate) fn emit_session_set(
    client: &MykoClient,
    session: &Session,
    current: &Arc<Mutex<Session>>,
) {
    let current = Arc::clone(current);
    let result = client.send_command::<marshal_entities::RegisterSession, ()>(
        &marshal_entities::RegisterSession {
            session: session.clone(),
        },
    );
    let client = client.clone();
    let session = session.clone();
    tokio::spawn(async move {
        match tools::await_command(result, std::time::Duration::from_secs(10)).await {
            Ok(()) => {}
            Err(error) if error == "Command handler not found: RegisterSession" => {
                let current = current.lock().unwrap();
                if current.id != session.id {
                    return;
                }
                let event =
                    MEvent::from_item(&session, MEventType::SET, &Uuid::new_v4().to_string());
                if let Err(error) = client.send_event(event) {
                    log::warn!("[marshal-shim] legacy registration failed: {error}");
                }
            }
            Err(error) => log::warn!("[marshal-shim] registration failed: {error}"),
        }
    });
}

/// How long a leave waits for the daemon's answer before giving up on the
/// fallback (MAR-143).
const LEAVE_ANSWER: std::time::Duration = std::time::Duration::from_secs(1);

/// What a daemon from before MAR-143 answers a `LeaveSession` with.
const NO_LEAVE: &str = "Command handler not found: LeaveSession";

/// Take a session off the roster (MAR-143): on a clean exit, on the
/// canonical-id-drift reconcile (the stale row under the old id after a
/// compact or clear, so peers don't see a ghost), and after `marshal send`.
/// `LeaveSession` deletes the row under the daemon's Session write lock and
/// ends its waits and offers; a daemon that doesn't know it gets
/// `DeleteSession`, as before. Commands run in order on a connection, so
/// either follows the RegisterSession before it (a raw DEL could overtake
/// it and the row come back). The daemon's cleanup sweep is a backstop if
/// both are lost. The receiver says when it's done, fallback included, for
/// a caller about to exit.
pub(crate) fn emit_session_leave(
    client: &MykoClient,
    session: &Session,
) -> std::sync::mpsc::Receiver<()> {
    let (done, finished) = std::sync::mpsc::channel();
    let cell = client.send_command::<marshal_entities::LeaveSession, ()>(
        &marshal_entities::LeaveSession {
            id: session.id.clone(),
        },
    );
    let (answer, answered) = std::sync::mpsc::channel::<Result<(), String>>();
    let answer = Mutex::new(Some(answer));
    let guard = cell.subscribe(move |signal| {
        if let hyphae::Signal::Value(value) = signal
            && let Some(result) = (**value).clone()
            && let Some(answer) = answer.lock().ok().and_then(|mut slot| slot.take())
        {
            let _ = answer.send(result);
        }
    });
    cell.own(guard);
    let (client, id) = (client.clone(), session.id.clone());
    std::thread::spawn(move || {
        let _cell = cell;
        if let Ok(Err(error)) = answered.recv_timeout(LEAVE_ANSWER)
            && error == NO_LEAVE
        {
            let _ = client.send_command::<
                marshal_entities::DeleteSession,
                marshal_entities::DeleteSessionResult,
            >(&marshal_entities::DeleteSession { id });
        }
        let _ = done.send(());
    });
    finished
}

/// Try each well-known per-user config path in order; return the first
/// non-empty trimmed line from the first readable file. Trailing newlines
/// and surrounding whitespace are stripped so an operator can `echo URL >
/// daemon-address` without worrying about formatting.
/// The daemon this shim connects to, in the order described in `main`:
/// address file, then `MARSHAL_DAEMON_ADDRESS`, then `MYKO_ADDRESS`, then
/// localhost. The Claude/Codex hook bridge derives its hook URL from the same
/// answer.
pub(crate) fn daemon_address() -> String {
    first_daemon_address(
        read_address_from_config_file(),
        address_env(ADDRESS_ENV),
        address_env(ADDRESS_ENV_LEGACY),
    )
}

/// An address variable, unless it's unset or blank: a blank one would win
/// over the fallback and then reach `localhost` anyway.
pub(crate) fn address_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn first_daemon_address(
    file: Option<String>,
    env: Option<String>,
    legacy_env: Option<String>,
) -> String {
    file.or(env)
        .or(legacy_env)
        .unwrap_or_else(fallback_daemon_address)
}

/// Set by the shim's own tests on every shim they start (MAR-56). Under it the
/// shim never falls back to `localhost:6155`/`:6156`, which on a developer's
/// machine is often a live daemon, and only reads or writes config files in
/// the system temp dir.
const TEST_ENV: &str = "MARSHAL_TEST";

/// Whether this is a test: the shim's unit tests, or a shim started with
/// `MARSHAL_TEST` set.
pub(crate) fn test_mode() -> bool {
    cfg!(test) || std::env::var_os(TEST_ENV).is_some_and(|v| !v.is_empty())
}

/// The daemon a shim with nothing configured talks to. Under test, refuses.
pub(crate) fn fallback_daemon_address() -> String {
    if test_mode() {
        refuse_default_address();
    }
    DEFAULT_DAEMON_ADDRESS.to_string()
}

/// Stop a test before it reaches the default daemon. A unit test panics, so
/// only that test fails; a shim process says why and exits 2.
pub(crate) fn refuse_default_address() -> ! {
    let msg = format!(
        "marshal-shim: {TEST_ENV} is set but no daemon address was given; refusing \
         {DEFAULT_DAEMON_ADDRESS} and its hook port, which may be a live daemon. Set \
         MARSHAL_DAEMON_ADDRESS (or MARSHAL_BASE_URL for hooks) to the test's own daemon."
    );
    if cfg!(test) {
        panic!("{msg}");
    }
    eprintln!("{msg}");
    std::process::exit(2)
}

/// Under test, keep only config paths inside the system temp dir, so a test
/// that forgot to set `HOME` neither reads the operator's `daemon-address` nor
/// writes `nickname-*` files into the real config dir.
pub(crate) fn keep_test_paths(paths: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    if !test_mode() {
        return paths;
    }
    let tmp = std::env::temp_dir();
    let tmp = tmp.canonicalize().unwrap_or(tmp);
    paths.into_iter().filter(|p| under(p, &tmp)).collect()
}

/// Whether `path` is inside `dir`, comparing the nearest existing ancestor's
/// real path so that a symlinked temp dir (macOS `/var` → `/private/var`)
/// still matches.
fn under(path: &std::path::Path, dir: &std::path::Path) -> bool {
    let mut probe = path;
    loop {
        if let Ok(real) = probe.canonicalize() {
            let rest = path.strip_prefix(probe).unwrap_or(std::path::Path::new(""));
            return real.join(rest).starts_with(dir);
        }
        match probe.parent() {
            Some(parent) => probe = parent,
            None => return path.starts_with(dir),
        }
    }
}

pub(crate) fn read_address_from_config_file() -> Option<String> {
    for path in config_file_candidates(ADDRESS_FILE) {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            let line = contents.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                log::info!(
                    "[marshal-shim] daemon address from config file {}: {}",
                    path.display(),
                    line
                );
                return Some(line.to_string());
            }
        }
    }
    None
}

/// The per-session config filename the shim mirrors its daemon-ASSIGNED
/// nickname into.
fn nickname_file_name(session_id: &str) -> String {
    format!("nickname-{session_id}")
}

/// Read the daemon-assigned nickname the shim mirrored for `session_id` (first
/// existing config-dir candidate). `None` → the caller (statusline) falls back
/// to the deterministic `marshal_entities::nickname`. This is why the
/// statusline shows the SAME handle peers address even when the daemon salted
/// this session's nickname on a collision.
pub(crate) fn read_assigned_nickname(session_id: &str) -> Option<String> {
    for path in config_file_candidates(&nickname_file_name(session_id)) {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            let line = contents.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                return Some(line.to_string());
            }
        }
    }
    None
}

/// Mirror `nickname` for `session_id` to the first writable config-dir
/// candidate. Best-effort: a failure just leaves the statusline on its
/// deterministic fallback.
fn write_assigned_nickname(session_id: &str, nickname: &str) {
    let Some(path) = config_file_candidates(&nickname_file_name(session_id))
        .into_iter()
        .next()
    else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, nickname);
}

fn health_file_name(session_id: &str) -> String {
    format!("health-{session_id}")
}

/// Write this session's marshal health word for the statusline to read. The file's
/// MTIME is the freshness signal — the publisher rewrites it every tick, so a stale
/// mtime means the shim (and thus this session's MCP tools) died or hung. Best-effort.
/// The heartbeat's text: the status word, then `link=up` or `link=down` for this
/// shim's connection to the daemon (MAR-130). A statusline that finds no
/// `link=` token (a shim from before MAR-130) probes the daemon itself. Then
/// `watchdog=N`: how many times this shim has reconnected a connection it
/// heard nothing on since it started (MAR-167), which `doctor` reports.
pub(crate) fn health_line(status: &str, linked: bool, watchdog_reconnects: u64) -> String {
    format!(
        "{status} link={} watchdog={watchdog_reconnects}",
        if linked { "up" } else { "down" }
    )
}

pub(crate) fn write_health(session_id: &str, status: &str) {
    let Some(path) = config_file_candidates(&health_file_name(session_id))
        .into_iter()
        .next()
    else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, status);
}

/// Read this session's health as `(status, age)` for the statusline. `age` is time
/// since the shim last wrote it (file mtime) — a large age means the shim isn't
/// running. `None` when no file exists.
pub(crate) fn read_health(session_id: &str) -> Option<(String, std::time::Duration)> {
    for path in config_file_candidates(&health_file_name(session_id)) {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let status = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .trim()
            .to_string();
        let age = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .unwrap_or_default();
        return Some((status, age));
    }
    None
}

fn channels_file_name(session_id: &str) -> String {
    format!("channels-{session_id}")
}

/// Write this session's live-channel state for the statusline: `on` / `off` /
/// `unknown` (flag detected on / off / parent cmdline unreadable). Best-effort.
/// DISTINCT from the health file — this is a static launch property (flag off =
/// forked/resumed past the wrapper → no live delivery), not a liveness signal,
/// so the statusline can warn on it independently of health/registration.
pub(crate) fn write_channels(session_id: &str, enabled: Option<bool>) {
    let word = match enabled {
        Some(true) => "on",
        Some(false) => "off",
        None => "unknown",
    };
    let Some(path) = config_file_candidates(&channels_file_name(session_id))
        .into_iter()
        .next()
    else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, word);
}

/// Read this session's live-channel state: `Some(false)` = flag OFF (statusline
/// warns `no live channel`), `Some(true)` = on, `None` = unknown / no file yet
/// (older shim) → never warn, so we don't false-alarm on an unknown state.
pub(crate) fn read_channels(session_id: &str) -> Option<bool> {
    for path in config_file_candidates(&channels_file_name(session_id)) {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            return match contents.trim() {
                "on" => Some(true),
                "off" => Some(false),
                _ => None,
            };
        }
    }
    None
}

#[cfg(unix)]
pub(crate) fn config_file_candidates(filename: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        out.push(std::path::PathBuf::from(xdg).join("marshal").join(filename));
    }
    if let Some(home) = std::env::var_os("HOME") {
        out.push(
            std::path::PathBuf::from(home)
                .join(".config")
                .join("marshal")
                .join(filename),
        );
    }
    keep_test_paths(out)
}

#[cfg(windows)]
pub(crate) fn config_file_candidates(filename: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        out.push(
            std::path::PathBuf::from(appdata)
                .join("marshal")
                .join(filename),
        );
    }
    if let Some(pd) = std::env::var_os("PROGRAMDATA") {
        out.push(std::path::PathBuf::from(pd).join("marshal").join(filename));
    }
    keep_test_paths(out)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn config_file_candidates(_filename: &str) -> Vec<std::path::PathBuf> {
    Vec::new()
}

fn init_logging() {
    let mut b = env_logger::Builder::from_default_env();
    if std::env::var("RUST_LOG").is_err() {
        b.filter_level(log::LevelFilter::Info);
    }
    b.target(env_logger::Target::Stderr).init();
}

/// Directory containing the repo's `HEAD` file for `cwd`: `<cwd>/.git` for a
/// normal checkout, or the resolved `gitdir:` target when `.git` is a file
/// (git worktree / submodule). `None` when `cwd` isn't a git repo. The HEAD
/// watcher watches this directory (non-recursive) and filters for `HEAD`.
fn resolve_git_head_dir(cwd: &str) -> Option<std::path::PathBuf> {
    let dot_git = std::path::Path::new(cwd).join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    // `.git` is a file: `gitdir: <path>` (absolute, or relative to cwd).
    let contents = std::fs::read_to_string(&dot_git).ok()?;
    let target = contents.trim().strip_prefix("gitdir:")?.trim();
    let gitdir = std::path::Path::new(target);
    Some(if gitdir.is_absolute() {
        gitdir.to_path_buf()
    } else {
        std::path::Path::new(cwd).join(gitdir)
    })
}

/// The root of the git working tree containing `cwd` (a worktree's own root
/// for a linked worktree), or `None` outside one. MAR-153: resolved from
/// wherever the agent is, which may be a subdirectory, so the HEAD file is
/// found from the root rather than from `cwd` itself.
fn repo_toplevel(cwd: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let top = String::from_utf8(out.stdout).ok()?;
    let top = top.trim();
    (!top.is_empty()).then(|| top.to_string())
}

/// The project `cwd` is in: its repository's name, the same from every linked
/// worktree of it (MAR-156). A worktree folder named for a story (`mar-153`,
/// `rally-chipper-x`) used to read as a project of its own, with a room of its
/// own, apart from the repository's. Found from `git rev-parse --git-common-dir`,
/// which every worktree of a repository shares. `None` outside a repository.
///
/// MAR-159: a separate clone (not a linked worktree) in a folder named for a
/// team (`ygg-soaring-oasis`) has its own common dir, named for that folder.
/// So a remote's repository name, when there is one, names the project
/// instead ([`remote_repo_name`]), read from local config only, never the
/// network. A fork reads as its own repository's name, which is the
/// upstream's unless the fork was renamed: `someone/marshal` reads as
/// `marshal`. With no remote to go by, the folder's name stays.
fn repo_project(cwd: &str) -> Option<String> {
    let common = git_out(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let folder = project_of_common_dir(&common)?;
    Some(remote_repo_name(cwd).unwrap_or(folder))
}

/// `git <args>` run in `cwd`, its output trimmed; `None` when it fails or
/// prints nothing.
fn git_out(cwd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The repository name a remote of `cwd`'s repository gives (MAR-159), by
/// [`chosen_remote`]'s rule, from local config.
fn remote_repo_name(cwd: &str) -> Option<String> {
    let upstream = git_out(cwd, &["symbolic-ref", "-q", "--short", "HEAD"]).and_then(|branch| {
        git_out(
            cwd,
            &["config", "--get", &format!("branch.{branch}.remote")],
        )
    });
    let urls = git_out(cwd, &["config", "--get-regexp", r"^remote\..*\.url$"]).unwrap_or_default();
    let remotes: Vec<(String, String)> = urls
        .lines()
        .filter_map(|line| {
            let (key, url) = line.split_once(' ')?;
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some((name.to_string(), url.trim().to_string()))
        })
        .collect();
    let url = chosen_remote(upstream.as_deref(), &remotes)?;
    repo_name_of_url(url)
}

/// Which remote's URL names the repository (MAR-159), as `rally head` picks a
/// remote: the branch's upstream remote; else the one remote; else `origin`.
/// `None` with no remote, or several and none of them `origin`.
fn chosen_remote<'a>(upstream: Option<&str>, remotes: &'a [(String, String)]) -> Option<&'a str> {
    let url_of = |name: &str| {
        remotes
            .iter()
            .find(|(remote, _)| remote == name)
            .map(|(_, url)| url.as_str())
    };
    if let Some(url) = upstream.filter(|r| *r != ".").and_then(url_of) {
        return Some(url);
    }
    match remotes {
        [(_, url)] => Some(url.as_str()),
        _ => url_of("origin"),
    }
}

/// A repository's name from a remote URL (MAR-159): its last path part
/// without `.git`, for `https://host/owner/name.git`,
/// `git@host:owner/name.git`, `ssh://git@host/owner/name` and a local path
/// alike. `None` when there's no name to take.
fn repo_name_of_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let last = url.rsplit(['/', ':', '\\']).next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

/// A repository's name from its common git directory:
/// - `<repo>/.git`, a checkout or any of its linked worktrees: `<repo>`'s name;
/// - `<super>/.git/modules/<name>`, a submodule: `<name>`;
/// - `<name>.git` or `<name>`, a bare repository: `<name>`.
fn project_of_common_dir(common: &str) -> Option<String> {
    let path = std::path::Path::new(common);
    let name = |p: &std::path::Path| {
        p.file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let last = name(path)?;
    if last == ".git" {
        return path.parent().and_then(name);
    }
    if path
        .parent()
        .and_then(name)
        .is_some_and(|parent| parent == "modules")
        && path
            .parent()
            .and_then(|p| p.parent())
            .and_then(name)
            .is_some_and(|grand| grand == ".git")
    {
        return Some(last);
    }
    let bare = last.strip_suffix(".git").unwrap_or(&last);
    (!bare.is_empty()).then(|| bare.to_string())
}

/// The branch a HEAD file names, read without spawning `git` (MAR-153: the
/// publisher reads it each tick). `None` for a detached HEAD or an unreadable
/// file, as `git rev-parse --abbrev-ref HEAD` gives "HEAD" then.
fn head_branch(head_dir: &std::path::Path) -> Option<String> {
    let head = std::fs::read_to_string(head_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .filter(|b| !b.is_empty())
        .map(str::to_string)
}

/// What the publisher pushes when the agent's place changes (MAR-153): each
/// field only when it differs from what the row has.
#[derive(Debug, Default, PartialEq)]
struct PlaceChanges {
    project: Option<Option<String>>,
    git_branch: Option<Option<String>>,
}

/// `current` is the row's (project, branch); `moved_project` is the project
/// found when the cwd just moved (`None` when it didn't); `branch_now` is the
/// branch read from the followed HEAD file, `None` outside a repository.
fn place_changes(
    current: &(Option<String>, Option<String>),
    moved_project: Option<Option<String>>,
    branch_now: Option<Option<String>>,
) -> PlaceChanges {
    let project = moved_project.filter(|p| *p != current.0);
    let branch_now = branch_now.unwrap_or(None);
    let git_branch = (branch_now != current.1).then_some(branch_now);
    PlaceChanges {
        project,
        git_branch,
    }
}

fn detect_git_branch(cwd: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    if s.is_empty() || s == "HEAD" {
        None
    } else {
        Some(s.to_string())
    }
}

/// Resolve the project name for this session: its repository's name, the
/// same from any linked worktree of it ([`repo_project`], MAR-156). `None`
/// when `cwd` isn't inside a git repo. Anchors the daemon's
/// `project:<name>` auto-room.
fn detect_project_basename(cwd: &str) -> Option<String> {
    repo_project(cwd)
}

/// Log a setter the daemon refused or never answered, without holding up the
/// publish loop or retrying (MAR-58: `activity` and `activity_at` are pushed as
/// a pair, and either failing is logged).
fn log_if_refused(
    field: &'static str,
    cell: hyphae::Cell<Option<Result<(), String>>, hyphae::CellImmutable>,
) {
    tokio::spawn(async move {
        if let Err(e) = tools::await_command(cell, tokio::time::Duration::from_secs(10)).await {
            log::warn!("[marshal-shim] pushing {field} failed: {e}");
        }
    });
}

/// Push a session's `activity_at` (MAR-58), logging a refusal.
fn push_activity_at(client: &MykoClient, id: &SessionId, activity_at: Option<i64>) {
    log_if_refused(
        "activity_at",
        client.send_command::<marshal_entities::SetSessionActivityAt, ()>(
            &marshal_entities::SetSessionActivityAt {
                id: id.clone(),
                activity_at,
            },
        ),
    );
}

/// Default the roster's free-form `current_task` from evidence the shim already
/// holds at registration, so a busy session is never the unlabeled entry a peer
/// routes a misdirected request to. Two sources, strongest first: the enclosing
/// `pulse work` workspace (`.workspaces/<name>/…`, named for its task) and then
/// a non-trunk git branch. Trunk names carry no routing signal and stay `None`.
/// An explicit `set_status` always overwrites this. The workspace source is
/// fixed for the session's life; the branch source follows checkouts through
/// [`followed_current_task`] (MUS-26).
fn default_current_task(cwd: &str, git_branch: Option<&str>) -> Option<String> {
    let mut components = std::path::Path::new(cwd).components();
    while let Some(component) = components.next() {
        if component.as_os_str() == ".workspaces"
            && let Some(name) = components.next()
        {
            return name.as_os_str().to_str().map(str::to_string);
        }
    }
    git_branch
        .filter(|branch| !matches!(*branch, "main" | "master" | "dev" | "develop" | "trunk"))
        .map(str::to_string)
}

/// The `current_task` a checkout should leave behind (MUS-26), or `None` to
/// leave it alone. The task follows the branch only while it still holds the
/// default derived from the branch being left, so text a session set with
/// `set_status` is never overwritten. The one blind spot: text that happens to
/// equal that default is indistinguishable from it.
fn followed_current_task(
    cwd: &str,
    previous_branch: Option<&str>,
    new_branch: Option<&str>,
    current_task: Option<&str>,
) -> Option<Option<String>> {
    let was_default = default_current_task(cwd, previous_branch);
    if current_task != was_default.as_deref() {
        return None;
    }
    let next = default_current_task(cwd, new_branch);
    (next != was_default).then_some(next)
}

/// Resolve which HUMAN drives this session, as an email — the canonical id
/// that links the same person across harnesses and machines. Layered,
/// strongest → weakest:
///   1. `MARSHAL_OPERATOR` — explicit override (service users / odd launches).
///   2. **Claude account email** — `~/.claude.json` `oauthAccount.emailAddress`,
///      i.e. who is *driving* this Claude Code session. Stable regardless of the
///      OS user, so it disambiguates the humans behind shared-infra `root`.
///   3. **Git `user.email`** in the workspace — who *owns* the repo (fallback
///      when there's no Claude account signal).
///   4. `$USER` / `$USERNAME` — weak; often a shared/service login (`root`).
///   5. `"anonymous"` — never fail to set an operator.
///
/// opencode sessions resolve their own account in the plugin's identity.ts;
/// this is the Claude Code path.
fn detect_operator(cwd: &str) -> String {
    if let Ok(op) = std::env::var("MARSHAL_OPERATOR") {
        let op = op.trim();
        if !op.is_empty() {
            return op.to_string();
        }
    }
    if let Some(email) = claude_account_email() {
        return email;
    }
    if let Some(email) = git_user_email(cwd) {
        return email;
    }
    std::env::var("USER")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .or_else(|| {
            std::env::var("USERNAME")
                .ok()
                .filter(|u| !u.trim().is_empty())
        })
        .unwrap_or_else(|| "anonymous".to_string())
}

/// Claude account email for the human running this Claude Code session, from
/// `~/.claude.json` `oauthAccount.emailAddress`. `None` off Claude Code
/// (opencode/other) or if the file is missing/unreadable.
fn claude_account_email() -> Option<String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    let raw = std::fs::read_to_string(std::path::Path::new(&home).join(".claude.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    json.get("oauthAccount")?
        .get("emailAddress")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The workspace's git identity — `git config user.email` (effective
/// repo-or-global) run in `cwd`, i.e. who owns/configured this repo. `None`
/// when git is absent or the value is unset.
fn git_user_email(cwd: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["config", "user.email"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let email = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!email.is_empty()).then_some(email)
}

/// Build a `HostInfo` from `gethostname` + `std::env::consts`. Hostname
/// falls back to `"unknown"` when the OS lookup fails (rare — usually
/// only inside heavily restricted sandboxes).
fn detect_host() -> HostInfo {
    let name = gethostname::gethostname()
        .into_string()
        .unwrap_or_else(|_| "unknown".to_string());
    HostInfo {
        name,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_address_file_outranks_the_env_vars() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            first_daemon_address(
                some("ws://file:6155"),
                some("ws://env:6155"),
                some("ws://old:6155")
            ),
            "ws://file:6155"
        );
        assert_eq!(
            first_daemon_address(None, some("ws://env:6155"), some("ws://old:6155")),
            "ws://env:6155"
        );
        assert_eq!(
            first_daemon_address(None, None, some("ws://old:6155")),
            "ws://old:6155"
        );
        // Nothing configured would mean localhost, which a test must never
        // reach (MAR-56): under test it refuses instead.
        let refused = std::panic::catch_unwind(|| first_daemon_address(None, None, None));
        let msg = refused.expect_err("a test must not fall back to localhost");
        let msg = msg
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or_default();
        assert!(msg.contains(DEFAULT_DAEMON_ADDRESS), "{msg}");
    }

    #[test]
    fn under_test_only_temp_dir_config_paths_count() {
        let tmp = tempfile::tempdir().unwrap();
        let inside = tmp.path().join("config/marshal/daemon-address");
        let outside =
            std::path::PathBuf::from("/definitely-not-tmp/.config/marshal/daemon-address");
        assert_eq!(
            super::keep_test_paths(vec![outside, inside.clone()]),
            vec![inside]
        );
    }

    #[test]
    fn a_blank_address_variable_counts_as_unset() {
        // SAFETY: the variable name is unique to this test.
        unsafe { std::env::set_var("MARSHAL_TEST_BLANK_ADDRESS", "  ") };
        assert_eq!(super::address_env("MARSHAL_TEST_BLANK_ADDRESS"), None);
        unsafe { std::env::set_var("MARSHAL_TEST_BLANK_ADDRESS", " ws://x:1 ") };
        assert_eq!(
            super::address_env("MARSHAL_TEST_BLANK_ADDRESS").as_deref(),
            Some("ws://x:1")
        );
    }
    use super::{
        DEFAULT_DAEMON_ADDRESS, PlaceChanges, ROSTER_MISS_TICKS, chosen_remote,
        default_current_task, detect_git_branch, first_daemon_address, followed_current_task,
        head_branch, place_changes, project_of_common_dir, registered_on_roster, repo_name_of_url,
        repo_project, repo_toplevel, resolve_git_head_dir, roster_miss_step,
    };
    use marshal_entities::{Session, SessionId};
    use std::process::Command;
    use std::sync::Arc;

    #[test]
    fn default_current_task_prefers_the_pulse_workspace_name() {
        assert_eq!(
            default_current_task("/root/pulse/.workspaces/lv-1141/marshal", Some("lv-1141")),
            Some("lv-1141".into())
        );
        // The workspace wins even when the branch is trunk: it is the task the
        // checkout was created for and it cannot go stale on checkout.
        assert_eq!(
            default_current_task(
                "/root/pulse/.workspaces/uestaging-disk/pulse-deploy",
                Some("main")
            ),
            Some("uestaging-disk".into())
        );
    }

    #[test]
    fn default_current_task_falls_back_to_a_non_trunk_branch() {
        assert_eq!(
            default_current_task("/root/pulse/pulse-unreal", Some("feat/rotunda-deformer")),
            Some("feat/rotunda-deformer".into())
        );
        // A trailing `.workspaces` with no name after it carries nothing.
        assert_eq!(
            default_current_task("/root/pulse/.workspaces", Some("lv-a57b")),
            Some("lv-a57b".into())
        );
    }

    #[test]
    fn current_task_follows_a_checkout_while_it_is_the_default() {
        // The roadmap's case: the roster said feature/comments on feature/search.
        assert_eq!(
            followed_current_task(
                "/repo",
                Some("feature/comments"),
                Some("feature/search"),
                Some("feature/comments"),
            ),
            Some(Some("feature/search".into()))
        );
        // Onto trunk the default is no task, so the stale branch name clears.
        assert_eq!(
            followed_current_task("/repo", Some("feature/x"), Some("main"), Some("feature/x")),
            Some(None)
        );
        // Off trunk with no task set, the new branch becomes the task.
        assert_eq!(
            followed_current_task("/repo", Some("main"), Some("fix/y"), None),
            Some(Some("fix/y".into()))
        );
    }

    #[test]
    fn current_task_keeps_text_the_session_set() {
        assert_eq!(
            followed_current_task(
                "/repo",
                Some("feature/x"),
                Some("feature/y"),
                Some("reviewing #140"),
            ),
            None
        );
        // Cleared with set_status on a branch: stays cleared.
        assert_eq!(
            followed_current_task("/repo", Some("feature/x"), Some("feature/y"), None),
            None
        );
        // A pulse workspace name is fixed for the session's life.
        let cwd = "/root/pulse/.workspaces/lv-1141/muster";
        assert_eq!(
            followed_current_task(cwd, Some("a"), Some("b"), Some("lv-1141")),
            None
        );
    }

    #[test]
    fn default_current_task_is_none_on_trunk_or_no_evidence() {
        for trunk in ["main", "master", "dev", "develop", "trunk"] {
            assert_eq!(default_current_task("/repo", Some(trunk)), None, "{trunk}");
        }
        assert_eq!(default_current_task("/repo", None), None);
    }

    #[test]
    fn roster_self_check_ignores_unsynced_and_present_rosters() {
        // Empty roster = not synced yet / disconnected. Must never be read as
        // "we were dropped", or every startup would re-SET before first sync.
        assert_eq!(roster_miss_step(0, true, false), (0, false));
        assert_eq!(roster_miss_step(5, true, false), (0, false));
        // Present = registration is intact; counter clears.
        assert_eq!(roster_miss_step(0, false, true), (0, false));
        assert_eq!(roster_miss_step(1, false, true), (0, false));
    }

    #[test]
    fn roster_self_check_reregisters_only_after_the_full_window() {
        // Absent but inside the window: count up, don't act (a just-sent SET may
        // simply not have propagated yet).
        let mut misses = 0;
        for _ in 1..ROSTER_MISS_TICKS {
            let (next, resend) = roster_miss_step(misses, false, false);
            assert!(!resend, "must not re-SET before {ROSTER_MISS_TICKS} misses");
            misses = next;
        }
        // The tick that completes the window fires and resets, so a persistently
        // failing SET retries once per window rather than every tick.
        assert_eq!(roster_miss_step(misses, false, false), (0, true));
    }

    #[test]
    fn a_row_without_a_client_binding_is_not_registered() {
        let me = SessionId(Arc::from("me"));
        let row = |id: &str, client: Option<&str>| {
            Arc::new(Session {
                id: SessionId(Arc::from(id)),
                client_id: client.map(|c| myko::entities::client::ClientId(Arc::from(c))),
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
            })
        };
        assert!(registered_on_roster(&[row("me", Some("c"))], &[], &me));
        // The row a hook leaves behind: on the roster, but writes can't find it.
        assert!(!registered_on_roster(&[row("me", None)], &[], &me));
        // Someone else's bound row doesn't stand in for ours.
        assert!(!registered_on_roster(&[row("other", Some("c"))], &[], &me));
        // MAR-125: once the live connections are read, the binding must be one of them.
        let live = |id: &str| {
            Arc::new(myko::entities::client::Client {
                id: myko::entities::client::ClientId(Arc::from(id)),
                server_id: myko::entities::server::ServerId(Arc::from("server")),
                address: None,
                windback: None,
            })
        };
        assert!(registered_on_roster(
            &[row("me", Some("c"))],
            &[live("c"), live("d")],
            &me
        ));
        // Bound to a connection that's gone, as a row replayed after a restart is.
        assert!(!registered_on_roster(
            &[row("me", Some("gone"))],
            &[live("c")],
            &me
        ));
    }

    #[test]
    fn roster_self_check_recovers_between_misses() {
        // A single miss followed by a sync must not carry over toward a re-SET.
        let (misses, resend) = roster_miss_step(0, false, false);
        assert!(!resend);
        let (misses, _) = roster_miss_step(misses, false, true);
        assert_eq!(misses, 0);
    }

    /// MAR-153: the publisher pushes the project only when the cwd moved to
    /// another one, and the branch whenever the followed HEAD names another.
    #[test]
    fn place_changes_pushes_only_what_differs() {
        let at = (Some("rally".to_string()), Some("main".to_string()));
        // Nothing moved, same branch: nothing.
        assert_eq!(
            place_changes(&at, None, Some(Some("main".into()))),
            PlaceChanges::default()
        );
        // Moved to another repository on another branch: both.
        assert_eq!(
            place_changes(
                &at,
                Some(Some("marshal".into())),
                Some(Some("mar-153/x".into()))
            ),
            PlaceChanges {
                project: Some(Some("marshal".into())),
                git_branch: Some(Some("mar-153/x".into())),
            }
        );
        // Moved within the same repository: the project stays.
        assert_eq!(
            place_changes(&at, Some(Some("rally".into())), Some(Some("main".into()))),
            PlaceChanges::default()
        );
        // Out of any repository: no project, no branch.
        assert_eq!(
            place_changes(&at, Some(None), None),
            PlaceChanges {
                project: Some(None),
                git_branch: Some(None),
            }
        );
        // A checkout where it is: the branch alone.
        assert_eq!(
            place_changes(&at, None, Some(Some("ral-9".into()))),
            PlaceChanges {
                project: None,
                git_branch: Some(Some("ral-9".into())),
            }
        );
    }

    /// MAR-153: from a subdirectory of a linked worktree, the toplevel is the
    /// worktree's, its project is the worktree's basename, and its HEAD file
    /// gives its branch without spawning git; a detached HEAD gives none.
    #[test]
    fn a_worktree_subdirectory_resolves_to_its_own_project_and_branch() {
        let tmp = std::env::temp_dir().join(format!("marshal-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let main = tmp.join("rally");
        std::fs::create_dir_all(&main).unwrap();
        git(&["init", "-q", "-b", "main"], &main);
        git(
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
            &main,
        );
        let wt = tmp.join("rally-chipper-x");
        git(
            &["worktree", "add", "-q", "-b", "ral-9", wt.to_str().unwrap()],
            &main,
        );
        let sub = wt.join("docs");
        std::fs::create_dir_all(&sub).unwrap();

        let top = repo_toplevel(sub.to_str().unwrap()).expect("inside the worktree");
        assert_eq!(
            std::fs::canonicalize(&top).unwrap(),
            std::fs::canonicalize(&wt).unwrap()
        );
        // MAR-156: the worktree reads as its repository, not as its folder.
        assert_eq!(
            repo_project(sub.to_str().unwrap()).as_deref(),
            Some("rally")
        );
        assert_eq!(
            repo_project(main.to_str().unwrap()).as_deref(),
            Some("rally")
        );
        let head = resolve_git_head_dir(&top).expect("the worktree's git dir");
        assert_eq!(head_branch(&head).as_deref(), Some("ral-9"));
        assert_eq!(
            head_branch(&resolve_git_head_dir(main.to_str().unwrap()).unwrap()).as_deref(),
            Some("main")
        );

        git(&["checkout", "-q", "--detach"], &wt);
        assert_eq!(head_branch(&head), None);
        assert_eq!(repo_toplevel(tmp.to_str().unwrap()), None);
        assert_eq!(repo_project(tmp.to_str().unwrap()), None);
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// MAR-156: a repository's name from its common git directory, for a
    /// checkout, a linked worktree, a submodule and a bare repository.
    #[test]
    fn a_project_is_named_from_the_common_git_dir() {
        assert_eq!(
            project_of_common_dir("/home/j/src/rally/.git").as_deref(),
            Some("rally")
        );
        assert_eq!(
            project_of_common_dir("/home/j/src/marshal/.git/modules/myko").as_deref(),
            Some("myko")
        );
        assert_eq!(
            project_of_common_dir("/srv/git/marshal.git").as_deref(),
            Some("marshal")
        );
        assert_eq!(
            project_of_common_dir("/srv/git/marshal").as_deref(),
            Some("marshal")
        );
        // A folder that only happens to be called modules isn't a submodule.
        assert_eq!(
            project_of_common_dir("/srv/modules/tools.git").as_deref(),
            Some("tools")
        );
        assert_eq!(project_of_common_dir("/"), None);
    }

    /// MAR-159: a remote's repository name, from the URL forms git takes.
    #[test]
    fn a_remotes_url_gives_its_repository_name() {
        for url in [
            "https://github.com/Castor-o7/marshal.git",
            "https://github.com/Castor-o7/marshal",
            "https://github.com/Castor-o7/marshal/",
            "git@github.com:Castor-o7/marshal.git",
            "ssh://git@github.com/Castor-o7/marshal",
            "/home/j/src/marshal",
            "/srv/git/marshal.git",
        ] {
            assert_eq!(repo_name_of_url(url).as_deref(), Some("marshal"), "{url}");
        }
        assert_eq!(repo_name_of_url(""), None);
        assert_eq!(repo_name_of_url("/"), None);
    }

    /// MAR-159: the upstream remote, else the one remote, else `origin`; with
    /// several and none of them `origin`, none.
    #[test]
    fn the_remote_is_chosen_as_rally_head_chooses() {
        let remotes = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(n, u)| (n.to_string(), u.to_string()))
                .collect()
        };
        let two = remotes(&[("castor", "c/marshal"), ("upstream", "u/marshal-up")]);
        assert_eq!(chosen_remote(Some("upstream"), &two), Some("u/marshal-up"));
        assert_eq!(chosen_remote(None, &two), None);
        assert_eq!(
            chosen_remote(Some("."), &two),
            None,
            "a local upstream names no remote"
        );
        let one = remotes(&[("castor", "c/marshal")]);
        assert_eq!(chosen_remote(None, &one), Some("c/marshal"));
        let with_origin = remotes(&[("origin", "o/rally"), ("fork", "f/rally-x")]);
        assert_eq!(chosen_remote(None, &with_origin), Some("o/rally"));
        assert_eq!(chosen_remote(Some("gone"), &with_origin), Some("o/rally"));
        assert_eq!(chosen_remote(None, &[]), None);
    }

    /// MAR-159: a separate clone in a folder named for a team reads as its
    /// remote's repository; a fork as its own repository's name; with no
    /// remote, the folder's name stays.
    #[test]
    fn a_separate_clone_reads_as_its_remotes_repository() {
        let tmp = std::env::temp_dir().join(format!("marshal-clone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let clone = tmp.join("ygg-soaring-oasis");
        std::fs::create_dir_all(&clone).unwrap();
        git(&["init", "-q", "-b", "main"], &clone);
        let at = clone.to_str().unwrap();
        assert_eq!(repo_project(at).as_deref(), Some("ygg-soaring-oasis"));
        git(
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Castor-o7/YggdrasilSystem.git",
            ],
            &clone,
        );
        assert_eq!(repo_project(at).as_deref(), Some("YggdrasilSystem"));
        // A fork beside it, which the branch tracks: still the repository's name.
        git(
            &[
                "remote",
                "add",
                "mine",
                "git@github.com:someone/YggdrasilSystem.git",
            ],
            &clone,
        );
        git(&["config", "branch.main.remote", "mine"], &clone);
        assert_eq!(repo_project(at).as_deref(), Some("YggdrasilSystem"));
        // A renamed fork, tracked, reads as its own name.
        git(
            &[
                "remote",
                "set-url",
                "mine",
                "git@github.com:someone/ygg-fork.git",
            ],
            &clone,
        );
        assert_eq!(repo_project(at).as_deref(), Some("ygg-fork"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn git(args: &[&str], cwd: &std::path::Path) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("run git")
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[test]
    fn git_user_email_reads_the_repo_identity() {
        let tmp = std::env::temp_dir().join(format!("marshal-op-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        git(&["init", "-q"], &tmp);
        git(&["config", "user.email", "artist@studio.test"], &tmp);
        assert_eq!(
            super::git_user_email(tmp.to_str().unwrap()).as_deref(),
            Some("artist@studio.test"),
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Demonstration on the running host: the layered resolver must NOT collapse
    /// to the OS user when a Claude account / git email is present. Tolerant so
    /// CI (no account/git identity) still passes; asserts an email when a signal
    /// exists — and prints the resolved operator so it can be eyeballed.
    #[test]
    fn operator_resolves_to_a_human_not_the_os_user() {
        let op = super::detect_operator(".");
        eprintln!("detect_operator(\".\") -> {op}");
        if super::claude_account_email().is_some() || super::git_user_email(".").is_some() {
            assert!(op.contains('@'), "expected an email address, got {op:?}");
        }
    }

    /// The branch the roster shows must track the ACTUAL repo HEAD — this
    /// exercises the real `git`/`.git` reading the HEAD watcher feeds from
    /// (the watcher's trigger is an OS fs-event; the value it pushes comes
    /// from exactly this path), against a real repo across a real checkout.
    #[test]
    fn detect_git_branch_follows_a_real_checkout() {
        let tmp =
            std::env::temp_dir().join(format!("marshal-shim-gitbranch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let cwd = tmp.to_str().unwrap();

        git(&["init", "-q"], &tmp);
        git(&["config", "user.email", "t@t"], &tmp);
        git(&["config", "user.name", "t"], &tmp);
        git(&["commit", "-q", "--allow-empty", "-m", "init"], &tmp);
        git(&["checkout", "-q", "-b", "feature/x"], &tmp);

        // `.git` is a real directory here → HEAD dir is `<cwd>/.git`.
        assert_eq!(resolve_git_head_dir(cwd), Some(tmp.join(".git")));
        assert_eq!(detect_git_branch(cwd).as_deref(), Some("feature/x"));

        // Switch branches — the read must follow HEAD, not stay frozen.
        git(&["checkout", "-q", "-b", "other"], &tmp);
        assert_eq!(detect_git_branch(cwd).as_deref(), Some("other"));

        // Not a repo → no HEAD dir, no branch.
        let bare = tmp.join("nope");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(resolve_git_head_dir(bare.to_str().unwrap()), None);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use myko::wire::{CommandError, MykoMessage};
    use tokio_tungstenite::tungstenite::Message;

    /// The next command frame the fake daemon gets within `wait`, if any.
    async fn next_command(
        socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        wait: std::time::Duration,
    ) -> Option<myko::wire::WrappedCommand> {
        tokio::time::timeout(wait, async {
            loop {
                let frame = socket.next().await?.ok()?;
                if let Message::Text(text) = frame
                    && let Ok(MykoMessage::Command(command)) = serde_json::from_str(&text)
                {
                    return Some(command);
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    #[tokio::test]
    async fn a_leave_falls_back_to_delete_session_only_on_a_daemon_without_it() {
        // MAR-143: (answer to LeaveSession, whether DeleteSession follows).
        for (answer, fallback) in [
            (None, false),
            (Some(NO_LEAVE), true),
            (Some("permission denied"), false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = MykoClient::new();
            client.set_address(Some(format!("ws://{}", listener.local_addr().unwrap())));
            let (stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                    .await
                    .expect("no client connected within 10 s")
                    .unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let session: Session = serde_json::from_value(
                serde_json::json!({"id":"leaving", "pid":1, "cwd":"/repo", "connectedAt":1}),
            )
            .unwrap();
            let finished = emit_session_leave(&client, &session);
            let leave = next_command(&mut socket, std::time::Duration::from_secs(3))
                .await
                .expect("a command");
            assert_eq!(leave.command_id, "LeaveSession");
            assert_eq!(leave.command["id"], "leaving");
            let tx = leave.command["tx"].as_str().unwrap();
            let reply = match answer {
                None => MykoMessage::CommandResponse(myko::wire::CommandResponse {
                    tx: tx.into(),
                    response: serde_json::Value::Null,
                }),
                Some(error) => {
                    MykoMessage::CommandError(CommandError::new(tx, "LeaveSession", error))
                }
            };
            socket
                .send(Message::Text(serde_json::to_string(&reply).unwrap().into()))
                .await
                .unwrap();
            let next = next_command(&mut socket, std::time::Duration::from_millis(500)).await;
            assert_eq!(next.is_some(), fallback, "answer={answer:?}");
            if let Some(delete) = next {
                assert_eq!(delete.command_id, "DeleteSession");
                assert_eq!(delete.command["id"], "leaving");
            }
            assert!(
                tokio::task::spawn_blocking(move || finished.recv_timeout(LEAVE_ANSWER).is_ok())
                    .await
                    .unwrap(),
                "a caller about to exit hears it's done"
            );
            client.set_address(None);
        }
    }

    #[tokio::test]
    async fn legacy_fallback_requires_exact_unknown_command_and_current_identity() {
        for (error, drift, fallback) in [
            ("Command handler not found: RegisterSession", false, true),
            ("Command handler not found: RegisterSession", true, false),
            ("registration denied", false, false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = MykoClient::new();
            client.set_address(Some(format!("ws://{}", listener.local_addr().unwrap())));
            // Bounded (MAR-129): the client retries forever, so with no
            // loopback an unbounded accept hung this test instead of failing it.
            let (stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                    .await
                    .expect("no client connected within 10 s")
                    .unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let current: Arc<Mutex<Session>> = Arc::new(Mutex::new(
                serde_json::from_value(
                    serde_json::json!({"id":"old", "pid":1, "cwd":"/repo", "connectedAt":1}),
                )
                .unwrap(),
            ));
            emit_session_set(&client, &current.lock().unwrap(), &current);
            let request = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let frame = socket.next().await.unwrap().unwrap();
                    if let Message::Text(text) = frame
                        && let MykoMessage::Command(command) = serde_json::from_str(&text).unwrap()
                    {
                        break command;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(request.command_id, "RegisterSession");
            if drift {
                let mut session = current.lock().unwrap();
                emit_session_leave(&client, &session);
                session.id = SessionId(Arc::from("new"));
            }
            let response = MykoMessage::CommandError(CommandError::new(
                request.command["tx"].as_str().unwrap(),
                "RegisterSession",
                error,
            ));
            socket
                .send(Message::Text(
                    serde_json::to_string(&response).unwrap().into(),
                ))
                .await
                .unwrap();
            let event = tokio::time::timeout(std::time::Duration::from_millis(300), async {
                loop {
                    let frame = socket.next().await.unwrap().unwrap();
                    if let Message::Text(text) = frame
                        && let MykoMessage::Event(event) = serde_json::from_str(&text).unwrap()
                    {
                        break event;
                    }
                }
            })
            .await;
            assert_eq!(event.is_ok(), fallback, "error={error}, drift={drift}");
            if let Ok(event) = event {
                assert_eq!(event.item["id"], "old");
            }
            client.set_address(None);
        }
    }
}
