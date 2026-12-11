use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Deserializer, Serialize, de};

use super::{Complexity, Effort, TaskWeight};
use crate::{Brief, QueuePriority, Role};

/// The engine policy declared in a brief's `queue` frontmatter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BriefPolicy {
    pub complexity: Option<Complexity>,
    pub batch: Option<BatchPolicy>,
    pub priority: Option<QueuePriority>,
    /// Kept as written, so a stored brief with another value stays readable.
    #[serde(default, deserialize_with = "present_value")]
    weight: Option<yaml_serde::Value>,
    pub critical: bool,
    #[serde(default, deserialize_with = "optional_notify")]
    notify_origin_on_closeout: Option<bool>,
    merge_hold: Option<bool>,
    #[serde(default, deserialize_with = "optional_text")]
    merge_hold_reason: Option<String>,
    profile_requests: Requests,
    #[serde(default, deserialize_with = "present")]
    preferred_profile_id: Option<()>,
    #[serde(default, deserialize_with = "optional_bool")]
    pub report_only: Option<bool>,
    #[serde(default, deserialize_with = "optional_text")]
    pub report_lane: Option<String>,
    #[serde(default)]
    baseline_lane: Option<BaselineSelection>,
    lane: Option<LaneSelection>,
    #[serde(default, deserialize_with = "optional_lane_keys")]
    lanes: Option<Vec<String>>,
    #[serde(deserialize_with = "lane_keys")]
    pub lane_documents: Vec<String>,
    #[serde(deserialize_with = "lane_keys")]
    pub depends_on: Vec<String>,
    #[serde(deserialize_with = "lane_keys")]
    pub worker_notice_projects: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    interactive: Option<()>,
    #[serde(flatten)]
    unknown: BTreeMap<String, yaml_serde::Value>,
}

/// Admission settings for a manifest task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct BatchPolicy {
    pub shards: u32,
    pub wave_size: u32,
    pub rotate_every_waves: Option<u32>,
    pub review_mode: BatchReviewMode,
    pub exception_sweep: ExceptionSweep,
}

