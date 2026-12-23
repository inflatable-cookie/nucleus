use std::path::Path;

use nucleus_core::{CallbackCredential, Host, LaunchInputs, RetainedThread, Role, WorkReport};
use nucleus_store::{Projects, TaskAdmissionFacts};

use super::*;
use crate::tests::{git, reserved_reviewer_with};

const TEXT: &str = "first\nsecond\nthird\nfourth\nfifth\nsixth\nseventh\neighth\nninth\ntenth\n";
const PATCHED: &str =
    "first\nsecond\nthird\nfourth\nfifth!\nsixth\nseventh\neighth\nninth\ntenth\n";

#[derive(Clone, Copy, Debug)]
enum Refresh {
    Identical,
    Character,
    Context,
    Added,
    Removed,
    Mode,
    MissingBase,
    Findings,
    FailedCheck,
    FailedCheckAndMoved,
}

fn commit(repo: &Path, message: &str) -> Head {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-m", message]);
    git(repo, &["rev-parse", "HEAD"]).parse().unwrap()
}

fn set_pull(remote: &ForgeFixture, head: &Head, base: &Head) {
    *remote.pull_changes.lock().unwrap() =
        vec![("/head/sha", json!(head)), ("/base/sha", json!(base))];
}

fn failed_check(remote: &ForgeFixture, head: &Head, base: &Head, behind: bool) {
    let mut checks = forge_checks(head);
    let graph = &mut checks["data"]["repository"]["pullRequest"];
    graph["baseRefOid"] = json!(base);
    graph["mergeStateStatus"] = json!(if behind { "BEHIND" } else { "UNSTABLE" });
    graph["statusCheckRollup"]["state"] = json!("FAILURE");
    graph["statusCheckRollup"]["contexts"]["nodes"] = json!([{
        "__typename": "StatusContext",
        "context": "verify",
        "state": "FAILURE",
        "isRequired": true,
    }]);
    *remote.graphql_reply.lock().unwrap() = Some((StatusCode::OK, checks));
}

async fn configure_pre_merge_check(service: &Service) {
    let mut state = service.state.lock().await;
    let revision = service.settings.read::<Projects>().unwrap().revision;
    service
        .publish_projects(
            &mut state,
            &revision,
            "fixture",
            "Require base refresh",
            |registry| {
                let project = registry.projects.values_mut().next().unwrap();
                project.require_up_to_date_base = true;
                project.pre_merge_check = Some("git diff --check".into());
                Ok(())
            },
        )
        .unwrap();
}

async fn reserve_worker(service: &Service) -> CallbackCredential {
    let row = service.task(TASK).await.unwrap();
    let mut task = row.task.clone();
    let pr = task.pull_request().unwrap().clone();
    let thread = task.threads().get(Role::Worker).unwrap().to_owned();
    let observation = Observation {
        forge: Observed::Known(Forge::Open {
            pr: pr.clone(),
            checks: nucleus_core::CheckState::Ready,
        }),
        workspace: Observed::Known(Workspace::Clean(pr.head)),
        host: Observed::Known(Host::Retained {
            thread: thread.clone(),
            state: RetainedThread::Queueable,
        }),
    };
    let credential = task
        .reserve_grouped_launch(
            &observation,
            LaunchInputs {
                scratch: None,
                thread,
                started_at: 3,
                input: "Run git diff --check on the refreshed head".into(),
            },
            &[6; 32],
            None,
            "fixture-group".into(),
        )
        .unwrap();
    let instance = task.run().unwrap().launch().instance.clone();
    task.record_send(&instance, 3).unwrap();
    service.save(&row, task, &event("fixture")).await.unwrap();
    credential
}

async fn report_refresh(
    service: &Service,
    remote: &ForgeFixture,
    head: &Head,
    base: &Head,
    credential: &CallbackCredential,
) -> Action {
    set_pull(remote, head, base);
    *remote.graphql_reply.lock().unwrap() = None;
    let row = service.task(TASK).await.unwrap();
    let instance = row.task.run().unwrap().launch().instance.clone();
    service
        .report(
            TASK,
            &instance,
            credential.as_bytes(),
            Report::Work(WorkReport {
                pull_request: PullRequest {
                    url: row.task.pull_request().unwrap().url.clone(),
                    head: head.clone(),
                },
                summary: Some("git diff --check passed on the refreshed head".into()),
                code_changed: None,
            }),
        )
        .await
        .unwrap();
    advance(service).await.unwrap()
}

