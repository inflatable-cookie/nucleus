use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

use nucleus_store::StorageDirectory;
use rustix::fs::{AtFlags, Mode, OFlags, fstat, open, openat, statat, unlinkat};

use crate::{
    WorkError,
    custody::{Checkout, missing, move_directory, path_stamp},
    git::{initializing, read_small_regular_file, registration_stamp},
    trash::{read_directory_stamp, remove_trash_tree},
};

const QUARANTINE: &str = "quarantine";
const QUARANTINE_MARKER: &str = ".nucleus-quarantine";
const QUARANTINE_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const QUARANTINE_REF: &str = "--format=%(refname)%00%(objectname)%00%(symref)%00%(worktreepath)";

fn quarantine_stamp(name: &str, directory: &fs::Metadata) -> String {
    format!("nucleus checkout quarantine {name} {}\n", directory.ino())
}

/// Expire owned checkout quarantines after seven days on the configured scratch volume.
///
/// # Errors
/// Returns an error if the root or a verified removal cannot be completed.
pub fn prune_quarantines(scratch: &StorageDirectory, now_ms: u64) -> Result<(), WorkError> {
    let root = scratch.path().join(QUARANTINE);
    if missing(&root)? {
        return Ok(());
    }
    scratch.verify()?;
    let device = scratch.path().metadata()?.dev();
    let root_info = root.symlink_metadata()?;
    if !root_info.is_dir() || root_info.dev() != device {
        return Err(WorkError::WrongCheckout);
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root_dir = fs::File::from(open(&root, flags, Mode::empty()).map_err(std::io::Error::from)?);
    let opened_root = root_dir.metadata()?;
    if opened_root.dev() != device || opened_root.ino() != root_info.ino() {
        return Err(WorkError::WrongCheckout);
    }
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        let entry_path = entry.path();
        if let Some(name_str) = name.to_str()
            && let Some((_, at)) = name_str.rsplit_once('-')
            && let Ok(at) = at.parse::<u64>()
            && now_ms.saturating_sub(at) > QUARANTINE_RETENTION_MS
            && let Ok(info) = entry_path.symlink_metadata()
            && info.is_dir()
            && info.dev() == device
            && let Some(proof) = read_directory_stamp(
                &entry_path.join(QUARANTINE_MARKER),
                &format!("nucleus checkout quarantine {name_str} "),
                &[Some(info.ino())],
            )
        {
            let directory = match openat(&root_dir, &name, flags, Mode::empty()) {
                Ok(fd) => fs::File::from(fd),
                Err(
                    rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP,
                ) => continue,
                Err(error) => return Err(std::io::Error::from(error).into()),
            };
            let opened = directory.metadata()?;
            if opened.dev() != info.dev() || opened.ino() != info.ino() {
                continue;
            }
            let mut reclaimed_bytes = 0;
            remove_trash_tree(
                &directory,
                device,
                Some(QUARANTINE_MARKER),
                None,
                &mut reclaimed_bytes,
            )?;
            finish_quarantine_prune(&root_dir, &name, &directory, &proof)?;
        }
    }
    Ok(())
}

