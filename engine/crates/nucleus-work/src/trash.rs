use std::{
    ffi::OsString,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant, UNIX_EPOCH},
};

use nucleus_store::StorageDirectory;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat, unlinkat};

use crate::{
    WorkError,
    custody::{missing, path_stamp, read_regular_file, stamp},
};

pub(super) const TRASH: &str = ".trash";
pub(super) const TRASH_CHECKOUT: &str = "checkout";
pub(super) const TRASH_MARKER: &str = ".nucleus-trash";
const TRASH_RETENTION_MS: u64 = 60 * 60 * 1000;

// Yield between deletion batches so checkout launches can take priority.
const TRASH_BATCH_TIME: Duration = Duration::from_secs(10);

pub(super) fn trash_stamp(name: &str, entry: &fs::Metadata, checkout: &fs::Metadata) -> String {
    format!(
        "nucleus checkout trash {name} {} {}\n",
        entry.ino(),
        checkout.ino()
    )
}

pub(super) fn owns_stamp(marker: &Path, expected: &str) -> bool {
    read_regular_file(marker, expected.len() as u64)
        .is_ok_and(|bytes| bytes.is_some_and(|stamp| stamp == expected.as_bytes()))
}

pub(super) fn verified_trash_stamp(
    marker: &Path,
    name: &str,
    entry: &fs::Metadata,
    checkout: Option<&fs::Metadata>,
) -> Option<Vec<u8>> {
    read_directory_stamp(
        marker,
        &format!("nucleus checkout trash {name} "),
        &[Some(entry.ino()), checkout.map(MetadataExt::ino)],
    )
}

// The caller checks the live device. Legacy markers carry a mount-local dev
// before each inode, which can change when the same volume comes back.
pub(super) fn read_directory_stamp(
    marker: &Path,
    prefix: &str,
    inodes: &[Option<u64>],
) -> Option<Vec<u8>> {
    // Each legacy field can hold two decimal u64s, a colon and a separator.
    let bytes = read_regular_file(marker, (prefix.len() + 42 * inodes.len()) as u64).ok()??;
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut fields = text.strip_prefix(prefix)?.strip_suffix('\n')?.split(' ');
    for expected in inodes {
        let field = fields.next()?;
        let inode = match field.split_once(':') {
            Some((device, inode)) => {
                device.parse::<u64>().ok()?;
                inode
            }
            None => field,
        };
        let inode = inode.parse::<u64>().ok()?;
        if expected.is_some_and(|expected| inode != expected) {
            return None;
        }
    }
    fields.next().is_none().then_some(bytes)
}

pub(super) fn trash_name(name: &str) -> Option<(&str, u64)> {
    let (prefix, _) = name.rsplit_once('-')?;
    let (task, at) = prefix.rsplit_once('-')?;
    Some((task, at.parse().ok()?))
}

/// Return the obligation whose resolution must be durable before trash is pruned.
#[must_use]
pub fn trash_cleanup_obligation(entry: &Path) -> Option<i64> {
    let (prefix, _) = trash_name(entry.file_name()?.to_str()?)?;
    prefix.rsplit_once('~')?.1.parse().ok()
}

pub(super) fn clear_trash_marker(entry: &Path) {
    let _ = fs::remove_file(entry.join(TRASH_MARKER));
    let _ = fs::remove_dir(entry);
}

/// Position for continuing a sweep past slow or failing entries.
#[derive(Debug, Default)]
pub struct TrashPruneCursor {
    after: Option<(u64, OsString)>,
}

/// Result of one bounded trash sweep.
#[derive(Debug, Default)]
pub struct TrashPrune {
    /// More entries or an interrupted removal warrant another prompt sweep.
    pub more: bool,
    /// Failures encountered while scanning entries, for logging and later retry.
    pub failures: Vec<String>,
    /// Expired entries skipped because their ownership could not be verified.
    pub verification_skips: usize,
    /// Trash entries removed completely in this sweep.
    pub removed_entries: usize,
    /// Logical bytes of regular checkout files unlinked in this sweep.
    pub reclaimed_bytes: u64,
}

