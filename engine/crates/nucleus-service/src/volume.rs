//! Bounded access to the work volume. Each filesystem and Git call runs on its
//! own thread under a deadline, never on an async worker or under the state lock.
//! A call past its deadline may never return, and it can start no further
//! mutation. A hung read never holds back later calls. A mutation it had already
//! started holds back its owner until that mutation ends: only its end proves it
//! can no longer take effect. The owner's wait names that step and its age.

use std::{
    cell::Cell,
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use longhorn_redact::{RedactionRules, Redactor};
use nucleus_store::{StorageDirectory, StorageError};
use nucleus_work::{Checkout, Custody, WorkError};
use tokio::{
    sync::{Notify, Semaphore, SemaphorePermit, oneshot, watch},
    time,
};

use crate::{BackgroundWork, Service, ServiceError};

/// A pass step older than this is logged once.
const STUCK: Duration = Duration::from_mins(1);

#[derive(Clone, Copy)]
pub(crate) enum Limit {
    /// Checkout observations and other short calls.
    Check,
    /// Allocation, removal and scheduler fetches.
    Change,
    /// Removal uses the change deadline and also takes the retirement permit.
    Retire,
}

const CHECK_CALLERS: usize = 1;
const CHANGE_CALLERS: usize = 2;
const _: () = assert!(CHECK_CALLERS + CHANGE_CALLERS < crate::schedule::CONCURRENT_PASSES);

#[derive(Clone, Copy)]
pub(super) struct Available {
    check: bool,
    change: bool,
    retire: bool,
}

impl Available {
    pub(super) const fn allows(self, limit: Limit) -> bool {
        match limit {
            Limit::Check => self.check,
            Limit::Change => self.change,
            Limit::Retire => self.change && self.retire,
        }
    }
}

struct Permit<'a> {
    permits: Option<(SemaphorePermit<'a>, Option<SemaphorePermit<'a>>)>,
    wake: &'a Notify,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        drop(self.permits.take());
        self.wake.notify_one();
    }
}

tokio::task_local! {
    /// Present only when a scheduler lane owns the call.
    pub(super) static CONTENTION: Cell<Option<Limit>>;
}

pub(super) const fn busy(error: &WorkError) -> bool {
    matches!(error, WorkError::Storage(StorageError::VolumeBusy))
}

pub(crate) struct WorkVolume {
    pub(crate) background: BackgroundWork,
    pub(crate) check: Duration,
    pub(crate) change: Duration,
    /// The hung calls an owner may collect before further ones take turns.
    pub(crate) unreturned: usize,
    /// Past that limit, how long after a hung call an owner starts any other.
    pub(crate) spacing: Duration,
    /// How old a held step is when the log records it against a task.
    pub(crate) stuck: Duration,
    /// How many callers are waiting on a call, by owner.
    waiting: watch::Sender<BTreeMap<String, usize>>,
    /// Calls no caller waits for any more, by owner.
    abandoned: Mutex<BTreeMap<String, Hung>>,
    check_slots: Semaphore,
    change_slots: Semaphore,
    retire_slots: Semaphore,
    wake: Arc<Notify>,
    #[cfg(test)]
    pub(crate) gates: gates::Gates,
}

#[derive(Default)]
struct Hung {
    calls: Vec<Call>,
    /// When a call was last abandoned.
    latest: Option<Instant>,
}

struct Call {
    /// Shared with the call's thread until it returns.
    custody: Arc<Custody>,
    step: &'static str,
    since: Instant,
}

impl Call {
    /// The refusal this call causes while a mutation of it is still running.
    fn holding(&self) -> Option<StorageError> {
        self.custody.mutating().then_some(StorageError::CallHeld {
            step: self.step,
            since: self.since,
        })
    }
}

/// Held by the awaiting caller. Dropping it unsettled abandons the call.
struct Waiting<'a> {
    volume: &'a WorkVolume,
    owner: &'a str,
    unsettled: Option<Call>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(call) = self.unsettled.take() {
            call.custody.abandon();
            let mut owners = self.volume.abandoned();
            let hung = owners.entry(self.owner.into()).or_default();
            hung.latest = Some(Instant::now());
            hung.calls.push(call);
        }
        self.volume.waiting.send_modify(|waiting| {
            if let Some(count) = waiting.get_mut(self.owner) {
                *count -= 1;
                if *count == 0 {
                    waiting.remove(self.owner);
                }
            }
        });
    }
}

