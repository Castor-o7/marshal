//! `marshal-shim codex-hook <session-start|session-end|prompt-submit|pre-tool-use|post-tool-use> [base-url]`
//! — the Codex hook bridge, as a shim subcommand.
//!
//! Codex invokes this from `[hooks]` in `~/.codex/config.toml`. It reads Codex's
//! hook JSON on stdin, forwards `session_id` + `cwd` to the marshal daemon's
//! `/hook/*` endpoint, and emits the daemon's `<marshal_session>` /
//! `<marshal_inbox>` block as `additionalContext` so Codex injects it into the
//! model's turn. SessionStart surfaces the identity block; UserPromptSubmit AND
//! the two tool-use events surface the inbox — the tool-use events let an
//! actively-working agent pick up peer messages between tool calls, the closest
//! Codex gets to live delivery (it has no server→model push).
//!
//! Living as a SUBCOMMAND of the shim binary (rather than a shell script) makes
//! the integration cross-platform: the same `marshal-shim` / `marshal-shim.exe`
//! Codex already runs as its MCP server is also its hook handler, on Windows,
//! macOS, and Linux, with NO bash / jq / curl dependency. It dispatches BEFORE
//! the tokio runtime (like `--check` / `statusline`): one small blocking HTTP
//! POST, no async, no WebSocket.
//!
//! `marshal-shim claude-hook <session-start|prompt-submit|post-tool-use>` runs
//! the same bridge for Claude Code (see [`Harness`]), so Claude sessions get the
//! inbox without the live-channel launch flag.
//!
//! Best-effort by design: any failure prints nothing and returns, so marshal
//! can never block or break a Codex or Claude turn.

use std::io::{Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::link::{PostFailure, Reply};

/// The daemon's default WebSocket port. Since MAR-122 its front serves the
/// hooks too, so a hook goes to the daemon address's own port.
const DAEMON_PORT: u16 = 6155;
/// The hook listener's own port: where a daemon from before MAR-122 serves
/// its hooks, and where a TLS proxy's daemon serves them.
const HOOK_PORT: u16 = 6156;
const TIMEOUT: Duration = Duration::from_secs(3);

/// Which agent harness invoked the hook. Both send the same hook JSON and read
/// the same `hookSpecificOutput.additionalContext`; they differ in the
/// `harness=` the daemon sees (it words the `<marshal_session>` block per
/// harness) and in how long a request may take.
#[derive(Clone, Copy)]
pub enum Harness {
    Codex,
    /// Claude Code, via `marshal-shim claude-hook`. Its `PostToolUse` hook runs
    /// after every tool call, so a slow daemon must not stall each one for the
    /// Codex budget.
    Claude,
}

impl Harness {
    fn name(self) -> &'static str {
        match self {
            Harness::Codex => "codex",
            Harness::Claude => "claude",
        }
    }

    fn timeout(self) -> Duration {
        match self {
            Harness::Codex => TIMEOUT,
            Harness::Claude => Duration::from_secs(2),
        }
    }
}

/// `ep` is `session-start` or `prompt-submit`; `base_override` is an optional
/// explicit `http://host:port` (the deploy role passes it so the hook doesn't
/// depend on env the Codex hook process may not inherit).
pub fn run(ep: &str, base_override: Option<&str>) {
    run_for(Harness::Codex, ep, base_override);
}

/// `&identity=<MARSHAL_IDENTITY>` when it's set, for the daemon to match a
/// restarted session on (MUS-3): a role such as `watchman`, or `none` to opt
/// out. Empty when unset, and then the daemon infers it from the cwd.
pub(crate) fn identity_q() -> String {
    match std::env::var("MARSHAL_IDENTITY") {
        Ok(v) if !v.trim().is_empty() => format!("&identity={}", url_q(v.trim())),
        _ => String::new(),
    }
}

/// Shared hook body for both harnesses.
pub fn run_for(harness: Harness, ep: &str, base_override: Option<&str>) {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let v: serde_json::Value =
        serde_json::from_str(input.trim()).unwrap_or(serde_json::Value::Null);
    let sid = v.get("session_id").and_then(|s| s.as_str()).unwrap_or("");
    if sid.is_empty() {
        return; // no session → nothing to surface
    }
    let cwd = v.get("cwd").and_then(|s| s.as_str()).unwrap_or("");

    let base = resolve_base(base_override);
    if matches!(harness, Harness::Claude) {
        let _ = confirm_seen(&base, sid, transcript_path(&v).as_deref());
    }
    let host = short_host();
    let op = operator();
    // Map the hook entry point to (daemon endpoint, Codex hook-event name). The
    // tool-use entry points reuse the prompt-submit INBOX endpoint so an
    // actively-working agent surfaces peer messages at tool boundaries — not only
    // on a user prompt (Codex has no server→model push; hooks are the only inbound).
    let (endpoint, event) = match ep {
        "session-start" => ("session-start", "SessionStart"),
        "session-end" => ("session-end", "SessionEnd"),
        "prompt-submit" => ("prompt-submit", "UserPromptSubmit"),
        "pre-tool-use" => ("prompt-submit", "PreToolUse"),
        "post-tool-use" => ("prompt-submit", "PostToolUse"),
        _ => ("prompt-submit", "UserPromptSubmit"),
    };
    let body = registration_body(sid, cwd, agent_id_from_env().as_deref());
    // `ack=client`: the daemon marks the mail read only when this hook says it
    // has printed it, so a reply lost on the way (a hook killed at its timeout,
    // a dropped proxy hop) leaves the mail unread.
    let path = format!(
        "/hook/{endpoint}?host={}&operator={}&harness={}&ack=client{}",
        url_q(&host),
        url_q(&op),
        harness.name(),
        identity_q()
    );

    let deadline = Instant::now() + harness.timeout();
    let reply = match http_post_why(&base, &path, &body, deadline) {
        Ok(reply) => reply,
        // A refusal by a daemon that checks tokens (MAR-81) is the operator's
        // to fix, so it's said here, once per hook; these hooks run before
        // logging starts and don't loop. (The waiter has its own
        // once-per-cause rule for this.)
        Err(failure @ PostFailure::Status(401 | 403)) => {
            eprintln!("marshal-shim: {failure}");
            return;
        }
        Err(_) => return,
    };
    let resp = reply.body.trim_end_matches(['\n', '\r', ' ']);
    if resp.is_empty() {
        return;
    }
    {
        let out = serde_json::json!({
            "hookSpecificOutput": { "hookEventName": event, "additionalContext": resp }
        });
        let mut stdout = std::io::stdout().lock();
        if writeln!(stdout, "{out}")
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return; // not handed on: leave it unacked, to be offered again
        }
    }
    // Only now has the mail been handed on. A lost ack means it comes again
    // once the lease lapses, which beats losing it.
    if !reply.ack_ids.is_empty() {
        let ack =
            serde_json::json!({ "session_id": sid, "message_ids": reply.ack_ids }).to_string();
        let _ = http_post_why(&base, "/hook/ack", &ack, deadline);
    }
}

/// `marshal-shim watch <session_id> [base-url]` — the live inbox for Claude
/// Code without the channels flag. Run under Claude's Monitor tool: it
/// long-polls the daemon's `/hook/wait` and prints each `<marshal_inbox>` block
/// it gets, and every line it prints becomes a Monitor event, which wakes an
/// idle session. Runs until killed (the Monitor's expiry); a daemon that can't
/// be reached is retried, never fatal.
///
/// With `once` it exits after the first delivery instead, for running as a
/// background Bash command: that has no 30-minute limit and costs no model
/// turns while idle, and its exit is what wakes the session. Nothing bounds its
/// lifetime, so it also exits between polls once its parent is gone, rather
/// than taking mail for a session that has closed.
pub fn watch(session_id: &str, base_override: Option<&str>, once: bool) {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    wait_for_mail(
        session_id,
        &cwd,
        &|| resolve_base(base_override),
        if once {
            Waiter::WatchOnce
        } else {
            Waiter::Watch
        },
        parent_pid(),
        None,
        |resp| write_watch_events(&mut std::io::stdout().lock(), resp),
    );
}

