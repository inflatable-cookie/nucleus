use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::volume::Limit;

const OBSERVE: &str = "observing the task checkout";
const ALLOCATE: &str = "allocating the task checkout";
const RETIRE: &str = "removing the task checkout";

mod published_fetch;
mod terminal_comparison;

impl Fixture {
    async fn detached_retirement(&self, id: &str) {
        self.admit(id, false).await;
        let checkout = self.checkout(id);
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::set_permissions(checkout, std::fs::Permissions::from_mode(0o700)).unwrap();
        self.service
            .command(
                id,
                &Authority::Operator {
                    actor: "fixture".into(),
                },
                Command::Cancel,
            )
            .await
            .unwrap();
    }

    pub(super) async fn volume_fallback(&self, id: &str) -> Instant {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let state = self.service.state.lock().await;
                if let Some(at) = state.schedule.volume_fallback(id) {
                    assert_ne!(state.wait_reason(id), Some(WaitReason::WorkspaceUnknown));
                    assert!(
                        state.wait_detail(id).is_none(),
                        "{id} has a false wait detail"
                    );
                    return at;
                }
                drop(state);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("task deferred for a volume permit")
    }

    async fn seed_releasable_prerequisite(&self, id: &str) -> i64 {
        let head = &self.service.fixture().start;
        let (shape, _, seen) = reservation(id, Entry::Brief, head);
        let mut task = Task::new(shape.identity().clone(), "Synthetic dependent".into(), None);
        assert_eq!(task.reconcile(&seen), Action::Advance(Phase::Working));
        let prerequisite = Task::new(
            nucleus_core::Identity {
                id: "prerequisite".into(),
                reference: "prerequisite".into(),
                ..task.identity().clone()
            },
            "Synthetic prerequisite".into(),
            None,
        );
        let mut stored = serde_json::to_value(prerequisite).unwrap();
        stored["phase"] = json!("done");
        let prerequisite: Task = serde_json::from_value(stored).unwrap();

        let mut state = self.service.state.lock().await;
        for task in [&task, &prerequisite] {
            state
                .store
                .create_with_facts(
                    task,
                    &event("fixture"),
                    nucleus_store::TaskAdmissionFacts::default(),
                )
                .unwrap();
        }
        let done = state.store.row("prerequisite").unwrap().unwrap();
        state
            .store
            .set_archive_settled("prerequisite", done.version, true)
            .unwrap();
        let version = state.store.row(id).unwrap().unwrap().version;
        let waiting = state
            .store
            .edit_dependencies(
                id,
                version,
                nucleus_store::DependencyEdit::Wait {
                    ids: &["prerequisite".into()],
                    reason: "Wait for the synthetic prerequisite",
                },
                &event("fixture_wait"),
                &mut |_| false,
            )
            .unwrap();
        state.schedule.wake(id, Instant::now(), Priority::Decision);
        self.service.wake.notify_one();
        waiting
    }
}

async fn entered(gate: tokio::sync::oneshot::Receiver<()>) {
    tokio::time::timeout(DEADLINE, gate)
        .await
        .expect("scheduler reached the volume call")
        .expect("volume call entered the barrier");
}

#[tokio::test]
async fn stalled_changes_leave_room_for_observation_and_non_volume_work() {
    let mut fixture = fixture_service("never", 0).await;
    fixture.service.state.lock().await.settings.dispatch = Some(nucleus_store::DispatchSettings {
        heavy_slots: 8,
        total_slots: 8,
        project_default_slots: 8,
        ..Default::default()
    });
    let gates = &fixture.service.volume.gates;
    let (retiring, release_retirement) = gates.install("retiring", RETIRE);
    let (other_retirement, release_other_retirement) = gates.install("other-retirement", RETIRE);
    let (allocating, release_allocation) = gates.install("allocating", ALLOCATE);
    let (checking, release_check) = gates.install("checking", OBSERVE);
    fixture.detached_retirement("retiring").await;
    fixture.start();
    entered(retiring).await;

    // A second retirement contends even with a change permit free.
    fixture.detached_retirement("other-retirement").await;
    fixture.volume_fallback("other-retirement").await;
    assert!(fixture.service.volume.available().allows(Limit::Change));
    assert!(!fixture.service.volume.available().allows(Limit::Retire));

    fixture.admit("healthy-allocation", false).await;
    fixture.launched("healthy-allocation").await;
    fixture.assert_one_checkout("healthy-allocation");
    assert!(fixture.checkout("retiring").is_dir());

    fixture.admit("allocating", false).await;
    entered(allocating).await;
    assert!(!fixture.service.volume.available().allows(Limit::Change));
    fixture.admit("observation", false).await;
    fixture
        .drive("observation", "checkout observation", |row, _| {
            row.task.phase() == Phase::Working
        })
        .await;
    assert!(!fixture.checkout("allocating").exists());
    fixture.admit("checking", false).await;
    entered(checking).await;
    assert!(!fixture.service.volume.available().allows(Limit::Check));

    // All three volume permits are occupied. Releasing the persisted
    // prerequisite uses neither checkout observation nor run scratch.
    let waiting = fixture.seed_releasable_prerequisite("non-volume").await;
    fixture
        .drive("non-volume", "prerequisite released", |row, _| {
            row.version > waiting
        })
        .await;
    let (status, body) = fixture
        .request(Method::GET, "/v1/tasks/non-volume", false, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["dependencyStatus"]["prerequisiteWait"]["releasedAtMs"].is_i64(),
        "{body}"
    );
    assert!(fixture.checkout("retiring").exists());
    assert!(!fixture.checkout("allocating").exists());
    assert_eq!(fixture.row("checking").await.task.phase(), Phase::Queued);

    // Keep the check stalled while releasing the allocation. Retirement
    // still requires the separate retirement permit.
    release_allocation.send(()).unwrap();
    assert!(!fixture.service.volume.available().allows(Limit::Retire));
    release_check.send(()).unwrap();
    release_retirement.send(()).unwrap();
    entered(other_retirement).await;
    release_other_retirement.send(()).unwrap();
    fixture
        .drive("other-retirement", "checkout removed", |_, _| {
            !fixture.checkout("other-retirement").exists()
        })
        .await;
}

