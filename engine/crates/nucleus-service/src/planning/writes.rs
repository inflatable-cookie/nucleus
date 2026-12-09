//! Shared planning mutations for HTTP and MCP callers.

use nucleus_core::Authority;
use nucleus_store::planning::{
    Item, ItemContent, ItemKind, ItemState, ItemWithTimes, Lane, LaneDisposition, Plan,
};

use super::{new_id, stamp};
use crate::{
    ControllerScope, Service, ServiceError,
    web::planning::{LabeledItem, is_claimed_planner, item_author_label_for},
};

pub(crate) struct ItemEditInput {
    pub content: ItemContent,
    pub preserve_lanes: bool,
    pub version: Option<i64>,
    pub exact_project: bool,
}

impl Service {
    pub(crate) async fn set_planning_plan(
        &self,
        project: Option<&str>,
        input: Plan,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<Plan, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let saved = state.store.set_plan(&project, input, stamp(caller))?;
        self.planning_changes.send_replace(());
        Ok(saved)
    }

    pub(crate) async fn set_planning_lane_status(
        &self,
        project: Option<&str>,
        key: &str,
        input: LaneDisposition,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<Lane, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let saved = state
            .store
            .set_lane_status(&project, key, input, stamp(caller))?;
        self.milestone_changed();
        Ok(saved)
    }

    pub(crate) async fn add_planning_item(
        &self,
        project: Option<&str>,
        kind: ItemKind,
        content: ItemContent,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<LabeledItem<Item>, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let author_project_id = state
            .settings
            .projects
            .as_ref()
            .and_then(|projects| projects.projects.get(&project))
            .filter(|settings| is_claimed_planner(settings, stamp(caller).actor))
            .map(|_| project.clone());
        let item = state.store.add_item_with_author_project(
            &project,
            new_id("i")?,
            kind,
            content,
            author_project_id,
            stamp(caller),
        )?;
        let author_label =
            item_author_label_for(self, state.settings.projects.as_ref(), &project, &item);
        self.lane_changed();
        Ok(LabeledItem { item, author_label })
    }

    pub(crate) async fn edit_planning_item(
        &self,
        project: Option<&str>,
        id: &str,
        input: ItemEditInput,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<LabeledItem<ItemWithTimes>, ServiceError> {
        let (mut state, resolved) = self.planning_state_in_scope(project, scope).await?;
        if input.exact_project && project != Some(resolved.as_str()) {
            return Err(ServiceError::Project);
        }
        let mut content = input.content;
        if input.preserve_lanes {
            content.lanes = state
                .store
                .item(&resolved, id)?
                .ok_or(nucleus_store::StoreError::PlanningMissing)?
                .content
                .lanes;
        }
        let item = state
            .store
            .edit_item(&resolved, id, content, input.version, stamp(caller))?;
        let author_label = item_author_label_for(
            self,
            state.settings.projects.as_ref(),
            &resolved,
            &item.item,
        );
        self.lane_changed();
        Ok(LabeledItem { item, author_label })
    }

    pub(crate) async fn set_planning_item_state(
        &self,
        project: Option<&str>,
        id: &str,
        input: ItemState,
        version: Option<i64>,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<LabeledItem<Item>, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let item =
            state
                .store
                .set_item_state_at_version(&project, id, input, version, stamp(caller))?;
        let author_label =
            item_author_label_for(self, state.settings.projects.as_ref(), &project, &item);
        self.planning_changes.send_replace(());
        Ok(LabeledItem { item, author_label })
    }

    pub(crate) async fn reopen_planning_item(
        &self,
        project: Option<&str>,
        id: &str,
        version: Option<i64>,
        note: Option<&str>,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<LabeledItem<ItemWithTimes>, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let item = state
            .store
            .reopen_item(&project, id, version, note, stamp(caller))?;
        let author_label =
            item_author_label_for(self, state.settings.projects.as_ref(), &project, &item.item);
        self.planning_changes.send_replace(());
        Ok(LabeledItem { item, author_label })
    }
}
