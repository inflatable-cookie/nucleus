//! Validated batch manifests and deterministic shard assignment.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub items: Vec<ManifestItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManifestItem {
    pub id: String,
    pub shard_key: Option<String>,
    #[serde(deserialize_with = "deserialize_payload")]
    pub payload: serde_json::Value,
}

fn deserialize_payload<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<serde_json::Value, D::Error> {
    serde_json::Value::deserialize(deserializer)
}

/// A manifest cannot be partitioned as requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestError(&'static str);

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ManifestError {}

impl Manifest {
    /// Validate input and return shard indices in manifest order.
    ///
    /// # Errors
    /// Returns an error when the manifest or shard count is invalid.
    pub fn partition(&self, shards: u32) -> Result<Vec<usize>, ManifestError> {
        if self.version != 1 {
            return Err(ManifestError("unsupported manifest version"));
        }
        if self.items.is_empty() {
            return Err(ManifestError("manifest items must not be empty"));
        }
        if !(1..=32).contains(&shards) {
            return Err(ManifestError("invalid shard count"));
        }
        let mut ids = HashSet::new();
        let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (ordinal, item) in self.items.iter().enumerate() {
            if item.id.trim().is_empty()
                || item.id.len() > 256
                || item.id.chars().any(char::is_control)
            {
                return Err(ManifestError(
                    "manifest item id must be non-blank, at most 256 bytes and contain no control characters",
                ));
            }
            if !ids.insert(&item.id) {
                return Err(ManifestError("duplicate manifest item id"));
            }
            if serde_json::to_vec(&item.payload)
                .map_err(|_| ManifestError("invalid payload"))?
                .len()
                > 65536
            {
                return Err(ManifestError("manifest item payload exceeds 64 KiB"));
            }
            groups
                .entry(item.shard_key.as_deref().unwrap_or(&item.id))
                .or_default()
                .push(ordinal);
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by(|(a, x), (b, y)| {
            y.len()
                .cmp(&x.len())
                .then_with(|| Sha256::digest(a.as_bytes()).cmp(&Sha256::digest(b.as_bytes())))
                .then_with(|| a.cmp(b))
        });
        let mut counts = vec![0; (shards as usize).min(groups.len())];
        let mut assignment = vec![0; self.items.len()];
        for (_, ordinals) in groups {
            let index = counts
                .iter()
                .enumerate()
                .min_by_key(|&(i, count)| (*count, i))
                .map(|(i, _)| i)
                .ok_or(ManifestError("manifest items must not be empty"))?;
            counts[index] += ordinals.len();
            for ordinal in ordinals {
                assignment[ordinal] = index;
            }
        }
        Ok(assignment)
    }
}

/// Durable stage of a single branch in a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardPhase {
    Queued,
    Working,
    WaveReviewing,
    WaveChanges,
    PrPublishing,
    PrReviewing,
    Merging,
    Closing,
    Done,
    Cancelled,
    Blocked,
    Error,
}

impl ShardPhase {
    #[must_use]
    pub const fn terminal(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }

    #[must_use]
    pub const fn wave_worker(self) -> bool {
        matches!(self, Self::Working | Self::WaveChanges)
    }

    /// Project the standard PR lifecycle onto the shard, retaining its wave stage
    /// when a worker is preparing, continuing or revising a published PR.
    #[must_use]
    pub const fn after_task_phase(self, phase: crate::Phase) -> Self {
        use crate::Phase;
        match phase {
            Phase::Queued => Self::Queued,
            Phase::Working => match self {
                Self::WaveChanges => Self::WaveChanges,
                Self::PrPublishing | Self::PrReviewing | Self::Merging | Self::Closing => {
                    Self::PrPublishing
                }
                _ => Self::Working,
            },
            Phase::Reviewing => match self {
                Self::WaveReviewing => Self::WaveReviewing,
                _ => Self::PrReviewing,
            },
            Phase::Merging => Self::Merging,
            Phase::Closing => Self::Closing,
            Phase::Done => Self::Done,
            Phase::Cancelled => Self::Cancelled,
            Phase::Blocked => Self::Blocked,
            Phase::ReportReady | Phase::Error => Self::Error,
        }
    }

