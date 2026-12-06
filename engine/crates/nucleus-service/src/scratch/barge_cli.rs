//! Run Barge within the scratch job's mutation deadline.

use std::{
    io::{self, Read, Seek},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use serde::de::DeserializeOwned;

pub(super) struct BargeCli<'a>(pub(super) &'a Path);

impl BargeCli<'_> {
    pub(super) fn data<T: DeserializeOwned>(&self, schema: &str, args: &[&str]) -> Option<T> {
        decode_reply(schema, &self.call(args)?)
    }

    pub(super) fn call(&self, args: &[&str]) -> Option<Vec<u8>> {
        let mut command = Command::new("barge");
        command.arg("--json").args(args);
        output(&mut command, self.0, BARGE_DEADLINE).ok()
    }

    #[cfg(not(test))]
    pub(super) fn sweep_trash(&self, area: &str, volume: &str, original: &Path) -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let mut command = Command::new(exe);
        command
            .args(["sweep-test-trash", area, volume])
            .arg(original);
        output(&mut command, self.0, BARGE_DEADLINE).is_ok()
    }
}

const BARGE_DEADLINE: Duration = Duration::from_secs(10);

pub(super) fn decode_reply<T: DeserializeOwned>(schema: &str, bytes: &[u8]) -> Option<T> {
    #[derive(Deserialize)]
    struct Reply<T> {
        schema: String,
        data: T,
    }
    let reply: Reply<T> = serde_json::from_slice(bytes).ok()?;
    (reply.schema == schema).then_some(reply.data)
}

pub(super) fn output(
    command: &mut Command,
    scratch: &Path,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    // A regular file cannot leave the reader waiting for a descendant to close
    // a pipe. The unlinked file stays within the configured scratch volume.
    let mut stdout = tempfile::tempfile_in(scratch)?;
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(stdout.try_clone()?)
        .process_group(0)
        .spawn()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            result => {
                if let Some(group) = Pid::from_raw(child.id().cast_signed()) {
                    let _ = kill_process_group(group, Signal::KILL);
                }
                child.wait()?;
                return Err(result.err().unwrap_or(io::ErrorKind::TimedOut.into()));
            }
        }
    };
    if !status.success() {
        return Err(io::Error::other(format!("Barge exited with {status}")));
    }
    stdout.rewind()?;
    let mut bytes = Vec::new();
    stdout.take(8 * 1024 * 1024).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn hung_barge_process_group_cannot_write_after_the_deadline() {
        let scratch = tempfile::tempdir().unwrap();
        let late = scratch.path().join("late");
        let mut hung = Command::new("/bin/sh");
        hung.args(["-c", "(sleep 1; touch \"$1\") & wait", "fixture"])
            .arg(&late);
        let started = Instant::now();
        let error = output(&mut hung, scratch.path(), Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        thread::sleep(Duration::from_secs(1));
        assert!(matches!(late.try_exists(), Ok(false)));
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 0);
    }
}
