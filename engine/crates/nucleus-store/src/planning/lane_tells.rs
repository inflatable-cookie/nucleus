//! Delivery timing for lane wake notices: the settle window, and retiring
//! notices that a newer wake or a planner action has superseded.

use rusqlite::{Connection, params};

use crate::StoreError;

pub(in crate::planning) const SETTLE_MS: i64 = 60_000;

pub(in crate::planning) fn retire_pending_lane_tell(
    db: &Connection,
    id: &str,
) -> Result<bool, StoreError> {
    Ok(db.execute(
        "UPDATE project_tell_deliveries SET state=json_quote('Superseded'), retry_at=NULL
         WHERE id=?1 AND state=json_quote('Pending')",
        [id],
    )? != 0)
}

pub(in crate::planning) fn retire_lane_tells(
    db: &Connection,
    project: &str,
    lane: &str,
) -> Result<(), StoreError> {
    db.execute(
        "UPDATE project_tell_deliveries SET state=json_quote('Superseded'), retry_at=NULL
         WHERE state=json_quote('Pending') AND id IN (
             SELECT id FROM lane_wakeup_deliveries WHERE project_id=?1 AND lane_key=?2 AND settled_at IS NOT NULL)",
        params![project, lane],
    )?;
    Ok(())
}

pub(in crate::planning) fn delay_lane_tell(
    db: &Connection,
    id: &str,
    deadline: i64,
) -> Result<(), StoreError> {
    db.execute(
        "UPDATE project_tell_deliveries SET retry_at=max(retry_at,?1)
         WHERE id=?2 AND state=json_quote('Pending')",
        params![deadline, id],
    )?;
    Ok(())
}
