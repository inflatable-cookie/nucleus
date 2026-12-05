//! Proves the durability switch boundary:
//! - Release builds cannot compile with `test-elide-fsync`.
//! - Default debug and release builds (without `test-elide-fsync`) always flush.
//! - Non-test builds cannot invoke `enable_test_fsync_elision!()`.
//! - Real `--test` builds with `test-elide-fsync` can activate elision from
//!   both the test thread and spawned worker threads.
//! - No workspace crate enables `test-elide-fsync` in non-dev `[dependencies]`.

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

fn escaped_path(path: &Path) -> String {
    path.to_str()
        .expect("utf-8 durability.rs path")
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn bin_harness(durability_path: &Path, invoke_macro: bool) -> String {
    let path = escaped_path(durability_path);
    let activation = if invoke_macro {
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
        "default or non-test binary must not elide fsync"
    );
    let (reader, _writer) = std::io::pipe().expect("pipe");
    let pipe_file = File::from(OwnedFd::from(reader));
    assert!(
        durability::sync_all(&pipe_file).is_err(),
        "sync_all must call OS fsync"
    );
    assert!(
        durability::sync_data(&pipe_file).is_err(),
        "sync_data must call OS fsync"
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

fn worker_thread_test_harness(durability_path: &Path) -> String {
    let path = escaped_path(durability_path);
    format!(
        r#"
#[path = "{path}"]
mod durability;

#[test]
fn worker_thread_can_activate_elision() {{
    assert!(!durability::is_fsync_elided());
    std::thread::spawn(|| {{
        enable_test_fsync_elision!();
        assert!(durability::is_fsync_elided());
    }})
    .join()
    .expect("worker thread join");
    assert!(durability::is_fsync_elided());
}}
"#
    )
}

fn compile_rustc(source: &Path, out: &Path, extra_args: &[&str]) -> Output {
    Command::new(rustc())
        .arg("--edition=2024")
        .args(extra_args)
        .arg("-o")
        .arg(out)
        .arg(source)
        .output()
        .expect("run rustc")
}

fn build_and_run(source: &Path, out: &Path, rustc_args: &[&str], run_args: &[&str]) -> Output {
    let build = compile_rustc(source, out, rustc_args);
    assert!(
        build.status.success(),
        "compile {} failed: {}",
        out.display(),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(out)
        .args(run_args)
        .output()
        .expect("run harness binary");
    assert!(
        run.status.success(),
        "run {} failed:\nstdout: {}\nstderr: {}",
        out.display(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    run
}

#[test]
fn release_and_default_builds_keep_durability_and_tests_activate_on_any_thread() {
    let scratch = std::env::temp_dir().join(format!(
        "nucleus-durability-boundary-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).expect("create scratch dir");
    let main_rs = scratch.join("main.rs");
    let macro_rs = scratch.join("macro.rs");
    let worker_rs = scratch.join("worker_test.rs");
    fs::write(&main_rs, bin_harness(&durability_source(), false)).expect("write main harness");
    fs::write(&macro_rs, bin_harness(&durability_source(), true)).expect("write macro harness");
    fs::write(&worker_rs, worker_thread_test_harness(&durability_source()))
        .expect("write worker test harness");

    // 1. A release build cannot compile with `test-elide-fsync` enabled.
    let release_rejected = compile_rustc(
        &main_rs,
        &scratch.join("release-bad"),
        &[
            "--crate-type=bin",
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

    // 2. A non-test debug binary cannot invoke `enable_test_fsync_elision!()`.
    let macro_rejected = compile_rustc(
        &macro_rs,
        &scratch.join("debug-macro-bad"),
        &[
            "--crate-type=bin",
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
    );
    assert!(!macro_rejected.status.success());
    let macro_stderr = String::from_utf8_lossy(&macro_rejected.stderr);
    assert!(
        macro_stderr.contains("can only be invoked in a `#[cfg(test)]` build"),
        "expected non-test compile_error message, got: {macro_stderr}"
    );

    // 3. Default debug build (without `test-elide-fsync`) always flushes.
    build_and_run(
        &main_rs,
        &scratch.join("default-debug"),
        &["--crate-type=bin", "-C", "debug-assertions=on"],
        &[],
    );

    // 4. Default release build (without `test-elide-fsync`) always flushes.
    build_and_run(
        &main_rs,
        &scratch.join("default-release"),
        &[
            "--crate-type=bin",
            "-C",
            "opt-level=2",
            "-C",
            "debug-assertions=off",
        ],
        &[],
    );

    // 5. A real `--test` build with `test-elide-fsync` activates on worker threads.
    // Run only the worker test so it does not share process-wide state with
    // `durability::tests::production_sync_calls_the_os_flush` included via `#[path]`.
    let worker_run = build_and_run(
        &worker_rs,
        &scratch.join("worker-test"),
        &[
            "--test",
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
        &["--exact", "worker_thread_can_activate_elision"],
    );
    let worker_stdout = String::from_utf8_lossy(&worker_run.stdout);
    assert!(
        worker_stdout.contains("1 passed; 0 failed"),
        "expected exactly one worker test to run, got: {worker_stdout}"
    );

    let _ = fs::remove_dir_all(&scratch);
}

#[test]
fn workspace_manifests_only_enable_test_elide_fsync_in_dev_dependencies() {
    let crates_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory")
        .to_path_buf();
    for entry in fs::read_dir(&crates_dir).expect("read crates dir") {
        let manifest = entry.expect("dir entry").path().join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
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
