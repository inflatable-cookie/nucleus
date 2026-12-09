//! Safe no-follow directory permission repair, tree removal and per-key failure deduplication.

use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, CString, OsStr, OsString},
    fs,
    io::{self, ErrorKind, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    time::Instant,
};

use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, RawMode, fchmod, open, openat, statat, unlinkat},
    io::Errno,
    process::geteuid,
};

const MAX_REPAIR_DEPTH: usize = 128;

/// Tracks already-reported housekeeping failures per entry key so persistent
/// errors are logged once instead of repeating on every pass.
#[derive(Debug, Default)]
pub(crate) struct FailureLog {
    reported: HashMap<OsString, String>,
}

impl FailureLog {
    pub(crate) fn record(&mut self, key: &OsStr, error: &str) -> Option<String> {
        if self.reported.get(key).is_some_and(|prev| prev == error) {
            return None;
        }
        self.reported.insert(key.to_os_string(), error.to_owned());
        Some(format!("{}: {error}", key.to_string_lossy()))
    }

    pub(crate) fn clear(&mut self, key: &OsStr) {
        self.reported.remove(key);
    }

    pub(crate) fn clear_all(&mut self) {
        self.reported.clear();
    }

    pub(crate) fn retain_keys(&mut self, present: &[OsString]) {
        let keep: HashSet<&OsStr> = present.iter().map(OsString::as_os_str).collect();
        self.reported
            .retain(|key, _| keep.contains(key.as_os_str()));
    }
}

pub(super) enum RemoveOutcome {
    Completed,
    BudgetExhausted,
    WrongDevice,
}

fn open_nofollow_dir(path: &Path) -> io::Result<fs::File> {
    open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(fs::File::from)
    .map_err(io::Error::from)
}

fn open_nofollow_child_dir(parent: &fs::File, name: &CStr) -> Result<fs::File, Errno> {
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(fs::File::from)
}

fn add_owner_rwx(directory: &fs::File, mode: u32) -> io::Result<()> {
    if (mode & 0o700) == 0o700 {
        return Ok(());
    }
    let raw = RawMode::try_from(mode & 0o7777).unwrap_or(0o700);
    fchmod(directory, Mode::from_raw_mode(raw) | Mode::RWXU).map_err(io::Error::from)
}

fn stat_dev(info: &rustix::fs::Stat) -> io::Result<u64> {
    #[cfg(target_os = "linux")]
    {
        Ok(info.st_dev)
    }
    #[cfg(not(target_os = "linux"))]
    {
        u64::try_from(info.st_dev).map_err(|_| io::Error::from(ErrorKind::InvalidInput))
    }
}

pub(super) fn evict_barge_with_repair(
    area: &barge::Area,
    id: &str,
    path: &Path,
) -> barge::Result<barge::Eviction> {
    match area.evict(id) {
        Err(error)
            if error.io_kind() == Some(ErrorKind::PermissionDenied)
                && path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) =>
        {
            if repair_dir_permissions(path, None).is_ok() {
                area.evict(id)
            } else {
                Err(error)
            }
        }
        other => other,
    }
}

