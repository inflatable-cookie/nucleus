use std::{
    future::Future,
    sync::{Mutex, OnceLock},
};

use axum::extract::{Path as RoutePath, State as ForgeState};

use super::*;
use crate::{PassOutcome, volume::gates::occupy};

const ID: &str = "terminal-comparison";
const LIST: &str = "branch list";
const COMPARE: &str = "forge comparison";
const REREAD: &str = "branch reread";

#[derive(Default)]
struct Publication {
    heads: OnceLock<(Head, Head)>,
    reads: Mutex<Vec<&'static str>>,
}

impl Publication {
    fn router(self: &Arc<Self>) -> Router {
        let repo = format!("/repos/{REPOSITORY}");
        Router::new()
            .route(
                "/graphql",
                post(|Json(request): Json<Value>| async move {
                    assert_eq!(request["variables"]["head"], format!("ns-{ID}"));
                    assert!(
                        request["query"]
                            .as_str()
                            .unwrap()
                            .contains("headRefName:$head,states:OPEN")
                    );
                    Json(json!({"data":{"repository":{"pullRequests":{"totalCount":0}}}}))
                }),
            )
            .route(
                &format!("{repo}/branches"),
                get(|ForgeState(forge): ForgeState<Arc<Self>>| async move {
                    forge.reads.lock().unwrap().push(LIST);
                    Json(json!([forge.branch()]))
                }),
            )
            .route(
                &format!("{repo}/branches/main"),
                get(|ForgeState(forge): ForgeState<Arc<Self>>| async move {
                    forge.reads.lock().unwrap().push(REREAD);
                    Json(forge.branch())
                }),
            )
            .route(
                &format!("{repo}/compare/{{pair}}"),
                get(
                    |ForgeState(forge): ForgeState<Arc<Self>>,
                     RoutePath(pair): RoutePath<String>| async move {
                        let (ancestor, tip) = forge.heads.get().unwrap();
                        assert_eq!(pair, format!("{ancestor}...{tip}"));
                        forge.reads.lock().unwrap().push(COMPARE);
                        Json(json!({"status":"ahead"}))
                    },
                ),
            )
            .with_state(Arc::clone(self))
    }

    fn branch(&self) -> Value {
        let (_, tip) = self.heads.get().unwrap();
        json!({"name":"main", "commit":{"sha":tip}})
    }
}

struct ComparisonFixture {
    fixture: Fixture,
    forge: Arc<Publication>,
    row: TaskRow,
}

impl ComparisonFixture {
    async fn new(phase: Phase, missing_tip: bool) -> Self {
        let forge = Arc::new(Publication::default());
        let fixture = fixture_service_with_forge("never", 0, forge.router()).await;
        let project = fixture.service.fixture();
        let root = project.checkout.parent().unwrap();
        git(root, &["clone", "remote.git", "publisher"]);
        let publisher = root.join("publisher");
        create_fixture_commit(&publisher, "published descendant");
        git(&publisher, &["push", "origin", "main"]);
        let tip: Head = git(&publisher, &["rev-parse", "HEAD"]).parse().unwrap();
        assert_ne!(tip, project.start);
        if !missing_tip {
            git(&project.checkout, &["fetch", "origin"]);
        }
        fixture.admit(ID, false).await;
        let worktrees = fixture.service.worktrees();
        let checkout = worktrees
            .checkout(&project.checkout, REPOSITORY, ID)
            .unwrap();
        checkout.allocate(&project.start).unwrap();
        let local = checkout.contains(&project.start, &tip);
        if missing_tip {
            assert!(
                matches!(local, Err(nucleus_work::WorkError::Git { .. })),
                "{local:?}"
            );
        } else {
            assert!(local.unwrap());
        }
        forge.heads.set((project.start, tip)).unwrap();

        let command = match phase {
            Phase::Cancelled => Command::Cancel,
            Phase::Done => Command::Done {
                reason: "No code to merge".into(),
            },
            _ => panic!("unexpected terminal phase {phase:?}"),
        };
        let row = fixture
            .service
            .command(
                ID,
                &Authority::Operator {
                    actor: "fixture".into(),
                },
                command,
            )
            .await
            .unwrap();
        assert_eq!(row.task.phase(), phase);
        assert!(row.task.pull_request().is_none());
        forge.reads.lock().unwrap().clear();
        Self {
            fixture,
            forge,
            row,
        }
    }

    async fn pass(&self) -> Vec<PassOutcome> {
        tokio::time::timeout(DEADLINE, self.fixture.service.pass())
            .await
            .expect("terminal scheduler pass completed")
            .expect("scheduler pass")
    }