/// `marshal-shim claude-hook wait` — the flag-free wake for Claude Code, run as
/// an `asyncRewake` hook on SessionStart and Stop. It holds a `/hook/wait`
/// long-poll and, when mail arrives, prints it to stderr and exits 2, which
/// starts a turn even in a session nobody has typed to. Stop runs it again, so
/// no agent has to keep anything armed. Stop fires every turn, so a per-session
/// lock keeps it to one waiter; the lock is released whenever the process ends.
pub fn wait_hook(base_override: Option<&str>) {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let v: serde_json::Value =
        serde_json::from_str(input.trim()).unwrap_or(serde_json::Value::Null);
    let sid = v.get("session_id").and_then(|s| s.as_str()).unwrap_or("");
    if sid.is_empty() {
        return;
    }
    let cwd = v.get("cwd").and_then(|s| s.as_str()).unwrap_or("");
    // Stop runs only for a turn the API answered, so a usage limit has
    // lifted (MAR-165). Said before the lock, since a waiter may already
    // hold it. A daemon before MAR-165 answers 404, which changes nothing.
    if v.get("hook_event_name").and_then(|e| e.as_str()) == Some("Stop") {
        let body = serde_json::json!({ "session_id": sid }).to_string();
        let _ = http_post_why(
            &resolve_base(base_override),
            "/hook/turn-ended",
            &body,
            Instant::now() + TURN_ENDED_WAIT,
        );
    }
    let parent = parent_pid();
    let deadline = Instant::now() + lock_wait();
    let Some(_lock) = acquire_waiter_lock(sid, deadline, parent) else {
        return;
    };
    let transcript = transcript_path(&v);
    let base = resolve_base(base_override);
    let unseen = confirm_seen(&base, sid, transcript.as_deref());
    // A new process for this session: anything still offered and not in its
    // transcript was lost with the old one (MAR-82). Only a SessionStart for a
    // new process counts: Claude Code also fires SessionStart for `compact`
    // and `clear` in the same process, where a held rewake still lands at the
    // turn's end, and withdrawing it then would show it twice.
    let new_process = v.get("hook_event_name").and_then(|e| e.as_str()) == Some("SessionStart")
        && matches!(
            v.get("source").and_then(|s| s.as_str()),
            Some("startup" | "resume")
        );
    if new_process {
        withdraw(&base, sid, &unseen);
    }
    let delivered = wait_for_mail(
        sid,
        cwd,
        &|| resolve_base(base_override),
        Waiter::Hook,
        parent,
        transcript.as_deref(),
        |resp| {
            let mut out = std::io::stderr().lock();
            writeln!(out, "{resp}").and_then(|()| out.flush())
        },
    );
    if delivered {
        std::process::exit(2);
    }
    // Not delivering: what went wrong can go to stderr now, where it shows in
    // Claude's hook log and not to the agent.
    for line in HELD_DIAGNOSTICS
        .lock()
        .map(|mut d| std::mem::take(&mut *d))
        .unwrap_or_default()
    {
        eprintln!("{line}");
    }
}

/// How long a Stop-started waiter spends telling the daemon the turn ended.
const TURN_ENDED_WAIT: Duration = Duration::from_secs(2);

/// How much of the hook's error message goes to the daemon.
const STOP_FAILURE_MESSAGE_CHARS: usize = 500;

/// `marshal-shim claude-hook stop-failure` (MAR-165): Claude Code's
/// `StopFailure` hook, which runs instead of Stop when a turn ends on an API
/// error. On `rate_limit` the session is parked on its usage limit: Stop
/// didn't run, so no waiter is armed, and a wake that arrives is queued and
/// not run. Tell the daemon, with the reset time when the message names one
/// in this machine's time zone, so sends say so and the waiter holds the
/// session's mail. Any other error, or no session, is left alone.
///
/// The input has the common fields plus `error`, `error_details` and
/// `last_assistant_message`, "the API error string itself" (Claude Code's
/// hooks reference). The transcripts' rate-limit lines read "You've hit your
/// weekly limit · resets Dec 20, 8am (America/New_York)"; the daemon logs
/// what actually arrives.
pub fn stop_failure_hook(base_override: Option<&str>) {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let v: serde_json::Value =
        serde_json::from_str(input.trim()).unwrap_or(serde_json::Value::Null);
    let Some(mut body) = stop_failure_body(&v, chrono::Local::now(), local_zone().as_deref())
    else {
        return;
    };
    // The transcript's own error record says exactly when the limit resets;
    // prefer it to the time read from the message.
    if let Some(at) = transcript_path(&v)
        .as_deref()
        .and_then(transcript_tail)
        .and_then(|tail| reset_from_transcript(&tail))
    {
        body["until"] = serde_json::json!(at);
    }
    let base = resolve_base(base_override);
    let deadline = Instant::now() + Harness::Claude.timeout();
    if let Err(failure @ PostFailure::Status(401 | 403)) =
        http_post_why(&base, "/hook/stop-failure", &body.to_string(), deadline)
    {
        eprintln!("marshal-shim: {failure}");
    }
}

/// What `stop-failure` sends the daemon for this hook input, or `None` when
/// there's nothing to say: no session, or an error other than a rate limit.
pub(crate) fn stop_failure_body<Tz: chrono::TimeZone>(
    v: &serde_json::Value,
    now: chrono::DateTime<Tz>,
    zone: Option<&str>,
) -> Option<serde_json::Value> {
    let field = |name: &str| v.get(name).and_then(|s| s.as_str()).unwrap_or("");
    let sid = field("session_id");
    if sid.is_empty() || field("error") != "rate_limit" {
        return None;
    }
    let message: String = field("last_assistant_message")
        .chars()
        .take(STOP_FAILURE_MESSAGE_CHARS)
        .collect();
    let until = [message.as_str(), field("error_details")]
        .into_iter()
        .find_map(|text| reset_time(text, now.clone(), zone?));
    Some(serde_json::json!({
        "session_id": sid,
        "error": "rate_limit",
        "error_details": field("error_details"),
        "last_assistant_message": message,
        "until": until,
    }))
}

/// How much of the transcript's end `stop-failure` reads for the error record.
const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;

/// The last [`TRANSCRIPT_TAIL_BYTES`] of a transcript, cut to whole lines.
fn transcript_tail(path: &std::path::Path) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TRANSCRIPT_TAIL_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let start = if len > TRANSCRIPT_TAIL_BYTES {
        text.find('\n').map_or(text.len(), |i| i + 1)
    } else {
        0
    };
    Some(text[start..].to_string())
}

/// When the usage limit resets, from the transcript's last rate-limit error
/// record, as epoch millis. Claude Code 2.1.348 writes the limit's reply as an
/// assistant line with `"isApiErrorMessage": true`, `"error": "rate_limit"`,
/// and the reset in `apiErrorParams.rate_limit_info.resetsAt` and
/// `quotaLimits.resetsAt`, epoch seconds (read from three limit-stopped
/// transcripts on Murph, 12-18).
pub(crate) fn reset_from_transcript(tail: &str) -> Option<i64> {
    let record = tail
        .lines()
        .rev()
        .filter(|line| line.contains("\"isApiErrorMessage\""))
        .find_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            (v["isApiErrorMessage"] == true && v["error"] == "rate_limit").then_some(v)
        })?;
    let seconds = record
        .pointer("/apiErrorParams/rate_limit_info/resetsAt")
        .or_else(|| record.pointer("/quotaLimits/resetsAt"))
        .and_then(serde_json::Value::as_i64)?;
    seconds.checked_mul(1000)
}

/// This machine's IANA time zone, such as `America/New_York`.
fn local_zone() -> Option<String> {
    iana_time_zone::get_timezone().ok()
}

