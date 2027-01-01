use std::sync::Mutex;

use nucleus_core::{CallbackCredential, Head, Observation, Role, Workspace};
use nucleus_hosts::Binding;

use super::{
    planning::put_as,
    projects::{NoticeFixture, NoticeReply},
    *,
};
use crate::tests::{archive_snapshot_reply, archived_checkout_rows, git, native_fixture};

pub(super) const TASK: &str = "report-cutover";
const PROJECT: &str = "fixture-product";
const HOST_PROJECT: &str = "local-fixture";
const WORKER: &str = "worker-report";
const PLANNER: &str = "planner-report";
const BRIEF: &str = "---\ntitle: Milestone QA\nqueue:\n  complexity: low\n  lanes: [qa, notes]\n  reportOnly: true\n  reportLane: qa\n---\nQualify the pinned commit.";

#[tokio::test]
async fn planner_reads_delivered_reports_and_the_exact_lane_version() {
    for lane_backed in [false, true] {
        let fixture = ReportFixture::new().await;
        if lane_backed {
            fixture.admit().await;
        } else {
            let brief =
                "---\nqueue:\n  complexity: low\n  reportOnly: true\n---\nAudit the fixture.";
            assert_eq!(
                post_as(
                    &fixture.api,
                    &format!("/v1/planning/{PROJECT}/tasks"),
                    &BOARD_KEY,
                    &json!({"id": TASK, "brief": brief})
                )
                .await
                .status(),
                StatusCode::CREATED
            );
        }
        let turn = fixture.reserve().await;
        let summary = format!("First line\n{}", "long report body ".repeat(500));
        let mut delivery = json!({"headline":"Audit complete", "summary":summary});
        if lane_backed {
            let saved = fixture.write(&turn, 1, "delivered lane document").await;
            delivery["artifact"] = saved["artifact"].clone();
            delivery["head"] = json!(fixture.head);
        }
        fixture
            .report(&turn, &json!({"report_ready": delivery}))
            .await;
        if lane_backed {
            let ready = fixture.settle(&turn).await;
            fixture.observe_worker(&fixture.idle_worker());
            assert_eq!(fixture.command(json!({"done":{"version":ready.version,"artifact":delivery["artifact"],"reason":"accepted"}})).await.status(), StatusCode::OK);
            for version in 2..27 {
                fixture.planner_write("later lane document", version).await;
            }
            nucleus_store::Store::compact_planning_history(
                fixture.service.storage.database(),
                i64::MAX,
                u64::MAX,
            )
            .unwrap();
        }
        let response = fixture
            .api
            .clone()
            .oneshot(
                Request::get(format!("/v1/tasks/{TASK}/report"))
                    .header("host", LOCAL_HOST)
                    .header(
                        "authorization",
                        format!("Bearer {}", hex::encode(PLANNER_KEY)),
                    )
                    .header("x-nucleus-t3-caller", PLANNER)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let result = json_body(response).await;
        assert_eq!(result["delivery"]["summary"], summary);
        if lane_backed {
            assert_eq!(result["lane"]["document"], "delivered lane document");
            assert_eq!(result["lane"]["version"], 2);
        } else {
            assert!(result["lane"].is_null());
        }
    }
}

#[tokio::test]
async fn board_and_worker_lane_edits_both_refresh_paired_planning() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let assets = tempfile::tempdir().unwrap();
    std::fs::write(assets.path().join("index.html"), "").unwrap();
    std::fs::write(assets.path().join("app.js"), "").unwrap();
    let api = router_with_board(
        Arc::clone(&fixture.service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
        assets.path(),
    )
    .unwrap();
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let cookie = Some(cookie.as_str());
    let mut events = browser_request(&api, Method::GET, "/api/engine/events", cookie, None)
        .await
        .into_body()
        .into_data_stream();
    assert_event(&mut events, &["event: refresh"]).await;
    let settings = fixture.service.settings_changes.subscribe();

    let lane = format!("/api/engine/planning/{PROJECT}/lanes/qa");
    let edit = json!({
        "version": 1, "title": "qa", "aim": "qualification", "document": "board edit",
    });
    let saved = browser_request(&api, Method::PUT, &lane, cookie, Some(&edit)).await;
    assert_eq!(saved.status(), StatusCode::OK);
    assert_event(&mut events, &["event: planning"]).await;

    let saved = fixture.write(&turn, 2, "worker edit").await;
    assert_eq!(saved["version"], 3);
    assert_event(&mut events, &["event: planning"]).await;
    assert!(!settings.has_changed().unwrap());

    let plan = format!("/api/engine/planning/{PROJECT}/plan");
    let projection = json_body(browser_request(&api, Method::GET, &plan, cookie, None).await).await;
    let written = projection["documents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|document| document["key"] == "qa")
        .unwrap();
    assert_eq!(written["document"], "worker edit");
}

#[tokio::test]
async fn report_only_admission_refuses_hidden_tracked_edits() {
    let fixture = ReportFixture::new().await;
    let repo = &fixture.service.fixture().checkout;
    let tracked = repo.join("input");
    std::fs::write(&tracked, "published").unwrap();
    git(repo, &["add", "input"]);
    crate::tests::create_fixture_commit(repo, "publish input");
    let head: Head = git(repo, &["rev-parse", "HEAD"]).parse().unwrap();
    *fixture.published.lock().unwrap() = Some(head.clone());
    let route = format!("/v1/planning/{PROJECT}/tasks");
    let request = json!({"brief":BRIEF, "planningCommit":head});
    for (hide, show) in [
        ("--assume-unchanged", "--no-assume-unchanged"),
        ("--skip-worktree", "--no-skip-worktree"),
    ] {
        git(repo, &["update-index", hide, "input"]);
        std::fs::write(&tracked, "local draft").unwrap();
        assert!(git(repo, &["status", "--porcelain"]).is_empty());
        let response = post_as(&fixture.api, &route, &BOARD_KEY, &request).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            json_body(response).await["error"]
                .as_str()
                .unwrap()
                .contains("clean, published")
        );
        git(repo, &["update-index", show, "input"]);
        std::fs::write(&tracked, "published").unwrap();
    }
    assert_eq!(
        post_as(&fixture.api, &route, &BOARD_KEY, &request)
            .await
            .status(),
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn report_only_admits_an_attached_lane_and_proves_the_planning_pin() {
    let fixture = ReportFixture::new().await;
    let tasks = format!("/v1/planning/{PROJECT}/tasks");
    for (brief, refusal) in [
        (BRIEF.replace("  reportLane: qa\n", ""), "multiple lanes"),
        (
            BRIEF.replace("  reportLane: qa", "  reportLane: elsewhere"),
            "not in the task's project",
        ),
        (
            BRIEF.replace("  reportOnly: true\n", "  reportOnly: false\n"),
            "requires queue.reportOnly: true",
        ),
        (
            BRIEF.replace("  reportLane: qa", "  reportLane: qa\n  interactive: true"),
            "queue.interactive",
        ),
    ] {
        let response = post_as(&fixture.api, &tasks, &BOARD_KEY, &json!({"brief":brief})).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{refusal}");
        assert!(
            json_body(response).await["error"]
                .as_str()
                .expect("refusal")
                .contains(refusal)
        );
    }
    let response = post_as(
        &fixture.api,
        &tasks,
        &BOARD_KEY,
        &json!({
            "brief": BRIEF, "planningCommit":"a".repeat(40),
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(response).await["error"]
            .as_str()
            .expect("pin refusal")
            .contains("changed")
    );
    fixture.admit().await;

    let item = json_body(post_as(&fixture.api, &format!("/v1/planning/{PROJECT}/items"), &BOARD_KEY, &json!({
        "kind":"lead","title":"Promoted report","body": BRIEF.replace("  lanes: [qa, notes]\n", "").replace("  reportLane: qa\n", ""),
        "lanes":["qa"],
    })).await).await;
    let id = item["id"].as_str().expect("lead ID");
    let response = post_as(
        &fixture.api,
        &format!("/v1/planning/{PROJECT}/items/{id}/promote"),
        &BOARD_KEY,
        &json!({}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let admitted = json_body(response).await;
    let task = admitted["identity"]["id"].as_str().expect("promoted task");
    assert_eq!(
        fixture
            .service
            .task(task)
            .await
            .expect("promoted")
            .task
            .report_task()
            .expect("report")
            .lane
            .as_deref(),
        Some("qa")
    );
}

#[tokio::test]
async fn text_report_finishes_on_callback_and_sends_one_notice_to_its_origin() {
    let fixture = ReportFixture::new().await;
    let brief = "---\nqueue:\n  complexity: low\n  reportOnly: true\n  notifyOriginOnCloseout: false\n---\nAudit the fixture.";
    let response = fixture
        .api
        .clone()
        .oneshot(
            Request::post(format!("/v1/planning/{PROJECT}/tasks"))
                .header("host", LOCAL_HOST)
                .header("content-type", "application/json")
                .header(
                    "authorization",
                    format!("Bearer {}", hex::encode(PLANNER_KEY)),
                )
                .header("x-nucleus-t3-caller", PLANNER)
                .body(Body::from(json!({"id": TASK, "brief": brief}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let turn = fixture.reserve().await;
    assert_eq!(
        get_as(&fixture.api, &turn.lane("qa"), turn.key())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let findings = json!({"report_ready": {
        "headline": "Audit complete",
        "summary": "Two follow-ups remain.\n\nNeither requires changing this repository.",
    }});
    let wrong_key = post_as(&fixture.api, &turn.callback(), &BOARD_KEY, &findings).await;
    assert_eq!(wrong_key.status(), StatusCode::UNAUTHORIZED);
    let artifact = fixture
        .service
        .state
        .lock()
        .await
        .store
        .lane(PROJECT, "qa")
        .unwrap()
        .unwrap()
        .artifact();
    let wrong_shape = post_as(
        &fixture.api,
        &turn.callback(),
        turn.key(),
        &ReportTurn::report(&json!(artifact), &fixture.head),
    )
    .await;
    assert_eq!(wrong_shape.status(), StatusCode::BAD_REQUEST);
    fixture.report(&turn, &findings).await;
    let done = fixture.service.task(TASK).await.unwrap();
    assert_eq!(done.task.phase(), Phase::Done);
    assert!(done.task.run().is_none());
    let detail =
        json_body(get_as(&fixture.api, &format!("/v1/tasks/{TASK}"), &BOARD_KEY).await).await;
    assert_eq!(
        detail["report"]["delivery"]["summary"],
        findings["report_ready"]["summary"]
    );
    assert!(detail["report"]["delivery"].get("artifact").is_none());
    fixture.report(&turn, &findings).await;
    assert_eq!(fixture.service.task(TASK).await.unwrap(), done);

    fixture.observe_archived(&done.task);
    fixture.service.host.wait_for_requests().await;
    assert_eq!(fixture.notice_pass().await.unwrap(), Action::Nothing);
    fixture.service.notify_completion(&done).await.unwrap();
    assert!(!fixture.checkout.exists());
    {
        let notices = fixture.notices.lock().unwrap();
        let [notice] = notices.sends.as_slice() else {
            panic!("expected one report notice")
        };
        assert_eq!(notice["threadId"], PLANNER);
        assert_eq!(notice["dispatchMode"]["type"], "queue_after_active");
        let reference = done.reference();
        let text = notice["text"].as_str().unwrap();
        assert!(text.contains(reference.as_ref()));
        assert!(text.contains("Audit complete"));
        assert!(text.contains(&format!("nucleus report.get {reference}")));
        assert!(!text.contains(findings["report_ready"]["summary"].as_str().unwrap()));
    }

    let stored = planner_report(&fixture).await;
    assert_eq!(
        stored["delivery"]["summary"],
        findings["report_ready"]["summary"]
    );
}

#[tokio::test]
async fn text_report_on_implementation_task_explains_the_required_pr_or_closeout() {
    let fixture = ReportFixture::new().await;
    fixture.admit_ordinary().await;
    let turn = fixture.reserve().await;
    let response = post_as(
        &fixture.api,
        &turn.callback(),
        turn.key(),
        &json!({"report_ready": {
            "headline": "Audit complete",
            "summary": "No repository changes are needed."
        }}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(response).await["error"],
        "this task is implementation work (no queue.reportOnly); open a PR, or ask the planner to finish it with done"
    );
    let row = fixture
        .service
        .task(TASK)
        .await
        .expect("task remains active");
    assert_eq!(row.task.phase(), Phase::Working);
    assert!(
        row.task
            .run()
            .expect("worker run remains current")
            .report()
            .is_none()
    );
}

#[tokio::test]
async fn done_refuses_open_pr_unmerged_branch_and_running_role() {
    let fixture = ReportFixture::new().await;
    fixture.admit_ordinary().await;
    let original = fixture.service.task(TASK).await.unwrap();
    let command = json!({"done":{"reason":"Audit complete"}});
    assert_eq!(fixture.done_preflight().await.as_deref(), Some("pending"));
    fixture.open_pr.store(true, Ordering::Relaxed);
    assert_eq!(fixture.done_preflight().await.as_deref(), Some("pending"));
    assert_done_refusal(fixture.command(command.clone()).await, "open pull request").await;
    fixture.open_pr.store(false, Ordering::Relaxed);
    *fixture.task_branch.lock().unwrap() = Some("a".repeat(40).parse().unwrap());
    assert_eq!(fixture.done_preflight().await.as_deref(), Some("pending"));
    assert_done_refusal(
        fixture.command(command.clone()).await,
        "commits outside its base",
    )
    .await;
    assert_eq!(fixture.service.task(TASK).await.unwrap(), original);
    *fixture.task_branch.lock().unwrap() = None;
    fixture.reserve().await;
    assert_eq!(fixture.done_preflight().await, None);
    assert_done_refusal(fixture.command(command).await, "role has not settled").await;
}

#[tokio::test]
async fn board_next_returns_local_controls_while_done_waits_for_github() {
    let fixture = ReportFixture::new().await;
    fixture.admit_ordinary().await;
    let original = fixture.service.task(TASK).await.unwrap();
    let assets = fixture.home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let api = router_with_board(
        Arc::clone(&fixture.service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
        &assets,
    )
    .unwrap();
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let path = format!("/api/engine/tasks/{TASK}");
    let commands = format!("{path}/commands");
    let done = json!({"done":{"reason":"Audit complete"}});
    fixture.open_pr.store(true, Ordering::Relaxed);

    let refused = fixture
        .pr_gate
        .race(
            browser_request(&api, Method::POST, &commands, Some(&cookie), Some(&done)),
            async {
                let detail = read_paired_task(&api, &path, &cookie).await;
                let next = read_paired_task(&api, &format!("{path}/next"), &cookie).await;
                assert_eq!(detail["version"], original.version);
                assert_eq!(next["version"], detail["version"]);
                expect_command(&next, "done", None, "pending");
                expect_command(&next, "hold", None, "ready");
                expect_command(&next, "cancel", None, "ready");
                assert_eq!(fixture.pr_reads.load(Ordering::Relaxed), 1);
            },
        )
        .await;
    assert_done_refusal(refused, "open pull request").await;
    assert_eq!(fixture.service.task(TASK).await.unwrap(), original);
}

// The real `/next` answer for a report-only task at report_ready: the
// acceptance command and the controls the engine marks unavailable. The board
// parser reads this fixture (test/rust-wire-fixtures.test.ts). Set
// NUCLEUS_UPDATE_WIRE_FIXTURES=1 when deliberately accepting a wire change.
#[tokio::test]
async fn board_next_wire_fixture_matches_a_report_ready_task() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let written = fixture.write(&turn, 1, "slice 1").await;
    let report = ReportTurn::report(&written["artifact"], &fixture.head);
    assert_eq!(
        post_json(&fixture.api, &turn.callback(), turn.key(), &report).await,
        StatusCode::NO_CONTENT
    );
    let ready = fixture.settle(&turn).await;
    assert_eq!(ready.task.phase(), Phase::ReportReady);

    let response = get_as(&fixture.api, &format!("/v1/tasks/{TASK}/next"), &BOARD_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut actual = json_body(response).await;
    assert_eq!(actual["phase"], "report_ready");
    let commands = actual["commands"].as_array().expect("commands");
    assert!(
        commands.iter().any(|command| command["name"] == "done"),
        "a delivered report offers acceptance"
    );
    assert!(
        commands
            .iter()
            .any(|command| command["preflight"] == "unavailable"),
        "the fixture carries an unavailable command"
    );
    // The settle time is the wall clock when the report landed, so the fixture
    // pins its presence and shape rather than its value.
    if !actual["stateSinceMs"].is_null() {
        assert!(
            actual["stateSinceMs"].is_u64(),
            "stateSinceMs is a timestamp"
        );
        actual["stateSinceMs"] = json!(0);
    }
    let path = crate_manifest_dir().join("../../../test/fixtures/rust-next.json");
    if std::env::var_os("NUCLEUS_UPDATE_WIRE_FIXTURES").is_some() {
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
        )
        .expect("write fixture");
    }
    let expected: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture JSON");
    assert_eq!(
        actual, expected,
        "rust-next.json drifted; regenerate and review the fixture"
    );
}

#[tokio::test]
async fn done_discards_forge_evidence_after_a_task_or_project_change() {
    let fixture = ReportFixture::new().await;
    fixture.admit_ordinary().await;
    let done = json!({"done":{"reason":"Audit complete"}});
    let stale = fixture
        .pr_gate
        .race(fixture.command(done.clone()), async {
            assert_eq!(
                fixture
                    .command(json!({"hold":"Check another slice"}))
                    .await
                    .status(),
                StatusCode::OK
            );
        })
        .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(
        fixture.command(json!("release")).await.status(),
        StatusCode::OK
    );
    let original = fixture.service.task(TASK).await.unwrap();

    fixture.archive_project(true).await;
    let stale = fixture
        .pr_gate
        .race(
            fixture.command(done.clone()),
            fixture.archive_project(false),
        )
        .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(fixture.service.task(TASK).await.unwrap(), original);
    assert_eq!(fixture.command(done).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn done_records_reason_actor_and_last_worker_summary_and_retires_checkout() {
    let fixture = ReportFixture::new().await;
    fixture.admit_ordinary().await;
    let turn = fixture.reserve().await;
    let summary = "The follow-up audit found no code changes.\n\nThe old draft was closed.";
    fixture.report_closed_work(&turn, Some(summary)).await;
    let mut worker = fixture.idle_worker();
    worker["activeRunId"] = json!("native-run");
    fixture.observe_worker(&worker);
    let command = json!({"done":{"reason":" Audit accepted "}});
    assert_eq!(fixture.done_preflight().await, None);
    assert_done_refusal(
        fixture.command(command.clone()).await,
        "role has not settled",
    )
    .await;
    worker["activeRunId"] = Value::Null;
    worker["pendingBackgroundTasks"] = json!([]);
    fixture.observe_worker(&worker);
    assert_eq!(fixture.done_preflight().await.as_deref(), Some("pending"));
    let response = fixture.command(command).await;
    assert_eq!(response.status(), StatusCode::OK);
    let done = fixture.service.task(TASK).await.unwrap();
    assert_eq!(done.task.phase(), Phase::Done);
    let detail = fixture.done_audit().await;
    assert_eq!(detail["reason"], "Audit accepted");
    assert_eq!(
        detail["authority"],
        json!(Authority::Operator {
            actor: "operator".into()
        })
    );
    assert_eq!(detail["workerSummary"], summary);
    fixture.observe_archived(&done.task);
    assert_eq!(
        fixture.service.archive_done(&done).await.unwrap(),
        Action::Nothing
    );
    assert!(!fixture.checkout.exists());
}

#[tokio::test]
async fn done_omits_an_earlier_summary_when_the_latest_work_report_has_none() {
    let fixture = ReportFixture::new().await;
    fixture.admit_ordinary().await;
    let first = fixture.reserve().await;
    fixture
        .report_closed_work(&first, Some("First audit findings."))
        .await;

    let latest = fixture.revise("Recheck the findings").await;
    fixture.report_closed_work(&latest, None).await;
    let mut worker = fixture.idle_worker();
    worker["pendingBackgroundTasks"] = json!([]);
    fixture.observe_worker(&worker);
    assert_eq!(
        fixture
            .command(json!({"done":{"reason":"Recheck complete"}}))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        fixture.done_audit().await.get("workerSummary"),
        Some(&Value::Null)
    );
}

async fn assert_done_refusal(response: Response, expected: &str) {
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let detail = json_body(response).await;
    assert!(
        detail["error"].as_str().unwrap().contains(expected),
        "{detail}"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise one durable lifecycle across its real HTTP boundaries"
)]
async fn report_only_ticket_revision_and_historical_owner_acceptance() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let lane = turn.lane("qa");
    for refused in [
        turn.lane("notes"),
        lane.replace(PROJECT, "wrong-project"),
        lane.replace(TASK, "unknown-task"),
        lane.replace(&turn.instance, "other-run"),
        format!("/v1/tasks/{TASK}"),
    ] {
        assert_eq!(
            get_as(&fixture.api, &refused, turn.key()).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        get_as(&fixture.api, &lane, &BOARD_KEY).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        put_as(
            &fixture.api,
            &format!("/v1/planning/{PROJECT}/lanes/qa"),
            turn.key(),
            &json!({
                "version": 1, "title": "spoof", "aim": "spoof", "document": "spoof",
            })
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        put_as(
            &fixture.api,
            &turn.lane("notes"),
            turn.key(),
            &json!({
                "version": 1, "document": "foreign write",
            })
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        put_as(
            &fixture.api,
            &lane,
            turn.key(),
            &json!({
                "version": 1, "document": "metadata write", "title": "forged",
            })
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    let initial = json_body(get_as(&fixture.api, &lane, turn.key()).await).await;
    assert_eq!(initial["version"], 1);
    let first = fixture.write(&turn, 1, "slice 1").await;
    let latest = fixture.write(&turn, 2, "slice 1 and 2").await;
    assert_eq!(latest["version"], 3);
    assert_eq!(latest["title"], "qa");
    let stale_put = put_as(
        &fixture.api,
        &lane,
        turn.key(),
        &json!({"version":1,"document":"lost"}),
    )
    .await;
    assert_eq!(stale_put.status(), StatusCode::CONFLICT);
    let stale = ReportTurn::report(&first["artifact"], &fixture.head);
    let refused = post_as(&fixture.api, &turn.callback(), turn.key(), &stale).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(refused).await["error"]
            .as_str()
            .expect("stale refusal")
            .contains("latest v3")
    );
    let mut wrong_digest = latest["artifact"].clone();
    wrong_digest["digest"] = json!("0".repeat(64));
    let refused = post_as(
        &fixture.api,
        &turn.callback(),
        turn.key(),
        &ReportTurn::report(&wrong_digest, &fixture.head),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(refused).await["error"]
            .as_str()
            .expect("digest refusal")
            .contains(
                latest["artifact"]["digest"]
                    .as_str()
                    .expect("latest digest")
            )
    );

    let report = ReportTurn::report(&latest["artifact"], &fixture.head);
    assert_eq!(
        post_json(&fixture.api, &turn.callback(), turn.key(), &report).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_as(&fixture.api, &lane, turn.key()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let ready = fixture.settle(&turn).await;
    assert_eq!(ready.task.phase(), Phase::ReportReady);
    assert_eq!(ready.task.threads().get(Role::Worker), Some(WORKER));
    assert_eq!(ready.task.threads().get(Role::Reviewer), None);
    assert!(ready.task.question().is_none());
    assert_eq!(
        post_json(&fixture.api, &turn.callback(), turn.key(), &report).await,
        StatusCode::NO_CONTENT
    );
    let detail =
        json_body(get_as(&fixture.api, &format!("/v1/tasks/{TASK}"), &BOARD_KEY).await).await;
    assert_eq!(detail["report"]["delivery"]["artifact"], latest["artifact"]);
    assert!(detail["report"].get("receipts").is_none());

    assert_eq!(
        fixture.command(json!({"move":"done"})).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        fixture
            .command(json!({"move_work":{"instruction":"Re-run the missing slice"}}))
            .await
            .status(),
        StatusCode::OK
    );
    let revising = fixture.service.task(TASK).await.expect("working");
    assert_eq!(revising.task.phase(), Phase::Working);
    assert!(
        revising
            .task
            .report_task()
            .expect("report")
            .delivery
            .is_none()
    );
    assert_eq!(
        revising
            .task
            .report_task()
            .expect("report")
            .instruction
            .as_deref(),
        Some("Re-run the missing slice")
    );
    let revision = fixture.reserve().await;
    assert_ne!(revision.instance, turn.instance);
    assert_eq!(
        get_as(&fixture.api, &lane, turn.key()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let amended = fixture.write(&revision, 3, "revised qualification").await;
    let amended_artifact = &amended["artifact"];
    let report = ReportTurn::report(amended_artifact, &fixture.head);
    assert_eq!(
        post_json(&fixture.api, &revision.callback(), revision.key(), &report).await,
        StatusCode::NO_CONTENT
    );
    let ready = fixture.settle(&revision).await;
    fixture.planner_write("later unrelated lane edit", 4).await;

    let complete = |version, artifact: &Value| {
        json!({"done":{
            "version":version, "artifact":artifact, "reason":"Qualification reviewed",
        }})
    };
    assert_eq!(
        fixture
            .command(complete(ready.version, &latest["artifact"]))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        fixture
            .command(complete(ready.version - 1, amended_artifact))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    fixture.open_pr.store(true, Ordering::Relaxed);
    assert_eq!(
        fixture
            .command(complete(ready.version, amended_artifact))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    fixture.open_pr.store(false, Ordering::Relaxed);
    let mut worker = fixture.idle_worker();
    worker["pendingRuntimeRequest"] = json!({"kind":"permission"});
    fixture.observe_worker(&worker);
    assert_eq!(
        fixture
            .command(complete(ready.version, amended_artifact))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    worker["pendingRuntimeRequest"] = Value::Null;
    let mut unknown = worker.clone();
    unknown.as_object_mut().unwrap().remove("activeRunId");
    fixture.observe_worker(&unknown);
    let refused = fixture
        .command(complete(ready.version, amended_artifact))
        .await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(refused).await["error"]
            .as_str()
            .unwrap()
            .contains("turn or input state is unknown")
    );
    // The idle worker has no pendingBackgroundTasks field.
    fixture.observe_worker(&worker);
    let accept = complete(ready.version, amended_artifact);
    let done = fixture.command(accept.clone()).await;
    assert_eq!(done.status(), StatusCode::OK);
    assert_eq!(json_body(done).await["phase"], "done");
    assert_eq!(fixture.command(accept).await.status(), StatusCode::OK);
    assert!(
        fixture
            .service
            .task(TASK)
            .await
            .expect("done")
            .task
            .pull_request()
            .is_none()
    );
}

#[tokio::test]
async fn blocked_text_failure_projects_return_to_work_through_the_real_command_path() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    // The real worker report wire shape for a text-only failure: a blocked
    // outcome with a summary and no artifact.
    fixture
        .report(
            &turn,
            &json!({"blocked": {"summary": "The scan could not finish."}}),
        )
        .await;
    let prior = fixture.service.task(TASK).await.expect("reported");
    let observation = Observation {
        host: Observed::Known(Host::Current {
            instance: turn.instance.clone(),
            state: RunState::Ended,
        }),
        forge: Observed::Unknown,
        workspace: Observed::Known(Workspace::Clean(fixture.head.clone())),
    };
    let action = nucleus_core::decide(&prior.task, &observation);
    assert_eq!(action, Action::Advance(Phase::Blocked));
    fixture
        .service
        .apply(&prior, &observation, action)
        .await
        .expect("settle blocked report");
    let blocked = fixture.service.task(TASK).await.expect("blocked");
    assert_eq!(blocked.task.phase(), Phase::Blocked);
    let report = blocked.task.report_task().expect("report task");
    assert!(
        report.delivery.is_none(),
        "text-only failure has no artifact"
    );
    assert_eq!(
        report.failure.as_deref(),
        Some("The scan could not finish.")
    );

    // The engine's own `next` projection offers Return to work and no Complete.
    let next =
        json_body(get_as(&fixture.api, &format!("/v1/tasks/{TASK}/next"), &BOARD_KEY).await).await;
    let names: Vec<&str> = next["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(
        names.contains(&"move_work"),
        "next projects move_work: {names:?}"
    );
    assert!(
        !names.contains(&"done"),
        "next offers no Complete without an artifact: {names:?}"
    );

    // Return travels the real command path and lands in stored state.
    assert_eq!(
        fixture
            .command(json!({"move_work": {"instruction": "Finish the scan."}}))
            .await
            .status(),
        StatusCode::OK
    );
    let working = fixture.service.task(TASK).await.expect("returned");
    assert_eq!(working.task.phase(), Phase::Working);
    let report = working.task.report_task().expect("report task");
    assert_eq!(report.instruction.as_deref(), Some("Finish the scan."));
    assert!(report.delivery.is_none());
}

#[tokio::test]
async fn report_completion_frees_the_task_while_github_checks_for_an_open_pr() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let artifact = fixture.write(&turn, 1, "qualification").await["artifact"].clone();
    let report = ReportTurn::report(&artifact, &fixture.head);
    let ready = fixture.deliver(&turn, &report).await;
    fixture.observe_worker(&fixture.idle_worker());
    let complete = |version| {
        json!({"done":{
            "version":version, "artifact":artifact, "reason":"Qualification reviewed",
        }})
    };

    // The worker's shell can change without a task write.
    let mut busy = fixture.idle_worker();
    busy["pendingRuntimeRequest"] = json!({"kind":"permission"});
    let refused = fixture
        .pr_gate
        .race(fixture.command(complete(ready.version)), async {
            fixture.observe_worker(&busy);
        })
        .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(fixture.service.task(TASK).await.unwrap(), ready);
    fixture.observe_worker(&fixture.idle_worker());

    let stale = fixture
        .pr_gate
        .race(fixture.command(complete(ready.version)), async {
            let hold = json!({"hold":"Check one more slice"});
            assert_eq!(fixture.command(hold).await.status(), StatusCode::OK);
        })
        .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let held = fixture.service.task(TASK).await.unwrap();
    assert_eq!(held.task.phase(), Phase::ReportReady);
    assert!(held.task.hold().is_some());
    assert!(held.task.report_task().unwrap().acceptance.is_none());

    assert_eq!(
        fixture.command(json!("release")).await.status(),
        StatusCode::OK
    );
    let released = fixture.service.task(TASK).await.unwrap();
    let done = fixture
        .pr_gate
        .race(fixture.command(complete(released.version)), async {})
        .await;
    assert_eq!(done.status(), StatusCode::OK);
    assert_eq!(json_body(done).await["phase"], "done");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one archive lifecycle checks each retention gate"
)]
async fn report_only_archive_retains_dirty_or_unpublished_source() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let artifact = fixture.write(&turn, 1, "qualification").await["artifact"].clone();
    assert_eq!(
        post_json(
            &fixture.api,
            &turn.callback(),
            turn.key(),
            &ReportTurn::report(&artifact, &fixture.head)
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let ready = fixture.settle(&turn).await;
    fixture.observe_worker(&fixture.idle_worker());
    let response = fixture
        .command(json!({"done":{"version":ready.version,"artifact":artifact,"reason":"accepted"}}))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    // A disconnect after acceptance must leave the physical checkout in place.
    fixture.service.host.fixture_disconnect_shell();
    let done = fixture.service.task(TASK).await.expect("done");
    let outcome = fixture.service.archive_done(&done).await;
    assert!(
        matches!(outcome, Err(ServiceError::ArchiveEvidence(ref cause)) if cause.contains("synchronize")),
        "{outcome:?}"
    );
    assert!(fixture.checkout.is_dir());
    fixture.service.host.fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
        "snapshotSequence":1,"projects":[{"id":HOST_PROJECT,"workspaceRoot":fixture.service.fixture().checkout}],
        "threads":[],"archivedThreads":fixture.archived_threads(&done.task)
    }}));
    std::fs::write(fixture.checkout.join("dirty"), "work").expect("untracked");
    let outcome = fixture.service.archive_done(&done).await;
    assert!(
        matches!(
            outcome,
            Err(ServiceError::ReportCheckout(
                "the retained checkout contains local changes"
            ))
        ),
        "{outcome:?}"
    );
    assert!(fixture.checkout.join("dirty").exists());
    std::fs::remove_file(fixture.checkout.join("dirty")).expect("clean fixture");
    *fixture.published.lock().expect("remote refs") = None;
    let outcome = fixture.service.archive_done(&done).await;
    assert!(
        matches!(
            outcome,
            Err(ServiceError::ReportCheckout(
                "the source is not proved published on origin"
            ))
        ),
        "{outcome:?}"
    );
    assert!(fixture.checkout.is_dir());
    let root = &fixture.service.fixture().checkout;
    git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "advanced main",
        ],
    );
    let next = git(root, &["rev-parse", "HEAD"]).parse().expect("new head");
    *fixture.published.lock().expect("remote refs") = Some(next);
    let parent = nucleus_hosts::parent_thread(&fixture.checkout);
    let host = &fixture.service.host;
    {
        let state = fixture.service.state.lock().await;
        assert_eq!(state.store.archive_due_ids(None, 10).unwrap(), [TASK]);
    }
    let archive_read = "orchestration.getArchivedShellSnapshot";
    host.fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
        "snapshotSequence":1,"projects":[{"id":HOST_PROJECT,"workspaceRoot":fixture.service.fixture().checkout}],
        "threads":[],"archivedThreads":[]
    }}));
    let outcome = fixture.service.archive_done(&done).await;
    assert!(
        matches!(outcome, Err(ServiceError::CheckoutRetained(ref cause)) if cause.contains("idle or gone")),
        "{outcome:?}"
    );
    assert!(fixture.checkout.exists());
    let before = host.host_calls().get(archive_read).copied().unwrap_or(0);
    for status in ["running", "unknown"] {
        host.fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[{"id":HOST_PROJECT,"workspaceRoot":fixture.service.fixture().checkout}],"threads":[
                {"id":"delegated-child","parentThreadId":parent,"status":status}
            ],"archivedThreads":fixture.archived_threads(&done.task)
        }}));
        let outcome = fixture.service.archive_done(&done).await;
        assert!(
            matches!(outcome, Err(ServiceError::CheckoutRetained(ref cause)) if cause.contains("every task thread is idle")),
            "delegated child {status}: {outcome:?}"
        );
        assert!(fixture.checkout.exists());
    }
    host.fixture_held_shell(
        &json!({"kind":"thread.removed","sequence":2,"threadId":"delegated-child"}),
    );
    assert_eq!(
        fixture.service.archive_done(&done).await.expect("closeout"),
        Action::Nothing
    );
    assert!(!fixture.checkout.exists());
    assert_eq!(
        host.host_calls().get(archive_read),
        Some(&(before + 2)),
        "sweeping and retiring each verify their own archive evidence"
    );
}

#[tokio::test]
async fn archive_preserves_compare_errors_and_the_forge_retry_deadline() {
    let branch_reads = Arc::new(AtomicUsize::new(0));
    let reads = Arc::clone(&branch_reads);
    let comparisons = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&comparisons);
    let api = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/branches"),
            get(move || async move {
                reads.fetch_add(1, Ordering::Relaxed);
                Json(json!([
                    {"name": "main", "commit": {"sha": "a".repeat(40)}},
                    {"name": "other", "commit": {"sha": "b".repeat(40)}}
                ]))
            }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/compare/{{pair}}"),
            get(move || async move {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    StatusCode::NOT_FOUND.into_response()
                } else {
                    (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "120")]).into_response()
                }
            }),
        );
    let (forge, server) = serve_forge(api).await;
    let (_home, service) = fixture(forge);
    let project = service.fixture();
    let (task, _, _) = reservation(TASK, Entry::Brief, &project.start);
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, TASK)
        .unwrap();
    let verify = || {
        service.is_published_checkout(
            task.identity(),
            &checkout,
            &project.start,
            nucleus_work::CommitGraph::Local,
        )
    };
    assert!(matches!(
        verify().await,
        Err(ServiceError::Forge(nucleus_forge::ForgeError::Status(
            StatusCode::NOT_FOUND
        )))
    ));
    let Err(ServiceError::Forge(nucleus_forge::ForgeError::Deferred { until })) = verify().await
    else {
        panic!("expected the compare throttle");
    };
    let deadline = until
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    assert_eq!(
        u128::from(service.forge_until.load(Ordering::Relaxed)),
        deadline
    );
    assert!(matches!(verify().await,
        Err(ServiceError::Forge(nucleus_forge::ForgeError::Deferred { until: next }))
        if next.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() == deadline));
    assert_eq!(branch_reads.load(Ordering::Relaxed), 2);
    assert_eq!(comparisons.load(Ordering::Relaxed), 2);
    server.abort();
}

#[tokio::test]
async fn cancelled_checkout_only_retires_clean_published_work() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let worktrees = fixture.service.worktrees();
    let checkout = worktrees
        .checkout(&fixture.service.fixture().checkout, REPOSITORY, TASK)
        .unwrap();
    checkout.allocate(&fixture.head).unwrap();
    fixture
        .service
        .command(
            TASK,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            Command::Cancel,
        )
        .await
        .unwrap();
    let cancelled = fixture.service.task(TASK).await.unwrap();
    assert_eq!(cancelled.task.phase(), Phase::Cancelled);
    fixture
        .service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[{"id":HOST_PROJECT,"workspaceRoot":fixture.service.fixture().checkout}],"threads":[],
            "archivedThreads":fixture.archived_threads(&cancelled.task)
        }}));
    let draft = fixture.checkout.join("draft");
    std::fs::write(&draft, "unpublished").unwrap();
    assert!(matches!(
        fixture.service.archive_done(&cancelled).await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), "unpublished");
    std::fs::remove_file(draft).unwrap();
    *fixture.published.lock().unwrap() = None;
    assert!(matches!(
        fixture.service.archive_done(&cancelled).await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert!(fixture.checkout.is_dir());
    *fixture.published.lock().unwrap() = Some(fixture.head.clone());
    assert_eq!(
        fixture.service.archive_done(&cancelled).await.unwrap(),
        Action::Nothing
    );
    assert!(!fixture.checkout.exists());
}

#[tokio::test]
async fn revised_report_opens_its_own_planner_notice() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let first = fixture.reserve().await;
    let original = fixture.write(&first, 1, "initial qualification").await;
    let original = ReportTurn::report(&original["artifact"], &fixture.head);
    let ready = fixture.deliver(&first, &original).await;
    fixture.notices.lock().unwrap().next_reply = NoticeReply::Lost;
    assert!(matches!(
        fixture.notice_pass().await,
        Err(ServiceError::Host(_))
    ));
    let spent = fixture.service.task(TASK).await.unwrap();
    assert!(spent.version > ready.version);
    fixture.report(&first, &original).await;
    assert_eq!(fixture.service.task(TASK).await.unwrap(), spent);

    let same = fixture.revise("Recheck the existing qualification").await;
    fixture.report(&first, &original).await;
    let mut same_artifact = original.clone();
    same_artifact["report_ready"]["summary"] = json!("Rechecked existing evidence.");
    let same = fixture.deliver(&same, &same_artifact).await;
    assert!(same.task.report_task().unwrap().notice_attempted);
    assert_eq!(
        fixture.service.notify_report_ready(&same).await.unwrap(),
        Action::Nothing
    );
    assert_eq!(fixture.notices.lock().unwrap().sends.len(), 1);

    let revision = fixture.revise("Update the qualification").await;
    let changed = fixture.write(&revision, 2, "revised qualification").await;
    let revised = ReportTurn::report(&changed["artifact"], &fixture.head);
    let revised_ready = fixture.deliver(&revision, &revised).await;
    fixture.report(&first, &original).await;
    fixture.report(&revision, &revised).await;
    assert_eq!(fixture.service.task(TASK).await.unwrap(), revised_ready);
    assert!(
        !revised_ready.task.report_task().unwrap().notice_attempted,
        "a changed, authenticated lane artifact must open a new planner notice"
    );
    fixture.service.host.wait_for_requests().await;
    assert_eq!(fixture.notice_pass().await.unwrap(), Action::Nothing);
    let messages = &fixture.notices.lock().unwrap().sends;
    assert_eq!(messages.len(), 2);
    assert_ne!(messages[0]["commandId"], messages[1]["commandId"]);
    let reference = revised_ready.reference();
    let first_text = messages[0]["text"].as_str().unwrap();
    let second_text = messages[1]["text"].as_str().unwrap();
    assert!(first_text.contains("qa v2"));
    assert!(second_text.contains("qa v3"));
    assert!(first_text.contains("Milestone QA"));
    assert!(second_text.contains("Milestone QA"));
    assert!(first_text.contains(&format!("nucleus report.get {reference}")));
    assert!(second_text.contains(&format!("nucleus report.get {reference}")));
    assert!(!first_text.contains("Qualification settled."));
    assert!(!second_text.contains("Qualification settled."));
    assert!(!second_text.contains("Rechecked existing evidence."));
    assert!(second_text.contains("Use done with the exact artifact"));
}

