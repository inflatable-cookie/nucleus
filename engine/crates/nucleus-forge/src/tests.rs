use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::Duration,
};

use nucleus_core::{
    CheckState, Entry, Head, Host, Identity, LaunchInputs, Phase, PullRequest, Report, Review,
    RunState, Workspace,
};
use serde_json::Value;

use super::*;

const PR_URL: &str = "https://github.com/example/fixture/pull/7";
const PR_PATH: &str = "/repos/example/fixture/pulls/7";

fn sha(digit: char) -> Head {
    digit.to_string().repeat(40).parse().expect("fixture SHA")
}

/// An admission which lets the write leave.
fn admitted() -> std::future::Ready<bool> {
    std::future::ready(true)
}

fn admit_merge(_: Head) -> std::future::Ready<bool> {
    admitted()
}

#[derive(Debug)]
struct ObservedMerge {
    write: MergeWrite,
    observed: Result<Forge, ForgeError>,
}

impl GitHub {
    async fn merge_and_readback<Admission: Future<Output = bool>>(
        &self,
        task: &Task,
        target: &PullTarget,
        require_up_to_date_base: bool,
        admit: impl FnOnce(Head) -> Admission,
    ) -> Result<ObservedMerge, ForgeError> {
        let attempt = self
            .merge(task, target, require_up_to_date_base, admit)
            .await?;
        let (write, observed) = attempt.readback(self).await;
        Ok(ObservedMerge { write, observed })
    }
}

fn branches() -> Branches {
    Branches::new("example/fixture", "main", "ns-task-1").expect("valid fixture branches")
}

fn task_with_approval() -> Task {
    let pr = PullRequest {
        url: PR_URL.into(),
        head: sha('a'),
    };
    let mut task = Task::new(
        Identity {
            id: "task-1".into(),
            reference: "fixture#7".into(),
            repository: "example/fixture".into(),
            base: "main".into(),
            entry: Entry::ReviewEntry,
            origin_thread: None,
        },
        "Review the greeting".into(),
        Some(pr.clone()),
    );
    let obs = Observation {
        forge: Observed::Known(Forge::Open {
            pr,
            checks: CheckState::Ready,
        }),
        host: Observed::Unknown,
        workspace: Observed::Known(Workspace::Clean(sha('a'))),
    };
    let credential = task
        .reserve_grouped_launch(
            &obs,
            LaunchInputs {
                scratch: None,
                thread: "reviewer".into(),
                started_at: 1,
                input: "review".into(),
            },
            &[7; 32],
            None,
            "fixture-group".into(),
        )
        .expect("launch reviewer");
    let instance = task.run().expect("run").launch().instance.clone();
    task.record_report(
        &instance,
        credential.as_bytes(),
        Report::Review {
            head: sha('a'),
            decision: Review::Approve,
            summary: "Reviewed".into(),
            finding_titles: Vec::new(),
            no_code_defect: false,
        },
    )
    .expect("record approval");
    assert_eq!(
        task.reconcile(&Observation {
            host: Observed::Known(Host::Current {
                instance,
                state: RunState::Ended
            }),
            ..obs
        }),
        Action::Advance(Phase::Merging)
    );
    task
}

fn pull(head: char, merged: bool) -> Value {
    json!({
        "number": 7, "html_url": PR_URL, "merged": merged,
        "user": {"id": 11, "login": "fixture-author"},
        "state": if merged { "closed" } else { "open" },
        "merge_commit_sha": if merged { Some(sha('f')) } else { None },
        "head": {"ref": "ns-task-1", "sha": sha(head), "repo": {"full_name": "example/fixture"}},
        "base": {"ref": "main", "sha": sha('b'), "repo": {"full_name": "example/fixture"}}
    })
}

#[tokio::test]
async fn finds_the_single_open_pull_for_the_task_branch_and_base() {
    let listed = json!({"html_url": PR_URL});
    let (forge, calls) = server(vec![
        Some(json!([])),
        Some(json!([listed])),
        Some(json!([listed, listed])),
    ]);
    let branches = branches();

    assert_eq!(forge.find_open(&branches).await.unwrap(), None);
    assert_eq!(
        forge.find_open(&branches).await.unwrap(),
        Some(branches.target(PR_URL).unwrap())
    );
    assert!(matches!(
        forge.find_open(&branches).await,
        Err(ForgeError::Ambiguous)
    ));

    for call in calls.join().unwrap() {
        assert_eq!(
            call.method_and_path.trim_end(),
            "GET /repos/example/fixture/pulls?state=open&head=example%3Ans-task-1&base=main&per_page=2 HTTP/1.1"
        );
    }
}

#[tokio::test]
async fn branch_cleanup_checks_for_open_pulls_across_bases() {
    let (forge, calls) = server(vec![
        Some(json!({"data":{"repository":{"pullRequests":{"totalCount":0}}}})),
        Some(json!({"data":{"repository":{"pullRequests":{"totalCount":1}}}})),
        Some(
            json!({"data":{"repository":{"pullRequests":{"totalCount":0}}},
            "errors":[{"message":"lookup incomplete"}]}),
        ),
    ]);
    let branches = branches();
    assert!(!forge.has_open_branch_pr(&branches).await.unwrap());
    assert!(forge.has_open_branch_pr(&branches).await.unwrap());
    assert!(matches!(
        forge.has_open_branch_pr(&branches).await,
        Err(ForgeError::Incomplete)
    ));

    for call in calls.join().unwrap() {
        assert_eq!(call.method_and_path.trim_end(), "POST /graphql HTTP/1.1");
        let body = call.body.unwrap();
        assert_eq!(
            body["variables"],
            json!({"owner":"example","repo":"fixture","head":"ns-task-1"})
        );
        assert!(
            body["query"]
                .as_str()
                .unwrap()
                .contains("pullRequests(headRefName:$head,states:OPEN,first:1)")
        );
    }
}

#[tokio::test]
async fn published_branches_include_later_pages_and_their_advertised_heads() {
    let full_page: Vec<_> = (0..100)
        .map(|i| json!({"name": format!("work/{i}"), "commit":{"sha":sha('a')}}))
        .collect();
    let (forge, calls) = server(vec![
        Some(json!(full_page)),
        Some(json!([{"name":"main","commit":{"sha":sha('b')}}])),
    ]);
    let published = forge.published_branches(&branches()).await.unwrap();
    let mut expected: Vec<_> = (0..100).map(|i| (format!("work/{i}"), sha('a'))).collect();
    expected.push(("main".into(), sha('b')));
    assert_eq!(published, expected);
    let calls = calls.join().unwrap();
    for (index, call) in calls.iter().enumerate() {
        assert_eq!(
            call.method_and_path.trim_end(),
            format!(
                "GET /repos/example/fixture/branches?per_page=100&page={} HTTP/1.1",
                index + 1
            )
        );
    }
}

#[tokio::test]
async fn review_entry_reads_the_base_and_binds_the_author_to_an_open_head() {
    let open = pull('a', false);
    let mut fork = open.clone();
    fork["head"]["repo"]["full_name"] = json!("contributor/fixture");
    let (forge, calls) = server(vec![
        Some(open.clone()),
        Some(open.clone()),
        Some(open),
        Some(fork),
        Some(pull('a', true)),
    ]);
    let target = Branches::for_review_entry("example/fixture", "main")
        .unwrap()
        .target(PR_URL)
        .unwrap();

    assert_eq!(
        forge
            .review_entry_base("example/fixture", PR_URL)
            .await
            .unwrap(),
        "main"
    );
    assert_eq!(
        forge
            .review_entry_author(&target, &sha('a'))
            .await
            .unwrap()
            .as_deref(),
        Some("fixture-author")
    );
    for head in ['c', 'a', 'a'] {
        assert_eq!(
            forge
                .review_entry_author(&target, &sha(head))
                .await
                .unwrap(),
            None
        );
    }
    for call in calls.join().unwrap() {
        assert_eq!(
            call.method_and_path.trim_end(),
            format!("GET {PR_PATH} HTTP/1.1")
        );
    }
}

#[tokio::test]
async fn review_entry_commit_messages_stop_at_the_recorded_head() {
    let full_page = vec![json!({"sha":sha('a'),"commit":{"message":"Earlier change"}}); 100];
    let last_page = json!([
        {"sha":sha('d'),"commit":{"message":"Recorded head\n\nCommit details"}},
        {"sha":sha('e'),"commit":{"message":"Later change"}}
    ]);
    let (forge, calls) = server(vec![
        Some(json!(full_page)),
        Some(last_page.clone()),
        Some(last_page),
    ]);
    let target = branches().target(PR_URL).unwrap();
    let mut expected = vec!["Earlier change".to_owned(); 100];
    expected.push("Recorded head\n\nCommit details".into());
    assert_eq!(
        forge
            .review_entry_messages(&target, &sha('d'))
            .await
            .unwrap(),
        Some(expected)
    );
    assert_eq!(
        forge
            .review_entry_messages(&target, &sha('f'))
            .await
            .unwrap(),
        None
    );
    let calls = calls.join().unwrap();
    for (call, page) in calls.iter().zip([1, 2, 1]) {
        assert_eq!(
            call.method_and_path.trim_end(),
            format!("GET {PR_PATH}/commits?per_page=100&page={page} HTTP/1.1")
        );
    }
}

#[tokio::test]
async fn only_an_open_non_draft_pull_at_the_expected_head_is_reviewable() {
    let mut open = pull('a', false);
    open["draft"] = json!(false);
    let mut draft = open.clone();
    draft["draft"] = json!(true);
    let mut closed = open.clone();
    closed["state"] = json!("closed");
    let (forge, calls) = server(vec![
        Some(open.clone()),
        Some(open),
        Some(draft),
        Some(pull('a', false)),
        Some(closed),
    ]);
    let target = branches().target(PR_URL).unwrap();
    assert!(forge.open_reviewable(&target, &sha('a')).await.unwrap());
    for head in ['c', 'a', 'a', 'a'] {
        assert!(!forge.open_reviewable(&target, &sha(head)).await.unwrap());
    }
    assert_eq!(calls.join().unwrap().len(), 5);
}

#[tokio::test]
async fn merge_observation_returns_the_verified_base_tip_with_checks() {
    let (forge, calls) = server(vec![Some(pull('a', false)), Some(checks('a', "SUCCESS"))]);
    let target = branches().target(PR_URL).unwrap();
    let (observed, base) = forge.observe_merge_with_base(&target).await.unwrap();
    assert_eq!(base, sha('b'));
    assert!(matches!(
        observed,
        Forge::Open { pr, checks: CheckState::Ready } if pr.head == sha('a')
    ));
    assert_eq!(calls.join().unwrap().len(), 2);
}

#[tokio::test]
async fn review_description_is_bound_to_the_verified_open_head() {
    let mut open = pull('a', false);
    open["body"] = json!("Current review evidence");
    let mut closed = open.clone();
    closed["state"] = json!("closed");
    let (forge, calls) = server(vec![Some(open.clone()), Some(open), Some(closed)]);
    let target = branches().target(PR_URL).expect("target");
    assert_eq!(
        forge
            .open_description(&target, &sha('a'))
            .await
            .unwrap()
            .as_deref(),
        Some("Current review evidence")
    );
    assert_eq!(
        forge.open_description(&target, &sha('b')).await.unwrap(),
        None
    );
    assert_eq!(
        forge.open_description(&target, &sha('a')).await.unwrap(),
        None
    );
    assert_eq!(calls.join().expect("fixture calls").len(), 3);
}

fn checks(head: char, state: &str) -> Value {
    json!({"data": {"repository": {"pullRequest": {
        "headRefOid": sha(head), "baseRefName": "main", "baseRefOid": sha('b'), "isDraft": false,
        "state": "OPEN", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
        "reviewDecision": null, "statusCheckRollup": {"state": state, "contexts": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []}},
        "reviewThreads": {"nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}}
    }}}})
}

fn merged_without_commit() -> Value {
    let mut merged = pull('a', true);
    merged.as_object_mut().unwrap().remove("merge_commit_sha");
    merged
}

fn merged_graph(head: char, base: &str, state: &str, commit: Option<Head>) -> Value {
    json!({"data": {"repository": {"pullRequest": {
        "headRefOid": sha(head), "baseRefName": base, "state": state,
        "mergeCommit": commit.map(|oid| json!({"oid": oid}))
    }}}})
}

struct Request {
    at: std::time::Instant,
    validator: Option<String>,
    method_and_path: String,
    authorization: String,
    body: Option<Value>,
}

#[derive(Clone)]
struct FixtureReply {
    status: u16,
    headers: &'static str,
    body: Value,
}

impl FixtureReply {
    fn ok(body: Value) -> Self {
        Self {
            status: 200,
            headers: "",
            body,
        }
    }
}

fn server(responses: Vec<Option<Value>>) -> (GitHub, JoinHandle<Vec<Request>>) {
    scripted(
        responses
            .into_iter()
            .map(|value| value.map(FixtureReply::ok))
            .collect(),
    )
}

fn scripted(responses: Vec<Option<FixtureReply>>) -> (GitHub, JoinHandle<Vec<Request>>) {
    scripted_with(responses, |_| {})
}

fn scripted_with(
    responses: Vec<Option<FixtureReply>>,
    mut before_reply: impl FnMut(&str) + Send + 'static,
) -> (GitHub, JoinHandle<Vec<Request>>) {
    let socket = TcpListener::bind("127.0.0.1:0").expect("bind HTTP fixture");
    let addr = socket.local_addr().expect("fixture address");
    let thread = thread::spawn(move || {
        responses.into_iter().map(|response| {
            let (mut stream, _) = socket.accept().expect("accept fixture request");
            stream.set_read_timeout(Some(Duration::from_secs(3))).expect("read timeout");
            let mut reader = BufReader::new(&stream);
            let mut method_and_path = String::new();
            reader.read_line(&mut method_and_path).expect("read request line");
            let at = std::time::Instant::now();
            let mut validator = None;
            let mut length = 0;
            let mut authorization = String::new();
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).expect("read request header"), 0);
                if header == "\r\n" { break; }
                if let Some((name, value)) = header.split_once(':')
 {
                    if name.eq_ignore_ascii_case("Content-Length") {
                        length = value.trim().parse().expect("valid fixture content length");
                    }
                    if name.eq_ignore_ascii_case("If-None-Match") { validator = Some(value.trim().into()); }
                    if name.eq_ignore_ascii_case("Authorization") {
                        authorization = value.trim().into();
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("read body");
            before_reply(&method_and_path);
            if let Some(response) = response {
                let json = response.body.to_string();
                write!(stream, "HTTP/1.1 {} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{json}", response.status, json.len(), response.headers).expect("write fixture response");
            }
            Request { at, validator, method_and_path, authorization, body: (!body.is_empty()).then(|| serde_json::from_slice(&body).expect("fixture JSON")) }
        }).collect()
    });
    let github = GitHub::with_origin("synthetic-token", format!("http://{addr}"))
        .expect("HTTP fixture client");
    (github, thread)
}

