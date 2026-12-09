//! Machine-readable Milestone QA record parsing and verdict evaluation.

use serde::{Deserialize, Serialize};

use crate::Head;

/// Machine-readable QA verdict recorded in a milestone's delivery lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneQaVerdict {
    Pass,
    Fail,
    Incomplete,
}

/// One selector slice recorded in a Milestone QA lane document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneQaSlice {
    #[serde(alias = "command")]
    pub selector: String,
    #[serde(alias = "run_key")]
    pub run_key: String,
    #[serde(default, alias = "exit_code")]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub counts: Option<serde_json::Value>,
    #[serde(
        default,
        alias = "logRef",
        alias = "log_ref",
        alias = "logPath",
        alias = "log_path"
    )]
    pub log: Option<String>,
    #[serde(default)]
    pub failing: bool,
}

/// Parsed machine-readable QA block from a Milestone QA lane document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneQaRecord {
    #[serde(
        default,
        alias = "pin_sha",
        alias = "sha",
        alias = "pin",
        alias = "commit"
    )]
    pub pin_sha: Option<String>,
    pub verdict: MilestoneQaVerdict,
    #[serde(default)]
    pub slices: Vec<MilestoneQaSlice>,
    #[serde(default)]
    pub faults: Vec<String>,
}

/// Result of verifying a QA record against the milestone attempt's pinned SHA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneQaEvaluation {
    pub verdict: MilestoneQaVerdict,
    pub cause: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin_sha: Option<String>,
    pub slices: Vec<MilestoneQaSlice>,
    pub faults: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

/// A missing or invalid machine-readable QA record.
#[derive(Debug)]
pub enum MilestoneQaParseError {
    MissingVerdict,
    InvalidYaml(yaml_serde::Error),
}
impl std::fmt::Display for MilestoneQaParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingVerdict => f.write_str(
                "QA lane document does not contain a machine-readable `verdict` YAML block",
            ),
            Self::InvalidYaml(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for MilestoneQaParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidYaml(error) => Some(error),
            Self::MissingVerdict => None,
        }
    }
}

/// Extract and parse the machine-readable YAML QA record from a lane document.
///
/// Accepts either YAML frontmatter (`--- ... ---` at the start) or fenced
/// ```` ```yaml ```` / ```` ```yml ```` code blocks, selecting the last block
/// containing a `verdict` key.
///
/// # Errors
/// Returns an error if no `verdict` YAML block is present or YAML deserialization fails.
pub fn parse_milestone_qa_record(
    document: &str,
) -> Result<MilestoneQaRecord, MilestoneQaParseError> {
    if let Ok(Some(front)) = crate::Brief::frontmatter(document)
        && let Ok(value) = yaml_serde::from_str::<yaml_serde::Value>(front)
        && value.get("verdict").is_some()
    {
        return yaml_serde::from_value(value).map_err(MilestoneQaParseError::InvalidYaml);
    }

    let mut candidates = Vec::new();
    let mut in_yaml = false;
    let mut current = String::new();
    for line in document.lines() {
        let trimmed = line.trim();
        if !in_yaml {
            if matches!(trimmed, "```yaml" | "```yml") {
                in_yaml = true;
                current.clear();
            }
        } else if trimmed == "```" {
            in_yaml = false;
            candidates.push(current.clone());
        } else {
            current.push_str(line);
            current.push('\n');
        }
    }

    let mut last_error = None;
    for block in candidates.into_iter().rev() {
        match yaml_serde::from_str::<yaml_serde::Value>(&block) {
            Ok(value) if value.get("verdict").is_some() => {
                return yaml_serde::from_value(value).map_err(MilestoneQaParseError::InvalidYaml);
            }
            Ok(_) => {}
            Err(err) => {
                if last_error.is_none() {
                    last_error = Some(MilestoneQaParseError::InvalidYaml(err));
                }
            }
        }
    }

    Err(last_error.unwrap_or(MilestoneQaParseError::MissingVerdict))
}

