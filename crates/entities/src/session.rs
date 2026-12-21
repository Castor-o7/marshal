use std::sync::Arc;

use myko::prelude::{EventPublishing as _, Querying as _, RegistryScoped as _, RequestScoped as _};
use myko::{
    command::{CommandContext, CommandError},
    entities::client::ClientId,
    myko_item,
};
use serde::{Deserialize, Serialize};

/// Per-session host environment summary the shim auto-populates at startup
/// so the roster can show "which machine is this session on" without
/// every consumer running its own probe. Optional — some shims (older
/// builds, the TUI in pure-observer mode) may leave it `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct HostInfo {
    /// `gethostname()` result. Anchors the auto-room `host:<name>`.
    pub name: String,
    /// `std::env::consts::OS` — `"linux"`, `"macos"`, `"windows"`, etc.
    pub os: String,
    /// `std::env::consts::ARCH` — `"x86_64"`, `"aarch64"`, etc.
    pub arch: String,
}

myko::impl_filterable_opaque!(HostInfo);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn session_old_payload_deserializes_with_default_liveness_fields() {
        // Pre-liveness sessions persisted to events.jsonl must keep
        // working — `serde(default)` on the new fields covers it.
        // This guards the daemon's persister-replay path against
        // failing to load older Session SETs.
        let payload = serde_json::json!({
            "id": "sess-001",
            "pid": 1234,
            "cwd": "/tmp",
            "connectedAt": 1_700_000_000_000_i64,
        });
        let s: Session = serde_json::from_value(payload).expect("deserialize");
        assert_eq!(s.last_activity_at, None);
        assert_eq!(s.last_tool, None);
        assert_eq!(s.last_tool_at, None);
        assert_eq!(s.operator, None);
        assert_eq!(s.host, None);
        assert_eq!(s.agent_id, None);
        assert!(serde_json::to_value(s).unwrap().get("agentId").is_none());
    }

    /// MAR-58: `activity_at` is camelCase on the wire, survives the round
    /// trip a re-register's SET makes, and is absent (not null) when unset.
    #[test]
    fn activity_at_round_trips_and_is_omitted_when_unset() {
        let mut s = Session {
            id: SessionId(Arc::from("sess-mar58")),
            client_id: None,
            agent_id: None,
            pid: 1,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: Some("idle".into()),
            activity_at: Some(1_794_186_070_745_i64),
            kind: None,
            connected_at: 1_700_000_000_000_i64,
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
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["activityAt"], 1_794_186_070_745_i64);
        let back: Session = serde_json::from_value(json).unwrap();
        assert_eq!(back.activity_at, Some(1_794_186_070_745_i64));

        s.activity = None;
        s.activity_at = None;
        assert!(
            serde_json::to_value(&s)
                .unwrap()
                .get("activityAt")
                .is_none()
        );
    }

    #[test]
    fn session_with_liveness_round_trips() {
        let s = Session {
            id: SessionId(Arc::from("sess-002")),
            client_id: None,
            agent_id: None,
            pid: 4321,
            cwd: "/home/x".into(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: None,
            activity_at: None,
            kind: None,
            connected_at: 1_700_000_000_000_i64,
            last_activity_at: Some(1_700_000_005_000_i64),
            last_tool: Some("send_message".into()),
            last_tool_at: Some(1_700_000_004_500_i64),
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
        };
        let json = serde_json::to_value(&s).unwrap();
        // camelCase on the wire (matches the rest of the codebase).
        assert_eq!(json["lastActivityAt"], 1_700_000_005_000_i64);
        assert_eq!(json["lastTool"], "send_message");
        let back: Session = serde_json::from_value(json).unwrap();
        assert_eq!(back.last_activity_at, Some(1_700_000_005_000_i64));
        assert_eq!(back.last_tool.as_deref(), Some("send_message"));
        assert_eq!(back.last_tool_at, Some(1_700_000_004_500_i64));
    }

    #[test]
    fn session_with_identity_round_trips() {
        let s = Session {
            id: SessionId(Arc::from("sess-003")),
            client_id: None,
            agent_id: Some("agent/\"x\nopaque".into()),
            pid: 1,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            session_name: Some("auth refactor".into()),
            activity: Some("busy".into()),
            activity_at: None,
            kind: Some("interactive".into()),
            connected_at: 1_700_000_000_000_i64,
            last_activity_at: None,
            last_tool: None,
            last_tool_at: None,
            operator: Some("trevor".into()),
            project: None,
            host: Some(HostInfo {
                name: "laptop".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
            }),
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
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["operator"], "trevor");
        assert_eq!(json["agentId"], "agent/\"x\nopaque");
        assert_eq!(json["host"]["name"], "laptop");
        assert_eq!(json["host"]["os"], "linux");
        assert_eq!(json["host"]["arch"], "x86_64");
        // Human session name + live activity/kind serialize camelCase.
        assert_eq!(json["sessionName"], "auth refactor");
        assert_eq!(json["activity"], "busy");
        assert_eq!(json["kind"], "interactive");
        let back: Session = serde_json::from_value(json).unwrap();
        assert_eq!(back.operator.as_deref(), Some("trevor"));
        assert_eq!(back.host.as_ref().map(|h| h.name.as_str()), Some("laptop"));
        assert_eq!(back.session_name.as_deref(), Some("auth refactor"));
        assert_eq!(back.activity.as_deref(), Some("busy"));
        assert_eq!(back.kind.as_deref(), Some("interactive"));
    }
}

