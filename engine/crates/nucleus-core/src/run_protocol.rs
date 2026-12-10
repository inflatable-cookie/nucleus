//! The result shapes a run sends and the verbs its report ticket authenticates.
//! Assignments, the CLI help and the parsers read these, so the examples cannot
//! drift from what `Report` accepts.

use serde_json::{Value, json};

use crate::{Head, Review};

/// Verbs a run ticket can authenticate in place of a control command.
pub const TICKET_COMMANDS: &[&str] = &[
    "report",
    "worker-notice",
    "papercut",
    "stage-report",
    "next",
    "watch",
    "unwatch",
    "lane.get",
    "lane.put",
];

const PLACEHOLDER_HEAD: &str = "FULL_SHA";
const PLACEHOLDER_URL: &str = "https://github.com/OWNER/REPO/pull/NUMBER";

/// A result shape a run sends. `None` keeps the placeholder that every prompt
/// has always shown. A head is included only where the shape carries one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportKind<'a> {
    Work {
        url: Option<&'a str>,
        head: Option<&'a Head>,
    },
    BaseFailure {
        base_head: Option<&'a Head>,
    },
    Review {
        decision: Review,
        head: Option<&'a Head>,
    },
    /// A report-only delivery. A lane key adds its artifact and head.
    ReportReady {
        lane: Option<&'a str>,
        head: Option<&'a Head>,
    },
    Blocked,
    Error,
    Question,
    WaveComplete {
        wave: i64,
        head: Option<&'a Head>,
    },
}

impl ReportKind<'_> {
    /// The JSON body an assignment shows for this shape.
    #[must_use]
    pub fn example(self) -> Value {
        let head = |head: Option<&Head>| {
            head.map_or_else(|| json!(PLACEHOLDER_HEAD), |head| json!(head.as_str()))
        };
        match self {
            Self::Work { url, head: pinned } => json!({"work": {
                "url": url.unwrap_or(PLACEHOLDER_URL),
                "head": head(pinned),
                "summary": "ONE_SENTENCE_DESCRIBING_THE_CHANGE",
            }}),
            Self::BaseFailure { base_head } => json!({"base_failure": {
                "base_head": head(base_head),
                "summary": "FAILING_CHECKS_AND_BASE_CAUSE",
            }}),
            Self::Review {
                decision,
                head: pinned,
            } => {
                let changes = decision == Review::Changes;
                let mut review = json!({
                    "head": head(pinned),
                    "decision": decision,
                    "summary": "FULL_FINDINGS",
                    "finding_titles": if changes { vec!["SHORT_TITLE_FOR_EACH_FINDING"] } else { Vec::new() },
                });
                if changes {
                    review["no_code_defect"] = false.into();
                }
                json!({"review": review})
            }
            Self::ReportReady {
                lane: Some(key),
                head: pinned,
            } => json!({"report_ready": {
                "artifact": {"key": key, "version": 1, "digest": "DIGEST"},
                "headline": "HEADLINE",
                "summary": "SUMMARY",
                "head": head(pinned),
            }}),
            Self::ReportReady { lane: None, .. } => {
                json!({"report_ready": {"headline": "HEADLINE", "summary": "FINDINGS"}})
            }
            Self::Blocked => json!({"blocked": {"summary": "REASON"}}),
            Self::Error => json!({"error": {"summary": "REASON"}}),
            Self::Question => json!({"question": {
                "prompt": "CONTEXT AND RECOMMENDATION",
                "options": ["FIRST CHOICE AND CONSEQUENCE", "SECOND CHOICE AND CONSEQUENCE"],
            }}),
            Self::WaveComplete { wave, head: pinned } => json!({"wave_complete": {
                "wave": wave,
                "head": head(pinned),
                "done_ids": [],
                "skipped": [],
                "failed": [],
                "context_pressure": false,
                "summary": "SUMMARY",
            }}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Report;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const URL: &str = "https://github.com/fixture/repository/pull/17";

    #[test]
    fn every_example_parses_as_the_report_it_names() {
        let head: Head = HEAD.parse().unwrap();
        let pinned = Some(&head);
        let cases = [
            (
                ReportKind::Work {
                    url: Some(URL),
                    head: pinned,
                },
                "work",
            ),
            (
                ReportKind::BaseFailure { base_head: pinned },
                "base_failure",
            ),
            (
                ReportKind::Review {
                    decision: Review::Approve,
                    head: pinned,
                },
                "review",
            ),
            (
                ReportKind::Review {
                    decision: Review::Changes,
                    head: pinned,
                },
                "review",
            ),
            (
                ReportKind::ReportReady {
                    lane: None,
                    head: None,
                },
                "report_ready",
            ),
            (
                ReportKind::ReportReady {
                    lane: Some("qa"),
                    head: pinned,
                },
                "report_ready",
            ),
            (ReportKind::Blocked, "blocked"),
            (ReportKind::Error, "error"),
            (ReportKind::Question, "question"),
            (
                ReportKind::WaveComplete {
                    wave: 3,
                    head: pinned,
                },
                "wave_complete",
            ),
        ];
        for (kind, key) in cases {
            let example = kind.example();
            assert!(example.get(key).is_some(), "{kind:?} names {key}");
            let report: Report = serde_json::from_value(example.clone())
                .unwrap_or_else(|error| panic!("{kind:?} as {example}: {error}"));
            match (kind, report) {
                (ReportKind::Work { .. }, Report::Work(_))
                | (ReportKind::BaseFailure { .. }, Report::BaseFailure(_))
                | (ReportKind::Blocked, Report::Blocked(_))
                | (ReportKind::Error, Report::Error(_))
                | (ReportKind::Question, Report::Question { .. })
                | (ReportKind::ReportReady { .. }, Report::ReportReady(_))
                | (ReportKind::WaveComplete { .. }, Report::WaveComplete(_)) => {}
                (
                    ReportKind::Review {
                        decision: expected, ..
                    },
                    Report::Review { decision, .. },
                ) => assert_eq!(decision, expected),
                (kind, other) => panic!("{kind:?} parsed as {other:?}"),
            }
        }
    }

    #[test]
    fn placeholders_match_the_prompt_shapes() {
        assert_eq!(
            ReportKind::Work {
                url: None,
                head: None
            }
            .example()
            .to_string(),
            r#"{"work":{"head":"FULL_SHA","summary":"ONE_SENTENCE_DESCRIBING_THE_CHANGE","url":"https://github.com/OWNER/REPO/pull/NUMBER"}}"#,
        );
        assert_eq!(
            ReportKind::BaseFailure { base_head: None }
                .example()
                .to_string(),
            r#"{"base_failure":{"base_head":"FULL_SHA","summary":"FAILING_CHECKS_AND_BASE_CAUSE"}}"#,
        );
        assert_eq!(
            ReportKind::ReportReady {
                lane: None,
                head: None
            }
            .example()
            .to_string(),
            r#"{"report_ready":{"headline":"HEADLINE","summary":"FINDINGS"}}"#,
        );
        assert_eq!(
            ReportKind::Review {
                decision: Review::Changes,
                head: None
            }
            .example()
            .to_string(),
            r#"{"review":{"decision":"changes","finding_titles":["SHORT_TITLE_FOR_EACH_FINDING"],"head":"FULL_SHA","no_code_defect":false,"summary":"FULL_FINDINGS"}}"#,
        );
    }
}
