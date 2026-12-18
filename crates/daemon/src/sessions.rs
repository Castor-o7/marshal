//! The daemon's one way to delete a Session row by id (MAR-136).
//!
//! Every write of a Session row holds `marshal_entities::lock_session_writes`,
//! so a setter that read a row before it was deleted can't write it back
//! after. A delete by id goes through [`delete`]: the sweeper's reap, the
//! operator's forget, and anything else that removes a session (MAR-138's
//! revoked machines). A caller that chose the row from an earlier read uses
//! [`delete_if`], which looks again under the lock (MAR-140). Session end deletes a stub under the same lock in
//! `hooks`, since it persists a DEL even for a row it doesn't hold.

use std::sync::Arc;

use hyphae::{Gettable as _, Materialize as _};
use myko::{core::item::Eventable as _, server::MykoServerContext, utils::downcast_item};

use marshal_entities::Session;

/// Delete session `id`'s row under the Session write lock. What follows a
/// delete (releasing its binding, recording it for succession, dropping its
/// offers) is the caller's, which knows why it went.
pub fn delete(ctx: &MykoServerContext, id: &str) -> Result<(), myko::server::PersistError> {
    let _writes = marshal_entities::lock_session_writes();
    ctx.del_by_id(Session::ENTITY_NAME_STATIC, id)
}

/// Delete session `id`'s row under the Session write lock, but only if
/// `still` holds for the row as it is under the lock (MAR-140). For a caller
/// that chose the row from an earlier read: a write that landed since (a
/// hook, a setter, a re-registration) is seen here, and nothing is deleted.
/// `Ok(true)` if it deleted; `Ok(false)` if the row is gone or `still` said no.
pub fn delete_if(
    ctx: &MykoServerContext,
    id: &str,
    still: impl FnOnce(&Session) -> bool,
) -> Result<bool, myko::server::PersistError> {
    let _writes = marshal_entities::lock_session_writes();
    let row = ctx
        .registry
        .get(Session::ENTITY_NAME_STATIC)
        .and_then(|store| store.get(&Arc::<str>::from(id)).materialize().get())
        .and_then(|item| downcast_item::<Session>(&item));
    match row {
        Some(row) if still(&row) => ctx
            .del_by_id(Session::ENTITY_NAME_STATIC, id)
            .map(|()| true),
        _ => Ok(false),
    }
}

/// What follows a client's `LeaveSession` (MAR-143), as at a hook's session
/// end: it can be taken over by its successor, its binding goes, its waits
/// end, and its standing offers are dropped (the mail stays unread for it or
/// its successor). Installed by [`crate::link`].
pub fn after_leave(cmd_ctx: &myko::command::CommandContext, id: &str) {
    crate::succession::record_removed(id, chrono::Utc::now().timestamp_millis());
    crate::auth::session_binding::release(id);
    crate::hooks::end_all_waits(cmd_ctx, id);
    crate::hooks::drop_offers(cmd_ctx, id);
    log::info!("[session] {id} left the roster (LeaveSession)");
}