fn finish_quarantine_prune(
    root: &fs::File,
    name: &OsStr,
    directory: &fs::File,
    proof: &[u8],
) -> io::Result<()> {
    let opened = fstat(directory)?;
    let current = statat(root, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if (current.st_dev, current.st_ino) != (opened.st_dev, opened.st_ino) {
        return Err(io::Error::other(
            "quarantine directory changed during pruning",
        ));
    }
    unlinkat(directory, QUARANTINE_MARKER, AtFlags::empty())?;
    if let Err(error) = unlinkat(root, name, AtFlags::REMOVEDIR) {
        // Restore proof to the verified directory so a later sweep can retry.
        let restored = (|| -> io::Result<()> {
            let marker = openat(
                directory,
                QUARANTINE_MARKER,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
            fs::File::from(marker).write_all(proof)
        })();
        if let Err(restore) = restored {
            return Err(io::Error::other(format!(
                "{error}. Could not restore the quarantine marker: {restore}"
            )));
        }
        return Err(error.into());
    }
    Ok(())
}

impl Checkout<'_> {
    /// Quarantine an interrupted initialization and retire its observed branch tip.
    /// The caller holds the task fence and verifies that no role has been sent.
    ///
    /// # Errors
    /// Returns an error if the registration, initialization marker, index or
    /// branch has changed, or if the original directory cannot be renamed.
    pub fn quarantine_initialization(&self, time_ms: u64) -> Result<(), WorkError> {
        {
            let _step = self.admit()?;
            self.worktrees.scratch.ensure_child(Path::new(QUARANTINE))?;
        }
        let root = self.worktrees.scratch.path().join(QUARANTINE);
        let pending = root.join(format!(".{}.pending", self.branch));
        if !missing(&pending)? {
            return Err(WorkError::QuarantinePending);
        }
        let metadata = self.path.symlink_metadata()?;
        if !metadata.is_dir() || self.path.canonicalize()? != self.path {
            return Err(WorkError::WrongCheckout);
        }
        let identity = self.owned_identity()?;
        let common = identity.common_dir();
        let admin = self.admin_directory(common)?;
        let registration = registration_stamp(&admin)?;
        let [Some((admin_device, admin_inode, ..)), ..] = registration else {
            return Err(WorkError::WrongCheckout);
        };
        let lock = admin.join("locked");
        let lock_stamp = path_stamp(&lock)?;
        let backlink = read_small_regular_file(&admin.join("gitdir"))?;
        if !initializing(&admin)?
            || !missing(&admin.join("index"))?
            || admin.join(backlink.trim_end_matches('\n')).canonicalize()? != self.path.join(".git")
        {
            return Err(WorkError::WrongCheckout);
        }

        let name = format!("{}-{time_ms}", &self.branch["ns-".len()..]);
        let destination = root.join(&name);
        {
            let _step = self.admit()?;
            let mut marker = fs::File::create_new(&pending)?;
            marker.write_all(quarantine_stamp(&name, &metadata).as_bytes())?;
            nucleus_core::durability::sync_all(&marker)?;
        }
        let moved = self.admit().and_then(|_step| {
            move_directory(&self.path, &destination).map_err(WorkError::QuarantineMove)
        });
        if let Err(error) = moved {
            // Nothing moved, so only this attempt's unused marker is removed.
            let _ = fs::remove_file(&pending);
            return Err(error);
        }
        // Past the move, a refused step leaves the marker for the owner to check.
        {
            let _step = self.admit()?;
            fs::hard_link(&pending, destination.join(QUARANTINE_MARKER))?;
        }
        {
            let _step = self.admit()?;
            let found = self.find_worktree_admin(common)?;
            if !matches!(found, Some((path, stamp)) if path == admin && stamp == registration)
                || path_stamp(&lock)? != lock_stamp
                || !initializing(&admin)?
                || !missing(&self.path)?
            {
                return Err(WorkError::WrongCheckout);
            }
            fs::remove_file(&lock)?;
        }
        {
            let _step = self.admit()?;
            let command = self.registration_removal(common);
            let current = registration_stamp(&admin)?;
            // Releasing the lock changes the admin directory's ctime.
            if !matches!(current[0], Some((dev, ino, ..)) if (dev, ino) == (admin_device, admin_inode))
                || current[1..] != registration[1..]
                || !missing(&lock)?
            {
                return Err(WorkError::WrongCheckout);
            }
            self.run_registration_removal(command)?;
        }
        if !missing(&self.path)? {
            return Err(WorkError::WrongCheckout);
        }
        let branch = format!("refs/heads/{}", self.branch);
        let head = identity.head_oid();
        let found = self.git(&self.repository, &["for-each-ref", QUARANTINE_REF, &branch])?;
        if !found.is_empty() {
            if found != format!("{branch}\0{head}\0\0") {
                return Err(WorkError::WrongBranchHead);
            }
            let delete = ["update-ref", "--no-deref", "-d", &branch, head];
            let _step = self.admit()?;
            self.git(&self.repository, &delete)?;
        }
        let _step = self.admit()?;
        fs::remove_file(pending)?;
        Ok(())
    }
}
