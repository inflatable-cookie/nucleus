//! Proves that real non-test binaries (debug with feature unification, and
//! release with or without the feature) never elide durability flushes.

use std::{fs, path::PathBuf, process::Command};

fn rustc() -> String {
    std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into())
}

fn durability_source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/durability.rs")
}

fn harness_source(durability_path: &std::path::Path) -> String {
    let path = durability_path
        .to_str()
        .expect("utf-8 durability.rs path")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        r#"
#[path = "{path}"]
mod durability;

use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;

fn main() {{
    assert!(
        !durability::is_fsync_elided(),
        "non-test binary must not elide fsync"
    );
    let (reader, _writer) = std::io::pipe().expect("pipe");
    let pipe_file = File::from(OwnedFd::from(reader));
    assert!(
        durability::sync_all(&pipe_file).is_err(),
        "non-test binary sync_all must call OS fsync"
    );
    assert!(
        durability::sync_data(&pipe_file).is_err(),
        "non-test binary sync_data must call OS fsync"
    );
    let path = std::env::temp_dir().join(format!(
        "nucleus-non-test-durability-{{}}.tmp",
        std::process::id()
    ));
    let mut file = File::create(&path).expect("create temp file");
    file.write_all(b"durable").expect("write temp file");
    durability::sync_all(&file).expect("sync_all on regular file");
    durability::sync_data(&file).expect("sync_data on regular file");
    let _ = std::fs::remove_file(&path);
}}
"#
    )
}

#[test]
fn non_test_binaries_keep_durability_and_release_rejects_test_feature() {
    let scratch = std::env::temp_dir().join(format!(
        "nucleus-durability-non-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).expect("create scratch dir");
    let main_rs = scratch.join("main.rs");
    fs::write(&main_rs, harness_source(&durability_source())).expect("write harness");

    // 1. A release build cannot even compile with `test-elide-fsync` enabled.
    let release_rejected = Command::new(rustc())
        .args([
            "--edition=2024",
            "-C",
            "opt-level=2",
            "-C",
            "debug-assertions=off",
            "--cfg",
            "feature=\"test-elide-fsync\"",
            "--crate-type=bin",
            "-o",
        ])
        .arg(scratch.join("release-bad"))
        .arg(&main_rs)
        .output()
        .expect("run rustc for release-with-feature check");
    assert!(
        !release_rejected.status.success(),
        "release build must reject test-elide-fsync"
    );
    let stderr = String::from_utf8_lossy(&release_rejected.stderr);
    assert!(
        stderr.contains("cannot be enabled in a release build"),
        "expected compile_error message, got: {stderr}"
    );

    // 2. A non-test debug binary WITH `test-elide-fsync` unified still flushes.
    let debug_bin = scratch.join("debug-unified");
    let debug_build = Command::new(rustc())
        .args([
            "--edition=2024",
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
            "--crate-type=bin",
            "-o",
        ])
        .arg(&debug_bin)
        .arg(&main_rs)
        .output()
        .expect("compile debug non-test binary");
    assert!(
        debug_build.status.success(),
        "compile debug non-test binary failed: {}",
        String::from_utf8_lossy(&debug_build.stderr)
    );
    let debug_run = Command::new(&debug_bin)
        .output()
        .expect("run debug non-test binary");
    assert!(
        debug_run.status.success(),
        "debug non-test binary failed: {}",
        String::from_utf8_lossy(&debug_run.stderr)
    );

    // 3. A non-test release binary (without the feature) flushes normally.
    let release_bin = scratch.join("release-prod");
    let release_build = Command::new(rustc())
        .args([
            "--edition=2024",
            "-C",
            "opt-level=2",
            "-C",
            "debug-assertions=off",
            "--crate-type=bin",
            "-o",
        ])
        .arg(&release_bin)
        .arg(&main_rs)
        .output()
        .expect("compile release non-test binary");
    assert!(
        release_build.status.success(),
        "compile release non-test binary failed: {}",
        String::from_utf8_lossy(&release_build.stderr)
    );
    let release_run = Command::new(&release_bin)
        .output()
        .expect("run release non-test binary");
    assert!(
        release_run.status.success(),
        "release non-test binary failed: {}",
        String::from_utf8_lossy(&release_run.stderr)
    );

    let _ = fs::remove_dir_all(&scratch);
}
