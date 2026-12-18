//! `Refusal`: what the daemon refused under auth in the last hour, per
//! principal and kind (MAR-160).
//!
//! myko sends no reply to a refused event, so an old client (one that still
//! writes its `Session` row with a raw event) just doesn't appear on the
//! roster, and only the daemon's journal says why. These rows put that where
//! the operator looks: `marshal-shim roster` and the TUI.
//!
//! The daemon writes them from what `SessionBinding` refused; no client may
//! write them (`daemon_owned`). Every field is the daemon's own: the
//! principal is its name for the caller, never something the caller sent; the
//! kind and the advice are fixed strings. Rows older than an hour go on the
//! next sweep, and a restart may forget the tally. Plain mode has no binding,
//! so it has none.

use myko::myko_item;
use myko::prelude::{EventPublishing as _, Querying as _, RegistryScoped as _, RequestScoped as _};

/// A raw `Session` SET or DEL, which only the commands may write (MAR-147).
pub const REFUSED_RAW_SESSION_WRITE: &str = "raw-session-write";
/// A write to a session the caller doesn't hold (MAR-155).
pub const REFUSED_NOT_HELD: &str = "not-held";

/// One principal's refusals of one kind. The entity `id` is `<kind>:<principal>`.
#[myko_item]
pub struct Refusal {
    /// Who was refused, as the daemon names it: a paired machine's pairing
    /// name, `this host` for the local principal, `unpaired` for a caller
    /// with no principal, or the issuer/subject of another.
    pub principal: String,
    /// [`REFUSED_RAW_SESSION_WRITE`] or [`REFUSED_NOT_HELD`].
    pub kind: String,
    /// What to do about it: a fixed string per kind.
    pub advice: String,
    /// How many since `since`.
    pub count: u64,
    /// When this hour's count began, in ms since the epoch.
    pub since: i64,
    /// The latest, in ms since the epoch.
    pub last_at: i64,
}

/// The advice for `kind`: fixed text, never anything a client sent.
#[must_use]
pub fn refusal_advice(kind: &str) -> &'static str {
    match kind {
        REFUSED_RAW_SESSION_WRITE => {
            "an old client writing its Session row raw; update it to one that uses \
             RegisterSession and LeaveSession"
        }
        REFUSED_NOT_HELD => {
            "wrote to a session it doesn't hold (another principal's, or nobody's); \
             the daemon's journal names the session"
        }
        _ => "see the daemon's journal",
    }
}
