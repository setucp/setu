//! `site-remove {}`: stop, delete the user's `site_own` firewall
//! elements, remove the drop-in, `rm -rf` the site tree, then `userdel`.
//! Idempotent: every missing piece is fine. The user goes
//! last (S-L15): a removal that fails leaves a site that still owns its
//! files and can be retried, never files under a freed uid that a later
//! site could be given.

use std::ffi::OsStr;
use std::os::fd::AsFd;

use serde_json::json;

use super::fs::{open_root, remove_tree_at, walk_nofollow};
use super::unit::UnitOp;
use super::{unit_name, Ctx, EmptyInput, HelperError, SITES, UNITS};

pub fn site_remove(
    ctx: &Ctx,
    short: &str,
    _input: EmptyInput,
) -> Result<serde_json::Value, HelperError> {
    let unit = unit_name(short);
    // A unit that never started (or is gone) cannot be stopped: fine.
    let _ = ctx.units.op(UnitOp::Stop, &unit);
    // The drop-in's `ExecStopPost` deletes the element only when the
    // unit stops with the drop-in still there; a failed stop, a retry
    // after the drop-in is gone or a failed `nft delete` would leave
    // `uid . port` behind for the next site given that uid (Fable
    // 8871d8f F3). Before `userdel`, while the uid is known.
    if let Some((uid, _)) = ctx.users.site_ids(short)? {
        ctx.units.nft_del_uid(uid)?;
    }
    let root = open_root(&ctx.root)?;
    match walk_nofollow(root.as_fd(), &UNITS) {
        Ok(units) => {
            remove_tree_at(units.as_fd(), OsStr::new(&format!("{unit}.d")))?;
            ctx.units.daemon_reload()?;
        }
        Err(HelperError::Io(..)) => {} // no unit dir (test root)
        Err(e) => return Err(e),
    }
    match walk_nofollow(root.as_fd(), &SITES) {
        Ok(sites) => remove_tree_at(sites.as_fd(), OsStr::new(short))?,
        Err(HelperError::Io(..)) => {}
        Err(e) => return Err(e),
    }
    ctx.users.remove(short)?;
    Ok(json!({ "removed": true }))
}