    #[must_use]
    pub const fn after_wave(more_items: bool, changed: bool) -> Self {
        if more_items {
            Self::Working
        } else if changed {
            Self::PrPublishing
        } else {
            Self::Closing
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAttention {
    Finished,
    Waiting,
    Active,
    Attention,
}

/// Parent phase follows the earliest unresolved stage. Attention is independent.
#[must_use]
pub fn aggregate_phase(phases: &[ShardPhase]) -> crate::Phase {
    use crate::Phase as P;
    use ShardPhase as S;

    if phases.iter().all(|s| *s == S::Queued) {
        return P::Queued;
    }
    if phases.iter().all(|s| s.terminal()) {
        return if phases.contains(&S::Done) {
            P::Done
        } else {
            P::Cancelled
        };
    }
    for (stages, phase) in [
        (
            &[
                S::Queued,
                S::Working,
                S::WaveReviewing,
                S::WaveChanges,
                S::PrPublishing,
            ][..],
            P::Working,
        ),
        (&[S::Error][..], P::Error),
        (&[S::Blocked][..], P::Blocked),
        (&[S::PrReviewing][..], P::Reviewing),
        (&[S::Merging][..], P::Merging),
    ] {
        if stages.iter().any(|stage| phases.contains(stage)) {
            return phase;
        }
    }
    P::Closing
}

#[must_use]
pub fn aggregate_attention(
    shards: impl IntoIterator<Item = (ShardPhase, TaskAttention)>,
) -> TaskAttention {
    shards
        .into_iter()
        .map(|(phase, attention)| match phase {
            ShardPhase::Done | ShardPhase::Cancelled => {
                if attention == TaskAttention::Attention {
                    TaskAttention::Attention
                } else {
                    TaskAttention::Finished
                }
            }
            ShardPhase::Blocked | ShardPhase::Error => TaskAttention::Attention,
            _ => attention.max(TaskAttention::Waiting),
        })
        .max()
        .unwrap_or(TaskAttention::Finished)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemReason {
    pub id: String,
    pub reason: String,
}

/// Worker outcomes for the still-leased items of one wave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaveComplete {
    pub wave: i64,
    pub head: crate::Head,
    pub done_ids: Vec<String>,
    pub skipped: Vec<ItemReason>,
    pub failed: Vec<ItemReason>,
    #[serde(default)]
    pub context_pressure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_changed: Option<bool>,
    pub summary: String,
}

/// Git and scratch attestations use the same wave identity as the callback.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaveCheckpoint {
    pub task: String,
    pub shard: i64,
    pub wave: i64,
    pub done: Vec<String>,
    pub skipped: Vec<ItemReason>,
    pub failed: Vec<ItemReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemOutcome<'a> {
    Done(&'a str),
    Skipped(&'a ItemReason),
    Failed(&'a ItemReason),
}

impl<'a> ItemOutcome<'a> {
    #[must_use]
    pub fn id(self) -> &'a str {
        match self {
            Self::Done(id) => id,
            Self::Skipped(item) | Self::Failed(item) => &item.id,
        }
    }
}

impl WaveComplete {
    pub fn outcomes(&self) -> impl Iterator<Item = ItemOutcome<'_>> {
        outcomes(&self.done_ids, &self.skipped, &self.failed)
    }
}

impl WaveCheckpoint {
    pub fn outcomes(&self) -> impl Iterator<Item = ItemOutcome<'_>> {
        outcomes(&self.done, &self.skipped, &self.failed)
    }
}

fn outcomes<'a>(
    done: &'a [String],
    skipped: &'a [ItemReason],
    failed: &'a [ItemReason],
) -> impl Iterator<Item = ItemOutcome<'a>> {
    done.iter()
        .map(|id| ItemOutcome::Done(id))
        .chain(skipped.iter().map(ItemOutcome::Skipped))
        .chain(failed.iter().map(ItemOutcome::Failed))
}

/// Check the outcome IDs before a transition writes any items.
#[must_use]
pub fn valid_outcomes<'a>(
    mut leased: BTreeSet<&str>,
    outcomes: impl IntoIterator<Item = ItemOutcome<'a>>,
    require_all: bool,
) -> bool {
    outcomes
        .into_iter()
        .all(|outcome| leased.remove(outcome.id()))
        && (!require_all || leased.is_empty())
}

