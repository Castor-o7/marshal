//! MCP tool + resource dispatch.
//!
//! Read paths are MCP resources (`marshal://whoami`, `marshal://roster`,
//! `marshal://rooms`, `marshal://messages?...`); they're idempotent
//! fetches with no side effects. Write paths are MCP tools
//! (`send_message`, `broadcast`, `join_room`, `leave_room`,
//! `set_status`, `ack_messages`); they mutate.
//!
//! All write tools route through server-side commands so validation +
//! persistence happen in one place. Read resources also call server
//! commands (the `ReadMessages` family is server-side too) but expose
//! the result as a resource read instead of a tool call.

use crate::mcp::{
    Handler, METHOD_NOT_FOUND, Notifier, ResourceContent, ResourceDef, ResourceError,
    ResourceFuture, ToolDef, ToolError, ToolFuture, ToolOutcome,
};
use hyphae::{Cell, CellImmutable, Gettable, Signal, Watchable};
use marshal_entities::{
    AckMessages, AckMessagesResult, BroadcastMessage, BroadcastMessageResult, JoinRoom,
    JoinRoomResult, LeaveRoom, LeaveRoomResult, MessageId, ReadMessages, ReadMessagesResult, Room,
    RoomId, RoomMember, SendMessage, SendMessageResult, Session, SessionId, SetSessionCurrentTask,
};
use myko::client::{ConnectionStatus, MykoClient};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct ToolHost {
    pub client: Arc<MykoClient>,
    pub pid: u32,
    pub cwd: String,
    /// True under the Codex harness. Codex gives the shim no connection
    /// identity and disk discovery is unreliable, so the shim owns no Session
    /// and write tools carry an explicit `asSession` (the id the SessionStart
    /// hook injected) instead of resolving the caller from the WS connection.
    pub is_codex: bool,
    /// The shim's local copy of its Session entity. Mutations
    /// (set_status) update this and re-emit a SET event so the
    /// server's view stays in sync. A placeholder under Codex (never
    /// published — the SessionStart hook owns the real Session row).
    pub session: Arc<Mutex<Session>>,
    /// Long-lived watch_query subscriptions held warm so resources
    /// can read a primed cache without racing the server's first
    /// response.
    pub sessions_cell: Cell<Vec<Arc<Session>>, CellImmutable>,
    pub rooms_cell: Cell<Vec<Arc<Room>>, CellImmutable>,
    pub members_cell: Cell<Vec<Arc<RoomMember>>, CellImmutable>,
    /// Daemon-assigned handles, keyed by session id. Read instead of
    /// recomputing so a wordlist change never desyncs the shim from the roster.
    pub nicknames_cell: Cell<Vec<Arc<marshal_entities::SessionNickname>>, CellImmutable>,
    /// Which sessions the daemon sees holding a wait, for the roster's `wake`.
    pub wake_watchers_cell: Cell<Vec<Arc<marshal_entities::WakeWatcher>>, CellImmutable>,
    /// The daemon's live connections, for the registration check (MAR-125).
    pub clients_cell: Cell<Vec<Arc<myko::entities::client::Client>>, CellImmutable>,
}

/// The daemon-assigned handle for `session_id`, read from the SessionNickname
/// cell. Falls back to the computed candidate for the brief window before the
/// daemon has assigned one — they agree in the common case, and the assigned
/// value is authoritative once present.
fn handle_for(host: &ToolHost, session_id: &str) -> String {
    handle_from(&host.nicknames_cell.get(), session_id)
}

fn handle_from(nicknames: &[Arc<marshal_entities::SessionNickname>], session_id: &str) -> String {
    nicknames
        .iter()
        .find(|n| n.id.0.as_ref() == session_id)
        .map(|n| n.nickname.clone())
        .unwrap_or_else(|| marshal_entities::nickname(session_id))
}

/// Resolve a nickname against the exact session/nickname snapshot used by the
/// shim's roster resource. Returning the canonical id prevents a daemon with a
/// stale nickname view from silently routing the visible handle to another
/// session. Non-nickname tokens remain server-resolved (exact id, operator, or
/// id prefix).
fn resolve_visible_nickname(
    sessions: &[Arc<Session>],
    nicknames: &[Arc<marshal_entities::SessionNickname>],
    token: &str,
) -> Result<Option<SessionId>, String> {
    let matches: Vec<_> = sessions
        .iter()
        .filter(|session| handle_from(nicknames, session.id.0.as_ref()) == token)
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [session] => Ok(Some(session.id.clone())),
        _ => Err(format!(
            "nickname `{token}` is ambiguous in the current roster; use an exact session id"
        )),
    }
}

pub struct CoordHandler {
    pub host: Arc<ToolHost>,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

impl Handler for CoordHandler {
    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
        _notifier: &'a Notifier,
    ) -> ToolFuture<'a> {
        let host = Arc::clone(&self.host);
        let args = args.clone();
        let name = name.to_string();
        Box::pin(async move {
            // Under Codex the caller is named by `asSession`, so there's no
            // connection binding to wait for or refuse.
            if host.is_codex {
                return dispatch_tool(&host, &name, &args).await;
            }
            // Every tool here writes as this session, which the daemon refuses
            // until the session's row is on the roster, bound to this
            // connection. An agent's first call can come before the shim's
            // registration lands, so hold it briefly rather than fail it
            // (MAR-43, from muster's MUS-72 and MUS-78).
            as_registered(&host, &name, || dispatch_tool(&host, &name, &args)).await
        })
    }

    fn read_resource<'a>(&'a self, uri: &'a str) -> ResourceFuture<'a> {
        let host = Arc::clone(&self.host);
        let uri = uri.to_string();
        Box::pin(async move {
            let parsed = ParsedUri::parse(&uri)?;
            match parsed.path.as_str() {
                "whoami" => Ok(read_whoami(&host, &uri, &parsed.query)),
                "roster" => Ok(read_roster(&host, &uri)),
                "rooms" => Ok(read_rooms(&host, &uri)),
                // The daemon finds whose mail to read by this connection's
                // binding, so a read before the registration lands (just after
                // connecting, or a daemon restart) is refused `[unregistered]`
                // the way an early write is. Hold it, and retry once, the same
                // way (MAR-131, from muster's MUS-114). Under Codex the reader is
                // named by `asSession`, so there's no binding to wait for.
                "messages" if host.is_codex => read_messages(&host, &uri, &parsed.query).await,
                "messages" => {
                    as_registered(&host, "marshal://messages", || {
                        read_messages(&host, &uri, &parsed.query)
                    })
                    .await
                }
                other => Err(ResourceError {
                    code: METHOD_NOT_FOUND,
                    message: format!("no resource at 'marshal://{other}'"),
                    data: None,
                }),
            }
        })
    }
}

// =============================================================================
// Resource implementations (read-only)
// =============================================================================

