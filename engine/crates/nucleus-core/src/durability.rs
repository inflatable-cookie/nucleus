//! Central filesystem durability helper.
//!
//! Every engine `sync_all` and `sync_data` call routes through this module so
//! test builds can elide full drive flushes (`F_FULLFSYNC` on macOS) while
//! still exercising the exact write, rename, and claim paths. Production and
//! release builds always flush.

use std::{fs::File, io};

#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
use std::cell::Cell;

#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
thread_local! {
    static FORCE_FSYNC: Cell<bool> = const { Cell::new(false) };
}

/// Evaluates whether a build with the given compile-time settings may elide
/// filesystem flushes. Release builds (`!debug_assertions`) can never elide
/// flushes even if the test feature is enabled.
#[must_use]
pub const fn elides_fsync_for_build(debug_assertions: bool, test_feature_enabled: bool) -> bool {
    debug_assertions && test_feature_enabled
}

/// Returns `true` when filesystem flushes are currently elided for tests.
///
/// Always `false` in non-test builds and release builds (`not(debug_assertions)`).
#[must_use]
pub fn is_fsync_elided() -> bool {
    #[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
    {
        !FORCE_FSYNC.with(Cell::get)
    }
    #[cfg(not(all(debug_assertions, feature = "test-elide-fsync")))]
    {
        false
    }
}

/// Flushes file data and metadata to disk, unless elided in a test build.
///
/// # Errors
/// Returns any I/O error reported by [`File::sync_all`].
pub fn sync_all(file: &File) -> io::Result<()> {
    if is_fsync_elided() {
        return Ok(());
    }
    file.sync_all()
}

/// Flushes file data to disk, unless elided in a test build.
///
/// # Errors
/// Returns any I/O error reported by [`File::sync_data`].
pub fn sync_data(file: &File) -> io::Result<()> {
    if is_fsync_elided() {
        return Ok(());
    }
    file.sync_data()
}

/// Runs `f` with real OS filesystem flushes enforced on the current thread,
/// even when the `test-elide-fsync` feature is active.
#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
pub fn with_fsync_enforced<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCE_FSYNC.with(|flag| flag.set(self.0));
        }
    }
    let previous = FORCE_FSYNC.with(|flag| flag.replace(true));
    let _guard = Restore(previous);
    f()
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::PathBuf;

    use super::*;

    fn workspace_crate_manifests() -> Vec<PathBuf> {
        let crates_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates directory")
            .to_path_buf();
        let mut manifests = Vec::new();
        for entry in fs::read_dir(&crates_dir).expect("read crates dir") {
            let path = entry.expect("dir entry").path().join("Cargo.toml");
            if path.is_file() {
                manifests.push(path);
            }
        }
        manifests.sort();
        manifests
    }

    #[test]
    fn release_and_non_test_builds_never_elide_fsync() {
        assert!(!elides_fsync_for_build(false, false));
        assert!(!elides_fsync_for_build(false, true));
        assert!(!elides_fsync_for_build(true, false));
        assert!(elides_fsync_for_build(true, true));

        // Verify no crate enables `test-elide-fsync` in normal `[dependencies]`.
        for manifest in workspace_crate_manifests() {
            let text = fs::read_to_string(&manifest).expect("read Cargo.toml");
            let mut in_dependencies = false;
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    in_dependencies =
                        trimmed == "[dependencies]" || trimmed.ends_with(".dependencies]");
                    continue;
                }
                if in_dependencies {
                    assert!(
                        !trimmed.contains("test-elide-fsync"),
                        "{} enables test-elide-fsync in non-dev dependencies: {trimmed}",
                        manifest.display()
                    );
                }
            }
        }
    }

    #[test]
    fn production_sync_calls_the_os_flush() {
        // A non-regular file (pipe) fails OS fsync/F_FULLFSYNC, proving the
        // real syscall ran rather than returning Ok(()) early.
        let (reader, _writer) = std::io::pipe().expect("create pipe");
        let pipe_file = File::from(std::os::fd::OwnedFd::from(reader));

        #[cfg(not(all(debug_assertions, feature = "test-elide-fsync")))]
        {
            assert!(!is_fsync_elided());
            assert!(
                sync_all(&pipe_file).is_err(),
                "production sync_all must invoke the OS flush"
            );
            assert!(
                sync_data(&pipe_file).is_err(),
                "production sync_data must invoke the OS flush"
            );
        }

        #[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
        {
            assert!(is_fsync_elided());
            assert!(sync_all(&pipe_file).is_ok());
            assert!(sync_data(&pipe_file).is_ok());
            with_fsync_enforced(|| {
                assert!(!is_fsync_elided());
                assert!(
                    sync_all(&pipe_file).is_err(),
                    "enforced sync_all must invoke the OS flush"
                );
                assert!(
                    sync_data(&pipe_file).is_err(),
                    "enforced sync_data must invoke the OS flush"
                );
            });
            assert!(is_fsync_elided());
        }

        // Also verify syncing a real regular file succeeds when enforced.
        let path = std::env::temp_dir().join(format!(
            "nucleus-durability-test-{}.tmp",
            std::process::id()
        ));
        let mut file = File::create(&path).expect("create temp file");
        file.write_all(b"durable").expect("write temp file");
        #[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
        with_fsync_enforced(|| {
            sync_all(&file).expect("real sync_all on regular file");
            sync_data(&file).expect("real sync_data on regular file");
        });
        #[cfg(not(all(debug_assertions, feature = "test-elide-fsync")))]
        {
            sync_all(&file).expect("real sync_all on regular file");
            sync_data(&file).expect("real sync_data on regular file");
        }
        let _ = fs::remove_file(&path);
    }
}