    fn assert_reads(&self, reads: &[&str]) {
        assert_eq!(*self.forge.reads.lock().unwrap(), reads);
    }

    async fn assert_pending(&self, pending: bool) {
        assert_eq!(self.fixture.row(ID).await, self.row);
        let state = self.fixture.service.state.lock().await;
        assert_eq!(
            state.store.terminal_archive_pending(&self.row).unwrap(),
            pending
        );
        assert_eq!(self.fixture.checkout(ID).is_dir(), pending);
        assert!(state.store.checkout_cleanup(ID).unwrap().is_none());
    }

    async fn retire(&self, pass: impl Future<Output = Vec<PassOutcome>>, missing_tip: bool) {
        let volume = &self.fixture.service.volume;
        let (comparing, release) = volume.gates.install(ID, "comparing published heads");
        let observe = async {
            entered(comparing).await;
            self.assert_reads(&[LIST]);
            self.assert_pending(true).await;
            release.send(()).unwrap();
        };
        let (outcomes, ()) = tokio::join!(pass, observe);
        let [outcome] = outcomes.as_slice() else {
            panic!("one retirement outcome expected")
        };
        assert_eq!(outcome.task, ID);
        assert!(
            matches!(outcome.result, Ok(Action::Nothing)),
            "{:?}",
            outcome.result
        );
        if missing_tip {
            self.assert_reads(&[LIST, COMPARE, REREAD]);
        } else {
            self.assert_reads(&[LIST, REREAD]);
        }
        self.assert_pending(false).await;
    }
}

#[tokio::test]
async fn terminal_comparison_parks_until_check_returns_or_the_fallback() {
    for phase in [Phase::Cancelled, Phase::Done] {
        let case = ComparisonFixture::new(phase, false).await;
        let service = &case.fixture.service;
        let (listed, resume) = service
            .volume
            .gates
            .install(ID, "before comparing published heads");
        let hold_check = async {
            entered(listed).await;
            case.assert_reads(&[LIST]);
            let began = Instant::now();
            let check = occupy(&service.volume, Limit::Check);
            resume.send(()).unwrap();
            (check, began)
        };
        let (outcomes, (check, began)) = tokio::join!(case.pass(), hold_check);
        case.assert_reads(&[LIST]);
        assert!(
            outcomes.is_empty(),
            "permit contention is parked without a workspace failure"
        );
        case.assert_pending(true).await;
        let fallback = case.fixture.volume_fallback(ID).await;
        let three_seconds = Duration::from_secs(3);
        assert!(fallback >= began + three_seconds);
        assert!(fallback <= Instant::now() + three_seconds);

        {
            let change = occupy(&service.volume, Limit::Change);
            let mut state = service.state.lock().await;
            let take = |state: &mut crate::State, now| {
                let mut failure = None;
                let next = service.take_ready(state, now, &BTreeSet::new(), &mut failure);
                assert!(failure.is_none(), "{failure:?}");
                next
            };
            let before = fallback - Duration::from_millis(1);
            assert!(take(&mut state, before).is_none());
            drop(change);
            assert!(
                take(&mut state, before).is_none(),
                "Change release cannot wake a Check waiter"
            );
            assert_eq!(state.schedule.volume_fallback(ID), Some(fallback));
            assert!(!service.volume.available().allows(Limit::Check));
            let ready =
                take(&mut state, fallback).expect("eligible at the fallback with Check held");
            assert_eq!(ready.id, ID);
            state
                .schedule
                .defer_volume(ID, ready.priority, Limit::Check, fallback - three_seconds);
        }

        let retry = case.pass();
        tokio::pin!(retry);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut retry)
                .await
                .is_err()
        );
        case.assert_reads(&[LIST]);
        case.forge.reads.lock().unwrap().clear();
        let (observing, release_observation) = service.volume.gates.install(ID, OBSERVE);
        drop(check);
        let matching_wake = async {
            tokio::time::timeout_at(fallback, observing)
                .await
                .expect("Check release starts retirement before the fallback")
                .unwrap();
            release_observation.send(()).unwrap();
        };
        tokio::join!(case.retire(retry, false), matching_wake);
    }
}

#[tokio::test]
async fn terminal_comparison_uses_local_git_or_the_forge_for_a_missing_tip() {
    for phase in [Phase::Cancelled, Phase::Done] {
        for missing_tip in [false, true] {
            let case = ComparisonFixture::new(phase, missing_tip).await;
            case.retire(case.pass(), missing_tip).await;
        }
    }
}
