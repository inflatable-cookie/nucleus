use crate::{ControllerScope, Service, ServiceError, State};

pub(super) struct TaskReference<'a> {
    repository: Option<&'a str>,
    number: i64,
}

impl<'a> TaskReference<'a> {
    pub(super) fn parse(value: &'a str) -> Result<Self, ServiceError> {
        let (repository, number) = value
            .split_once('#')
            .ok_or(ServiceError::TaskReferenceMissing)?;
        let number = number
            .parse::<i64>()
            .ok()
            .filter(|value| *value > 0 && number.bytes().all(|byte| byte.is_ascii_digit()))
            .ok_or(ServiceError::TaskReferenceMissing)?;
        Ok(Self {
            repository: (!repository.is_empty()).then_some(repository),
            number,
        })
    }

    pub(super) fn candidates(&self, state: &State) -> Result<Vec<String>, ServiceError> {
        Ok(state
            .store
            .numbered_task_ids(self.repository, self.number)?)
    }
}

impl Service {
    pub(super) async fn resolve_task_reference(
        &self,
        value: &str,
        scope: &ControllerScope,
    ) -> Result<String, ServiceError> {
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        self.resolve_reference_in_state(&state, value, scope, None)
    }

    pub(super) fn resolve_reference_in_state(
        &self,
        state: &State,
        value: &str,
        scope: &ControllerScope,
        default_repository: Option<&str>,
    ) -> Result<String, ServiceError> {
        self.resolve_reference(
            state,
            value,
            default_repository.or_else(|| reference_repository(state, scope).ok()),
            |identity| scope.task(state, identity).is_ok(),
        )
    }

    pub(crate) async fn resolve_cleanup_reference(
        &self,
        selector: &str,
        scope: &ControllerScope,
    ) -> Result<String, ServiceError> {
        if !selector.contains('#') {
            return Ok(selector.into());
        }
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        let project = scope
            .actor()
            .and_then(|actor| state.registered_planner_project(actor));
        self.resolve_reference(
            &state,
            selector,
            single_repository(&state, project),
            |identity| state.settings.project_for_task(identity).is_some(),
        )
    }

    pub(super) fn resolve_watch_reference(
        &self,
        state: &State,
        value: &str,
        default_repository: Option<&str>,
    ) -> Result<String, ServiceError> {
        if !value.contains('#') {
            let row = self.lookup(state, value)?;
            return Ok(row.task.identity().id.clone());
        }
        self.resolve_reference(state, value, default_repository, |_| true)
    }

    pub(super) fn resolve_peer_task_reference(
        &self,
        state: &State,
        value: &str,
    ) -> Result<String, ServiceError> {
        let mut reference = TaskReference::parse(value)?;
        let selector = reference
            .repository
            .ok_or(ServiceError::TaskReferenceNeedsRepository)?;
        match self.select_reference(state, &reference, |identity| {
            state
                .settings
                .project_for_origin(&identity.repository)
                .is_some()
        }) {
            Err(ServiceError::TaskReferenceMissing) => {
                let project = state.settings.resolve_planning_project(selector)?;
                reference.repository = None;
                self.select_reference(state, &reference, |identity| {
                    state
                        .settings
                        .project_for_origin(&identity.repository)
                        .is_some_and(|(id, _, _)| id == project)
                })
            }
            resolved => resolved,
        }
    }

    fn resolve_reference(
        &self,
        state: &State,
        value: &str,
        default_repository: Option<&str>,
        allow: impl Fn(&nucleus_core::Identity) -> bool,
    ) -> Result<String, ServiceError> {
        let mut reference = TaskReference::parse(value)?;
        if reference.repository.is_none() {
            reference.repository =
                Some(default_repository.ok_or(ServiceError::TaskReferenceNeedsRepository)?);
        }
        self.select_reference(state, &reference, allow)
    }

    fn select_reference(
        &self,
        state: &State,
        reference: &TaskReference<'_>,
        allow: impl Fn(&nucleus_core::Identity) -> bool,
    ) -> Result<String, ServiceError> {
        let mut selected = None;
        for id in reference.candidates(state)? {
            let Some(row) = state.store.row(&id)? else {
                continue;
            };
            let identity = row.task.identity();
            if self.task_scope(identity).is_ok() && allow(identity) {
                if selected.is_some() {
                    return Err(ServiceError::TaskReferenceAmbiguous);
                }
                selected = Some(id);
            }
        }
        selected.ok_or(ServiceError::TaskReferenceMissing)
    }
}

fn reference_repository<'a>(
    state: &'a State,
    scope: &ControllerScope,
) -> Result<&'a str, ServiceError> {
    let project = scope
        .actor()
        .and_then(|actor| state.live_planner_project(actor));
    single_repository(state, project).ok_or(ServiceError::TaskReferenceNeedsRepository)
}

fn single_repository<'a>(state: &'a State, project: Option<&str>) -> Option<&'a str> {
    if let Some(project) = project.and_then(|id| state.settings.projects.as_ref()?.projects.get(id))
        && let [repository] = project.repositories.as_slice()
    {
        return Some(&repository.origin);
    }
    None
}
