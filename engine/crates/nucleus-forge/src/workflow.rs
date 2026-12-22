//! The job graph of one GitHub Actions workflow file, matched to check names.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use yaml_serde::Value;

#[derive(Deserialize)]
pub(super) struct Workflow {
    jobs: BTreeMap<String, Job>,
}

#[derive(Deserialize)]
struct Job {
    #[serde(default)]
    name: Option<Value>,
    #[serde(default)]
    needs: Needs,
    #[serde(default)]
    strategy: Option<Strategy>,
    /// A reusable workflow. Its checks are named `caller / job`.
    #[serde(default)]
    uses: Option<Value>,
}

#[derive(Deserialize)]
struct Strategy {
    #[serde(default)]
    matrix: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Needs {
    One(String),
    Many(Vec<String>),
}

impl Default for Needs {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl Needs {
    fn keys(&self) -> &[String] {
        match self {
            Self::One(key) => std::slice::from_ref(key),
            Self::Many(keys) => keys,
        }
    }
}

/// How a failed check relates to the jobs that never got a runner.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Link {
    /// The check's job needs this cancelled check's job.
    Needs(String),
    Independent,
    Unmapped(String),
}

/// One part of a check name. A pattern may accept more names than its job can
/// produce, but never fewer, so a single fitting job is the right one.
#[derive(Clone)]
enum Piece {
    Text(String),
    Choice(Vec<String>),
    Any,
}

impl Workflow {
    /// Parse a workflow file. `None` means its job graph can't be relied on.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let workflow: Self = yaml_serde::from_str(text).ok()?;
        workflow
            .jobs
            .values()
            .flat_map(|job| job.needs.keys())
            .all(|key| workflow.jobs.contains_key(key))
            .then_some(workflow)
    }

    /// Relate `failed` to the cancelled checks. `other_failures` are failed
    /// checks outside the merge gate: needing one of those is a real failure.
    pub(super) fn link(&self, failed: &str, cancelled: &[&str], other_failures: &[&str]) -> Link {
        let Some(job) = self.job_for(failed) else {
            return unmapped(failed);
        };
        let needs = self.transitive_needs(job);
        let causes = cancelled
            .iter()
            .map(|name| (*name, self.job_for(name)))
            .collect::<Vec<_>>();
        if let Some((name, _)) = causes
            .iter()
            .find(|(_, cause)| cause.is_some_and(|cause| needs.contains(cause)))
        {
            for other in other_failures {
                let Some(other_job) = self.job_for(other) else {
                    return unmapped(other);
                };
                let other_needs = self.transitive_needs(other_job);
                if needs.contains(other_job)
                    && !causes
                        .iter()
                        .any(|(_, cause)| cause.is_some_and(|cause| other_needs.contains(cause)))
                {
                    return Link::Independent;
                }
            }
            return Link::Needs((*name).to_owned());
        }
        for (name, cause) in causes {
            match cause {
                None => return unmapped(name),
                Some(cause) if cause == job && self.jobs[job].uses.is_some() => {
                    return Link::Unmapped(format!(
                        "{failed:?} and {name:?} are in the same reusable workflow"
                    ));
                }
                Some(_) => {}
            }
        }
        Link::Independent
    }

    fn job_for(&self, check: &str) -> Option<&str> {
        let mut fitting = self
            .jobs
            .iter()
            .filter(|(key, job)| job.fits(key, check))
            .map(|(key, _)| key.as_str());
        let job = fitting.next()?;
        fitting.next().is_none().then_some(job)
    }

    fn transitive_needs(&self, job: &str) -> BTreeSet<&str> {
        let mut found = BTreeSet::new();
        let mut open = vec![job];
        while let Some(job) = open.pop() {
            for need in self.jobs[job].needs.keys() {
                if found.insert(need.as_str()) {
                    open.push(need);
                }
            }
        }
        found
    }
}

fn unmapped(check: &str) -> Link {
    Link::Unmapped(format!("{check:?} doesn't match exactly one workflow job"))
}

