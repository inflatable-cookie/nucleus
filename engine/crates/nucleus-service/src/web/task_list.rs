use std::{collections::HashMap, sync::Arc};

use axum::{Extension, Json, extract::State};
use nucleus_core::{Authority, Identity, Phase};
use nucleus_store::{CardHead, Dependencies, TaskRow, UnreadableTask};
use serde::Serialize;

use super::{Api, ApiError, Card, CardInputs, ControllerScope, EngineState, Summary};
use crate::{DependencyEdits, DependencyStatus, ServiceError, dependencies::Prerequisites};

#[derive(Serialize)]
pub(crate) struct ListedTask {
    #[serde(flatten)]
    pub(crate) summary: Summary<Arc<Card>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) lanes: Vec<String>,
}

type Revision = (i64, Option<i64>);

pub(super) struct ListCard {
    /// The row as decoded at this revision, so a cache hit needs no new decode.
    row: Arc<TaskRow>,
    revision: Revision,
    brief_lanes: Vec<String>,
    dependencies: Dependencies,
    rendered: Option<(CardInputs, Arc<Card>)>,
}

impl ListCard {
    fn read(row: Arc<TaskRow>, head: &CardHead, state: &EngineState) -> Result<Self, ServiceError> {
        Ok(Self {
            brief_lanes: nucleus_core::profiles::BriefPolicy::parse(&row.task.brief().text)
                .map(|policy| policy.lanes().to_vec())
                .unwrap_or_default(),
            dependencies: state.store.dependencies(&row.task.identity().id)?,
            revision: (head.journal, head.board_since),
            row,
            rendered: None,
        })
    }

    /// Whether this card already presents the row at its current revision.
    fn matches(&self, head: &CardHead) -> bool {
        self.row.version == head.version
            && self.row.number == head.number
            && self.row.task.papercut_title == head.papercut_title
            && self.revision == (head.journal, head.board_since)
    }

    fn blocked(&self, row: &TaskRow, state: &EngineState) -> Result<bool, ServiceError> {
        Ok(!matches!(
            row.task.phase(),
            Phase::Done | Phase::Cancelled | Phase::Closing
        ) && (!self.dependencies.before_dispatch.is_empty()
            || self
                .dependencies
                .wait
                .as_ref()
                .is_some_and(|wait| wait.released_at_ms.is_none()))
            && state.store.dependency_blocked(&row.task.identity().id)?)
    }

    fn card(
        &mut self,
        row: &TaskRow,
        state: &EngineState,
        blocking: bool,
    ) -> Result<Arc<Card>, ServiceError> {
        let inputs = CardInputs::read(row, state, blocking)?;
        if let Some((prior, card)) = &self.rendered
            && *prior == inputs
        {
            return Ok(Arc::clone(card));
        }
        let batch = crate::batch::projection(state, &row.task.identity().id)?;
        let card = Arc::new(Card::read(row, state, &inputs, &batch, None)?);
        self.rendered = Some((inputs, Arc::clone(&card)));
        Ok(card)
    }
}

/// Whether this listing may present the task at all: the engine accepts the
/// identity and the controller's actor sees the project.
fn visible(
    service: &crate::Service,
    state: &EngineState,
    scope: &ControllerScope,
    identity: &Identity,
) -> bool {
    service.task_scope(identity).is_ok() && scope.task(state, identity).is_ok()
}

/// One board listing's presentation: prerequisite facts, lanes, cards and the
/// damaged rows whose identity survives.
struct Listing<'a> {
    service: &'a crate::Service,
    state: &'a EngineState,
    scope: &'a ControllerScope,
    authority: &'a Authority,
    prerequisites: Prerequisites<'a>,
    memberships: HashMap<String, Vec<(String, String)>>,
}

impl Listing<'_> {
    fn present(&mut self, entry: &mut ListCard) -> Result<ListedTask, ServiceError> {
        let row = Arc::clone(&entry.row);
        let row = row.as_ref();
        let id = &row.task.identity().id;

        // The prerequisite phases, scope and planner's edit rights can change
        // without a new dependent version or journal event.
        let blocking = entry.blocked(row, self.state)?;
        let dependency_status =
            DependencyStatus::listed(&entry.dependencies, blocking, &mut self.prerequisites)?;
        let dependency_edits = DependencyEdits::read(
            self.state,
            &row.task,
            Some(self.authority),
            &dependency_status,
        );
        let card = entry.card(row, self.state, blocking)?;
        Ok(ListedTask {
            lanes: task_lanes(
                self.state,
                row,
                self.memberships.remove(id),
                &entry.brief_lanes,
            ),
            summary: Summary {
                next_check_at: card.next_check_at(row, self.state),
                card,
                dependency_status,
                dependency_edits,
                warning: None,
            },
        })
    }

    fn damaged(&self, damaged: &UnreadableTask) -> Option<ListedTask> {
        visible(self.service, self.state, self.scope, &damaged.identity).then(|| ListedTask {
            lanes: Vec::new(),
            summary: Summary {
                card: Arc::new(Card::unreadable(damaged)),
                next_check_at: None,
                dependency_status: DependencyStatus::default(),
                dependency_edits: DependencyEdits::unavailable(),
                warning: None,
            },
        })
    }
}

