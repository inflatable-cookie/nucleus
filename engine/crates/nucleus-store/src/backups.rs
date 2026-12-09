//! Scheduled database recovery points share Spec 028's archive tiers with legacy copies.
use crate::{
    Backups, EngineStorage, SCHEMA_VERSION, StorageDirectory, StorageError, Store, StoreError,
    VerifiedBackup,
};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};
use time::{OffsetDateTime, macros::format_description};
use uuid::Uuid;

const STAMP: &[time::format_description::FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]-[subsecond digits:3]Z");
const TIERS: [(&str, usize); 3] = [("hourly", 24), ("daily", 14), ("weekly", 8)];

struct Copy {
    path: PathBuf,
    at: OffsetDateTime,
    tier: &'static str,
    rust: bool,
}
fn listing(root: &StorageDirectory) -> Result<Vec<Copy>, StorageError> {
    root.verify()?;
    let mut copies = Vec::new();
    for entry in fs::read_dir(root.path())? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some((stem, kind)) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".sqlite.gz"))
            .and_then(|s| s.rsplit_once('.'))
        else {
            continue;
        };
        let Some(&(tier, _)) = TIERS.iter().find(|(t, _)| *t == kind) else {
            continue;
        };
        let Some((stamp, id)) = stem.split_once("Z-") else {
            continue;
        };
        let (rust, uid) = id.strip_prefix("rust-").map_or((false, id), |s| (true, s));
        if !Uuid::parse_str(uid).is_ok_and(|u| u.hyphenated().to_string() == uid) {
            continue;
        }
        let Ok(date) = time::PrimitiveDateTime::parse(&format!("{stamp}Z"), STAMP) else {
            continue;
        };
        copies.push(Copy {
            path: entry.path(),
            at: date.assume_utc(),
            tier,
            rust,
        });
    }
    copies.sort_by_key(|c| std::cmp::Reverse(c.at));
    Ok(copies)
}

impl EngineStorage {
    /// The live store uses Barge's archives class. Isolated profiles can only address their own backups.
    ///
    /// # Errors
    /// Refuses missing, redirected or fallback archive storage.
    pub fn scheduled_directory(
        home: &Path,
        isolated: &StorageDirectory,
    ) -> Result<StorageDirectory, StorageError> {
        if crate::settings::default_home()? == home {
            StorageDirectory::barge(crate::barge::project_class("archives", "nucleus-backups")?)
        } else {
            Ok(isolated.clone())
        }
    }
}

impl EngineStorage {
    /// List verified scheduled store snapshots in their owning archive directory.
    ///
    /// # Errors
    /// Returns an error when the archives class or its directory is unavailable.
    pub fn scheduled_list(&self) -> Result<Backups, StorageError> {
        let root = Self::scheduled_directory(self.home(), self.backup())?;
        let mut status = Backups {
            root: root.path().into(),
            complete: true,
            issues: 0,
            verified: Vec::new(),
        };
        let mut seen = std::collections::BTreeSet::new();
        for c in listing(&root)? {
            if c.rust && seen.insert(c.at) {
                status.verified.push(VerifiedBackup {
                    id: c
                        .path
                        .file_name()
                        .ok_or(StorageError::Layout)?
                        .to_string_lossy()
                        .into_owned(),
                    created_at: c
                        .at
                        .format(&time::format_description::well_known::Rfc3339)
                        .map_err(|_| StorageError::Layout)?,
                });
            }
        }
        Ok(status)
    }
}

impl Store {
    /// Capture a due database backup, verify the compressed bytes and rotate the UTC tiers.
    ///
    /// # Errors
    /// A failed copy cannot replace a verified recovery point.
    pub fn scheduled_backup(
        database: &StorageDirectory,
        root: &StorageDirectory,
        now_ms: u64,
    ) -> Result<Option<i64>, StoreError> {
        Self::scheduled_backup_with(database, root, now_ms, log_clock_skew)
    }

