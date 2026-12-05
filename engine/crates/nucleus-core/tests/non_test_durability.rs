//! Proves that real non-test binaries (debug with feature unification, and
//! release with or without the feature) cannot activate durability elision and
//! always execute real OS flushes.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn rustc() -> String {
    std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into())
}

fn durability_source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/durability.rs")
}

fn harness_source(durability_path: &Path, attempt_activation: bool) -> String {
    let path = durability_path
        .to_str()
        .expect("utf-8 durability.rs path")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let activation = if attempt_activation {
        "    enable_test_fsync_elision!();\n"
    } else {
        ""
    };
    format!(
        r#"
#[path = "{path}"]
mod durability;

use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;

fn main() {{
{activation}    assert!(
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

fn compile_harness(source: &Path, out: &Path, extra_args: &[&str]) -> Output {
    Command::new(rustc())
        .args(["--edition=2024", "--crate-type=bin"])
        .args(extra_args)
        .arg("-o")
        .arg(out)
        .arg(source)
        .output()
        .expect("run rustc")
}

#[test]
fn non_test_binaries_keep_durability_and_reject_test_activation() {
    let scratch = std::env::temp_dir().join(format!(
        "nucleus-durability-non-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).expect("create scratch dir");
    let main_rs = scratch.join("main.rs");
    let activate_rs = scratch.join("activate.rs");
    fs::write(&main_rs, harness_source(&durability_source(), false)).expect("write harness");
    fs::write(&activate_rs, harness_source(&durability_source(), true))
        .expect("write activation harness");

    // 1. A release build cannot compile with `test-elide-fsync` enabled.
    let release_rejected = compile_harness(
        &main_rs,
        &scratch.join("release-bad"),
        &[
            "-C",
            "opt-level=2",
            "-C",
            "debug-assertions=off",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
    );
    assert!(!release_rejected.status.success());
    let stderr = String::from_utf8_lossy(&release_rejected.stderr);
    assert!(
        stderr.contains("cannot be enabled in a release build"),
        "expected release compile_error message, got: {stderr}"
    );

    // 2. A non-test debug binary WITH `test-elide-fsync` unified cannot invoke
    //    `enable_test_fsync_elision!()`.
    let debug_activate_rejected = compile_harness(
        &activate_rs,
        &scratch.join("debug-activate-bad"),
        &[
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
    );
    assert!(!debug_activate_rejected.status.success());
    let activate_stderr = String::from_utf8_lossy(&debug_activate_rejected.stderr);
    assert!(
        activate_stderr.contains("can only be invoked in a `#[cfg(test)]` build"),
        "expected non-test compile_error message, got: {activate_stderr}"
    );

    // 3. A non-test debug binary WITH `test-elide-fsync` unified still flushes.
    let debug_bin = scratch.join("debug-unified");
    let debug_build = compile_harness(
        &main_rs,
        &debug_bin,
        &[
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
    );
    assert!(
        debug_build.status.success(),
        "{}",
        String::from_utf8_lossy(&debug_build.stderr)
    );
    let debug_run = Command::new(&debug_bin).output().expect("run debug binary");
    assert!(
        debug_run.status.success(),
        "{}",
        String::from_utf8_lossy(&debug_run.stderr)
    );

    // 4. A non-test release binary (without the feature) flushes normally.
    let release_bin = scratch.join("release-prod");
    let release_build = compile_harness(
        &main_rs,
        &release_bin,
        &["-C", "opt-level=2", "-C", "debug-assertions=off"],
    );
    assert!(
        release_build.status.success(),
        "{}",
        String::from_utf8_lossy(&release_build.stderr)
    );
    let release_run = Command::new(&release_bin)
        .output()
        .expect("run release binary");
    assert!(
        release_run.status.success(),
        "{}",
        String::from_utf8_lossy(&release_run.stderr)
    );

    let _ = fs::remove_dir_all(&scratch);
}