fn move_base(repo: &Path, case: Refresh, prefix: &str) -> Head {
    let text = match case {
        Refresh::Context => TEXT.replace("fourth", "base context changed"),
        _ => TEXT.to_owned(),
    };
    std::fs::write(repo.join("patch.txt"), format!("{prefix}{text}")).unwrap();
    commit(repo, "Move base")
}

fn refresh_checkout(checkout: &Path, case: Refresh, prefix: &str, base: &Head) -> Head {
    git(checkout, &["reset", "--hard", base.as_str()]);
    let patched = match case {
        Refresh::Character => PATCHED.replace("fifth!", "fifth?"),
        Refresh::Context => PATCHED.replace("fourth", "base context changed"),
        _ => PATCHED.to_owned(),
    };
    std::fs::write(checkout.join("patch.txt"), format!("{prefix}{patched}")).unwrap();
    match case {
        Refresh::Added => std::fs::write(checkout.join("added.txt"), "added\n").unwrap(),
        Refresh::Removed => std::fs::remove_file(checkout.join("removed.txt")).unwrap(),
        Refresh::Mode => {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                checkout.join("patch.txt"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        _ => {}
    }
    let head = commit(checkout, "Apply refreshed patch");
    git(checkout, &["diff", "--check", base.as_str(), head.as_str()]);
    head
}

#[expect(
    clippy::too_many_lines,
    reason = "exercise the full review, worker and merge transitions using one fixture"
)]
async fn run_refresh(case: Refresh) {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    let (_home, service, server) = create_service(&remote).await;
    configure_pre_merge_check(&service).await;
    select_reviewer(&service, 42, "selected-reviewer");
    let project = service.fixture();
    let repo = &project.checkout;
    std::fs::write(repo.join("patch.txt"), TEXT).unwrap();
    std::fs::write(repo.join("removed.txt"), "base file\n").unwrap();
    let base = commit(repo, "Base with fixture files");
    let worktrees = service.worktrees();
    let checkout = worktrees.checkout(repo, REPOSITORY, TASK).unwrap();
    checkout.allocate(&base).unwrap();
    let path = checkout.path();
    std::fs::write(path.join("patch.txt"), PATCHED).unwrap();
    let approved = commit(path, "Original patch");
    set_pull(&remote, &approved, &base);

    let (task, credential, _) = reserved_reviewer_with(TASK, &approved, |_| LaunchInputs {
        scratch: None,
        thread: "thread:approval-reviewer".into(),
        started_at: 2,
        input: "Fixture review".into(),
    });
    let instance = task.run().unwrap().launch().instance.clone();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(&task, &event("fixture"), TaskAdmissionFacts::default())
        .unwrap();
    let decision = if matches!(case, Refresh::Findings) {
        Review::Changes
    } else {
        Review::Approve
    };
    service
        .report(
            TASK,
            &instance,
            credential.as_bytes(),
            Report::Review {
                head: approved.clone(),
                decision,
                summary: "Fixture review".into(),
                finding_titles: if decision == Review::Changes {
                    vec!["Add coverage".into()]
                } else {
                    Vec::new()
                },
                no_code_defect: false,
            },
        )
        .await
        .unwrap();
    let action = advance(&service).await.unwrap();

    let prefix = "inserted before the old context\n";
    let new_base = move_base(repo, case, prefix);
    // The base moves before the worker can publish its candidate.
    set_pull(&remote, &approved, &new_base);
    if decision == Review::Approve {
        assert_eq!(action, Action::Advance(Phase::Merging));
        *remote.compare_status.lock().unwrap() = Some("diverged");
        if matches!(case, Refresh::FailedCheck | Refresh::FailedCheckAndMoved) {
            failed_check(
                &remote,
                &approved,
                &new_base,
                matches!(case, Refresh::FailedCheckAndMoved),
            );
        }
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Advance(Phase::Working),
            "{case:?}"
        );
        let row = service.task(TASK).await.unwrap();
        let instruction = row.task.work_instruction().unwrap();
        if matches!(case, Refresh::FailedCheck) {
            assert!(
                instruction.contains("Checks that gate the merge failed"),
                "{instruction}"
            );
        } else {
            assert!(
                instruction.contains("pre-merge check (`git diff --check`)"),
                "{instruction}"
            );
        }
    } else {
        assert_eq!(action, Action::Advance(Phase::Working));
    }

    let key = reserve_worker(&service).await;
    let head = refresh_checkout(path, case, prefix, &new_base);
    let observed_base = if matches!(case, Refresh::MissingBase) {
        "a".repeat(40).parse().unwrap()
    } else {
        new_base.clone()
    };
    let action = report_refresh(&service, &remote, &head, &observed_base, &key).await;
    let row = service.task(TASK).await.unwrap();
    let history = service.history(TASK, None, 50).await.unwrap();
    let carried = history
        .iter()
        .find(|event| event.content.kind == "approval_carried_over");
    if matches!(case, Refresh::Identical) {
        assert_eq!(action, Action::Advance(Phase::Merging));
        let detail: Value = serde_json::from_str(&carried.unwrap().content.detail).unwrap();
        assert_eq!(detail["approvedHead"], json!(approved));
        assert_eq!(detail["newHead"], json!(head));
        assert_eq!(detail["baseTip"], json!(new_base));
        assert_eq!(detail["approvedPatchDigest"], detail["newPatchDigest"]);
        assert_eq!(detail["approvedPatchDigest"].as_str().unwrap().len(), 64);
        assert!(
            detail["presentation"]
                .as_array()
                .unwrap()
                .iter()
                .any(|record| record["kind"] == "approval_carried_over")
        );
        assert!(row.task.run().is_none());

        let lifecycle = crate::presentation::task_lifecycle(
            &row.task,
            &service.state.lock().await.store,
            "Merging",
            None,
            None,
            None,
        )
        .unwrap();
        let note = lifecycle
            .steps
            .iter()
            .find(|step| step.key == nucleus_core::acp::lifecycle::StepKey::Merge)
            .unwrap()
            .note
            .as_deref()
            .unwrap();
        assert!(note.contains("Approval kept: rebase left the diff unchanged"));
        assert!(note.contains(approved.as_str()) && note.contains(head.as_str()));

        remote.checks_pending.store(true, Ordering::Relaxed);
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Wait(WaitReason::ChecksPending)
        );
        assert!(remote.merges.lock().unwrap().is_empty());
        remote.checks_pending.store(false, Ordering::Relaxed);

        let prefix = "another insertion\n";
        let latest_base = move_base(repo, case, prefix);
        set_pull(&remote, &head, &latest_base);
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Advance(Phase::Working)
        );
        let key = reserve_worker(&service).await;
        let latest = refresh_checkout(path, case, prefix, &latest_base);
        assert_eq!(
            report_refresh(&service, &remote, &latest, &latest_base, &key).await,
            Action::Advance(Phase::Merging),
        );
        *remote.compare_status.lock().unwrap() = Some("ahead");
        remote
            .merge_replies
            .lock()
            .unwrap()
            .push_back(MergeReply::MergedReceipt);
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Advance(Phase::Closing)
        );
        assert_eq!(
            *remote.merges.lock().unwrap(),
            vec![json!({"merge_method": "merge", "sha": latest})]
        );
        assert_eq!(
            remote.posts.lock().unwrap().len(),
            1,
            "only the original reviewer published"
        );
    } else {
        assert_eq!(action, Action::Advance(Phase::Reviewing), "{case:?}");
        assert!(carried.is_none(), "{case:?}");
        assert_eq!(row.task.pull_request().unwrap().head, head);
        assert!(row.task.run().is_none());
        assert!(remote.merges.lock().unwrap().is_empty());
    }
    server.abort();
}

