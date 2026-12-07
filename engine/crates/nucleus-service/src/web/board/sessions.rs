use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    time::Duration,
};
#[cfg(test)]
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::ThreadId,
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

pub(super) enum AuthStep {
    Hit {
        session: Session,
        schedule_flush: bool,
    },
    RefreshNeeded,
}

pub(super) enum RefreshPlan {
    Hit {
        session: Session,
        schedule_flush: bool,
    },
    Write {
        session: Session,
        pending: PendingPublish,
    },
}

pub(super) struct PendingPublish {
    directory: StorageDirectory,
    entries: BTreeMap<String, Session>,
    pub(super) base_generation: u64,
    #[cfg(test)]
    fail_directory_sync: bool,
    #[cfg(test)]
    write_hook: Option<SessionWriteHook>,
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SessionWriteHook {
    inner: Arc<SessionWriteHookInner>,
}

#[cfg(test)]
#[derive(Default)]
struct SessionWriteHookInner {
    state: Mutex<SessionWriteGate>,
    condvar: Condvar,
}

#[cfg(test)]
#[derive(Default)]
struct SessionWriteGate {
    paused: bool,
    entered: usize,
    completed: usize,
    sync_writes: usize,
    threads: Vec<ThreadId>,
}

#[cfg(test)]
impl SessionWriteHook {
    pub(crate) fn pause(&self) {
        let mut gate = self.inner.state.lock().expect("write hook");
        gate.paused = true;
    }

    pub(crate) fn resume(&self) {
        let mut gate = self.inner.state.lock().expect("write hook");
        gate.paused = false;
        self.inner.condvar.notify_all();
    }

    pub(crate) async fn wait_entered(&self, target: usize, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.inner.state.lock().expect("write hook").entered >= target {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    pub(crate) fn snapshot(&self) -> (usize, usize, usize, Vec<ThreadId>) {
        let gate = self.inner.state.lock().expect("write hook");
        (
            gate.entered,
            gate.completed,
            gate.sync_writes,
            gate.threads.clone(),
        )
    }

    fn before_write(&self, sync: bool) {
        let mut gate = self.inner.state.lock().expect("write hook");
        gate.entered += 1;
        gate.threads.push(std::thread::current().id());
        if sync {
            gate.sync_writes += 1;
        }
        self.inner.condvar.notify_all();
        while gate.paused {
            gate = self.inner.condvar.wait(gate).expect("write hook wait");
        }
    }

    fn after_write(&self) {
        let mut gate = self.inner.state.lock().expect("write hook");
        gate.completed += 1;
        self.inner.condvar.notify_all();
    }
}

pub(super) struct SessionStore {
    directory: StorageDirectory,
    entries: BTreeMap<String, Session>,
    generation: u64,
    persisted_generation: u64,
    flush_active: bool,
    #[cfg(test)]
    pub(super) fail_directory_sync: bool,
    #[cfg(test)]
    pub(super) write_hook: Option<SessionWriteHook>,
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
            generation: 0,
            persisted_generation: 0,
            flush_active: false,
            #[cfg(test)]
            fail_directory_sync: false,
            #[cfg(test)]
            write_hook: None,
        };
        store.prune(now);
        Ok(store)
    }

    fn prune(&mut self, now: u64) {
        self.entries.retain(|_, session| session.expires_at > now);
    }

    fn pending_publish(&self, entries: BTreeMap<String, Session>) -> PendingPublish {
        PendingPublish {
            directory: self.directory.clone(),
            entries,
            base_generation: self.generation,
            #[cfg(test)]
            fail_directory_sync: self.fail_directory_sync,
            #[cfg(test)]
            write_hook: self.write_hook.clone(),
        }
    }

    pub(super) fn needs_flush(&self) -> bool {
        self.persisted_generation < self.generation
    }

    pub(super) fn clear_flush_active(&mut self) {
        self.flush_active = false;
    }

