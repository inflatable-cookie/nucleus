//! The published base and registered checkout following merged tasks.

use super::*;

/// A clean registered checkout level with its origin, tracking `shared`.
async fn level() -> (Registered, Head) {
    let mut registered = registered().await;
    git(&registered.checkout, &["checkout", "--quiet", "tracked"]);
    std::fs::remove_file(registered.checkout.join("untracked")).expect("clean");
    let start = registered.merge("shared", "first\n");
    git(
        &registered.checkout,
        &["pull", "--quiet", "--ff-only", "origin", "main"],
    );
    registered.local = start.clone();
    (registered, start)
}

impl Registered {
    /// Publish a commit which writes one file, as a merged pull request would.
    fn merge(&self, file: &str, text: &str) -> Head {
        std::fs::write(self.publisher.join(file), text).expect("published file");
        git(&self.publisher, &["add", file]);
        self.publish(file)
    }

    async fn update(&self, id: &str, commit: &Head) -> Vec<String> {
        self.landed(id, commit).await;
        self.service.apply_merges().await;
        self.refusals(id).await
    }

    async fn close_landing(&self, id: &str, merged: &Head) {
        let row = self.seed(id).await;
        let pr = nucleus_core::PullRequest {
            url: format!("https://github.com/{REPOSITORY}/pull/1"),
            head: merged.clone(),
        };
        let mut merging = serde_json::to_value(&row.task).expect("stored task");
        merging["phase"] = serde_json::json!("merging");
        merging["pr"] = serde_json::to_value(&pr).expect("pull request");
        merging["verdict"] = serde_json::json!({"reviewed": {
            "head": merged, "decision": "approve", "summary": "Synthetic approval.",
        }});
        let merging: Task = serde_json::from_value(merging).expect("merging task");
        self.service
            .save(&row, merging, &event("fixture"))
            .await
            .expect("merging row");
        let observation = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(Forge::Merged {
                pr,
                commit: merged.clone(),
            }),
            workspace: Observed::Known(Workspace::Absent),
        };
        for phase in [Phase::Closing, Phase::Done] {
            let row = self.service.task(id).await.expect("task row");
            let mut next = row.task.clone();
            if phase == Phase::Closing {
                let action = nucleus_core::decide(&next, &observation);
                self.service
                    .apply(&row, &observation, action)
                    .await
                    .expect("merge observed");
            } else {
                assert!(next.finish_close(&observation));
                let mut audit = event("closed_checkout_absent");
                crate::presentation::note_merge(&mut audit, &observation.forge);
                self.service.save(&row, next, &audit).await.expect("closed");
            }
            assert_eq!(self.service.task(id).await.unwrap().task.phase(), phase);
        }
    }

    async fn refusals(&self, id: &str) -> Vec<String> {
        let state = self.service.state.lock().await;
        let events = state.store.history(id, None, 50).expect("history");
        events
            .into_iter()
            .filter(|event| event.content.kind == "checkout_not_updated")
            .map(|event| event.content.detail)
            .collect()
    }

    fn at(&self, revision: &str) -> Head {
        head(&self.checkout, revision)
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.checkout.join(file)).expect("checkout file")
    }
}

fn deferred(registered: &Registered, history: &[String], commit: &Head) {
    let [detail] = history else {
        panic!("expected one checkout_not_updated event, got {history:?}");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(detail).expect("audit detail"),
        serde_json::json!({
            "commit": commit.as_str(),
            "reason": "local advancement is deferred to avoid racing a branch switch. Update the registered checkout's base manually.",
        }),
    );
    assert_eq!(registered.at("refs/remotes/origin/main"), *commit);
}

#[tokio::test]
async fn the_checked_out_base_stays_put_until_the_operator_updates_it() {
    let (registered, start) = level().await;
    let merged = registered.merge("shared", "second\n");
    let index = registered.checkout.join(".git/index");
    let before = std::fs::read(&index).expect("initial index");
    deferred(
        &registered,
        &registered.update("behind", &merged).await,
        &merged,
    );
    assert_eq!(registered.at("HEAD"), start);
    assert_eq!(registered.at("refs/heads/main"), start);
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert_eq!(registered.read("shared"), "first\n");

    // A later observation of a landing the operator already holds is quiet.
    git(
        &registered.checkout,
        &["merge", "--ff-only", merged.as_str()],
    );
    assert!(registered.update("caught-up", &merged).await.is_empty());
    assert_eq!(registered.at("HEAD"), merged);
    assert_eq!(registered.read("shared"), "second\n");
}

#[tokio::test]
async fn an_unpublished_merge_commit_never_reaches_the_base() {
    let (registered, start) = level().await;
    git(
        &registered.checkout,
        &["checkout", "--quiet", "-b", "unpublished"],
    );
    create_fixture_commit(&registered.checkout, "unpublished");
    let unpublished = registered.at("HEAD");
    git(&registered.checkout, &["checkout", "--quiet", "main"]);
    let history = registered.update("unpublished", &unpublished).await;
    assert_eq!(history.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&history[0]).expect("audit detail"),
        serde_json::json!({
            "commit": unpublished.as_str(),
            "reason": "the published base does not contain the merged commit",
        }),
    );
    assert_eq!(registered.at("HEAD"), start);
}