#[tokio::test]
async fn a_lost_merge_reply_reconciles_the_same_pr_without_resubmission() {
    let (forge, calls) = server(vec![
        Some(pull('a', false)),
        Some(checks('a', "SUCCESS")),
        Some(pull('a', false)),
        Some(checks('a', "SUCCESS")),
        None,
        Some(pull('a', true)),
        Some(pull('a', true)),
    ]);
    let target = branches().target(PR_URL).expect("target");
    let task = task_with_approval();
    for write in [MergeWrite::Unknown, MergeWrite::Skipped] {
        let attempt = forge
            .merge_and_readback(&task, &target, false, admit_merge)
            .await
            .expect("read back merge");
        assert_eq!(attempt.write, write);
        assert!(
            matches!(attempt.observed, Ok(Forge::Merged { pr, commit }) if pr.head == sha('a') && commit == sha('f'))
        );
    }
    let requests = calls.join().expect("HTTP requests");
    assert!(
        requests.len() <= 8,
        "unexpected merge traffic: {}",
        requests.len()
    );
    let writes: Vec<_> = requests
        .iter()
        .enumerate()
        .filter(|(_, request)| {
            request
                .method_and_path
                .starts_with(&format!("PUT {PR_PATH}/merge "))
        })
        .collect();
    assert_eq!(writes.len(), 1, "the unknown write must not be repeated");
    let (write_index, merge) = writes[0];
    assert_eq!(
        merge.body,
        Some(json!({"sha": sha('a'), "merge_method": "merge"}))
    );
    let before = &requests[..write_index];
    let pr_reads = before
        .iter()
        .filter(|request| {
            request
                .method_and_path
                .starts_with(&format!("GET {PR_PATH} "))
        })
        .count();
    assert!(
        pr_reads >= 2,
        "initial and preflight PR evidence must precede the write"
    );
    let graph = before
        .iter()
        .find(|request| request.method_and_path.starts_with("POST /graphql "))
        .expect("checks must precede the merge write");
    let graph_index = before
        .iter()
        .position(|request| std::ptr::eq(request, graph))
        .unwrap();
    assert!(
        before[..graph_index].iter().any(|request| request
            .method_and_path
            .starts_with(&format!("GET {PR_PATH} "))),
        "PR observation must precede checks"
    );
    assert!(
        before[graph_index + 1..].iter().any(|request| request
            .method_and_path
            .starts_with(&format!("GET {PR_PATH} "))),
        "fresh PR preflight must follow checks"
    );
    let query = graph.body.as_ref().expect("GraphQL body")["query"]
        .as_str()
        .expect("GraphQL query");
    let tokens =
        query.split(|character: char| !character.is_ascii_alphanumeric() && character != '_');
    for field in ["reviewDecision", "statusCheckRollup"] {
        assert!(
            tokens.clone().any(|token| token == field),
            "missing GraphQL field {field}"
        );
    }
    assert!(
        requests[write_index + 1..].iter().any(|request| request
            .method_and_path
            .starts_with(&format!("GET {PR_PATH} "))),
        "unknown merge must be read back"
    );
}

#[tokio::test]
async fn open_pull_without_a_rest_merge_commit_observes_only_the_selected_checks() {
    let target = branches().target(PR_URL).unwrap();
    let mut open = pull('a', false);
    open.as_object_mut().unwrap().remove("merge_commit_sha");
    for (state, review, expected) in [
        ("SUCCESS", Some("CHANGES_REQUESTED"), CheckState::Blocked),
        ("SUCCESS", None, CheckState::Ready),
        ("PENDING", None, CheckState::Pending),
    ] {
        let mut response = checks('a', state);
        let pr = &mut response["data"]["repository"]["pullRequest"];
        pr["statusCheckRollup"] = json!({"state": state});
        pr["reviewDecision"] = json!(review);
        let (forge, calls) = server(vec![Some(open.clone()), Some(response)]);
        assert!(matches!(
            forge.observe(&target).await,
            Ok(Forge::Open { checks, .. }) if checks == expected
        ));
        assert_eq!(
            calls.join().unwrap()[1].body.as_ref().unwrap()["variables"]["namedChecks"],
            false
        );
    }

    let mut response = checks('a', "SUCCESS");
    response["data"]["repository"]["pullRequest"]["statusCheckRollup"] = json!({"state":"SUCCESS"});
    let (forge, calls) = server(vec![Some(open), Some(response)]);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("missing contexts preserves open PR with unknown checks");
    assert_eq!(attempt.write, MergeWrite::Skipped);
    assert!(matches!(
        attempt.observed,
        Ok(Forge::Open {
            checks: CheckState::Unknown,
            ..
        })
    ));
    assert!(
        calls
            .join()
            .unwrap()
            .iter()
            .all(|r| !r.method_and_path.starts_with("PUT "))
    );
}

#[tokio::test]
async fn a_missing_rest_merge_commit_uses_the_exact_graphql_merge() {
    let graph = merged_graph('a', "main", "MERGED", Some(sha('f')));
    let mut explicit_null = merged_without_commit();
    explicit_null["merge_commit_sha"] = Value::Null;
    let (forge, calls) = server(vec![
        Some(pull('a', false)),
        Some(checks('a', "SUCCESS")),
        Some(pull('a', false)),
        Some(checks('a', "SUCCESS")),
        None,
        Some(merged_without_commit()),
        Some(graph.clone()),
        Some(explicit_null),
        Some(graph),
    ]);
    let target = branches().target(PR_URL).expect("target");
    let task = task_with_approval();
    for write in [MergeWrite::Unknown, MergeWrite::Skipped] {
        let attempt = forge
            .merge_and_readback(&task, &target, false, admit_merge)
            .await
            .expect("confirm merge");
        assert_eq!(attempt.write, write);
        assert!(matches!(
            attempt.observed, Ok(Forge::Merged { pr, commit }) if pr.head == sha('a') && commit == sha('f')
        ));
    }
    let requests = calls.join().expect("HTTP trace");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method_and_path.starts_with("PUT "))
            .count(),
        1
    );
    for index in [6, 8] {
        let request = &requests[index];
        assert!(request.method_and_path.starts_with("POST /graphql "));
        let body = request.body.as_ref().expect("GraphQL body");
        assert_eq!(
            body["variables"],
            json!({"owner":"example","repo":"fixture","number":7})
        );
        assert!(
            body["query"]
                .as_str()
                .expect("query")
                .contains("mergeCommit{oid}")
        );
    }
}

#[tokio::test]
async fn graphql_must_confirm_the_merged_head_base_and_commit() {
    let target = branches().target(PR_URL).expect("target");
    for (head, base, state, commit) in [
        ('b', "main", "MERGED", Some(sha('f'))),
        ('a', "other", "MERGED", Some(sha('f'))),
        ('a', "main", "OPEN", Some(sha('f'))),
        ('a', "main", "MERGED", None),
    ] {
        let (forge, calls) = server(vec![
            Some(merged_without_commit()),
            Some(merged_graph(head, base, state, commit)),
        ]);
        let error = forge
            .observe(&target)
            .await
            .expect_err("merge proof is incomplete");
        assert!(matches!(
            error,
            ForgeError::Incomplete | ForgeError::BaseChanged
        ));
        assert_eq!(calls.join().expect("proof reads").len(), 2);
    }
}

#[tokio::test]
async fn a_new_head_or_unfinished_checks_do_not_send_a_merge() {
    for (digit, rollup, expected) in [
        ('b', "SUCCESS", CheckState::Ready),
        ('a', "PENDING", CheckState::Pending),
    ] {
        let (forge, calls) = server(vec![Some(pull(digit, false)), Some(checks(digit, rollup))]);
        let attempt = forge
            .merge_and_readback(
                &task_with_approval(),
                &branches().target(PR_URL).expect("target"),
                false,
                admit_merge,
            )
            .await
            .expect("observe without merging");
        assert_eq!(attempt.write, MergeWrite::Skipped);
        assert!(
            matches!(attempt.observed, Ok(Forge::Open { pr, checks }) if pr.head == sha(digit) && checks == expected)
        );
        assert_eq!(calls.join().expect("HTTP requests").len(), 2);
    }
}

fn ready_preflight() -> Vec<Option<FixtureReply>> {
    [
        pull('a', false),
        checks('a', "SUCCESS"),
        pull('a', false),
        checks('a', "SUCCESS"),
    ]
    .into_iter()
    .map(|value| Some(FixtureReply::ok(value)))
    .collect()
}

#[tokio::test]
async fn write_outcomes_survive_stale_or_unreadable_readback() {
    let target = branches().target(PR_URL).expect("target");
    for (status, expected) in [
        (409, MergeWrite::HeadMismatch),
        (
            405,
            MergeWrite::Refused {
                status: StatusCode::METHOD_NOT_ALLOWED,
            },
        ),
        (502, MergeWrite::Unknown),
    ] {
        let mut responses = ready_preflight();
        responses.push(Some(FixtureReply {
            status,
            headers: "",
            body: json!({}),
        }));
        if status == 405 {
            responses.push(None);
        } else {
            responses.extend([
                Some(FixtureReply::ok(pull('a', false))),
                Some(FixtureReply::ok(checks('a', "SUCCESS"))),
            ]);
        }
        let (forge, calls) = scripted(responses);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("keep write outcome");
        assert_eq!(attempt.write, expected);
        match status {
            409 => assert!(matches!(
                attempt.observed,
                Err(ForgeError::HeadNotRefreshed)
            )),
            405 => assert!(attempt.observed.is_err()),
            _ => assert!(matches!(
                attempt.observed,
                Ok(Forge::Open {
                    checks: CheckState::Ready,
                    ..
                })
            )),
        }
        calls.join().expect("HTTP requests");
    }
}

#[tokio::test]
async fn an_unresolved_optional_conversation_does_not_override_github_merge_state() {
    let target = branches().target(PR_URL).expect("target");
    let mut graphql = checks('a', "SUCCESS");
    graphql["data"]["repository"]["pullRequest"]["reviewThreads"] = json!({
        "nodes": [{"isResolved": false}], "pageInfo": {"hasNextPage": true},
    });
    let (forge, calls) = server(vec![Some(pull('a', false)), Some(graphql)]);
    assert!(matches!(
        forge.observe(&target).await,
        Ok(Forge::Open {
            checks: CheckState::Ready,
            ..
        })
    ));
    let calls = calls.join().expect("HTTP requests");
    let query = calls[1].body.as_ref().expect("GraphQL body")["query"]
        .as_str()
        .expect("GraphQL query");
    assert!(!query.contains("reviewThreads"));
}

#[tokio::test]
async fn a_rate_limited_put_returns_the_deadline_without_readback() {
    let target = branches().target(PR_URL).expect("target");
    let reset = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    for (status, headers) in [
        (429, "Retry-After: 75\r\n"),
        (
            403,
            "X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 2000000000\r\n",
        ),
    ] {
        let before = SystemTime::now();
        let mut responses = ready_preflight();
        responses.push(Some(FixtureReply {
            status,
            headers,
            body: json!({}),
        }));
        let (forge, calls) = scripted(responses);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("deferral");
        let MergeWrite::Deferred { until } = attempt.write else {
            panic!("expected retry deadline")
        };
        if status == 429 {
            assert!(until >= before + Duration::from_secs(75));
        } else {
            assert_eq!(until, reset);
        }
        assert!(
            matches!(attempt.observed, Err(ForgeError::Deferred { until: read_until }) if read_until == until)
        );
        assert_eq!(calls.join().expect("HTTP requests").len(), 5);
    }
}

#[tokio::test]
async fn a_secondary_limit_body_defers_even_when_primary_requests_remain() {
    let target = branches().target(PR_URL).expect("target");
    for (headers, seconds) in [
        ("X-RateLimit-Remaining: 100\r\n", 60),
        (
            "X-RateLimit-Remaining: 100\r\nX-RateLimit-Reset: 2000000000\r\n",
            60,
        ),
        (
            "X-RateLimit-Remaining: 100\r\nX-RateLimit-Reset: 2000000000\r\nRetry-After: 15\r\n",
            15,
        ),
    ] {
        let before = SystemTime::now();
        let mut responses = ready_preflight();
        responses.push(Some(FixtureReply {
            status: 403,
            headers,
            body: json!({"message": "You have exceeded a secondary rate limit."}),
        }));
        let (forge, calls) = scripted(responses);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("secondary deferral");
        let MergeWrite::Deferred { until } = attempt.write else {
            panic!("expected retry deadline")
        };
        let delay = Duration::from_secs(seconds);
        assert!((before + delay..=SystemTime::now() + delay).contains(&until));
        assert!(matches!(forge.branch_head(&branches(), "main").await,
                Err(ForgeError::Deferred { until: read_until }) if read_until == until));
        assert_eq!(calls.join().expect("no readback").len(), 5);
    }
}

#[tokio::test]
async fn a_graphql_rate_error_uses_the_reset_before_interpreting_partial_data() {
    let target = branches().target(PR_URL).expect("target");
    for (headers, delay) in [
        (
            "X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 2000000000\r\n",
            None,
        ),
        ("X-RateLimit-Reset: 2000000000\r\n", Some(60)),
        (
            "X-RateLimit-Reset: 2000000000\r\nRetry-After: 20\r\n",
            Some(20),
        ),
    ] {
        let before = SystemTime::now();
        let (forge, calls) = scripted(vec![
            Some(FixtureReply::ok(pull('a', false))),
            Some(FixtureReply {
                status: 200,
                headers,
                body: json!({
                    "data": {"repository": false},
                    "errors": [null, {"type": "RATE_LIMITED"}]
                }),
            }),
        ]);
        let Err(ForgeError::Deferred { until }) = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
        else {
            panic!("expected retry deadline");
        };
        if let Some(delay) = delay.map(Duration::from_secs) {
            assert!((before + delay..=SystemTime::now() + delay).contains(&until));
        } else {
            assert_eq!(until, UNIX_EPOCH + Duration::from_secs(2_000_000_000));
        }
        assert_eq!(calls.join().expect("no further calls").len(), 2);
    }
}