fn read_whoami(
    host: &ToolHost,
    uri: &str,
    query: &std::collections::HashMap<String, String>,
) -> ResourceContent {
    // Under Codex the shim holds no connection identity — `host.session` is a
    // placeholder id, so reporting it here would tell the agent the WRONG roster
    // nickname. The authoritative identity is the one the SessionStart hook
    // injected in the <marshal_session> block; the agent names it via ?asSession=,
    // exactly as it does on write tools. With the id we return the live roster row.
    if host.is_codex {
        let as_session = query
            .get("asSession")
            .or_else(|| query.get("as_session"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        return match as_session {
            Some(sid) => {
                let sessions = host.sessions_cell.get();
                match sessions.iter().find(|s| s.id.0.as_ref() == sid) {
                    Some(s) => json_resource(
                        uri,
                        json!({
                            "session_id": s.id.0.as_ref(),
                            "nickname": handle_for(host, s.id.0.as_ref()),
                            "session_name": s.session_name,
                            "activity": s.activity,
                            "activity_at": s.activity_at,
                            "kind": s.kind,
                            "pid": s.pid,
                            "agent_pid": marshal_entities::agent_pid_shown(s),
                            "cwd": s.cwd,
                            "operator": s.operator,
                            "agent_id": s.agent_id,
                            "host": s.host,
                            "harness": "codex",
                        }),
                    ),
                    // Given, but not on the roster yet (SessionStart hook lag).
                    None => json_resource(
                        uri,
                        json!({
                            "session_id": sid,
                            "nickname": handle_for(host, sid),
                            "harness": "codex",
                            "note": "This id isn't on the live roster yet (the SessionStart hook may not have registered it); identity is derived from the id.",
                        }),
                    ),
                }
            }
            None => json_resource(
                uri,
                json!({
                    "session_id": null,
                    "nickname": null,
                    "harness": "codex",
                    "note": "Under Codex this MCP server isn't told which session it serves. Your identity is the session_id in your <marshal_session> block — pass it as ?asSession=<id> here (marshal://whoami?asSession=<id>) and as asSession=<id> on every write tool.",
                }),
            ),
        };
    }
    let snapshot = host.session.lock().unwrap().clone();
    let agent_id = host
        .sessions_cell
        .get()
        .iter()
        .find(|s| s.id == snapshot.id)
        .and_then(|s| s.agent_id.clone())
        .or(snapshot.agent_id);
    json_resource(
        uri,
        json!({
            "session_id": snapshot.id.0.as_ref(),
            "nickname": handle_for(host, snapshot.id.0.as_ref()),
            "session_name": snapshot.session_name,
            "activity": snapshot.activity,
            "activity_at": snapshot.activity_at,
            "kind": snapshot.kind,
            "pid": host.pid,
            "cwd": host.cwd,
            "operator": snapshot.operator,
            "agent_id": agent_id,
            "host": snapshot.host,
        }),
    )
}

fn read_roster(host: &ToolHost, uri: &str) -> ResourceContent {
    let sessions: Vec<Arc<Session>> = host.sessions_cell.get();
    let members: Vec<Arc<RoomMember>> = host.members_cell.get();
    let watchers = host.wake_watchers_cell.get();
    let me = host.session.lock().unwrap().id.0.to_string();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let view: Vec<Value> = sessions
        .iter()
        .map(|s| {
            let rooms: Vec<&str> = members
                .iter()
                .filter(|m| m.session_id == s.id)
                .map(|m| m.room_id.0.as_ref())
                .collect();
            json!({
                "session_id": s.id.0.as_ref(),
                "nickname": handle_for(host, s.id.0.as_ref()),
                "is_self": s.id.0.as_ref() == me.as_str(),
                // The shim's own pid. MAR-150: `agent_pid` is the agent's (the shim's parent),
                // for anything measuring the agent's effort; "unknown" if its shim didn't say.
                "pid": s.pid,
                "agent_pid": marshal_entities::agent_pid_shown(s),
                "cwd": s.cwd,
                "git_branch": s.git_branch,
                "current_task": s.current_task,
                // MAR-118: when the status was set, by the daemon's clock, and its age, so
                // a status from hours ago doesn't read as fresh. Absent when unknown.
                "current_task_at": s.current_task_at,
                "current_task_age_s": marshal_entities::status_age_s(s, now_ms),
                "session_name": s.session_name,
                "activity": s.activity,
                "activity_at": s.activity_at,
                "kind": s.kind,
                "operator": s.operator,
                "agent_id": s.agent_id,
                "host": s.host,
                "project": s.project,
                "connected_at": s.connected_at,
                // Liveness — so an AGENT reading the roster (not just the human
                // UI) can tell an actively-working peer from an idle one or a
                // ghost pending sweep. Raw activity timestamps + a derived
                // "how long since last seen" (falls back to connected_at).
                "last_activity_at": s.last_activity_at,
                "last_tool": s.last_tool,
                "last_tool_at": s.last_tool_at,
                "last_seen_ms_ago": now_ms - s.last_activity_at.unwrap_or(s.connected_at),
                // Would a message wake it? `waiting` is observed by the daemon;
                // `channel`, `unreachable` (its wait hook can't reach the daemon,
                // MAR-114) and `busy` are declared by the session, which can claim
                // anything.
                "wake": marshal_entities::wake_state(s, &watchers, now_ms).as_str(),
                "waiter_unreachable_since": s.waiter_unreachable_since,
                // MAR-165: its last turn ended on its usage limit; `until` is
                // the reset, when known. `wake` says "limited" meanwhile.
                "usage_limited": s.usage_limited_at.map(|since| json!({
                    "since": since,
                    "until": s.usage_limited_until,
                })),
                // MUS-3: a role this session claims (`MARSHAL_IDENTITY`), which
                // reaches it by name. Declared: any session can claim one.
                "declared_role": s.identity.as_deref().filter(|i| *i != "none"),
                "harness": s.harness,
                // MAR-119: the shim that registered it, as it declared; "unknown" if none.
                "shim": marshal_entities::shim_shown(s),
                "rooms": rooms,
            })
        })
        .collect();
    json_resource(uri, json!({ "sessions": view }))
}

fn read_rooms(host: &ToolHost, uri: &str) -> ResourceContent {
    let rooms: Vec<Arc<Room>> = host.rooms_cell.get();
    let members: Vec<Arc<RoomMember>> = host.members_cell.get();
    let sessions: Vec<Arc<Session>> = host.sessions_cell.get();
    let view: Vec<Value> = rooms
        .iter()
        .map(|r| {
            let room_members: Vec<Value> = members
                .iter()
                .filter(|m| m.room_id == r.id)
                .map(|m| {
                    let member = sessions.iter().find(|s| s.id == m.session_id);
                    json!({
                        "session_id": m.session_id.0.as_ref(),
                        "host": member.and_then(|s| s.host.as_ref().map(|h| h.name.clone())),
                        "cwd": member.map(|s| s.cwd.clone()),
                        "joined_at": m.joined_at,
                    })
                })
                .collect();
            json!({
                "room_id": r.id.0.as_ref(),
                "name": r.name,
                "description": r.description,
                "kind": r.kind,
                "created_at": r.created_at,
                "members": room_members,
            })
        })
        .collect();
    json_resource(uri, json!({ "rooms": view }))
}

async fn read_messages(
    host: &ToolHost,
    uri: &str,
    query: &std::collections::HashMap<String, String>,
) -> Result<ResourceContent, ResourceError> {
    // Under Codex the shim has no connection identity, so the daemon can't resolve
    // whose inbox/sent to read — the agent names itself via ?asSession= (the same id
    // it passes to write tools). Every other harness resolves the caller from the WS
    // connection, so this stays None.
    let as_session = if host.is_codex {
        match query
            .get("asSession")
            .or_else(|| query.get("as_session"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(sid) => Some(SessionId(Arc::from(sid))),
            None => {
                return Err(ResourceError::invalid_params(
                    "Under Codex, marshal://messages needs your session id: pass \
                     ?asSession=<the id from your <marshal_session> block>, e.g. \
                     marshal://messages?asSession=<id>&inbox=true. (This MCP server \
                     isn't told which Codex session it serves.)",
                ));
            }
        }
    } else {
        None // WS path: caller resolved from the connection
    };
    let cmd = ReadMessages {
        room: query
            .get("room")
            .cloned()
            .map(|s| RoomId(Arc::from(s.as_str()))),
        from: query
            .get("from")
            .cloned()
            .map(|s| SessionId(Arc::from(s.as_str()))),
        to_session: query
            .get("to_session")
            .cloned()
            .map(|s| SessionId(Arc::from(s.as_str()))),
        inbox: query.get("inbox").map(|v| parse_bool(v)).unwrap_or(false),
        sent: query.get("sent").map(|v| parse_bool(v)).unwrap_or(false),
        unread: query.get("unread").map(|v| parse_bool(v)).unwrap_or(false),
        since: query.get("since").and_then(|s| s.parse::<i64>().ok()),
        limit: query.get("limit").and_then(|s| s.parse::<u32>().ok()),
        as_session,
    };
    let cell = host
        .client
        .send_command::<ReadMessages, ReadMessagesResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ResourceError::invalid_params)?;
    Ok(json_resource(uri, json!(result)))
}

// =============================================================================
// Tool implementations (writes)
// =============================================================================

const AS_SESSION_HINT: &str = "pass your own marshal session id (shown in the \
     <marshal_session> block at session start) so peers know who sent this";

/// The `asSession` a Codex agent passed: under Codex the shim holds no
/// connection identity, so the agent names its own session (the id the
/// SessionStart hook injected in the `<marshal_session>` block).
fn as_session_arg(args: &Value) -> Option<&str> {
    args.get("asSession")
        .or_else(|| args.get("as_session"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

async fn set_status(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let mut req = Required::new("set_status", args);
    let text = req.string("text", &["current_task", "status"], "");
    let as_session = req.caller(host);
    req.finish()?;
    let new_task = if text.is_empty() {
        None
    } else {
        Some(Arc::<str>::from(text.as_str()))
    };
    // Codex: target the agent's own session (asSession); else our own row.
    let id = as_session.unwrap_or_else(|| host.session.lock().unwrap().id.clone());
    let _ = host
        .client
        .send_command::<SetSessionCurrentTask, ()>(&SetSessionCurrentTask {
            id,
            current_task: new_task,
        });
    if !host.is_codex {
        let mut sess = host.session.lock().unwrap();
        sess.current_task = if text.is_empty() { None } else { Some(text) };
    }
    Ok(ToolOutcome::Json(json!({ "ok": true })))
}

fn response_required(args: &Value) -> Result<bool, ToolError> {
    match args.get("response_required") {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ToolError::invalid_params(
            "response_required must be a boolean",
        )),
    }
}

async fn send_message(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let mut req = Required::new("send_message", args);
    let to = req.string("to", &["recipient", "to_session"], "session id or nickname");
    let body = req.string("body", &["message", "text"], "");
    let as_session = req.caller(host);
    req.finish()?;
    // Pin a visible nickname to the exact id from this shim's roster snapshot.
    // Other tokens stay server-resolved so operator/human routing and id-prefix
    // addressing retain their shared daemon policy.
    let sessions = host.sessions_cell.get();
    let nicknames = host.nicknames_cell.get();
    let to_session_id = resolve_visible_nickname(&sessions, &nicknames, &to)
        .map_err(ToolError::invalid_params)?
        .unwrap_or_else(|| SessionId(std::sync::Arc::from(to.as_str())));
    // Every send carries a key, so a timeout can tell the caller how to retry.
    let key = args
        .get("idempotency_key")
        .and_then(Value::as_str)
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let cmd = SendMessage {
        response_required: response_required(args)?,
        to_session_id,
        body,
        as_session,
        idempotency_key: Some(key.clone()),
    };
    let (result, resent) = send_keyed(host, &cmd, &key, ReplyWait::DEFAULT).await?;
    let mut out = send_message_output(&result);
    if let Some(resent) = resent {
        out["resent"] = resent.to_json();
    }
    explain_inbox_delivery_once(
        &mut out,
        result.effective_live_push(),
        &INBOX_DELIVERY_EXPLAINED,
    );
    Ok(ToolOutcome::Json(out))
}

/// Whether this shim has told its agent what `live_push: unavailable` means.
static INBOX_DELIVERY_EXPLAINED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

const INBOX_DELIVERY_NOTE: &str = "`live_push: unavailable` is normal: most sessions run without \
     the channels flag, so the message waits in the recipient's inbox. `reaches` says how it gets \
     there: `waiter` (idle, and its waiter starts a turn with it), `next_hook` (busy: it shows at \
     the recipient's next tool call or prompt) or `unknown`. Said once per session.";

/// How recently a recipient's hooks must have read its mail for a send to say
/// it `reaches` it at the next hook (MAR-149).
const NEXT_HOOK_WITHIN_MS: i64 = 10 * 60 * 1000;

/// What the sender should do when nothing will bring the message to the
/// recipient on its own (MAR-149; a1's 13 hours on 12-16).
const UNKNOWN_NEXT_STEP: &str = "Nothing has read this recipient's mail in the last 10 \
     minutes and no waiter holds for it, so it may not see this until someone prompts it (its \
     hooks may not be installed, or it may be stuck). Don't resend: if it matters, tell your \
     operator.";

/// A limited send's fields (MAR-165): `limited_until` when the reset is
/// known, `past_reset` once it has passed, and the next step.
fn limited_output(out: &mut Value, until: Option<i64>, now: chrono::DateTime<chrono::Local>) {
    if let Some(until) = until {
        out["limited_until"] = json!(until);
        if until <= now.timestamp_millis() {
            out["past_reset"] = json!(true);
        }
    }
    out["next_step"] = json!(limited_next_step(until, now));
}

/// What a sender is told when the recipient is parked on its usage limit
/// (MAR-165), with the reset time in this machine's clock when it's known.
/// Once that time has passed and the session is still marked, it hasn't run
/// since: after a limit stop Claude Code arms no waiter and doesn't resume by
/// itself (sparkling-pronghorn, 12-18: a wake queued after its reset never
/// ran), so only its operator's prompt runs it.
fn limited_next_step(until: Option<i64>, now: chrono::DateTime<chrono::Local>) -> String {
    use chrono::TimeZone;
    if let Some(at) = until
        .filter(|ms| *ms <= now.timestamp_millis())
        .and_then(|ms| chrono::Local.timestamp_millis_opt(ms).single())
    {
        let when = if at.date_naive() == now.date_naive() {
            at.format("%H:%M").to_string()
        } else {
            at.format("%b %-d %H:%M").to_string()
        };
        return format!(
            "Its last turn ended on its usage limit, which reset at {when}, and it hasn't run \
             since: nothing runs it now but its operator's prompt. The message waits, unoffered, \
             for its next prompt or tool call. Don't resend: if it can't wait, tell your operator."
        );
    }
    let when = until
        .and_then(|ms| chrono::Local.timestamp_millis_opt(ms).single())
        .map(|at| {
            if at.date_naive() == now.date_naive() {
                format!(" until {}", at.format("%H:%M"))
            } else {
                format!(" until {}", at.format("%b %-d %H:%M"))
            }
        })
        .unwrap_or_default();
    format!(
        "Its last turn ended on its usage limit{when}: nothing arrives until its usage resets or \
         its operator prompts it. The message waits, unoffered, for its next prompt or tool call. \
         Don't resend: if it can't wait, tell your operator."
    )
}

/// How a stored message gets to its recipient, as far as the send can tell
/// (MAR-149): pushed live, handed over by the waiter of an idle session, read
/// at the next hook of a busy one, or not known.
fn reaches(result: &SendMessageResult) -> &'static str {
    use marshal_entities::{LivePushStatus, WakeStatus};
    // First: a session parked on its usage limit runs nothing, pushed or
    // woken, until it runs again (MAR-165).
    if result.recipient_usage_limited_at.is_some() {
        "limited"
    } else if result.effective_live_push() == LivePushStatus::Delivered {
        "live"
    } else if result.effective_wake() == WakeStatus::Expected {
        "waiter"
    } else if result
        .recipient_heard_at
        .is_some_and(|heard| result.sent_at - heard <= NEXT_HOOK_WITHIN_MS)
    {
        "next_hook"
    } else {
        "unknown"
    }
}

/// The first send that finds no live channel says what that means, so a
/// sender isn't left guessing when a reply is slow (MAR-47, from muster's
/// MUS-99). Only once per shim, to keep tool output small.
fn explain_inbox_delivery_once(
    out: &mut Value,
    live_push: marshal_entities::LivePushStatus,
    explained: &std::sync::atomic::AtomicBool,
) {
    if live_push == marshal_entities::LivePushStatus::Unavailable
        && !explained.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        out["note"] = json!(INBOX_DELIVERY_NOTE);
    }
}

/// How long a keyed send waits for its reply, and then for the shim's next
/// connection before its one resend (MAR-166).
#[derive(Debug, Clone, Copy)]
struct ReplyWait {
    reply: Duration,
    connection: Duration,
    poll: Duration,
}

impl ReplyWait {
    /// On 12-20 a Mac slept 6 s after one of its sends went out, and its shim had a
    /// new connection 2 s after the next wake: 5 s covers that with room.
    const DEFAULT: Self = Self {
        reply: REQUEST_TIMEOUT,
        connection: Duration::from_secs(5),
        poll: Duration::from_millis(50),
    };
}

/// What a send's one resend went through, for its output.
#[derive(Debug, Clone)]
struct Resent {
    first_error: String,
    wait: ConnectionWait,
}

impl Resent {
    fn to_json(&self) -> Value {
        json!({
            "why": self.first_error,
            "waited_for_connection_ms": duration_ms(self.wait.waited),
            "connection_wait_limit_ms": duration_ms(self.wait.limit),
            "new_connection": self.wait.new_connection,
            "note": "No reply came to the first try, so it was sent once more with the same \
                     idempotency key and body. If the first try had been stored, this is that \
                     message's result and nothing was stored twice.",
        })
    }
}

fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Send `cmd`, and if its reply never comes (timed out, or its handler
/// dropped), wait for the shim's next connection and send it once more with the
/// same key and body (MAR-166). The daemon answers a keyed send it already
/// stored with that message and stores nothing, so this is one message either
/// way. A reply lost twice says the result is unknown and how to check it.
///
/// On 12-20 a Mac slept just after a send went out: the daemon stored it
/// in 2.5 s, but the reply died with the connection, and the agent was told
/// "daemon unresponsive" and resent with new text, making a second copy.
async fn send_keyed(
    host: &ToolHost,
    cmd: &SendMessage,
    key: &str,
    wait: ReplyWait,
) -> Result<(SendMessageResult, Option<Resent>), ToolError> {
    let send = || {
        host.client
            .send_command::<SendMessage, SendMessageResult>(cmd)
    };
    // Every status the connection passes through from here on, not a poll: a
    // reconnect on a near network (MAR-167's watchdog's, say) can go down and
    // up again in a few milliseconds, between two polls or before the wait.
    let went_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let went_down_for_sub = Arc::clone(&went_down);
    let _status_guard = host.client.connection_status().subscribe(move |signal| {
        if let Signal::Value(status) = signal
            && !matches!(&**status, ConnectionStatus::Connected(_))
        {
            went_down_for_sub.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let first_error = match await_command(send(), wait.reply).await {
        Ok(result) => return Ok((result, None)),
        Err(e) if reply_lost(&e) => e,
        Err(e) => return Err(ToolError::invalid_params(e)),
    };
    let connected = || {
        matches!(
            host.client.connection_status_sync(),
            ConnectionStatus::Connected(_)
        )
    };
    let went_down = || went_down.load(std::sync::atomic::Ordering::SeqCst);
    let conn = wait_for_next_connection(connected, went_down, wait.connection, wait.poll).await;
    if !conn.connected {
        return Err(ToolError::invalid_params(result_unknown(
            &first_error,
            &format!(
                "and no connection to the daemon came back within {} ms to send it again",
                duration_ms(conn.limit)
            ),
            key,
        )));
    }
    // A new connection has no session bound to it until the shim's
    // registration lands; a resend before that would be refused. Not under
    // Codex: the caller is named by `asSession`, and the shim's own row is a
    // placeholder it must never register.
    if !host.is_codex {
        wait_until_registered(host).await;
    }
    log::warn!(
        "[marshal-shim] send_message got no reply ({first_error}); sending it once more with the same idempotency key"
    );
    match await_command(send(), wait.reply).await {
        Ok(result) => Ok((
            result,
            Some(Resent {
                first_error,
                wait: conn,
            }),
        )),
        Err(second) => {
            // Never pass a refusal through as it is: an unbound one would make
            // `as_registered` run the whole send again, under a new key.
            let why = if reply_lost(&second) {
                format!(
                    "nor to one resend after a {} ms wait for a connection ({second})",
                    duration_ms(conn.waited)
                )
            } else if is_unbound_refusal(&second) {
                "and one resend was refused because the new connection had no session bound to \
                 it yet"
                    .to_string()
            } else {
                format!("and one resend was refused: {second}")
            };
            Err(ToolError::invalid_params(result_unknown(
                &first_error,
                &why,
                key,
            )))
        }
    }
}

/// What a keyed send says when no reply came even after its one resend.
fn result_unknown(first_error: &str, then: &str, key: &str) -> String {
    format!(
        "result unknown: it may already have been sent. No reply came to the first try \
         ({first_error}), {then}. To check, resend with idempotency_key `{key}` and the same \
         `to`, `body` and `response_required`: that can't make a second copy."
    )
}

/// Whether a command's reply never came: it may have run all the same.
fn reply_lost(error: &str) -> bool {
    error.starts_with(TIMED_OUT) || error == RESPONSE_DROPPED
}

/// What the wait for the shim's next connection found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConnectionWait {
    waited: Duration,
    limit: Duration,
    /// A connection came up after one was seen down during the wait.
    new_connection: bool,
    /// Connected when the wait ended.
    connected: bool,
}

/// Wait up to `limit` for a new connection: one that is up after the shim
/// saw it down, by a poll here or by `went_down` (every status since the send
/// began). A connection that stays up all the while may be a live one
/// with a slow daemon, or a dead one not yet noticed; the resend goes on it
/// anyway at the limit, since a keyed resend can't duplicate.
async fn wait_for_next_connection(
    connected: impl Fn() -> bool,
    went_down: impl Fn() -> bool,
    limit: Duration,
    poll: Duration,
) -> ConnectionWait {
    let start = std::time::Instant::now();
    let mut saw_down = false;
    loop {
        let up = connected();
        let waited = start.elapsed();
        if up && (saw_down || went_down()) {
            return ConnectionWait {
                waited,
                limit,
                new_connection: true,
                connected: true,
            };
        }
        saw_down |= !up;
        if waited >= limit {
            return ConnectionWait {
                waited,
                limit,
                new_connection: false,
                connected: up,
            };
        }
        tokio::time::sleep(poll).await;
    }
}

/// `await_command`'s error when the response handler went away before a reply.
const RESPONSE_DROPPED: &str = "command response handler dropped";

/// How `await_command`'s timeout begins.
const TIMED_OUT: &str = "command timed out";

/// A write whose reply never came, and which is safe to repeat: it sets state
/// rather than adding to it.
fn repeat_hint(error: String) -> String {
    if reply_lost(&error) {
        format!("{error}. It may have been done all the same; repeating it is safe.")
    } else {
        error
    }
}

/// A broadcast whose reply never came. It carries no idempotency key, so a
/// resend can make a second copy: say how to check first.
fn broadcast_hint(error: String, room: &str) -> String {
    if reply_lost(&error) {
        format!(
            "result unknown: it may already have been sent ({error}). A broadcast carries no \
             idempotency key, so sending it again can make a second copy: look for it in \
             marshal://messages?room={room}&sent=true first."
        )
    } else {
        error
    }
}

fn send_message_output(result: &SendMessageResult) -> Value {
    // A successful command means the Message SET is durable, and nothing more:
    // no one has seen it yet. `live_push` covers only the synchronous channel
    // push, and `wake` only whether a waiter holds. `reaches` names the path
    // that will bring it (MAR-149). There's no `delivered` here: it said
    // `true` for mail nobody had seen. Whether it has been seen is the
    // sender's view: `marshal://messages?sent=true`, `offered` then `read`.
    let live_push = result.effective_live_push();
    let wake = result.effective_wake();
    let reaches = reaches(result);
    let mut out = json!({
        "message_id": result.message_id.0.as_ref(),
        "to_session_id": result.to_session_id.0.as_ref(),
        "sent_at": result.sent_at,
        "persisted": true,
        "reaches": reaches,
        "live_push": live_push,
        "wake": wake,
        // Compatibility: `true` exactly when the live push landed.
        "delivered_live": result.delivered_live,
    });
    match reaches {
        "next_hook" => {
            if let Some(heard) = result.recipient_heard_at {
                out["recipient_heard_secs_ago"] = json!((result.sent_at - heard).max(0) / 1000);
            }
        }
        "unknown" => out["next_step"] = json!(UNKNOWN_NEXT_STEP),
        "limited" => limited_output(
            &mut out,
            result.recipient_usage_limited_until,
            chrono::Local::now(),
        ),
        _ => {}
    }
    out
}

async fn broadcast(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let mut req = Required::new("broadcast", args);
    let to_room = req.string("to_room", &["room", "room_id"], "room id");
    let body = req.string("body", &["message", "text"], "");
    let as_session = req.caller(host);
    req.finish()?;
    let cmd = BroadcastMessage {
        response_required: response_required(args)?,
        to_room_id: RoomId(Arc::<str>::from(to_room.as_str())),
        body,
        as_session,
    };
    let cell = host
        .client
        .send_command::<BroadcastMessage, BroadcastMessageResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(|e| ToolError::invalid_params(broadcast_hint(e, &to_room)))?;
    Ok(ToolOutcome::Json(broadcast_message_output(&result)))
}

const TOOL_RESULT_LIST_MAX: usize = 10;

fn broadcast_message_output(result: &BroadcastMessageResult) -> Value {
    // Large rooms must not echo one recipient row per member into the sender's
    // model transcript. Keep totals plus bounded details for the exceptional
    // cases the caller may need to act on.
    let failed: Vec<Value> = result
        .failed
        .iter()
        .take(TOOL_RESULT_LIST_MAX)
        .map(|recipient| {
            json!({
                "session_id": recipient.session_id.0.as_ref(),
                "reason": recipient.reason,
            })
        })
        .collect();
    let mentioned: Vec<&str> = result
        .mentioned
        .iter()
        .take(TOOL_RESULT_LIST_MAX)
        .map(|session| session.0.as_ref())
        .collect();
    let failed_omitted = result.failed.len().saturating_sub(failed.len());
    let mentioned_omitted = result.mentioned.len().saturating_sub(mentioned.len());
    json!({
        "message_id": result.message_id.0.as_ref(),
        "to_room_id": result.to_room_id.0.as_ref(),
        "to_room_name": result.to_room_name,
        "sent_at": result.sent_at,
        "total": result.total,
        // Everyone on the room's roster when it was sent, not who has seen
        // it (MAR-149): the entity's `delivered` list is that roster.
        "members": result.delivered.len(),
        "reaches": if marshal_entities::room_wakes(&result.to_room_id) {
            "members, as a direct message: a waiting member's waiter starts a turn, a busy one \
             reads it at its next hook"
        } else {
            "nobody on its own: `everyone` is ambient, read only by those who look at the room"
        },
        "failed_count": result.failed.len(),
        "failed": failed,
        "failed_omitted": failed_omitted,
        "mentioned_count": result.mentioned.len(),
        "mentioned": mentioned,
        "mentioned_omitted": mentioned_omitted,
    })
}

async fn join_room(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let mut req = Required::new("join_room", args);
    let name = req.string("name", &["room", "room_name"], "");
    let as_session = req.caller(host);
    req.finish()?;
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let cmd = JoinRoom {
        name,
        description,
        as_session,
    };
    let cell = host.client.send_command::<JoinRoom, JoinRoomResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(|e| ToolError::invalid_params(repeat_hint(e)))?;
    Ok(ToolOutcome::Json(json!(result)))
}

async fn leave_room(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let mut req = Required::new("leave_room", args);
    let room = req.string("room", &["room_id", "name", "to_room"], "id or name");
    let as_session = req.caller(host);
    req.finish()?;
    let cmd = LeaveRoom { room, as_session };
    let cell = host.client.send_command::<LeaveRoom, LeaveRoomResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(|e| ToolError::invalid_params(repeat_hint(e)))?;
    Ok(ToolOutcome::Json(json!(result)))
}

async fn ack_messages(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let mut req = Required::new("ack_messages", args);
    let message_ids: Vec<MessageId> = req
        .string_array("message_ids", &["ids", "message_id"], "array of ids")
        .into_iter()
        .map(|s| MessageId(Arc::<str>::from(s)))
        .collect();
    let as_session = req.caller(host);
    req.finish()?;
    let cmd = AckMessages {
        message_ids,
        as_session,
        phase: None,
    };
    let cell = host
        .client
        .send_command::<AckMessages, AckMessagesResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(|e| ToolError::invalid_params(repeat_hint(e)))?;
    Ok(ToolOutcome::Json(json!(result)))
}

// =============================================================================
// Definitions advertised in the MCP `tools/list` and `resources/list` replies
// =============================================================================

fn schema_object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// Build a write-tool input schema, adding a required `asSession` argument
/// under the Codex harness (where the shim has no connection identity and the
/// agent must name its own session — the id the SessionStart hook injected).
fn write_schema(is_codex: bool, mut properties: Value, required: &[&str]) -> Value {
    let mut req: Vec<String> = required.iter().map(|s| (*s).to_string()).collect();
    if is_codex {
        if let Some(obj) = properties.as_object_mut() {
            obj.insert(
                "asSession".into(),
                json!({
                    "type": "string",
                    "description": "Your session id from <marshal_session>."
                }),
            );
        }
        req.push("asSession".into());
    }
    let req_refs: Vec<&str> = req.iter().map(String::as_str).collect();
    schema_object(properties, &req_refs)
}

pub fn tools_def(is_codex: bool) -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "set_status".into(),
            description: "Set this session's free-form status text (the `current_task` field on the roster).".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "text": { "type": "string", "description": "Free-form status text. Empty string clears." }
                }),
                &["text"],
            ),
        },
        ToolDef {
            name: "send_message".into(),
            description: "Direct messages interrupt one recipient and consume transcript context. Coordinate shared-resource access, dependencies, and interference within assigned scope. Send updates only when the recipient is waiting on the fact or must change their next action. Set response_required=true only for an unresolved question or agreement needing an answer. Keep that requirement out of the body. Answers and confirmations normally require no response. Stop once answered or agreed; reopen for changed conditions or conflicts. Batch necessary details. Address by nickname, session id/prefix, or operator email. `persisted` confirms storage, not that anyone has seen it. `reaches` says how it gets there: `live`, `waiter` (an idle recipient's waiter starts a turn), `next_hook` (a busy one reads it at its next tool call or prompt) or `unknown` (follow `next_step`). `live_push: unavailable` is normal without the channels flag. Whether it was seen: marshal://messages?sent=true, `offered` then `read`.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "to":   { "type": "string", "description": "Nickname, session id/prefix, or operator email from the roster." },
                    "body": { "type": "string", "description": "Message body." },
                    "idempotency_key": { "type": "string", "description": "Only to retry a send whose reply never came: the key its error gave, with the same `to`, `body` and `response_required`." },
                    "response_required": { "type": "boolean", "default": false, "description": "Whether this message needs an answer. Normally false for answers, results, and release notices." }
                }),
                &["to", "body"],
            ),
        },
        ToolDef {
            name: "broadcast".into(),
            description: "Coordinate a shared resource or dependency with affected room members. Set response_required=true only when an answer is needed, and name the agents expected to answer. Keep that requirement out of the body. Request responses only for unresolved questions or agreements; completed notices normally require no response. Send updates only when recipients are waiting on the fact or must change their next action. In an op:, project: or ad-hoc room, members get it as they get a direct message: it wakes an idle member and shows at a busy one's next turn, so broadcast only what the room needs. A broadcast to everyone wakes no one; members see it only when they read the room. An @mention sends that peer a direct ping in its place; use one only when that peer needs to act or reply. Returns counts plus bounded failure and mention details.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "to_room": { "type": "string", "description": "Room id from marshal://rooms — `everyone`, `op:*`, `project:*`, or any ad-hoc room id." },
                    "body":    { "type": "string", "description": "Message body." },
                    "response_required": { "type": "boolean", "default": false, "description": "Whether the named recipients need to answer. Defaults to false." }
                }),
                &["to_room", "body"],
            ),
        },
        ToolDef {
            name: "join_room".into(),
            description: "Create or join an ad-hoc room. Reserved prefixes (everyone, host:, op:, project:) are blocked — those auto-rooms are managed by the daemon. Returns whether this call created the room and whether it added a new membership row.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "name":        { "type": "string", "description": "Display name; slugified into the room id (e.g. \"Frontend Redesign\" -> frontend-redesign)." },
                    "description": { "type": "string", "description": "Optional human-readable purpose." }
                }),
                &["name"],
            ),
        },
        ToolDef {
            name: "leave_room".into(),
            description: "Leave an ad-hoc room. Errors on auto-rooms (their membership is derived from your session's identity).".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "room": { "type": "string", "description": "Room id (preferred) or original name." }
                }),
                &["room"],
            ),
        },
        ToolDef {
            name: "ack_messages".into(),
            description: "Mark message ids as read for this session. Idempotent. Returns counts of newly-acked vs already-acked.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "message_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Message ids returned by marshal://messages."
                    }
                }),
                &["message_ids"],
            ),
        },
    ]
}