/// When a usage limit resets, from Claude Code's message: "… · resets 2:50pm
/// (America/New_York)" or "… · resets Dec 20, 8am (America/New_York)", as
/// epoch millis. Only a time in this machine's own zone (`zone`, the IANA name
/// of `now`'s zone) is read: the shim has no zone database to convert another. A time without a date is the
/// next one after `now`; a date without a year is this year's, or next
/// year's once it's more than a day past.
pub(crate) fn reset_time<Tz: chrono::TimeZone>(
    text: &str,
    now: chrono::DateTime<Tz>,
    zone: &str,
) -> Option<i64> {
    use chrono::{Datelike, NaiveDate, NaiveTime};
    let rest = text.split("resets ").nth(1)?;
    let (when, tail) = rest.split_once(" (")?;
    if tail.split(')').next()? != zone {
        return None;
    }
    let (date, time) = match when.split_once(", ") {
        Some((date, time)) => (Some(date.trim()), time.trim()),
        None => (None, when.trim()),
    };
    let time = time.to_ascii_lowercase();
    let (clock, pm) = if let Some(c) = time.strip_suffix("pm") {
        (c, true)
    } else {
        (time.strip_suffix("am")?, false)
    };
    let (hour, minute) = match clock.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (clock.parse::<u32>().ok()?, 0),
    };
    if !(1..=12).contains(&hour) {
        return None;
    }
    let hour = hour % 12 + if pm { 12 } else { 0 };
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let tz = now.timezone();
    let at = |day: NaiveDate| tz.from_local_datetime(&day.and_time(time)).earliest();
    let reset = match date {
        Some(date) => {
            let (month, day) = date.split_once(' ')?;
            const MONTHS: [&str; 12] = [
                "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
            ];
            let month = MONTHS
                .iter()
                .position(|m| month.to_ascii_lowercase().starts_with(m))?;
            let day: u32 = day.parse().ok()?;
            let month = u32::try_from(month).ok()? + 1;
            let this_year = at(NaiveDate::from_ymd_opt(now.year(), month, day)?)?;
            if this_year < now.clone() - chrono::Duration::days(1) {
                at(NaiveDate::from_ymd_opt(now.year() + 1, month, day)?)?
            } else {
                this_year
            }
        }
        None => {
            let today = at(now.date_naive())?;
            if today > now {
                today
            } else {
                at(now.date_naive().succ_opt()?)?
            }
        }
    };
    Some(reset.timestamp_millis())
}

/// The hook waiter's diagnostics, held until it exits. Claude shows the agent a
/// wait hook's stderr when it exits 2 to deliver mail, so anything written
/// there earlier would land in front of the `<marshal_inbox>` block. The
/// waiter prints these only when it exits without delivering (MAR-114).
static HELD_DIAGNOSTICS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Say what's wrong: at once for `watch`, whose stderr no agent reads; held
/// for the hook waiter (see [`HELD_DIAGNOSTICS`]).
fn diag(kind: Waiter, line: String) {
    if kind == Waiter::Hook {
        if let Ok(mut held) = HELD_DIAGNOSTICS.lock() {
            held.push(line);
        }
    } else {
        eprintln!("{line}");
    }
}

fn acquire_waiter_lock(
    session_id: &str,
    deadline: Instant,
    parent: Option<u32>,
) -> Option<std::fs::File> {
    let mut asked = false;
    let lock = loop {
        if parent_pid() != parent {
            break None;
        }
        if let Some(lock) = waiter_lock(session_id) {
            break Some(lock);
        }
        // A holder that can't reach its daemon may be polling an address that
        // has since been corrected, or one this waiter resolves differently:
        // ask it to hand over rather than leave the session unwakeable for as
        // long as it lives (MAR-114). A healthy holder isn't asked.
        if !asked && holder_is_failing(session_id) {
            asked = request_yield(session_id);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break None;
        };
        if remaining.is_zero() {
            break None;
        }
        std::thread::sleep(LOCK_RETRY.min(remaining));
    };
    if asked {
        // Answered (it handed over) or not (this one gives up): either way the
        // request is done, and a later holder mustn't act on it.
        withdraw_yield(session_id);
    }
    lock
}

/// `waiter-<session>.<suffix>`, beside the waiter lock.
fn waiter_marker(session_id: &str, suffix: &str) -> Option<std::path::PathBuf> {
    crate::config_file_candidates(&format!("waiter-{session_id}.{suffix}"))
        .into_iter()
        .next()
}

/// The holder writes this while its polls fail, with when they began (unix
/// ms), and removes it once one succeeds.
fn failing_marker(session_id: &str) -> Option<std::path::PathBuf> {
    waiter_marker(session_id, "failing")
}

/// A newer waiter writes this to ask a failing holder to hand over.
fn yield_marker(session_id: &str) -> Option<std::path::PathBuf> {
    waiter_marker(session_id, "yield")
}