#[myko_item]
pub struct Session {
    /// WebSocket client this session is currently bound to. Auto-populated
    /// by the server from the WS connection — clients send the SET command
    /// without providing it. There is intentionally no `belongs_to(Client)`
    /// cascade: sessions are durable roster entries that survive
    /// disconnects (and daemon restarts, via the disk persister). Whether
    /// a session's shim is currently live is determined by looking up
    /// `client_id` in the Client store; absent there ⇒ disconnected.
    #[myko_client_id]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<ClientId>,

    /// Self-reported embedding-agent correlation metadata, never an address or credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,

    /// OS process id of the connecting client: the shim, not the agent. The shim is a leaf with no
    /// children, and the agent (claude, codex) is its parent, so effort or CPU measured from this pid
    /// reads the shim.
    pub pid: u32,

    /// Working directory the client launched from.
    pub cwd: String,

    /// Git branch in `cwd`, if it's a repo. Pushed by the shim on a
    /// checkout/switch, and when the agent's live `cwd` moves to another
    /// repository or worktree (MAR-153), so peers see where it is working
    /// now, matching the operator's own statusline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,

    /// Free-form short status text, settable via the `set_status` command.
    /// Surfaces on the roster so peers can see what this session is up to
    /// without needing a separate task system. Set by [`SetSessionCurrentTask`],
    /// which also stamps `current_task_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,

    /// Wall-clock millis, by the daemon's clock, when `current_task` was last
    /// set, so a reader can tell a fresh status from one left over from hours
    /// ago (MAR-118, from muster's MUS-113). `None` while no status is set.
    /// The daemon owns it: [`SetSessionCurrentTask`] stamps it, and a
    /// registration keeps it while the status is unchanged and stamps it when
    /// the status is new ([`update_registered_session`]); what a client sends
    /// for it is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task_at: Option<i64>,

    /// Human-facing session name. For Claude Code this is the operator's
    /// `/rename` value (Claude's auto-generated title until they rename),
    /// read by the shim from Claude's per-PID manifest
    /// `~/.claude/sessions/<pid>.json` (`name`) and refreshed when it
    /// changes mid-session. Distinct from `nickname` — the daemon-assigned
    /// stable handle peers ADDRESS: this is what the human *called* the
    /// session, so the roster is legible for cross-repo targeting ("which
    /// agent is doing X"). `None` for harnesses with no such manifest
    /// (Codex) or Claude builds predating it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,

    /// Live activity / turn-state, from Claude's per-PID manifest `status`:
    /// `"busy"` (processing a turn), `"idle"` (awaiting input), `"waiting"` or
    /// `"waiting: <what for>"` (blocked, as on a prompt for the operator:
    /// `"waiting: input needed"`, MAR-169), or `"shell"`
    /// (in a shell command). A truer "is this agent working right now" signal
    /// than `last_activity_at`, which only moves on MCP tool calls — an agent
    /// can be `busy` for minutes without touching marshal. The shim pushes it
    /// event-driven (an fs-watch on the manifest), so the roster tracks
    /// turn-state in near real time. `None` for harnesses with no such
    /// manifest (Codex) or older Claude builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,

    /// Wall-clock millis when `activity` last changed, so a reader can tell
    /// "idle for a minute" from "idle for an hour". Taken from the manifest's
    /// `statusUpdatedAt` when it has one, so a shim restart or a re-register
    /// keeps the real time; otherwise the shim's clock when it saw the change.
    /// `None` whenever `activity` is `None` (Codex, older Claude builds).
    /// Pushed by its own setter right after `activity`'s, so the two can
    /// briefly disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<i64>,

    /// Session kind, from the manifest `kind`: `"interactive"` (a human at a
    /// terminal) or `"bg"` (a background / headless agent). Set once at
    /// registration — it doesn't change over a session's life, so no setter.
    /// `None` when unknown (no manifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,

    /// Wall-clock millis since unix epoch when the session connected.
    pub connected_at: i64,

