use super::*;
use crate::volume::gates::occupy;

const HEALTHY: &str = "healthy";
const OTHER_REPOSITORY: &str = "fixture/other";

struct Transport {
    root: PathBuf,
    local: String,
    published: String,
}

impl Transport {
    fn install(fixture: &Fixture) -> Self {
        let checkout = fixture.service.fixture().checkout;
        let root = checkout.parent().unwrap();
        let local = git(&checkout, &["rev-parse", "refs/heads/main"]);
        git(&checkout, &["fetch", "origin"]);
        git(root, &["clone", "remote.git", "publisher"]);
        let upstream = root.join("publisher");
        create_fixture_commit(&upstream, "new published head");
        git(&upstream, &["push", "origin", "main"]);
        let published = git(&upstream, &["rev-parse", "HEAD"]);
        assert_ne!(published, local);

        let ssh = root.join("gated-ssh");
        std::fs::write(
            &ssh,
            r#"#!/bin/sh
set -eu
root=$(dirname "$0")
echo fetch >> "$root/fetches"
while test -d "$root" && test ! -f "$root/release-fetch"; do sleep 0.02; done
exec "$root/fixture-ssh" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let command = format!("'{}'", ssh.display().to_string().replace('\'', "'\\''"));
        git(&checkout, &["config", "core.sshCommand", &command]);
        Self {
            root: root.to_owned(),
            local,
            published,
        }
    }

    fn visits(&self) -> usize {
        std::fs::read_to_string(self.root.join("fetches"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn release(&self) -> std::io::Result<()> {
        std::fs::write(self.root.join("release-fetch"), "")
    }

    fn assert_started(&self, fixture: &Fixture, id: &str) {
        let checkout = fixture.service.fixture().checkout;
        assert_eq!(
            git(&checkout, &["rev-parse", "refs/heads/main"]),
            self.local
        );
        assert_eq!(
            git(&checkout, &["rev-parse", "refs/remotes/origin/main"]),
            self.published
        );
        assert_eq!(
            git(&fixture.checkout(id), &["rev-parse", "HEAD"]),
            self.published
        );
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

async fn seed_checkout_in_other_repository(fixture: &Fixture) {
    let root = fixture.service.fixture().checkout.with_file_name("other");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-b", "main"]);
    create_fixture_commit(&root, "other repository");
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:fixture/other.git",
        ],
    );
    let checkout = checkout_path(
        fixture.service.storage.work().path(),
        OTHER_REPOSITORY,
        HEALTHY,
    );
    git(
        &root,
        &[
            "worktree",
            "add",
            "-b",
            "ns-healthy",
            checkout.to_str().unwrap(),
        ],
    );
    let mut state = fixture.service.state.lock().await;
    state
        .settings
        .projects
        .as_mut()
        .unwrap()
        .projects
        .get_mut(REGISTERED_PROJECT)
        .unwrap()
        .repositories
        .push(RepositorySettings {
            origin: OTHER_REPOSITORY.into(),
            path: root,
            base: "main".into(),
            host_project: Some(HOST_PROJECT.into()),
            host_project_title: None,
            planner_threads: Vec::new(),
        });
    let (shape, _, _) = reservation(HEALTHY, Entry::Brief, &fixture.service.fixture().start);
    let task = Task::new(
        Identity {
            repository: OTHER_REPOSITORY.into(),
            ..shape.identity().clone()
        },
        "Observe a synthetic checkout".into(),
        None,
    );
    state
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    state
        .schedule
        .wake(HEALTHY, Instant::now(), Priority::Decision);
    fixture.service.wake.notify_one();
}

#[tokio::test]
async fn published_start_leaves_room_for_a_checkout_observation() {
    let mut fixture = fixture_service("never", 0).await;
    let transport = Transport::install(&fixture);
    fixture.service.state.lock().await.settings.dispatch = Some(nucleus_store::DispatchSettings {
        project_default_slots: 8,
        ..Default::default()
    });
    fixture.admit(SLOW, false).await;
    fixture.start();
    tokio::time::timeout(DEADLINE, async {
        while transport.visits() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("published-start fetch reached the local transport");

    let (checking, release_check) = fixture.service.volume.gates.install(HEALTHY, OBSERVE);
    seed_checkout_in_other_repository(&fixture).await;
    tokio::select! {
        result = checking => result.expect("healthy checkout observation entered"),
        _ = fixture.volume_fallback(HEALTHY) => panic!("published-start fetch occupied the check permit"),
    }
    release_check.send(()).unwrap();
    fixture
        .drive(HEALTHY, "healthy checkout observed", |row, _| {
            row.task.phase() == Phase::Working
        })
        .await;
    assert_eq!(transport.visits(), 1);
    assert!(!fixture.checkout(SLOW).exists());
    transport.release().expect("release local transport");
    fixture.launched(SLOW).await;
    transport.assert_started(&fixture, SLOW);
}

#[tokio::test]
async fn published_start_defers_until_change_capacity_or_the_fallback() {
    let mut fixture = fixture_service("never", 0).await;
    let transport = Transport::install(&fixture);
    let first = occupy(&fixture.service.volume, Limit::Change);
    let second = occupy(&fixture.service.volume, Limit::Change);
    fixture.admit(SLOW, false).await;

    let began = Instant::now();
    let repository = fixture.service.fixture().checkout;
    let owner = repository.to_str().unwrap();
    let fallback = tokio::time::timeout(DEADLINE, async {
        loop {
            tokio::select! {
                result = fixture.service.pass() => { result.expect("scheduler pass"); }
                () = fixture.service.volume.waiting(owner) => {
                    panic!("published-start fetch ran while change permits were occupied");
                }
            }
            let state = fixture.service.state.lock().await;
            if let Some(fallback) = state.schedule.volume_fallback(SLOW) {
                assert!(state.wait_detail(SLOW).is_none());
                break fallback;
            }
        }
    })
    .await
    .expect("published start parked for change capacity");
    assert_eq!(transport.visits(), 0);
    assert!(fallback >= began + Duration::from_secs(3));
    assert!(fallback <= Instant::now() + Duration::from_secs(3));

    {
        let check = occupy(&fixture.service.volume, Limit::Check);
        let mut state = fixture.service.state.lock().await;
        let before = fallback - Duration::from_millis(1);
        let take = |state: &mut crate::State, now| {
            fixture
                .service
                .take_ready(state, now, &BTreeSet::new(), &mut None)
        };
        assert!(take(&mut state, before).is_none());
        drop(check);
        assert!(
            take(&mut state, before).is_none(),
            "a check release cannot wake the fetch"
        );
        let ready =
            take(&mut state, fallback).expect("eligible at the fallback with both changes held");
        assert_eq!(ready.id, SLOW);
        state.schedule.defer_volume(
            SLOW,
            ready.priority,
            Limit::Change,
            fallback - crate::schedule::RETRY,
        );
        drop(ready);
        drop(first);
        let ready = take(&mut state, before).expect("a change release makes the fetch eligible");
        assert_eq!(ready.id, SLOW);
        state.schedule.wake(SLOW, Instant::now(), ready.priority);
    }

    drop(second);
    transport.release().expect("release local transport");
    fixture.start();
    fixture.launched(SLOW).await;
    transport.assert_started(&fixture, SLOW);
}
