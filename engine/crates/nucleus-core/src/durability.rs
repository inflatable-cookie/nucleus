//! Central filesystem durability helper.
//!
//! Every engine `sync_all` and `sync_data` call routes through this module so
//! test builds can elide full drive flushes (`F_FULLFSYNC` on macOS) while
//! still exercising the exact write, rename, and claim paths.
//!
//! Elision requires both a debug build (`debug_assertions`) with the
//! `test-elide-fsync` feature AND an invocation of
//! [`crate::enable_test_fsync_elision!`] from a `#[cfg(test)]` compilation
//! unit. Non-test binaries cannot invoke the macro (compile error) and release
//! builds cannot enable the feature (compile error).

use std::{fs::File, io};

#[cfg(all(feature = "test-elide-fsync", not(debug_assertions)))]
compile_error!("`nucleus-core/test-elide-fsync` cannot be enabled in a release build");

#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
use std::{
    cell::Cell,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
static TEST_FSYNC_ELIDED: AtomicBool = AtomicBool::new(false);

#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
thread_local! {
    static FORCE_FSYNC: Cell<bool> = const { Cell::new(false) };
}

/// Returns `true` only when executing inside a Cargo test binary
/// (`.../deps/<name>-<16-hex-hash>`), preventing activation in any non-test
/// executable even if the hidden setter is called directly.
#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
fn is_cargo_test_binary() -> bool {
    static RESULT: OnceLock<bool> = OnceLock::new();
    *RESULT.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let in_deps = exe
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|name| name == "deps");
        if !in_deps {
            return false;
        }
        let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) else {
            return false;
        };
        let Some((_, hash)) = stem.rsplit_once('-') else {
            return false;
        };
        hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Internal entry point expanded only by [`crate::enable_test_fsync_elision!`]
/// inside `#[cfg(test)]` code. Ignores calls from non-test executables.
#[doc(hidden)]
#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
pub fn __set_test_fsync_elision_from_cfg_test() {
    if is_cargo_test_binary() {
        TEST_FSYNC_ELIDED.store(true, Ordering::Relaxed);
    }
}

/// Opts the current test process into eliding filesystem flushes.
///
/// Expands to a `compile_error!` in any non-test compilation unit (`not(test)`),
/// so a non-test executable cannot activate elision even when built in debug
/// mode with `test-elide-fsync` unified by Cargo.
#[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
#[macro_export]
macro_rules! enable_test_fsync_elision {
    () => {{
        #[cfg(not(test))]
        compile_error!(
            "`enable_test_fsync_elision!` can only be invoked in a `#[cfg(test)]` build"
        );
        #[cfg(test)]
        $crate::durability::__set_test_fsync_elision_from_cfg_test();
    }};
}

/// Returns `true` when filesystem flushes are currently elided for tests.
///
/// Always `false` in release builds and in any non-test binary.
#[must_use]
pub fn is_fsync_elided() -> bool {
    #[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
    {
        TEST_FSYNC_ELIDED.load(Ordering::Relaxed)
            && !FORCE_FSYNC.with(Cell::get)
            && is_cargo_test_binary()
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
/// even when [`crate::enable_test_fsync_elision!`] has been invoked.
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
    use std::os::fd::OwnedFd;

    use super::*;

    #[test]
    fn production_sync_calls_the_os_flush() {
        // A non-regular file (pipe) fails OS fsync/F_FULLFSYNC, proving the
        // real syscall ran rather than returning Ok(()) early.
        let (reader, _writer) = std::io::pipe().expect("create pipe");
        let pipe_file = File::from(OwnedFd::from(reader));

        // Even when `test-elide-fsync` is compiled in, elision is off by
        // default until a test explicitly opts in.
        assert!(!is_fsync_elided());
        assert!(
            sync_all(&pipe_file).is_err(),
            "default sync_all must invoke the OS flush"
        );
        assert!(
            sync_data(&pipe_file).is_err(),
            "default sync_data must invoke the OS flush"
        );

        #[cfg(all(debug_assertions, feature = "test-elide-fsync"))]
        {
            crate::enable_test_fsync_elision!();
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