    /// Wall-clock millis at the most recent MCP request the agent sent
    /// its shim (a Marshal tool call, a resource read, a list). Shell
    /// commands, file edits and other tools the agent runs don't reach
    /// the shim and don't bump it, and there's no timer heartbeat, so a
    /// busy agent can look idle here. Bumped by the shim's `Activity`
    /// tracker (the same one that gates the self-update watcher's exec
    /// swap) and flushed upstream periodically — `None` until the first push,
    /// then a sliding timestamp the roster surfaces uses to compute
    /// "did this peer do anything in the last N seconds?". Stale =
    /// candidate for the stuck-session visualization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<i64>,

    /// Name of the most recent Marshal MCP tool the shim served (e.g.
    /// "send_message", "set_status"): only Marshal's own tools, never the
    /// agent's shell or editor tools, so it isn't what the agent last
    /// did. Captures only the tool name —
    /// no arguments, no payloads — so the roster can show "this peer
    /// last called X 3s ago" without leaking message content. Pair
    /// with `last_tool_at` for staleness reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,

    /// Wall-clock millis when `last_tool` was served. Distinct from
    /// `last_activity_at`, which every MCP request from the agent bumps
    /// (resource reads and lists too), while this is the timestamp of the
    /// last *named* tool call. They typically agree, but a session that
    /// reads resources and never calls a tool has a fresh
    /// `last_activity_at` and a stale `last_tool_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool_at: Option<i64>,

    /// Which human this session belongs to. Resolved by the shim:
    /// `$MARSHAL_OPERATOR` → `$USER` → `"anonymous"`. Anchors the
    /// auto-room `op:<operator>`, so peers can see "all of trevor's
    /// sessions" regardless of cwd. `None` for legacy / observer
    /// shims that don't set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,

    /// Host environment summary the shim populates at startup.
    /// Anchors the auto-room `host:<name>`. See `HostInfo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostInfo>,

    /// Project name: the name of the git repository containing this session's
    /// `cwd`, the same from any linked worktree of it, so a worktree folder
    /// named for a story reads as its repository (MAR-156). Where a remote
    /// names the repository (the branch's upstream remote, else the one
    /// remote, else `origin`, from local config), that name is taken, so a
    /// separate clone in a team-named folder reads as its repository too, and
    /// a fork as its repository's own name (MAR-159). Resolved by the
    /// shim (the daemon can't run `git` against a remote shim's filesystem):
    /// at startup, and again whenever the agent's live `cwd` (which its hooks
    /// report) moves (MAR-153), so it names where the agent is working, not
    /// where it started. Anchors the auto-room `project:<name>`; a session
    /// leaves its old one when this changes. `None` when `cwd` isn't inside a
    /// git repo. A session only the hooks registered has its `cwd`'s last
    /// component instead, until a shim resolves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,

    /// Whether this session can receive LIVE channel pushes — i.e. its
    /// claude was launched with `--dangerously-load-development-channels
    /// …marshal`. The shim resolves it from the parent process at startup;
    /// the daemon can't see it (it's a recipient-host launch detail).
    /// `None` = unknown (legacy shim that doesn't report it). `SendMessage`
    /// uses it to report `delivered_live` HONESTLY: a live WS client with
    /// channels OFF still can't render a push, so the message is queued to
    /// the inbox (delivered_live = false) rather than claimed as live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels_enabled: Option<bool>,

    /// Whether this session's client acks each live push itself, once it has
    /// passed it on (the Claude shim: once it has flushed it to Claude's
    /// stdin). When set, `SendMessage` leaves a pushed message unread until
    /// that ack instead of marking it read as soon as the push is handed to
    /// the connection, so a push lost before the client gets it (a connection
    /// that stops being read and then dies) comes back in the next inbox
    /// pull. What happens after the client's ack is past the daemon's view.
    /// `None` = a client that doesn't ack pushes; the daemon marks them read
    /// for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acks_pushes: Option<bool>,

    /// OS process id of the agent itself (claude, codex): the shim's parent, as the shim found it
    /// when it registered (MAR-150). `pid` is the shim's own, a leaf with no children, so a
    /// consumer measuring effort or CPU reads this one. Declared by the shim, on the shim's host.
    /// `None` for a shim from before MAR-150, a session only the hooks registered, or a platform
    /// where the shim can't tell: unknown, and the roster says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pid: Option<u32>,

    /// The version of the shim that registered this session (its
    /// `CARGO_PKG_VERSION`), so a roster shows which sessions run an older
    /// shim than the daemon (MAR-119). Declared by the shim. `None` for a shim
    /// from before MAR-119, or a session only the hooks registered: unknown,
    /// never taken for current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shim_version: Option<String>,