/// Since when (unix ms) this session's Claude waiter hasn't reached its daemon,
/// from its failing marker; `None` while it reaches it, or has no waiter. The
/// MCP shim declares it on the session (MAR-114), since a waiter that can't
/// reach the daemon can't say so itself.
pub(crate) fn waiter_failing_since(session_id: &str) -> Option<i64> {
    std::fs::read_to_string(failing_marker(session_id)?)
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn holder_is_failing(session_id: &str) -> bool {
    failing_marker(session_id).is_some_and(|p| p.exists())
}

fn request_yield(session_id: &str) -> bool {
    let Some(path) = yield_marker(session_id) else {
        return false;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(path, std::process::id().to_string()).is_ok()
}

fn yield_requested(session_id: &str) -> bool {
    yield_marker(session_id).is_some_and(|p| p.exists())
}

fn withdraw_yield(session_id: &str) {
    if let Some(path) = yield_marker(session_id) {
        let _ = std::fs::remove_file(path);
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// Record that this session's waiter can't reach its daemon, keeping the time
/// it first couldn't if a waiter before this one already recorded it, and
/// return how long that has been.
fn note_failing(session_id: &str) -> Duration {
    let Some(path) = failing_marker(session_id) else {
        return Duration::ZERO;
    };
    let now = now_ms();
    if let Some(since) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| t.trim().parse::<u128>().ok())
    {
        return Duration::from_millis(now.saturating_sub(since).try_into().unwrap_or(u64::MAX));
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, now.to_string());
    Duration::ZERO
}

/// A poll got through: the session's waiter can reach its daemon again, and a
/// later outage may be told about afresh.
fn note_reached(session_id: &str) {
    for path in [failing_marker(session_id), unreachable_marker(session_id)]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(path);
    }
}

fn unreachable_marker(session_id: &str) -> Option<std::path::PathBuf> {
    crate::config_file_candidates(&format!("unreachable-{session_id}"))
        .into_iter()
        .next()
}

/// Whether this session hasn't yet been told its daemon is out of reach,
/// recording that it now has. Says no if the marker can't be written, as
/// [`refusal_is_new`] does.
fn unreachable_is_new(session_id: &str) -> bool {
    let Some(path) = unreachable_marker(session_id) else {
        return false;
    };
    if path.exists() {
        return false;
    }
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return false;
    }
    std::fs::write(&path, "").is_ok()
}

/// How long a waiter goes without reaching its daemon before it tells the
/// session, once: `MARSHAL_UNREACHABLE_NOTICE_SECS`, else three minutes. Long
/// enough that a daemon restart or a laptop waking up says nothing.
fn unreachable_notice_after() -> Duration {
    std::env::var("MARSHAL_UNREACHABLE_NOTICE_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .map_or(UNREACHABLE_NOTICE, Duration::from_secs)
}

/// Take this session's waiter lock, or `None` if another waiter holds it.
fn waiter_lock(session_id: &str) -> Option<std::fs::File> {
    let name = format!("waiter-{session_id}");
    let path = crate::config_file_candidates(&name).into_iter().next()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Which kind of waiter is polling.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiter {
    /// `watch`, under Claude's Monitor: runs until killed.
    Watch,
    /// `watch --once`, as a background command: exits after one delivery.
    WatchOnce,
    /// The Claude wait hook: exits after one delivery, and holds the session's
    /// waiter lock, so only it records failing and hands over (MAR-114).
    Hook,
}

/// Long-poll `/hook/wait`, handing each delivery to `deliver` and then acking it.
/// Returns true after the first delivery when `once`, and false if the parent
/// went away first. Without `once` it runs until killed or orphaned.
fn wait_for_mail(
    session_id: &str,
    cwd: &str,
    resolve: &dyn Fn() -> String,
    kind: Waiter,
    parent: Option<u32>,
    transcript: Option<&std::path::Path>,
    mut deliver: impl FnMut(&str) -> std::io::Result<()>,
) -> bool {
    let once = kind != Waiter::Watch;
    let locked = kind == Waiter::Hook;
    // A one-shot waiter only notices its parent is gone between polls, and until
    // then it could take mail for a closed session, so it polls more often.
    let wait = if once { ONCE_WAIT } else { WATCH_WAIT };
    let body = registration_body(session_id, cwd, agent_id_from_env().as_deref());
    let path = format!(
        "/hook/wait?host={}&operator={}&harness=claude&ack=client&timeout={}{}",
        url_q(&short_host()),
        url_q(&operator()),
        wait.as_secs(),
        identity_q()
    );
    let mut base = resolve();
    // The daemon answers within `WATCH_WAIT`; the read timeout only has to
    // outlast it, so a daemon that vanished mid-wait is noticed.
    let timeout = poll_timeout(wait);
    // Report only a change of cause: stdout would wake the session, and
    // repeating it every retry would just bury the Monitor's output file.
    let mut failing = None;
    // After the daemon says it's stopping, stay quiet about it being unreachable
    // until this deadline, since that's expected while it restarts.
    let mut restart_quiet_until: Option<std::time::Instant> = None;
    // Whether the last poll failed, so the address is worth resolving again.
    let mut last_failed = false;
    // When this process's polls began failing. A lock holder (`locked`) shares
    // it with the session's later waiters through the failing marker instead,
    // and only it may be asked to hand over: `watch` holds no lock.
    let mut failing_since: Option<Instant> = None;
    loop {
        if parent_pid() != parent {
            return false;
        }
        // The address was read when this waiter started. If it was wrong then
        // (the daemon's host moved, and its config was fixed only later), a
        // waiter that kept it would retry it for as long as its session lives
        // (MAR-114). After a failure, read it again.
        if last_failed {
            let now = resolve();
            if now != base {
                diag(
                    kind,
                    format!(
                        "marshal-shim watch: the daemon's hook address is now {now} (was {base})"
                    ),
                );
                base = now;
            }
        }
        if superseded(session_id, parent) {
            log::info!(
                "[marshal-shim] waiter for {session_id}: the session's id has changed; exiting so the next one waits under the new id"
            );
            return false;
        }
        let post = |path: &str, body: &str, timeout| {
            http_post_why(&base, path, body, Instant::now() + timeout)
        };
        match post(&path, &body, timeout) {
            Ok(reply) => {
                failing = None;
                // Also when an earlier waiter for this session was the one
                // failing, and this one took over.
                if locked && (last_failed || holder_is_failing(session_id)) {
                    note_reached(session_id);
                }
                last_failed = false;
                failing_since = None;
                clear_refusal(session_id);
                if reply.restarting {
                    restart_quiet_until = Some(std::time::Instant::now() + RESTART_QUIET);
                    std::thread::sleep(RESTART_BACKOFF);
                    continue;
                }
                let resp = reply.body.trim_end_matches(['\n', '\r', ' ']);
                if !resp.is_empty() {
                    // The session closed during the poll: leave the mail unacked,
                    // for whoever reads next once the daemon's lease lapses.
                    if parent_pid() != parent {
                        return false;
                    }
                    // Mail this session's transcript already shows reached the
                    // model (an offer whose `seen` was lost) is confirmed, not
                    // shown again (MAR-82).
                    let ids: Vec<String> = reply.ack_ids.iter().map(|id| id.to_string()).collect();
                    if !ids.is_empty()
                        && let Some(path) = transcript
                        && crate::transcript::seen(path, &ids).len() == ids.len()
                    {
                        ack_seen(&base, session_id, &ids);
                        continue;
                    }
                    if deliver(resp).is_err() {
                        return false;
                    }
                    // Only now has it been handed on, but Claude Code holds a
                    // rewake until the running turn ends, so the model may not
                    // have it yet: ack it offered, and the session's later hooks
                    // confirm it from the transcript (MAR-82). A lost ack means
                    // the mail comes again, which beats losing it.
                    if !reply.ack_ids.is_empty() {
                        let ack = serde_json::json!({
                            "session_id": session_id,
                            "message_ids": reply.ack_ids,
                            "phase": "offered",
                        })
                        .to_string();
                        if let Err(e) = post("/hook/ack", &ack, ACK_TIMEOUT) {
                            eprintln!(
                                "marshal-shim watch: couldn't ack delivered mail, so it may arrive again: {e}"
                            );
                        }
                        // Only now, with the offer recorded (MAR-82): see
                        // `confirm_seen` on why the order matters.
                        mark_offered(session_id);
                    }
                    if once {
                        return true;
                    }
                }
            }
            Err(failure) => {
                last_failed = true;
                // A refusal won't clear by itself, so tell the session once per
                // cause, on the path it reads: Monitor ignores a watcher's stderr.
                // A new waiter or re-armed watcher mustn't tell it again, or
                // every Stop would wake it.
                if failure.is_refusal() && refusal_is_new(session_id, failure) {
                    if deliver(&format!(
                        "Marshal can't deliver mail to this session: {failure}. Please tell your operator. This notice won't repeat."
                    )).is_err() { return false; }
                    if once {
                        return true;
                    }
                }
                // A one-shot waiter stops polling on a refusal. Its stderr reaches
                // the model with its next message, by which time an outage would
                // be long out of date, so it stays quiet about those.
                if once && failure.is_refusal() {
                    return false;
                }
                let restarting =
                    restart_quiet_until.is_some_and(|until| std::time::Instant::now() < until);
                if failing != Some(failure) && !restarting {
                    diag(
                        kind,
                        format!("marshal-shim watch: {failure} at {base}; retrying"),
                    );
                    failing = Some(failure);
                }
                // Out of reach, not refused: say so once, after long enough
                // that a restart or a laptop waking up doesn't count, instead
                // of retrying silently for as long as the session lives
                // (MAR-114). The time is shared with this session's earlier
                // waiters, so a Stop that starts a new one doesn't reset it.
                if !failure.is_refusal() && !restarting {
                    let out_for = if locked {
                        note_failing(session_id)
                    } else {
                        failing_since.get_or_insert_with(Instant::now).elapsed()
                    };
                    if out_for >= unreachable_notice_after()
                        && (if locked {
                            unreachable_is_new(session_id)
                        } else {
                            refusal_is_new(session_id, failure)
                        })
                    {
                        if deliver(&format!(
                            "Marshal can't reach its daemon at {base} ({failure}) and hasn't for {} min, so mail for this session can't wake it. Check the daemon address (`marshal-shim doctor`) and tell your operator. This notice won't repeat.",
                            out_for.as_secs() / 60
                        ))
                        .is_err()
                        {
                            return false;
                        }
                        if once {
                            return true;
                        }
                    }
                }
                // A newer waiter for this session asked to take over: hand it
                // the lock, checking while backing off so it needn't wait long.
                let until = Instant::now() + WATCH_RETRY;
                loop {
                    if locked && yield_requested(session_id) {
                        diag(
                            kind,
                            "marshal-shim watch: a newer waiter for this session is taking over"
                                .into(),
                        );
                        return false;
                    }
                    let Some(left) = until.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    std::thread::sleep(LOCK_RETRY.min(left));
                }
            }
        }
    }
}

/// `transcript_path` from a Claude hook's input, when it names a file.
fn transcript_path(input: &serde_json::Value) -> Option<std::path::PathBuf> {
    input
        .get("transcript_path")
        .and_then(|p| p.as_str())
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
}

/// Present while this session may have offered mail outstanding (MAR-82), so
/// its hooks ask the daemon only then, not on every tool call.
fn offered_marker(session_id: &str) -> Option<std::path::PathBuf> {
    crate::config_file_candidates(&format!("offered-{session_id}"))
        .into_iter()
        .next()
}

fn mark_offered(session_id: &str) {
    if let Some(path) = offered_marker(session_id) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, "");
    }
}

/// Ack `ids` as seen: read (MAR-82).
fn ack_seen(base: &str, session_id: &str, ids: &[String]) {
    let ack = serde_json::json!({ "session_id": session_id, "message_ids": ids }).to_string();
    let _ = http_post_why(base, "/hook/ack", &ack, Instant::now() + ACK_TIMEOUT);
}

/// Confirm whichever of this session's offered mail its transcript shows went
/// to the model (MAR-82), and return the offers it doesn't show. Quiet and
/// fail-safe: anything that goes wrong leaves the mail offered, and the daemon
/// offers it again after its timeout.
fn confirm_seen(base: &str, session_id: &str, transcript: Option<&std::path::Path>) -> Vec<String> {
    let (Some(marker), Some(transcript)) = (offered_marker(session_id), transcript) else {
        return Vec::new();
    };
    if !marker.exists() {
        return Vec::new();
    }
    // A waiter can write the marker for a new offer while this runs. It writes
    // it only once its offered ack has landed, so a marker older than this
    // request means every offer it stands for is in the answer below. Only
    // such a marker may be removed, or a newer offer would wait out the whole
    // timeout unconfirmed. (This assumes the filesystem keeps mtimes finer
    // than the gap between a waiter's ack and a hook's request, as ext4,
    // btrfs and APFS do, to the nanosecond.)
    let asked = std::time::SystemTime::now();
    let body = serde_json::json!({ "session_id": session_id }).to_string();
    let Ok(reply) = http_post_why(base, "/hook/offers", &body, Instant::now() + ACK_TIMEOUT) else {
        return Vec::new();
    };
    let offered: Vec<String> = serde_json::from_str(reply.body.trim()).unwrap_or_default();
    let seen = crate::transcript::seen(transcript, &offered);
    if !seen.is_empty() {
        ack_seen(base, session_id, &seen);
    }
    let unseen: Vec<String> = offered
        .into_iter()
        .filter(|id| !seen.contains(id))
        .collect();
    if unseen.is_empty() {
        let older = std::fs::metadata(&marker)
            .and_then(|m| m.modified())
            .is_ok_and(|written| written < asked);
        if older {
            let _ = std::fs::remove_file(&marker);
        }
    }
    unseen
}

/// At SessionStart, after a crash or kill the session never ended cleanly
/// from: offers its transcript doesn't show were never seen, so take them
/// back and the mail is offered afresh now, not in 6 h (MAR-82).
fn withdraw(base: &str, session_id: &str, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let ack = serde_json::json!({
        "session_id": session_id,
        "message_ids": ids,
        "phase": "withdrawn",
    })
    .to_string();
    let _ = http_post_why(base, "/hook/ack", &ack, Instant::now() + ACK_TIMEOUT);
}

fn refusal_marker(session_id: &str) -> Option<std::path::PathBuf> {
    crate::config_file_candidates(&format!("refused-{session_id}"))
        .into_iter()
        .next()
}

/// Whether this session hasn't yet been told of this cause, recording that it
/// now has. If the marker can't be written, it says no: staying quiet beats
/// waking the session at every Stop.
fn refusal_is_new(session_id: &str, failure: PostFailure) -> bool {
    let Some(path) = refusal_marker(session_id) else {
        return false;
    };
    let cause = failure.to_string();
    if std::fs::read_to_string(&path).is_ok_and(|seen| seen == cause) {
        return false;
    }
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return false;
    }
    std::fs::write(&path, cause).is_ok()
}

