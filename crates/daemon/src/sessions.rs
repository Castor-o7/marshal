//! The daemon's one way to delete a Session row by id (MAR-136).
//!
//! Every write of a Session row holds `marshal_entities::lock_session_writes`,
//! so a setter that read a row before it was deleted can't write it back
//! after. A delete by id goes through [`delete`]: the sweeper's reap, the
//! operator's forget, and anything else that removes a session (MAR-138's
//! revoked machines). Session end deletes a stub under the same lock in
//! `hooks`, since it persists a DEL even for a row it doesn't hold.

use myko::{core::item::Eventable as _, server::MykoServerContext};

use marshal_entities::Session;

/// Delete session `id`'s row under the Session write lock. What follows a
/// delete (releasing its binding, recording it for succession, dropping its
/// offers) is the caller's, which knows why it went.
pub fn delete(ctx: &MykoServerContext, id: &str) -> Result<(), myko::server::PersistError> {
    let _writes = marshal_entities::lock_session_writes();
    ctx.del_by_id(Session::ENTITY_NAME_STATIC, id)
}
