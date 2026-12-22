//! Per-pass custody evidence: process inventory, send accounting and quiet checks.

use super::{
    Arc, Binding, HostError, Inventory, Ordering, PassEvidence, Path, PathBuf, Projection,
    ProviderLimit, Role, RunRouting, ServerRuntime, T3Pass, Task, ThreadFence, Wire, process,
};

impl T3Pass<'_> {
    pub(super) fn terminal_limit(
        &self,
        thread: &Projection,
        message: &str,
        routing: Option<&RunRouting>,
    ) -> Option<ProviderLimit> {
        let mut limit = thread.provider_limit(message)?;
        if let Some(routing) = routing
            && limit
                .reset_at_ms
                .is_none_or(|reset| reset <= limit.ended_at_ms)
        {
            limit.reset_at_ms = self
                .host
                .cached_profile_catalog()
                .and_then(|catalog| catalog.exhausted_reset(routing, limit.ended_at_ms));
        }
        Some(limit)
    }

    /// Scope custody to the task's recorded roles, run scratch and external test temp.
    #[must_use]
    pub fn for_task(&self, task: &Task, run_roots: [Option<PathBuf>; 2]) -> Self {
        Self {
            host: self.host,
            evidence: self.current_evidence(),
            scratch: self.scratch,
            run_roots,
            role_threads: [Role::Worker, Role::Reviewer]
                .map(|role| task.threads().get(role).map(str::to_owned)),
        }
    }

    /// The pass's shared evidence for its next task. Passes run beside each
    /// other, and another may have sent this task's run since this one began,
    /// so a census begun before any such send is taken again. A pass's own
    /// send still bars its later census.
    pub(super) fn current_evidence(&self) -> Arc<PassEvidence> {
        let sends = self.host.sends.load(Ordering::Acquire);
        // Only a fixture pass has no scratch, and its census is given.
        if sends == self.evidence.sends
            || self.scratch.is_none()
            || self.evidence.sent.load(Ordering::Acquire)
        {
            return Arc::clone(&self.evidence);
        }
        Arc::new(PassEvidence {
            profiles: self.evidence.profiles.clone(),
            sends,
            ..PassEvidence::default()
        })
    }

    pub(super) async fn quiet(
        &self,
        binding: &Binding,
        thread: &str,
        projection: Option<&Projection>,
    ) -> Result<bool, HostError> {
        if let Some(view) = projection.filter(|projection| !projection.deleted())
            && !self
                .host
                .projection_quiet(thread, view, |row| binding.matches_shell_row(row))
                .await?
        {
            return Ok(false);
        }
        self.writers_quiet(binding, thread).await
    }

    pub(super) async fn quiet_stop(
        &self,
        wire: &Wire,
        thread: &str,
        projection: Option<&Projection>,
        fence: &ThreadFence,
    ) -> Result<bool, HostError> {
        if let Some(view) = projection.filter(|projection| !projection.deleted())
            && (view.has_pending_request()
                || !self
                    .host
                    .stopped_projection_quiet(thread, view, wire, fence)
                    .await?)
        {
            return Ok(false);
        }
        Ok(self.writers_quiet(&wire.binding, thread).await?
            && self.host.rpc.same_thread(thread, fence))
    }

    async fn writers_quiet(&self, binding: &Binding, thread: &str) -> Result<bool, HostError> {
        let inventory = self.process_inventory().await?;
        let checkout = Path::new(&binding.worktree_path);
        let mut runtime = inventory.standing_pids(thread);
        for sibling in self
            .role_threads
            .iter()
            .flatten()
            .filter(|id| *id != thread)
        {
            let helpers = inventory.bound_helpers(checkout, sibling);
            if !helpers.is_empty()
                && self.host.quiet_row_at(sibling, 0, |row| {
                    row["deletedAt"].is_null() && binding.matches_shell_row(row)
                })
            {
                runtime.extend(helpers);
            }
        }
        let [scratch, test_temp] = self.run_roots.each_ref().map(Option::as_deref);
        let roots = [Some(checkout), scratch, test_temp];
        process::verify_custody_roots(&roots)
            .await
            .map_err(process::coverage_error)?;
        Ok(inventory.writer(&roots, &runtime)?.is_none())
    }

    pub(super) fn mark_sent(&self) {
        self.evidence.sent.store(true, Ordering::Release);
        self.host.sends.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) async fn process_inventory(&self) -> Result<&Inventory, HostError> {
        if self.evidence.sent.load(Ordering::Acquire) {
            // A fresh launch may have started processes after this inventory.
            return Err(HostError::Uncertain);
        }
        self.evidence
            .processes
            .get_or_init(|| async {
                let server = self
                    .host
                    .runtime_descriptor
                    .as_deref()
                    .and_then(|path| ServerRuntime::read(path, self.host.rpc.endpoint()));
                let scratch = self.scratch.ok_or(HostError::Configuration)?;
                Inventory::capture(server, scratch).await
            })
            .await
            .as_ref()
            .map_err(|&error| process::coverage_error(error))
    }
}