#[tokio::test]
async fn lane_report_notice_with_blank_headline_falls_back_to_brief_title() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let saved = fixture.write(&turn, 1, "qualified").await;
    let body = "Full report body that must stay out of planner messages.";
    let delivery = json!({"report_ready": {
        "artifact": saved["artifact"],
        "headline": "   \n  ",
        "summary": body,
        "head": fixture.head,
    }});
    let ready = fixture.deliver(&turn, &delivery).await;
    fixture.service.host.wait_for_requests().await;
    assert_eq!(fixture.notice_pass().await.unwrap(), Action::Nothing);
    {
        let notices = fixture.notices.lock().unwrap();
        let [notice] = notices.sends.as_slice() else {
            panic!("expected one report notice")
        };
        let reference = ready.reference();
        let text = notice["text"].as_str().unwrap();
        assert!(text.contains(reference.as_ref()));
        assert!(text.contains("Milestone QA"));
        assert!(text.contains(&format!("nucleus report.get {reference}")));
        assert!(!text.contains(body));
    }

    let stored = planner_report(&fixture).await;
    assert_eq!(stored["delivery"]["summary"], body);
}

async fn planner_report(fixture: &ReportFixture) -> Value {
    let response = fixture
        .api
        .clone()
        .oneshot(
            Request::get(format!("/v1/tasks/{TASK}/report"))
                .header("host", LOCAL_HOST)
                .header(
                    "authorization",
                    format!("Bearer {}", hex::encode(PLANNER_KEY)),
                )
                .header("x-nucleus-t3-caller", PLANNER)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

#[tokio::test]
async fn revised_report_gets_its_own_exact_rejection_retry() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let first = fixture.reserve().await;
    let original = fixture.write(&first, 1, "initial qualification").await;
    let original = ReportTurn::report(&original["artifact"], &fixture.head);
    fixture.deliver(&first, &original).await;
    assert_eq!(
        fixture.reject_notice().await,
        Action::Wait(WaitReason::Question)
    );
    assert_eq!(fixture.reject_notice().await, Action::Nothing);

    let revision = fixture.revise("Update the qualification").await;
    let changed = fixture.write(&revision, 2, "revised qualification").await;
    let revised = ReportTurn::report(&changed["artifact"], &fixture.head);
    fixture.deliver(&revision, &revised).await;
    assert_eq!(
        fixture.reject_notice().await,
        Action::Wait(WaitReason::Question)
    );

    let same = fixture.revise("Recheck the revised qualification").await;
    fixture.deliver(&same, &revised).await;
    assert_eq!(fixture.reject_notice().await, Action::Nothing);
    let spent = fixture.service.task(TASK).await.unwrap();
    assert!(spent.task.report_task().unwrap().notice_attempted);
    fixture.report(&same, &revised).await;
    assert_eq!(fixture.service.task(TASK).await.unwrap(), spent);
    assert_eq!(
        fixture.service.notify_report_ready(&spent).await.unwrap(),
        Action::Nothing
    );

    let notices = fixture.notices.lock().unwrap();
    let [original, original_retry, revised, revised_retry] = notices.sends.as_slice() else {
        panic!("each artifact gets one attempt and one retry");
    };
    assert_eq!(original["text"], original_retry["text"]);
    assert_eq!(revised["text"], revised_retry["text"]);
    assert_ne!(original["text"], revised["text"]);
    let commands: std::collections::BTreeSet<_> = notices
        .sends
        .iter()
        .map(|send| send["commandId"].as_str().unwrap())
        .collect();
    assert_eq!(commands.len(), 4);
}

pub(super) struct ReportFixture {
    home: tempfile::TempDir,
    pub(super) service: Arc<Service>,
    api: Router,
    pub(super) head: Head,
    published: Arc<Mutex<Option<Head>>>,
    task_branch: Arc<Mutex<Option<Head>>>,
    open_pr: Arc<AtomicBool>,
    pr_gate: Arc<ForgeGate>,
    pr_reads: Arc<AtomicUsize>,
    notices: Arc<Mutex<NoticeFixture>>,
    checkout: std::path::PathBuf,
    forge: tokio::task::JoinHandle<()>,
    host: tokio::task::JoinHandle<()>,
}

impl ReportFixture {
    fn archived_threads(&self, task: &Task) -> Vec<Value> {
        archived_checkout_rows(
            &Binding {
                project_id: HOST_PROJECT.into(),
                worktree_path: self.checkout.to_str().unwrap().into(),
                branch: format!("ns-{TASK}"),
                unprepared: None,
            },
            task,
        )
    }

    pub(super) fn idle_worker(&self) -> Value {
        json!({"id":WORKER,"projectId":HOST_PROJECT,"worktreePath":self.checkout,
            "branch":format!("ns-{TASK}"),"status":"completed","latestRunId":"native-run",
            "activeRunId":null,"pendingRuntimeRequest":null})
    }

    /// The shell frame that reports `row` as the retained worker.
    pub(super) fn worker_shell(&self, row: &Value) -> Value {
        json!({
            "kind":"snapshot","snapshot":{"projects":[{"id":HOST_PROJECT,"workspaceRoot":self.service.fixture().checkout}],"threads":[row],"snapshotSequence":9}
        })
    }

    pub(super) fn observe_worker(&self, row: &Value) {
        self.service
            .host
            .fixture_held_shell(&self.worker_shell(row));
    }

    fn observe_archived(&self, task: &Task) {
        self.service.host.fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[{"id":HOST_PROJECT,"workspaceRoot":self.service.fixture().checkout}],
            "threads":[],"archivedThreads":self.archived_threads(task)
        }}));
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one fixture trace covers a complete lifecycle"
    )]
    pub(super) async fn new() -> Self {
        let (home, mut service) = fixture(GitHub::new("fixture").expect("forge"));
        let head = service.fixture().start.clone();
        let published = Arc::new(Mutex::new(Some(head.clone())));
        let open_pr = Arc::new(AtomicBool::new(false));
        let task_branch = Arc::new(Mutex::new(None::<Head>));
        let task_head = Arc::clone(&task_branch);
        let origin = Arc::clone(&published);
        let branch = Arc::clone(&published);
        let prs = Arc::clone(&open_pr);
        let pr_gate = Arc::new(ForgeGate::default());
        let gate = Arc::clone(&pr_gate);
        let pr_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&pr_reads);
        let closed_head = head.clone();
        let (forge, forge_server) = serve_forge(Router::new()
            .route(&format!("/repos/{REPOSITORY}/branches/main"), get(move || async move {
                Json(json!({"name":"main","commit":{"sha":branch.lock().expect("branch").as_ref()}}))
            }))
            .route(&format!("/repos/{REPOSITORY}/branches"), get(move || async move {
                let remote = origin.lock().expect("origin");
                let task = task_head.lock().expect("task branch");
                Json(remote.iter().map(|head| json!({"name":"main","commit":{"sha":head}}))
                    .chain(task.iter().map(|head| json!({"name":format!("ns-{TASK}"),"commit":{"sha":head}})))
                    .collect::<Vec<_>>())
            }))
            .route(&format!("/repos/{REPOSITORY}/compare/{{comparison}}"), get(|| async {
                Json(json!({"status":"behind"}))
            }))
            .route(&format!("/repos/{REPOSITORY}/pulls/17"), get(move || async move {
                Json(json!({"number":17,"html_url":format!("https://github.com/{REPOSITORY}/pull/17"),
                    "merged":false,"state":"closed","user":null,
                    "base":{"ref":"main","sha":closed_head,"repo":{"full_name":REPOSITORY}},
                    "head":{"ref":format!("ns-{TASK}"),"sha":closed_head,"repo":{"full_name":REPOSITORY}}
                }))
            }))
            .route("/graphql", post(move |Json(request): Json<Value>| async move {
                assert_eq!(request["variables"]["head"], format!("ns-{TASK}"));
                assert!(request["query"].as_str().expect("query").contains("headRefName:$head,states:OPEN"));
                reads.fetch_add(1, Ordering::Relaxed);
                gate.pass().await;
                Json(json!({"data":{"repository":{"pullRequests":{"totalCount":u8::from(prs.load(Ordering::Relaxed))}}}}))
            }))
        ).await;
        service.forge = forge;

        let checkout = nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, TASK);
        let root = service.fixture().checkout.clone();
        let path = checkout.clone();
        let notices = Arc::new(Mutex::new(NoticeFixture::default()));
        let deliveries = Arc::clone(&notices);
        let (host, host_server) = native_fixture(move |request| {
            let planner = json!({"id":PLANNER,"projectId":HOST_PROJECT,"updatedAt":"2026-11-23T18:10:00Z"});
            let snapshot = match request["tag"].as_str() {
                Some("orchestration.subscribeShell") => json!({"kind":"snapshot","snapshot":{
                    "projects":[{"id":HOST_PROJECT,"workspaceRoot":root}], "threads":[planner],
                }}),
                Some("orchestration.subscribeThread") if request["payload"]["threadId"] == PLANNER => {
                    json!({"kind":"snapshot","snapshotSequence":1,"projection":{
                        "thread":planner, "runs":[], "messages":[],
                    }})
                }
                Some("orchestration.subscribeThread") => {
                    assert_eq!(request["payload"]["threadId"], WORKER);
                    json!({"kind":"snapshot","snapshotSequence":1,"projection":{
                    "thread":{"id":WORKER,"projectId":HOST_PROJECT,"worktreePath":path,"branch":format!("ns-{TASK}")},
                    "runs":[],"messages":[],"runtimeRequests":[],"providerThreads":[],"turnItems":[],"subagents":[]
                    }})
                }
                Some("orchestration.dispatchCommand") => return deliveries.lock().unwrap().dispatch(request),
                Some("orchestration.getArchivedShellSnapshot") => return archive_snapshot_reply(request, 2, &[]),
                _ => panic!("unexpected fixture request {request}"),
            };
            json!({"_tag":"Chunk","requestId":request["id"],"values":[snapshot,{"kind":"synchronized"}]})
        }).await;
        // The fixture owns all task threads. Its wire snapshots control their activity
        // independently of unrelated processes on the test machine.
        service.host = host.with_quiet_fixture_processes();
        service.host.fixture_project_shell(&json!({"projects":[{"id":HOST_PROJECT,"workspaceRoot":service.fixture().checkout}], "threads":[]}), "fixture-acp");
        let service = Arc::new(service);
        let enrollment = crate::router_with_t3_callers(Arc::clone(&service), [], Some(PLANNER_KEY));
        let request = enrollment.oneshot(
            Request::get("/v1/tasks")
                .header("host", LOCAL_HOST)
                .header(
                    "authorization",
                    format!("Bearer {}", hex::encode(PLANNER_KEY)),
                )
                .header("x-nucleus-t3-caller", PLANNER)
                .body(Body::empty())
                .unwrap(),
        );
        assert_eq!(request.await.unwrap().status(), StatusCode::OK);
        let api = crate::router_with_t3_callers(
            Arc::clone(&service),
            [Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            }],
            Some(PLANNER_KEY),
        );
        for key in ["qa", "notes"] {
            let response = put_as(
                &api,
                &format!("/v1/planning/{PROJECT}/lanes/{key}"),
                &BOARD_KEY,
                &json!({
                    "version":0, "title":key, "aim":"qualification", "document":"initial",
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        Self {
            home,
            service,
            api,
            head,
            published,
            task_branch,
            open_pr,
            pr_gate,
            pr_reads,
            notices,
            checkout,
            forge: forge_server,
            host: host_server,
        }
    }

    pub(super) async fn admit(&self) {
        let response = post_as(
            &self.api,
            &format!("/v1/planning/{PROJECT}/tasks"),
            &BOARD_KEY,
            &json!({
                "id": TASK, "brief": BRIEF, "planningCommit": self.head,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    async fn admit_ordinary(&self) {
        let response = post_as(&self.api, &format!("/v1/planning/{PROJECT}/tasks"), &BOARD_KEY,
            &json!({"id": TASK, "brief": "---\nqueue:\n  complexity: low\n---\nAudit the fixture."})).await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    /// An implementation brief that names `qa` as a read lane and no delivery lane.
    async fn admit_implementation_naming_qa(&self) {
        let brief = "---\nqueue:\n  complexity: low\n  lane: qa\n---\nApply the qa re-read batch.";
        let response = post_as(
            &self.api,
            &format!("/v1/planning/{PROJECT}/tasks"),
            &BOARD_KEY,
            &json!({"id": TASK, "brief": brief}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    async fn done_preflight(&self) -> Option<String> {
        let next =
            json_body(get_as(&self.api, &format!("/v1/tasks/{TASK}/next"), &BOARD_KEY).await).await;
        next["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["name"] == "done")
            .map(|command| command["preflight"].as_str().unwrap().to_owned())
    }

    async fn archive_project(&self, archived: bool) {
        let _projects = self.service.project_writes.write().await;
        let mut state = self.service.state.lock().await;
        let before = self
            .service
            .settings
            .read::<nucleus_store::Projects>()
            .unwrap();
        self.service
            .publish_projects(
                &mut state,
                &before.revision,
                PLANNER,
                "Change project while GitHub is responding",
                |registry| {
                    registry.projects.get_mut(PROJECT).unwrap().archived = archived;
                    Ok(())
                },
            )
            .unwrap();
    }

    pub(super) async fn reserve(&self) -> ReportTurn {
        let prior = self.service.task(TASK).await.expect("task");
        let mut task = prior.task.clone();
        let worktrees = self.service.worktrees();
        let checkout = worktrees
            .checkout(&self.service.fixture().checkout, REPOSITORY, TASK)
            .expect("checkout");
        assert_eq!(
            checkout.allocate(&self.head).expect("worktree"),
            Workspace::Clean(self.head.clone())
        );
        let forge = task.pull_request().cloned().map(Forge::Closed);
        let observation = Observation {
            host: task
                .threads()
                .get(Role::Worker)
                .map_or(Observed::Unknown, |thread| {
                    Observed::Known(Host::Retained {
                        thread: thread.into(),
                        state: RetainedThread::Queueable,
                    })
                }),
            forge: forge.map_or(Observed::Unknown, Observed::Known),
            workspace: Observed::Known(Workspace::Clean(self.head.clone())),
        };
        if task.phase() == Phase::Queued {
            assert_eq!(
                task.reconcile(&observation),
                Action::Advance(Phase::Working)
            );
        }
        let row = nucleus_store::TaskRow {
            task: task.clone(),
            version: prior.version,
            number: prior.number,
        };
        let prompt = crate::prompt::Prompt {
            row: &row,
            target: crate::prompt::LaunchTarget::worker(&row.task, Some(&self.head), None),
            via: &nucleus_core::Launch::Create,
            replaced_thread: None,
            instance: &task.next_launch_instance().expect("run identity"),
            checkout: checkout.path(),
            scratch: std::path::Path::new("/scratch/run"),
            test_temp: std::path::Path::new("/scratch/run/tmp"),
            branch: checkout.branch(),
            pr_description: None,
            model: "fixture",
            shared_model: None,
            lanes: &crate::prompt::LaneContext::default(),
            dependencies: &crate::DependencyStatus::default(),
            readable_reports: &[],
            command: std::path::Path::new("/engine"),
            ticket: std::path::Path::new("/scratch/ticket"),
        }
        .render()
        .text;
        if let Some(report) = task.report_task() {
            assert!(prompt.contains("Report-only delivery"));
            assert!(prompt.contains("report_ready"));
            assert!(!prompt.contains("Ready for review"));
            assert_eq!(
                prompt.contains("lane.put 'fixture-product' 'qa' VERSION --ticket"),
                report.lane.is_some()
            );
            assert_eq!(prompt.contains("Planning commit:"), report.lane.is_some());
        }
        if let Some(instruction) = task
            .report_task()
            .and_then(|report| report.instruction.as_deref())
        {
            assert!(prompt.contains(instruction));
        }
        let credential = task
            .reserve_grouped_launch(
                &observation,
                LaunchInputs {
                    scratch: None,
                    thread: WORKER.into(),
                    started_at: 1,
                    input: prompt,
                },
                &[42; 32],
                None,
                "fixture-group".into(),
            )
            .expect("worker launch");
        let instance = task.run().expect("run").launch().instance.clone();
        task.record_send(&instance, 2).expect("send recorded");
        self.service
            .save(&prior, task, &event("fixture_run"))
            .await
            .expect("save run");
        ReportTurn {
            instance,
            credential,
        }
    }

    async fn settle(&self, turn: &ReportTurn) -> nucleus_store::TaskRow {
        let prior = self.service.task(TASK).await.expect("reported");
        let observation = Observation {
            host: Observed::Known(Host::Current {
                instance: turn.instance.clone(),
                state: RunState::Ended,
            }),
            forge: Observed::Unknown,
            workspace: Observed::Known(Workspace::Clean(self.head.clone())),
        };
        assert_eq!(
            self.service
                .apply(&prior, &observation, Action::Advance(Phase::ReportReady))
                .await
                .expect("settle report"),
            Action::Advance(Phase::ReportReady)
        );
        let settled = self.service.task(TASK).await.expect("report ready");
        assert_eq!(settled.task.phase(), Phase::ReportReady);
        settled
    }

    async fn report(&self, turn: &ReportTurn, report: &Value) {
        assert_eq!(
            post_json(&self.api, &turn.callback(), turn.key(), report).await,
            StatusCode::NO_CONTENT
        );
    }

    async fn report_closed_work(&self, turn: &ReportTurn, summary: Option<&str>) {
        let pr = PullRequest {
            url: format!("https://github.com/{REPOSITORY}/pull/17"),
            head: self.head.clone(),
        };
        let mut report = json!({"work":{"url":pr.url, "head":pr.head}});
        if let Some(summary) = summary {
            report["work"]["summary"] = json!(summary);
        }
        self.report(turn, &report).await;
        let prior = self.service.task(TASK).await.unwrap();
        let observation = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(Forge::Closed(pr)),
            workspace: Observed::Known(Workspace::Clean(self.head.clone())),
        };
        let action = nucleus_core::decide(&prior.task, &observation);
        assert!(matches!(action, Action::Ask(_)));
        self.service
            .apply(&prior, &observation, action)
            .await
            .unwrap();
    }

    async fn done_audit(&self) -> Value {
        let audit = self
            .service
            .history(TASK, None, 20)
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.content.kind == "done_without_pr")
            .unwrap();
        serde_json::from_str(&audit.content.detail).unwrap()
    }

    pub(super) async fn deliver(
        &self,
        turn: &ReportTurn,
        report: &Value,
    ) -> nucleus_store::TaskRow {
        self.report(turn, report).await;
        self.settle(turn).await
    }

    async fn revise(&self, instruction: &str) -> ReportTurn {
        assert_eq!(
            self.command(json!({"move_work":{"instruction":instruction}}))
                .await
                .status(),
            StatusCode::OK
        );
        self.reserve().await
    }

    async fn notice_pass(&self) -> Result<Action, ServiceError> {
        assert!(
            self.service
                .state
                .lock()
                .await
                .schedule
                .due(TASK)
                .is_some_and(|due| due <= tokio::time::Instant::now()),
            "settling or reopening the report schedules its notice"
        );
        self.service
            .pass()
            .await
            .expect("scheduler pass")
            .into_iter()
            .find(|outcome| outcome.task == TASK)
            .expect("the scheduler processed the report")
            .result
    }

    async fn reject_notice(&self) -> Action {
        self.notices.lock().unwrap().next_reply = NoticeReply::Rejected;
        self.notice_pass().await.expect("exact native rejection")
    }

    pub(super) async fn write(&self, turn: &ReportTurn, version: u64, document: &str) -> Value {
        let response = put_as(
            &self.api,
            &turn.lane("qa"),
            turn.key(),
            &json!({"version":version,"document":document}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        json_body(response).await
    }

    async fn planner_write(&self, document: &str, version: u64) {
        let response = put_as(
            &self.api,
            &format!("/v1/planning/{PROJECT}/lanes/qa"),
            &BOARD_KEY,
            &json!({
                "version":version, "title":"qa", "aim":"qualification", "document":document,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn command(&self, command: Value) -> Response {
        post_as(
            &self.api,
            &format!("/v1/tasks/{TASK}/commands"),
            &BOARD_KEY,
            &command,
        )
        .await
    }
}

impl Drop for ReportFixture {
    fn drop(&mut self) {
        self.forge.abort();
        self.host.abort();
    }
}

pub(super) struct ReportTurn {
    instance: String,
    credential: CallbackCredential,
}

impl ReportTurn {
    fn key(&self) -> &[u8; 32] {
        self.credential.as_bytes()
    }

    fn callback(&self) -> String {
        format!("/v1/runs/{TASK}/{}/report", self.instance)
    }

    fn lane(&self, key: &str) -> String {
        self.lane_for_project(PROJECT, key)
    }

    fn lane_for_project(&self, project: &str, key: &str) -> String {
        format!("/v1/runs/{TASK}/{}/lanes/{project}/{key}", self.instance)
    }

    pub(super) fn report(artifact: &Value, head: &Head) -> Value {
        json!({"report_ready":{"artifact":artifact,"summary":"Qualification settled.","head":head}})
    }
}

async fn setup_240_byte_report_turn(fixture: &ReportFixture, project_240: &str) -> ReportTurn {
    let service = &fixture.service;
    let snapshot = service
        .settings
        .read::<nucleus_store::Projects>()
        .expect("read projects");
    let (saved, _) = service
        .settings
        .edit(
            &snapshot.revision,
            |projects: &mut nucleus_store::Projects| {
                let entry = projects.projects.remove(PROJECT).expect("fixture project");
                projects.projects.insert(project_240.to_owned(), entry);
                Ok(())
            },
        )
        .expect("register 240-byte project");
    service.state.lock().await.settings.projects = Some(saved.value);

    for key in ["qa", "notes"] {
        let path = format!("/v1/planning-current/lanes/{key}?project={project_240}");
        let created = put_as(
            &fixture.api,
            &path,
            &BOARD_KEY,
            &json!({"version": 0, "title": key, "aim": "qualification", "document": "initial"}),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
    }

    let admit_path = format!("/v1/planning-current/tasks?project={project_240}");
    let admitted = post_as(
        &fixture.api,
        &admit_path,
        &BOARD_KEY,
        &json!({"id": TASK, "brief": BRIEF, "planningCommit": fixture.head}),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);

    let row = service.task(TASK).await.unwrap();
    assert_eq!(row.task.report_task().unwrap().project, project_240);
    let prompt = crate::prompt::Prompt {
        row: &row,
        target: crate::prompt::LaunchTarget::worker(&row.task, Some(&fixture.head), None),
        via: &nucleus_core::Launch::Create,
        replaced_thread: None,
        instance: &row.task.next_launch_instance().unwrap(),
        checkout: &fixture.checkout,
        scratch: std::path::Path::new("/scratch/run"),
        test_temp: std::path::Path::new("/scratch/run/tmp"),
        branch: "ns-report-cutover",
        pr_description: None,
        model: "fixture",
        shared_model: None,
        lanes: &crate::prompt::LaneContext::default(),
        dependencies: &crate::DependencyStatus::default(),
        readable_reports: &[],
        command: std::path::Path::new("/engine"),
        ticket: std::path::Path::new("/scratch/ticket"),
    }
    .render()
    .text;
    assert!(prompt.contains(&format!("lane.get '{project_240}' 'qa' --ticket")));
    assert!(prompt.contains(&format!("lane.put '{project_240}' 'qa' VERSION --ticket")));

    let observation = nucleus_core::Observation {
        host: nucleus_core::Observed::Unknown,
        forge: nucleus_core::Observed::Unknown,
        workspace: nucleus_core::Observed::Known(Workspace::Clean(fixture.head.clone())),
    };
    let mut task = row.task.clone();
    assert_eq!(
        task.reconcile(&observation),
        nucleus_core::Action::Advance(Phase::Working)
    );
    let credential = task
        .reserve_grouped_launch(
            &observation,
            nucleus_core::LaunchInputs {
                scratch: None,
                thread: WORKER.into(),
                started_at: 1,
                input: prompt,
            },
            &[42; 32],
            None,
            "fixture-group".into(),
        )
        .unwrap();
    let instance = task.run().unwrap().launch().instance.clone();
    task.record_send(&instance, 2).unwrap();
    service
        .save(&row, task, &event("fixture_run"))
        .await
        .unwrap();
    ReportTurn {
        instance,
        credential,
    }
}

#[tokio::test]
async fn report_lane_routes_accept_240_byte_registry_project_id_and_enforce_credentials() {
    let fixture = ReportFixture::new().await;
    let project_240 = format!("p-_.{}", "r".repeat(236));
    assert_eq!(project_240.len(), 240);
    let turn = setup_240_byte_report_turn(&fixture, &project_240).await;

    let lane_path = turn.lane_for_project(&project_240, "qa");
    let got = get_as(&fixture.api, &lane_path, turn.key()).await;
    assert_eq!(got.status(), StatusCode::OK);
    assert_eq!(json_body(got).await["version"], 1);

    let wrong_key = [99_u8; 32];
    assert_eq!(
        get_as(&fixture.api, &lane_path, &wrong_key).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        put_as(
            &fixture.api,
            &lane_path,
            &wrong_key,
            &json!({"version": 1, "document": "unauthorized"}),
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    let updated = put_as(
        &fixture.api,
        &lane_path,
        turn.key(),
        &json!({"version": 1, "document": "worker edit at 240"}),
    )
    .await;
    assert_eq!(updated.status(), StatusCode::OK);
    assert_eq!(json_body(updated).await["version"], 2);

    let overlong_project = "p".repeat(241);
    let overlong_lane = "k".repeat(129);
    for bad_path in [
        turn.lane_for_project(&overlong_project, "qa"),
        turn.lane_for_project("a%2Fb", "qa"),
        turn.lane_for_project("%2e%2e", "qa"),
        turn.lane_for_project(&project_240, &overlong_lane),
    ] {
        assert_eq!(
            get_as(&fixture.api, &bad_path, turn.key()).await.status(),
            StatusCode::UNAUTHORIZED,
            "GET should reject {bad_path}"
        );
        assert_eq!(
            put_as(
                &fixture.api,
                &bad_path,
                turn.key(),
                &json!({"version": 2, "document": "rejected"}),
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED,
            "PUT should reject {bad_path}"
        );
    }
    let stored = fixture
        .service
        .state
        .lock()
        .await
        .store
        .lane(&project_240, "qa")
        .unwrap()
        .unwrap();
    assert_eq!(stored.version, 2);
    assert_eq!(stored.document.document, "worker edit at 240");
}

#[tokio::test]
async fn implementation_run_reads_its_brief_lane_and_refuses_others_and_writes() {
    let fixture = ReportFixture::new().await;
    fixture.admit_implementation_naming_qa().await;
    let turn = fixture.reserve().await;
    let before = fixture
        .service
        .state
        .lock()
        .await
        .store
        .lane(PROJECT, "qa")
        .unwrap()
        .unwrap();

    let read = get_as(&fixture.api, &turn.lane("qa"), turn.key()).await;
    assert_eq!(read.status(), StatusCode::OK);
    let lane = json_body(read).await;
    assert_eq!(lane["artifact"]["key"], "qa");
    assert_eq!(lane["version"], before.version);

    let other = get_as(&fixture.api, &turn.lane("notes"), turn.key()).await;
    assert_eq!(other.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(other).await["error"],
        "lane notes is not named by this task's brief"
    );

    let wrong_key = [99_u8; 32];
    assert_eq!(
        get_as(&fixture.api, &turn.lane("qa"), &wrong_key)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let edit = put_as(
        &fixture.api,
        &turn.lane("qa"),
        turn.key(),
        &json!({"version": before.version, "document": "worker edit"}),
    )
    .await;
    assert_eq!(edit.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(edit).await["error"],
        "an implementation run reads its brief's lanes; only a report-only delivery lane accepts edits"
    );
    let stored = fixture
        .service
        .state
        .lock()
        .await
        .store
        .lane(PROJECT, "qa")
        .unwrap()
        .unwrap();
    assert_eq!(stored.version, before.version);
    assert_eq!(stored.document.document, before.document.document);
}

#[tokio::test]
async fn implementation_run_refuses_a_same_named_lane_in_another_project() {
    const OTHER: &str = "other-product";
    let fixture = ReportFixture::new().await;
    fixture.admit_implementation_naming_qa().await;
    let turn = fixture.reserve().await;

    // Register a second project with its own repository, so task resolution
    // still finds the fixture project, then seed a same-named `qa` lane there.
    let snapshot = fixture
        .service
        .settings
        .read::<nucleus_store::Projects>()
        .expect("read projects");
    let (saved, _) = fixture
        .service
        .settings
        .edit(
            &snapshot.revision,
            |projects: &mut nucleus_store::Projects| {
                let mut entry = projects
                    .projects
                    .get(PROJECT)
                    .cloned()
                    .expect("fixture project");
                entry.name = "Other product".into();
                entry.planner_claim = None;
                entry.claimed_planner_threads.clear();
                for repo in &mut entry.repositories {
                    repo.origin = "fixture/other-repository".into();
                    repo.host_project = None;
                    repo.host_project_title = None;
                    repo.planner_threads.clear();
                }
                projects.projects.insert(OTHER.to_owned(), entry);
                Ok(())
            },
        )
        .expect("register second project");
    fixture.service.state.lock().await.settings.projects = Some(saved.value);
    let seeded = put_as(
        &fixture.api,
        &format!("/v1/planning-current/lanes/qa?project={OTHER}"),
        &BOARD_KEY,
        &json!({"version": 0, "title": "qa", "aim": "other", "document": "other project qa"}),
    )
    .await;
    assert_eq!(seeded.status(), StatusCode::OK);

    let refused = get_as(
        &fixture.api,
        &turn.lane_for_project(OTHER, "qa"),
        turn.key(),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(refused).await["error"],
        "lane qa is not in this task's project"
    );

    let own = get_as(&fixture.api, &turn.lane("qa"), turn.key()).await;
    assert_eq!(own.status(), StatusCode::OK);
    let own = json_body(own).await;
    assert!(!own.to_string().contains("other project qa"));
    let other = fixture
        .service
        .state
        .lock()
        .await
        .store
        .lane(OTHER, "qa")
        .unwrap()
        .unwrap();
    assert_eq!(other.document.document, "other project qa");
}

#[tokio::test]
async fn report_lane_alone_admits_report_only_task_with_delivery_lane() {
    let fixture = ReportFixture::new().await;
    let tasks = format!("/v1/planning/{PROJECT}/tasks");
    let brief = "---\ntitle: Implied report\nqueue:\n  complexity: low\n  reportLane: qa\n---\nDeliver to qa.";
    let response = post_as(&fixture.api, &tasks, &BOARD_KEY, &json!({"brief": brief})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = json_body(response).await;
    let id = body["identity"]["id"].as_str().unwrap();
    let row = fixture.service.task(id).await.unwrap();
    let report = row.task.report_task().expect("reportOnly implied");
    assert_eq!(report.lane.as_deref(), Some("qa"));
    assert_eq!(
        nucleus_core::profiles::BriefPolicy::parse(&row.task.brief().text)
            .unwrap()
            .lanes(),
        ["qa"]
    );
}

async fn seed_prev_qa_versions(fixture: &ReportFixture) {
    for (version, document) in [(0, "part-a: 7\npart-b: 8"), (1, "part-a: 8\npart-b: 9")] {
        let saved = put_as(
            &fixture.api,
            &format!("/v1/planning/{PROJECT}/lanes/prev-qa"),
            &BOARD_KEY,
            &json!({
                "version": version, "title": "Previous QA", "aim": "Baseline", "document": document
            }),
        )
        .await;
        assert_eq!(saved.status(), StatusCode::OK);
    }
}

async fn assert_ticket_lane_version_reads(fixture: &ReportFixture, turn: &ReportTurn) {
    let baseline_versions = json_body(
        get_as(
            &fixture.api,
            &format!("{}?versions=true", turn.lane("prev-qa")),
            turn.key(),
        )
        .await,
    )
    .await;
    assert_eq!(baseline_versions.as_array().unwrap().len(), 1);
    assert_eq!(baseline_versions[0]["version"], 2);

    let unpinned_version = get_as(
        &fixture.api,
        &format!("{}?version=1", turn.lane("prev-qa")),
        turn.key(),
    )
    .await;
    assert_eq!(unpinned_version.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(unpinned_version).await["error"]
            .as_str()
            .unwrap()
            .contains("pinned to version 2")
    );

    let delivery_v1 = json_body(
        get_as(
            &fixture.api,
            &format!("{}?version=1", turn.lane("qa")),
            turn.key(),
        )
        .await,
    )
    .await;
    assert_eq!(delivery_v1["version"], 1);
    let delivery_versions = json_body(
        get_as(
            &fixture.api,
            &format!("{}?versions=true", turn.lane("qa")),
            turn.key(),
        )
        .await,
    )
    .await;
    assert_eq!(delivery_versions.as_array().unwrap().len(), 2);
    assert_eq!(delivery_versions[0]["version"], 2);
    assert_eq!(delivery_versions[1]["version"], 1);

    let delivery_missing_version = get_as(
        &fixture.api,
        &format!("{}?version=99", turn.lane("qa")),
        turn.key(),
    )
    .await;
    assert_eq!(delivery_missing_version.status(), StatusCode::GONE);
    assert!(
        json_body(delivery_missing_version).await["error"]
            .as_str()
            .unwrap()
            .contains("not retained")
    );
}

#[tokio::test]
async fn report_only_ticket_reads_pinned_baseline_while_keeping_writes_on_report_lane() {
    let fixture = ReportFixture::new().await;
    seed_prev_qa_versions(&fixture).await;

    let tasks = format!("/v1/planning/{PROJECT}/tasks");
    let brief = "---\ntitle: Re-score\nqueue:\n  complexity: low\n  lanes: [qa, notes]\n  reportOnly: true\n  reportLane: qa\n  baselineLane: prev-qa\n---\nScore independently first, then compare with prev-qa.";
    let admitted = post_as(
        &fixture.api,
        &tasks,
        &BOARD_KEY,
        &json!({"id": TASK, "brief": brief, "planningCommit": fixture.head}),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);

    let row = fixture.service.task(TASK).await.unwrap();
    let pinned = &row.task.report_task().unwrap().baselines;
    assert_eq!(pinned.len(), 1);
    assert_eq!((pinned[0].key.as_str(), pinned[0].version), ("prev-qa", 2));

    // Advance `prev-qa` to v3 while the report task is underway; the ticket keeps v2.
    let v3 = put_as(
        &fixture.api,
        &format!("/v1/planning/{PROJECT}/lanes/prev-qa"),
        &BOARD_KEY,
        &json!({
            "version": 2, "title": "Previous QA", "aim": "Baseline", "document": "part-a: 10\npart-b: 10"
        }),
    )
    .await;
    assert_eq!(v3.status(), StatusCode::OK);

    let turn = fixture.reserve().await;
    let prompt = fixture
        .service
        .task(TASK)
        .await
        .unwrap()
        .task
        .run()
        .unwrap()
        .launch()
        .input
        .clone();
    assert!(prompt.contains("Read-only pinned baseline prev-qa (version 2, digest"));
    assert!(prompt.contains(&format!("lane.get '{PROJECT}' 'prev-qa' --ticket")));
    assert!(!prompt.contains("part-a: 8"));

    let delivery = fixture.write(&turn, 1, "independent part-a: 9").await;
    assert_eq!(delivery["version"], 2);

    let baseline_json =
        json_body(get_as(&fixture.api, &turn.lane("prev-qa"), turn.key()).await).await;
    assert_eq!(baseline_json["version"], 2);
    assert_eq!(baseline_json["document"], "part-a: 8\npart-b: 9");
    assert_eq!(baseline_json["artifact"]["key"], "prev-qa");
    assert_eq!(baseline_json["artifact"]["version"], 2);

    assert_ticket_lane_version_reads(&fixture, &turn).await;

    let write_baseline = put_as(
        &fixture.api,
        &turn.lane("prev-qa"),
        turn.key(),
        &json!({"version": 2, "document": "tampered"}),
    )
    .await;
    assert_eq!(write_baseline.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(write_baseline).await["error"],
        "writes are bound to the report lane; baseline lanes are read-only"
    );
    assert_eq!(
        get_as(&fixture.api, &turn.lane("notes"), turn.key())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let detail =
        json_body(get_as(&fixture.api, &format!("/v1/tasks/{TASK}"), &BOARD_KEY).await).await;
    assert_eq!(detail["report"]["baselines"][0]["key"], "prev-qa");
    assert_eq!(detail["report"]["baselines"][0]["version"], 2);
}

#[tokio::test]
async fn report_only_admission_validates_baseline_pins_and_text_reports() {
    let fixture = ReportFixture::new().await;
    seed_prev_qa_versions(&fixture).await;

    let tasks = format!("/v1/planning/{PROJECT}/tasks");
    for (bad_baseline, expected) in [
        ("missing-lane", "not in the task's project"),
        (
            "{key: prev-qa, version: 99}",
            "version 99 is not in the task's project",
        ),
        (
            &format!("{{key: prev-qa, version: 1, digest: {}}}", "0".repeat(64)),
            "digest does not match pin",
        ),
        ("qa", "cannot match"),
    ] {
        let brief = format!(
            "---\nqueue:\n  complexity: low\n  reportLane: qa\n  baselineLane: {bad_baseline}\n---\nScore fresh, then compare.",
        );
        let refused = post_as(&fixture.api, &tasks, &BOARD_KEY, &json!({"brief": brief})).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{bad_baseline}");
        assert!(
            json_body(refused).await["error"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{bad_baseline}"
        );
    }

    let explicit_digest = fixture
        .service
        .state
        .lock()
        .await
        .store
        .lane_version(PROJECT, "prev-qa", 1)
        .unwrap()
        .unwrap()
        .artifact()
        .digest;
    let text_brief = format!(
        "---\nqueue:\n  complexity: low\n  reportOnly: true\n  baselineLane:\n    key: prev-qa\n    version: 1\n    digest: {explicit_digest}\n---\nCompare against v1.",
    );
    let admitted = post_as(
        &fixture.api,
        &tasks,
        &BOARD_KEY,
        &json!({"id": TASK, "brief": text_brief}),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    let row = fixture.service.task(TASK).await.unwrap();
    assert_eq!(row.task.report_task().unwrap().baselines[0].version, 1);

    let turn = fixture.reserve().await;
    let read = get_as(&fixture.api, &turn.lane("prev-qa"), turn.key()).await;
    assert_eq!(read.status(), StatusCode::OK);
    let body = json_body(read).await;
    assert_eq!(body["version"], 1);
    assert_eq!(body["document"], "part-a: 7\npart-b: 8");
    let write = put_as(
        &fixture.api,
        &turn.lane("prev-qa"),
        turn.key(),
        &json!({"version": 1, "document": "tampered"}),
    )
    .await;
    assert_eq!(write.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn report_only_pinned_baseline_survives_service_compaction() {
    let fixture = ReportFixture::new().await;
    for version in 0..25 {
        let saved = put_as(
            &fixture.api,
            &format!("/v1/planning/{PROJECT}/lanes/prev-qa"),
            &BOARD_KEY,
            &json!({
                "version": version,
                "title": "Previous QA",
                "aim": "Baseline",
                "document": format!("scorecard v{}", version + 1),
            }),
        )
        .await;
        assert_eq!(saved.status(), StatusCode::OK);
    }

    let brief = "---\nqueue:\n  complexity: low\n  reportLane: qa\n  baselineLane:\n    key: prev-qa\n    version: 1\n---\nCompare against v1.";
    let admitted = post_as(
        &fixture.api,
        &format!("/v1/planning/{PROJECT}/tasks"),
        &BOARD_KEY,
        &json!({"id": TASK, "brief": brief, "planningCommit": fixture.head}),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);

    nucleus_store::Store::compact_planning_history(
        fixture.service.storage.database(),
        i64::MAX,
        60 * 86_400_000,
    )
    .unwrap();

    let turn = fixture.reserve().await;
    let body = json_body(get_as(&fixture.api, &turn.lane("prev-qa"), turn.key()).await).await;
    assert_eq!(body["version"], 1);
    assert_eq!(body["document"], "scorecard v1");
}
