//! Fetch the published base and record any required local update after a merge.
//! This runs once per observed merge, beside closeout.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, PoisonError},
};

use nucleus_core::{Head, Identity};
use nucleus_store::StorageError;
use nucleus_work::WorkError;
use tokio::sync::{Mutex, mpsc};

use crate::{Service, ServiceError, event, volume::Limit};

pub(crate) struct Merges {
    landed: mpsc::UnboundedSender<(Identity, Head)>,
    /// One consumer processes landings in the order they arrived.
    due: Mutex<mpsc::UnboundedReceiver<(Identity, Head)>>,
    /// One turn per registered repository, held for each fetch into it.
    fetching: StdMutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>,
}

impl Default for Merges {
    fn default() -> Self {
        let (landed, due) = mpsc::unbounded_channel();
        Self {
            landed,
            due: Mutex::new(due),
            fetching: StdMutex::default(),
        }
    }
}

impl Merges {
    pub(crate) fn fetch_turn(&self, repository: &Path) -> Arc<Mutex<()>> {
        let mut turns = self.fetching.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(turns.entry(repository.into()).or_default())
    }

    pub(crate) fn landed(&self, task: Identity, commit: Head) {
        // The receiver lives as long as this sender.
        let _ = self.landed.send((task, commit));
    }
}

#[cfg(test)]
impl Merges {
    pub(crate) async fn due_for_test(&self) -> Vec<(Identity, Head)> {
        let mut due = self.due.lock().await;
        std::iter::from_fn(|| due.try_recv().ok()).collect()
    }
}

impl Service {
    pub(crate) async fn watch_merges(&self) {
        let mut due = self.merges.due.lock().await;
        while let Some((task, commit)) = due.recv().await {
            self.check_landing(&task, commit).await;
        }
    }

    /// Check every queued landing, as the watcher would.
    #[cfg(test)]
    pub(crate) async fn apply_merges(&self) {
        for (task, commit) in self.merges.due_for_test().await {
            self.check_landing(&task, commit).await;
        }
    }

    async fn check_landing(&self, task: &Identity, commit: Head) {
        let Err(error) = self.check_registered_base(task, commit.clone()).await else {
            return;
        };
        let reason = match error {
            ServiceError::Workspace(WorkError::Storage(StorageError::CallHeld {
                step, ..
            })) => {
                format!("{step} has not returned, so its outcome is unknown")
            }
            error => error.to_string(),
        };
        let mut audit = event("checkout_not_updated");
        audit.detail = serde_json::json!({ "commit": commit, "reason": reason }).to_string();
        let recorded = self
            .state
            .lock()
            .await
            .store
            .record_task_effect(&task.id, &audit);
        if let Err(error) = recorded {
            service_log!("{}: checkout_not_updated: {error}", task.id);
        }
    }

    async fn check_registered_base(
        &self,
        task: &Identity,
        commit: Head,
    ) -> Result<(), ServiceError> {
        let route = self.project_for(task).await?;
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &task.repository, &task.id)?;
        let base = task.base.clone();
        let turn = self.merges.fetch_turn(checkout.repository());
        self.fetch_registered(
            &checkout,
            turn.lock_owned().await,
            Limit::Check,
            move |checkout| checkout.check_landing(&base, &commit),
        )
        .await?;
        Ok(())
    }
}