#[cfg(not(target_os = "linux"))]
fn repair_unopened_dir(
    parent: &fs::File,
    name: &CStr,
    info: &rustix::fs::Stat,
    expected_device: u64,
    expected_uid: u32,
) -> io::Result<()> {
    let dev = stat_dev(info)?;
    if dev != expected_device {
        return Err(io::Error::other("mounted directory"));
    }
    if info.st_uid != expected_uid {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    rustix::fs::chmodat(
        parent,
        name,
        Mode::from_raw_mode(info.st_mode) | Mode::RWXU,
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(io::Error::from)
}

#[cfg(target_os = "linux")]
fn repair_unopened_dir(
    parent: &fs::File,
    name: &CStr,
    info: &rustix::fs::Stat,
    expected_device: u64,
    expected_uid: u32,
) -> io::Result<()> {
    use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};

    let pinned = fs::File::from(
        openat(
            parent,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    let actual = pinned.metadata()?;
    let expected_dev = stat_dev(info)?;
    if actual.dev() != expected_device
        || actual.dev() != expected_dev
        || actual.ino() != info.st_ino
        || actual.uid() != expected_uid
    {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    fs::set_permissions(
        format!("/proc/self/fd/{}", pinned.as_raw_fd()),
        fs::Permissions::from_mode(actual.mode() | 0o700),
    )
}

fn open_root_for_repair(
    path: &Path,
    expected_device: Option<u64>,
    expected_uid: u32,
) -> io::Result<fs::File> {
    match open_nofollow_dir(path) {
        Ok(dir) => Ok(dir),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            let parent_path = path.parent().ok_or(error)?;
            let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
            let c_name = CString::new(name.as_bytes()).map_err(|_| ErrorKind::InvalidInput)?;
            let parent = fs::File::from(
                open(
                    parent_path,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(io::Error::from)?,
            );
            let info = statat(&parent, &c_name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(info.st_mode) != FileType::Directory {
                return Err(io::Error::from(ErrorKind::PermissionDenied));
            }
            let dev = stat_dev(&info)?;
            if expected_device.is_some_and(|expected| expected != dev) {
                return Err(io::Error::other("different device"));
            }
            repair_unopened_dir(&parent, &c_name, &info, dev, expected_uid)?;
            let reopened = open_nofollow_dir(path)?;
            let reopened_meta = reopened.metadata()?;
            if reopened_meta.dev() != dev || reopened_meta.ino() != info.st_ino {
                return Err(io::Error::from(ErrorKind::PermissionDenied));
            }
            Ok(reopened)
        }
        Err(error) => Err(error),
    }
}

/// Grant owner read, write and search permission on `root` and every directory
/// inside it, without following symlinks or crossing out of `root`'s device.
pub(super) fn repair_dir_permissions(root: &Path, expected_device: Option<u64>) -> io::Result<()> {
    let expected_uid = geteuid().as_raw();
    let dir = open_root_for_repair(root, expected_device, expected_uid)?;
    let meta = dir.metadata()?;
    let device = expected_device.unwrap_or_else(|| meta.dev());
    if meta.dev() != device {
        return Err(io::Error::other("different device"));
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    repair_dir_tree(&dir, device, expected_uid, 0)
}

fn repair_dir_tree(
    directory: &fs::File,
    root_device: u64,
    expected_uid: u32,
    depth: usize,
) -> io::Result<()> {
    let meta = directory.metadata()?;
    if meta.dev() != root_device {
        return Ok(());
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    add_owner_rwx(directory, meta.mode())?;
    if depth >= MAX_REPAIR_DEPTH {
        return Ok(());
    }
    for child in Dir::read_from(directory)? {
        let child = child?;
        let name = child.file_name();
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let info = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => info,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        if FileType::from_raw_mode(info.st_mode) != FileType::Directory {
            continue;
        }
        if stat_dev(&info).ok() != Some(root_device) {
            continue;
        }
        if info.st_uid != expected_uid {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        let child_dir = match open_nofollow_child_dir(directory, name) {
            Ok(dir) => dir,
            Err(Errno::ACCESS | Errno::PERM) => {
                repair_unopened_dir(directory, name, &info, root_device, expected_uid)?;
                match open_nofollow_child_dir(directory, name) {
                    Ok(dir) => dir,
                    Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue,
            Err(error) => return Err(error.into()),
        };
        let child_meta = child_dir.metadata()?;
        if child_meta.dev() != root_device {
            continue;
        }
        if child_meta.uid() != expected_uid {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        repair_dir_tree(&child_dir, root_device, expected_uid, depth + 1)?;
    }
    Ok(())
}

/// Remove `path` and its contents without following symlinks or crossing devices,
/// unlinking `marker_name` last and restoring it if the final `rmdir` fails.
pub(super) fn remove_dir_with_marker(
    path: &Path,
    marker_name: &str,
    expected_device: Option<u64>,
    deadline: Option<Instant>,
    reclaimed_bytes: &mut u64,
) -> io::Result<RemoveOutcome> {
    let dir = open_nofollow_dir(path)?;
    let meta = dir.metadata()?;
    let device = match expected_device {
        Some(expected) if meta.dev() != expected => return Ok(RemoveOutcome::WrongDevice),
        Some(expected) => expected,
        None => meta.dev(),
    };
    if !remove_tree_entries(&dir, device, deadline, reclaimed_bytes, Some(marker_name))? {
        return Ok(RemoveOutcome::BudgetExhausted);
    }
    let marker_cstr =
        CString::new(marker_name).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    let mut marker_backup: Option<Vec<u8>> = None;
    let mut marker_bytes = 0_u64;
    if let Ok(info) = statat(&dir, &marker_cstr, AtFlags::SYMLINK_NOFOLLOW) {
        if FileType::from_raw_mode(info.st_mode) == FileType::RegularFile {
            let size = u64::try_from(info.st_size).unwrap_or_default();
            if size <= 4096
                && let Ok(fd) = openat(
                    &dir,
                    &marker_cstr,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
            {
                let mut buf = Vec::new();
                if fs::File::from(fd).take(4097).read_to_end(&mut buf).is_ok() {
                    marker_backup = Some(buf);
                }
            }
            marker_bytes = size;
        }
        unlinkat(&dir, &marker_cstr, AtFlags::empty())?;
        *reclaimed_bytes = reclaimed_bytes.saturating_add(marker_bytes);
    }
    drop(dir);
    if let Err(error) = fs::remove_dir(path) {
        if error.kind() == ErrorKind::NotFound {
            return Ok(RemoveOutcome::Completed);
        }
        if let Some(backup) = marker_backup
            && path
                .symlink_metadata()
                .is_ok_and(|info| info.is_dir() && info.dev() == device)
            && let Ok(mut file) = fs::File::create_new(path.join(marker_name))
            && file.write_all(&backup).is_ok()
        {
            *reclaimed_bytes = reclaimed_bytes.saturating_sub(marker_bytes);
        }
        return Err(error);
    }
    Ok(RemoveOutcome::Completed)
}

fn remove_tree_entries(
    directory: &fs::File,
    device: u64,
    deadline: Option<Instant>,
    reclaimed_bytes: &mut u64,
    preserve_entry: Option<&str>,
) -> io::Result<bool> {
    for child in Dir::read_from(directory)? {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Ok(false);
        }
        let child = child?;
        let name = child.file_name();
        let bytes = name.to_bytes();
        if bytes == b"."
            || bytes == b".."
            || preserve_entry.is_some_and(|preserve| bytes == preserve.as_bytes())
        {
            continue;
        }
        match open_nofollow_child_dir(directory, name) {
            Ok(child_dir) => {
                if child_dir.metadata()?.dev() != device {
                    return Err(io::Error::other("run scratch contains a mounted directory"));
                }
                if !remove_tree_entries(&child_dir, device, deadline, reclaimed_bytes, None)? {
                    return Ok(false);
                }
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
            }
            Err(Errno::NOTDIR | Errno::LOOP) => {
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