fn clear_refusal(session_id: &str) {
    if let Some(path) = refusal_marker(session_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Whether Claude has moved this waiter's session to a new id (MAR-44, from
/// muster's MUS-104). A `/clear` or compaction re-mints the id in the same
/// process, so the parent stays alive and a waiter started before it would
/// poll under the old id forever: a row that is never reaped, and that still
/// takes mail for the old id. Claude's live per-PID manifest names the current
/// id; with no manifest (Codex, or an older Claude), nothing changes.
fn superseded(session_id: &str, parent: Option<u32>) -> bool {
    let current = parent.and_then(crate::session_discovery::canonical_session_id);
    id_moved(session_id, current.as_ref().map(|s| s.0.as_ref()))
}

/// [`superseded`], reading the manifest under `home`.
#[cfg(test)]
fn superseded_under(home: &std::path::Path, session_id: &str, parent: u32) -> bool {
    // An unprobed process: MAR-45's liveness check trusts what it can't read,
    // so this exercises only the id comparison.
    let unprobed = |_| crate::session_discovery::Liveness::default();
    let current = crate::session_discovery::sid_from_claude_sessions_file(&unprobed, home, parent);
    id_moved(session_id, current.as_ref().map(|s| s.0.as_ref()))
}

fn id_moved(session_id: &str, current: Option<&str>) -> bool {
    current.is_some_and(|current| current != session_id)
}

/// This process's parent, which changes when the parent exits. `None` where
/// that can't be checked, so `watch --once` simply keeps running there.
fn parent_pid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(std::os::unix::process::parent_id())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// How long one `watch` long-poll asks the daemon to hold, and how long to
/// back off when the daemon can't be reached.
const WATCH_WAIT: Duration = Duration::from_secs(240);
const ONCE_WAIT: Duration = Duration::from_secs(30);
const WATCH_RETRY: Duration = Duration::from_secs(5);
/// How long to pause after the daemon ends a wait because it's stopping, and
/// how long its being unreachable goes unreported afterwards.
const RESTART_BACKOFF: Duration = Duration::from_secs(2);
const RESTART_QUIET: Duration = Duration::from_secs(30);
const ACK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_RETRY: Duration = Duration::from_secs(1);
const POLL_RESPONSE_GRACE: Duration = Duration::from_secs(30);
const TAKEOVER_SLACK: Duration = Duration::from_secs(5);
const UNREACHABLE_NOTICE: Duration = Duration::from_secs(180);

fn poll_timeout(wait: Duration) -> Duration {
    wait + POLL_RESPONSE_GRACE
}

fn default_lock_wait() -> Duration {
    poll_timeout(ONCE_WAIT) + WATCH_RETRY + TAKEOVER_SLACK
}

/// Cover the full request, backoff and coarse OS socket-timeout scheduling.
fn lock_wait() -> Duration {
    std::env::var("MARSHAL_WAITER_LOCK_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or_else(default_lock_wait, Duration::from_secs)
}
/// Longest line `watch` prints. Monitor cuts an event's line at about 500
/// characters, so a longer one would reach the session with its end missing.
const WATCH_LINE_CHARS: usize = 400;
/// Longest single Monitor event. Monitor also cuts a whole event at about 3,000
/// characters, and joins lines printed within 200ms into one event, so a large
/// batch goes out in pieces with a pause between them.
const WATCH_EVENT_CHARS: usize = 2_500;
const WATCH_EVENT_GAP: Duration = Duration::from_millis(400);

/// Group whole lines into chunks of at most `max` characters. A single longer
/// line gets its own chunk; `wrap_long_lines` keeps that from happening here.
fn event_chunks(text: &str, max: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0;
    for line in text.split('\n') {
        let chars = line.chars().count();
        if current_chars > 0 && current_chars + 1 + chars > max {
            chunks.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        if current_chars > 0 {
            current.push('\n');
            current_chars += 1;
        }
        current.push_str(line);
        current_chars += chars;
    }
    chunks.push(current);
    chunks
}

/// Break lines longer than `max` characters, at a space when there is one.
fn wrap_long_lines(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let mut rest = line;
        while let Some((limit, _)) = rest.char_indices().nth(max) {
            // A space at the very start would leave an empty line behind.
            let cut = match rest[..limit].rfind(' ') {
                Some(space) if space > 0 => space,
                _ => limit,
            };
            out.push_str(&rest[..cut]);
            out.push('\n');
            rest = rest[cut..].strip_prefix(' ').unwrap_or(&rest[cut..]);
        }
        out.push_str(rest);
    }
    out
}

/// Register a Codex app-server thread without asking the daemon to surface
/// context. The long-lived bridge calls this from `thread/started`, before the
/// first prompt; normal lifecycle hooks remain responsible for context
/// injection and inbox acknowledgement.
pub(crate) fn register_session(base: &str, session_id: &str, cwd: &str) -> Option<String> {
    let body = registration_body(session_id, cwd, agent_id_from_env().as_deref());
    let path = format!(
        "/hook/session-register?host={}&operator={}&harness=codex{}",
        url_q(&short_host()),
        url_q(&operator()),
        identity_q()
    );
    let response = http_post(base, &path, &body, TIMEOUT)?;
    if let Ok(identity) = serde_json::from_str::<serde_json::Value>(&response)
        && identity.get("session_id").and_then(|v| v.as_str()) == Some(session_id)
        && let Some(nickname) = identity
            .get("nickname")
            .and_then(|v| v.as_str())
            .filter(|nickname| !nickname.is_empty())
    {
        crate::write_assigned_nickname(session_id, nickname);
        return Some(nickname.to_string());
    }
    None
}

/// End `session_id` at the daemon, as a harness's SessionEnd hook does: its
/// roster row goes, its room memberships with it, and its waits end. Used by
/// `spawn stop` (MAR-30), since Claude's plugin has no SessionEnd hook. Returns
/// whether the daemon answered.
pub(crate) fn end_session(base: &str, session_id: &str) -> bool {
    let body = serde_json::json!({ "session_id": session_id }).to_string();
    http_post(base, "/hook/session-end", &body, TIMEOUT).is_some()
}

/// Tell the daemon whether the Codex bridge can wake `session_id`, so the
/// roster shows its wake path (MAR-12). Goes to the hook listener at `base`,
/// as the bridge's registrations do. Returns whether the daemon now records it
/// as watched.
pub(crate) fn bridge_watch(base: &str, session_id: &str, watching: bool) -> bool {
    // The daemon keeps one record per bridge process, named by
    // `bridge_instance`, so ending this bridge's watch leaves another's (MAR-4).
    let body = serde_json::json!({
        "session_id": session_id,
        "watching": watching,
        "bridge": bridge_instance(),
    })
    .to_string();
    let path = format!(
        "/hook/bridge-watch?host={}&operator={}&harness=codex",
        url_q(&short_host()),
        url_q(&operator())
    );
    http_post(base, &path, &body, TIMEOUT).is_some_and(|reply| reply == "watching")
}

/// This bridge process's name for its wake-path records (MAR-4): its host,
/// pid and start time, so a later bridge with a reused pid gets a name of its
/// own. Always one the daemon accepts: 1 to 64 of `[A-Za-z0-9:._-]`.
pub(crate) fn bridge_instance() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let host: String = short_host()
            .chars()
            .take(32)
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        format!("{host}-{}-{started}", std::process::id())
    })
}