impl WorkVolume {
    pub(crate) fn new(wake: Arc<Notify>) -> Self {
        Self {
            background: BackgroundWork::default(),
            check: Duration::from_mins(2),
            change: Duration::from_mins(12),
            unreturned: 16,
            spacing: Duration::from_mins(5),
            stuck: STUCK,
            waiting: watch::Sender::default(),
            abandoned: Mutex::default(),
            check_slots: Semaphore::new(CHECK_CALLERS),
            change_slots: Semaphore::new(CHANGE_CALLERS),
            retire_slots: Semaphore::new(1),
            wake,
            #[cfg(test)]
            gates: gates::Gates::default(),
        }
    }

    pub(super) fn available(&self) -> Available {
        Available {
            check: self.check_slots.available_permits() != 0,
            change: self.change_slots.available_permits() != 0,
            retire: self.retire_slots.available_permits() != 0,
        }
    }

    fn permit(&self, limit: Limit) -> Result<Permit<'_>, StorageError> {
        let (slots, retire) = match limit {
            Limit::Check => (&self.check_slots, None),
            Limit::Change => (&self.change_slots, None),
            Limit::Retire => (
                &self.change_slots,
                Some(
                    self.retire_slots
                        .try_acquire()
                        .map_err(|_| StorageError::VolumeBusy)?,
                ),
            ),
        };
        let Ok(permit) = slots.try_acquire() else {
            if retire.is_some() {
                drop(retire);
                self.wake.notify_one();
            }
            return Err(StorageError::VolumeBusy);
        };
        Ok(Permit {
            permits: Some((permit, retire)),
            wake: &self.wake,
        })
    }

    fn abandoned(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Hung>> {
        self.abandoned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Why earlier calls keep this owner from starting another, if they do. A
    /// running mutation always does. Hung reads only slow it: past the limit
    /// each new one makes the owner wait, and calls which return cost nothing.
    pub(super) fn refusal(&self, owner: &str) -> Option<StorageError> {
        let mut owners = self.abandoned();
        let hung = owners.get_mut(owner)?;
        // A call which has returned no longer shares its custody.
        hung.calls
            .retain(|call| Arc::strong_count(&call.custody) > 1);
        hung.calls.iter().find_map(Call::holding).or_else(|| {
            let slowed = hung.calls.len() >= self.unreturned
                && hung.latest.is_some_and(|at| at.elapsed() < self.spacing);
            slowed.then_some(StorageError::VolumeUnavailable)
        })
    }

    /// Run one work-volume call for an owner: a task, a repository or a kind of
    /// housekeeping. Boxed to keep the pass futures which await it small.
    pub(crate) fn run<'a, T: Send + 'static>(
        &'a self,
        owner: &'a str,
        step: &'static str,
        limit: Limit,
        job: impl FnOnce(Arc<Custody>) -> T + Send + 'static,
    ) -> Pin<Box<impl Future<Output = Result<T, StorageError>>>> {
        let deadline = match limit {
            Limit::Check => self.check,
            Limit::Change | Limit::Retire => self.change,
        };
        self.run_with_deadline(owner, step, limit, deadline, job)
    }

    /// Run a volume call with a deadline independent of its permit class.
    pub(super) fn run_with_deadline<'a, T: Send + 'static>(
        &'a self,
        owner: &'a str,
        step: &'static str,
        limit: Limit,
        deadline: Duration,
        job: impl FnOnce(Arc<Custody>) -> T + Send + 'static,
    ) -> Pin<Box<impl Future<Output = Result<T, StorageError>>>> {
        Box::pin(async move {
            #[cfg(test)]
            let (deadline, started) = self.gates.deadline(owner, step, deadline);
            if let Some(refusal) = self.refusal(owner) {
                return Err(refusal);
            }
            let _permit = CONTENTION
                .try_with(|contention| {
                    self.permit(limit)
                        .inspect_err(|_| contention.set(Some(limit)))
                })
                .ok()
                .transpose()?;
            let _step = Step::enter(step);
            let custody = Arc::new(Custody::default());
            let running = Arc::clone(&custody);
            let (answer, answered) = oneshot::channel();
            let background = self.background.clone();
            let operation = format!("{owner} ({step})");
            #[cfg(test)]
            let job = self.gates.hold(owner, step, job);
            // A hung call keeps its thread, so it must not take one from a shared pool.
            std::thread::Builder::new()
                .name("nucleus-volume".into())
                .spawn(move || {
                    let _operation = background.start(operation);
                    let done = job(Arc::clone(&running));
                    drop(running);
                    let _ = answer.send(done);
                })?;
            self.waiting
                .send_modify(|waiting| *waiting.entry(owner.into()).or_default() += 1);
            let mut waiting = Waiting {
                volume: self,
                owner,
                unsettled: Some(Call {
                    custody,
                    step,
                    since: Instant::now(),
                }),
            };
            // Tests can start a shortened deadline only after their claim is ready.
            #[cfg(test)]
            if matches!(limit, Limit::Retire) {
                self.gates
                    .pause(owner, "starting the volume deadline")
                    .await;
            }
            // A tightened deadline starts only once its call is held.
            #[cfg(test)]
            if let Some(entered) = started {
                let _ = entered.await;
            }
            let Ok(done) = time::timeout(deadline, answered).await else {
                service_log!(
                    "{owner}: {step} did not return within {}s",
                    deadline.as_secs()
                );
                // Abandon first, so no further mutation can start after this look.
                let held = waiting.unsettled.as_ref().and_then(|call| {
                    call.custody.abandon();
                    call.holding()
                });
                return Err(held.unwrap_or(StorageError::VolumeUnavailable));
            };
            waiting.unsettled = None;
            done.map_err(|_| std::io::Error::other("a work volume call panicked").into())
        })
    }

    /// Resolve while a caller is waiting on a work-volume call for this owner.
    pub(crate) async fn waiting(&self, owner: &str) {
        let mut waiting = self.waiting.subscribe();
        // The sender lives as long as this borrow of the volume.
        let _ = waiting.wait_for(|all| all.contains_key(owner)).await;
    }
}

tokio::task_local! {
    static STEP: Cell<&'static str>;
}

/// Name the pass step in progress until this is dropped.
pub(crate) struct Step(Option<&'static str>);

impl Step {
    pub(crate) fn enter(step: &'static str) -> Self {
        Self(STEP.try_with(|current| current.replace(step)).ok())
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        if let Some(prior) = self.0 {
            let _ = STEP.try_with(|current| current.set(prior));
        }
    }
}

/// Run one task's share of the pass, logging once if it outlives the threshold.
pub(crate) async fn watched<F: Future>(task: &str, work: F) -> F::Output {
    STEP.scope(Cell::new("advancing the task"), async {
        tokio::pin!(work);
        if let Ok(done) = time::timeout(STUCK, &mut work).await {
            return done;
        }
        service_log!(
            "{task}: the pass has been stuck for {}s while {}",
            STUCK.as_secs(),
            STEP.with(Cell::get)
        );
        work.await
    })
    .await
}

impl Service {
    /// Run a checkout operation as a bounded work-volume call.
    pub(crate) async fn checkout_job<T: Send + 'static>(
        &self,
        checkout: &Checkout<'_>,
        step: &'static str,
        limit: Limit,
        operation: impl FnOnce(&Checkout<'_>) -> Result<T, WorkError> + Send + 'static,
    ) -> Result<T, WorkError> {
        let job = checkout.job(
            self.git.clone(),
            Redactor::new([], RedactionRules::common()),
            operation,
        );
        self.volume.run(checkout.task(), step, limit, job).await?
    }

    /// Read or write run scratch as a bounded work-volume call. Each write asks
    /// the custody first. A failure with the scratch root unverified is reported
    /// as the volume's.
    pub(crate) async fn scratch_job<T: Send + 'static>(
        &self,
        task: &str,
        step: &'static str,
        operation: impl FnOnce(&StorageDirectory, &Custody) -> Result<T, ServiceError> + Send + 'static,
    ) -> Result<T, ServiceError> {
        let root = self.storage.scratch().clone();
        let job = move |custody: Arc<Custody>| {
            let result = operation(&root, &custody);
            if result.is_err() {
                root.verify().map_err(WorkError::from)?;
            }
            result
        };
        self.volume
            .run(task, step, Limit::Check, job)
            .await
            .map_err(WorkError::from)?
    }
}

#[cfg(test)]
pub(crate) mod gates {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use nucleus_work::Custody;
    use tokio::sync::oneshot;

    /// A test hold: the call reports that it reached the hold, then waits.
    struct Gate {
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
        /// Take the mutation step that custody gives a real Git mutation, and
        /// keep it until release, as a mutation in progress does.
        mutating: bool,
    }

    /// A shorter deadline for one call, which starts once its hold is entered.
    struct Tight {
        deadline: Duration,
        entered: oneshot::Receiver<()>,
    }

    type Key = (String, String);

    /// Occupy a real scheduler permit while driving arbitration in a fixture.
    pub(crate) fn occupy(volume: &super::WorkVolume, limit: super::Limit) -> impl Sized + '_ {
        volume.permit(limit).expect("fixture volume permit")
    }

    #[derive(Default)]
    pub(crate) struct Gates {
        holds: Mutex<BTreeMap<Key, Gate>>,
        deadlines: Mutex<BTreeMap<Key, Tight>>,
    }

    impl Gates {
        /// Bound only the next call for this owner and step. Its deadline starts
        /// when `entered` reports that the call reached its hold, so the bound
        /// never runs against a call that has not yet begun.
        pub(crate) fn tighten(
            &self,
            owner: &str,
            step: &str,
            deadline: Duration,
            entered: oneshot::Receiver<()>,
        ) {
            self.deadlines
                .lock()
                .unwrap()
                .insert((owner.into(), step.into()), Tight { deadline, entered });
        }

        /// The deadline for a call starting now, and the entry it waits for first.
        pub(super) fn deadline(
            &self,
            owner: &str,
            step: &str,
            default: Duration,
        ) -> (Duration, Option<oneshot::Receiver<()>>) {
            match self
                .deadlines
                .lock()
                .unwrap()
                .remove(&(owner.into(), step.into()))
            {
                Some(tight) => (tight.deadline, Some(tight.entered)),
                None => (default, None),
            }
        }

        /// Hold the next call for this owner and step until its release is dropped.
        // Dropping the sender also releases the call if a test unwinds.
        pub(crate) fn install(
            &self,
            owner: &str,
            step: &str,
        ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            self.install_with(owner, step, false)
        }

        /// As [`Self::install`], but the held call is inside a mutation, as a
        /// real worktree add is between its admission and its end.
        pub(crate) fn install_mutating(
            &self,
            owner: &str,
            step: &str,
        ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            self.install_with(owner, step, true)
        }

        fn install_with(
            &self,
            owner: &str,
            step: &str,
            mutating: bool,
        ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered, waiting) = oneshot::channel();
            let (release, held) = oneshot::channel();
            assert!(
                self.holds
                    .lock()
                    .unwrap()
                    .insert(
                        (owner.into(), step.into()),
                        Gate {
                            entered,
                            release: held,
                            mutating,
                        },
                    )
                    .is_none()
            );
            (waiting, release)
        }

        fn take(&self, owner: &str, step: &str) -> Option<Gate> {
            self.holds
                .lock()
                .unwrap()
                .remove(&(owner.into(), step.into()))
        }

        pub(crate) async fn pause(&self, owner: &str, step: &str) {
            if let Some(gate) = self.take(owner, step) {
                let _ = gate.entered.send(());
                let _ = gate.release.await;
            }
        }

        pub(super) fn hold<T, Job: FnOnce(Arc<Custody>) -> T>(
            &self,
            owner: &str,
            step: &str,
            job: Job,
        ) -> impl FnOnce(Arc<Custody>) -> T + use<T, Job> {
            let gate = self.take(owner, step);
            move |custody| {
                if let Some(gate) = gate {
                    {
                        let _mutation = gate
                            .mutating
                            .then(|| custody.mutate().expect("fixture mutation admitted"));
                        let _ = gate.entered.send(());
                        let _ = gate.release.blocking_recv();
                    }
                }
                job(custody)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::tests::registry_fixture;
    use std::sync::mpsc;

    use nucleus_forge::GitHub;

    use super::*;

    const OWNER: &str = "task";
    const SOON: Duration = Duration::from_secs(5);

    #[test]
    fn change_contention_releases_partial_retirement_permit() {
        let volume = WorkVolume::new(Arc::new(Notify::new()));
        let first = volume.permit(Limit::Change).unwrap();
        let second = volume.permit(Limit::Change).unwrap();
        assert!(matches!(
            volume.permit(Limit::Retire),
            Err(StorageError::VolumeBusy)
        ));
        assert!(volume.available().allows(Limit::Check));
        drop(second);
        let retire = volume
            .permit(Limit::Retire)
            .expect("partial permit returned");
        drop(first);
        assert!(volume.available().allows(Limit::Change));
        assert!(!volume.available().allows(Limit::Retire));
        drop(retire);
        assert!(volume.available().allows(Limit::Retire));
    }

    async fn quick(volume: &WorkVolume, owner: &str) -> bool {
        volume
            .run(owner, "reading", Limit::Change, |_| ())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_hung_read_never_holds_its_owner_and_may_not_mutate_later() {
        let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
        service.volume.check = Duration::from_millis(500);
        let (read, hung) = mpsc::channel::<()>();
        let (outcome, admitted) = mpsc::channel();
        let lost = service
            .volume
            .run(OWNER, "reading", Limit::Check, move |custody| {
                let _ = hung.recv();
                let _ = outcome.send(custody.mutate().is_ok());
            });
        assert!(lost.await.is_err());
        assert!(quick(&service.volume, OWNER).await);
        drop(read);
        assert!(!admitted.recv_timeout(SOON).unwrap());
    }

    #[tokio::test]
    async fn a_stuck_mutation_holds_its_owner_until_it_ends_whatever_the_roots_do() {
        let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
        service.volume.check = Duration::from_millis(500);
        let (mutation, hung) = mpsc::channel::<()>();
        let (outcome, admitted) = mpsc::channel();
        let lost = service
            .volume
            .run(OWNER, "writing", Limit::Check, move |custody| {
                let step = custody.mutate().expect("admitted while awaited");
                let _ = hung.recv();
                drop(step);
                let _ = outcome.send(custody.mutate().is_ok());
            });
        let held = |outcome: Result<(), StorageError>| {
            matches!(
                outcome,
                Err(StorageError::CallHeld {
                    step: "writing",
                    ..
                })
            )
        };
        assert!(held(CONTENTION.scope(Cell::new(None), lost).await));
        assert!(service.volume.available().allows(Limit::Check));
        let refused = service.volume.run(OWNER, "reading", Limit::Check, |_| ());
        assert!(held(refused.await), "the refusal names the held step");
        assert!(quick(&service.volume, "another").await);

        // The work root and the unrelated scratch root each go and come back,
        // first unseen and then read while away.
        for root in [service.storage.work(), service.storage.scratch()] {
            for seen in [false, true] {
                let away = root.path().with_extension("away");
                std::fs::rename(root.path(), &away).unwrap();
                if seen {
                    assert!(root.verify().is_err());
                }
                std::fs::rename(&away, root.path()).unwrap();
                root.verify().unwrap();
                assert!(!quick(&service.volume, OWNER).await);
            }
        }

        // The old mutation resumes and ends. Only then may the owner proceed.
        drop(mutation);
        assert!(!admitted.recv_timeout(SOON).unwrap(), "no further mutation");
        time::timeout(SOON, async {
            while !quick(&service.volume, OWNER).await {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the owner resumes once the mutation ends");
    }

    #[tokio::test]
    async fn past_the_limit_hung_calls_take_turns_and_never_stop_progress() {
        let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
        service.volume.check = Duration::from_millis(10);
        service.volume.spacing = Duration::from_hours(1);
        let mut hung = Vec::new();
        for _ in 0..service.volume.unreturned {
            let (release, wait) = mpsc::channel::<()>();
            hung.push(release);
            let lost = service
                .volume
                .run(OWNER, "reading", Limit::Check, move |_| {
                    let _ = wait.recv();
                });
            assert!(lost.await.is_err());
        }
        assert!(!quick(&service.volume, OWNER).await);
        assert!(quick(&service.volume, "another").await);
        // Every earlier call is still hung when the turn comes, and calls which
        // return leave it open for the rest of a pass.
        service.volume.spacing = Duration::from_millis(200);
        time::sleep(Duration::from_millis(250)).await;
        assert!(quick(&service.volume, OWNER).await);
        assert!(quick(&service.volume, OWNER).await);
    }
}