#[tokio::test]
async fn a_graphql_secondary_limit_defers_even_with_a_malformed_errors_field() {
    let target = branches().target(PR_URL).expect("target");
    let before = SystemTime::now();
    let (forge, calls) = server(vec![
        Some(pull('a', false)),
        Some(json!({"message": "You have exceeded a secondary rate limit.", "errors": null})),
    ]);
    assert!(matches!(
        forge.observe_for_merge(&target).await,
        Err(ForgeError::Deferred { until }) if until >= before + Duration::from_mins(1)
    ));
    assert_eq!(calls.join().unwrap().len(), 2);
}

#[tokio::test]
async fn a_graphql_problem_names_the_failed_read_without_copying_the_body() {
    let target = branches().target(PR_URL).expect("target");
    let mut merged = pull('a', true);
    merged["merge_commit_sha"] = Value::Null;
    let (forge, calls) = server(vec![
        Some(merged),
        Some(json!({"errors":[{"message":"synthetic-value", "type":"INVALID_QUERY"}]})),
    ]);
    let error = forge.observe(&target).await.expect_err("query rejected");
    assert!(matches!(error, ForgeError::GraphQlRejected));
    assert!(!format!("{error:?} {error}").contains("synthetic-value"));
    assert_eq!(calls.join().expect("exact requests").len(), 2);
}

#[tokio::test]
async fn decoder_errors_do_not_reveal_diagnostic_values() {
    const TOKEN: &str = "synthetic-token-in-response";
    let target = branches().target(PR_URL).expect("target");
    let mut body = pull('a', false);
    body["state"] = json!(TOKEN);
    let (forge, calls) = server(vec![Some(body)]);
    let error = forge.observe(&target).await.expect_err("invalid state");
    assert!(matches!(error, ForgeError::Incomplete));
    assert!(!format!("{error:?}").contains(TOKEN));
    assert!(!error.to_string().contains(TOKEN));
    calls.join().expect("HTTP requests");
}

#[tokio::test]
async fn a_retargeted_base_is_checked_before_and_after_the_put() {
    let target = branches().target(PR_URL).expect("target");
    let mut retargeted = pull('a', false);
    retargeted["base"]["ref"] = json!("another-base");
    let (forge, calls) = server(vec![
        Some(pull('a', false)),
        Some(checks('a', "SUCCESS")),
        Some(retargeted),
    ]);
    assert!(matches!(
        forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await,
        Err(ForgeError::BaseChanged)
    ));
    assert_eq!(calls.join().expect("HTTP requests").len(), 3);

    let mut after = pull('a', true);
    after["base"]["ref"] = json!("another-base");
    let mut responses = ready_preflight();
    responses.extend([
        Some(FixtureReply::ok(json!({"merged": true, "sha": sha('f')}))),
        Some(FixtureReply::ok(after)),
    ]);
    let (forge, calls) = scripted(responses);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("write and readback");
    assert_eq!(attempt.write, MergeWrite::Merged { commit: sha('f') });
    assert!(matches!(attempt.observed, Err(ForgeError::BaseChanged)));
    assert_eq!(calls.join().expect("HTTP requests").len(), 6);
}

#[tokio::test]
async fn a_foreign_head_repository_or_disagreeing_check_head_is_unknown() {
    let mut fork = pull('a', false);
    fork["head"]["repo"]["full_name"] = json!("foreign/fixture");
    let target = branches().target(PR_URL).expect("target");
    let (forge, calls) = server(vec![Some(fork)]);
    assert!(matches!(
        forge.observe(&target).await,
        Err(ForgeError::Identity)
    ));
    calls.join().expect("HTTP requests");

    let (forge, calls) = server(vec![Some(pull('a', false)), Some(checks('b', "SUCCESS"))]);
    assert!(matches!(
        forge.observe(&target).await,
        Err(ForgeError::Incomplete)
    ));
    calls.join().expect("HTTP requests");
}

#[test]
fn a_pull_target_stays_inside_the_configured_repository() {
    for url in [
        "https://github.com/example/other/pull/7",
        "https://elsewhere.example/example/fixture/pull/7",
        "https://github.com/example/fixture/pull/7/files",
        "https://github.com/example/fixture/pull/0",
        "https://user@github.com/example/fixture/pull/7",
    ] {
        assert!(
            matches!(branches().target(url), Err(ForgeError::Identity)),
            "{url}"
        );
    }
}

#[tokio::test]
async fn a_selected_check_rollup_must_be_present_even_when_null() {
    let target = branches().target(PR_URL).unwrap();
    for present in [false, true] {
        let mut response = checks('a', "SUCCESS");
        let pr = response["data"]["repository"]["pullRequest"]
            .as_object_mut()
            .unwrap();
        if present {
            pr.insert("statusCheckRollup".into(), Value::Null);
        } else {
            pr.remove("statusCheckRollup");
        }
        let (forge, server) = server(vec![Some(pull('a', false)), Some(response)]);
        let result = forge.observe(&target).await;
        if present {
            assert!(matches!(
                result,
                Ok(Forge::Open {
                    checks: CheckState::Ready,
                    ..
                })
            ));
        } else {
            assert!(matches!(
                result,
                Ok(Forge::Open {
                    checks: CheckState::Unknown,
                    ..
                })
            ));
        }
        assert_eq!(server.join().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn merge_gate_blocks_github_required_failure_and_allows_non_required_failure() {
    let target = branches().target(PR_URL).expect("target");

    // Required check failing on GitHub blocks merge without sending PUT /merge.
    let mut required_failed = checks('a', "FAILURE");
    let wire = &mut required_failed["data"]["repository"]["pullRequest"];
    wire["mergeStateStatus"] = json!("BLOCKED");
    wire["statusCheckRollup"]["contexts"] = json!({
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": [
            {"__typename": "CheckRun", "name": "CI", "conclusion": "FAILURE", "isRequired": true},
            {"__typename": "StatusContext", "context": "advisory", "state": "SUCCESS", "isRequired": false}
        ],
    });
    let (forge, calls) = server(vec![Some(pull('a', false)), Some(required_failed)]);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("observe blocked merge");
    assert_eq!(attempt.write, MergeWrite::Skipped);
    assert!(matches!(
        attempt.observed,
        Ok(Forge::Open {
            checks: CheckState::FailedRequired(ref names),
            ..
        }) if names == &vec!["CI".to_owned()]
    ));
    let requests = calls.join().expect("HTTP requests");
    assert_eq!(
        requests[1].body.as_ref().expect("GraphQL request")["variables"]["namedChecks"],
        true
    );
    assert!(
        requests
            .iter()
            .all(|r| !r.method_and_path.starts_with("PUT "))
    );

    // Non-required check failing on GitHub (UNSTABLE rollup) still merges when required checks pass.
    let mut optional_failed = checks('a', "FAILURE");
    let wire = &mut optional_failed["data"]["repository"]["pullRequest"];
    wire["mergeStateStatus"] = json!("UNSTABLE");
    wire["statusCheckRollup"]["contexts"] = json!({
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": [
            {"__typename": "CheckRun", "name": "CI", "conclusion": "SUCCESS", "isRequired": true},
            {"__typename": "CheckRun", "name": "optional-lint", "conclusion": "FAILURE", "isRequired": false}
        ],
    });
    let (forge, calls) = server(vec![
        Some(pull('a', false)),
        Some(optional_failed.clone()),
        Some(pull('a', false)),
        Some(optional_failed),
        Some(json!({"merged": true, "sha": sha('f')})),
        Some(pull('a', true)),
    ]);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("merge with non-required failure");
    assert_eq!(attempt.write, MergeWrite::Merged { commit: sha('f') });
    assert!(matches!(attempt.observed, Ok(Forge::Merged { .. })));
    let requests = calls.join().expect("HTTP requests");
    assert_eq!(
        requests[1].body.as_ref().expect("GraphQL request")["variables"]["namedChecks"],
        true
    );
    assert!(requests[4].method_and_path.starts_with("PUT "));
    assert_eq!(requests[4].body.as_ref().unwrap()["sha"], json!(sha('a')));
}

#[tokio::test]
async fn merge_gate_allows_optional_pending_when_required_checks_pass() {
    let target = branches().target(PR_URL).expect("target");
    for (rollup, merge_state, optional) in [
        (
            "PENDING",
            "UNSTABLE",
            json!({"__typename": "CheckRun", "name": "preview", "conclusion": null, "isRequired": false}),
        ),
        (
            "EXPECTED",
            "CLEAN",
            json!({"__typename": "StatusContext", "context": "preview", "state": "EXPECTED", "isRequired": false}),
        ),
    ] {
        let mut response = checks('a', rollup);
        let wire = &mut response["data"]["repository"]["pullRequest"];
        wire["mergeStateStatus"] = json!(merge_state);
        wire["reviewDecision"] = json!("APPROVED");
        wire["statusCheckRollup"]["contexts"]["nodes"] = json!([
            {"__typename": "CheckRun", "name": "CI", "conclusion": "SUCCESS", "isRequired": true},
            optional,
        ]);
        let (forge, calls) = server(vec![
            Some(pull('a', false)),
            Some(response.clone()),
            Some(pull('a', false)),
            Some(response),
            Some(json!({"merged": true, "sha": sha('f')})),
            Some(pull('a', true)),
        ]);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("merge with non-required pending check");
        assert_eq!(
            attempt.write,
            MergeWrite::Merged { commit: sha('f') },
            "{rollup}"
        );
        assert!(matches!(attempt.observed, Ok(Forge::Merged { .. })));
        let requests = calls.join().expect("HTTP requests");
        assert!(requests[4].method_and_path.starts_with("PUT "));
        assert_eq!(requests[4].body.as_ref().unwrap()["sha"], json!(sha('a')));
    }
}

#[tokio::test]
async fn fallback_merge_gate_blocks_failing_and_waits_on_pending_checks() {
    let target = branches().target(PR_URL).expect("target");

    // No required checks and one failing (FAILURE, CANCELLED, TIMED_OUT or failing StatusContext):
    // blocks merge without sending PUT /merge and returns the failing check names.
    for (merge_state, nodes, expected_names) in [
        (
            "UNSTABLE",
            json!([
                {"__typename": "CheckRun", "name": "web", "conclusion": "FAILURE", "isRequired": false},
                {"__typename": "CheckRun", "name": "lint", "conclusion": "SUCCESS", "isRequired": false}
            ]),
            vec!["web".to_owned()],
        ),
        (
            "UNSTABLE",
            json!([
                {"__typename": "CheckRun", "name": "build", "conclusion": "CANCELLED", "isRequired": false},
                {"__typename": "CheckRun", "name": "e2e", "conclusion": "TIMED_OUT", "isRequired": false},
                {"__typename": "StatusContext", "context": "deploy-preview", "state": "FAILURE", "isRequired": false}
            ]),
            vec![
                "build".to_owned(),
                "deploy-preview".to_owned(),
                "e2e".to_owned(),
            ],
        ),
    ] {
        let mut response = checks('a', "FAILURE");
        let wire = &mut response["data"]["repository"]["pullRequest"];
        wire["mergeStateStatus"] = json!(merge_state);
        wire["statusCheckRollup"]["contexts"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": nodes,
        });
        let (forge, calls) = server(vec![Some(pull('a', false)), Some(response)]);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("observe blocked fallback merge");
        assert_eq!(attempt.write, MergeWrite::Skipped);
        assert!(matches!(
            attempt.observed,
            Ok(Forge::Open {
                checks: CheckState::FailedRequired(ref names),
                ..
            }) if names == &expected_names
        ));
        assert!(
            calls
                .join()
                .expect("HTTP requests")
                .iter()
                .all(|r| !r.method_and_path.starts_with("PUT "))
        );
    }

    // No required checks and one pending/queued: waits without sending PUT /merge.
    for (rollup_state, node) in [
        (
            "PENDING",
            json!({"__typename": "CheckRun", "name": "web", "conclusion": null, "isRequired": false}),
        ),
        (
            "EXPECTED",
            json!({"__typename": "StatusContext", "context": "ci", "state": "PENDING", "isRequired": false}),
        ),
    ] {
        let mut response = checks('a', rollup_state);
        let wire = &mut response["data"]["repository"]["pullRequest"];
        wire["mergeStateStatus"] = json!("CLEAN");
        wire["statusCheckRollup"]["contexts"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [
                {"__typename": "CheckRun", "name": "lint", "conclusion": "SUCCESS", "isRequired": false},
                node
            ],
        });
        let (forge, calls) = server(vec![Some(pull('a', false)), Some(response)]);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("observe pending fallback merge");
        assert_eq!(attempt.write, MergeWrite::Skipped);
        assert!(matches!(
            attempt.observed,
            Ok(Forge::Open {
                checks: CheckState::Pending,
                ..
            })
        ));
        assert!(
            calls
                .join()
                .expect("HTTP requests")
                .iter()
                .all(|r| !r.method_and_path.starts_with("PUT "))
        );
    }
}