    /// Authenticate a cookie purely in memory for non-renewing requests,
    /// scheduling a coalesced background flush only when `last_used_at` advances.
    pub(super) fn authenticate_in_memory(&mut self, key: &[u8; 32], now: u64) -> Option<AuthStep> {
        let key_digest = digest(key);
        let expires_at = self
            .entries
            .get(&key_digest)
            .filter(|session| session.expires_at > now)?
            .expires_at;
        if expires_at <= now + IDLE_MS - REFRESH_MS {
            return Some(AuthStep::RefreshNeeded);
        }
        let (session, schedule_flush) = self.record_hit_in_memory(&key_digest, now)?;
        Some(AuthStep::Hit {
            session,
            schedule_flush,
        })
    }

    fn record_hit_in_memory(&mut self, key_digest: &str, now: u64) -> Option<(Session, bool)> {
        let session = self
            .entries
            .get_mut(key_digest)
            .filter(|session| session.expires_at > now)?;
        if now > session.last_used_at {
            session.last_used_at = now;
            self.generation += 1;
        }
        let session = session.clone();
        let schedule_flush = self.persisted_generation < self.generation && !self.flush_active;
        if schedule_flush {
            self.flush_active = true;
        }
        Some((session, schedule_flush))
    }

    /// Snapshot a durable renewal after acquiring the disk serialization lock.
    pub(super) fn prepare_refresh(&mut self, key: &[u8; 32], now: u64) -> Option<RefreshPlan> {
        let key_digest = digest(key);
        let expires_at = self
            .entries
            .get(&key_digest)
            .filter(|session| session.expires_at > now)?
            .expires_at;
        if expires_at > now + IDLE_MS - REFRESH_MS {
            let (session, schedule_flush) = self.record_hit_in_memory(&key_digest, now)?;
            return Some(RefreshPlan::Hit {
                session,
                schedule_flush,
            });
        }
        let mut entries = self.entries.clone();
        entries.retain(|_, session| session.expires_at > now);
        let session = entries.get_mut(&key_digest)?;
        session.expires_at = now + IDLE_MS;
        session.last_used_at = now;
        let session = session.clone();
        Some(RefreshPlan::Write {
            session,
            pending: self.pending_publish(entries),
        })
    }

    /// Snapshot a new pairing after reclaiming expired and least recently used entries.
    pub(super) fn prepare_insert(
        &self,
        key: &[u8; 32],
        authority: Authority,
        scope: ControllerScope,
        now: u64,
        limit: usize,
    ) -> (usize, PendingPublish) {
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
        (evicted, self.pending_publish(entries))
    }

    pub(super) fn prepare_revoke(&self) -> PendingPublish {
        self.pending_publish(BTreeMap::new())
    }

    pub(super) fn prepare_flush(&self) -> Option<PendingPublish> {
        self.needs_flush()
            .then(|| self.pending_publish(self.entries.clone()))
    }

    /// Commit a published snapshot, preserving any newer `last_used_at`
    /// recorded in memory while the disk write was in flight. Returns whether a
    /// background flush should be spawned for those newer touches.
    pub(super) fn commit_entries(
        &mut self,
        mut entries: BTreeMap<String, Session>,
        base_generation: u64,
    ) -> bool {
        if self.generation == base_generation {
            self.entries = entries;
            self.generation += 1;
            self.persisted_generation = self.generation;
            return false;
        }
        for (key, session) in &mut entries {
            if let Some(current) = self.entries.get(key) {
                session.last_used_at = session.last_used_at.max(current.last_used_at);
            }
        }
        self.entries = entries;
        self.generation += 1;
        let schedule_flush = !self.flush_active;
        if schedule_flush {
            self.flush_active = true;
        }
        schedule_flush
    }

    pub(super) fn commit_revoke(&mut self, now: u64) -> usize {
        let revoked = self.entries.values().filter(|s| s.expires_at > now).count();
        self.entries.clear();
        self.generation += 1;
        self.persisted_generation = self.generation;
        revoked
    }

    pub(super) fn mark_flushed(&mut self, target_generation: u64) {
        self.persisted_generation = self.persisted_generation.max(target_generation);
    }