/// A local cwd census used to protect trash and test temp from deletion.
pub struct TrashCensus(pub(super) Inventory);

impl TrashCensus {
    /// Capture process evidence for one trash sweep.
    ///
    /// # Errors
    /// Returns an error when the local census cannot be read.
    pub async fn capture(scratch: &Path) -> Result<Self, HostError> {
        Inventory::capture(None, scratch).await.map(Self)
    }

    /// A listed process working inside the entry leaves it in trash for a later
    /// sweep. A process whose working directory cannot be read does not.
    pub async fn can_remove(&self, entry: &Path) -> bool {
        self.0.trash_clear(entry).await
    }

    /// A test temp root is released only when no listed process works in it and
    /// every listed process has a readable working directory. Workspace custody
    /// counts an unreadable process as possibly the run's, so this census does too.
    pub async fn can_release(&self, root: &Path) -> bool {
        process::verify_roots(&[Some(root)]).await.is_ok()
            && self
                .0
                .writer(&[Some(root)], &std::collections::HashSet::new())
                .is_ok_and(|writer| writer.is_none())
    }

    /// A candidate checkout path can be claimed only when its nearest existing
    /// ancestor verifies as an owned canonical directory, no listed process has
    /// its cwd under the path, and every listed process has a readable cwd.
    pub async fn can_claim_checkout(&self, path: &Path) -> bool {
        process::verify_custody_roots(&[Some(path)]).await.is_ok()
            && self
                .0
                .writer(&[Some(path)], &std::collections::HashSet::new())
                .is_ok_and(|writer| writer.is_none())
    }

    /// Whether the captured census contains any process with an unreadable cwd
    /// (or no processes at all), meaning no candidate checkout can be proven free.
    #[must_use]
    pub fn has_unverified_process(&self) -> bool {
        self.0
            .writer(&[], &std::collections::HashSet::new())
            .is_err()
    }

    /// One listed process at a readable working directory outside every root.
    #[cfg(any(test, feature = "loopback-fixture"))]
    #[doc(hidden)]
    #[must_use]
    pub fn fixture_quiet() -> Self {
        Self(Inventory::quiet_fixture())
    }

    /// One listed process whose working directory is `path`.
    #[cfg(any(test, feature = "loopback-fixture"))]
    #[doc(hidden)]
    #[must_use]
    pub fn fixture_cwd(path: &Path) -> Self {
        Self(Inventory::process_fixture(2, path))
    }

    /// One listed process whose working directory cannot be read.
    #[cfg(any(test, feature = "loopback-fixture"))]
    #[doc(hidden)]
    #[must_use]
    pub fn fixture_unreadable_child() -> Self {
        Self(Inventory::unreadable_child_fixture())
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    #[tokio::test]
    async fn a_test_temp_root_is_released_only_when_the_census_is_quiet() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("test-temp");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(TrashCensus::fixture_quiet().can_release(&root).await);
        assert!(
            !TrashCensus::fixture_unreadable_child()
                .can_release(&root)
                .await,
            "an unreadable process may be the run's"
        );
        assert!(
            !TrashCensus(Inventory::cwd_fixture(&root.join("fixture")))
                .can_release(&root)
                .await,
            "a process working in the root keeps it"
        );
        assert!(
            TrashCensus(Inventory::cwd_fixture(&temp.path().join("elsewhere")))
                .can_release(&root)
                .await,
            "a process working elsewhere does not keep it"
        );
    }
}