#[tokio::test]
async fn fallback_merge_gate_merges_passing_skipped_or_absent_checks_and_holds_incomplete() {
    let target = branches().target(PR_URL).expect("target");

    // No required checks and all passing, skipped or neutral: merges.
    // No checks at all (null rollup or empty nodes): merges.
    for rollup in [
        json!({
            "state": "SUCCESS",
            "contexts": {
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": [
                    {"__typename": "CheckRun", "name": "test", "conclusion": "SUCCESS", "isRequired": false},
                    {"__typename": "CheckRun", "name": "docs", "conclusion": "SKIPPED", "isRequired": false},
                    {"__typename": "CheckRun", "name": "info", "conclusion": "NEUTRAL", "isRequired": false},
                    {"__typename": "StatusContext", "context": "deploy", "state": "SUCCESS", "isRequired": false}
                ],
            }
        }),
        json!({
            "state": "SUCCESS",
            "contexts": {
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": [],
            }
        }),
        Value::Null,
    ] {
        let mut response = checks('a', "SUCCESS");
        response["data"]["repository"]["pullRequest"]["statusCheckRollup"] = rollup;
        let (forge, calls) = server(vec![
            Some(pull('a', false)),
            Some(response.clone()),
            Some(pull('a', false)),
            Some(response),
            Some(json!({"merged": true, "sha": sha('f')})),
            Some(pull('a', true)),
        ]);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("merge with passing/skipped or absent checks");
        assert_eq!(attempt.write, MergeWrite::Merged { commit: sha('f') });
        assert!(matches!(attempt.observed, Ok(Forge::Merged { .. })));
        let requests = calls.join().expect("HTTP requests");
        assert!(requests[4].method_and_path.starts_with("PUT "));
        assert_eq!(requests[4].body.as_ref().unwrap()["sha"], json!(sha('a')));
    }

    // Incomplete inventory with no required check seen yet stays Unknown instead of assuming fallback.
    let mut incomplete = checks('a', "FAILURE");
    let wire = &mut incomplete["data"]["repository"]["pullRequest"];
    wire["mergeStateStatus"] = json!("UNSTABLE");
    wire["statusCheckRollup"]["contexts"] = json!({
        "pageInfo": {"hasNextPage": true, "endCursor": null},
        "nodes": [
            {"__typename": "CheckRun", "name": "optional", "conclusion": "FAILURE", "isRequired": false}
        ],
    });
    let (forge, calls) = server(vec![Some(pull('a', false)), Some(incomplete)]);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("incomplete fallback stays unknown");
    assert_eq!(attempt.write, MergeWrite::Skipped);
    assert!(matches!(
        attempt.observed,
        Ok(Forge::Open {
            checks: CheckState::Unknown,
            ..
        })
    ));
    assert!(
        calls
            .join()
            .expect("HTTP requests")
            .iter()
            .all(|r| !r.method_and_path.starts_with("PUT "))
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "keep the check classification cases together"
)]
async fn classifies_only_positive_rebase_or_required_failure_evidence() {
    let ci = |conclusion: Option<&str>, required| json!({"__typename":"CheckRun","name":"Build / release","conclusion":conclusion,"isRequired":required});
    let lint =
        json!({"__typename":"StatusContext","context":"Lint","state":"FAILURE","isRequired":true});
    let failed = CheckState::FailedRequired(vec!["Build / release".into(), "Lint".into()]);
    for (mergeable, state, rollup, nodes, incomplete, expected) in [
        (
            "CONFLICTING",
            "DIRTY",
            "FAILURE",
            json!([]),
            false,
            CheckState::Conflict,
        ),
        (
            "MERGEABLE",
            "BEHIND",
            "PENDING",
            json!([]),
            false,
            CheckState::BaseMovedWithUnreadyChecks,
        ),
        (
            "MERGEABLE",
            "BEHIND",
            "SUCCESS",
            json!([]),
            false,
            CheckState::BaseMoved,
        ),
        (
            "MERGEABLE",
            "BLOCKED",
            "FAILURE",
            json!([ci(Some("FAILURE"), true), lint]),
            false,
            failed,
        ),
        (
            "MERGEABLE",
            "BLOCKED",
            "FAILURE",
            json!([ci(Some("FAILURE"), false)]),
            false,
            CheckState::FailedRequired(vec!["Build / release".into()]),
        ),
        (
            "MERGEABLE",
            "BLOCKED",
            "FAILURE",
            json!([
                ci(Some("SUCCESS"), true),
                {"__typename": "CheckRun", "name": "optional", "conclusion": "FAILURE", "isRequired": false}
            ]),
            false,
            CheckState::Blocked,
        ),
        (
            "MERGEABLE",
            "BLOCKED",
            "PENDING",
            json!([ci(None, true)]),
            false,
            CheckState::Pending,
        ),
        (
            "MERGEABLE",
            "CLEAN",
            "SUCCESS",
            json!([ci(Some("SUCCESS"), true)]),
            true,
            CheckState::Unknown,
        ),
        (
            "MERGEABLE",
            "CLEAN",
            "SUCCESS",
            Value::Null,
            false,
            CheckState::Unknown,
        ),
    ] {
        let mut response = checks('a', rollup);
        let wire = &mut response["data"]["repository"]["pullRequest"];
        wire["mergeable"] = json!(mergeable);
        wire["mergeStateStatus"] = json!(state);
        wire["statusCheckRollup"]["contexts"] = if nodes.is_null() {
            nodes
        } else {
            json!({"pageInfo":{"hasNextPage":incomplete,"endCursor":null},"nodes":nodes})
        };
        let (forge, server) = server(vec![Some(pull('a', false)), Some(response)]);
        assert!(
            matches!(
                forge.observe_for_merge(&branches().target(PR_URL).unwrap()).await,
                Ok(Forge::Open { checks, .. }) if checks == expected
            ),
            "{mergeable}, {state}, {rollup}: {expected:?}"
        );
        let requests = server.join().expect("forge reads");
        assert_eq!(
            requests[1].body.as_ref().unwrap()["variables"]["namedChecks"],
            true
        );
    }
}

#[tokio::test]
async fn a_pending_rollup_needs_complete_evidence_of_optional_pending() {
    let ci = |conclusion: Option<&str>| json!({"__typename":"CheckRun","name":"CI","conclusion":conclusion,"isRequired":true});
    let optional = json!({"__typename":"StatusContext","context":"Preview","state":"PENDING","isRequired":false});
    let ready_with_optional = json!([ci(Some("SUCCESS")), optional]);
    for (merge_state, nodes, incomplete, expected) in [
        (
            "UNSTABLE",
            json!([ci(None), optional]),
            false,
            CheckState::Pending,
        ),
        (
            "UNSTABLE",
            json!([ci(Some("FAILURE")), optional]),
            false,
            CheckState::FailedRequired(vec!["CI".into()]),
        ),
        (
            "BLOCKED",
            ready_with_optional.clone(),
            false,
            CheckState::Pending,
        ),
        (
            "UNSTABLE",
            json!([ci(Some("SUCCESS"))]),
            false,
            CheckState::Pending,
        ),
        (
            "UNSTABLE",
            json!([ci(Some("UNKNOWN")), optional]),
            false,
            CheckState::Unknown,
        ),
        (
            "UNSTABLE",
            json!([ci(Some("SUCCESS")), optional, {
                "__typename": "CheckRun", "name": "advisory", "conclusion": "UNKNOWN", "isRequired": false
            }]),
            false,
            CheckState::Pending,
        ),
        ("UNSTABLE", ready_with_optional, true, CheckState::Unknown),
        (
            "UNSTABLE",
            json!([ci(Some("SUCCESS")), optional, null]),
            false,
            CheckState::Unknown,
        ),
    ] {
        let mut response = checks('a', "PENDING");
        let wire = &mut response["data"]["repository"]["pullRequest"];
        wire["mergeStateStatus"] = json!(merge_state);
        wire["statusCheckRollup"]["contexts"] = json!({
            "pageInfo": {"hasNextPage": incomplete, "endCursor": null},
            "nodes": nodes,
        });
        let (forge, calls) = server(vec![Some(pull('a', false)), Some(response)]);
        assert!(
            matches!(
                forge.observe_for_merge(&branches().target(PR_URL).unwrap()).await,
                Ok(Forge::Open { checks, .. }) if checks == expected
            ),
            "{merge_state}, {nodes}, incomplete={incomplete}: {expected:?}"
        );
        assert_eq!(calls.join().expect("forge reads").len(), 2);
    }
}

async fn assert_merge_withheld(
    rollup_state: &str,
    merge_state: &str,
    nodes: Value,
    incomplete: bool,
    expected: CheckState,
) {
    let target = branches().target(PR_URL).expect("target");
    let mut response = checks('a', rollup_state);
    let wire = &mut response["data"]["repository"]["pullRequest"];
    wire["mergeStateStatus"] = json!(merge_state);
    wire["statusCheckRollup"]["contexts"] = if nodes.is_null() {
        Value::Null
    } else {
        json!({"pageInfo": {"hasNextPage": incomplete, "endCursor": null}, "nodes": nodes})
    };
    let (forge, calls) = server(vec![Some(pull('a', false)), Some(response)]);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("withhold merge on unexplained failing rollup");
    assert_eq!(
        attempt.write,
        MergeWrite::Skipped,
        "{rollup_state}/{merge_state}"
    );
    assert!(
        matches!(&attempt.observed, Ok(Forge::Open { checks, .. }) if *checks == expected),
        "{rollup_state}/{merge_state}: expected {expected:?}, got {:?}",
        attempt.observed
    );
    let requests = calls.join().expect("forge reads");
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|r| !r.method_and_path.starts_with("PUT "))
    );
}

#[tokio::test]
async fn a_failing_rollup_needs_complete_evidence_of_optional_failure() {
    let ci_req =
        json!({"__typename":"CheckRun","name":"CI","conclusion":"SUCCESS","isRequired":true});
    let ci_opt =
        json!({"__typename":"CheckRun","name":"CI","conclusion":"SUCCESS","isRequired":false});
    let opt = |name, conclusion| json!({"__typename":"CheckRun","name":name,"conclusion":conclusion,"isRequired":false});
    let opt_fail = opt("optional-lint", "FAILURE");
    let opt_pending = json!({"__typename":"StatusContext","context":"Preview","state":"PENDING","isRequired":false});
    let cases = [
        // Contradictory: failing aggregate with empty named checks.
        ("FAILURE", "CLEAN", json!([]), false, CheckState::Blocked),
        ("FAILURE", "UNSTABLE", json!([]), false, CheckState::Blocked),
        ("ERROR", "UNSTABLE", json!([]), false, CheckState::Blocked),
        // Contradictory: failing aggregate when every named check succeeded.
        (
            "FAILURE",
            "CLEAN",
            json!([ci_req]),
            false,
            CheckState::Blocked,
        ),
        (
            "FAILURE",
            "UNSTABLE",
            json!([ci_req]),
            false,
            CheckState::Blocked,
        ),
        (
            "ERROR",
            "UNSTABLE",
            json!([ci_opt]),
            false,
            CheckState::Blocked,
        ),
        // Contradictory: optional check is pending, not failing.
        (
            "FAILURE",
            "UNSTABLE",
            json!([ci_req, opt_pending]),
            false,
            CheckState::Blocked,
        ),
        // Incomplete/unrecognized optional check alongside a failing optional check.
        (
            "FAILURE",
            "UNSTABLE",
            json!([ci_req, opt_fail, opt("advisory", "UNKNOWN")]),
            false,
            CheckState::Blocked,
        ),
        // Blank check name on the failing optional check.
        (
            "FAILURE",
            "UNSTABLE",
            json!([ci_req, opt("   ", "FAILURE")]),
            false,
            CheckState::Blocked,
        ),
        // Missing or incomplete contexts.
        (
            "FAILURE",
            "UNSTABLE",
            Value::Null,
            false,
            CheckState::Unknown,
        ),
        (
            "FAILURE",
            "UNSTABLE",
            json!([ci_req, opt_fail]),
            true,
            CheckState::Unknown,
        ),
        (
            "FAILURE",
            "UNSTABLE",
            json!([ci_req, opt_fail, null]),
            false,
            CheckState::Unknown,
        ),
    ];
    for (rollup_state, merge_state, nodes, incomplete, expected) in cases {
        assert_merge_withheld(rollup_state, merge_state, nodes, incomplete, expected).await;
    }
}

#[tokio::test]
async fn a_genuine_optional_error_status_merges_when_required_checks_pass() {
    let target = branches().target(PR_URL).expect("target");
    let mut optional_error = checks('a', "ERROR");
    let wire = &mut optional_error["data"]["repository"]["pullRequest"];
    wire["mergeStateStatus"] = json!("UNSTABLE");
    wire["statusCheckRollup"]["contexts"] = json!({
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": [
            {"__typename": "CheckRun", "name": "CI", "conclusion": "SUCCESS", "isRequired": true},
            {"__typename": "StatusContext", "context": "deploy-preview", "state": "ERROR", "isRequired": false}
        ],
    });
    let (forge, calls) = server(vec![
        Some(pull('a', false)),
        Some(optional_error.clone()),
        Some(pull('a', false)),
        Some(optional_error),
        Some(json!({"merged": true, "sha": sha('f')})),
        Some(pull('a', true)),
    ]);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("merge with genuine optional error");
    assert_eq!(attempt.write, MergeWrite::Merged { commit: sha('f') });
    assert!(matches!(attempt.observed, Ok(Forge::Merged { .. })));
    let requests = calls.join().expect("forge reads");
    assert!(requests[4].method_and_path.starts_with("PUT "));
}

fn check_page(head: char, base: char, cursor: Option<&str>, nodes: &Value) -> Value {
    let mut reply = checks(head, "SUCCESS");
    let pr = &mut reply["data"]["repository"]["pullRequest"];
    pr["baseRefOid"] = json!(sha(base));
    pr["statusCheckRollup"]["contexts"] = json!({
        "pageInfo": { "hasNextPage": cursor.is_some(), "endCursor": cursor }, "nodes": nodes,
    });
    reply
}

#[tokio::test]
async fn merge_checks_read_the_required_context_on_the_second_page() {
    let first: Vec<_> = (0..100)
        .map(|i| {
            json!({"__typename": "StatusContext", "context": format!("optional-{i}"),
        "state": "PENDING", "isRequired": false})
        })
        .collect();
    let second = json!([{"__typename": "CheckRun", "name": "ci", "conclusion": "SUCCESS", "isRequired": true}]);
    let pending_page = |cursor: Option<&str>, nodes: &Value| {
        let mut reply = check_page('a', 'b', cursor, nodes);
        let pr = &mut reply["data"]["repository"]["pullRequest"];
        pr["statusCheckRollup"]["state"] = json!("PENDING");
        pr["mergeStateStatus"] = json!("UNSTABLE");
        reply
    };
    let (forge, calls) = server(vec![
        Some(pull('a', false)),
        Some(pending_page(Some("page-two"), &json!(first))),
        Some(pending_page(None, &second)),
        Some(pull('a', false)),
        Some(pending_page(Some("page-two"), &json!(first))),
        Some(pending_page(None, &second)),
        Some(json!({"merged": true, "sha": sha('f')})),
        Some(pull('a', true)),
    ]);
    let result = forge
        .merge_and_readback(
            &task_with_approval(),
            &branches().target(PR_URL).unwrap(),
            false,
            admit_merge,
        )
        .await
        .expect("merge");
    assert!(matches!(result.observed, Ok(Forge::Merged { .. })));
    let calls = calls.join().unwrap();
    assert_eq!(
        calls[2].body.as_ref().unwrap()["variables"]["after"],
        "page-two"
    );
    assert_eq!(
        calls[5].body.as_ref().unwrap()["variables"]["after"],
        "page-two"
    );
    assert!(calls[6].method_and_path.starts_with("PUT "));
    assert_eq!(calls[6].body.as_ref().unwrap()["sha"], json!(sha('a')));
}

