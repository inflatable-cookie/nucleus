use std::{
    fs,
    future::Future,
    os::unix::fs::MetadataExt as _,
    sync::{Mutex, OnceLock},
};

use axum::extract::{Path as RoutePath, State as ForgeState};

use super::*;
use crate::{PassOutcome, volume::gates::occupy};

const ID: &str = "terminal-comparison";
const LIST: &str = "branch list";
const COMPARE: &str = "forge comparison";
const REREAD: &str = "branch reread";
const TASK_FILE: &str = "unpublished.txt";
const TASK_BYTES: &[u8] = b"unique unpublished task bytes\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum History {
    Published,
    MissingTip,
    Diverged,
}

#[derive(Debug)]
struct PublishedHeads {
    remote: PathBuf,
    task: Head,
    advertised: Head,
}

#[derive(Default)]
struct Publication {
    heads: OnceLock<PublishedHeads>,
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
                    Json(json!([branch(
                        forge.heads.get().unwrap().advertised.as_str()
                    )]))
                }),
            )
            .route(
                &format!("{repo}/branches/main"),
                get(|ForgeState(forge): ForgeState<Arc<Self>>| async move {
                    forge.reads.lock().unwrap().push(REREAD);
                    let heads = forge.heads.get().unwrap();
                    Json(branch(&git(
                        &heads.remote,
                        &["rev-parse", "refs/heads/main"],
                    )))
                }),
            )
            .route(
                &format!("{repo}/compare/{{pair}}"),
                get(
                    |ForgeState(forge): ForgeState<Arc<Self>>,
                     RoutePath(pair): RoutePath<String>| async move {
                        let heads = forge.heads.get().unwrap();
                        assert_eq!(pair, format!("{}...{}", heads.task, heads.advertised));
                        forge.reads.lock().unwrap().push(COMPARE);
                        assert_eq!(
                            git(
                                &heads.remote,
                                &[
                                    "--no-replace-objects",
                                    "merge-base",
                                    heads.task.as_str(),
                                    heads.advertised.as_str(),
                                ],
                            ),
                            heads.task.as_str()
                        );
                        Json(json!({"status":"ahead"}))
                    },
                ),
            )
            .with_state(Arc::clone(self))
    }
}

fn branch(tip: &str) -> Value {
    json!({"name":"main", "commit":{"sha":tip}})
}

struct ComparisonFixture {
    fixture: Fixture,
    forge: Arc<Publication>,
    row: TaskRow,
}