    /// The commit the shim was built from, when its build said so
    /// (`MARSHAL_BUILD_COMMIT` at compile time, MAR-119). `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shim_commit: Option<String>,

    /// Since when (unix ms) this session's Claude wait hook hasn't reached the
    /// daemon (MAR-114): its waiter's polls fail, so a message can't wake the
    /// session, though its MCP shim (another port, another path) is still
    /// connected and declares this. `None` while the waiter reaches the daemon,
    /// and for harnesses without one. Declared, from the waiter's marker file.
    /// The roster shows such a session's wake as `unreachable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiter_unreachable_since: Option<i64>,

    /// When the daemon last considered this session's mail at one of its hooks
    /// (unix ms), so room mail it couldn't hear while deaf still surfaces once
    /// (MAR-134, [`crate::room_mail_since`]). Daemon-owned: stamped whenever
    /// mail is offered, else at most once a minute; registration keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heard_at: Option<i64>,

    /// Which agent harness runs this session: `claude`, `codex`, `pi`,
    /// `opencode` or `prime-agent`. Declared. Part of the identity key a
    /// restarted session is matched on (MUS-3). `None` when unknown, and then
    /// the session has no inferred identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,

    /// The identity this session claims, from `MARSHAL_IDENTITY` (MUS-3).
    /// Declared, not attested: any session on a machine can claim any name.
    /// - `None`: the identity is inferred from the harness and working
    ///   directory, so a session restarted in the same place keeps its
    ///   nickname.
    /// - `Some("none")`: no identity; the session is never a successor.
    /// - `Some(role)`: a role, such as `watchman`. Addressable by that name
    ///   while its holder is live, and passed to a successor only when no
    ///   holder is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,

    /// When this session's last turn ended on its usage limit (MAR-165):
    /// Claude Code's `StopFailure` hook with `error: "rate_limit"`, which
    /// runs instead of Stop, so no waiter is armed, and a wake that does
    /// arrive is queued in a session that won't run it. While it's set, the
    /// waiter holds the session's mail back (it stays unoffered) and a send
    /// says `reaches: "limited"`. The next prompt, tool call or ended turn
    /// clears it. Never set for a harness without `StopFailure` (Codex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limited_at: Option<i64>,

    /// When that limit resets, if the hook's message named a time the shim
    /// could read (MAR-165): "resets Dec 20, 8am (America/New_York)" in the
    /// agent's own time zone. Passing it doesn't clear the limit: only the
    /// session running again does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limited_until: Option<i64>,
}

/// Resolve the session a write command is acting *as*.
///
/// Two caller-identity paths converge here:
///
/// 1. **Self-identify** (`as_session = Some`): the HTTP-MCP and hook
///    paths have no connection `client_id` — an agent invoking the
///    `SendMessage` command (via 4.24 `execute`) over stock myko's HTTP
///    transport, or the daemon's `/hook/*` handlers acting on a session's
///    behalf, name the acting session explicitly. The id is the one the agent learned
///    from its SessionStart hook output (its own `session_id`).
///    Trust note: this is self-asserted — a caller can name any session
///    id. On a trusted sibling-agent mesh that's acceptable (the WS shim
///    path is no stronger), but it is the reason the daemon must not be
///    exposed off the mesh.
///
/// 2. **Connection-bound** (`as_session = None`): the WS shim path. The
///    server populated `client_id` from the live connection; we map it
///    back to the session that SET itself with that client.
///
/// Errors with an actionable message if neither resolves to a roster
/// session.
/// `Session::kind` of the short-lived session `marshal-shim tell` and `all`
/// register to send from a terminal (MAR-78 names its mail by this).
pub const TERMINAL_KIND: &str = "terminal";

/// `Session::kind` of the short-lived session Rally registers to send its digest from
/// (`rally-digest@<host>`, RAL-199): like [`TERMINAL_KIND`], a sender, not an agent.
pub const SERVICE_KIND: &str = "service";

/// Whether a session is a short-lived sender ([`TERMINAL_KIND`], [`SERVICE_KIND`]) rather than an
/// agent. Such a session joins `everyone` only, never its `op:` or `project:` room (MAR-101).
pub fn is_transient_sender(session: &Session) -> bool {
    matches!(session.kind.as_deref(), Some(TERMINAL_KIND | SERVICE_KIND))
}