/// Evaluate a Milestone QA lane document against the attempt's pinned SHA.
#[must_use]
pub fn evaluate_milestone_qa_record(
    document: &str,
    attempt_pin_sha: &str,
    planning_base: Option<&Head>,
    delivery_head: Option<&Head>,
) -> MilestoneQaEvaluation {
    let parsed = parse_milestone_qa_record(document);
    let (record_pin, slices, mut faults, parsed_verdict) = match parsed {
        Ok(mut record) => {
            for slice in &mut record.slices {
                if slice.exit_code != Some(0) {
                    slice.failing = true;
                }
            }
            (
                record.pin_sha.map(|sha| sha.trim().to_ascii_lowercase()),
                record.slices,
                record.faults,
                Some(record.verdict),
            )
        }
        Err(err) => (None, Vec::new(), vec![err.to_string()], None),
    };

    let pin_lower = attempt_pin_sha.trim().to_ascii_lowercase();
    let planning_mismatch = planning_base.is_some_and(|head| head.as_str() != pin_lower);
    let delivery_mismatch = delivery_head.is_some_and(|head| head.as_str() != pin_lower);
    let record_mismatch = record_pin.as_deref().is_some_and(|sha| sha != pin_lower);

    if planning_mismatch || delivery_mismatch || record_mismatch {
        faults.push(format!(
            "QA artifact SHA does not match attempt pin {pin_lower}"
        ));
        return MilestoneQaEvaluation {
            verdict: MilestoneQaVerdict::Incomplete,
            cause: "pin_mismatch".into(),
            pin_sha: record_pin
                .or_else(|| delivery_head.map(|head| head.as_str().to_owned()))
                .or_else(|| planning_base.map(|head| head.as_str().to_owned())),
            slices,
            faults,
            next_action: Some("reopen".into()),
        };
    }

    if record_pin.is_none() && delivery_head.is_none() {
        faults.push("QA record does not name the pinned commit SHA".into());
        return MilestoneQaEvaluation {
            verdict: MilestoneQaVerdict::Incomplete,
            cause: "incomplete".into(),
            pin_sha: None,
            slices,
            faults,
            next_action: Some("reopen".into()),
        };
    }

    let Some(verdict) = parsed_verdict else {
        return incomplete_eval(Some(pin_lower), "incomplete", slices, faults);
    };

    evaluate_parsed_verdict(verdict, pin_lower, slices, faults)
}

fn incomplete_eval(
    pin_sha: Option<String>,
    cause: &str,
    slices: Vec<MilestoneQaSlice>,
    faults: Vec<String>,
) -> MilestoneQaEvaluation {
    MilestoneQaEvaluation {
        verdict: MilestoneQaVerdict::Incomplete,
        cause: cause.into(),
        pin_sha,
        slices,
        faults,
        next_action: Some("reopen".into()),
    }
}