#[tokio::test]
async fn identical_base_refreshes_carry_approval_and_wait_for_checks() {
    Box::pin(run_refresh(Refresh::Identical)).await;
}

#[tokio::test]
async fn changed_unreadable_or_out_of_scope_refreshes_require_full_review() {
    for case in [
        Refresh::Character,
        Refresh::Context,
        Refresh::Added,
        Refresh::Removed,
        Refresh::Mode,
        Refresh::MissingBase,
        Refresh::Findings,
        Refresh::FailedCheck,
        Refresh::FailedCheckAndMoved,
    ] {
        Box::pin(run_refresh(case)).await;
    }
}

fn github_review_json(author_id: u64, commit_id: &Head, state: &str, body: &str) -> Value {
    let review_url = format!("https://github.com/{REPOSITORY}/pull/1#pullrequestreview-17");
    let pull_api_url = format!("https://api.github.com/repos/{REPOSITORY}/pulls/1");
    json!({
        "id": 17,
        "node_id": "PRR_kwDOFixture17",
        "user": {
            "login": "review-fixture",
            "id": author_id,
            "node_id": "U_kgDOFixture",
            "type": "User",
            "site_admin": false,
        },
        "body": body,
        "state": state,
        "html_url": review_url,
        "pull_request_url": pull_api_url,
        "author_association": "COLLABORATOR",
        "submitted_at": "2026-12-23T00:09:28Z",
        "commit_id": commit_id,
        "_links": {
            "html": { "href": review_url },
            "pull_request": { "href": pull_api_url },
        },
    })
}

