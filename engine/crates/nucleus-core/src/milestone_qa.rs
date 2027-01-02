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
    #[serde(default, alias = "command")]
    pub selector: String,
    #[serde(default, alias = "run_key")]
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
    let value = milestone_qa_record_value(document)?;
    yaml_serde::from_value(value).map_err(MilestoneQaParseError::InvalidYaml)
}

fn milestone_qa_record_value(document: &str) -> Result<yaml_serde::Value, MilestoneQaParseError> {
    if let Ok(Some(front)) = crate::Brief::frontmatter(document)
        && let Ok(value) = yaml_serde::from_str::<yaml_serde::Value>(front)
        && value.get("verdict").is_some()
    {
        return Ok(value);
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
            Ok(value) if value.get("verdict").is_some() => return Ok(value),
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

const PIN_KEYS: &[&str] = &["pinSha", "pin_sha", "sha", "pin", "commit"];
const SELECTOR_KEYS: &[&str] = &["selector", "command"];
const RUN_KEY_KEYS: &[&str] = &["runKey", "run_key"];
const EXIT_CODE_KEYS: &[&str] = &["exitCode", "exit_code"];
const COUNTS_KEYS: &[&str] = &["counts"];
const LOG_KEYS: &[&str] = &["log", "logRef", "log_ref", "logPath", "log_path"];
const FAILING_KEYS: &[&str] = &["failing"];

fn first_key<'a>(map: &'a yaml_serde::Value, keys: &[&str]) -> Option<&'a yaml_serde::Value> {
    keys.iter()
        .find_map(|key| map.get(*key))
        .filter(|value| !value.is_null())
}

fn is_blank(value: &yaml_serde::Value) -> bool {
    value.as_str().is_some_and(|text| text.trim().is_empty())
}

