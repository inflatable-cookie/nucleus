use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    time::Duration,
};

use nucleus_core::Authority;
use nucleus_store::StorageDirectory;
use rustix::{
    fs::{FileType, Mode, OFlags, fstat, open},
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ControllerScope;

pub(super) const IDLE: Duration = Duration::from_hours(30 * 24);
const IDLE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const REFRESH_MS: u64 = 24 * 60 * 60 * 1_000;
const LIMIT: u64 = 128 * 1024;
const FILE: &str = "web-sessions.json";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Session {
    pub authority: Authority,
    pub scope: ControllerScope,
    pub expires_at: u64,
    // Written by every authenticated use. Files from before it existed read 0,
    // and the renewal time bounds last use for them.
    #[serde(default)]
    pub last_used_at: u64,
}

pub(super) struct SessionStore {
    directory: StorageDirectory,
    entries: BTreeMap<String, Session>,
    #[cfg(test)]
    pub(super) fail_directory_sync: bool,
}

impl SessionStore {
    pub fn open(directory: StorageDirectory, now: u64) -> io::Result<Self> {
        directory.verify().map_err(io::Error::other)?;
        let entries = match open(
            directory.path().join(FILE),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let metadata = fstat(&fd)?;
                if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile
                    || metadata.st_uid != geteuid().as_raw()
                    || Mode::from_raw_mode(metadata.st_mode).intersects(Mode::RWXG | Mode::RWXO)
                {
                    return Err(io::Error::other(
                        "the board session file must be owner-only",
                    ));
                }
                let mut bytes = Vec::new();
                File::from(fd).take(LIMIT + 1).read_to_end(&mut bytes)?;
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > LIMIT {
                    return Err(io::Error::other(
                        "the board session file exceeds its size limit",
                    ));
                }
                serde_json::from_slice::<BTreeMap<String, Session>>(&bytes)?
            }
            Err(rustix::io::Errno::NOENT) => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        let mut store = Self {
            directory,
            entries,
            #[cfg(test)]
            fail_directory_sync: false,
        };
        store.prune(now);
        Ok(store)
    }

    fn prune(&mut self, now: u64) {
        self.entries.retain(|_, session| session.expires_at > now);
    }

    /// Store a new session, reclaiming capacity first when `limit` is reached.
    /// Stale sessions expire, then the least recently used sessions are removed
    /// in the same commit. Returns how many live sessions were evicted and the
    /// directory sync result after publishing the updated session file.
    pub fn insert(
        &mut self,
        key: &[u8; 32],
        authority: Authority,
        scope: ControllerScope,
        now: u64,
        limit: usize,
    ) -> io::Result<(usize, io::Result<()>)> {
        let mut entries = self.entries.clone();
        entries.retain(|_, session| session.expires_at > now);
        let mut evicted = 0;
        while entries.len() >= limit {
            let Some(oldest) = least_recently_used(&entries) else {
                break;
            };
            entries.remove(&oldest);
            evicted += 1;
        }
        entries.insert(
            digest(key),
            Session {
                authority,
                scope,
                expires_at: now + IDLE_MS,
                last_used_at: now,
            },
        );
        Ok((evicted, self.publish(entries, true)?))
    }

    pub fn authenticate(
        &mut self,
        key: &[u8; 32],
        now: u64,
    ) -> io::Result<Option<(Session, bool)>> {
        let key = digest(key);
        let Some(mut session) = self
            .entries
            .get(&key)
            .filter(|session| session.expires_at > now)
            .cloned()
        else {
            return Ok(None);
        };
        let refresh = session.expires_at <= now + IDLE_MS - REFRESH_MS;
        if refresh {
            self.prune(now);
            session.expires_at = now + IDLE_MS;
        }
        session.last_used_at = now;
        let mut entries = self.entries.clone();
        entries.insert(key, session.clone());
        // Every use is written so eviction order survives a restart. Only renewals
        // wait for the disk to sync; a crash can lose the order of the last few uses.
        self.publish(entries, refresh)??;
        Ok(Some((session, refresh)))
    }

    /// Separate refusal to publish from failure to sync the published revocation.
    pub fn revoke(&mut self, now: u64) -> io::Result<(usize, io::Result<()>)> {
        let revoked = self.entries.values().filter(|s| s.expires_at > now).count();
        Ok((revoked, self.publish(BTreeMap::new(), true)?))
    }

    fn publish(
        &mut self,
        entries: BTreeMap<String, Session>,
        sync: bool,
    ) -> io::Result<io::Result<()>> {
        self.directory.verify().map_err(io::Error::other)?;
        let root = self.directory.path();
        let directory = File::open(root)?;
        let mut stage = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer(&mut stage, &entries)?;
        if sync {
            nucleus_core::durability::sync_all(stage.as_file())?;
        }
        stage
            .persist(root.join(FILE))
            .map_err(|error| error.error)?;
        self.entries = entries;
        #[cfg(test)]
        if sync && self.fail_directory_sync {
            return Ok(Err(io::Error::other("synthetic directory sync failure")));
        }
        Ok(if sync {
            nucleus_core::durability::sync_all(&directory)
        } else {
            Ok(())
        })
    }
}

fn digest(key: &[u8; 32]) -> String {
    hex::encode(Sha256::digest(key))
}

/// Last use is the recorded use. The renewal time bounds it for files written
/// before uses were recorded.
fn last_use(session: &Session) -> u64 {
    session
        .last_used_at
        .max(session.expires_at.saturating_sub(IDLE_MS))
}

fn least_recently_used(entries: &BTreeMap<String, Session>) -> Option<String> {
    entries
        .iter()
        .min_by_key(|(_, session)| last_use(session))
        .map(|(key, _)| key.clone())
}

#[test]
fn session_slides_after_one_day_of_activity_and_expires_after_thirty_days_idle() {
    nucleus_core::durability::enable_test_fsync_elision();
    let home = tempfile::tempdir().unwrap();
    let settings = nucleus_store::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
    let storage = settings.configured_storage().unwrap();
    let directory = storage.database();
    directory.ensure().unwrap();
    let mut store = SessionStore::open(directory.clone(), 0).unwrap();
    let key = [7; 32];
    let authority = Authority::Operator {
        actor: "operator".into(),
    };
    let (evicted, synced) = store
        .insert(&key, authority, ControllerScope::default(), 0, 64)
        .unwrap();
    synced.unwrap();
    assert_eq!(evicted, 0);
    assert!(!store.authenticate(&key, REFRESH_MS - 1).unwrap().unwrap().1);
    assert!(store.authenticate(&key, REFRESH_MS).unwrap().unwrap().1);
    let expires = IDLE_MS + REFRESH_MS;
    let store = SessionStore::open(directory.clone(), expires - 1).unwrap();
    assert_eq!(store.entries[&digest(&key)].expires_at, expires);
    assert!(
        SessionStore::open(directory.clone(), expires)
            .unwrap()
            .entries
            .is_empty()
    );
}

#[test]
fn a_full_store_of_stale_sessions_accepts_a_new_pairing_without_eviction() {
    const CAPACITY: usize = 64;
    nucleus_core::durability::enable_test_fsync_elision();
    let home = tempfile::tempdir().unwrap();
    let settings = nucleus_store::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
    let storage = settings.configured_storage().unwrap();
    let directory = storage.database();
    directory.ensure().unwrap();
    let mut store = SessionStore::open(directory.clone(), 0).unwrap();
    // Sixty-four keys fill a store whose limit is CAPACITY.
    for n in 1..=64_u8 {
        let (_, synced) = store
            .insert(
                &[n; 32],
                Authority::Operator {
                    actor: "operator".into(),
                },
                ControllerScope::default(),
                u64::from(n),
                CAPACITY,
            )
            .unwrap();
        synced.unwrap();
    }
    let (evicted, synced) = store
        .insert(
            &[65; 32],
            Authority::Operator {
                actor: "operator".into(),
            },
            ControllerScope::default(),
            IDLE_MS + 100,
            CAPACITY,
        )
        .unwrap();
    synced.unwrap();
    assert_eq!(evicted, 0);
    assert_eq!(store.entries.len(), 1);
}

#[test]
fn eviction_order_survives_a_restart() {
    const CAPACITY: usize = 64;
    nucleus_core::durability::enable_test_fsync_elision();
    let home = tempfile::tempdir().unwrap();
    let settings = nucleus_store::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
    let storage = settings.configured_storage().unwrap();
    let directory = storage.database();
    directory.ensure().unwrap();
    let mut store = SessionStore::open(directory.clone(), 0).unwrap();
    let key = |n: u8| [n; 32];
    for n in 1..=64_u8 {
        let (_, synced) = store
            .insert(
                &key(n),
                Authority::Operator {
                    actor: "operator".into(),
                },
                ControllerScope::default(),
                u64::from(n),
                CAPACITY,
            )
            .unwrap();
        synced.unwrap();
    }
    // Device 1 was paired first but used most recently. The restart must keep that.
    assert!(store.authenticate(&key(1), 1_000).unwrap().is_some());
    let mut store = SessionStore::open(directory.clone(), 1_500).unwrap();
    let (evicted, synced) = store
        .insert(
            &key(65),
            Authority::Operator {
                actor: "operator".into(),
            },
            ControllerScope::default(),
            2_000,
            CAPACITY,
        )
        .unwrap();
    synced.unwrap();
    assert_eq!(evicted, 1);
    assert!(store.authenticate(&key(1), 2_001).unwrap().is_some());
    assert!(store.authenticate(&key(2), 2_001).unwrap().is_none());
}

#[test]
fn insert_distinguishes_pre_rename_error_from_directory_sync_failure() {
    const CAPACITY: usize = 2;
    nucleus_core::durability::enable_test_fsync_elision();
    let home = tempfile::tempdir().unwrap();
    let settings = nucleus_store::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
    let storage = settings.configured_storage().unwrap();
    let directory = storage.database();
    directory.ensure().unwrap();
    let mut store = SessionStore::open(directory.clone(), 0).unwrap();
    let authority = Authority::Operator {
        actor: "operator".into(),
    };
    for n in 1..=2_u8 {
        let (_, synced) = store
            .insert(
                &[n; 32],
                authority.clone(),
                ControllerScope::default(),
                u64::from(n),
                CAPACITY,
            )
            .unwrap();
        synced.unwrap();
    }

    let file = directory.path().join(FILE);
    let backup = file.with_extension("backup");
    std::fs::rename(&file, &backup).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(
        store
            .insert(
                &[3; 32],
                authority.clone(),
                ControllerScope::default(),
                10,
                CAPACITY
            )
            .is_err()
    );
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(backup, &file).unwrap();
    assert!(store.authenticate(&[1; 32], 11).unwrap().is_some());
    assert!(store.authenticate(&[2; 32], 12).unwrap().is_some());
    assert!(store.authenticate(&[3; 32], 12).unwrap().is_none());

    store.fail_directory_sync = true;
    let (evicted, synced) = store
        .insert(
            &[3; 32],
            authority,
            ControllerScope::default(),
            20,
            CAPACITY,
        )
        .unwrap();
    assert_eq!(evicted, 1);
    assert!(synced.is_err());
    assert!(store.authenticate(&[1; 32], 21).unwrap().is_none());
    assert!(store.authenticate(&[2; 32], 21).unwrap().is_some());
    assert!(store.authenticate(&[3; 32], 21).unwrap().is_some());
}