async fn approve_initial_patch(
    service: &Service,
    remote: &ForgeFixture,
) -> (Head, std::path::PathBuf, String) {
    select_reviewer(service, 42, "selected-reviewer");
    let project = service.fixture();
    let repo = &project.checkout;
    std::fs::write(repo.join("patch.txt"), TEXT).unwrap();
    let base = commit(repo, "Base with fixture file");
    let worktrees = service.worktrees();
    let checkout = worktrees.checkout(repo, REPOSITORY, TASK).unwrap();
    checkout.allocate(&base).unwrap();
    let path = checkout.path().to_path_buf();
    std::fs::write(path.join("patch.txt"), PATCHED).unwrap();
    let approved = commit(&path, "Original patch");
    set_pull(remote, &approved, &base);

    let (task, credential, _) = reserved_reviewer_with(TASK, &approved, |_| LaunchInputs {
        scratch: None,
        thread: "thread:approval-reviewer".into(),
        started_at: 2,
        input: "Fixture review".into(),
    });
    let instance = task.run().unwrap().launch().instance.clone();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(&task, &event("fixture"), TaskAdmissionFacts::default())
        .unwrap();
    service
        .report(
            TASK,
            &instance,
            credential.as_bytes(),
            Report::Review {
                head: approved.clone(),
                decision: Review::Approve,
                summary: "Fixture review".into(),
                finding_titles: Vec::new(),
                no_code_defect: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        advance(service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    let original_body = remote.remote.lock().unwrap().as_ref().unwrap()["body"]
        .as_str()
        .unwrap()
        .to_owned();
    (approved, path, original_body)
}

#[tokio::test]
async fn carried_approval_verifies_rebased_review_commit_and_rejects_mismatches() {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    let (_home, service, server) = create_service(&remote).await;
    configure_pre_merge_check(&service).await;
    let (approved, path, original_body) = approve_initial_patch(&service, &remote).await;

    let prefix = "inserted before the old context\n";
    let new_base = move_base(&service.fixture().checkout, Refresh::Identical, prefix);
    set_pull(&remote, &approved, &new_base);
    *remote.compare_status.lock().unwrap() = Some("diverged");
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Working)
    );

    let key = reserve_worker(&service).await;
    let carried = refresh_checkout(&path, Refresh::Identical, prefix, &new_base);
    assert_eq!(
        report_refresh(&service, &remote, &carried, &new_base, &key).await,
        Action::Advance(Phase::Merging)
    );
    *remote.compare_status.lock().unwrap() = Some("ahead");

    let third_head: Head = "c".repeat(40).parse().unwrap();
    for (label, mutated) in [
        (
            "third head",
            github_review_json(42, &third_head, "APPROVED", &original_body),
        ),
        (
            "different author",
            github_review_json(99, &carried, "APPROVED", &original_body),
        ),
        (
            "non-APPROVED state",
            github_review_json(42, &carried, "COMMENTED", &original_body),
        ),
        (
            "changed body",
            github_review_json(
                42,
                &carried,
                "APPROVED",
                &format!("{original_body}\nedited"),
            ),
        ),
    ] {
        *remote.remote.lock().unwrap() = Some(mutated);
        assert!(
            matches!(
                advance(&service).await,
                Err(ServiceError::ReviewPublication(
                    PublicationError::Unverified
                ))
            ),
            "{label} must fail as Unverified"
        );
        assert!(
            remote.merges.lock().unwrap().is_empty(),
            "{label} must not merge"
        );
    }

    // After force-pushing the rebase, GitHub reports the original review with
    // `commit_id` moved to the carried head.
    *remote.remote.lock().unwrap() =
        Some(github_review_json(42, &carried, "APPROVED", &original_body));
    remote
        .merge_replies
        .lock()
        .unwrap()
        .push_back(MergeReply::MergedReceipt);
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Closing)
    );
    assert_eq!(
        *remote.merges.lock().unwrap(),
        vec![json!({"merge_method": "merge", "sha": carried})]
    );
    assert_eq!(remote.posts.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn uncarried_approval_rejects_review_moved_to_another_head() {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    let (_home, service, server) = create_service(&remote).await;
    let (_approved, _path, original_body) = approve_initial_patch(&service, &remote).await;

    let other_head: Head = "b".repeat(40).parse().unwrap();
    *remote.remote.lock().unwrap() = Some(github_review_json(
        42,
        &other_head,
        "APPROVED",
        &original_body,
    ));
    assert!(matches!(
        advance(&service).await,
        Err(ServiceError::ReviewPublication(
            PublicationError::Unverified
        ))
    ));
    assert!(remote.merges.lock().unwrap().is_empty());
    server.abort();
}