/// Remove owned trash entries at least one hour old when the caller clears their custody.
///
/// # Errors
/// Returns an error if the work root cannot be read or verified, or if entries fail.
pub fn prune_trash(
    work: &StorageDirectory,
    now_ms: u64,
    can_remove: impl FnMut(&Path) -> bool,
) -> Result<(), WorkError> {
    let result = prune_trash_batch(work, now_ms, &mut TrashPruneCursor::default(), can_remove)?;
    if result.failures.is_empty() {
        Ok(())
    } else {
        Err(WorkError::TrashPrune(result.failures.join(", ")))
    }
}

/// Prune one bounded batch, retaining failures and whether progress merits another sweep.
///
/// # Errors
/// Returns an error if the work root cannot be read or verified.
pub fn prune_trash_batch(
    work: &StorageDirectory,
    now_ms: u64,
    cursor: &mut TrashPruneCursor,
    mut can_remove: impl FnMut(&Path) -> bool,
) -> Result<TrashPrune, WorkError> {
    prune_trash_batch_with_budget(work, now_ms, cursor, &mut can_remove, TRASH_BATCH_TIME)
}

fn prune_trash_batch_with_budget(
    work: &StorageDirectory,
    now_ms: u64,
    cursor: &mut TrashPruneCursor,
    can_remove: &mut impl FnMut(&Path) -> bool,
    budget: Duration,
) -> Result<TrashPrune, WorkError> {
    let root = work.path().join(TRASH);
    if missing(&root)? {
        cursor.after = None;
        return Ok(TrashPrune::default());
    }
    work.verify()?;
    let device = work.path().metadata()?.dev();
    let root_info = root.symlink_metadata()?;
    if !root_info.is_dir() || root_info.dev() != device {
        return Err(WorkError::WrongCheckout);
    }
    let mut entries = fs::read_dir(&root)?.collect::<Result<Vec<_>, _>>()?;
    let key = |entry: &fs::DirEntry| {
        let name = entry.file_name();
        let timestamp = name.to_str().and_then(trash_name).map(|(_, at)| at);
        (timestamp.unwrap_or(u64::MAX), name)
    };
    entries.sort_by_key(&key);
    let after = cursor.after.clone();
    let mut result = TrashPrune::default();
    let mut deadline = None;
    for entry in entries {
        let entry_key = key(&entry);
        if after.as_ref().is_some_and(|after| entry_key <= *after) {
            continue;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            result.more = true;
            return Ok(result);
        }
        match prune_trash_entry(
            &entry,
            device,
            now_ms,
            can_remove,
            &mut deadline,
            budget,
            &mut result.reclaimed_bytes,
        ) {
            Ok(TrashEntry::Completed) => {
                result.removed_entries += 1;
                cursor.after = Some(entry_key);
                result.more = true;
                return Ok(result);
            }
            Ok(TrashEntry::Yielded) => {
                result.more = true;
                return Ok(result);
            }
            Ok(TrashEntry::Skipped) => {}
            Ok(TrashEntry::Unverified) => result.verification_skips += 1,
            Err(error) => {
                cursor.after = Some(entry_key);
                result
                    .failures
                    .push(format!("{}: {error}", entry.path().display()));
            }
        }
    }
    cursor.after = None;
    Ok(result)
}

enum TrashEntry {
    Skipped,
    Unverified,
    Completed,
    Yielded,
}