pub fn resources_def(is_codex: bool) -> Vec<ResourceDef> {
    // Under Codex the shim isn't told which session it serves, so the two
    // caller-relative reads take the agent's own id as a `?asSession=` query
    // param (the id from the <marshal_session> block). Claude resolves the
    // caller from its WS connection, so this note is Codex-only. roster/rooms
    // need no caller and are unaffected.
    let codex_as = if is_codex {
        " Under Codex, add `?asSession=<id>` using <marshal_session>."
    } else {
        ""
    };
    vec![
        ResourceDef {
            uri: "marshal://whoami".into(),
            name: "whoami".into(),
            description: format!("This session's id, pid, cwd, operator, and host info.{codex_as}"),
            mime_type: "application/json".into(),
        },
        ResourceDef {
            uri: "marshal://roster".into(),
            name: "roster".into(),
            description: "Every live session with its id, cwd, git branch, status, operator, host, project, and room memberships.".into(),
            mime_type: "application/json".into(),
        },
        ResourceDef {
            uri: "marshal://rooms".into(),
            name: "rooms".into(),
            description: "Every room (auto and ad-hoc) with its members.".into(),
            mime_type: "application/json".into(),
        },
        ResourceDef {
            uri: "marshal://messages".into(),
            name: "messages".into(),
            description: format!("Message history. Query params: room=ID, from=SID, to_session=SID, inbox=true, sent=true, unread=true, since=MILLIS, limit=N. Default returns the 50 most recent messages visible to you (sent, direct-recipient, or via room membership), newest first. With unread=true it reads your unread mail as a queue: oldest first, in the order it was sent, and limit keeps the oldest.{codex_as}"),
            mime_type: "application/json".into(),
        },
    ]
}

