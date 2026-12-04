//! Validated batch manifests and deterministic shard assignment.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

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

impl Manifest {
    /// Validate input and return shard indices in manifest order.
    ///
    /// # Errors
    /// Returns an error when the manifest or shard count is invalid.
    pub fn partition(&self, shards: u32) -> Result<Vec<usize>, &'static str> {
        if self.version != 1 {
            return Err("unsupported manifest version");
        }
        if self.items.is_empty() {
            return Err("manifest items must not be empty");
        }
        if !(1..=32).contains(&shards) {
            return Err("invalid shard count");
        }
        let mut ids = HashSet::new();
        let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (ordinal, item) in self.items.iter().enumerate() {
            if item.id.trim().is_empty()
                || item.id.len() > 256
                || item.id.chars().any(char::is_control)
            {
                return Err(
                    "manifest item id must be non-blank, at most 256 bytes and contain no control characters",
                );
            }
            if !ids.insert(&item.id) {
                return Err("duplicate manifest item id");
            }
            if serde_json::to_vec(&item.payload)
                .map_err(|_| "invalid payload")?
                .len()
                > 65536
            {
                return Err("manifest item payload exceeds 64 KiB");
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
                .ok_or("manifest items must not be empty")?;
            counts[index] += ordinals.len();
            for ordinal in ordinals {
                assignment[ordinal] = index;
            }
        }
        Ok(assignment)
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