#[tokio::test]
async fn single_check_page_requires_the_observed_base_commit() {
    for oid in [None, Some(sha('d'))] {
        let mut reply = checks('a', "SUCCESS");
        let page = reply["data"]["repository"]["pullRequest"]
            .as_object_mut()
            .unwrap();
        if let Some(oid) = &oid {
            page.insert("baseRefOid".into(), json!(oid));
        } else {
            page.remove("baseRefOid");
        }
        let (forge, calls) = server(vec![Some(pull('a', false)), Some(reply)]);
        let result = forge
            .observe_for_merge(&branches().target(PR_URL).unwrap())
            .await;
        if oid.is_some() {
            assert!(matches!(result, Err(ForgeError::Incomplete)));
        } else {
            assert!(matches!(
                result,
                Ok(Forge::Open {
                    checks: CheckState::Unknown,
                    ..
                })
            ));
        }
        assert_eq!(calls.join().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn a_changed_head_base_or_repeated_cursor_cannot_clear_merge_preflight() {
    for (head, base, next) in [
        ('c', 'b', None),
        ('a', 'd', None),
        ('a', 'b', Some("again")),
    ] {
        let (forge, calls) = server(vec![
            Some(pull('a', false)),
            Some(check_page('a', 'b', Some("again"), &json!([]))),
            Some(check_page(head, base, next, &json!([]))),
        ]);
        let result = forge
            .observe_for_merge(&branches().target(PR_URL).unwrap())
            .await;
        assert!(matches!(
            result,
            Err(ForgeError::Incomplete)
                | Ok(Forge::Open {
                    checks: CheckState::Unknown,
                    ..
                })
        ));
        assert_eq!(calls.join().unwrap().len(), 3);
    }
}

#[tokio::test]
async fn a_successful_partial_inventory_stays_unknown_at_either_paging_bound() {
    let success = json!([{"__typename": "CheckRun", "name": "ci", "conclusion": "SUCCESS", "isRequired": true}]);
    for repeat in [false, true] {
        let count = if repeat { 2 } else { 10 };
        let mut replies = vec![Some(pull('a', false))];
        for page in 0..count {
            let cursor = if repeat {
                "same".into()
            } else {
                page.to_string()
            };
            replies.push(Some(check_page('a', 'b', Some(&cursor), &success)));
        }
        let (forge, calls) = server(replies);
        let observed = forge
            .observe_for_merge(&branches().target(PR_URL).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            observed,
            Forge::Open {
                checks: CheckState::Unknown,
                ..
            }
        ));
        assert_eq!(calls.join().unwrap().len(), count + 1);
    }
}

#[tokio::test]
async fn a_missing_review_decision_stops_before_another_page_or_merge_put() {
    let task = task_with_approval();
    let target = branches().target(PR_URL).unwrap();
    for paged in [false, true] {
        let cursor = paged.then_some("next");
        let mut first = check_page('a', 'b', cursor, &json!([]));
        first["data"]["repository"]["pullRequest"]
            .as_object_mut()
            .unwrap()
            .remove("reviewDecision");
        let mut pages = vec![Some(pull('a', false)), Some(first)];
        if paged {
            pages.push(Some(check_page('a', 'b', None, &json!([]))));
        }
        let (forge, calls) = server(pages);
        let attempt = forge
            .merge_and_readback(&task, &target, false, admit_merge)
            .await
            .expect("missing reviewDecision preserves open PR");
        assert_eq!(attempt.write, MergeWrite::Skipped);
        assert!(matches!(
            attempt.observed,
            Ok(Forge::Open {
                checks: CheckState::Unknown,
                ..
            })
        ));
        if paged {
            // Independently read the available second page. Its explicit null is valid.
            let second = forge
                .query_pull(None, &target, CHECKS_QUERY, true, cursor)
                .await
                .unwrap();
            assert!(matches!(
                second.checks(&sha('a'), "main", &sha('b'), true),
                Ok(Some(_))
            ));
        }
        let requests = calls.join().unwrap();
        assert_eq!(requests.len(), if paged { 3 } else { 2 });
        assert!(
            requests
                .iter()
                .all(|request| !request.method_and_path.starts_with("PUT "))
        );
    }
}

#[tokio::test]
async fn a_base_sha_change_during_preflight_skips_the_merge_write() {
    let task = task_with_approval();
    let mut moved = pull('a', false);
    moved["base"]["sha"] = json!(sha('d'));
    let (forge, server) = server(vec![
        Some(pull('a', false)),
        Some(checks('a', "SUCCESS")),
        Some(moved),
    ]);
    let attempt = forge
        .merge_and_readback(
            &task,
            &branches().target(PR_URL).unwrap(),
            false,
            admit_merge,
        )
        .await
        .expect("merge preflight");
    assert_eq!(attempt.write, MergeWrite::Skipped);
    assert!(matches!(
        attempt.observed,
        Ok(Forge::Open {
            checks: CheckState::BaseMoved,
            ..
        })
    ));
    assert_eq!(server.join().expect("GET and GraphQL only").len(), 3);
}

#[tokio::test]
async fn a_refused_put_uses_positive_same_head_rebase_evidence_from_readback() {
    for (status, head, base, conflicting, expected) in [
        (405, 'a', 'd', false, CheckState::BaseMoved),
        (405, 'a', 'b', false, CheckState::Ready),
        (409, 'a', 'b', true, CheckState::Conflict),
        (409, 'c', 'd', false, CheckState::Ready),
        (502, 'a', 'd', false, CheckState::Ready),
    ] {
        let mut responses = ready_preflight();
        let mut fresh_pull = pull(head, false);
        fresh_pull["base"]["sha"] = json!(sha(base));
        let mut fresh_checks = checks(head, "SUCCESS");
        fresh_checks["data"]["repository"]["pullRequest"]["baseRefOid"] = json!(sha(base));
        if conflicting {
            let pr = &mut fresh_checks["data"]["repository"]["pullRequest"];
            pr["mergeable"] = json!("CONFLICTING");
            pr["mergeStateStatus"] = json!("DIRTY");
        }
        responses.extend([
            Some(FixtureReply {
                status,
                headers: "",
                body: json!({}),
            }),
            Some(FixtureReply::ok(fresh_pull)),
            Some(FixtureReply::ok(fresh_checks)),
        ]);
        let total = responses.len();
        let (forge, calls) = scripted(responses);
        let target = branches().target(PR_URL).unwrap();
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .unwrap();
        assert!(
            matches!(attempt.observed, Ok(Forge::Open { pr, checks })
            if pr.head == sha(head) && checks == expected),
            "HTTP {status} with readback head {head} and base {base}"
        );
        assert_eq!(
            calls.join().expect("the ordinary readback only").len(),
            total
        );
    }
}

fn formal_review(id: u64, user: u64, head: char, state: &str, body: &str) -> Value {
    json!({
        "id": id, "user": {"id": user, "login": "reviewer"},
        "commit_id": sha(head), "state": state, "body": body,
    })
}

#[tokio::test]
async fn a_review_inventory_with_a_missing_body_is_incomplete() {
    let head = sha('a');
    let binding = ReviewBinding {
        pull_author: 11.try_into().unwrap(),
        author: 42.try_into().unwrap(),
        head: &head,
        decision: Review::Changes,
    };
    let mut review = formal_review(7, 42, 'a', "CHANGES_REQUESTED", "text");
    review.as_object_mut().unwrap().remove("body");
    let (forge, calls) = server(vec![Some(json!([review]))]);
    let result = forge
        .find_review(
            &branches().target(PR_URL).unwrap(),
            &binding,
            "marker",
            "text",
        )
        .await;
    assert!(matches!(
        result,
        Err(ReviewError::Forge(ForgeError::Incomplete))
    ));
    assert_eq!(calls.join().unwrap().len(), 1);
}

#[tokio::test]
async fn a_paced_write_asks_for_admission_after_its_wait() {
    let (forge, calls) = server(vec![Some(formal_review(7, 42, 'a', "APPROVED", "Done"))]);
    let target = branches().target(PR_URL).expect("fixture target");
    let binding = ReviewBinding {
        author: 42.try_into().unwrap(),
        pull_author: 11.try_into().unwrap(),
        head: &sha('a'),
        decision: Review::Approve,
    };
    let started = std::time::Instant::now();
    let first = forge
        .submit_review(&target, &binding, "Done", admitted())
        .await;
    assert!(matches!(first, ReviewWrite::Verified(_)));
    let second = forge
        .submit_review(&target, &binding, "Done", async {
            assert!(started.elapsed() >= Duration::from_secs(1));
            false
        })
        .await;
    assert!(matches!(second, ReviewWrite::Withheld));
    assert_eq!(calls.join().expect("one POST").len(), 1);
}

/// Hold the account's next write back, and say until when.
async fn paced(forge: &GitHub) -> std::time::Instant {
    let until = std::time::Instant::now() + Duration::from_millis(500);
    forge.account.lock().await.next_write = Some(until.into());
    until
}

#[tokio::test]
async fn a_paced_merge_decides_from_a_target_read_after_its_wait() {
    let target = branches().target(PR_URL).expect("target");
    for case in ["base", "head", "branch", "behind", "quota", "stopped"] {
        let mut latest = FixtureReply::ok(pull('a', false));
        match case {
            "base" => latest.body["base"]["sha"] = json!(sha('d')),
            "head" => latest.body["head"]["sha"] = json!(sha('d')),
            "branch" => latest.body["base"]["ref"] = json!("release"),
            "quota" => latest.headers = "x-ratelimit-remaining: 0\r\n",
            _ => {}
        }
        let mut responses = ready_preflight();
        responses[2] = Some(latest);
        if case != "stopped" {
            responses.truncate(3);
        }
        if case == "behind" {
            responses.push(Some(FixtureReply::ok(json!({"status": "diverged"}))));
        }
        let (forge, calls) = scripted(responses);
        let until = paced(&forge).await;
        let mut admissions = 0;
        let result = forge
            .merge_and_readback(&task_with_approval(), &target, case == "behind", |_| {
                admissions += 1;
                std::future::ready(false)
            })
            .await;
        match (case, result) {
            ("branch", Err(ForgeError::BaseChanged))
            | ("quota", Err(ForgeError::Deferred { .. })) => {}
            ("stopped", Ok(attempt)) => assert_eq!(attempt.write, MergeWrite::Withheld),
            ("base" | "behind", Ok(attempt)) => {
                assert_eq!(attempt.write, MergeWrite::Skipped);
                assert!(matches!(
                    attempt.observed,
                    Ok(Forge::Open {
                        checks: CheckState::BaseMoved,
                        ..
                    })
                ));
            }
            ("head", Ok(attempt)) => assert_eq!(attempt.write, MergeWrite::Skipped),
            (_, result) => panic!("{case}: {result:?}"),
        }
        assert_eq!(admissions, u8::from(case == "stopped"), "{case}");
        let calls = calls.join().expect("HTTP requests");
        // Only reads: the scripted replies include no PUT.
        assert!(
            calls[2..]
                .iter()
                .all(|call| !call.method_and_path.starts_with("PUT ") && call.at >= until)
        );
    }
}

#[tokio::test]
async fn a_paced_merge_and_a_concurrent_ancestry_check_share_one_comparison() {
    let target = branches().target(PR_URL).expect("target");
    let responses = [
        json!({"status": "ahead"}),
        pull('a', false),
        checks('a', "SUCCESS"),
        pull('a', false),
        json!({"status": "ahead"}),
        checks('a', "SUCCESS"),
        json!({"merged": true, "sha": sha('f')}),
        pull('a', true),
    ]
    .into_iter()
    .map(|body| Some(FixtureReply::ok(body)))
    .collect();
    let (forge, calls) = scripted(responses);
    assert!(
        forge
            .contains(&target.branches, &sha('c'), &sha('d'))
            .await
            .unwrap()
    );
    let until = paced(&forge).await;
    let task = task_with_approval();
    let merge = forge.merge_and_readback(&task, &target, true, |_| {
        assert!(std::time::Instant::now() >= until);
        admitted()
    });
    let concurrent = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let cached = poll_once(std::pin::pin!(forge.contains(
            &target.branches,
            &sha('c'),
            &sha('d')
        )))
        .await;
        let current = forge.contains(&target.branches, &sha('b'), &sha('a')).await;
        (cached, current)
    };
    let (attempt, (cached, contains)) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(merge, concurrent)
    })
    .await
    .expect("no deadlock");
    assert_eq!(
        attempt.expect("merge").write,
        MergeWrite::Merged { commit: sha('f') }
    );
    assert!(contains.expect("ancestry"));
    let calls = calls.join().expect("HTTP requests");
    assert!(matches!(cached, std::task::Poll::Ready(Ok(true))));
    assert_eq!(calls.len(), 8);
    assert!(calls[4].method_and_path.contains("/compare/"));
    assert!(calls[5].method_and_path.starts_with("POST /graphql "));
    assert!(calls[6].method_and_path.starts_with("PUT "));
}