/// Read one board listing: the visible revisions first, then only the rows the
/// card cache cannot serve, then their shared presentation.
fn listed(
    service: &crate::Service,
    state: &EngineState,
    scope: &ControllerScope,
    authority: &Authority,
    mut cache: Option<&mut HashMap<String, ListCard>>,
) -> Result<Vec<ListedTask>, ServiceError> {
    let heads: Vec<CardHead> = state
        .store
        .card_heads()?
        .into_iter()
        .filter(|head| visible(service, state, scope, &head.identity))
        .collect();
    let mut memberships = HashMap::<String, Vec<(String, String)>>::new();
    for (id, project, lane) in state.store.task_lane_memberships()? {
        memberships.entry(id).or_default().push((project, lane));
    }

    let mut cards = HashMap::with_capacity(heads.len());
    let mut undecoded = Vec::new();
    for head in &heads {
        let cached = cache
            .as_deref_mut()
            .and_then(|cache| cache.remove(&head.identity.id));
        match cached {
            Some(card) if card.matches(head) => {
                cards.insert(head.identity.id.clone(), card);
            }
            _ => undecoded.push(head.identity.id.clone()),
        }
    }
    let undecoded_ids: Vec<&str> = undecoded.iter().map(String::as_str).collect();
    let decoded = state.store.listed_rows(&undecoded_ids)?;
    let mut decoded_rows: HashMap<String, TaskRow> = decoded
        .readable
        .into_iter()
        .map(|row| (row.task.identity().id.clone(), row))
        .collect();
    for head in &heads {
        if let Some(row) = decoded_rows.remove(&head.identity.id) {
            cards.insert(
                head.identity.id.clone(),
                ListCard::read(Arc::new(row), head, state)?,
            );
        }
    }

    let mut prerequisites = Prerequisites::new(state, scope);
    for card in cards.values() {
        prerequisites.hold(Arc::clone(&card.row));
    }
    let mut listing = Listing {
        service,
        state,
        scope,
        authority,
        prerequisites,
        memberships,
    };
    let mut listed = Vec::with_capacity(heads.len());
    for head in &heads {
        if let Some(card) = cards.get_mut(&head.identity.id) {
            listed.push(listing.present(card)?);
        }
    }
    listed.extend(
        decoded
            .unreadable
            .iter()
            .filter_map(|damaged| listing.damaged(damaged)),
    );
    if let Some(cache) = cache {
        *cache = cards;
    }
    Ok(listed)
}

pub(crate) async fn list_for_service(
    service: &crate::Service,
    scope: &ControllerScope,
    authority: &Authority,
) -> Result<Vec<ListedTask>, ServiceError> {
    service.storage.database().verify()?;
    let state = service.state.lock_for_list().await;
    listed(service, &state, scope, authority, None)
}

pub(super) async fn list(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    Extension(authority): Extension<Authority>,
) -> Result<Json<Vec<ListedTask>>, ApiError> {
    api.service
        .storage
        .database()
        .verify()
        .map_err(ServiceError::from)?;
    let state = api.service.state.lock_for_list().await;
    let mut cache = api.list_cards.lock().await;
    Ok(Json(listed(
        &api.service,
        &state,
        &scope,
        &authority,
        Some(&mut cache),
    )?))
}

fn task_lanes(
    state: &EngineState,
    row: &TaskRow,
    memberships: Option<Vec<(String, String)>>,
    brief_lanes: &[String],
) -> Vec<String> {
    let task = &row.task;
    let project = state
        .settings
        .project_for_origin(&task.identity().repository)
        .map(|(id, _, _)| id);
    let mut lanes = brief_lanes.to_vec();
    lanes.extend(
        memberships
            .into_iter()
            .flatten()
            .filter_map(|(owner, lane)| (Some(owner.as_str()) == project).then_some(lane)),
    );
    if let Some(report) = task.report_task()
        && Some(report.project.as_str()) == project
        && let Some(lane) = &report.lane
    {
        lanes.push(lane.clone());
    }
    lanes.sort_unstable();
    lanes.dedup();
    lanes
}