pub fn resolve_caller(
    ctx: &CommandContext,
    sessions: &[Arc<Session>],
    as_session: Option<&SessionId>,
) -> Result<Arc<Session>, CommandError> {
    if let Some(sid) = as_session {
        return sessions
            .iter()
            .find(|s| &s.id == sid)
            .cloned()
            .ok_or_else(|| {
                caller_err(
                    ctx,
                    &format!("asSession '{}' is not on the roster", sid.0.as_ref()),
                )
            });
    }

    let client_id = ctx.client_id().ok_or_else(|| {
        caller_err(
            ctx,
            "command needs either an `asSession` id (HTTP/self-identify) or a connected client (WS shim)",
        )
    })?;
    sessions
        .iter()
        .find(|s| {
            s.client_id
                .as_ref()
                .is_some_and(|id| id.0.as_ref() == client_id)
        })
        .cloned()
        .ok_or_else(|| caller_err(ctx, &unregistered_refusal(client_id)))
}

/// The stable code that starts `resolve_caller`'s refusal of a connection with
/// no session bound to it (MAR-18, from muster's MUS-80). myko's
/// `CommandError` carries only a message, so the code goes in it. The shim
/// retries on the code, never on the wording after it.
pub const UNREGISTERED_CODE: &str = "[unregistered]";

/// The refusal for a connection whose client has no session on the roster.
pub fn unregistered_refusal(client_id: &str) -> String {
    format!(
        "{UNREGISTERED_CODE} caller (client {client_id}) has no session on the roster — re-SET your Session and retry"
    )
}

/// Whether `message` is [`unregistered_refusal`]'s, by its code.
pub fn is_unregistered_refusal(message: &str) -> bool {
    message.contains(UNREGISTERED_CODE)
}

fn caller_err(ctx: &CommandContext, message: &str) -> CommandError {
    CommandError {
        tx: ctx.tx().to_string(),
        command_id: ctx.command_id.to_string(),
        message: message.to_string(),
    }
}

/// Sets a session's status, `set_status`'s write, and stamps `current_task_at` with the
/// daemon's clock (MAR-118, from muster's MUS-113): set now when a status is given, cleared with
/// it. It replaces the setter `#[myko_setter]` generated, under the same name and fields, so
/// shims that send it unchanged get the stamp; the daemon's clock, not the client's, dates it.
#[myko::myko_command]
pub struct SetSessionCurrentTask {
    pub id: SessionId,
    pub current_task: Option<Arc<str>>,
}

impl myko::command::CommandHandler for SetSessionCurrentTask {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        unreachable!("SetSessionCurrentTask is server-only")
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let current_task = self.current_task.as_deref().map(str::to_owned);
        let current_task_at = current_task
            .as_ref()
            .map(|_| chrono::Utc::now().timestamp_millis());
        let found = update_session(&ctx, &self.id, |row| {
            Some(Session {
                current_task,
                current_task_at,
                ..row.clone()
            })
        })?;
        if !found {
            return Err(caller_err(&ctx, &format!("Session {} not found", self.id)));
        }
        Ok(())
    }
}

/// The setters `#[myko_setter]` generated for Session's fields, written out so
/// they go through [`update_session`] (MAR-136): the same command names, the
/// same `{id, <field>}` arguments (camelCase, strings as `Arc<str>`), the same
/// write scope and the same "not found" refusal, so shims and plugins that
/// send them are unchanged. The generated ones wrote the whole row back
/// unlocked, and could undo a concurrent registration's change or bring back a
/// reaped row.
macro_rules! session_setters {
    ($($command:ident { $field:ident: $param:ty } => |$value:ident| $assign:expr;)+) => {$(
        #[doc = concat!("Sets a session's `", stringify!($field), "` (MAR-136).")]
        #[myko::myko_command]
        #[myko_scope(Session, write)]
        pub struct $command {
            pub id: SessionId,
            pub $field: $param,
        }

        impl myko::command::CommandHandler for $command {
            #[cfg(target_arch = "wasm32")]
            fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
                unreachable!(concat!(stringify!($command), " is server-only"))
            }

            #[cfg(not(target_arch = "wasm32"))]
            fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
                let $value = self.$field;
                let found = update_session(&ctx, &self.id, |row| {
                    Some(Session {
                        $field: $assign,
                        ..row.clone()
                    })
                })?;
                if !found {
                    return Err(caller_err(&ctx, &format!("Session {} not found", self.id)));
                }
                Ok(())
            }
        }
    )+};
}

session_setters! {
    SetSessionGitBranch { git_branch: Option<Arc<str>> } => |v| v.as_ref().map(|s| s.to_string());
    SetSessionProject { project: Option<Arc<str>> } => |v| v.as_ref().map(|s| s.to_string());
    SetSessionSessionName { session_name: Option<Arc<str>> } => |v| v.as_ref().map(|s| s.to_string());
    SetSessionActivity { activity: Option<Arc<str>> } => |v| v.as_ref().map(|s| s.to_string());
    SetSessionActivityAt { activity_at: Option<i64> } => |v| v;
    SetSessionLastActivityAt { last_activity_at: Option<i64> } => |v| v;
    SetSessionLastTool { last_tool: Option<Arc<str>> } => |v| v.as_ref().map(|s| s.to_string());
    SetSessionLastToolAt { last_tool_at: Option<i64> } => |v| v;
    SetSessionWaiterUnreachableSince { waiter_unreachable_since: Option<i64> } => |v| v;
}