    #[cfg(test)]
    pub(super) fn prepare_age_session_for_test(
        &self,
        key: &[u8; 32],
        expires_at: u64,
    ) -> PendingPublish {
        let key_digest = digest(key);
        let mut entries = self.entries.clone();
        let entry = entries.get_mut(&key_digest).expect("missing session");
        entry.expires_at = expires_at;
        self.pending_publish(entries)
    }

    #[cfg(test)]
    pub fn insert(
        &mut self,
        key: &[u8; 32],
        authority: Authority,
        scope: ControllerScope,
        now: u64,
        limit: usize,
    ) -> io::Result<(usize, io::Result<()>)> {
        let (evicted, pending) = self.prepare_insert(key, authority, scope, now, limit);
        let base_generation = pending.base_generation;
        let (entries, synced) = publish_pending(pending, true)?;
        let _ = self.commit_entries(entries, base_generation);
        Ok((evicted, synced))
    }

    #[cfg(test)]
    pub fn authenticate(
        &mut self,
        key: &[u8; 32],
        now: u64,
    ) -> io::Result<Option<(Session, bool)>> {
        match self.authenticate_in_memory(key, now) {
            None => Ok(None),
            Some(AuthStep::Hit { session, .. }) => {
                self.flush_sync()?;
                Ok(Some((session, false)))
            }
            Some(AuthStep::RefreshNeeded) => match self.prepare_refresh(key, now) {
                None => Ok(None),
                Some(RefreshPlan::Hit { session, .. }) => {
                    self.flush_sync()?;
                    Ok(Some((session, false)))
                }
                Some(RefreshPlan::Write { session, pending }) => {
                    let base_generation = pending.base_generation;
                    let (entries, synced) = publish_pending(pending, true)?;
                    let _ = self.commit_entries(entries, base_generation);
                    synced?;
                    Ok(Some((session, true)))
                }
            },
        }
    }

    #[cfg(test)]
    fn flush_sync(&mut self) -> io::Result<()> {
        while let Some(pending) = self.prepare_flush() {
            let target = pending.base_generation;
            let (_, synced) = publish_pending(pending, false)?;
            synced?;
            self.mark_flushed(target);
        }
        self.flush_active = false;
        Ok(())
    }
}

pub(super) async fn publish_pending_async(
    pending: PendingPublish,
    sync: bool,
) -> io::Result<(BTreeMap<String, Session>, io::Result<()>)> {
    tokio::task::spawn_blocking(move || publish_pending(pending, sync))
        .await
        .map_err(|error| io::Error::other(format!("session persistence task failed: {error}")))?
}

fn publish_pending(
    pending: PendingPublish,
    sync: bool,
) -> io::Result<(BTreeMap<String, Session>, io::Result<()>)> {
    #[cfg(test)]
    if let Some(hook) = &pending.write_hook {
        hook.before_write(sync);
    }
    let result = write_session_file(&pending, sync);
    #[cfg(test)]
    if let Some(hook) = &pending.write_hook {
        hook.after_write();
    }
    result.map(|synced| (pending.entries, synced))
}

fn write_session_file(pending: &PendingPublish, sync: bool) -> io::Result<io::Result<()>> {
    pending.directory.verify().map_err(io::Error::other)?;
    let root = pending.directory.path();
    let directory = File::open(root)?;
    let mut stage = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut stage, &pending.entries)?;
    if sync {
        nucleus_core::durability::sync_all(stage.as_file())?;
    }
    stage
        .persist(root.join(FILE))
        .map_err(|error| error.error)?;
    #[cfg(test)]
    if sync && pending.fail_directory_sync {
        return Ok(Err(io::Error::other("synthetic directory sync failure")));
    }
    Ok(if sync {
        nucleus_core::durability::sync_all(&directory)
    } else {
        Ok(())
    })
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
    nucleus_core::enable_test_fsync_elision!();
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
    nucleus_core::enable_test_fsync_elision!();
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
    nucleus_core::enable_test_fsync_elision!();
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
    nucleus_core::enable_test_fsync_elision!();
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
