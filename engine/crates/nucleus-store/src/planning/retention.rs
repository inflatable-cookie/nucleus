use std::time::Duration;

use crate::{DATABASE_FILE, StorageDirectory, Store, StoreError};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

const AUTO_VACUUM_INCREMENTAL: i64 = 2;
const INCREMENTAL_VACUUM_PAGES: i64 = 512;

impl Store {
    /// Trim older planning snapshots through the last sequence in a verified capture.
    /// Each record commits independently so writers can run between records.
    /// When the database uses incremental auto-vacuum, free pages are reclaimed in
    /// bounded steps so concurrent writers can interleave.
    ///
    /// # Errors
    /// Returns the database or volume error. A later pass can resume safely.
    pub fn compact_planning_history(
        database: &StorageDirectory,
        captured_sequence: i64,
        now_ms: u64,
    ) -> Result<usize, StoreError> {
        database.verify()?;
        let mut db =
            Self::connect_database(&database.path().join(DATABASE_FILE), OpenFlags::empty())?;
        let keys = db
            .prepare("SELECT project,kind,id FROM planning_record_clocks")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let cutoff = i64::try_from(now_ms.saturating_sub(30 * 86_400_000)).unwrap_or(i64::MAX);
        let mut removed = 0;
        for (project, kind, id) in keys {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            removed += tx
                .prepare_cached(include_str!("retain.sql"))?
                .execute(params![project, kind, id, captured_sequence, cutoff])?;
            tx.commit()?;
        }
        Self::reclaim_incremental_pages(&db)?;
        Ok(removed)
    }

    /// Report whether the database still needs its one-off conversion to
    /// `PRAGMA auto_vacuum = INCREMENTAL`.
    ///
    /// # Errors
    /// Returns the database or volume error.
    pub fn needs_incremental_vacuum(database: &StorageDirectory) -> Result<bool, StoreError> {
        database.verify()?;
        let db = Connection::open_with_flags(
            database.path().join(DATABASE_FILE),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        let mode: i64 = db.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        Ok(mode != AUTO_VACUUM_INCREMENTAL)
    }

    /// Convert the database to `PRAGMA auto_vacuum = INCREMENTAL` once with a full
    /// `VACUUM`. Callers must hold exclusive access to the database while this runs
    /// and should only invoke it after a verified backup. Returns `Ok(true)` when
    /// the conversion ran and `Ok(false)` when incremental vacuum was already enabled.
    ///
    /// # Errors
    /// Returns the database or volume error.
    pub fn enable_incremental_vacuum(database: &StorageDirectory) -> Result<bool, StoreError> {
        database.verify()?;
        let db = Self::connect_database(&database.path().join(DATABASE_FILE), OpenFlags::empty())?;
        let mode: i64 = db.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if mode == AUTO_VACUUM_INCREMENTAL {
            return Ok(false);
        }
        db.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        db.execute_batch("VACUUM;")?;
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(true)
    }

    fn reclaim_incremental_pages(db: &Connection) -> Result<(), StoreError> {
        let mode: i64 = db.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if mode != AUTO_VACUUM_INCREMENTAL {
            return Ok(());
        }
        let initial: i64 = db.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        let mut previous = initial;
        while previous > 0 {
            db.execute_batch(&format!(
                "PRAGMA incremental_vacuum({INCREMENTAL_VACUUM_PAGES});"
            ))?;
            let remaining: i64 = db.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
            if remaining >= previous {
                break;
            }
            previous = remaining;
        }
        if previous < initial {
            db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        }
        Ok(())
    }
}