async fn poll_once<F: Future>(mut future: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn cached_ancestry_is_available_during_an_uncached_comparison() {
    let (started, request) = tokio::sync::oneshot::channel();
    let mut started = Some(started);
    let (resume, paused) = std::sync::mpsc::channel();
    let uncached = format!("/compare/{}...{} ", sha('b'), sha('a'));
    let (forge, calls) = scripted_with(
        vec![Some(FixtureReply::ok(json!({"status": "ahead"}))); 2],
        move |path| {
            if path.contains(&uncached) {
                started.take().unwrap().send(()).unwrap();
                paused.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        },
    );
    let branches = branches();
    assert!(
        forge
            .contains(&branches, &sha('c'), &sha('d'))
            .await
            .unwrap()
    );
    let compare = async { forge.contains(&branches, &sha('b'), &sha('a')).await };
    let cached = async {
        request.await.unwrap();
        let result = poll_once(std::pin::pin!(forge.contains(
            &branches,
            &sha('c'),
            &sha('d')
        )))
        .await;
        resume.send(()).unwrap();
        result
    };
    let (compare, cached) = tokio::join!(compare, cached);
    assert!(compare.unwrap());
    assert_eq!(calls.join().unwrap().len(), 2);
    assert!(matches!(cached, std::task::Poll::Ready(Ok(true))));
}

#[tokio::test]
async fn malformed_or_mismatched_success_receipts_leave_review_delivery_unknown() {
    let body = "Reviewed";
    let (forge, calls) = server(vec![
        Some(json!({"id": 7, "state": "APPROVED"})),
        Some(formal_review(7, 42, 'b', "APPROVED", body)),
    ]);
    let target = branches().target(PR_URL).unwrap();
    let binding = ReviewBinding {
        author: 42.try_into().unwrap(),
        pull_author: 11.try_into().unwrap(),
        head: &sha('a'),
        decision: Review::Approve,
    };
    let malformed = forge
        .submit_review(&target, &binding, body, admitted())
        .await;
    let mismatched = forge
        .submit_review(&target, &binding, body, admitted())
        .await;
    let calls = calls.join().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| {
        call.method_and_path
            .starts_with(&format!("POST {PR_PATH}/reviews "))
    }));
    assert!(
        matches!(malformed, ReviewWrite::Unknown(cause) if cause.starts_with("GitHub HTTP 200:"))
    );
    assert!(
        matches!(mismatched, ReviewWrite::Unknown(cause) if cause == "GitHub HTTP 200: Mismatched review receipt")
    );
}

#[tokio::test]
async fn reviewer_posts_once_and_operator_reconciles_the_lost_response() {
    let marker = "<!-- nucleus-review:test -->";
    let body = format!("Changes needed\n\n{marker}");
    let review = formal_review(7, 42, 'a', "CHANGES_REQUESTED", &body);
    let (operator, thread) = server(vec![
        Some(json!({"id": 11, "login": "operator"})),
        Some(json!({"id": 42, "login": "reviewer"})),
        Some(pull('a', false)),
        None,
        Some(json!([review.clone()])),
        Some(review),
    ]);
    let target = branches().target(PR_URL).expect("fixture target");
    let reviewer = operator
        .with_review_bearer("reviewer-fixture", 42.try_into().unwrap())
        .await
        .unwrap();
    let user = reviewer.authenticated_user().await.unwrap();
    let binding = ReviewBinding {
        pull_author: 11.try_into().unwrap(),
        author: user.id,
        head: &sha('a'),
        decision: Review::Changes,
    };
    operator
        .review_preflight(&target, binding.head, binding.author, binding.decision)
        .await
        .unwrap();
    assert!(matches!(
        reviewer
            .submit_review(&target, &binding, &body, admitted())
            .await,
        ReviewWrite::Unknown(_)
    ));
    let recovered = operator
        .find_review(&target, &binding, marker, &body)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.id.get(), 7);
    let verified = operator
        .read_review(&target, &binding, recovered.id)
        .await
        .unwrap();
    assert_eq!(verified.body, body);
    let requests = thread.join().unwrap();
    assert_eq!(requests[0].authorization, "Bearer synthetic-token");
    let requests = &requests[1..];
    assert_eq!(requests[0].authorization, "Bearer reviewer-fixture");
    assert_eq!(requests[1].authorization, "Bearer synthetic-token");
    assert_eq!(requests[2].authorization, "Bearer reviewer-fixture");
    assert_eq!(requests[3].authorization, "Bearer synthetic-token");
    assert_eq!(requests[4].authorization, "Bearer synthetic-token");
    assert_eq!(
        requests[2].body,
        Some(json!({"commit_id": sha('a'), "event": "REQUEST_CHANGES", "body": body}))
    );
    assert!(requests[2].method_and_path.starts_with("POST "));
    assert!(requests[3].method_and_path.starts_with("GET "));
    assert!(requests[4].method_and_path.starts_with("GET "));
}

#[tokio::test]
async fn approval_refuses_the_pull_author_and_a_moved_head_before_the_post() {
    let mut same_author = pull('a', false);
    same_author["user"] = json!({"id": 42, "login": "renamed"});
    let (operator, thread) = server(vec![Some(same_author), Some(pull('b', false))]);
    let target = branches().target(PR_URL).expect("fixture target");
    let binding = ReviewBinding {
        pull_author: 11.try_into().unwrap(),
        author: 42.try_into().unwrap(),
        head: &sha('a'),
        decision: Review::Approve,
    };
    assert!(matches!(
        operator
            .review_preflight(&target, binding.head, binding.author, binding.decision)
            .await,
        Err(ReviewError::SameAuthor)
    ));
    assert!(matches!(
        operator
            .review_preflight(&target, binding.head, binding.author, binding.decision)
            .await,
        Err(ReviewError::StaleHead)
    ));
    assert!(
        thread
            .join()
            .unwrap()
            .iter()
            .all(|request| request.method_and_path.starts_with("GET "))
    );
}

#[tokio::test]
async fn readback_rejects_wrong_id_author_head_or_verdict() {
    let body = "findings";
    let (operator, thread) = server(vec![
        Some(formal_review(8, 42, 'a', "APPROVED", body)),
        Some(formal_review(7, 99, 'a', "APPROVED", body)),
        Some(formal_review(7, 42, 'b', "APPROVED", body)),
        Some(formal_review(7, 42, 'a', "DISMISSED", body)),
    ]);
    let target = branches().target(PR_URL).expect("fixture target");
    let binding = ReviewBinding {
        pull_author: 11.try_into().unwrap(),
        author: 42.try_into().unwrap(),
        head: &sha('a'),
        decision: Review::Approve,
    };
    for _ in 0..4 {
        assert!(matches!(
            operator
                .read_review(&target, &binding, 7.try_into().unwrap())
                .await,
            Err(ReviewError::Mismatched)
        ));
    }
    thread.join().unwrap();
}

#[tokio::test]
async fn readback_for_heads_accepts_only_explicit_allowed_heads() {
    let body = "LGTM\n\n<!-- nucleus-review:abc -->";
    let reviewed = sha('a');
    let carried = sha('b');
    let (operator, thread) = server(vec![
        Some(formal_review(7, 42, 'a', "APPROVED", body)),
        Some(formal_review(7, 42, 'b', "APPROVED", body)),
        Some(formal_review(7, 42, 'c', "APPROVED", body)),
        Some(formal_review(7, 99, 'b', "APPROVED", body)),
        Some(formal_review(7, 42, 'b', "DISMISSED", body)),
        Some(formal_review(8, 42, 'b', "APPROVED", body)),
        Some(formal_review(7, 42, 'b', "APPROVED", body)),
    ]);
    let target = branches().target(PR_URL).expect("fixture target");
    let binding = ReviewBinding {
        pull_author: 11.try_into().unwrap(),
        author: 42.try_into().unwrap(),
        head: &reviewed,
        decision: Review::Approve,
    };
    let id = 7.try_into().unwrap();
    let allowed = [&reviewed, &carried];
    for _ in 0..2 {
        let verified = operator
            .read_review_for_heads(&target, &binding, id, &allowed)
            .await
            .unwrap();
        assert_eq!(verified.id, id);
        assert_eq!(verified.body, body);
    }
    for _ in 0..4 {
        assert!(matches!(
            operator
                .read_review_for_heads(&target, &binding, id, &allowed)
                .await,
            Err(ReviewError::Mismatched)
        ));
    }
    assert!(matches!(
        operator.read_review(&target, &binding, id).await,
        Err(ReviewError::Mismatched)
    ));
    thread.join().unwrap();
}

#[tokio::test]
async fn ancestry_proofs_follow_the_current_pull_ref_and_branch_tip() {
    let target = branches().target(PR_URL).unwrap();
    let reference =
        |head| json!({"ref":"refs/pull/7/head","object":{"type":"commit","sha":sha(head)}});
    let branch = |head| json!({"name":"main","commit":{"sha":sha(head)}});
    let (forge, calls) = server(vec![
        Some(reference('b')),
        Some(json!({"status":"ahead"})),
        Some(reference('b')),
        Some(reference('c')),
        Some(reference('c')),
        Some(json!({"status":"diverged"})),
        Some(branch('b')),
        Some(branch('c')),
        Some(json!({"status":"behind"})),
    ]);
    for (head, expected) in [('b', true), ('b', true), ('b', false), ('c', false)] {
        assert_eq!(
            forge
                .pull_descends_from(&target, &sha('a'), &sha(head))
                .await
                .unwrap(),
            expected
        );
    }
    forge.verify_merge_base(&target, &sha('a')).await.unwrap();
    assert!(matches!(
        forge.verify_merge_base(&target, &sha('a')).await,
        Err(ForgeError::UnpublishedMerge)
    ));
    let calls = calls.join().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.method_and_path.contains("/compare/"))
            .count(),
        3
    );
}

#[tokio::test]
async fn concurrent_review_bearers_share_operator_discovery_without_locking_the_registry() {
    let (started, request) = tokio::sync::oneshot::channel();
    let mut started = Some(started);
    let (resume, paused) = std::sync::mpsc::channel();
    let id = 42.try_into().unwrap();
    let (operator, calls) = scripted_with(
        vec![Some(FixtureReply::ok(
            json!({"id": 42, "login": "operator"}),
        ))],
        move |_| {
            started.take().unwrap().send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
        },
    );
    let first = operator.with_review_bearer("refreshed-bearer", id);
    let second = async {
        request.await.unwrap();
        let mut pending = std::pin::pin!(operator.with_review_bearer("replacement-bearer", id));
        let waits = poll_once(pending.as_mut()).await.is_pending();
        let registry_uninitialized = operator.accounts.get().is_none();
        resume.send(()).unwrap();
        (pending.await.unwrap(), waits, registry_uninitialized)
    };
    let (first, (second, waits, registry_uninitialized)) = tokio::join!(first, second);
    assert_eq!(calls.join().unwrap().len(), 1);
    assert!(waits);
    assert!(registry_uninitialized);
    assert!(Arc::ptr_eq(&operator.account, &first.unwrap().account));
    assert!(Arc::ptr_eq(&operator.account, &second.account));
}

#[tokio::test]
async fn account_deadlines_and_write_spacing_follow_identity_across_bearers() {
    let same = 42.try_into().unwrap();
    let other = 11.try_into().unwrap();
    let user = json!({"id": 42, "login": "operator"});
    let (operator, calls) = scripted(vec![
        Some(FixtureReply::ok(user.clone())),
        Some(FixtureReply::ok(json!({}))),
        Some(FixtureReply::ok(json!({}))),
        Some(FixtureReply {
            status: 403,
            headers: "Retry-After: 15\r\n",
            body: json!({"message":"secondary rate limit"}),
        }),
        Some(FixtureReply::ok(json!({"id":11, "login":"reviewer"}))),
    ]);
    let reviewer = operator
        .with_review_bearer("refreshed-bearer", same)
        .await
        .unwrap();
    let distinct = operator
        .with_review_bearer("different-bearer", other)
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        operator.request(
            operator.client.put(format!("{}/merge", operator.origin)),
            Some(admitted()),
            raw_success
        ),
        reviewer.request(
            reviewer.client.post(format!("{}/reviews", reviewer.origin)),
            Some(admitted()),
            raw_success
        ),
    );
    first.unwrap();
    second.unwrap();
    let before = SystemTime::now();
    let Err(ForgeError::Deferred { until }) = reviewer.authenticated_user().await else {
        panic!("secondary throttle")
    };
    let delay = Duration::from_secs(15);
    assert!((before + delay..=SystemTime::now() + delay).contains(&until));
    let refreshed = operator
        .with_review_bearer("replacement-bearer", same)
        .await
        .unwrap();
    for handle in [&operator, &refreshed] {
        assert!(
            matches!(handle.authenticated_user().await, Err(ForgeError::Deferred { until: held }) if held == until)
        );
    }
    assert_eq!(distinct.authenticated_user().await.unwrap().id, other);
    let calls = calls.join().unwrap();
    assert!(calls[2].at.duration_since(calls[1].at) >= Duration::from_secs(1));
}

