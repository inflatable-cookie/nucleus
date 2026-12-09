use serde_json::{Value, json};

use crate::{
    HostError, T3,
    rpc::{Read, Reply},
    task_row::timestamp_ms,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PruneOutcome {
    Pruned,
    Refused,
    Busy,
    Deferred,
}

pub struct PruneWrite {
    pub thread: String,
    pub archived_ms: i64,
    archive_seq: u64,
}

impl T3 {
    /// Whether background retention can request the archive listing now.
    #[must_use]
    pub fn can_prune(&self) -> bool {
        self.request_retry_at().is_none() && self.rpc.with_shell(|shell| shell.is_some())
    }

    /// Read one native archive listing for the batch.
    ///
    /// # Errors
    /// Returns an error if the archive listing is unavailable or invalid.
    pub async fn prune_candidates(
        &self,
        owns: impl Fn(&str, i64) -> bool + Send + Sync,
        cutoff: u64,
    ) -> Result<(Vec<PruneWrite>, bool), HostError> {
        let value = self.archived_shell().await?;
        let archive_seq = value["snapshotSequence"]
            .as_u64()
            .ok_or(HostError::Protocol)?;
        let rows = value["threads"].as_array().ok_or(HostError::Protocol)?;
        let mut candidates = Vec::new();
        for row in rows {
            let id = row["id"].as_str().ok_or(HostError::Protocol)?;
            let Some(at) = row["archivedAt"].as_str() else {
                continue;
            };
            let ms = crate::task_row::timestamp_ms(at)?;
            let stamp = i64::try_from(ms).map_err(|_| HostError::Protocol)?;
            if ms < cutoff && row.get("deletedAt").is_some_and(Value::is_null) && owns(id, stamp) {
                candidates.push(PruneWrite {
                    thread: id.into(),
                    archived_ms: stamp,
                    archive_seq,
                });
            }
        }
        candidates.sort_by(|a, b| (a.archived_ms, &a.thread).cmp(&(b.archived_ms, &b.thread)));
        let more = candidates.len() > 32;
        candidates.truncate(32);
        Ok((candidates, more))
    }

    /// Check the archive at the socket before sending its occurrence-specific command.
    ///
    /// # Errors
    /// Returns an error when the native write or its receipt is uncertain.
    pub async fn prune_thread(
        &self,
        write: &PruneWrite,
        claim: impl FnOnce() -> Result<PruneOutcome, HostError> + Send,
    ) -> Result<PruneOutcome, HostError> {
        if !self.rpc.with_shell(|shell| shell.is_some()) {
            return Ok(PruneOutcome::Deferred);
        }
        let id = &write.thread;
        let payload = json!({"type":"thread.delete","threadId":id,"commandId":format!("{id}-delete-{}",write.archived_ms)});
        let mut outcome = PruneOutcome::Refused;
        let reply = self
            .rpc
            .call_guarded(
                "orchestration.dispatchCommand",
                payload,
                Read::Background,
                || {
                    // The batch listing supplies archive evidence. A held shell
                    // must remain present so any change to this target is visible.
                    let same = self.rpc.with_shell(|shell| {
                        shell.map(|shell| match shell.marker(id) {
                            Some(row) => {
                                row.get("deletedAt").is_some_and(Value::is_null)
                                    && row["archivedAt"]
                                        .as_str()
                                        .and_then(|at| timestamp_ms(at).ok())
                                        == u64::try_from(write.archived_ms).ok()
                            }
                            None => !shell.thread_removed_since(id, write.archive_seq),
                        })
                    });
                    match same {
                        None => outcome = PruneOutcome::Deferred,
                        Some(true) => outcome = claim()?,
                        Some(false) => {}
                    }
                    Ok(outcome == PruneOutcome::Pruned)
                },
            )
            .await;
        match reply {
            Ok(Reply::Value(_)) | Err(HostError::Withheld) => Ok(outcome),
            Ok(Reply::Failure(_)) => Err(HostError::Uncertain),
            Err(error) => Err(error),
        }
    }
}