/// A client takes its own session off the roster (MAR-143): the shim on a
/// clean exit and on id drift, the web console going offline, the agent
/// plugins when a session ends. The row is deleted under the Session write
/// lock, so a setter that read it first can't write it back, and the
/// daemon's [`install_leave`] steps follow (its binding, its waits, its
/// offers), as at a hook's session end. An id with no row is a no-op, so a
/// retry is safe. Under auth the caller must hold the session; in plain mode,
/// as for every command, it isn't checked. A daemon from before this answers
/// "Command handler not found: LeaveSession": fall back to `DeleteSession`.
#[myko::myko_command]
#[myko_scope(Session, write)]
pub struct LeaveSession {
    pub id: SessionId,
}

/// What the daemon does after a [`LeaveSession`] deleted a row.
#[cfg(not(target_arch = "wasm32"))]
pub type LeaveSteps = dyn Fn(&CommandContext, &str) + Send + Sync;

#[cfg(not(target_arch = "wasm32"))]
static LEAVE_STEPS: std::sync::OnceLock<Arc<LeaveSteps>> = std::sync::OnceLock::new();

/// Install the daemon's after-leave steps. Once; a later call changes nothing.
#[cfg(not(target_arch = "wasm32"))]
pub fn install_leave(steps: Arc<LeaveSteps>) {
    let _ = LEAVE_STEPS.set(steps);
}

impl myko::command::CommandHandler for LeaveSession {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        unreachable!("LeaveSession is server-only")
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let left = {
            let _writes = lock_session_writes();
            let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
            match sessions.iter().find(|s| s.id == self.id) {
                Some(row) => ctx.emit_del(&**row).map(|()| true)?,
                None => false,
            }
        };
        if left && let Some(steps) = LEAVE_STEPS.get() {
            steps(&ctx, &self.id.0);
        }
        Ok(())
    }
}

/// How old a session's status is, in whole seconds as of `now_ms` (MAR-118), or `None` with no
/// status or no stamp (a row from before MAR-118). Never negative.
pub fn status_age_s(session: &Session, now_ms: i64) -> Option<i64> {
    session.current_task.as_ref()?;
    session
        .current_task_at
        .map(|at| now_ms.saturating_sub(at).max(0) / 1000)
}

/// What a roster says a session's shim is (MAR-119): the version and commit it declared, each
/// `"unknown"` when it declared none (a shim from before MAR-119, a build without a commit, or a
/// session only the hooks registered), so an old shim never reads as current.
pub fn shim_shown(session: &Session) -> serde_json::Value {
    let or_unknown = |value: &Option<String>| value.clone().unwrap_or_else(|| "unknown".into());
    serde_json::json!({
        "version": or_unknown(&session.shim_version),
        "commit": or_unknown(&session.shim_commit),
    })
}

/// What a roster says a session's agent pid is (MAR-150): the pid its shim declared for the agent,
/// or `"unknown"` when none did (a shim from before MAR-150, a session only the hooks registered),
/// so a consumer never mistakes the shim's own `pid` for the agent's.
pub fn agent_pid_shown(session: &Session) -> serde_json::Value {
    match session.agent_pid {
        Some(pid) => serde_json::json!(pid),
        None => serde_json::json!("unknown"),
    }
}

/// When the status a registration brings was set (MAR-118): the prior row's stamp while the
/// status is the same one, `now` for a new status, and none without one. A client's own value
/// is never used, so a shim can't date its status.
pub fn current_task_stamp(
    prior: Option<&Session>,
    current_task: Option<&str>,
    now_ms: i64,
) -> Option<i64> {
    let task = current_task?;
    match prior {
        Some(prior) if prior.current_task.as_deref() == Some(task) => {
            prior.current_task_at.or(Some(now_ms))
        }
        _ => Some(now_ms),
    }
}

#[myko::myko_command]
pub struct RegisterSession {
    pub session: Session,
}

impl myko::command::CommandHandler for RegisterSession {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        unreachable!("RegisterSession is server-only")
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(mut self, ctx: CommandContext) -> Result<(), CommandError> {
        self.session.client_id = ctx.client_id().map(|id| ClientId(Arc::from(id)));
        // A paired machine's host is its pairing's name, whatever it declares
        // (MAR-85): under auth the declared host was the forgeable field left.
        self.session.host =
            attested_host(self.session.host.take(), paired_machine(&ctx).as_deref());
        let id = self.session.id.clone();
        update_registered_session(&ctx, &id, |prior| {
            let mut session = self.session;
            keep_hooks_place(&mut session, prior);
            keep_usage_limit(&mut session, prior);
            session
        })
    }
}