#[tokio::test]
async fn conditional_reads_revalidate_each_credential_and_page() {
    let ok = || {
        Some(FixtureReply {
            status: 200,
            headers: "ETag: W/\"first\"\r\n",
            body: json!(7),
        })
    };
    let (client, calls) = scripted(vec![
        ok(),
        Some(FixtureReply {
            status: 304,
            headers: "",
            body: Value::Null,
        }),
        ok(),
        Some(FixtureReply::ok(json!({"id":42,"login":"operator"}))),
        ok(),
        Some(FixtureReply::ok(json!(8))),
        Some(FixtureReply::ok(json!(9))),
    ]);
    let page = format!("{}/reviews?page=1", client.origin);
    for _ in 0..2 {
        assert_eq!(client.get::<u64>(&page).await.unwrap(), 7);
    }
    client
        .get::<u64>(format!("{}/reviews?page=2", client.origin))
        .await
        .unwrap();
    let other = client
        .with_review_bearer("scoped-bearer", 42.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(other.get::<u64>(&page).await.unwrap(), 7);
    assert_eq!(client.get::<u64>(&page).await.unwrap(), 8);
    assert_eq!(client.get::<u64>(&page).await.unwrap(), 9);
    let calls = calls.join().unwrap();
    let validators: Vec<_> = calls.iter().map(|r| r.validator.as_deref()).collect();
    assert_eq!(
        validators,
        [
            None,
            Some("W/\"first\""),
            None,
            None,
            None,
            Some("W/\"first\""),
            None
        ]
    );
}

#[tokio::test]
async fn a_second_read_waits_until_the_first_body_finishes() {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = GitHub::with_origin(
        "fixture",
        format!("http://{}", socket.local_addr().unwrap()),
    )
    .unwrap();
    let server = thread::spawn(move || {
        let (mut first, _) = socket.accept().unwrap();
        let mut request = [0; 4096];
        assert!(first.read(&mut request).unwrap() > 0);
        first
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n1")
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        socket.set_nonblocking(true).unwrap();
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        first.write_all(b"2").unwrap();
        socket.set_nonblocking(false).unwrap();
        let (mut second, _) = socket.accept().unwrap();
        assert!(second.read(&mut request).unwrap() > 0);
        second
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n34")
            .unwrap();
    });
    let (one, two) = tokio::join!(
        client.get::<u64>(&client.origin),
        client.get::<u64>(&client.origin)
    );
    assert_eq!((one.unwrap(), two.unwrap()), (12, 34));
    server.join().unwrap();
}

#[tokio::test]
async fn open_pr_evidence_survives_graphql_check_failures_and_blocks_merge() {
    let target = branches().target(PR_URL).expect("target");
    let expected = Forge::Open {
        pr: PullRequest {
            url: PR_URL.into(),
            head: sha('a'),
        },
        checks: CheckState::Unknown,
    };
    let mut missing_rollup = checks('a', "SUCCESS");
    missing_rollup["data"]["repository"]["pullRequest"]
        .as_object_mut()
        .unwrap()
        .remove("statusCheckRollup");
    let mut partial_error_matching = checks('a', "SUCCESS");
    partial_error_matching["errors"] =
        json!([{"type": "INTERNAL", "message": "check field unavailable"}]);
    let mut errors_null = checks('a', "SUCCESS");
    errors_null["errors"] = Value::Null;
    let failures = [
        (
            "graphql_errors",
            FixtureReply::ok(
                json!({"errors":[{"message":"checks unavailable","type":"INTERNAL"}]}),
            ),
        ),
        ("missing_rollup", FixtureReply::ok(missing_rollup)),
        (
            "partial_error_matching",
            FixtureReply::ok(partial_error_matching),
        ),
        ("errors_null", FixtureReply::ok(errors_null)),
        ("envelope_array", FixtureReply::ok(json!([]))),
        (
            "http_502",
            FixtureReply {
                status: 502,
                headers: "",
                body: json!({"message": "Bad Gateway"}),
            },
        ),
    ];
    for (label, failure) in failures {
        let (forge, calls) = scripted(vec![
            Some(FixtureReply::ok(pull('a', false))),
            Some(failure.clone()),
        ]);
        assert_eq!(forge.observe(&target).await.unwrap(), expected, "{label}");
        assert_eq!(calls.join().unwrap().len(), 2, "{label}");

        let (forge, calls) = scripted(vec![
            Some(FixtureReply::ok(pull('a', false))),
            Some(failure.clone()),
        ]);
        assert_eq!(
            forge.observe_for_merge(&target).await.unwrap(),
            expected,
            "{label}"
        );
        assert_eq!(calls.join().unwrap().len(), 2, "{label}");

        let (forge, calls) = scripted(vec![
            Some(FixtureReply::ok(pull('a', false))),
            Some(failure),
        ]);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("preflight preserves open PR");
        assert_eq!(attempt.write, MergeWrite::Skipped, "{label}");
        assert_eq!(attempt.observed.unwrap(), expected, "{label}");
        let requests = calls.join().unwrap();
        assert_eq!(requests.len(), 2, "{label}");
        assert!(
            requests
                .iter()
                .all(|request| !request.method_and_path.starts_with("PUT ")),
            "{label}"
        );
    }

    // A paged check failure on page 2 still preserves the verified open PR and skips PUT.
    let (forge, calls) = scripted(vec![
        Some(FixtureReply::ok(pull('a', false))),
        Some(FixtureReply::ok(check_page(
            'a',
            'b',
            Some("page-2"),
            &json!([]),
        ))),
        Some(FixtureReply {
            status: 502,
            headers: "",
            body: json!({"message": "Bad Gateway"}),
        }),
    ]);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("page-2 failure preserves open PR");
    assert_eq!(attempt.write, MergeWrite::Skipped);
    assert_eq!(attempt.observed.unwrap(), expected);
    assert_eq!(calls.join().unwrap().len(), 3);
}

#[tokio::test]
async fn readback_rules_hold_when_graphql_checks_fail_after_a_write() {
    let target = branches().target(PR_URL).expect("target");
    let mut moved_base = pull('a', false);
    moved_base["base"]["sha"] = json!(sha('d'));
    let mut refused_moved = ready_preflight();
    refused_moved.extend([
        Some(FixtureReply {
            status: 405,
            headers: "",
            body: json!({"message": "Base branch was modified"}),
        }),
        Some(FixtureReply::ok(moved_base)),
        Some(FixtureReply {
            status: 502,
            headers: "",
            body: json!({}),
        }),
    ]);
    let (forge, calls) = scripted(refused_moved);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("refused readback");
    assert_eq!(
        attempt.write,
        MergeWrite::Refused {
            status: StatusCode::METHOD_NOT_ALLOWED
        }
    );
    assert_eq!(
        attempt.observed.unwrap(),
        Forge::Open {
            pr: PullRequest {
                url: PR_URL.into(),
                head: sha('a'),
            },
            checks: CheckState::BaseMovedWithUnreadyChecks,
        }
    );
    assert_eq!(calls.join().unwrap().len(), 7);

    let mut head_mismatch = ready_preflight();
    head_mismatch.extend([
        Some(FixtureReply {
            status: 409,
            headers: "",
            body: json!({"message": "Head branch was modified"}),
        }),
        Some(FixtureReply::ok(pull('a', false))),
        Some(FixtureReply {
            status: 502,
            headers: "",
            body: json!({}),
        }),
    ]);
    let (forge, calls) = scripted(head_mismatch);
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("head mismatch readback");
    assert_eq!(attempt.write, MergeWrite::HeadMismatch);
    assert!(matches!(
        attempt.observed,
        Err(ForgeError::HeadNotRefreshed)
    ));
    assert_eq!(calls.join().unwrap().len(), 7);
}

#[tokio::test]
async fn partial_graphql_data_with_errors_still_rejects_identity_disagreements() {
    let target = branches().target(PR_URL).expect("target");
    let matching = json!({
        "data": {"repository": {"pullRequest": {
            "headRefOid": sha('a'),
            "baseRefName": "main",
            "baseRefOid": sha('b'),
            "state": "OPEN",
            "statusCheckRollup": null
        }}},
        "errors": [{"type": "INTERNAL", "message": "check rollup unavailable"}]
    });
    let (forge, calls) = server(vec![Some(pull('a', false)), Some(matching)]);
    assert_eq!(
        forge.observe_for_merge(&target).await.unwrap(),
        Forge::Open {
            pr: PullRequest {
                url: PR_URL.into(),
                head: sha('a'),
            },
            checks: CheckState::Unknown,
        }
    );
    assert_eq!(calls.join().unwrap().len(), 2);

    for (field, value, base_changed) in [
        ("baseRefName", json!("release"), true),
        ("headRefOid", json!(sha('c')), false),
        ("state", json!("CLOSED"), false),
        ("baseRefOid", json!(sha('d')), false),
    ] {
        for errors in [
            json!([{"type": "INTERNAL", "message": "check field failed"}]),
            Value::Null,
        ] {
            let mut partial = checks('a', "SUCCESS");
            partial["data"]["repository"]["pullRequest"][field] = value.clone();
            partial["errors"] = errors;
            let (forge, calls) = server(vec![Some(pull('a', false)), Some(partial)]);
            let result = forge.observe_for_merge(&target).await;
            if base_changed {
                assert!(matches!(result, Err(ForgeError::BaseChanged)), "{field}");
            } else {
                assert!(matches!(result, Err(ForgeError::Incomplete)), "{field}");
            }
            assert_eq!(calls.join().unwrap().len(), 2, "{field}");
        }
    }
}

#[tokio::test]
async fn merge_write_redirects_stay_unknown_while_client_errors_remain_refusals() {
    let target = branches().target(PR_URL).expect("target");
    for (status, headers, expected) in [
        (301, "Location: /redirected/merge\r\n", MergeWrite::Unknown),
        (302, "Location: /redirected/merge\r\n", MergeWrite::Unknown),
        (303, "Location: /redirected/merge\r\n", MergeWrite::Unknown),
        (304, "", MergeWrite::Unknown),
        (307, "Location: /redirected/merge\r\n", MergeWrite::Unknown),
        (308, "Location: /redirected/merge\r\n", MergeWrite::Unknown),
        (408, "", MergeWrite::Unknown),
        (
            403,
            "",
            MergeWrite::Refused {
                status: StatusCode::FORBIDDEN,
            },
        ),
        (
            405,
            "",
            MergeWrite::Refused {
                status: StatusCode::METHOD_NOT_ALLOWED,
            },
        ),
        (
            422,
            "",
            MergeWrite::Refused {
                status: StatusCode::UNPROCESSABLE_ENTITY,
            },
        ),
    ] {
        let mut responses = ready_preflight();
        responses.extend([
            Some(FixtureReply {
                status,
                headers,
                body: json!({"message": "fixture outcome"}),
            }),
            Some(FixtureReply::ok(pull('a', false))),
            Some(FixtureReply::ok(checks('a', "SUCCESS"))),
        ]);
        let (forge, calls) = scripted(responses);
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
            .await
            .expect("merge and readback");
        assert_eq!(attempt.write, expected, "status {status}");
        assert!(
            matches!(
                attempt.observed,
                Ok(Forge::Open {
                    checks: CheckState::Ready,
                    ..
                })
            ),
            "status {status}: {:?}",
            attempt.observed
        );
        let requests = calls.join().expect("HTTP requests");
        assert_eq!(requests.len(), 7, "status {status}");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request
                    .method_and_path
                    .starts_with(&format!("PUT {PR_PATH}/merge ")))
                .count(),
            1,
            "status {status}"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.method_and_path.contains("/redirected/merge")),
            "status {status} must not follow redirect"
        );
    }
}

#[tokio::test]
async fn unreadable_redirect_merge_reply_stays_unknown_without_following() {
    let socket = TcpListener::bind("127.0.0.1:0").expect("bind HTTP fixture");
    let addr = socket.local_addr().expect("fixture address");
    let expected_replies = [
        (200, pull('a', false).to_string()),
        (200, checks('a', "SUCCESS").to_string()),
        (200, pull('a', false).to_string()),
        (200, checks('a', "SUCCESS").to_string()),
        (307, String::new()),
        (200, pull('a', false).to_string()),
        (200, checks('a', "SUCCESS").to_string()),
    ];
    let calls = thread::spawn(move || {
        expected_replies
            .into_iter()
            .map(|(status, body)| {
                let (mut stream, _) = socket.accept().expect("accept fixture request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .expect("read timeout");
                let mut reader = BufReader::new(&stream);
                let mut method_and_path = String::new();
                reader
                    .read_line(&mut method_and_path)
                    .expect("read request line");
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    assert_ne!(reader.read_line(&mut header).expect("read header"), 0);
                    if header == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("Content-Length")
                    {
                        length = value.trim().parse().expect("content length");
                    }
                }
                let mut req_body = vec![0; length];
                reader.read_exact(&mut req_body).expect("read body");
                if status == 307 {
                    stream
                        .write_all(
                            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /redirected/merge\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{\"truncated\":",
                        )
                        .expect("write truncated redirect");
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .expect("write fixture response");
                }
                method_and_path
            })
            .collect::<Vec<_>>()
    });
    let forge = GitHub::with_origin("synthetic-token", format!("http://{addr}"))
        .expect("HTTP fixture client");
    let target = branches().target(PR_URL).expect("target");
    let attempt = forge
        .merge_and_readback(&task_with_approval(), &target, false, admit_merge)
        .await
        .expect("unreadable redirect stays unknown");
    assert_eq!(attempt.write, MergeWrite::Unknown);
    assert!(matches!(
        attempt.observed,
        Ok(Forge::Open {
            checks: CheckState::Ready,
            ..
        })
    ));
    let requests = calls.join().expect("HTTP requests");
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests
            .iter()
            .filter(|line| line.starts_with(&format!("PUT {PR_PATH}/merge ")))
            .count(),
        1
    );
    assert!(
        requests
            .iter()
            .all(|line| !line.contains("/redirected/merge"))
    );
}

fn fallback_checks_reply(state: &str, merge_state: &str, nodes: &Value) -> Value {
    let mut reply = checks('a', state);
    let pr = &mut reply["data"]["repository"]["pullRequest"];
    pr["mergeStateStatus"] = json!(merge_state);
    pr["statusCheckRollup"]["contexts"] = json!({
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": nodes,
    });
    reply
}

fn initial_fallback_ready() -> Value {
    fallback_checks_reply(
        "SUCCESS",
        "CLEAN",
        &json!([
            {"__typename": "CheckRun", "name": "ci", "conclusion": "SUCCESS", "isRequired": false},
            {"__typename": "StatusContext", "context": "lint", "state": "SUCCESS", "isRequired": false}
        ]),
    )
}