// =============================================================================
// Helpers
// =============================================================================

/// A tool's required arguments, read together so that one error names every
/// field that's missing rather than one per round trip (MUS-100). Each field
/// also answers to a few common aliases (`room` for `to_room`, `message` for
/// `body`, `current_task` for `text`), since agents guess those names often.
struct Required<'a> {
    tool: &'static str,
    args: &'a Value,
    missing: Vec<String>,
}

impl<'a> Required<'a> {
    fn new(tool: &'static str, args: &'a Value) -> Self {
        Self {
            tool,
            args,
            missing: Vec::new(),
        }
    }

    /// The first of `key` and its `aliases` that's present. A present
    /// alias wins over nothing but never over the canonical name.
    fn lookup(&self, key: &str, aliases: &[&str]) -> Option<&'a Value> {
        let args = self.args;
        std::iter::once(key)
            .chain(aliases.iter().copied())
            .find_map(|k| args.get(k).filter(|v| !v.is_null()))
    }

    fn note_missing(&mut self, key: &str, hint: &str, wrong_type: bool) {
        let mut entry = format!("`{key}`");
        match (hint.is_empty(), wrong_type) {
            (_, true) if hint.is_empty() => entry.push_str(" (must be a string)"),
            (_, true) => entry.push_str(&format!(" ({hint}; must be a string)")),
            (false, false) => entry.push_str(&format!(" ({hint})")),
            (true, false) => {}
        }
        self.missing.push(entry);
    }

    /// A required string. Missing or not a string, it's recorded and an
    /// empty string stands in until [`Self::finish`] reports it.
    fn string(&mut self, key: &str, aliases: &[&str], hint: &str) -> String {
        match self.lookup(key, aliases) {
            Some(Value::String(s)) => s.clone(),
            Some(_) => {
                self.note_missing(key, hint, true);
                String::new()
            }
            None => {
                self.note_missing(key, hint, false);
                String::new()
            }
        }
    }

    /// A required array of strings. A lone string is taken as a one-item
    /// array.
    fn string_array(&mut self, key: &str, aliases: &[&str], hint: &str) -> Vec<String> {
        match self.lookup(key, aliases) {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            Some(Value::String(s)) => vec![s.clone()],
            Some(_) => {
                self.missing.push(format!("`{key}` ({hint})"));
                Vec::new()
            }
            None => {
                self.missing.push(format!("`{key}` ({hint})"));
                Vec::new()
            }
        }
    }

    /// The session a write command acts AS. Under Codex the shim holds no
    /// connection identity, so the agent names its own session via
    /// `asSession` (the id the SessionStart hook injected in the
    /// `<marshal_session>` block); a missing one is reported with the rest.
    /// Every other harness resolves the caller from the WS connection, so
    /// this is `None`.
    fn caller(&mut self, host: &ToolHost) -> Option<SessionId> {
        if !host.is_codex {
            return None;
        }
        match as_session_arg(self.args) {
            Some(s) => Some(SessionId(Arc::from(s))),
            None => {
                self.missing
                    .push(format!("`asSession` ({AS_SESSION_HINT})"));
                None
            }
        }
    }

    /// One error naming every missing field, plus the keys that were
    /// given, so a wrong guess at a name is visible at once.
    fn finish(self) -> Result<(), ToolError> {
        if self.missing.is_empty() {
            return Ok(());
        }
        let mut msg = format!("{}: missing {}", self.tool, join_and(&self.missing));
        if let Some(obj) = self.args.as_object().filter(|o| !o.is_empty()) {
            let given: Vec<String> = obj.keys().map(|k| format!("`{k}`")).collect();
            msg.push_str(&format!("; got {}", given.join(", ")));
        }
        Err(ToolError::invalid_params(msg))
    }
}

fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

fn parse_bool(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "y")
}

fn json_resource(uri: &str, value: Value) -> ResourceContent {
    ResourceContent {
        uri: uri.to_string(),
        mime_type: "application/json".to_string(),
        text: serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
    }
}

/// Parse an MCP resource URI like `marshal://messages?inbox=true&unread=true`
/// into its path + query components. Rejects URIs without the
/// `marshal://` scheme so we don't accidentally serve resources from
/// other schemes a future host might invent.
struct ParsedUri {
    path: String,
    query: std::collections::HashMap<String, String>,
}

impl ParsedUri {
    fn parse(uri: &str) -> Result<Self, ResourceError> {
        let rest = uri
            .strip_prefix("marshal://")
            .ok_or_else(|| ResourceError {
                code: 0,
                message: format!(
                    "unsupported resource scheme in '{uri}'; marshal serves marshal:// URIs only",
                ),
                data: None,
            })?;
        let (path, query_str) = match rest.split_once('?') {
            Some((p, q)) => (p, q),
            None => (rest, ""),
        };
        let mut query = std::collections::HashMap::new();
        if !query_str.is_empty() {
            for pair in query_str.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    query.insert(url_decode(k).into_owned(), url_decode(v).into_owned());
                } else if !pair.is_empty() {
                    query.insert(url_decode(pair).into_owned(), String::new());
                }
            }
        }
        Ok(Self {
            path: path.to_string(),
            query,
        })
    }
}

/// Minimal percent-decoding good enough for our query strings (we only
/// ever produce simple ascii values, but URIs may pass through hosts
/// that re-encode special chars). Falls back to the raw string on any
/// malformed escape.
fn url_decode(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('%') && !s.contains('+') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'+' => out.push(' '),
            b'%' => {
                let h1 = bytes.next();
                let h2 = bytes.next();
                if let (Some(h1), Some(h2)) = (h1, h2)
                    && let (Some(d1), Some(d2)) =
                        ((h1 as char).to_digit(16), (h2 as char).to_digit(16))
                {
                    out.push(((d1 * 16 + d2) as u8) as char);
                } else {
                    return std::borrow::Cow::Borrowed(s);
                }
            }
            _ => out.push(b as char),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Wait for a `send_command` Cell to settle.
pub(crate) async fn await_command<R>(
    cell: Cell<Option<Result<R, String>>, CellImmutable>,
    timeout: Duration,
) -> Result<R, String>
where
    R: Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
{
    if let Some(result) = cell.get() {
        return result;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<R, String>>();
    let tx_slot = Arc::new(Mutex::new(Some(tx)));
    let tx_for_sub = Arc::clone(&tx_slot);
    let guard = cell.subscribe(move |signal| {
        if let Signal::Value(opt) = signal
            && let Some(result) = (**opt).clone()
            && let Ok(mut slot) = tx_for_sub.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(result);
        }
    });
    cell.own(guard);
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(RESPONSE_DROPPED.to_string()),
        // Not "daemon unresponsive": on 12-20 the daemon had answered in
        // 2.5 s and the reply died with a connection the Mac's sleep broke.
        Err(_) => Err(format!(
            "{TIMED_OUT} after {} ms: no reply came, and the connection may have dropped",
            timeout.as_millis()
        )),
    }
}

/// Run one tool call.
async fn dispatch_tool(
    host: &ToolHost,
    name: &str,
    args: &Value,
) -> Result<ToolOutcome, ToolError> {
    match name {
        "set_status" => set_status(host, args).await,
        "send_message" => send_message(host, args).await,
        "broadcast" => broadcast(host, args).await,
        "join_room" => join_room(host, args).await,
        "leave_room" => leave_room(host, args).await,
        "ack_messages" => ack_messages(host, args).await,
        other => Err(ToolError {
            code: METHOD_NOT_FOUND,
            message: format!("unknown tool: {other}"),
            data: None,
        }),
    }
}