/// Resolve the hook listener used by a bridge that already resolved its daemon
/// WebSocket address. `MARSHAL_BASE_URL` remains the explicit override for
/// non-standard hook ports.
pub(crate) fn registration_base(daemon: &str) -> String {
    if let Ok(base) = std::env::var("MARSHAL_BASE_URL")
        && !base.is_empty()
    {
        return base.trim_end_matches('/').to_string();
    }
    if let Some(base) = crate::tls_link::paired_hook_base() {
        return base;
    }
    base_from_daemon(daemon)
}

/// Resolve the daemon hook base URL: explicit arg → `MARSHAL_BASE_URL` env →
/// derived from the shim's daemon-address (`ws://host:6155` → `http://host:6155`,
/// MAR-122) → localhost default.
fn resolve_base(base_override: Option<&str>) -> String {
    if let Some(b) = base_override.filter(|b| !b.is_empty()) {
        return b.trim_end_matches('/').to_string();
    }
    if let Ok(b) = std::env::var("MARSHAL_BASE_URL")
        && !b.is_empty()
    {
        return b.trim_end_matches('/').to_string();
    }
    // A paired machine knows the daemon's hook listener (MAR-24).
    if let Some(base) = crate::tls_link::paired_hook_base() {
        return base;
    }
    base_from_daemon(&crate::daemon_address())
}

pub(crate) fn base_from_daemon(daemon: &str) -> String {
    // A `--tls` daemon serves its hooks over TLS too (MAR-23). A pin says
    // the daemon is one: a `wss://` address without one is a TLS proxy in front
    // of the daemon, whose hooks have always been plain HTTP on their own port.
    let pinned = daemon.starts_with("wss://") && crate::tls_link::pin().is_some();
    let proxied = daemon.starts_with("wss://") && !pinned;
    let scheme = if pinned { "https" } else { "http" };
    let authority = daemon
        .strip_prefix("ws://")
        .or_else(|| daemon.strip_prefix("wss://"))
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    let (host, port) = split_authority(authority);
    let host = if host.is_empty() { "localhost" } else { host };
    // The daemon's front serves the hooks on its own port (MAR-122), so a hook
    // goes where the WebSocket does. An address with no port is a proxy's.
    let port = match (proxied, port, authority.is_empty()) {
        (false, Some(port), _) => port,
        (false, None, true) => DAEMON_PORT,
        _ => HOOK_PORT,
    };
    format!("{scheme}://{host}:{port}")
}

/// `host:port` (or `[v6]:port`) as the host, with its brackets, and the port.
fn split_authority(authority: &str) -> (&str, Option<u16>) {
    if authority.starts_with('[') {
        return match authority.find(']') {
            Some(end) => (
                &authority[..=end],
                authority[end + 1..]
                    .strip_prefix(':')
                    .and_then(|p| p.parse().ok()),
            ),
            None => (authority, None),
        };
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() => (host, port.parse().ok()),
        _ => (authority, None),
    }
}

/// Where else a hook for `base` may go: a daemon from before MAR-122 serves
/// hooks only on the hook listener's own port. Only the default port has
/// one: a daemon on any other port (a scratch one, say) has its hooks posted
/// to that port or nowhere, never to the live daemon's listener (MAR-115).
fn legacy_base(base: &str) -> Option<String> {
    let (scheme, rest) = base.split_once("://")?;
    let (host, port) = split_authority(rest.trim_end_matches('/'));
    (port == Some(DAEMON_PORT)).then(|| format!("{scheme}://{host}:{HOOK_PORT}"))
}

/// Set once a daemon at the default port turned out to be one from before
/// MAR-122, so this process's later hooks go straight to its hook port.
static LEGACY_DAEMON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Blocking HTTP/1.1 POST with a complete Content-Length response.
/// One deadline covers resolution, connection, writes and framed reads.
fn http_post(base: &str, path: &str, body: &str, timeout: Duration) -> Option<String> {
    http_post_why(base, path, body, Instant::now() + timeout)
        .ok()
        .map(|reply| reply.body)
}

/// [`http_post`], saying why it failed.
///
/// A hook for the default port that finds nothing there, or a 404 from a
/// front that serves only the WebSocket, is a daemon from before MAR-122: the
/// hook goes to its hook port instead, and so do this process's later ones.
/// Only then: a request that may have been served isn't sent twice.
fn http_post_why(
    base: &str,
    path: &str,
    body: &str,
    deadline: Instant,
) -> Result<Reply, PostFailure> {
    use std::sync::atomic::Ordering;
    let Some(legacy) = legacy_base(base) else {
        let conn = connect_base(base, deadline)?;
        return send(conn, path, body, deadline);
    };
    if LEGACY_DAEMON.load(Ordering::Relaxed) {
        let conn = connect_base(&legacy, deadline)?;
        return send(conn, path, body, deadline);
    }
    let first = match connect_base(base, deadline) {
        Ok(conn) => send(conn, path, body, deadline),
        Err(_) => Err(PostFailure::Status(404)),
    };
    match first {
        Err(PostFailure::Status(404)) => {
            let conn = connect_base(&legacy, deadline)?;
            let reply = send(conn, path, body, deadline);
            if reply.is_ok() {
                LEGACY_DAEMON.store(true, Ordering::Relaxed);
            }
            reply
        }
        first => first,
    }
}

/// A connection to a hook base, with what the request needs to name it.
struct HookConn {
    stream: crate::link::Stream,
    hostport: String,
    authorization: String,
}

fn connect_base(base: &str, deadline: Instant) -> Result<HookConn, PostFailure> {
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(PostFailure::Unreachable)
    };
    let (tls, hostport) = match base.strip_prefix("https://") {
        Some(rest) => (true, rest),
        None => (
            false,
            base.strip_prefix("http://")
                .ok_or(PostFailure::Unreachable)?,
        ),
    };
    let hostport = hostport.trim_end_matches('/');
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| PostFailure::Unreachable)?),
        None => (hostport, if tls { 443 } else { 80 }),
    };
    let addrs =
        resolve_within(format!("{host}:{port}"), left()?).ok_or(PostFailure::Unreachable)?;
    let tcp =
        crate::link::connect_any(addrs.as_slice(), deadline).ok_or(PostFailure::Unreachable)?;
    let stream = if tls {
        crate::link::Stream::Tls(Box::new(crate::tls_link::connect_https(tcp).map_err(
            |e| {
                // The hooks run before logging is set up, and a pin that's
                // wrong or missing is the operator's to fix, so stderr too.
                eprintln!("marshal-shim: TLS to the hook listener at {hostport}: {e}");
                log::warn!("[marshal-shim] TLS to the hook listener at {hostport}: {e}");
                PostFailure::Unreachable
            },
        )?))
    } else {
        crate::link::Stream::Plain(tcp)
    };
    // This machine's token, when it has one, for a daemon that checks it
    // (MAR-81); a plain daemon ignores the header. Only where it can't be
    // read off the wire: over TLS, or on this host.
    let loopback = host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(host == "localhost");
    let authorization = if tls || loopback {
        crate::tls_link::bearer()
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    Ok(HookConn {
        stream,
        hostport: hostport.to_string(),
        authorization,
    })
}

fn send(conn: HookConn, path: &str, body: &str, deadline: Instant) -> Result<Reply, PostFailure> {
    let HookConn {
        mut stream,
        hostport,
        authorization,
    } = conn;
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(PostFailure::Unreachable)
    };
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\n\
         {authorization}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut bytes = req.as_bytes();
    while !bytes.is_empty() {
        stream
            .set_write_timeout(Some(left()?))
            .map_err(|_| PostFailure::Unreachable)?;
        let written = stream.write(bytes).map_err(|_| PostFailure::Unreachable)?;
        if written == 0 {
            return Err(PostFailure::Unreachable);
        }
        bytes = &bytes[written..];
    }
    crate::link::read_reply(&mut stream, deadline)
}