fn prune_trash_entry(
    entry: &fs::DirEntry,
    device: u64,
    now_ms: u64,
    can_remove: &mut impl FnMut(&Path) -> bool,
    deadline: &mut Option<Instant>,
    budget: Duration,
    reclaimed_bytes: &mut u64,
) -> std::io::Result<TrashEntry> {
    let name = entry.file_name();
    let Some(name) = name.to_str() else {
        return Ok(TrashEntry::Skipped);
    };
    let Some((_, at)) = trash_name(name) else {
        return Ok(TrashEntry::Skipped);
    };
    if now_ms.saturating_sub(at) < TRASH_RETENTION_MS {
        return Ok(TrashEntry::Skipped);
    }
    let entry_path = entry.path();
    if path_stamp(&entry_path.with_extension("pending"))?.is_some() {
        return Ok(TrashEntry::Skipped);
    }
    let entry_info = match entry_path.symlink_metadata() {
        Ok(info) => info,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(TrashEntry::Skipped),
        Err(error) => return Err(error),
    };
    // The reservation may be much older than the rename into this directory.
    let settled = entry_info
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    if Duration::from_millis(now_ms).saturating_sub(settled)
        < Duration::from_millis(TRASH_RETENTION_MS)
    {
        return Ok(TrashEntry::Skipped);
    }
    if !entry_info.is_dir() || entry_info.dev() != device {
        return Ok(TrashEntry::Unverified);
    }
    let checkout = entry_path.join(TRASH_CHECKOUT);
    let checkout_info = match checkout.symlink_metadata() {
        Ok(info) if info.is_dir() && info.dev() == device => Some(info),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Ok(_) => return Ok(TrashEntry::Unverified),
        Err(error) => return Err(error),
    };
    let marker = entry_path.join(TRASH_MARKER);
    let Some(proof) = verified_trash_stamp(&marker, name, &entry_info, checkout_info.as_ref())
    else {
        return Ok(TrashEntry::Unverified);
    };
    if !can_remove(&entry_path) {
        return Ok(TrashEntry::Skipped);
    }
    if path_stamp(&entry_path)? != Some(stamp(&entry_info)) {
        return Ok(TrashEntry::Unverified);
    }
    let deadline = *deadline.get_or_insert_with(|| Instant::now() + budget);
    if let Some(expected) = checkout_info.as_ref() {
        let directory = fs::File::from(open(
            &checkout,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let opened = directory.metadata()?;
        if opened.dev() != expected.dev() || opened.ino() != expected.ino() {
            return Ok(TrashEntry::Unverified);
        }
        if !remove_trash_tree(&directory, device, None, Some(deadline), reclaimed_bytes)? {
            return Ok(TrashEntry::Yielded);
        }
        fs::remove_dir(&checkout)?;
    }
    for child in fs::read_dir(&entry_path)? {
        if child?.file_name() != TRASH_MARKER {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
    }
    fs::remove_file(&marker)?;
    if let Err(error) = fs::remove_dir(&entry_path)
        && error.kind() != ErrorKind::NotFound
    {
        // Preserve proof for the next pass if the final rmdir fails.
        if entry_path.symlink_metadata().is_ok_and(|info| {
            info.is_dir() && info.dev() == entry_info.dev() && info.ino() == entry_info.ino()
        }) && let Err(restore) =
            fs::File::create_new(&marker).and_then(|mut file| file.write_all(&proof))
        {
            return Err(std::io::Error::other(format!(
                "{error}. Could not restore the trash marker: {restore}"
            )));
        }
        return Err(error);
    }
    Ok(TrashEntry::Completed)
}

// Stop only between filesystem operations; a stalled kernel call cannot be interrupted.
pub(super) fn remove_trash_tree(
    directory: &fs::File,
    device: u64,
    preserve: Option<&str>,
    deadline: Option<Instant>,
    reclaimed_bytes: &mut u64,
) -> std::io::Result<bool> {
    for child in Dir::read_from(directory)? {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(false);
        }
        let child = child?;
        let name = child.file_name();
        if name.to_bytes() == b"."
            || name.to_bytes() == b".."
            || preserve.is_some_and(|preserve| name.to_bytes() == preserve.as_bytes())
        {
            continue;
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match openat(directory, name, flags, Mode::empty()) {
            Ok(fd) => {
                let child_dir = fs::File::from(fd);
                if child_dir.metadata()?.dev() != device {
                    return Err(std::io::Error::other("trash contains a mounted directory"));
                }
                if !remove_trash_tree(&child_dir, device, None, deadline, reclaimed_bytes)? {
                    return Ok(false);
                }
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
            }
            Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                let info = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
                unlinkat(directory, name, AtFlags::empty())?;
                if FileType::from_raw_mode(info.st_mode) == FileType::RegularFile {
                    *reclaimed_bytes = reclaimed_bytes
                        .saturating_add(u64::try_from(info.st_size).unwrap_or_default());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod trash_batch_tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn interrupted_batch_keeps_directory_for_a_later_pass() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("file"), b"data").unwrap();
        let directory = fs::File::open(root.path()).unwrap();
        let device = directory.metadata().unwrap().dev();
        let mut reclaimed_bytes = 0;
        assert!(
            !remove_trash_tree(
                &directory,
                device,
                None,
                Some(Instant::now()),
                &mut reclaimed_bytes,
            )
            .unwrap()
        );
        assert!(nested.join("file").exists());
        assert_eq!(reclaimed_bytes, 0);
        assert!(
            remove_trash_tree(
                &directory,
                device,
                None,
                Some(Instant::now() + Duration::from_secs(10)),
                &mut reclaimed_bytes,
            )
            .unwrap()
        );
        assert!(!nested.exists());
        assert_eq!(reclaimed_bytes, 4);
    }
    fn owned_entry(root: &Path, name: &str) -> PathBuf {
        let entry = root.join(name);
        let checkout = entry.join(TRASH_CHECKOUT);
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("file"), b"data").unwrap();
        let proof = trash_stamp(
            name,
            &fs::metadata(&entry).unwrap(),
            &fs::metadata(&checkout).unwrap(),
        );
        fs::write(entry.join(TRASH_MARKER), proof).unwrap();
        entry
    }

    #[test]
    fn cursor_revisits_partial_deletions_and_advances_past_slow_failures() {
        let home = tempfile::tempdir().unwrap();
        let settings = nucleus_store::SettingsFile::open(home.path()).unwrap();
        settings
            .configure(&settings.read().unwrap(), |current| current.enabled = true)
            .unwrap();
        let storage = settings.storage().unwrap();
        storage.work().ensure().unwrap();
        let trash = storage.work().path().join(TRASH);
        fs::create_dir(&trash).unwrap();
        let first = owned_entry(&trash, "first-1-a");
        let second = owned_entry(&trash, "second-2-b");
        fs::create_dir(first.join("checkout/nested")).unwrap();
        fs::write(first.join("checkout/nested/file"), b"more data").unwrap();
        std::os::unix::fs::symlink(second.join("checkout/file"), first.join("checkout/link"))
            .unwrap();
        let mut cursor = TrashPruneCursor::default();
        let batch = prune_trash_batch_with_budget(
            storage.work(),
            u64::MAX,
            &mut cursor,
            &mut |_| true,
            Duration::ZERO,
        )
        .unwrap();
        assert!(batch.more && batch.failures.is_empty());
        assert_eq!((batch.removed_entries, batch.reclaimed_bytes), (0, 0));
        assert!(first.join("checkout/file").exists());
        let batch = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert!(batch.more && !first.exists());
        assert_eq!((batch.removed_entries, batch.reclaimed_bytes), (1, 13));
        assert!(second.join("checkout/file").is_file());

        // Turn the older entry into an unremovable entry whose failure consumes the budget.
        let first = owned_entry(&trash, "first-1-a");
        fs::remove_dir_all(first.join(TRASH_CHECKOUT)).unwrap();
        fs::write(first.join("unexpected"), b"keep").unwrap();
        cursor = TrashPruneCursor::default();
        let batch = prune_trash_batch_with_budget(
            storage.work(),
            u64::MAX,
            &mut cursor,
            &mut |_| true,
            Duration::ZERO,
        )
        .unwrap();
        assert!(batch.more);
        assert_eq!(batch.failures.len(), 1);
        let batch = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert!(batch.more && !second.exists());
        assert!(first.join(TRASH_MARKER).exists());
        let wrap = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert!(!wrap.more);
        let retry = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert_eq!(retry.failures.len(), 1);
        assert!(
            !retry.more,
            "a persistent error must back off after scanning the queue"
        );
    }

    #[test]
    fn pruning_removes_one_oldest_entry_per_pass_and_keeps_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let settings = nucleus_store::SettingsFile::open(home.path()).unwrap();
        settings
            .configure(&settings.read().unwrap(), |current| current.enabled = true)
            .unwrap();
        let storage = settings.storage().unwrap();
        storage.work().ensure().unwrap();
        let trash = storage.work().path().join(TRASH);
        fs::create_dir(&trash).unwrap();
        // Names sort oldest-first by their embedded timestamp.
        let entries = [
            owned_entry(&trash, "one-1-a"),
            owned_entry(&trash, "two-2-b"),
            owned_entry(&trash, "three-3-c"),
        ];
        for (removed, entry) in entries.iter().enumerate() {
            prune_trash(storage.work(), u64::MAX, |_| true).unwrap();
            assert!(!entry.exists(), "the oldest entry must be removed first");
            for survivor in &entries[removed + 1..] {
                assert!(survivor.is_dir(), "{survivor:?} must survive this pass");
            }
            assert_eq!(
                fs::read_dir(&trash).unwrap().count(),
                entries.len() - removed - 1
            );
        }
    }
}
