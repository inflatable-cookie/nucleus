//! Proves that real non-test binaries (debug with feature unification, and
//! release with or without the feature) cannot activate durability elision via
//! either the macro or the hidden setter, and always execute real OS flushes.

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

#[derive(Clone, Copy)]
enum ActivationAttempt {
    None,
    Macro,
    DirectSetter,
}

fn harness_source(durability_path: &Path, attempt: ActivationAttempt) -> String {
    let path = durability_path
        .to_str()
        .expect("utf-8 durability.rs path")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let activation = match attempt {
        ActivationAttempt::None => "",
        ActivationAttempt::Macro => "    enable_test_fsync_elision!();\n",
        ActivationAttempt::DirectSetter => {
            "    durability::__set_test_fsync_elision_from_cfg_test();\n"
        }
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

fn build_and_run_must_flush(source: &Path, out: &Path, extra_args: &[&str]) {
    let build = compile_harness(source, out, extra_args);
    assert!(
        build.status.success(),
        "compile {} failed: {}",
        out.display(),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(out).output().expect("run non-test binary");
    assert!(
        run.status.success(),
        "run {} failed: {}",
        out.display(),
        String::from_utf8_lossy(&run.stderr)
    );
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
    let macro_rs = scratch.join("macro.rs");
    let direct_rs = scratch.join("direct.rs");
    fs::write(
        &main_rs,
        harness_source(&durability_source(), ActivationAttempt::None),
    )
    .expect("write harness");
    fs::write(
        &macro_rs,
        harness_source(&durability_source(), ActivationAttempt::Macro),
    )
    .expect("write macro harness");
    fs::write(
        &direct_rs,
        harness_source(&durability_source(), ActivationAttempt::DirectSetter),
    )
    .expect("write direct-setter harness");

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
    let debug_macro_rejected = compile_harness(
        &macro_rs,
        &scratch.join("debug-macro-bad"),
        &[
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
    );
    assert!(!debug_macro_rejected.status.success());
    let macro_stderr = String::from_utf8_lossy(&debug_macro_rejected.stderr);
    assert!(
        macro_stderr.contains("can only be invoked in a `#[cfg(test)]` build"),
        "expected non-test compile_error message, got: {macro_stderr}"
    );

    // 3. Calling the hidden setter directly from a non-test debug binary WITH
    //    `test-elide-fsync` unified — even at a Cargo-shaped `deps/...-<16hex>`
    //    executable path — still leaves durability enabled and flushes.
    let deps_dir = scratch.join("deps");
    fs::create_dir_all(&deps_dir).expect("create deps dir");
    build_and_run_must_flush(
        &direct_rs,
        &deps_dir.join("probe-0123456789abcdef"),
        &[
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
    );

    // 4. A non-test debug binary WITH `test-elide-fsync` unified (no call) flushes.
    build_and_run_must_flush(
        &main_rs,
        &scratch.join("debug-unified"),
        &[
            "-C",
            "debug-assertions=on",
            "--cfg",
            "feature=\"test-elide-fsync\"",
        ],
    );

    // 5. A non-test release binary (without the feature) flushes normally.
    build_and_run_must_flush(
        &main_rs,
        &scratch.join("release-prod"),
        &["-C", "opt-level=2", "-C", "debug-assertions=off"],
    );

    let _ = fs::remove_dir_all(&scratch);
}