impl ComparisonFixture {
    async fn new(phase: Phase, history: History) -> Self {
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
        if history != History::MissingTip {
            git(&project.checkout, &["fetch", "origin"]);
        }
        fixture.admit(ID, false).await;
        let worktrees = fixture.service.worktrees();
        let checkout = worktrees
            .checkout(&project.checkout, REPOSITORY, ID)
            .unwrap();
        checkout.allocate(&project.start).unwrap();
        let task_head = if history == History::Diverged {
            fs::write(checkout.path().join(TASK_FILE), TASK_BYTES).unwrap();
            git(checkout.path(), &["add", TASK_FILE]);
            create_fixture_commit(checkout.path(), "unpublished task commit");
            git(checkout.path(), &["rev-parse", "HEAD"])
                .parse()
                .unwrap()
        } else {
            project.start.clone()
        };
        let remote = root.join("remote.git");
        assert_eq!(
            git(&remote, &["rev-parse", "refs/heads/main"]),
            tip.as_str()
        );
        let bare_history = git(&remote, &["--no-replace-objects", "rev-list", "--all"]);
        assert_eq!(
            bare_history
                .lines()
                .any(|commit| commit == task_head.as_str()),
            history != History::Diverged
        );
        let local = checkout.contains(&task_head, &tip);
        match history {
            History::Published => assert!(local.unwrap()),
            History::MissingTip => assert!(
                matches!(local, Err(nucleus_work::WorkError::Git { .. })),
                "{local:?}"
            ),
            History::Diverged => assert!(!local.unwrap()),
        }
        assert!(git(checkout.path(), &["status", "--porcelain"]).is_empty());
        forge
            .heads
            .set(PublishedHeads {
                remote,
                task: task_head,
                advertised: tip,
            })
            .unwrap();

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

    async fn assert_retained(&self, reads: &[&str]) {
        self.forge.reads.lock().unwrap().clear();
        let service = &self.fixture.service;
        service
            .state
            .lock()
            .await
            .schedule
            .wake(ID, Instant::now(), Priority::Wake);
        let outcomes = self.pass().await;
        let [outcome] = outcomes.as_slice() else {
            panic!("one retention outcome expected")
        };
        assert_eq!(outcome.task, ID);
        assert!(
            matches!(outcome.result, Err(ServiceError::CheckoutRetained(_))),
            "{:?}",
            outcome.result
        );
        self.assert_reads(reads);
        assert_eq!(self.fixture.row(ID).await, self.row);
        let state = service.state.lock().await;
        assert!(state.store.terminal_archive_pending(&self.row).unwrap());
        assert!(state.store.checkout_cleanup(ID).unwrap().is_some());
        assert!(
            state
                .store
                .checkout_cleanup_resolution(ID)
                .unwrap()
                .is_none()
        );
        let trash = service.storage.work().path().join(".trash");
        assert!(!trash.try_exists().unwrap() || fs::read_dir(trash).unwrap().count() == 0);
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
        let project = self.fixture.service.fixture();
        let path = self.fixture.checkout(ID);
        assert!(
            !git(&project.checkout, &["worktree", "list", "--porcelain"])
                .contains(path.to_str().unwrap())
        );
    }
}

#[tokio::test]
async fn terminal_comparison_parks_until_check_returns_or_the_fallback() {
    for phase in [Phase::Cancelled, Phase::Done] {
        let case = ComparisonFixture::new(phase, History::Published).await;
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
            // Push the fallback an hour out: the three-second value is proven
            // above, and only the release may start the retirement now.
            let far = Instant::now() + Duration::from_hours(1);
            state
                .schedule
                .defer_volume(ID, ready.priority, Limit::Check, far - three_seconds);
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
        {
            // With the scans out of the window and the fallback an hour away,
            // the release is the only thing that can start the retirement.
            let mut state = service.state.lock().await;
            state
                .schedule
                .hold_scans_until(Instant::now() + Duration::from_hours(1));
        }
        // The pinned pass only runs when polled, so poll it while the timers
        // are re-read: the check is then eligible only through the release.
        tokio::select! {
            () = reread_timers(service, 1) => {},
            _ = &mut retry => panic!("the retirement pass ended before the release"),
        }
        drop(check);
        tokio::time::timeout(DEADLINE, async {
            while !service.volume.available().allows(Limit::Check) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the held check released its permit");
        let matching_wake = async {
            // The parked pass wakes on the release alone and starts it.
            tokio::time::timeout(DEADLINE, observing)
                .await
                .expect("Check release starts retirement")
                .unwrap();
            release_observation.send(()).unwrap();
        };
        tokio::join!(case.retire(retry, false), matching_wake);
    }
}

#[tokio::test]
async fn terminal_comparison_uses_local_git_or_the_forge_for_a_missing_tip() {
    for phase in [Phase::Cancelled, Phase::Done] {
        for history in [History::Published, History::MissingTip] {
            let case = ComparisonFixture::new(phase, history).await;
            case.retire(case.pass(), history == History::MissingTip)
                .await;
        }
    }
}

#[tokio::test]
async fn terminal_comparison_retains_unpublished_work_with_or_without_a_replacement() {
    for phase in [Phase::Cancelled, Phase::Done] {
        let case = ComparisonFixture::new(phase, History::Diverged).await;
        let heads = case.forge.heads.get().unwrap();
        let project = case.fixture.service.fixture();
        let path = case.fixture.checkout(ID);
        let original = fs::metadata(&path).unwrap();
        let registrations = || git(&project.checkout, &["worktree", "list", "--porcelain"]);
        let registered = registrations();
        assert!(registered.contains(path.to_str().unwrap()));
        let assert_checkout = || {
            let current = fs::metadata(&path).unwrap();
            assert_eq!(
                (current.dev(), current.ino()),
                (original.dev(), original.ino())
            );
            assert_eq!(fs::read(path.join(TASK_FILE)).unwrap(), TASK_BYTES);
            assert_eq!(registrations(), registered);
        };

        case.assert_retained(&[LIST]).await;
        assert_checkout();
        let tip = heads.advertised.as_str();
        let task = heads.task.as_str();
        git(&project.checkout, &["replace", "--graft", tip, task]);
        assert_eq!(git(&project.checkout, &["merge-base", task, tip]), task);
        assert_eq!(
            git(
                &project.checkout,
                &["--no-replace-objects", "merge-base", task, tip]
            ),
            project.start.as_str()
        );
        assert!(
            !git(
                &heads.remote,
                &["--no-replace-objects", "rev-list", "--all"]
            )
            .lines()
            .any(|commit| commit == task)
        );
        case.assert_retained(&[LIST]).await;
        assert_checkout();

        git(&project.checkout, &["replace", "-d", tip]);
        assert_eq!(
            git(&project.checkout, &["merge-base", task, tip]),
            project.start.as_str()
        );
        case.assert_retained(&[LIST]).await;
        assert_checkout();
    }
}

#[tokio::test]
async fn terminal_comparison_refuses_a_changed_final_tip() {
    for phase in [Phase::Cancelled, Phase::Done] {
        let case = ComparisonFixture::new(phase, History::Published).await;
        let heads = case.forge.heads.get().unwrap();
        let (comparing, release) = case
            .fixture
            .service
            .volume
            .gates
            .install(ID, "comparing published heads");
        let move_tip = async {
            entered(comparing).await;
            case.assert_reads(&[LIST]);
            git(
                &heads.remote,
                &[
                    "update-ref",
                    "refs/heads/main",
                    heads.task.as_str(),
                    heads.advertised.as_str(),
                ],
            );
            release.send(()).unwrap();
        };
        tokio::join!(case.assert_retained(&[LIST, REREAD]), move_tip);
        assert!(case.fixture.checkout(ID).is_dir());
    }
}