impl Job {
    fn fits(&self, key: &str, check: &str) -> bool {
        let matrix = self
            .strategy
            .as_ref()
            .and_then(|strategy| strategy.matrix.as_ref());
        let from_key = vec![Piece::Text(key.to_owned())];
        let mut names = match &self.name {
            None => vec![from_key.clone()],
            Some(Value::String(name)) => vec![pieces(name, matrix)],
            Some(_) => vec![vec![Piece::Any]],
        };
        // A name that comes out empty falls back to the job key.
        if matches(&names[0], "") {
            names.push(from_key);
        }
        names.into_iter().any(|mut name| {
            if self.called_fits(name.clone(), check) {
                return true;
            }
            // GitHub appends the matrix values when the name doesn't use them.
            name.extend([
                Piece::Text(" (".into()),
                Piece::Any,
                Piece::Text(")".into()),
            ]);
            matrix.is_some() && self.called_fits(name, check)
        })
    }

    fn called_fits(&self, mut name: Vec<Piece>, check: &str) -> bool {
        if self.uses.is_some() {
            name.extend([Piece::Text(" / ".into()), Piece::Any]);
        }
        // An empty value can leave an outer space that the check name lacks.
        [
            check.to_owned(),
            format!("{check} "),
            format!(" {check}"),
            format!(" {check} "),
        ]
        .iter()
        .any(|check| matches(&name, check))
    }
}

fn pieces(name: &str, matrix: Option<&Value>) -> Vec<Piece> {
    let combinations = matrix.and_then(combinations);
    let mut pieces = Vec::new();
    let mut rest = name;
    while let Some((text, after)) = rest.split_once("${{") {
        pieces.push(Piece::Text(text.to_owned()));
        let Some((expression, tail)) = after.split_once("}}") else {
            pieces.push(Piece::Any);
            return pieces;
        };
        pieces.push(
            expression
                .trim()
                .strip_prefix("matrix.")
                .and_then(|key| matrix_values(combinations.as_deref()?, key))
                .map_or(Piece::Any, Piece::Choice),
        );
        rest = tail;
    }
    pieces.push(Piece::Text(rest.to_owned()));
    pieces
}

type Combination<'a> = BTreeMap<&'a str, &'a Value>;

/// GitHub's limit on the jobs one matrix can make.
const MAX_COMBINATIONS: usize = 256;

/// Expand a matrix as GitHub does, or `None` when the file alone can't tell.
fn combinations(matrix: &Value) -> Option<Vec<Combination<'_>>> {
    let entries = |name: &str| -> Option<Vec<Combination<'_>>> {
        let Some(entries) = matrix.get(name) else {
            return Some(Vec::new());
        };
        entries.as_sequence()?.iter().map(properties).collect()
    };
    if computed(matrix) {
        return None;
    }
    let mut axes = properties(matrix)?;
    axes.remove("include");
    axes.remove("exclude");
    let (include, exclude) = (entries("include")?, entries("exclude")?);
    // GitHub ignores case in property names. Two spellings of one name are
    // left unresolved.
    let names = axes
        .keys()
        .chain(include.iter().flat_map(BTreeMap::keys))
        .copied()
        .collect::<BTreeSet<_>>();
    let folded = names
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    if folded.len() != names.len() {
        return None;
    }

    let mut made: Vec<Combination<'_>> = Vec::new();
    if !axes.is_empty() {
        made.push(Combination::new());
    }
    for (name, values) in &axes {
        let values = values.as_sequence()?;
        if values.is_empty() || made.len() * values.len() > MAX_COMBINATIONS {
            return None;
        }
        made = made
            .iter()
            .flat_map(|combination| {
                values.iter().map(|value| {
                    let mut combination = combination.clone();
                    combination.insert(*name, value);
                    combination
                })
            })
            .collect();
    }
    for entry in exclude {
        let mut kept = Vec::new();
        for combination in made {
            let mut excluded = true;
            for (name, value) in &entry {
                excluded &= same(combination.get(name)?, value)?;
            }
            if !excluded {
                kept.push(combination);
            }
        }
        made = kept;
    }
    // An include entry extends every combination whose original values it keeps.
    // Only an entry that extends none makes a combination of its own.
    let mut added = Vec::new();
    for entry in include {
        let mut extends = false;
        for combination in &mut made {
            let mut fits = true;
            for name in axes.keys() {
                if let Some(value) = entry.get(name) {
                    fits &= same(combination.get(name)?, value)?;
                }
            }
            if fits {
                extends = true;
                combination.extend(entry.iter().filter(|(name, _)| !axes.contains_key(*name)));
            }
        }
        if !extends {
            added.push(entry);
        }
    }
    made.append(&mut added);
    Some(made)
}