/// The usage limit is the daemon's to set and clear (MAR-165), from the
/// session's hooks. A shim registers its whole row again on every new
/// connection (a daemon restart, a wake from sleep, a reconnect) and carries
/// none, so a registration keeps the prior row's.
pub fn keep_usage_limit(session: &mut Session, prior: Option<&Session>) {
    if let Some(prior) = prior {
        session.usage_limited_at = prior.usage_limited_at;
        session.usage_limited_until = prior.usage_limited_until;
    }
}

/// A registration never takes a session's place backwards (MAR-164). The
/// agent's hooks write `cwd` as it moves; the shim follows on its next tick
/// (MAR-153), so its copy can be behind the row:
/// - a re-send between a hook's move and that tick (a reconnect, a daemon
///   restart, an id drift);
/// - a new shim process under the same agent (Claude Code restarting its MCP
///   server: a crash, `/mcp` reconnect), which starts in the agent's launch
///   directory and has followed nothing.
///
/// Either put the old place back, and then the row's `cwd` matched what the
/// shim followed, so it stayed wrong until the next hook (rugged-gull: "the
/// next hook plus a tick"). So when the registration comes from the same
/// agent process as the prior row (`agent_pid`, MAR-150) and the prior row is
/// somewhere else, its `cwd`, `project` and `git_branch` stand, as one place,
/// and the shim's next tick follows that `cwd`. A new agent process (a session
/// resumed in another directory) brings its own place, as does a shim that
/// declares no agent pid; and where the cwds agree, the registration's project
/// and branch are kept, since the shim resolves those.
pub fn keep_hooks_place(session: &mut Session, prior: Option<&Session>) {
    let Some(prior) = prior else { return };
    let same_agent = session.agent_pid.is_some() && session.agent_pid == prior.agent_pid;
    if !same_agent || prior.cwd.is_empty() || prior.cwd == session.cwd {
        return;
    }
    session.cwd.clone_from(&prior.cwd);
    session.project.clone_from(&prior.project);
    session.git_branch.clone_from(&prior.git_branch);
}

/// The paired machine behind a request, from the identity myko#129's provider
/// attached (MAR-24 puts the pairing's name in its `machine` claim). `None`
/// in plain mode, and for the daemon host's own local token.
#[cfg(not(target_arch = "wasm32"))]
pub fn paired_machine(ctx: &CommandContext) -> Option<String> {
    let identity = ctx.req.auth.as_ref()?.identity()?;
    let machine = identity.claims.get("machine")?.as_str()?;
    (!machine.is_empty() && machine != "(local)").then(|| machine.to_string())
}

/// The host a session is recorded with: `declared` as it is, unless the
/// request came from a paired machine, whose name then replaces the declared
/// name (the declared OS and architecture stay, since the pairing doesn't
/// know them). A paired machine that declared no host gets one with its name.
pub fn attested_host(declared: Option<HostInfo>, machine: Option<&str>) -> Option<HostInfo> {
    match (declared, machine) {
        (declared, None) => declared,
        (Some(mut host), Some(machine)) => {
            host.name = machine.to_string();
            Some(host)
        }
        (None, Some(machine)) => Some(HostInfo {
            name: machine.to_string(),
            os: String::new(),
            arch: String::new(),
        }),
    }
}

#[cfg(test)]
mod status_age_tests {
    use super::*;