fn resolve_within(hostport: String, limit: Duration) -> Option<Vec<SocketAddr>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(hostport.to_socket_addrs().map(Iterator::collect));
    });
    rx.recv_timeout(limit).ok()?.ok()
}

fn write_watch_events(out: &mut impl Write, text: &str) -> std::io::Result<()> {
    let wrapped = wrap_long_lines(text, WATCH_LINE_CHARS);
    for (i, chunk) in event_chunks(&wrapped, WATCH_EVENT_CHARS).iter().enumerate() {
        if i > 0 {
            std::thread::sleep(WATCH_EVENT_GAP);
        }
        writeln!(out, "{chunk}")?;
        out.flush()?;
    }
    Ok(())
}

fn short_host() -> String {
    std::env::var("MARSHAL_HOST")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            gethostname::gethostname()
                .into_string()
                .ok()
                .and_then(|h| h.split('.').next().map(str::to_string))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "codex".to_string())
}

fn operator() -> String {
    std::env::var("MARSHAL_OPERATOR")
        .or_else(|_| std::env::var("USER"))
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "codex".to_string())
}

/// Minimal percent-encoding for a query-parameter value (host / operator).
/// Emails (`@`) and hostnames are safe; we only need to neutralise the few
/// characters that would break the query string.
fn url_q(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'@' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) fn agent_id_from_env() -> Option<String> {
    std::env::var("MARSHAL_AGENT_ID").ok().and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

fn registration_body(session_id: &str, cwd: &str, agent_id: Option<&str>) -> String {
    let mut body = serde_json::json!({ "session_id": session_id, "cwd": cwd });
    if let Some(agent_id) = agent_id {
        body["agent_id"] = agent_id.into();
    }
    body.to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_waiter_whose_session_id_moved_stands_down() {
        assert!(
            super::id_moved("old", Some("new")),
            "a /clear re-minted the id"
        );
        assert!(!super::id_moved("same", Some("same")));
        assert!(!super::id_moved("old", None), "no manifest: keep waiting");
    }

    #[test]
    fn the_waiter_reads_the_id_from_claudes_live_manifest() {
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join(".claude").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let pid = 4242;
        // No manifest yet: nothing to compare against, so the waiter stays.
        assert!(!super::superseded_under(home.path(), "old-id", pid));
        let manifest = sessions.join(format!("{pid}.json"));
        std::fs::write(&manifest, r#"{"pid":4242,"sessionId":"old-id","cwd":"/x"}"#).unwrap();
        assert!(!super::superseded_under(home.path(), "old-id", pid));
        // A /clear re-mints the id: Claude rewrites the manifest.
        std::fs::write(&manifest, r#"{"pid":4242,"sessionId":"new-id","cwd":"/x"}"#).unwrap();
        assert!(super::superseded_under(home.path(), "old-id", pid));
        assert!(!super::superseded_under(home.path(), "new-id", pid));
    }

    use super::*;

    #[test]
    fn the_bridge_name_is_one_the_daemon_accepts() {
        let name = bridge_instance();
        assert!((1..=64).contains(&name.len()), "{name}");
        assert!(
            name.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-')),
            "{name}"
        );
    }

    /// Accept one connection on `listener`, or panic within `limit`: a client
    /// that can't connect (no loopback, say) fails the test in seconds instead
    /// of leaving this thread in `accept` and its test hung (MAR-126).
    fn accept_within(
        listener: &std::net::TcpListener,
        limit: std::time::Duration,
    ) -> std::net::TcpStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + limit;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "no client connected within {limit:?}"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
    }

    /// Serve one hook request with `reply`, after reading all of it.
    fn one_reply(reply: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut stream = accept_within(&listener, std::time::Duration::from_secs(10));
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got);
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.split_once(':')
                                .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if got.len() >= end + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        });
        base
    }

    /// A port nothing listens on.
    fn dead_base() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    #[test]
    fn a_waiter_reads_a_corrected_address_after_a_failed_poll() {
        // MAR-114: a1's waiter started while its config named the daemon's old
        // address, and kept polling it after the config was fixed.
        let stale = dead_base();
        let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
        let good = one_reply(inbox);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let calls = std::cell::Cell::new(0);
            let resolve = || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    stale.clone()
                } else {
                    good.clone()
                }
            };
            let mut delivered = Vec::new();
            let woke = wait_for_mail(
                "mar-114-unit",
                "/tmp/x",
                &resolve,
                Waiter::WatchOnce,
                parent_pid(),
                None,
                |resp| {
                    delivered.push(resp.to_string());
                    Ok(())
                },
            );
            let _ = tx.send((woke, delivered, calls.get()));
        });
        // Without the fix the waiter retries the stale address forever.
        let (woke, delivered, calls) = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the waiter kept polling the stale address");
        assert!(woke);
        assert_eq!(delivered, vec![inbox.to_string()]);
        assert!(calls >= 2, "the address was never read again");
    }

    #[test]
    fn takeover_budget_outlasts_the_full_old_poll_and_error_backoff() {
        assert!(default_lock_wait() > poll_timeout(ONCE_WAIT) + WATCH_RETRY);
        assert_eq!(default_lock_wait(), Duration::from_secs(70));
    }

    #[cfg(unix)]
    #[test]
    fn an_orphaned_lock_waiter_returns_without_waiting_for_the_deadline() {
        let started = Instant::now();
        assert!(
            acquire_waiter_lock(
                "orphaned-lock-test",
                started + Duration::from_secs(10),
                Some(u32::MAX)
            )
            .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    struct FailingWriter {
        writes_left: usize,
        fail_flush: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.writes_left == 0 {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.writes_left -= 1;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                Err(std::io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn watch_output_propagates_first_write_later_write_and_flush_failures() {
        for mut out in [
            FailingWriter {
                writes_left: 0,
                fail_flush: false,
            },
            FailingWriter {
                writes_left: 1,
                fail_flush: false,
            },
            FailingWriter {
                writes_left: usize::MAX,
                fail_flush: true,
            },
        ] {
            assert!(write_watch_events(&mut out, &"word ".repeat(1000)).is_err());
        }
    }

    #[test]
    fn event_chunks_keep_lines_whole_and_under_the_limit() {
        assert_eq!(
            event_chunks("aaaa\nbbbb\ncc\ndddddd", 9),
            ["aaaa\nbbbb", "cc\ndddddd"]
        );
    }

    #[test]
    fn event_chunks_lose_nothing() {
        let text = "one\n\ntwo\nthree";
        assert_eq!(event_chunks(text, 5).join("\n"), text);
        assert_eq!(event_chunks("", 5), [""]);
    }

    #[test]
    fn wrap_long_lines_keeps_every_word_under_the_limit() {
        let text = "one two three four\nshort";
        let wrapped = wrap_long_lines(text, 9);
        assert_eq!(wrapped, "one two\nthree\nfour\nshort");
    }

    #[test]
    fn wrap_long_lines_splits_a_long_word_on_a_char_boundary() {
        let wrapped = wrap_long_lines("ééééé", 2);
        assert_eq!(wrapped, "éé\néé\né");
    }

    #[test]
    fn wrap_long_lines_leaves_short_text_alone() {
        let text = "<marshal_inbox count=\"1\">\n- from a: hi\n</marshal_inbox>";
        assert_eq!(wrap_long_lines(text, 400), text);
    }

    #[test]
    fn hook_requests_preserve_the_non_default_port_in_host() {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let expected = format!("Host: {authority}\r\n");
        let server = std::thread::spawn(move || {
            let mut stream = accept_within(&listener, std::time::Duration::from_secs(10));
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                assert!(!line.is_empty(), "request ended before headers");
                headers.push_str(&line);
            }
            let mut body = [0; 2];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"{}");
            let status = if headers.contains(&expected) {
                "200 OK"
            } else {
                "400 Bad Request"
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            )
            .unwrap();
        });
        let response = http_post(
            &format!("http://{authority}"),
            "/hook/session-register",
            "{}",
            TIMEOUT,
        );
        server.join().unwrap();
        assert_eq!(
            response.as_deref(),
            Some("ok"),
            "strict HTTP authority validation rejected the hook request"
        );
    }

    #[test]
    fn derives_hook_base_from_daemon_authority() {
        // MAR-122: the hooks go to the daemon's own port.
        assert_eq!(
            base_from_daemon("ws://marshal.example:6155"),
            "http://marshal.example:6155"
        );
        assert_eq!(
            base_from_daemon("ws://127.0.0.1:7155/myko"),
            "http://127.0.0.1:7155"
        );
        // A TLS proxy (no pin) keeps the hook port, as ever.
        assert_eq!(
            base_from_daemon("wss://marshal.example:443/myko/mcp"),
            "http://marshal.example:6156"
        );
        assert_eq!(
            base_from_daemon("ws://marshal.example/myko"),
            "http://marshal.example:6156"
        );
        assert_eq!(base_from_daemon("ws://[::1]:6155"), "http://[::1]:6155");
        assert_eq!(base_from_daemon(""), "http://localhost:6155");
    }

    #[test]
    fn only_the_default_port_falls_back_to_the_hook_port() {
        assert_eq!(
            legacy_base("http://murph:6155").as_deref(),
            Some("http://murph:6156")
        );
        assert_eq!(
            legacy_base("https://[::1]:6155/").as_deref(),
            Some("https://[::1]:6156")
        );
        // MAR-115: a daemon on another port never sends its hooks to :6156.
        assert_eq!(legacy_base("http://127.0.0.1:7155"), None);
        assert_eq!(legacy_base("http://127.0.0.1:6156"), None);
        assert_eq!(legacy_base("http://marshal.example"), None);
    }

    /// New York in December, for reading reset times without depending on
    /// the zone of the machine running the tests (MAR-165).
    fn new_york_december() -> chrono::FixedOffset {
        chrono::FixedOffset::west_opt(5 * 3600).unwrap()
    }

    fn ny(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> chrono::DateTime<chrono::FixedOffset> {
        use chrono::TimeZone;
        new_york_december()
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
    }

    const NY: &str = "America/New_York";

    #[test]
    fn the_reset_times_in_the_transcripts_read_in_the_agents_own_zone() {
        // chipper-chipmunk, 12-18 23:42Z (18:42 New York): the weekly limit.
        let weekly = "You've hit your weekly limit · resets Dec 20, 8am (America/New_York)";
        assert_eq!(
            super::reset_time(weekly, ny(2026, 12, 18, 18, 42), NY),
            Some(ny(2026, 12, 20, 8, 0).timestamp_millis())
        );
        // sparkling-pronghorn, 12-18 16:48Z (11:48 New York): the 5-hour limit,
        // a time without a date, so the next one.
        let five_hour = "You've hit your 5-hour limit · resets 2:50pm (America/New_York)";
        assert_eq!(
            super::reset_time(five_hour, ny(2026, 12, 18, 11, 48), NY),
            Some(ny(2026, 12, 18, 14, 50).timestamp_millis())
        );
        // Read after 2:50pm, the same words mean tomorrow's.
        assert_eq!(
            super::reset_time(five_hour, ny(2026, 12, 18, 15, 0), NY),
            Some(ny(2026, 12, 19, 14, 50).timestamp_millis())
        );
        // A date that has passed is next year's.
        let january = "You've hit your weekly limit · resets Jan 2, 9am (America/New_York)";
        assert_eq!(
            super::reset_time(january, ny(2026, 12, 30, 9, 0), NY),
            Some(ny(2027, 1, 2, 9, 0).timestamp_millis())
        );
    }

    #[test]
    fn a_reset_in_another_zone_or_without_one_isnt_guessed() {
        let now = ny(2026, 12, 18, 18, 42);
        let weekly = "You've hit your weekly limit · resets Dec 20, 8am (America/New_York)";
        assert_eq!(super::reset_time(weekly, now, "Europe/Berlin"), None);
        assert_eq!(
            super::reset_time("You've hit your weekly limit · resets Dec 20, 8am", now, NY),
            None
        );
        assert_eq!(
            super::reset_time("API Error: Rate limit reached", now, NY),
            None
        );
        assert_eq!(
            super::reset_time("resets 13pm (America/New_York)", now, NY),
            None
        );
    }

    /// A `StopFailure` hook input shaped like the docs' and carrying the
    /// transcripts' message (the session id, cwd and path are made up).
    fn stop_failure_input(error: &str) -> serde_json::Value {
        serde_json::json!({
            "session_id": "00000000-0000-4000-8000-000000000165",
            "transcript_path": "/home/someone/.claude/projects/-work/00000000-0000-4000-8000-000000000165.jsonl",
            "cwd": "/work",
            "permission_mode": "default",
            "hook_event_name": "StopFailure",
            "error": error,
            "error_details": "429 Too Many Requests",
            "last_assistant_message": "You've hit your weekly limit · resets Dec 20, 8am (America/New_York)",
        })
    }

    /// The shape of a transcript's rate-limit error line, as Claude Code
    /// 2.1.348 wrote it in chipper-chipmunk's transcript on 12-18 (ids made
    /// up, usage and unrelated fields left out).
    const TRANSCRIPT_LIMIT_LINE: &str = r#"{"type":"assistant","timestamp":"2026-12-18T23:42:26.169Z","message":{"id":"00000000-0000-4000-8000-000000000000","model":"<synthetic>","role":"assistant","stop_reason":"stop_sequence","type":"message","content":[{"type":"text","text":"You've hit your weekly limit · resets Dec 20, 8am (America/New_York)"}]},"apiError":"usage_limit_reached","apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1797771600,"rateLimitType":"seven_day","overageStatus":"rejected","isUsingOverage":false},"plan_limit_line":"You've hit your weekly limit · resets Dec 20, 8am (America/New_York)"},"quotaLimits":{"status":"rejected","resetsAt":1797771600,"rateLimitType":"seven_day"},"error":"rate_limit","isApiErrorMessage":true,"apiErrorStatus":429,"apiErrorType":"rate_limit_error"}"#;

    #[test]
    fn the_transcripts_error_record_says_exactly_when_the_limit_resets() {
        let earlier = TRANSCRIPT_LIMIT_LINE.replace("1797771600", "1797700000");
        let tail = format!(
            "{earlier}\n{{\"type\":\"user\",\"message\":{{\"content\":\"isApiErrorMessage\"}}}}\n{TRANSCRIPT_LIMIT_LINE}\n{{\"type\":\"queue-operation\"}}\n"
        );
        // The last rate-limit record wins; 12-20 13:00Z is 8am New York.
        assert_eq!(super::reset_from_transcript(&tail), Some(1_797_771_600_000));
        assert_eq!(
            super::reset_from_transcript(&tail),
            Some(ny(2026, 12, 20, 8, 0).timestamp_millis())
        );
        // Without one, nothing.
        let other =
            TRANSCRIPT_LIMIT_LINE.replace("\"error\":\"rate_limit\"", "\"error\":\"server_error\"");
        assert_eq!(super::reset_from_transcript(&other), None);
        assert_eq!(super::reset_from_transcript("not json\n"), None);
        // The file's tail is read whole lines only.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let filler = "x".repeat(usize::try_from(super::TRANSCRIPT_TAIL_BYTES).unwrap());
        std::fs::write(&path, format!("{filler}\n{TRANSCRIPT_LIMIT_LINE}\n")).unwrap();
        let tail = super::transcript_tail(&path).unwrap();
        assert!(tail.starts_with('{'), "{}", &tail[..40]);
        assert_eq!(super::reset_from_transcript(&tail), Some(1_797_771_600_000));
    }

    #[test]
    fn a_rate_limit_stop_failure_tells_the_daemon_when_it_resets() {
        let now = ny(2026, 12, 18, 18, 42);
        let body = super::stop_failure_body(&stop_failure_input("rate_limit"), now, Some(NY))
            .expect("a rate limit is reported");
        assert_eq!(body["session_id"], "00000000-0000-4000-8000-000000000165");
        assert_eq!(body["error"], "rate_limit");
        assert_eq!(body["until"], ny(2026, 12, 20, 8, 0).timestamp_millis());
        // Another zone: reported, without a reset time.
        let elsewhere =
            super::stop_failure_body(&stop_failure_input("rate_limit"), now, Some("Asia/Tokyo"))
                .unwrap();
        assert!(elsewhere["until"].is_null());
        // Any other API error isn't a usage limit.
        assert!(
            super::stop_failure_body(&stop_failure_input("server_error"), now, Some(NY)).is_none()
        );
        let mut no_session = stop_failure_input("rate_limit");
        no_session["session_id"] = serde_json::json!("");
        assert!(super::stop_failure_body(&no_session, now, Some(NY)).is_none());
    }
}