impl Default for BatchPolicy {
    fn default() -> Self {
        Self {
            shards: 1,
            wave_size: 10,
            rotate_every_waves: None,
            review_mode: BatchReviewMode::Final,
            exception_sweep: ExceptionSweep::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BatchReviewMode {
    #[default]
    Final,
    Wave,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ExceptionSweep {
    pub enabled: bool,
    pub complexity: Option<Complexity>,
    #[serde(default, deserialize_with = "batch_profile_request")]
    pub profile_request: Option<ProfileRequest>,
}
impl Default for ExceptionSweep {
    fn default() -> Self {
        Self {
            enabled: true,
            complexity: None,
            profile_request: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum LaneSelection {
    Key(#[serde(deserialize_with = "text_scalar")] String),
    Keys(#[serde(deserialize_with = "lane_keys")] Vec<String>),
}

/// A baseline lane reference in a report-only brief's `queue` frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum BaselineSpec {
    Key(#[serde(deserialize_with = "text_scalar")] String),
    Pinned(PinnedBaseline),
}

impl BaselineSpec {
    /// Return the referenced lane key.
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::Key(key) => key,
            Self::Pinned(pinned) => &pinned.key,
        }
    }
}

/// A baseline lane pinned to an explicit version (and optional SHA-256 digest).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinnedBaseline {
    #[serde(deserialize_with = "text_scalar")]
    pub key: String,
    pub version: u64,
    #[serde(default, deserialize_with = "optional_text")]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum BaselineSelection {
    One(BaselineSpec),
    Many(Vec<BaselineSpec>),
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<()>, D::Error> {
    de::IgnoredAny::deserialize(deserializer).map(|_| Some(()))
}

fn present_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<yaml_serde::Value>, D::Error> {
    yaml_serde::Value::deserialize(deserializer).map(Some)
}

fn optional_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    text_scalar(deserializer).map(Some)
}

fn optional_notify<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    match yaml_serde::Value::deserialize(deserializer)? {
        yaml_serde::Value::Bool(value) => Ok(Some(value)),
        _ => Err(de::Error::custom(
            "expected a Boolean notifyOriginOnCloseout value",
        )),
    }
}

fn optional_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    match yaml_serde::Value::deserialize(deserializer)? {
        yaml_serde::Value::Bool(value) => Ok(Some(value)),
        _ => Err(de::Error::custom("expected a Boolean reportOnly value")),
    }
}

fn lane_keys<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    struct Key(#[serde(deserialize_with = "text_scalar")] String);
    Ok(Vec::<Key>::deserialize(deserializer)?
        .into_iter()
        .map(|key| key.0)
        .collect())
}

fn optional_lane_keys<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    lane_keys(deserializer).map(Some)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct Requests {
    worker: Option<ProfileRequest>,
    reviewer: Option<ProfileRequest>,
}

const fn default_required() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRequest {
    #[serde(deserialize_with = "text_scalar")]
    pub profile_id: String,
    #[serde(deserialize_with = "text_scalar")]
    pub reason: String,
    #[serde(default = "default_required")]
    pub required: bool,
    pub thinking_option_id: Option<Effort>,
}

fn batch_profile_request<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ProfileRequest>, D::Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct StrictRequest {
        #[serde(deserialize_with = "text_scalar")]
        profile_id: String,
        #[serde(deserialize_with = "text_scalar")]
        reason: String,
        #[serde(default = "default_required")]
        required: bool,
        thinking_option_id: Option<Effort>,
    }
    Ok(
        Option::<StrictRequest>::deserialize(deserializer)?.map(|request| ProfileRequest {
            profile_id: request.profile_id,
            reason: request.reason,
            required: request.required,
            thinking_option_id: request.thinking_option_id,
        }),
    )
}

// YAML's direct string reader also accepts booleans and numbers. A routing
// request must supply text for both its profile ID and its justification.
fn text_scalar<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    match yaml_serde::Value::deserialize(deserializer)? {
        yaml_serde::Value::String(text) => Ok(text),
        _ => Err(de::Error::custom("expected a text scalar")),
    }
}

#[derive(Debug)]
pub enum BriefPolicyError {
    UnclosedFrontmatter,
    RetiredProfile,
    RetiredInteractive,
    UnknownQueueKey(String),
    Weight(String),
    MergeHoldReason,
    InvalidFrontmatter(yaml_serde::Error),
    UnjustifiedRequest(Role),
    ReportPolicy(&'static str),
    WorkerNoticeProjects(&'static str),
    Batch(&'static str),
}

impl fmt::Display for BriefPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RetiredProfile => f.write_str("queue.preferredProfileId is retired; use queue.profileRequests.worker with profileId and reason (required: false for a hint)"),
            Self::RetiredInteractive => f.write_str("queue.interactive is retired; submit the work as a normal brief"),
            Self::UnknownQueueKey(key) => write!(f, "unknown queue key: queue.{key}"),
            Self::Weight(value) => write!(
                f,
                "unsupported queue.weight value: {value}; use light, normal or heavy"
            ),
            Self::MergeHoldReason => f.write_str("queue.mergeHold: true requires a queue.mergeHoldReason of 1 to 4000 characters"),
            Self::UnclosedFrontmatter => {
                f.write_str("brief frontmatter is missing its closing delimiter")
            }
            Self::InvalidFrontmatter(error) => write!(f, "invalid routing frontmatter: {error}"),
            Self::ReportPolicy(message) | Self::WorkerNoticeProjects(message) | Self::Batch(message) => f.write_str(message),
            Self::UnjustifiedRequest(role) => write!(
                f,
                "{role:?} profile request needs a profile ID and a reason of 1 to 4000 characters"
            ),
        }
    }
}

impl std::error::Error for BriefPolicyError {}

impl BriefPolicy {
    /// Whether the dispatching planner gets a completion notice at Done or
    /// Cancelled. Notices are on unless the brief sets `false` (ruling 55).
    #[must_use]
    pub fn notifies_origin_on_closeout(&self) -> bool {
        self.notify_origin_on_closeout.unwrap_or(true)
    }

    /// Validate routing keys on a new brief.
    ///
    /// # Errors
    /// Returns an error for unsupported keys or invalid policy.
    pub fn submitted(brief: &str) -> Result<Self, BriefPolicyError> {
        Self::parse(brief)?.validate(&Self::default())
    }

    /// Validate a replacement brief against the stored policy.
    ///
    /// # Errors
    /// Returns an error for new or changed unknown keys or invalid policy.
    pub fn amended(&self, brief: &str) -> Result<Self, BriefPolicyError> {
        let next = Self::parse(brief)?.validate(self)?;
        if next.batch != self.batch {
            return Err(BriefPolicyError::Batch("queue.batch is set at admission"));
        }
        if next.worker_notice_projects != self.worker_notice_projects {
            return Err(BriefPolicyError::WorkerNoticeProjects(
                "queue.workerNoticeProjects is set at admission",
            ));
        }
        Ok(next)
    }

    /// The declared task weight, `normal` when the brief names none.
    #[must_use]
    pub fn weight(&self) -> TaskWeight {
        self.weight
            .as_ref()
            .and_then(|value| yaml_serde::from_value(value.clone()).ok())
            .unwrap_or_default()
    }

    fn validate(self, stored: &Self) -> Result<Self, BriefPolicyError> {
        if let Some(batch) = &self.batch {
            if !(1..=32).contains(&batch.shards)
                || !(1..=250).contains(&batch.wave_size)
                || batch.rotate_every_waves == Some(0)
            {
                return Err(BriefPolicyError::Batch("invalid queue.batch bounds"));
            }
            if self.report_only == Some(true) {
                return Err(BriefPolicyError::Batch(
                    "queue.batch cannot be combined with queue.reportOnly",
                ));
            }
        }
        if self.worker_notice_projects.len() > 4 {
            return Err(BriefPolicyError::WorkerNoticeProjects(
                "queue.workerNoticeProjects accepts up to four registered projects",
            ));
        }
        if self.preferred_profile_id.is_some() {
            return Err(BriefPolicyError::RetiredProfile);
        }
        if self.interactive.is_some() {
            return Err(BriefPolicyError::RetiredInteractive);
        }
        if let Some((key, _)) = self
            .unknown
            .iter()
            .find(|(key, value)| stored.unknown.get(*key) != Some(*value))
        {
            return Err(BriefPolicyError::UnknownQueueKey(key.clone()));
        }
        if let Some(value) = self
            .weight
            .as_ref()
            .filter(|value| stored.weight.as_ref() != Some(*value))
            && yaml_serde::from_value::<TaskWeight>(value.clone()).is_err()
        {
            let shown = match value {
                yaml_serde::Value::String(text) => text.clone(),
                other => yaml_serde::to_string(other)
                    .map_err(BriefPolicyError::InvalidFrontmatter)?
                    .trim()
                    .to_owned(),
            };
            return Err(BriefPolicyError::Weight(shown));
        }
        if self.merge_hold == Some(true) {
            if self
                .merge_hold_reason()
                .is_none_or(|reason| reason.is_empty() || reason.chars().count() > 4000)
            {
                return Err(BriefPolicyError::MergeHoldReason);
            }
            if self.report_only == Some(true) {
                return Err(BriefPolicyError::ReportPolicy(
                    "queue.mergeHold cannot be combined with queue.reportOnly",
                ));
            }
        }
        if !self.baselines().is_empty() {
            if self.report_only != Some(true) {
                return Err(BriefPolicyError::ReportPolicy(
                    "queue.baselineLane requires queue.reportOnly: true",
                ));
            }
            let mut seen = std::collections::BTreeSet::new();
            for spec in self.baselines() {
                let key = spec.key();
                if key.trim().is_empty() || key.trim() != key {
                    return Err(BriefPolicyError::ReportPolicy(
                        "queue.baselineLane keys must be non-empty",
                    ));
                }
                if !seen.insert(key) {
                    return Err(BriefPolicyError::ReportPolicy(
                        "queue.baselineLane keys must be distinct",
                    ));
                }
                if Some(key) == self.report_lane.as_deref() {
                    return Err(BriefPolicyError::ReportPolicy(
                        "queue.baselineLane cannot match queue.reportLane",
                    ));
                }
                if let BaselineSpec::Pinned(pinned) = spec {
                    if pinned.version == 0 {
                        return Err(BriefPolicyError::ReportPolicy(
                            "queue.baselineLane version must be at least 1",
                        ));
                    }
                    if let Some(digest) = &pinned.digest
                        && (digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()))
                    {
                        return Err(BriefPolicyError::ReportPolicy(
                            "queue.baselineLane digest must be a 64-character hex SHA-256",
                        ));
                    }
                }
            }
        }
        Ok(self)
    }

    /// Return the reason when the brief declares a merge hold.
    #[must_use]
    pub fn merge_hold_reason(&self) -> Option<&str> {
        self.merge_hold_reason
            .as_deref()
            .filter(|_| self.merge_hold == Some(true))
            .map(str::trim)
    }

    /// Write the explicit promotion choice into a papercut's task brief.
    ///
    /// # Errors
    /// Returns an error if the brief's existing YAML cannot be read.
    pub fn with_complexity(
        brief: &str,
        complexity: Complexity,
    ) -> Result<String, BriefPolicyError> {
        use yaml_serde::{Mapping, Value};

        let error = BriefPolicyError::InvalidFrontmatter;
        let front =
            Brief::frontmatter(brief).map_err(|()| BriefPolicyError::UnclosedFrontmatter)?;
        let (mut document, body) = if let Some(front) = front {
            let document: Option<Mapping> = yaml_serde::from_str(front).map_err(error)?;
            let (_, lines) = brief
                .split_once('\n')
                .ok_or(BriefPolicyError::UnclosedFrontmatter)?;
            let body = lines[front.len()..]
                .split_once('\n')
                .map_or("", |(_, body)| body);
            (document.unwrap_or_default(), body)
        } else {
            (Mapping::new(), brief)
        };
        let key = Value::String("queue".into());
        let queue: Option<Mapping> =
            yaml_serde::from_value(document.remove(&key).unwrap_or(Value::Null)).map_err(error)?;
        let mut queue = queue.unwrap_or_default();
        queue.insert(
            Value::String("complexity".into()),
            yaml_serde::to_value(complexity).map_err(error)?,
        );
        document.insert(key, Value::Mapping(queue));
        let yaml = yaml_serde::to_string(&document).map_err(error)?;
        Ok(format!("---\n{yaml}---\n{body}"))
    }

    /// Insert `title` into the brief's frontmatter when it declares none.
    /// A declared non-blank `title` wins and the brief is returned unchanged.
    /// Missing frontmatter is created. An empty `title` never changes the brief.
    ///
    /// # Errors
    /// Returns an error if the brief's existing YAML cannot be read.
    pub fn with_title_if_missing(brief: &str, title: &str) -> Result<String, BriefPolicyError> {
        use yaml_serde::{Mapping, Value};

        let title = title.trim();
        if title.is_empty() {
            return Ok(brief.to_owned());
        }
        let error = BriefPolicyError::InvalidFrontmatter;
        let front =
            Brief::frontmatter(brief).map_err(|()| BriefPolicyError::UnclosedFrontmatter)?;
        let (mut document, body) = if let Some(front) = front {
            let document: Option<Mapping> = yaml_serde::from_str(front).map_err(error)?;
            let (_, lines) = brief
                .split_once('\n')
                .ok_or(BriefPolicyError::UnclosedFrontmatter)?;
            let body = lines[front.len()..]
                .split_once('\n')
                .map_or("", |(_, body)| body);
            (document.unwrap_or_default(), body)
        } else {
            (Mapping::new(), brief)
        };
        let key = Value::String("title".into());
        if document
            .get(&key)
            .and_then(Value::as_str)
            .is_some_and(|declared| !declared.trim().is_empty())
        {
            return Ok(brief.to_owned());
        }
        document.insert(key, Value::String(title.to_owned()));
        let yaml = yaml_serde::to_string(&document).map_err(error)?;
        Ok(format!("---\n{yaml}---\n{body}"))
    }

    /// Read the YAML block at the start of the brief. Plain milestone 1 briefs
    /// and briefs without a routing section keep the normal defaults.
    ///
    /// # Errors
    /// Returns an error for invalid routing data or an unjustified role request.
    pub fn parse(brief: &str) -> Result<Self, BriefPolicyError> {
        #[derive(Deserialize)]
        struct Frontmatter {
            queue: Option<BriefPolicy>,
        }
        let Some(front) =
            Brief::frontmatter(brief).map_err(|()| BriefPolicyError::UnclosedFrontmatter)?
        else {
            return Ok(Self::default());
        };
        let parsed: Option<Frontmatter> =
            yaml_serde::from_str(front).map_err(BriefPolicyError::InvalidFrontmatter)?;
        let mut policy = parsed.and_then(|front| front.queue).unwrap_or_default();
        policy.normalize_requests()?;
        if policy.lane.is_some() && policy.lanes.is_some() {
            return Err(BriefPolicyError::ReportPolicy(
                "provide queue.lane or queue.lanes, not both",
            ));
        }
        if let Some(lane) = policy.report_lane.clone() {
            match policy.report_only {
                None => policy.report_only = Some(true),
                Some(true) => {}
                Some(false) => {
                    return Err(BriefPolicyError::ReportPolicy(
                        "queue.reportLane requires queue.reportOnly: true",
                    ));
                }
            }
            let lanes = policy
                .lanes
                .get_or_insert_with(|| match policy.lane.take() {
                    Some(LaneSelection::Key(key)) => vec![key],
                    Some(LaneSelection::Keys(keys)) => keys,
                    None => Vec::new(),
                });
            if !lanes.contains(&lane) {
                lanes.push(lane);
            }
        }
        Ok(policy)
    }

    /// Return the lane keys declared in held queue frontmatter.
    #[must_use]
    pub fn lanes(&self) -> &[String] {
        self.lanes.as_deref().unwrap_or_else(|| match &self.lane {
            Some(LaneSelection::Key(key)) => std::slice::from_ref(key),
            Some(LaneSelection::Keys(keys)) => keys,
            None => &[],
        })
    }

    /// Return the baseline lane references declared in held queue frontmatter.
    #[must_use]
    pub fn baselines(&self) -> &[BaselineSpec] {
        match &self.baseline_lane {
            Some(BaselineSelection::One(spec)) => std::slice::from_ref(spec),
            Some(BaselineSelection::Many(specs)) => specs,
            None => &[],
        }
    }

    #[must_use]
    pub fn request(&self, role: Role) -> Option<&ProfileRequest> {
        match role {
            Role::Worker => self.profile_requests.worker.as_ref(),
            Role::Reviewer => self.profile_requests.reviewer.as_ref(),
        }
    }

    fn normalize_requests(&mut self) -> Result<(), BriefPolicyError> {
        for (role, request) in [
            (Role::Worker, &mut self.profile_requests.worker),
            (Role::Reviewer, &mut self.profile_requests.reviewer),
        ] {
            if let Some(request) = request {
                request.profile_id = request.profile_id.trim().to_owned();
                request.reason = request.reason.trim().to_owned();
                if request.profile_id.is_empty()
                    || request.reason.is_empty()
                    || request.reason.chars().count() > 4000
                {
                    return Err(BriefPolicyError::UnjustifiedRequest(role));
                }
            }
        }
        if let Some(request) = self
            .batch
            .as_mut()
            .and_then(|batch| batch.exception_sweep.profile_request.as_mut())
        {
            request.profile_id = request.profile_id.trim().to_owned();
            request.reason = request.reason.trim().to_owned();
            if request.profile_id.is_empty()
                || request.reason.is_empty()
                || request.reason.chars().count() > 4000
            {
                return Err(BriefPolicyError::UnjustifiedRequest(Role::Worker));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod submission_tests {
    use super::{BriefPolicy, TaskWeight};

    #[test]
    fn worker_notice_destinations_are_optional_and_fixed_at_admission() {
        let brief =
            |queue: &str| format!("---\nqueue:\n  complexity: low\n{queue}\n---\nHeld work");
        let empty = brief("");
        let named = brief("  workerNoticeProjects: [Dependency, another]");
        let legacy = BriefPolicy::submitted(&empty).unwrap();
        assert!(legacy.worker_notice_projects.is_empty());
        assert!(legacy.amended(&named).is_err());
        let policy = BriefPolicy::submitted(&named).unwrap();
        assert_eq!(policy.amended(&named).unwrap(), policy);
        assert!(policy.amended(&empty).is_err());
        for invalid in ["Dependency", "[true]", "[one, two, three, four, five]"] {
            assert!(
                BriefPolicy::submitted(&brief(&format!("  workerNoticeProjects: {invalid}")))
                    .is_err()
            );
        }
    }

    #[test]
    fn retired_selector_only_refuses_new_or_amended_input() {
        let brief = "---\nqueue:\n  preferredProfileId: old\n---\nHeld work";
        assert!(BriefPolicy::parse(brief).is_ok());
        assert!(
            BriefPolicy::submitted(brief)
                .unwrap_err()
                .to_string()
                .contains("queue.profileRequests.worker")
        );
    }

    #[test]
    fn retired_interactive_only_refuses_new_or_amended_input() {
        let brief = "---\nqueue:\n  interactive: true\n---\nHeld work";
        assert!(BriefPolicy::parse(brief).is_ok());
        assert!(
            BriefPolicy::submitted(brief)
                .unwrap_err()
                .to_string()
                .contains("queue.interactive is retired")
        );
    }

    #[test]
    fn only_submitted_briefs_refuse_legacy_queue_keys() {
        let brief = "---\nqueue:\n  complexity: high\n  scope: complex\n---\nHeld work";
        assert!(BriefPolicy::parse(brief).unwrap().complexity.is_some());
        assert_eq!(
            BriefPolicy::submitted(brief).unwrap_err().to_string(),
            "unknown queue key: queue.scope"
        );
    }

    #[test]
    fn amendments_can_keep_or_remove_but_cannot_add_or_change_unknown_queue_keys() {
        let brief = "---\nqueue:\n  complexity: high\n  scope: complex\n---\nHeld work";
        let stored = BriefPolicy::parse(brief).unwrap();
        assert!(
            stored
                .amended(&brief.replace("Held work", "Amended work"))
                .is_ok()
        );
        assert!(
            stored
                .amended(&brief.replace("  scope: complex\n", ""))
                .is_ok()
        );
        for (entry, key) in [
            ("scope: general", "scope"),
            ("scope: complex\n  mergeHlod: true", "mergeHlod"),
        ] {
            let replacement = brief.replace("scope: complex", entry);
            assert_eq!(
                stored.amended(&replacement).unwrap_err().to_string(),
                format!("unknown queue key: queue.{key}")
            );
        }
    }

    #[test]
    fn weight_defaults_to_normal_and_refuses_other_values_by_name() {
        let brief = |entry: &str| format!("---\nqueue:\n  complexity: high\n{entry}---\nWork");
        let parsed = |entry: &str| BriefPolicy::submitted(&brief(entry)).unwrap().weight();
        assert_eq!(parsed(""), TaskWeight::Normal);
        for (value, weight) in [
            ("light", TaskWeight::Light),
            ("normal", TaskWeight::Normal),
            ("heavy", TaskWeight::Heavy),
        ] {
            assert_eq!(parsed(&format!("  weight: {value}\n")), weight);
        }
        let held = BriefPolicy::parse(&brief("")).unwrap();
        for (value, shown) in [
            ("huge", "huge"),
            ("Heavy", "Heavy"),
            ("3", "3"),
            ("", "null"),
        ] {
            let replacement = brief(&format!("  weight: {value}\n"));
            for refused in [
                BriefPolicy::submitted(&replacement),
                held.amended(&replacement),
            ] {
                assert_eq!(
                    refused.unwrap_err().to_string(),
                    format!("unsupported queue.weight value: {shown}; use light, normal or heavy")
                );
            }
        }
        // A stored brief with another value stays readable and amendable.
        let legacy = brief("  weight: fewer\n");
        let stored = BriefPolicy::parse(&legacy).unwrap();
        assert_eq!(stored.weight(), TaskWeight::Normal);
        assert!(stored.amended(&legacy.replace("Work", "Amended")).is_ok());
        assert!(stored.amended(&brief("  weight: heavy\n")).is_ok());
    }

    #[test]
    fn a_merge_hold_requires_a_reason() {
        for reason in ["", "  mergeHoldReason: '   '\n"] {
            let brief = format!("---\nqueue:\n  mergeHold: true\n{reason}---\nHeld work");
            assert!(
                BriefPolicy::submitted(&brief)
                    .unwrap_err()
                    .to_string()
                    .contains("requires a queue.mergeHoldReason")
            );
        }
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    #[test]
    fn validates_batch_defaults_bounds_and_amendments() {
        let brief =
            |batch: &str| format!("---\nqueue:\n  complexity: low\n  batch: {batch}\n---\nWork");
        let policy = BriefPolicy::submitted(&brief("{}")).unwrap();
        assert_eq!(policy.batch, Some(BatchPolicy::default()));
        for invalid in [
            "{shards: 0}",
            "{shards: 33}",
            "{waveSize: 0}",
            "{waveSize: 251}",
            "{rotateEveryWaves: 0}",
            "{reviewMode: other}",
            "{typo: 1}",
            "{exceptionSweep: {profileRequest: {profileId: x, reason: why, typo: true}}}",
        ] {
            assert!(
                BriefPolicy::submitted(&brief(invalid)).is_err(),
                "{invalid}"
            );
        }
        assert!(policy.amended(&brief("{shards: 2}")).is_err());
        assert!(
            BriefPolicy::submitted(&brief(
                "{exceptionSweep: {profileRequest: {profileId: x, reason: ' '}}}"
            ))
            .is_err()
        );
        let requested = BriefPolicy::submitted(&brief(
            "{exceptionSweep: {profileRequest: {profileId: ' x ', reason: ' why '}}}",
        ))
        .unwrap();
        let request = requested
            .batch
            .unwrap()
            .exception_sweep
            .profile_request
            .unwrap();
        assert_eq!(
            (request.profile_id.as_str(), request.reason.as_str()),
            ("x", "why")
        );
        assert!(
            BriefPolicy::submitted("---\nqueue:\n  batch: {}\n  reportOnly: true\n---\nWork")
                .is_err()
        );
    }
}

#[cfg(test)]
mod title_tests {
    use super::BriefPolicy;

    #[test]
    fn missing_titles_are_injected_and_declared_titles_win() {
        let injected =
            BriefPolicy::with_title_if_missing("# Goal\n\nDo the thing.\n", "Ship the export")
                .unwrap();
        assert!(injected.starts_with("---\n"));
        assert!(injected.contains("title: Ship the export"));
        assert!(injected.ends_with("# Goal\n\nDo the thing.\n"));
        // Injecting again is a no-op.
        assert_eq!(
            BriefPolicy::with_title_if_missing(&injected, "Ship the export").unwrap(),
            injected
        );

        let queued = "---\nqueue:\n  complexity: low\n---\n\n# Goal\n";
        let with_title = BriefPolicy::with_title_if_missing(queued, "Ship the export").unwrap();
        assert!(with_title.contains("title: Ship the export"));
        assert!(with_title.contains("complexity: low"));

        let declared = "---\ntitle: Keep me\nqueue:\n  complexity: low\n---\n\n# Goal\n";
        assert_eq!(
            BriefPolicy::with_title_if_missing(declared, "Ship the export").unwrap(),
            declared
        );

        let blank = "---\ntitle: '   '\nqueue:\n  complexity: low\n---\n\n# Goal\n";
        let replaced = BriefPolicy::with_title_if_missing(blank, "Ship the export").unwrap();
        assert!(replaced.contains("title: Ship the export"));
        assert!(!replaced.contains("title: '   '"));

        // An empty lead title never changes the brief.
        assert_eq!(
            BriefPolicy::with_title_if_missing(queued, "   ").unwrap(),
            queued
        );
    }
}

#[cfg(test)]
mod cleanup_c3_tests {
    use super::*;

    #[test]
    fn report_lane_implies_report_only_and_adds_lane_while_explicit_values_hold() {
        let implied = BriefPolicy::submitted(
            "---\nqueue:\n  complexity: low\n  reportLane: qa\n---\nCheck it.",
        )
        .unwrap();
        assert_eq!(implied.report_only, Some(true));
        assert_eq!(implied.report_lane.as_deref(), Some("qa"));
        assert_eq!(implied.lanes(), ["qa"]);

        let merged = BriefPolicy::submitted(
            "---\nqueue:\n  complexity: low\n  lane: notes\n  reportLane: qa\n---\nCheck it.",
        )
        .unwrap();
        assert_eq!(merged.report_only, Some(true));
        assert_eq!(merged.lanes(), ["notes", "qa"]);

        let deduped = BriefPolicy::submitted(
            "---\nqueue:\n  complexity: low\n  lanes: [qa, notes]\n  reportLane: qa\n---\nCheck it.",
        )
        .unwrap();
        assert_eq!(deduped.lanes(), ["qa", "notes"]);

        let refused = BriefPolicy::submitted(
            "---\nqueue:\n  complexity: low\n  reportOnly: false\n  reportLane: qa\n---\nCheck it.",
        );
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("requires queue.reportOnly: true")
        );
    }

    #[test]
    fn profile_requests_default_to_required_unless_explicitly_false() {
        let policy = BriefPolicy::submitted(
            "---\nqueue:\n  complexity: high\n  profileRequests:\n    worker: {profileId: sol, reason: build}\n    reviewer: {profileId: peer, reason: review, required: false}\n  batch:\n    exceptionSweep:\n      profileRequest: {profileId: sweep, reason: recover}\n---\nWork.",
        )
        .unwrap();
        assert!(policy.request(Role::Worker).unwrap().required);
        assert!(!policy.request(Role::Reviewer).unwrap().required);
        assert!(
            policy
                .batch
                .unwrap()
                .exception_sweep
                .profile_request
                .unwrap()
                .required
        );
    }

    #[test]
    fn baseline_lane_validates_report_only_pins_and_distinct_keys() {
        let single = BriefPolicy::submitted(
            "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: qa-r1\n---\nCompare.",
        )
        .unwrap();
        assert_eq!(single.baselines(), [BaselineSpec::Key("qa-r1".into())]);

        let digest = "a".repeat(64);
        let pinned = BriefPolicy::submitted(&format!(
            "---\nqueue:\n  complexity: low\n  reportOnly: true\n  baselineLane:\n    - qa-r1\n    - key: docs-r1\n      version: 3\n      digest: {digest}\n---\nCompare.",
        ))
        .unwrap();
        assert_eq!(
            pinned.baselines(),
            [
                BaselineSpec::Key("qa-r1".into()),
                BaselineSpec::Pinned(PinnedBaseline {
                    key: "docs-r1".into(),
                    version: 3,
                    digest: Some(digest),
                }),
            ]
        );

        for (yaml, expected) in [
            (
                "---\nqueue:\n  complexity: low\n  baselineLane: qa-r1\n---\nNo reportOnly.",
                "requires queue.reportOnly: true",
            ),
            (
                "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: qa-r2\n---\nSame lane.",
                "cannot match queue.reportLane",
            ),
            (
                "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: [qa-r1, qa-r1]\n---\nDuplicate.",
                "must be distinct",
            ),
            (
                "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: {key: qa-r1, version: 0}\n---\nZero version.",
                "version must be at least 1",
            ),
            (
                "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: {key: qa-r1, version: 1, digest: bad}\n---\nBad digest.",
                "64-character hex SHA-256",
            ),
        ] {
            let err = BriefPolicy::submitted(yaml).unwrap_err().to_string();
            assert!(err.contains(expected), "{yaml}: {err}");
        }
    }
}