/// Choose how to resume once the exact previous turn has settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveRecovery {
    Complete,
    Continue,
    ReleaseLease,
}

#[must_use]
pub const fn recover_wave(
    remaining: bool,
    attributed: bool,
    clean_at_checkpoint: bool,
) -> WaveRecovery {
    if !remaining && clean_at_checkpoint {
        WaveRecovery::Complete
    } else if remaining && !attributed && clean_at_checkpoint {
        WaveRecovery::ReleaseLease
    } else {
        WaveRecovery::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn partitions_groups_deterministically_and_clamps_shards() {
        let manifest: Manifest = serde_json::from_value(json!({"version":1,"items":[
            {"id":"a", "shardKey":"group", "payload":null},
            {"id":"b", "shardKey":"group", "payload":{}},
            {"id":"c", "payload":1}
        ]}))
        .unwrap();
        let assignment = manifest.partition(32).unwrap();
        assert_eq!(assignment, manifest.partition(32).unwrap());
        assert_eq!(assignment[0], assignment[1]);
        assert_ne!(assignment[0], assignment[2]);
    }

    #[test]
    fn aggregate_phase_and_attention_are_independent() {
        use ShardPhase as S;
        use TaskAttention as A;

        assert_eq!(
            aggregate_phase(&[S::Queued, S::Queued]),
            crate::Phase::Queued
        );
        assert_eq!(
            aggregate_phase(&[S::Queued, S::Done]),
            crate::Phase::Working
        );
        assert_eq!(
            aggregate_phase(&[S::Error, S::Working]),
            crate::Phase::Working
        );
        assert_eq!(
            aggregate_phase(&[S::Merging, S::PrReviewing]),
            crate::Phase::Reviewing
        );
        assert_eq!(
            aggregate_phase(&[S::Closing, S::Blocked]),
            crate::Phase::Blocked
        );
        assert_eq!(
            aggregate_phase(&[S::Done, S::Cancelled]),
            crate::Phase::Done
        );
        assert_eq!(
            aggregate_phase(&[S::Cancelled, S::Cancelled]),
            crate::Phase::Cancelled
        );
        assert_eq!(
            aggregate_attention([(S::Working, A::Active), (S::Error, A::Waiting)]),
            A::Attention
        );
        assert_eq!(
            aggregate_attention([(S::Merging, A::Waiting), (S::Working, A::Attention)]),
            A::Attention
        );
        assert_eq!(
            aggregate_attention([(S::Done, A::Active), (S::Working, A::Active)]),
            A::Active
        );
        assert_eq!(
            aggregate_attention([(S::Done, A::Attention), (S::Working, A::Active)]),
            A::Attention
        );
        assert_eq!(
            aggregate_attention([(S::Cancelled, A::Attention), (S::Cancelled, A::Finished)]),
            A::Attention
        );
        assert_eq!(
            aggregate_attention([(S::Cancelled, A::Finished), (S::Cancelled, A::Finished)]),
            A::Finished
        );
    }

    #[test]
    fn recovery_releases_only_an_unattributed_clean_wave() {
        use WaveRecovery as R;
        assert_eq!(recover_wave(true, false, true), R::ReleaseLease);
        assert_eq!(recover_wave(true, true, true), R::Continue);
        assert_eq!(recover_wave(true, false, false), R::Continue);
        assert_eq!(recover_wave(false, true, false), R::Continue);
        assert_eq!(recover_wave(false, true, true), R::Complete);
    }

    #[test]
    fn rejects_invalid_manifests() {
        assert!(
            serde_json::from_value::<Manifest>(json!({"version":1,"items":[{"id":"a"}]})).is_err()
        );
        for value in [
            json!({"version":2,"items":[{"id":"a","payload":1}]}),
            json!({"version":1,"items":[]}),
            json!({"version":1,"items":[{"id":" ","payload":1}]}),
            json!({"version":1,"items":[{"id":"a","payload":1},{"id":"a","payload":2}]}),
        ] {
            assert!(
                serde_json::from_value::<Manifest>(value)
                    .unwrap()
                    .partition(1)
                    .is_err()
            );
        }
    }
}