#[tokio::test]
async fn a_merge_closes_and_defers_the_local_base_across_a_branch_switch() {
    let (registered, start) = level().await;
    let checkout = &registered.checkout;
    let admin = checkout.join(".git");
    let merged = registered.merge("ignored", "published\n");
    git(&registered.publisher, &["tag", "published-tag"]);
    git(
        &registered.publisher,
        &["push", "--quiet", "origin", "published-tag"],
    );
    git(checkout, &["branch", "side"]);
    git(checkout, &["branch", "mirror"]);
    git(checkout, &["tag", "local-tag"]);
    git(
        checkout,
        &["update-ref", "refs/remotes/origin/stale", start.as_str()],
    );
    git(checkout, &["config", "fetch.prune", "true"]);
    git(checkout, &["config", "fetch.pruneTags", "true"]);
    git(
        checkout,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/main:refs/heads/mirror",
        ],
    );
    std::fs::write(checkout.join("shared"), "staged\n").expect("staged edit");
    git(checkout, &["add", "shared"]);
    std::fs::write(checkout.join("shared"), "working edit\n").expect("unstaged edit");
    std::fs::write(checkout.join("untracked"), "untracked\n").expect("untracked file");
    std::fs::write(admin.join("info/exclude"), "ignored\n").expect("ignore rule");
    std::fs::write(checkout.join("ignored"), "local ignored\n").expect("ignored file");
    let refs = || {
        git(
            checkout,
            &[
                "for-each-ref",
                "refs/heads",
                "refs/tags",
                "refs/remotes/origin/stale",
            ],
        )
    };
    let local_refs = refs();
    // Switch while the real fetch holds its tracking-ref transaction open.
    let hook = admin.join("hooks/reference-transaction");
    std::fs::write(
        &hook,
        r#"#!/bin/sh
set -eu
if test "$1" = prepared && grep -q ' refs/remotes/origin/main$'; then
    git -c core.hooksPath=/dev/null switch --quiet side
    cp .git/index .git/index-after-switch
fi
"#,
    )
    .expect("branch-switch hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))
        .expect("executable hook");

    let index = std::fs::read(admin.join("index")).expect("index before closeout");
    registered.close_landing("observed", &merged).await;
    assert_eq!(std::fs::read(admin.join("index")).unwrap(), index);
    assert!(!admin.join("index-after-switch").exists());
    assert_eq!(refs(), local_refs);

    registered.service.apply_merges().await;
    deferred(&registered, &registered.refusals("observed").await, &merged);
    assert_eq!(git(checkout, &["symbolic-ref", "HEAD"]), "refs/heads/side");
    assert_eq!(refs(), local_refs);
    assert_eq!(
        std::fs::read(admin.join("index")).unwrap(),
        std::fs::read(admin.join("index-after-switch")).expect("switch ran during fetch"),
    );
    assert_eq!(git(checkout, &["show", ":shared"]), "staged");
    assert_eq!(registered.read("shared"), "working edit\n");
    assert_eq!(registered.read("untracked"), "untracked\n");
    assert_eq!(registered.read("ignored"), "local ignored\n");

    // The operator returns to the configured branch without updating it.
    git(checkout, &["switch", "--quiet", "main"]);
    let next = registered.dependent("next", "observed").await;
    assert_eq!(
        registered.allocate(&next).await.expect("task start"),
        Some(Workspace::Clean(merged)),
    );
    assert_eq!(registered.at("refs/heads/main"), start);
    assert_eq!(registered.at("HEAD"), start);
}

#[tokio::test]
async fn the_service_watcher_fetches_and_records_a_deferred_landing() {
    let (registered, start) = level().await;
    let merged = registered.merge("shared", "second\n");
    registered.landed("watched", &merged).await;
    let applied = async {
        while registered.refusals("watched").await.is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        () = registered.service.watch_merges() => panic!("the watcher stopped"),
        done = tokio::time::timeout(Duration::from_secs(20), applied) => done.expect("applied"),
    }
    deferred(&registered, &registered.refusals("watched").await, &merged);
    assert_eq!(registered.at("HEAD"), start);
}

#[tokio::test]
async fn post_merge_fetch_keeps_check_routing_and_runs_outside_scheduler_quota() {
    use crate::volume::{CONTENTION, Limit, gates::occupy};

    let (registered, start) = level().await;
    let merged = registered.merge("shared", "second\n");
    let check = occupy(&registered.service.volume, Limit::Check);
    let contention = std::cell::Cell::new(None);
    CONTENTION
        .scope(contention, async {
            registered.update("scoped", &merged).await;
            assert!(CONTENTION.with(|limit| matches!(limit.get(), Some(Limit::Check))));
        })
        .await;
    assert_eq!(registered.at("refs/remotes/origin/main"), start);

    // The actual watcher runs without a scheduler lane, even with Check occupied.
    deferred(
        &registered,
        &registered.update("unscoped", &merged).await,
        &merged,
    );
    assert_eq!(registered.at("HEAD"), start);
    drop(check);
}