    fn scheduled_backup_with(
        database: &StorageDirectory,
        root: &StorageDirectory,
        now_ms: u64,
        mut warn: impl FnMut(&str),
    ) -> Result<Option<i64>, StoreError> {
        let mut captured_sequence = None;
        let now = OffsetDateTime::from_unix_timestamp_nanos(i128::from(now_ms) * 1_000_000)
            .map_err(|_| StorageError::Layout)?;
        database.verify()?;
        root.ensure()?;
        let previous = listing(root)?;
        let newest = previous.iter().find(|c| c.rust && c.tier == "hourly");
        if let Some(future) = newest.filter(|c| c.at > now) {
            log_future_backup_once(root.path(), &previous, future, now, &mut warn);
        }
        let latest_valid = previous
            .iter()
            .find(|c| c.rust && c.tier == "hourly" && c.at <= now);
        let hourly =
            if let Some(last) = latest_valid.filter(|c| now - c.at < time::Duration::hours(6)) {
                last.path.clone()
            } else {
                let path = database.path().join("engine.sqlite");
                let verified = Self::verified_copy(
                    &path,
                    root,
                    SCHEMA_VERSION,
                    ".engine-checkpoint-",
                    "integrity_check",
                )?;
                {
                    let snapshot = rusqlite::Connection::open_with_flags(
                        verified.path(),
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )?;
                    captured_sequence = Some(snapshot.query_row(
                        "SELECT coalesce(max(sequence),0) FROM planning_history",
                        [],
                        |r| r.get(0),
                    )?);
                }
                let capture = || -> io::Result<tempfile::NamedTempFile> {
                    let mut packed = tempfile::NamedTempFile::new_in(root.path())?;
                    let mut original = verified.reopen()?;
                    let mut encoder = GzEncoder::new(packed.as_file_mut(), Compression::fast());
                    io::copy(&mut original, &mut encoder)?;
                    nucleus_core::durability::sync_all(encoder.finish()?)?;
                    original.rewind()?;
                    if digest(original)? != digest(MultiGzDecoder::new(packed.reopen()?))? {
                        return Err(io::Error::other("compressed database digest mismatch"));
                    }
                    Ok(packed)
                };
                let packed = capture().map_err(StorageError::from)?;
                let stamp = now.format(STAMP).map_err(|_| StorageError::Layout)?;
                let target = root
                    .path()
                    .join(format!("{stamp}-rust-{}.hourly.sqlite.gz", Uuid::new_v4()));
                root.verify()?;
                packed
                    .persist_noclobber(&target)
                    .map_err(|e| StorageError::from(e.error))?;
                target
            };
        // Reconstruct an interrupted rotation from its published hourly file.
        let all = listing(root)?;
        let at = all
            .iter()
            .find(|c| c.path == hourly)
            .ok_or(StoreError::UpgradeBackup)?
            .at;
        for tier in ["daily", "weekly"] {
            if !all.iter().any(|c| {
                c.tier == tier
                    && if tier == "daily" {
                        c.at.date() == at.date()
                    } else {
                        c.at.to_iso_week_date().0 == at.to_iso_week_date().0
                            && c.at.iso_week() == at.iso_week()
                    }
            }) {
                let stem = hourly
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.strip_suffix(".hourly.sqlite.gz"))
                    .ok_or(StorageError::Layout)?;
                let target = root.path().join(format!("{stem}.{tier}.sqlite.gz"));
                root.verify()?;
                link_copy(&hourly, &target).map_err(StorageError::from)?;
            }
        }
        let all = listing(root)?;
        for (tier, keep) in TIERS {
            for stale in all.iter().filter(|c| c.tier == tier).skip(keep) {
                root.verify()?;
                fs::remove_file(&stale.path).map_err(StorageError::from)?;
            }
        }
        File::open(root.path())
            .and_then(|d| nucleus_core::durability::sync_all(&d))
            .map_err(StorageError::from)?;
        Ok(captured_sequence)
    }
}