fn regressed_post_pacing_replies(case: &str) -> Vec<Option<FixtureReply>> {
    match case {
        "pending" => vec![Some(FixtureReply::ok(fallback_checks_reply(
            "PENDING",
            "CLEAN",
            &json!([
                {"__typename": "CheckRun", "name": "ci", "conclusion": null, "isRequired": false}
            ]),
        )))],
        "failed" => vec![Some(FixtureReply::ok(fallback_checks_reply(
            "FAILURE",
            "UNSTABLE",
            &json!([
                {"__typename": "CheckRun", "name": "ci", "conclusion": "FAILURE", "isRequired": false}
            ]),
        )))],
        "paged_failed" => {
            let mut page_one = check_page(
                'a',
                'b',
                Some("page-2"),
                &json!([
                    {"__typename": "CheckRun", "name": "ci", "conclusion": "SUCCESS", "isRequired": false}
                ]),
            );
            let mut page_two = check_page(
                'a',
                'b',
                None,
                &json!([
                    {"__typename": "CheckRun", "name": "late", "conclusion": "FAILURE", "isRequired": false}
                ]),
            );
            for page in [&mut page_one, &mut page_two] {
                let pr = &mut page["data"]["repository"]["pullRequest"];
                pr["statusCheckRollup"]["state"] = json!("FAILURE");
                pr["mergeStateStatus"] = json!("UNSTABLE");
            }
            vec![
                Some(FixtureReply::ok(page_one)),
                Some(FixtureReply::ok(page_two)),
            ]
        }
        "unknown" => vec![Some(FixtureReply {
            status: 502,
            headers: "",
            body: json!({}),
        })],
        "rate_limited" => vec![Some(FixtureReply {
            status: 200,
            headers: "X-RateLimit-Reset: 2000000000\r\n",
            body: json!({
                "data": {"repository": null},
                "errors": [{"type": "RATE_LIMITED"}]
            }),
        })],
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn a_paced_merge_skips_when_fallback_checks_regress_after_the_account_wait() {
    let target = branches().target(PR_URL).expect("target");
    for case in [
        "pending",
        "failed",
        "paged_failed",
        "unknown",
        "rate_limited",
    ] {
        let mut responses = vec![
            Some(FixtureReply::ok(pull('a', false))),
            Some(FixtureReply::ok(initial_fallback_ready())),
            Some(FixtureReply::ok(pull('a', false))),
        ];
        responses.extend(regressed_post_pacing_replies(case));
        let (forge, calls) = scripted(responses);
        let until = paced(&forge).await;
        let mut admissions = 0_u8;
        let result = forge
            .merge_and_readback(&task_with_approval(), &target, false, |_| {
                admissions += 1;
                admitted()
            })
            .await;
        match (case, result) {
            ("pending", Ok(attempt)) => {
                assert_eq!(attempt.write, MergeWrite::Skipped);
                assert!(matches!(
                    attempt.observed,
                    Ok(Forge::Open {
                        checks: CheckState::Pending,
                        ..
                    })
                ));
            }
            ("failed" | "paged_failed", Ok(attempt)) => {
                let expected = if case == "failed" { "ci" } else { "late" };
                assert_eq!(attempt.write, MergeWrite::Skipped);
                assert!(matches!(
                    attempt.observed,
                    Ok(Forge::Open {
                        checks: CheckState::FailedRequired(ref names),
                        ..
                    }) if names == &vec![expected.to_owned()]
                ));
            }
            ("unknown", Ok(attempt)) => {
                assert_eq!(attempt.write, MergeWrite::Skipped);
                assert!(matches!(
                    attempt.observed,
                    Ok(Forge::Open {
                        checks: CheckState::Unknown,
                        ..
                    })
                ));
            }
            ("rate_limited", Err(ForgeError::Deferred { .. })) => {}
            (_, result) => panic!("{case}: {result:?}"),
        }
        assert_eq!(admissions, 0, "{case}");
        let calls = calls.join().expect("HTTP requests");
        assert!(calls[2..].iter().all(|call| call.at >= until), "{case}");
        assert!(
            calls
                .iter()
                .all(|call| !call.method_and_path.starts_with("PUT ")),
            "{case}"
        );
        if case == "paged_failed" {
            assert_eq!(
                calls[4].body.as_ref().unwrap()["variables"]["after"],
                "page-2"
            );
        }
    }
}

#[tokio::test]
async fn a_paced_merge_completes_when_revalidated_checks_remain_ready() {
    let target = branches().target(PR_URL).expect("target");
    for case in ["required_ok_optional_pending", "no_checks", "ready"] {
        let rechecked = match case {
            "required_ok_optional_pending" => {
                let mut reply = fallback_checks_reply(
                    "PENDING",
                    "UNSTABLE",
                    &json!([
                        {"__typename": "CheckRun", "name": "ci", "conclusion": "SUCCESS", "isRequired": true},
                        {"__typename": "CheckRun", "name": "preview", "conclusion": null, "isRequired": false}
                    ]),
                );
                reply["data"]["repository"]["pullRequest"]["reviewDecision"] = json!("APPROVED");
                reply
            }
            "no_checks" => {
                let mut reply = checks('a', "SUCCESS");
                reply["data"]["repository"]["pullRequest"]["statusCheckRollup"] = Value::Null;
                reply
            }
            "ready" => initial_fallback_ready(),
            _ => unreachable!(),
        };
        let responses = [
            pull('a', false),
            initial_fallback_ready(),
            pull('a', false),
            rechecked,
            json!({"merged": true, "sha": sha('f')}),
            pull('a', true),
        ]
        .into_iter()
        .map(|body| Some(FixtureReply::ok(body)))
        .collect();
        let (forge, calls) = scripted(responses);
        let until = paced(&forge).await;
        let mut admissions = 0_u8;
        let attempt = forge
            .merge_and_readback(&task_with_approval(), &target, false, |_| {
                admissions += 1;
                admitted()
            })
            .await
            .expect("ready merge completes");
        assert_eq!(
            attempt.write,
            MergeWrite::Merged { commit: sha('f') },
            "{case}"
        );
        assert!(
            matches!(attempt.observed, Ok(Forge::Merged { .. })),
            "{case}"
        );
        assert_eq!(admissions, 1, "{case}");
        let calls = calls.join().expect("HTTP requests");
        assert!(calls[2..].iter().all(|call| call.at >= until), "{case}");
        assert!(calls[4].method_and_path.starts_with("PUT "), "{case}");
    }
}

#[tokio::test]
async fn a_paced_merge_serializes_post_pacing_checks_and_put_in_one_account_turn() {
    let target = branches().target(PR_URL).expect("target");
    let page_one = check_page(
        'a',
        'b',
        Some("p2"),
        &json!([
            {"__typename": "CheckRun", "name": "a", "conclusion": "SUCCESS", "isRequired": false}
        ]),
    );
    let page_two = check_page(
        'a',
        'b',
        None,
        &json!([
            {"__typename": "CheckRun", "name": "b", "conclusion": "SUCCESS", "isRequired": false}
        ]),
    );
    let responses = [
        pull('a', false),
        checks('a', "SUCCESS"),
        pull('a', false),
        page_one,
        page_two,
        json!({"merged": true, "sha": sha('f')}),
        json!({"name": "main", "commit": {"sha": sha('b')}}),
        pull('a', true),
    ]
    .into_iter()
    .map(|body| Some(FixtureReply::ok(body)))
    .collect();
    let (forge, calls) = scripted(responses);
    let until = paced(&forge).await;
    let task = task_with_approval();
    let merge = forge.merge_and_readback(&task, &target, false, |_| {
        assert!(std::time::Instant::now() >= until);
        admitted()
    });
    let concurrent = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        forge.branch_head(&target.branches, "main").await
    };
    let (attempt, tip) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(merge, concurrent)
    })
    .await
    .expect("no deadlock");
    assert_eq!(
        attempt.expect("merge").write,
        MergeWrite::Merged { commit: sha('f') }
    );
    assert_eq!(tip.expect("branch head"), sha('b'));
    let calls = calls.join().expect("HTTP requests");
    let turn = calls[2..6]
        .iter()
        .map(|call| call.method_and_path.as_str())
        .collect::<Vec<_>>();
    assert!(turn[0].starts_with(&format!("GET {PR_PATH} ")));
    assert!(turn[1].starts_with("POST /graphql "));
    assert!(turn[2].starts_with("POST /graphql "));
    assert!(turn[3].starts_with(&format!("PUT {PR_PATH}/merge ")));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "table-driven coverage of five pre-start check classification cases"
)]
async fn pre_start_cancelled_required_checks_are_classified_distinctly_from_real_failures() {
    let target = branches().target(PR_URL).expect("target");
    let pre_start = |name: &str, required: bool, run_id: u64, run_attempt: u64| {
        json!({
            "__typename": "CheckRun",
            "name": name,
            "conclusion": "CANCELLED",
            "isRequired": required,
            "steps": { "totalCount": 0 },
            "checkSuite": {
                "workflowRun": { "databaseId": run_id, "runAttempt": run_attempt }
            }
        })
    };
    let cancelled_after_start = json!({
        "__typename": "CheckRun",
        "name": "macOS (arm64)",
        "conclusion": "CANCELLED",
        "isRequired": true,
        "steps": { "totalCount": 2 },
        "checkSuite": {
            "workflowRun": { "databaseId": 9_000_000_001_u64, "runAttempt": 1 }
        }
    });
    let passing = json!({
        "__typename": "CheckRun",
        "name": "Linux",
        "conclusion": "SUCCESS",
        "isRequired": true,
        "steps": { "totalCount": 5 },
        "checkSuite": {
            "workflowRun": { "databaseId": 9_000_000_001_u64, "runAttempt": 1 }
        }
    });
    let failing = json!({
        "__typename": "CheckRun",
        "name": "Linux",
        "conclusion": "FAILURE",
        "isRequired": true,
        "steps": { "totalCount": 5 },
        "checkSuite": {
            "workflowRun": { "databaseId": 9_000_000_001_u64, "runAttempt": 1 }
        }
    });
    let optional_pending_same_run = json!({
        "__typename": "CheckRun",
        "name": "optional-bench",
        "conclusion": null,
        "isRequired": false,
        "steps": { "totalCount": 1 },
        "checkSuite": {
            "workflowRun": { "databaseId": 9_000_000_001_u64, "runAttempt": 1 }
        }
    });

    let cases = [
        (
            "required pre-start cancelled with all other required checks passing",
            "BLOCKED",
            "FAILURE",
            vec![
                passing.clone(),
                pre_start("macOS (arm64)", true, 9_000_000_001, 1),
            ],
            CheckState::PreStartCancelled(Box::new(nucleus_core::PreStartCancelled {
                runner_shortage: None,
                checks: vec!["macOS (arm64)".into()],
                workflow_runs: vec![nucleus_core::WorkflowRunRef {
                    run_id: 9_000_000_001,
                    run_attempt: 1,
                }],
            })),
        ),
        (
            "cancelled after steps ran is a real failure",
            "BLOCKED",
            "FAILURE",
            vec![passing.clone(), cancelled_after_start],
            CheckState::FailedRequired(vec!["macOS (arm64)".into()]),
        ),
        (
            "pre-start cancelled alongside a real required failure wakes worker",
            "BLOCKED",
            "FAILURE",
            vec![failing, pre_start("macOS (arm64)", true, 9_000_000_001, 1)],
            CheckState::FailedRequired(vec!["Linux".into(), "macOS (arm64)".into()]),
        ),
        (
            "pre-start cancelled while another job in the same workflow run is still pending waits",
            "BLOCKED",
            "PENDING",
            vec![
                passing.clone(),
                pre_start("macOS (arm64)", true, 9_000_000_001, 1),
                optional_pending_same_run,
            ],
            CheckState::Pending,
        ),
        (
            "optional pre-start cancelled check does not block merge",
            "UNSTABLE",
            "FAILURE",
            vec![
                passing,
                pre_start("optional-macos", false, 9_000_000_002, 1),
            ],
            CheckState::Ready,
        ),
    ];

    for (label, merge_state, rollup_state, nodes, expected) in cases {
        let mut graph = checks('a', rollup_state);
        let pr = &mut graph["data"]["repository"]["pullRequest"];
        pr["mergeStateStatus"] = json!(merge_state);
        pr["statusCheckRollup"]["contexts"]["nodes"] = json!(nodes);
        let (forge, _) = scripted(vec![
            Some(FixtureReply::ok(pull('a', false))),
            Some(FixtureReply::ok(graph)),
        ]);
        let observed = forge.observe_for_merge(&target).await.expect(label);
        assert_eq!(
            observed,
            Forge::Open {
                pr: PullRequest {
                    url: PR_URL.into(),
                    head: sha('a'),
                },
                checks: expected,
            },
            "{label}"
        );
    }
}

#[tokio::test]
async fn rerun_failed_jobs_posts_to_actions_endpoint_and_classifies_outcomes() {
    let target = branches().target(PR_URL).expect("target");
    let run_id = 47_837_171_931_u64;
    let (forge, calls) = scripted(vec![
        Some(FixtureReply {
            status: 201,
            headers: "",
            body: json!({}),
        }),
        Some(FixtureReply {
            status: 403,
            headers: "",
            body: json!({"message": "Resource not accessible by integration"}),
        }),
        Some(FixtureReply {
            status: 500,
            headers: "",
            body: json!({"message": "oops"}),
        }),
    ]);

    assert_eq!(
        forge.rerun_failed_jobs(&target, run_id, admitted).await,
        RerunWrite::Queued
    );
    assert_eq!(
        forge.rerun_failed_jobs(&target, run_id, admitted).await,
        RerunWrite::Refused {
            status: StatusCode::FORBIDDEN
        }
    );
    assert_eq!(
        forge.rerun_failed_jobs(&target, run_id, admitted).await,
        RerunWrite::Unknown
    );
    assert_eq!(
        forge
            .rerun_failed_jobs(&target, run_id, || std::future::ready(false))
            .await,
        RerunWrite::Withheld
    );

    let calls = calls.join().expect("HTTP requests");
    assert_eq!(calls.len(), 3);
    for call in &calls {
        assert!(
            call.method_and_path.starts_with(&format!(
                "POST /repos/example/fixture/actions/runs/{run_id}/rerun-failed-jobs "
            )),
            "unexpected path: {}",
            call.method_and_path
        );
    }
}

#[tokio::test]
async fn observe_fix_pull_classifies_open_merged_closed_and_rejects_foreign_urls() {
    let fix_url = "https://github.com/example/fixture/pull/723";
    let mut open = pull('a', false);
    open["number"] = json!(723);
    open["html_url"] = json!(fix_url);
    let mut merged = pull('a', true);
    merged["number"] = json!(723);
    merged["html_url"] = json!(fix_url);
    let mut closed = pull('a', false);
    closed["number"] = json!(723);
    closed["html_url"] = json!(fix_url);
    closed["state"] = json!("closed");
    let (forge, calls) = scripted(vec![
        Some(FixtureReply::ok(open)),
        Some(FixtureReply::ok(merged)),
        Some(FixtureReply::ok(closed)),
    ]);
    assert_eq!(
        forge
            .observe_fix_pull("example/fixture", fix_url)
            .await
            .expect("open"),
        FixPullState::Open
    );
    assert_eq!(
        forge
            .observe_fix_pull("example/fixture", fix_url)
            .await
            .expect("merged"),
        FixPullState::Merged
    );
    assert_eq!(
        forge
            .observe_fix_pull("example/fixture", fix_url)
            .await
            .expect("closed"),
        FixPullState::Closed
    );
    assert!(matches!(
        forge
            .observe_fix_pull("example/fixture", "https://github.com/other/repo/pull/723")
            .await,
        Err(ForgeError::Identity)
    ));
    let target = branches().target(fix_url).expect("target");
    assert_eq!(target.canonical_url(), fix_url);
    assert_eq!(calls.join().expect("HTTP requests").len(), 3);
}