fn slice_problems(index: usize, slice: &yaml_serde::Value) -> Vec<String> {
    let label = first_key(slice, SELECTOR_KEYS)
        .and_then(yaml_serde::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map_or_else(
            || format!("slice {}", index + 1),
            |selector| format!("slice {} ({selector})", index + 1),
        );
    if !slice.is_mapping() {
        return vec![format!("{label} must be a mapping")];
    }
    let mut problems = Vec::new();
    for (name, keys, text_only) in [
        ("selector", SELECTOR_KEYS, true),
        ("runKey", RUN_KEY_KEYS, true),
        ("counts", COUNTS_KEYS, false),
        ("log", LOG_KEYS, true),
    ] {
        match first_key(slice, keys) {
            None => problems.push(format!("{label} is missing `{name}`")),
            Some(value) if is_blank(value) => {
                problems.push(format!("{label} is missing `{name}`"));
            }
            Some(value) if text_only && !value.is_string() => {
                problems.push(format!("{label} `{name}` must be text"));
            }
            Some(_) => {}
        }
    }
    let exit_code = first_key(slice, EXIT_CODE_KEYS);
    match exit_code.map(yaml_serde::Value::as_i64) {
        None => problems.push(format!("{label} is missing `exitCode`")),
        Some(None) => problems.push(format!("{label} `exitCode` must be an integer")),
        Some(Some(_)) => {}
    }
    match first_key(slice, FAILING_KEYS).map(yaml_serde::Value::as_bool) {
        None => problems.push(format!("{label} is missing `failing`")),
        Some(None) => problems.push(format!("{label} `failing` must be true or false")),
        Some(Some(false)) if exit_code.and_then(yaml_serde::Value::as_i64) != Some(0) => {
            problems.push(format!(
                "{label} has a missing or non-zero `exitCode` but `failing` is false"
            ));
        }
        Some(Some(_)) => {}
    }
    problems
}

/// Structural problems with the record's verdict, slices and faults. The pin is
/// checked separately.
fn record_problems(record: &yaml_serde::Value) -> Vec<String> {
    let mut problems = Vec::new();
    match record.get("verdict").and_then(yaml_serde::Value::as_str) {
        Some("pass" | "fail" | "incomplete") => {}
        _ => problems.push("`verdict` must be pass, fail or incomplete".into()),
    }
    match record.get("slices") {
        None => problems.push("the record has no `slices` list".into()),
        Some(value) => match value.as_sequence() {
            Some(slices) => {
                if slices.is_empty()
                    && record.get("verdict").and_then(yaml_serde::Value::as_str) == Some("pass")
                {
                    problems.push("a `pass` verdict needs at least one slice".into());
                }
                problems.extend(
                    slices
                        .iter()
                        .enumerate()
                        .flat_map(|(index, slice)| slice_problems(index, slice)),
                );
            }
            None => problems.push("`slices` must be a list".into()),
        },
    }
    match record.get("faults") {
        None => problems.push("the record has no `faults` list (use `faults: []`)".into()),
        Some(value) => match value.as_sequence() {
            None => problems.push("`faults` must be a list".into()),
            Some(faults) if faults.iter().any(|fault| !fault.is_string()) => {
                problems.push("each entry in `faults` must be text".into());
            }
            Some(_) => {}
        },
    }
    problems
}

/// Check that a Milestone QA lane document is complete enough to accept.
///
/// Every slice must name its `selector`, `runKey`, `exitCode`, `counts`, `log`
/// and `failing`, and the record must name the attempt's pin. Returns one line
/// per problem; an empty list means the record is well formed.
#[must_use]
pub fn milestone_qa_evidence_problems(document: &str, attempt_pin_sha: &str) -> Vec<String> {
    let record = match milestone_qa_record_value(document) {
        Ok(record) => record,
        Err(error) => return vec![format!("the QA record cannot be read: {error}")],
    };
    let mut problems = Vec::new();
    let pin = attempt_pin_sha.trim().to_ascii_lowercase();
    match first_key(&record, PIN_KEYS) {
        None => problems.push("the record does not name `pinSha`".into()),
        Some(value) => match value.as_str() {
            None => problems.push("`pinSha` must be text".into()),
            Some(sha) if sha.trim().to_ascii_lowercase() != pin => {
                problems.push(format!("`pinSha` does not match the task's pin {pin}"));
            }
            Some(_) => {}
        },
    }
    problems.extend(record_problems(&record));
    // The field checks above give the specific diagnostics. The typed record
    // is what evaluation parses, so anything it rejects must be refused here too.
    if problems.is_empty()
        && let Err(error) = yaml_serde::from_value::<MilestoneQaRecord>(record)
    {
        problems.push(format!("the record does not match the QA schema: {error}"));
    }
    problems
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

    let evidence = milestone_qa_record_value(document)
        .map(|record| record_problems(&record))
        .unwrap_or_default();
    evaluate_parsed_verdict(verdict, pin_lower, slices, faults, evidence)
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
    evidence: Vec<String>,
) -> MilestoneQaEvaluation {
    match verdict {
        MilestoneQaVerdict::Pass => {
            if slices.is_empty() {
                faults.push("QA record declares pass without any slices".into());
                incomplete_eval(Some(pin_lower), "incomplete", slices, faults)
            } else if slices.iter().all(|slice| !slice.failing) && !evidence.is_empty() {
                faults.extend(
                    evidence
                        .into_iter()
                        .map(|problem| format!("incomplete QA evidence: {problem}")),
                );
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

    fn record(slice: &str, verdict: &str) -> String {
        format!(
            "```yaml\npinSha: {PIN}\nverdict: {verdict}\nslices:\n  - selector: engine:fmt\n{slice}faults: []\n```\n"
        )
    }

    const COMPLETE_SLICE: &str = "    runKey: qa-0123456-engine-fmt\n    exitCode: 0\n    counts: \"1 passed\"\n    log: effigy run logs qa-0123456-engine-fmt\n    failing: false\n";

    #[test]
    fn complete_slice_evidence_has_no_problems() {
        let doc = record(COMPLETE_SLICE, "pass");
        assert_eq!(
            milestone_qa_evidence_problems(&doc, PIN),
            Vec::<String>::new()
        );
    }

    #[test]
    fn each_missing_slice_field_is_named_and_a_pass_becomes_incomplete() {
        for field in ["runKey", "exitCode", "counts", "log", "failing"] {
            let prefix = format!("{field}:");
            let mut slice = COMPLETE_SLICE
                .lines()
                .filter(|line| !line.trim_start().starts_with(&prefix))
                .collect::<Vec<_>>()
                .join("\n");
            slice.push('\n');
            let doc = record(&slice, "pass");
            let problems = milestone_qa_evidence_problems(&doc, PIN);
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.contains(&format!("`{field}`"))
                        && problem.contains("engine:fmt")),
                "{field}: {problems:?}"
            );
            let eval = evaluate_milestone_qa_record(&doc, PIN, None, None);
            // A missing exit code is a failure; every other gap is incomplete evidence.
            let expected = if field == "exitCode" {
                MilestoneQaVerdict::Fail
            } else {
                MilestoneQaVerdict::Incomplete
            };
            assert_eq!(eval.verdict, expected, "{field} verdict");
        }
    }

    #[test]
    fn evidence_check_rejects_unreadable_wrong_pin_and_missing_faults() {
        let problems = milestone_qa_evidence_problems("no record here", PIN);
        assert!(problems[0].contains("cannot be read"), "{problems:?}");

        let other = "fedcba9876543210fedcba9876543210fedcba98";
        let wrong = record(COMPLETE_SLICE, "pass").replace(PIN, other);
        let problems = milestone_qa_evidence_problems(&wrong, PIN);
        assert!(
            problems.iter().any(|p| p.contains("does not match")),
            "{problems:?}"
        );

        let no_faults = record(COMPLETE_SLICE, "pass").replace("faults: []\n", "");
        let problems = milestone_qa_evidence_problems(&no_faults, PIN);
        assert!(
            problems.iter().any(|p| p.contains("`faults`")),
            "{problems:?}"
        );
    }

    #[test]
    fn nonzero_exit_with_failing_false_is_flagged() {
        let slice = COMPLETE_SLICE.replace("exitCode: 0", "exitCode: 101");
        let problems = milestone_qa_evidence_problems(&record(&slice, "fail"), PIN);
        assert!(
            problems.iter().any(|p| p.contains("`failing` is false")),
            "{problems:?}"
        );
    }

    #[test]
    fn wrong_field_types_are_refused_with_field_names() {
        let mapping_log = record(
            &COMPLETE_SLICE.replace(
                "log: effigy run logs qa-0123456-engine-fmt",
                "log:\n      path: x",
            ),
            "pass",
        );
        let problems = milestone_qa_evidence_problems(&mapping_log, PIN);
        assert!(
            problems.iter().any(|p| p.contains("`log` must be text")),
            "{problems:?}"
        );

        let mapping_run_key = record(
            &COMPLETE_SLICE.replace("runKey: qa-0123456-engine-fmt", "runKey:\n      a: b"),
            "pass",
        );
        let problems = milestone_qa_evidence_problems(&mapping_run_key, PIN);
        assert!(
            problems.iter().any(|p| p.contains("`runKey` must be text")),
            "{problems:?}"
        );

        let mapping_faults =
            record(COMPLETE_SLICE, "fail").replace("faults: []", "faults:\n  - code: 1");
        let problems = milestone_qa_evidence_problems(&mapping_faults, PIN);
        assert!(
            problems.iter().any(|p| p.contains("`faults` must be text")),
            "{problems:?}"
        );
    }

    #[test]
    fn empty_pass_is_refused_but_empty_fail_and_incomplete_are_not() {
        let doc = |verdict: &str| {
            format!(
                "```yaml\npinSha: {PIN}\nverdict: {verdict}\nslices: []\nfaults:\n  - runner disk full\n```\n"
            )
        };
        let problems = milestone_qa_evidence_problems(&doc("pass"), PIN);
        assert!(
            problems.iter().any(|p| p.contains("at least one slice")),
            "{problems:?}"
        );
        for verdict in ["fail", "incomplete"] {
            assert_eq!(
                milestone_qa_evidence_problems(&doc(verdict), PIN),
                Vec::<String>::new(),
                "{verdict}"
            );
        }
    }
}