/// Run `call` as this session: wait until it's registered (bound to a live
/// connection), then run it, and if the daemon still refuses it as unbound,
/// send the session again and retry once. The hold can pass on a row still
/// bound to an earlier connection for this session (one that died and the
/// sweeper hasn't cleared). A refused call stored nothing, so the retry is
/// safe (MUS-79); `what` names it in the log.
async fn as_registered<T, Fut>(
    host: &ToolHost,
    what: &str,
    call: impl Fn() -> Fut,
) -> Result<T, ToolError>
where
    Fut: std::future::Future<Output = Result<T, ToolError>>,
{
    wait_until_registered(host).await;
    let resend = || {
        log::warn!(
            "[marshal-shim] {what} was refused as unregistered; sending the session again and retrying once"
        );
        resend_session(host);
    };
    retry_once_if_unbound(call, resend, UNBOUND_RETRY_AFTER).await
}

/// Send this session's row again, from the shim's current copy.
fn resend_session(host: &ToolHost) {
    let snapshot = host.session.lock().unwrap().clone();
    crate::emit_session_set(&host.client, &snapshot, &host.session);
}

/// How long a write waits for this session to reach the roster.
const REGISTER_WAIT: Duration = Duration::from_secs(5);
const REGISTER_POLL: Duration = Duration::from_millis(100);
/// If the row hasn't landed by then, the session is sent again.
const REGISTER_RESEND_AFTER: Duration = Duration::from_secs(1);

/// Wait until this session is on the roster, bound to a connection, or
/// [`REGISTER_WAIT`] passes. Past the wait the write goes ahead anyway, and
/// the daemon's own refusal reaches the agent.
async fn wait_until_registered(host: &ToolHost) {
    let registered = || {
        let me = host.session.lock().unwrap().id.clone();
        crate::registered_on_roster(&host.sessions_cell.get(), &host.clients_cell.get(), &me)
    };
    let resend = || {
        log::warn!(
            "[marshal-shim] session not on the roster {} s after a write began; sending it again",
            REGISTER_RESEND_AFTER.as_secs()
        );
        resend_session(host);
    };
    hold_until(
        registered,
        resend,
        REGISTER_RESEND_AFTER,
        REGISTER_WAIT,
        REGISTER_POLL,
    )
    .await;
}

/// Poll `ready` until it's true or `limit` passes. Returns whether it became true.
async fn wait_for(ready: impl Fn() -> bool, limit: Duration, poll: Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if ready() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(poll).await;
    }
}

/// Wait for `ready` up to `limit`, calling `resend` once if it isn't ready by
/// `resend_after`. The registration sent on connect is fire-and-forget, and the
/// background check only re-sends after missing the row on two 5 s ticks, so a
/// lost first registration would outlast the whole wait without this.
async fn hold_until(
    ready: impl Fn() -> bool,
    resend: impl FnOnce(),
    resend_after: Duration,
    limit: Duration,
    poll: Duration,
) -> bool {
    if wait_for(&ready, resend_after, poll).await {
        return true;
    }
    resend();
    wait_for(&ready, limit.saturating_sub(resend_after), poll).await
}

/// How long a retried write waits for its re-sent registration to land. The
/// roster can't tell this connection's binding from an older one, so there's
/// nothing to poll.
const UNBOUND_RETRY_AFTER: Duration = Duration::from_millis(750);

/// Whether the daemon refused a write because this connection has no session
/// bound to it (`resolve_caller`'s refusal), which re-sending the session fixes.
/// Matched by the daemon's stable code (MAR-18). A daemon from before the code
/// sends only the text, so that is accepted until every daemon carries the
/// code; the code is what keeps a later rewording from stopping the retry.
fn is_unbound_refusal(message: &str) -> bool {
    marshal_entities::is_unregistered_refusal(message) || message.contains(LEGACY_UNREGISTERED_TEXT)
}

/// What a daemon before MAR-18 says instead of the code. Remove once no daemon
/// runs a build older than MAR-18.
const LEGACY_UNREGISTERED_TEXT: &str = "has no session on the roster";

/// Run `call`; if the daemon refused it as unbound, `resend` the session, wait
/// `settle`, and run it once more. Any other outcome is returned as it is.
async fn retry_once_if_unbound<T, Fut>(
    call: impl Fn() -> Fut,
    resend: impl FnOnce(),
    settle: Duration,
) -> Result<T, ToolError>
where
    Fut: std::future::Future<Output = Result<T, ToolError>>,
{
    match call().await {
        Err(e) if is_unbound_refusal(&e.message) => {
            resend();
            tokio::time::sleep(settle).await;
            call().await
        }
        other => other,
    }
}