fn properties(value: &Value) -> Option<Combination<'_>> {
    value
        .as_mapping()?
        .iter()
        .map(|(name, value)| Some((name.as_str()?, value)))
        .collect()
}

/// Whether any part of the value is an expression GitHub evaluates later.
fn computed(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("${{"),
        Value::Sequence(values) => values.iter().any(computed),
        Value::Mapping(entries) => entries.values().any(computed),
        _ => false,
    }
}

/// Compare two matrix values. `None` where GitHub's looser rules might differ.
fn same(left: &Value, right: &Value) -> Option<bool> {
    if left == right {
        return Some(true);
    }
    let (left, right) = (plain(left)?, plain(right)?);
    (!left.eq_ignore_ascii_case(&right)).then_some(false)
}

/// How GitHub prints a simple value.
fn plain(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(number) => number.as_i64().map(|number| number.to_string()),
        _ => None,
    }
}

/// Every value `matrix.name` takes, or `None` when that can't be told.
fn matrix_values(combinations: &[Combination<'_>], name: &str) -> Option<Vec<String>> {
    if !combinations.iter().any(|made| made.contains_key(name)) {
        return None;
    }
    combinations
        .iter()
        // GitHub prints a missing value as an empty string.
        .map(|made| {
            made.get(name)
                .map_or(Some(String::new()), |value| plain(value))
        })
        .collect()
}

fn matches(pieces: &[Piece], name: &str) -> bool {
    let mut ends = BTreeSet::from([0]);
    for piece in pieces {
        let after = |start: usize, text: &str| {
            name[start..]
                .starts_with(text)
                .then_some(start + text.len())
        };
        ends = match piece {
            Piece::Text(text) => ends.iter().filter_map(|end| after(*end, text)).collect(),
            Piece::Choice(values) => ends
                .iter()
                .flat_map(|end| values.iter().filter_map(|value| after(*end, value)))
                .collect(),
            Piece::Any => {
                let Some(first) = ends.first().copied() else {
                    return false;
                };
                (first..=name.len())
                    .filter(|end| name.is_char_boundary(*end))
                    .collect()
            }
        };
    }
    ends.contains(&name.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CI: &str = "
on:
  pull_request:
jobs:
  changes:
    name: Classify changes
    runs-on: ubuntu-latest
  linux:
    name: Process tests (ubuntu-latest shard ${{ matrix.shard }}/2)
    runs-on: ubuntu-latest
    strategy:
      matrix:
        shard: [1, 2]
  macos:
    name: Process tests (macos-15 full suite)
    needs: changes
    runs-on: macos-15
  coverage:
    name: Process coverage
    needs: [changes, linux, macos]
    if: always()
    runs-on: ubuntu-latest
  publish-check:
    needs: coverage
    if: always()
    runs-on: ubuntu-latest
  unrelated:
    name: Unit ${{ matrix.os }}
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os: [ubuntu-latest, macos-15]
        include:
          - os: windows-2025
  unit-docs:
    name: Unit docs
    runs-on: ubuntu-latest
";
    const MACOS: &str = "Process tests (macos-15 full suite)";

    #[test]
    fn needs_are_followed_directly_and_transitively() {
        let ci = Workflow::parse(CI).unwrap();
        for failed in ["Process coverage", "publish-check"] {
            assert_eq!(ci.link(failed, &[MACOS], &[]), Link::Needs(MACOS.into()));
        }
        for failed in ["Unit ubuntu-latest", "Unit windows-2025", "Unit docs"] {
            assert_eq!(ci.link(failed, &[MACOS], &[]), Link::Independent);
        }
        // One leg of a matrix never needs another.
        assert_eq!(
            ci.link("Unit ubuntu-latest", &["Unit macos-15"], &[]),
            Link::Independent
        );
    }

    #[test]
    fn a_dependent_that_also_needs_a_real_failure_is_not_part_of_the_shortage() {
        let ci = Workflow::parse(CI).unwrap();
        let linux = "Process tests (ubuntu-latest shard 1/2)";
        assert_eq!(
            ci.link("Process coverage", &[MACOS], &[linux]),
            Link::Independent
        );
        for other in ["Unit docs", "publish-check"] {
            assert_eq!(
                ci.link("Process coverage", &[MACOS], &[other]),
                Link::Needs(MACOS.into())
            );
        }
        assert_eq!(
            ci.link("publish-check", &[MACOS], &["Process coverage"]),
            Link::Needs(MACOS.into())
        );
    }

    #[test]
    fn names_map_only_when_exactly_one_job_fits() {
        let map = |jobs: &str, check: &str| {
            Workflow::parse(&format!("jobs: {jobs}"))
                .unwrap()
                .job_for(check)
                .map(str::to_owned)
        };
        for (jobs, check, expected) in [
            ("{a: {name: Same}, b: {name: Same}}", "Same", None),
            ("{a: {name: Same}, b: {name: Other}}", "b", None),
            ("{a: {name: '${{ inputs.name }}'}}", "Anything", Some("a")),
            (
                "{a: {name: 'T ${{ inputs.name }}'}, b: {name: T docs}}",
                "T docs",
                None,
            ),
            (
                "{a: {strategy: {matrix: {os: [mac]}}}}",
                "a (mac)",
                Some("a"),
            ),
            ("{a: {}}", "a (mac)", None),
            (
                "{a: {name: 'T ${{ matrix.v }}', strategy: {matrix: {v: '${{ fromJSON(x) }}'}}}}",
                "T 3",
                Some("a"),
            ),
            // These includes make a combination without `v`, named `T []`.
            (
                "{a: {name: 'T [${{ matrix.v }}]', strategy: {matrix: {v: [1], o: [x], include: [{o: y}]}}}, b: {name: 'T []'}}",
                "T []",
                None,
            ),
            (
                "{a: {name: 'T ${{ matrix.v }}', strategy: {matrix: {include: [{v: 1}, {w: 2}]}}}, b: {name: T}}",
                "T",
                None,
            ),
            (
                "{a: {name: '${{ matrix.v }}', strategy: {matrix: {include: [{v: 1}, {w: 2}]}}}, b: {name: a}}",
                "a",
                None,
            ),
            // These only extend `v: 1`, so every combination has it.
            (
                "{a: {name: 'T [${{ matrix.v }}]', strategy: {matrix: {v: [1], include: [{w: 2}]}}}, b: {name: 'T []'}}",
                "T []",
                Some("b"),
            ),
            (
                "{a: {name: 'T [${{ matrix.v }}]', strategy: {matrix: {v: [1], o: [x], include: [{o: x, w: 2}]}}}, b: {name: 'T []'}}",
                "T []",
                Some("b"),
            ),
            // An include can add a value to some combinations and not others.
            (
                "{a: {name: 'T [${{ matrix.w }}]', strategy: {matrix: {v: [1, 2], include: [{v: 1, w: 3}]}}}, b: {name: 'T []'}}",
                "T []",
                None,
            ),
            (
                "{a: {name: 'T ${{ matrix.v }}', strategy: {matrix: {v: [1, 2], exclude: [{v: 2}]}}}, b: {name: T 2}}",
                "T 2",
                Some("b"),
            ),
            (
                "{a: {name: 'T ${{ matrix.V }}', strategy: {matrix: {v: [mac]}}}, b: {name: T mac}}",
                "T mac",
                None,
            ),
            ("{a: {uses: ./.github/x.yml}}", "a / test", Some("a")),
            ("{a: {uses: ./.github/x.yml}}", "a", None),
        ] {
            assert_eq!(map(jobs, check).as_deref(), expected, "{jobs}: {check}");
        }
    }

    #[test]
    fn unusable_graphs_and_shared_reusable_workflows_stay_unproven() {
        for text in ["jobs: [", "on: push", "jobs: {a: {needs: missing}}"] {
            assert!(Workflow::parse(text).is_none(), "{text}");
        }
        let calls =
            Workflow::parse("jobs: {build: {uses: ./b.yml}, gate: {needs: build, uses: ./g.yml}}")
                .unwrap();
        assert!(matches!(
            calls.link("build / coverage", &["build / mac"], &[]),
            Link::Unmapped(_)
        ));
        assert_eq!(
            calls.link("gate / report", &["build / mac"], &[]),
            Link::Needs("build / mac".into())
        );
    }
}