#[tokio::test]
async fn check_contention_defers_retirement_before_claiming_the_process_sweep() {
    let mut fixture = fixture_service("never", 0).await;
    let gates = &fixture.service.volume.gates;
    let (before_sweep, resume_sweep) = gates.install("retiring", "before process sweep");
    let (mut retiring, release_retirement) = gates.install("retiring", RETIRE);
    let (checking, release_check) = gates.install("checking", OBSERVE);
    fixture.detached_retirement("retiring").await;
    fixture.start();
    entered(before_sweep).await;

    fixture.admit("checking", false).await;
    entered(checking).await;
    resume_sweep.send(()).unwrap();
    tokio::select! {
        _ = fixture.volume_fallback("retiring") => {}
        result = &mut retiring => panic!("retirement reached its volume call during contention: {result:?}"),
    }
    assert!(fixture.checkout("retiring").is_dir());
    let sweep_events = || async {
        fixture
            .service
            .history("retiring", None, 30)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.content.kind.starts_with("checkout_process_sweep"))
            .map(|entry| (entry.content.kind, entry.content.detail))
            .collect::<Vec<_>>()
    };
    assert!(
        sweep_events().await.is_empty(),
        "contention leaves the sweep unclaimed"
    );

    release_check.send(()).unwrap();
    entered(retiring).await;
    assert_eq!(
        sweep_events().await,
        [("checkout_process_sweep".into(), String::new())]
    );
    release_retirement.send(()).unwrap();
    fixture
        .drive("retiring", "checkout removed", |_, _| {
            !fixture.checkout("retiring").exists()
        })
        .await;
}

#[tokio::test]
async fn a_check_retries_on_matching_release_and_has_a_three_second_fallback() {
    let mut fixture = fixture_service("never", 0).await;
    let gates = &fixture.service.volume.gates;
    let (held, release) = gates.install("held-check", OBSERVE);
    let (matched, release_matched) = gates.install("matching", OBSERVE);
    fixture.admit("held-check", false).await;
    fixture.start();
    entered(held).await;

    let began = Instant::now();
    fixture.admit("matching", false).await;
    let fallback = fixture.volume_fallback("matching").await;
    let three_seconds = Duration::from_secs(3);
    assert!(fallback >= began + three_seconds);
    assert!(fallback <= Instant::now() + three_seconds);
    // Pushed out below, once the three-second value has been checked.
    let far = Instant::now() + Duration::from_hours(1);
    {
        let mut state = fixture.service.state.lock().await;
        // The real arbiter can select this stored task at the fallback even
        // with no check permit. Hold the state lock so no pass dispatches it.
        let before = fallback - Duration::from_millis(1);
        let available = &fixture.service.volume;
        assert!(!available.available().allows(Limit::Check));
        let mut failure = None;
        let visited = BTreeSet::new();
        assert!(
            fixture
                .service
                .take_ready(&mut state, before, &visited, &mut failure)
                .is_none()
        );
        let ready = fixture
            .service
            .take_ready(&mut state, fallback, &visited, &mut failure)
            .expect("eligible exactly at the fallback");
        assert_eq!(ready.id, "matching");
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(
            state.store.row("matching").unwrap().unwrap().task.phase(),
            Phase::Queued
        );
        // The three-second value is proven above. From here the fallback is
        // an hour away, so no real pass can retry the task by deadline and only
        // a release can start its check. Restore the entry at that fallback.
        state.schedule.defer_volume(
            "matching",
            ready.priority,
            Limit::Check,
            far - crate::schedule::RETRY,
        );
    }

    // Release unrelated change permits without any other scheduler wakes.
    // If a release caused another attempt, it would reset this deadline.
    for _ in 0..8 {
        crate::volume::CONTENTION
            .scope(
                std::cell::Cell::new(None),
                fixture.service.volume.run(
                    "unrelated-change",
                    "fixture unrelated work",
                    Limit::Change,
                    |_| (),
                ),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut state = fixture.service.state.lock().await;
        assert!(
            fixture
                .service
                .take_ready(&mut state, Instant::now(), &BTreeSet::new(), &mut None)
                .is_none()
        );
        assert_eq!(state.schedule.volume_fallback("matching"), Some(far));
        assert_eq!(state.wait_reason("matching"), None);
    }

    // Hold the state lock across the release: no pass runs until the check is
    // observed eligible, and with the fallback an hour away only the release
    // can make it eligible.
    {
        let mut state = fixture.service.state.lock().await;
        release.send(()).unwrap();
        tokio::time::timeout(DEADLINE, async {
            while !fixture.service.volume.available().allows(Limit::Check) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the held check released its permit");
        let ready = fixture
            .service
            .take_ready(&mut state, Instant::now(), &BTreeSet::new(), &mut None)
            .expect("the release makes the matching check due");
        assert_eq!(ready.id, "matching");
        state
            .schedule
            .wake("matching", Instant::now(), ready.priority);
    }
    // The real pass starts it: the release is the only thing that can.
    tokio::time::timeout(DEADLINE, matched)
        .await
        .expect("matching release starts the next check")
        .unwrap();
    // Reaching the volume call and dispatching a run are distinct.
    assert_eq!(fixture.row("matching").await.task.phase(), Phase::Queued);
    release_matched.send(()).unwrap();
    fixture.launched("matching").await;
}