#[cfg(test)]
mod resend_e2e;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_identity_metadata_comes_only_from_the_authoritative_row() {
        let mut row = (*session("canonical")).clone();
        row.agent_id = Some("agent/\"x\nopaque".into());
        let mut local = (*session("placeholder")).clone();
        local.agent_id = Some("unrelated-process".into());
        let host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/repo".into(),
            is_codex: true,
            session: Arc::new(Mutex::new(local)),
            sessions_cell: Cell::new(vec![Arc::new(row)]).lock(),
            rooms_cell: Cell::new(vec![]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
            clients_cell: Cell::new(vec![]).lock(),
        };
        for (query, expected) in [
            ("asSession=canonical", Some("agent/\"x\nopaque")),
            ("asSession=missing", None),
            ("", None),
        ] {
            let parsed = ParsedUri::parse(&format!("marshal://whoami?{query}")).unwrap();
            let resource = read_whoami(&host, "marshal://whoami", &parsed.query);
            let content: Value = serde_json::from_str(&resource.text).unwrap();
            assert_eq!(content["agent_id"].as_str(), expected);
        }
    }

    /// MAR-58: whoami and the roster show `activity_at` beside `activity`,
    /// and a session with no activity (Codex, older Claude) shows neither.
    #[test]
    fn whoami_and_roster_show_when_activity_last_changed() {
        let mut busy = (*session("busy-one")).clone();
        busy.activity = Some("busy".into());
        busy.activity_at = Some(1_794_186_070_745);
        let quiet = session("no-activity");
        let host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/repo".into(),
            is_codex: false,
            session: Arc::new(Mutex::new(busy.clone())),
            sessions_cell: Cell::new(vec![Arc::new(busy), quiet]).lock(),
            rooms_cell: Cell::new(vec![]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
            clients_cell: Cell::new(vec![]).lock(),
        };

        let parsed = ParsedUri::parse("marshal://whoami").unwrap();
        let whoami: Value =
            serde_json::from_str(&read_whoami(&host, "marshal://whoami", &parsed.query).text)
                .unwrap();
        assert_eq!(whoami["activity"], "busy");
        assert_eq!(whoami["activity_at"], 1_794_186_070_745_i64);

        let roster: Value =
            serde_json::from_str(&read_roster(&host, "marshal://roster").text).unwrap();
        let row = |id: &str| {
            roster["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["session_id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(row("busy-one")["activity"], "busy");
        assert_eq!(row("busy-one")["activity_at"], 1_794_186_070_745_i64);
        assert!(row("no-activity")["activity"].is_null());
        assert!(row("no-activity")["activity_at"].is_null());
    }

    #[test]
    fn one_error_names_every_missing_field_and_what_was_given() {
        let args = json!({"room_name": "x"});
        let mut req = Required::new("broadcast", &args);
        req.string("to_room", &["room", "room_id"], "room id");
        req.string("body", &["message", "text"], "");
        let err = req.finish().unwrap_err();
        assert_eq!(
            err.message,
            "broadcast: missing `to_room` (room id) and `body`; got `room_name`"
        );
    }

    #[test]
    fn common_aliases_stand_in_for_the_field_names() {
        let args = json!({"room": "everyone", "message": "hi"});
        let mut req = Required::new("broadcast", &args);
        assert_eq!(
            req.string("to_room", &["room", "room_id"], "room id"),
            "everyone"
        );
        assert_eq!(req.string("body", &["message", "text"], ""), "hi");
        assert!(req.finish().is_ok());

        let args = json!({"current_task": ""});
        let mut req = Required::new("set_status", &args);
        assert_eq!(req.string("text", &["current_task", "status"], ""), "");
        assert!(req.finish().is_ok(), "an empty status still clears");
    }

    #[test]
    fn the_canonical_name_wins_over_an_alias() {
        let args = json!({"body": "real", "message": "alias"});
        let mut req = Required::new("send_message", &args);
        assert_eq!(req.string("body", &["message"], ""), "real");
    }

    #[test]
    fn a_wrong_type_is_reported_with_the_missing_ones() {
        let args = json!({"to": 7});
        let mut req = Required::new("send_message", &args);
        req.string("to", &[], "session id or nickname");
        req.string("body", &["message"], "");
        let err = req.finish().unwrap_err();
        assert_eq!(
            err.message,
            "send_message: missing `to` (session id or nickname; must be a string) and `body`; got `to`"
        );
    }

    fn host_for(is_codex: bool) -> ToolHost {
        ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/repo".into(),
            is_codex,
            session: Arc::new(Mutex::new((*session("me")).clone())),
            sessions_cell: Cell::new(vec![]).lock(),
            rooms_cell: Cell::new(vec![]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
            clients_cell: Cell::new(vec![]).lock(),
        }
    }

    #[test]
    fn a_codex_call_without_as_session_names_it_with_the_rest() {
        let args = json!({"to": "peer"});
        let mut req = Required::new("send_message", &args);
        req.string("to", &[], "session id or nickname");
        req.string("body", &["message", "text"], "");
        assert_eq!(req.caller(&host_for(true)), None);
        let err = req.finish().unwrap_err();
        assert_eq!(
            err.message,
            format!("send_message: missing `body` and `asSession` ({AS_SESSION_HINT}); got `to`")
        );

        let args = json!({"to": "peer", "body": "hi", "as_session": "abc"});
        let mut req = Required::new("send_message", &args);
        req.string("to", &[], "");
        req.string("body", &[], "");
        assert_eq!(
            req.caller(&host_for(true)),
            Some(SessionId(Arc::from("abc")))
        );
        assert!(req.finish().is_ok());
    }

    #[test]
    fn a_call_outside_codex_needs_no_as_session() {
        let args = json!({"text": "busy"});
        let mut req = Required::new("set_status", &args);
        req.string("text", &[], "");
        assert_eq!(req.caller(&host_for(false)), None);
        assert!(req.finish().is_ok());
    }

    #[test]
    fn ack_ids_take_an_array_or_one_string() {
        let args = json!({"message_id": "m1"});
        let mut req = Required::new("ack_messages", &args);
        assert_eq!(
            req.string_array("message_ids", &["ids", "message_id"], "array of ids"),
            vec!["m1"]
        );
        assert!(req.finish().is_ok());
        let err = Required::new("ack_messages", &json!({})).finish();
        assert!(err.is_ok(), "nothing asked, nothing missing");
    }

    #[test]
    fn response_requirement_defaults_and_rejects_non_booleans() {
        assert!(!response_required(&json!({})).unwrap());
        assert!(response_required(&json!({"response_required": true})).unwrap());
        assert!(!response_required(&json!({"response_required": false})).unwrap());
        assert!(response_required(&json!({"response_required": "true"})).is_err());
    }

    use marshal_entities::{
        DeliveredRecipient, FailedRecipient, LivePushStatus, SessionNickname, SessionNicknameId,
        WakeStatus,
    };

    pub(super) fn session(id: &str) -> Arc<Session> {
        Arc::new(Session {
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
    }

    /// MAR-166: a lost reply is a timeout or a dropped handler; a refusal is
    /// an answer.
    #[test]
    fn a_lost_reply_is_told_from_a_refusal() {
        let timeout = format!("{TIMED_OUT} after 10000 ms: no reply came");
        assert!(reply_lost(&timeout));
        assert!(reply_lost(RESPONSE_DROPPED));
        assert!(!reply_lost("no such session"));
        assert!(!reply_lost(&marshal_entities::unregistered_refusal("abc")));
    }

    /// MAR-166: "result unknown" names the key and how to check, never blames
    /// the daemon, and is never mistaken for an unbound refusal, which would
    /// make `as_registered` run the send again under a new key.
    #[test]
    fn result_unknown_names_the_key_and_is_not_an_unbound_refusal() {
        let text = result_unknown(
            "command timed out after 10000 ms: no reply came",
            "nor to one resend",
            "k1",
        );
        assert!(
            text.starts_with("result unknown: it may already have been sent"),
            "{text}"
        );
        assert!(text.contains("idempotency_key `k1`"), "{text}");
        assert!(text.contains("can't make a second copy"), "{text}");
        assert!(!text.contains("unresponsive"), "{text}");
        assert!(!is_unbound_refusal(&text), "{text}");
    }

    /// MAR-166: a broadcast has no key, so a lost reply says a resend can
    /// duplicate and where to look; the state-setting writes say repeating is
    /// safe. A refusal passes through as it is.
    #[test]
    fn the_unkeyed_writes_say_what_a_repeat_would_do() {
        let lost = format!("{TIMED_OUT} after 10000 ms: no reply came");
        let b = broadcast_hint(lost.clone(), "team");
        assert!(b.starts_with("result unknown"), "{b}");
        assert!(b.contains("second copy"), "{b}");
        assert!(b.contains("marshal://messages?room=team&sent=true"), "{b}");
        assert_eq!(
            broadcast_hint("no such room".into(), "team"),
            "no such room"
        );
        let r = repeat_hint(lost);
        assert!(r.contains("repeating it is safe"), "{r}");
        assert_eq!(repeat_hint("not a member".into()), "not a member");
    }

    /// MAR-166: the wait for the next connection ends as soon as one comes up
    /// after being seen down, and otherwise at its limit, saying whether the
    /// shim is connected then.
    #[tokio::test]
    async fn the_wait_for_the_next_connection_is_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let poll = Duration::from_millis(5);
        let limit = Duration::from_millis(300);

        // Up (the old, dead one), down, then up again: a new connection.
        let calls = AtomicUsize::new(0);
        let wait = wait_for_next_connection(
            || !matches!(calls.fetch_add(1, Ordering::SeqCst), 1..=3),
            || false,
            limit,
            poll,
        )
        .await;
        assert!(wait.new_connection && wait.connected, "{wait:?}");
        assert!(wait.waited < limit, "{wait:?}");

        // Up throughout: resent on it at the limit.
        let wait = wait_for_next_connection(|| true, || false, limit, poll).await;
        assert!(!wait.new_connection && wait.connected, "{wait:?}");
        assert!(wait.waited >= limit, "{wait:?}");

        // Down throughout: not resent.
        let wait = wait_for_next_connection(|| false, || false, limit, poll).await;
        assert!(!wait.new_connection && !wait.connected, "{wait:?}");
        assert_eq!(wait.limit, limit);

        // MAR-167: down and up again before the wait, or between two polls:
        // a new connection at once.
        let wait = wait_for_next_connection(|| true, || true, limit, poll).await;
        assert!(wait.new_connection && wait.connected, "{wait:?}");
        assert!(wait.waited < poll, "{wait:?}");
    }

    #[test]
    fn visible_nickname_pins_the_roster_session_id() {
        let sessions = vec![session("stale-daemon-target"), session("visible-target")];
        let nicknames = vec![
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("stale-daemon-target")),
                nickname: "arctic-oryx".into(),
            }),
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("visible-target")),
                nickname: "coastal-iguana".into(),
            }),
        ];

        assert_eq!(
            resolve_visible_nickname(&sessions, &nicknames, "coastal-iguana").unwrap(),
            Some(SessionId(Arc::from("visible-target")))
        );
        assert_eq!(
            resolve_visible_nickname(&sessions, &nicknames, "max@lucid.rocks").unwrap(),
            None,
            "operator tokens must remain server-resolved"
        );
    }

    #[test]
    fn ambiguous_visible_nickname_refuses_to_route() {
        let sessions = vec![session("one"), session("two")];
        let nicknames = vec![
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("one")),
                nickname: "same-handle".into(),
            }),
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("two")),
                nickname: "same-handle".into(),
            }),
        ];

        let error = resolve_visible_nickname(&sessions, &nicknames, "same-handle").unwrap_err();
        assert!(error.contains("ambiguous"));
    }

    fn result(
        live_push: LivePushStatus,
        wake: WakeStatus,
        delivered_live: bool,
    ) -> SendMessageResult {
        SendMessageResult {
            message_id: MessageId(Arc::from("message-1")),
            to_session_id: SessionId(Arc::from("recipient-1")),
            sent_at: 123,
            live_push,
            wake,
            delivered_live,
            recipient_heard_at: None,
            recipient_usage_limited_at: None,
            recipient_usage_limited_until: None,
        }
    }

    #[test]
    fn the_first_inbox_only_send_explains_itself_once() {
        let explained = std::sync::atomic::AtomicBool::new(false);
        let send = |live_push| {
            let mut out = send_message_output(&result(live_push, WakeStatus::Unobserved, false));
            explain_inbox_delivery_once(&mut out, live_push, &explained);
            out
        };
        assert!(send(LivePushStatus::Delivered).get("note").is_none());
        let first = send(LivePushStatus::Unavailable);
        let note = first["note"].as_str().expect("the first one explains");
        assert!(note.contains("next tool call"), "{note}");
        assert!(note.contains("is normal"), "{note}");
        assert!(
            send(LivePushStatus::Unavailable).get("note").is_none(),
            "only once"
        );
    }

    #[test]
    fn inbox_send_does_not_claim_wake_failure_or_future_delivery() {
        let output = send_message_output(&result(
            LivePushStatus::Unavailable,
            WakeStatus::Unobserved,
            false,
        ));

        assert_eq!(output["persisted"], true);
        assert_eq!(output["live_push"], "unavailable");
        assert_eq!(output["wake"], "unobserved");
        assert_eq!(output["delivered_live"], false);
        assert!(output.get("note").is_none());
    }

    /// MAR-165: a send to a session parked on its usage limit says so, even
    /// when a waiter holds for it or a live push landed, with the reset time
    /// in the sender's clock when it's known.
    #[test]
    fn a_send_to_a_limited_session_says_nothing_reaches_it_until_it_runs() {
        use chrono::TimeZone;
        let mut r = result(LivePushStatus::Delivered, WakeStatus::Expected, true);
        r.recipient_usage_limited_at = Some(1);
        let until = chrono::Local::now() + chrono::Duration::hours(1);
        r.recipient_usage_limited_until = Some(until.timestamp_millis());
        let out = send_message_output(&r);
        assert_eq!(out["reaches"], "limited");
        assert_eq!(out["limited_until"], until.timestamp_millis());
        let step = out["next_step"].as_str().expect("says what happens");
        assert!(
            step.contains("usage limit") && step.contains("Don't resend"),
            "{step}"
        );
        let clock = chrono::Local
            .timestamp_millis_opt(until.timestamp_millis())
            .unwrap()
            .format("%H:%M")
            .to_string();
        assert!(step.contains(&clock), "{step}");
        // Without a reset time, no "until".
        r.recipient_usage_limited_until = None;
        let out = send_message_output(&r);
        assert_eq!(out["reaches"], "limited");
        assert!(out.get("limited_until").is_none());
        let step = out["next_step"].as_str().unwrap();
        assert!(step.contains("its usage limit: nothing arrives"), "{step}");
    }

    /// MAR-165: once the reset has passed and the session is still marked,
    /// it hasn't run since, and only its operator's prompt runs it: the send
    /// says so, with `past_reset`. A minute before, it's the reset it waits for.
    #[test]
    fn a_limit_whose_reset_has_passed_says_only_the_operator_runs_it() {
        let now = chrono::Local::now();
        let minute = chrono::Duration::minutes(1);
        let fields = |until: chrono::DateTime<chrono::Local>| {
            let mut out = json!({});
            limited_output(&mut out, Some(until.timestamp_millis()), now);
            out
        };

        let before = fields(now + minute);
        assert!(before.get("past_reset").is_none(), "{before}");
        let step = before["next_step"].as_str().unwrap();
        assert!(
            step.contains("nothing arrives until its usage resets"),
            "{step}"
        );

        let after = fields(now - minute);
        assert_eq!(after["past_reset"], true, "{after}");
        assert_eq!(after["limited_until"], (now - minute).timestamp_millis());
        let step = after["next_step"].as_str().unwrap();
        assert!(step.contains("hasn't run since"), "{step}");
        assert!(step.contains("but its operator's prompt"), "{step}");
        assert!(!step.contains("until its usage resets"), "{step}");
        assert!(step.contains("Don't resend"), "{step}");

        // No reset time: never past it.
        let mut unknown = json!({});
        limited_output(&mut unknown, None, now);
        assert!(unknown.get("past_reset").is_none(), "{unknown}");
    }

    /// MAR-149: a send says which path brings the message, never that it was
    /// delivered, and says what to do when no path is known.
    #[test]
    fn a_send_says_how_the_message_reaches_its_recipient() {
        let with_heard = |live, wake, heard: Option<i64>| {
            let mut r = result(live, wake, live == LivePushStatus::Delivered);
            r.sent_at = 1_000_000_000;
            r.recipient_heard_at = heard.map(|ago| r.sent_at - ago);
            send_message_output(&r)
        };
        let live = with_heard(LivePushStatus::Delivered, WakeStatus::NotNeeded, None);
        assert_eq!(live["reaches"], "live");
        let waiter = with_heard(
            LivePushStatus::Unavailable,
            WakeStatus::Expected,
            Some(3_600_000),
        );
        assert_eq!(waiter["reaches"], "waiter");
        let busy = with_heard(
            LivePushStatus::Unavailable,
            WakeStatus::Unobserved,
            Some(42_000),
        );
        assert_eq!(busy["reaches"], "next_hook");
        assert_eq!(busy["recipient_heard_secs_ago"], 42);
        assert!(busy.get("next_step").is_none());
        for quiet in [None, Some(NEXT_HOOK_WITHIN_MS + 1)] {
            let out = with_heard(LivePushStatus::Unavailable, WakeStatus::Unobserved, quiet);
            assert_eq!(out["reaches"], "unknown", "{quiet:?}");
            let step = out["next_step"].as_str().expect("says what to do");
            assert!(
                step.contains("tell your") && step.contains("Don't resend"),
                "{step}"
            );
        }
        for out in [live, waiter, busy] {
            assert!(
                out.get("delivered").is_none() && out.get("delivery").is_none(),
                "{out}"
            );
            assert!(out.get("seen").is_none(), "{out}");
        }
    }

    /// MAR-149: a result from a daemon before it, with no heard time, still
    /// parses, and a result with one parses on a shim that doesn't know it.
    #[test]
    fn a_send_result_parses_across_versions() {
        let old = json!({"messageId": "m", "toSessionId": "s", "sentAt": 1, "livePush": "unavailable", "wake": "unobserved", "deliveredLive": false});
        let parsed: SendMessageResult = serde_json::from_value(old).unwrap();
        assert_eq!(parsed.recipient_heard_at, None);
        let new = serde_json::to_value(SendMessageResult {
            recipient_heard_at: Some(7),
            ..parsed
        })
        .unwrap();
        assert_eq!(new["recipientHeardAt"], 7);
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        struct BeforeMar149 {
            message_id: String,
            to_session_id: String,
            sent_at: i64,
            delivered_live: bool,
        }
        serde_json::from_value::<BeforeMar149>(new).expect("an older shim ignores the new field");
    }

    #[test]
    fn live_send_reports_wake_as_not_needed() {
        let output = send_message_output(&result(
            LivePushStatus::Delivered,
            WakeStatus::NotNeeded,
            true,
        ));

        assert_eq!(output["persisted"], true);
        assert_eq!(output["live_push"], "delivered");
        assert_eq!(output["wake"], "not_needed");
        assert_eq!(output["delivered_live"], true);
    }

    #[test]
    fn broadcast_output_bounds_recipient_details() {
        let delivered = (0..15)
            .map(|index| DeliveredRecipient {
                session_id: SessionId(Arc::from(format!("delivered-{index}"))),
            })
            .collect();
        let failed = (0..15)
            .map(|index| FailedRecipient {
                session_id: SessionId(Arc::from(format!("failed-{index}"))),
                reason: "gone".into(),
            })
            .collect();
        let mentioned = (0..15)
            .map(|index| SessionId(Arc::from(format!("mentioned-{index}"))))
            .collect();
        let output = broadcast_message_output(&BroadcastMessageResult {
            message_id: MessageId(Arc::from("message-1")),
            to_room_id: RoomId(Arc::from("everyone")),
            to_room_name: "Everyone".into(),
            sent_at: 123,
            total: 30,
            delivered,
            failed,
            mentioned,
        });

        assert_eq!(output["members"], 15);
        assert!(output.get("delivered_count").is_none());
        assert!(output["reaches"].as_str().unwrap().contains("ambient"));
        assert_eq!(output["failed_count"], 15);
        assert_eq!(output["failed"].as_array().unwrap().len(), 10);
        assert_eq!(output["failed_omitted"], 5);
        assert_eq!(output["mentioned_count"], 15);
        assert_eq!(output["mentioned"].as_array().unwrap().len(), 10);
        assert_eq!(output["mentioned_omitted"], 5);
        assert!(output.get("delivered").is_none());
    }
    #[tokio::test]
    async fn an_early_write_waits_for_registration_then_goes_ahead() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let polls = AtomicUsize::new(0);
        // Registered on the third look.
        let ready = wait_for(
            || polls.fetch_add(1, Ordering::SeqCst) >= 2,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(ready);
        assert_eq!(polls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_early_write_waits_only_so_long() {
        let started = std::time::Instant::now();
        let ready = wait_for(
            || false,
            std::time::Duration::from_millis(150),
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(
            !ready,
            "it gives up, and the daemon's own error reaches the agent"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_session_still_missing_after_a_while_is_sent_again_once() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let ms = std::time::Duration::from_millis;
        // The first SET was lost: the row only lands once the session is resent.
        let resent = AtomicBool::new(false);
        let resends = AtomicUsize::new(0);
        let ready = hold_until(
            || resent.load(Ordering::SeqCst),
            || {
                resends.fetch_add(1, Ordering::SeqCst);
                resent.store(true, Ordering::SeqCst);
            },
            ms(50),
            ms(2000),
            ms(10),
        )
        .await;
        assert!(ready);
        assert_eq!(resends.load(Ordering::SeqCst), 1);

        // Already registered: nothing is resent.
        let resends = AtomicUsize::new(0);
        let ready = hold_until(
            || true,
            || {
                resends.fetch_add(1, Ordering::SeqCst);
            },
            ms(50),
            ms(2000),
            ms(10),
        )
        .await;
        assert!(ready);
        assert_eq!(resends.load(Ordering::SeqCst), 0);

        // Never registered: resent once, then it gives up at the limit.
        let resends = AtomicUsize::new(0);
        let started = std::time::Instant::now();
        let ready = hold_until(
            || false,
            || {
                resends.fetch_add(1, Ordering::SeqCst);
            },
            ms(50),
            ms(200),
            ms(10),
        )
        .await;
        assert!(!ready);
        assert_eq!(resends.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn only_the_unbound_refusal_is_retried() {
        // The daemon's own refusal, built by the function it uses (MAR-18).
        assert!(is_unbound_refusal(&marshal_entities::unregistered_refusal(
            "abc"
        )));
        // The code alone is enough, whatever the wording after it.
        assert!(is_unbound_refusal(&format!(
            "{} reworded in some later release",
            marshal_entities::UNREGISTERED_CODE
        )));
        // A daemon from before the code.
        assert!(is_unbound_refusal(
            "caller (client abc) has no session on the roster — re-SET your Session and retry"
        ));
        for other in [
            "no session matches 'x' (by id, nickname, operator, or id-prefix) — check marshal://roster",
            "no recipient: `to` is empty; name a session by nickname, id or operator email (see marshal://roster)",
            "command timed out after 15000 ms: no reply came, and the connection may have dropped",
        ] {
            assert!(!is_unbound_refusal(other), "{other}");
        }
    }

    #[tokio::test]
    async fn an_unbound_refusal_resends_and_retries_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let refused = |m: &str| ToolError::invalid_params(m.to_string());
        let unbound =
            "caller (client c) has no session on the roster — re-SET your Session and retry";
        let settle = std::time::Duration::from_millis(5);

        // Refused as unbound, then fine after the re-SET: one resend, two calls.
        let (calls, resends) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let out = retry_once_if_unbound(
            || async {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(refused(unbound))
                } else {
                    Ok(7)
                }
            },
            || {
                resends.fetch_add(1, Ordering::SeqCst);
            },
            settle,
        )
        .await;
        assert_eq!(out.unwrap(), 7);
        assert_eq!((calls.into_inner(), resends.into_inner()), (2, 1));

        // Refused as unbound twice: retried only once, and the second refusal
        // is what the agent sees.
        let (calls, resends) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let out: Result<(), _> = retry_once_if_unbound(
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(refused(unbound))
            },
            || {
                resends.fetch_add(1, Ordering::SeqCst);
            },
            settle,
        )
        .await;
        assert!(is_unbound_refusal(&out.unwrap_err().message));
        assert_eq!((calls.into_inner(), resends.into_inner()), (2, 1));

        // Any other refusal, or success, isn't retried.
        for succeeds in [false, true] {
            let (calls, resends) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let _ = retry_once_if_unbound(
                || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if succeeds {
                        Ok(1)
                    } else {
                        Err(refused("no session matches 'x'"))
                    }
                },
                || {
                    resends.fetch_add(1, Ordering::SeqCst);
                },
                settle,
            )
            .await;
            assert_eq!((calls.into_inner(), resends.into_inner()), (1, 0));
        }
    }

    // MAR-43 pinned the daemon's wording here until the refusal had a code.
    // MAR-18 gave it one: the daemon builds its refusal with
    // `unregistered_refusal`, and the retry matches the code that starts it.
    #[test]
    fn the_daemons_unbound_refusal_is_the_one_retried() {
        let refusal = marshal_entities::unregistered_refusal("client-1");
        assert!(refusal.starts_with(marshal_entities::UNREGISTERED_CODE));
        assert!(is_unbound_refusal(&refusal));
    }
}