fn evaluate_parsed_verdict(
    verdict: MilestoneQaVerdict,
    pin_lower: String,
    slices: Vec<MilestoneQaSlice>,
    mut faults: Vec<String>,
) -> MilestoneQaEvaluation {
    match verdict {
        MilestoneQaVerdict::Pass => {
            if slices.is_empty() {
                faults.push("QA record declares pass without any slices".into());
                incomplete_eval(Some(pin_lower), "incomplete", slices, faults)
            } else if slices.iter().any(|slice| slice.failing) {
                MilestoneQaEvaluation {
                    verdict: MilestoneQaVerdict::Fail,
                    cause: "fail".into(),
                    pin_sha: Some(pin_lower),
                    slices,
                    faults,
                    next_action: Some("file_repairs".into()),
                }
            } else {
                MilestoneQaEvaluation {
                    verdict: MilestoneQaVerdict::Pass,
                    cause: "passed".into(),
                    pin_sha: Some(pin_lower),
                    slices,
                    faults,
                    next_action: None,
                }
            }
        }
        MilestoneQaVerdict::Fail => {
            let next_action = if slices.iter().any(|slice| slice.failing) {
                "file_repairs"
            } else {
                "reopen"
            };
            MilestoneQaEvaluation {
                verdict: MilestoneQaVerdict::Fail,
                cause: "fail".into(),
                pin_sha: Some(pin_lower),
                slices,
                faults,
                next_action: Some(next_action.into()),
            }
        }
        MilestoneQaVerdict::Incomplete => {
            incomplete_eval(Some(pin_lower), "incomplete", slices, faults)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn parses_fenced_yaml_and_frontmatter_qa_records() {
        let fenced = format!(
            "# QA Run\n\n```yaml\npinSha: {PIN}\nverdict: pass\nslices:\n  - selector: engine:fmt\n    runKey: qa-0123456-engine-fmt\n    exitCode: 0\n    counts: \"1 passed\"\n    log: effigy run logs qa-0123456-engine-fmt\n    failing: false\nfaults: []\n```\n"
        );
        let eval = evaluate_milestone_qa_record(&fenced, PIN, None, None);
        assert_eq!(eval.verdict, MilestoneQaVerdict::Pass);
        assert_eq!(eval.cause, "passed");
        assert!(eval.next_action.is_none());
        assert_eq!(eval.slices.len(), 1);

        let frontmatter = format!(
            "---\npinSha: {PIN}\nverdict: fail\nslices:\n  - selector: engine:nextest\n    runKey: qa-0123456-engine-nextest\n    exitCode: 101\n    counts: \"1 failed\"\n    log: effigy run logs qa-0123456-engine-nextest\n    failing: true\nfaults: []\n---\nSummary"
        );
        let eval = evaluate_milestone_qa_record(&frontmatter, PIN, None, None);
        assert_eq!(eval.verdict, MilestoneQaVerdict::Fail);
        assert_eq!(eval.cause, "fail");
        assert_eq!(eval.next_action.as_deref(), Some("file_repairs"));
    }

    #[test]
    fn pin_mismatch_and_fault_only_never_pass() {
        let other = "fedcba9876543210fedcba9876543210fedcba98";
        let mismatch = format!(
            "```yaml\npinSha: {other}\nverdict: pass\nslices:\n  - selector: engine:fmt\n    runKey: qa-fedcba9-engine-fmt\n    exitCode: 0\n    failing: false\n```\n"
        );
        let eval = evaluate_milestone_qa_record(&mismatch, PIN, None, None);
        assert_eq!(eval.verdict, MilestoneQaVerdict::Incomplete);
        assert_eq!(eval.cause, "pin_mismatch");
        assert_eq!(eval.next_action.as_deref(), Some("reopen"));

        let fault_only = format!(
            "```yaml\npinSha: {PIN}\nverdict: fail\nslices: []\nfaults:\n  - runner disk full\n```\n"
        );
        let eval = evaluate_milestone_qa_record(&fault_only, PIN, None, None);
        assert_eq!(eval.verdict, MilestoneQaVerdict::Fail);
        assert_eq!(eval.next_action.as_deref(), Some("reopen"));
    }

    #[test]
    fn missing_or_null_slice_exit_code_fails_even_when_verdict_is_pass() {
        for (label, exit_line) in [("omitted", ""), ("null", "    exitCode: null\n")] {
            let doc = format!(
                "```yaml\npinSha: {PIN}\nverdict: pass\nslices:\n  - selector: engine:nextest\n    runKey: qa-0123456-engine-nextest\n{exit_line}    failing: false\nfaults: []\n```\n"
            );
            let eval = evaluate_milestone_qa_record(&doc, PIN, None, None);
            assert_eq!(
                eval.verdict,
                MilestoneQaVerdict::Fail,
                "{label} exitCode must not pass"
            );
            assert_eq!(eval.cause, "fail", "{label} exitCode cause");
            assert_eq!(
                eval.next_action.as_deref(),
                Some("file_repairs"),
                "{label} exitCode next_action"
            );
            assert_eq!(eval.slices.len(), 1);
            assert!(
                eval.slices[0].failing,
                "{label} exitCode must mark slice failing"
            );
        }
    }
}