    fn with_task(task: Option<&str>, at: Option<i64>) -> Session {
        Session {
            id: SessionId(Arc::from("s")),
            client_id: None,
            agent_id: None,
            pid: 0,
            cwd: String::new(),
            git_branch: None,
            current_task: task.map(str::to_owned),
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
            current_task_at: at,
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

    #[test]
    fn a_registration_s_stamp_is_kept_for_the_same_status_and_new_for_another() {
        let prior = with_task(Some("a"), Some(1_000));
        assert_eq!(
            current_task_stamp(Some(&prior), Some("a"), 9_000),
            Some(1_000)
        );
        assert_eq!(
            current_task_stamp(Some(&prior), Some("b"), 9_000),
            Some(9_000)
        );
        assert_eq!(current_task_stamp(None, Some("a"), 9_000), Some(9_000));
        assert_eq!(current_task_stamp(Some(&prior), None, 9_000), None);
        // A row from before MAR-118 has a status but no stamp: it's dated now.
        let unstamped = with_task(Some("a"), None);
        assert_eq!(
            current_task_stamp(Some(&unstamped), Some("a"), 9_000),
            Some(9_000)
        );
    }

    #[test]
    fn a_status_s_age_is_whole_seconds_and_never_negative() {
        assert_eq!(
            status_age_s(&with_task(Some("a"), Some(1_000)), 62_999),
            Some(61)
        );
        assert_eq!(
            status_age_s(&with_task(Some("a"), Some(5_000)), 1_000),
            Some(0)
        );
        assert_eq!(status_age_s(&with_task(Some("a"), None), 1_000), None);
        assert_eq!(status_age_s(&with_task(None, Some(1_000)), 9_000), None);
    }
}

#[cfg(test)]
mod attested_host_tests {
    use super::*;

    fn declared(name: &str) -> Option<HostInfo> {
        Some(HostInfo {
            name: name.into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        })
    }

    #[test]
    fn a_paired_machines_name_replaces_the_declared_one_and_keeps_the_rest() {
        let host = attested_host(declared("forged"), Some("laptop")).unwrap();
        assert_eq!((host.name.as_str(), host.os.as_str()), ("laptop", "linux"));
        let bare = attested_host(None, Some("laptop")).unwrap();
        assert_eq!((bare.name.as_str(), bare.os.as_str()), ("laptop", ""));
    }

    #[test]
    fn without_a_paired_machine_the_declared_host_stands() {
        assert_eq!(
            attested_host(declared("murph"), None).unwrap().name,
            "murph"
        );
        assert!(attested_host(None, None).is_none());
    }
}

/// Serialises every write of a Session row in the daemon (MAR-136): each
/// writer reads the whole row and writes it all back, so two of them at once
/// (a shim's setter and a hook's registration, say) would lose one's change.
/// Held only around an in-memory read, the change and its `emit_set`, which
/// queues the event for the persister and doesn't wait on the database.
#[cfg(not(target_arch = "wasm32"))]
static SESSION_WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Hold [`SESSION_WRITES`]: for a Session write or delete that doesn't go
/// through [`update_session`] or [`update_registered_session`], such as the
/// daemon's reaps, forgets and session ends. Don't call those two while
/// holding it: the lock isn't reentrant.
#[cfg(not(target_arch = "wasm32"))]
pub fn lock_session_writes() -> std::sync::MutexGuard<'static, ()> {
    SESSION_WRITES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The one read-modify-write of an existing Session row (MAR-136): `change`
/// gets the row as it is and returns it as it should be (`None`: leave it),
/// under [`SESSION_WRITES`]. `Ok(false)`, writing nothing, when the row is
/// gone, so a write that lands after a reap or a forget can't bring it back.
#[cfg(not(target_arch = "wasm32"))]
pub fn update_session(
    ctx: &CommandContext,
    id: &SessionId,
    change: impl FnOnce(&Session) -> Option<Session>,
) -> Result<bool, CommandError> {
    let _guard = lock_session_writes();
    let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
    let Some(row) = sessions.iter().find(|s| &s.id == id) else {
        return Ok(false);
    };
    match change(row) {
        Some(updated) => ctx.emit_set(&updated).map(|()| true),
        None => Ok(true),
    }
}

/// Stamp `id`'s `last_heard_at` with `at` (MAR-134). Never moves it back, and
/// does nothing for a session with no row.
#[cfg(not(target_arch = "wasm32"))]
pub fn stamp_last_heard(ctx: &CommandContext, id: &SessionId, at: i64) -> Result<(), CommandError> {
    update_session(ctx, id, |row| {
        (!row.last_heard_at.is_some_and(|heard| heard >= at)).then(|| Session {
            last_heard_at: Some(at),
            ..row.clone()
        })
    })
    .map(|_| ())
}

/// Serialize hook and shim registration because both replace the same Session row.
#[cfg(not(target_arch = "wasm32"))]
pub fn update_registered_session(
    ctx: &CommandContext,
    id: &SessionId,
    update: impl FnOnce(Option<&Session>) -> Session,
) -> Result<(), CommandError> {
    let _guard = lock_session_writes();
    let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
    let prior = sessions.iter().find(|s| &s.id == id).map(Arc::as_ref);
    let mut session = update(prior);
    // Daemon-owned (MAR-134): a shim's whole-row registration carries none.
    session.last_heard_at = session
        .last_heard_at
        .max(prior.and_then(|p| p.last_heard_at));
    session.current_task_at = current_task_stamp(
        prior,
        session.current_task.as_deref(),
        chrono::Utc::now().timestamp_millis(),
    );
    session.agent_id = session
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| prior.and_then(|s| s.agent_id.clone()));
    ctx.emit_set(&session)
}