fn digest(mut reader: impl Read) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(hash.finalize().into()),
            Ok(count) => hash.update(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn link_copy(source: &Path, target: &Path) -> io::Result<()> {
    if let Err(e) = fs::hard_link(source, target) {
        if e.kind() == io::ErrorKind::AlreadyExists {
            return Err(e);
        }
        let mut tmp = tempfile::NamedTempFile::new_in(
            target
                .parent()
                .ok_or_else(|| io::Error::other("missing archive directory"))?,
        )?;
        io::copy(&mut File::open(source)?, tmp.as_file_mut())?;
        tmp.flush()?;
        nucleus_core::durability::sync_all(tmp.as_file())?;
        tmp.persist_noclobber(target).map_err(|e| e.error)?;
    }
    Ok(())
}

static CLOCK_SKEW_LOGGED: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn log_future_backup_once(
    root: &Path,
    previous: &[Copy],
    future: &Copy,
    now: OffsetDateTime,
    warn: &mut impl FnMut(&str),
) {
    let mut logged = CLOCK_SKEW_LOGGED
        .lock()
        .expect("clock skew log lock poisoned");
    logged.retain(|path| !path.starts_with(root) || previous.iter().any(|copy| copy.path == *path));
    if logged.insert(future.path.clone()) {
        let name = future
            .path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("<unknown>");
        warn(&format!(
            "scheduled backup {name} has future timestamp {} (current time {})",
            future.at, now
        ));
    }
}

fn log_clock_skew(message: &str) {
    if log::log_enabled!(target: "nucleus::serve", log::Level::Warn) {
        log::warn!(target: "nucleus::serve", "{message}");
    } else {
        eprintln!("{} {message}", OffsetDateTime::now_utc());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EngineStorage, settings::test_storage};

    #[test]
    fn future_dated_newest_backup_captures_and_logs_clock_skew_once() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let engine_home = root.join("engine");
        let storage = test_storage(&engine_home);
        let _store = Store::open(&storage).unwrap();
        let database = storage.database();
        let archives = StorageDirectory::native(root.join("archives")).unwrap();
        archives.ensure().unwrap();
        let future_name = format!(
            "2099-01-01T00-00-00-000Z-rust-{}.hourly.sqlite.gz",
            Uuid::new_v4()
        );
        fs::write(archives.path().join(&future_name), b"future-fixture").unwrap();

        let mut warnings = Vec::new();
        let at_ms = 1_795_612_000_000;
        let first = Store::scheduled_backup_with(database, &archives, at_ms, |msg| {
            warnings.push(msg.to_owned());
        })
        .unwrap();
        assert!(
            first.is_some(),
            "future newest backup must not suppress capture"
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(&future_name));
        assert!(warnings[0].contains("2099-01-01"));

        let second = Store::scheduled_backup_with(database, &archives, at_ms + 1_000, |msg| {
            warnings.push(msg.to_owned());
        })
        .unwrap();
        assert!(
            second.is_none(),
            "recent non-future backup must still enforce the six-hour throttle"
        );
        assert_eq!(warnings.len(), 1, "clock skew warning must be logged once");

        let third =
            Store::scheduled_backup_with(database, &archives, at_ms + 6 * 3_600_000, |msg| {
                warnings.push(msg.to_owned());
            })
            .unwrap();
        assert!(
            third.is_some(),
            "capture resumes after six hours even while future backup stays newest"
        );
        assert_eq!(warnings.len(), 1, "clock skew warning must be logged once");

        let resolved = EngineStorage::scheduled_directory(&engine_home, &archives).unwrap();
        assert_eq!(resolved.path(), archives.path());
    }

    #[test]
    fn future_dated_newest_backup_logs_once_when_recent_backup_suppresses_capture() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let storage = test_storage(&root.join("engine"));
        let _store = Store::open(&storage).unwrap();
        let database = storage.database();
        let archives = StorageDirectory::native(root.join("archives")).unwrap();
        archives.ensure().unwrap();

        let at_ms = 1_795_612_000_000;
        assert!(
            Store::scheduled_backup_with(database, &archives, at_ms, |_| {})
                .unwrap()
                .is_some()
        );

        let future_name = format!(
            "2099-01-01T00-00-00-000Z-rust-{}.hourly.sqlite.gz",
            Uuid::new_v4()
        );
        fs::write(archives.path().join(&future_name), b"future-fixture").unwrap();

        let mut warnings = Vec::new();
        assert!(
            Store::scheduled_backup_with(database, &archives, at_ms + 1_000, |msg| {
                warnings.push(msg.to_owned());
            })
            .unwrap()
            .is_none()
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(&future_name));

        assert!(
            Store::scheduled_backup_with(database, &archives, at_ms + 2_000, |msg| {
                warnings.push(msg.to_owned());
            })
            .unwrap()
            .is_none()
        );
        assert_eq!(warnings.len(), 1);
    }
}
