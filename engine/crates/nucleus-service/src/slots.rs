//! Slot reservations, capacity waiters and the launch capacity check.

use nucleus_core::{
    Phase, Task, WaitReason,
    profiles::{SlotBlock, Slots},
};
use nucleus_store::StoreError;
use tokio::time::Instant;

use crate::{Service, ServiceError, SlotReservation, State, WaitDetail};

impl Service {
    pub(super) async fn launch_wait(
        &self,
        task: &Task,
        recovery: bool,
    ) -> Result<Option<WaitReason>, ServiceError> {
        Ok(self
            .launch_wait_in(&*self.state.lock().await, task, recovery)?
            .map(|(reason, _)| reason))
    }

    pub(super) fn launch_wait_in(
        &self,
        state: &State,
        task: &Task,
        recovery: bool,
    ) -> Result<Option<(WaitReason, Option<WaitDetail>)>, ServiceError> {
        let blocked = |pool, running, limit| {
            let label = format!("Waiting for a {pool} slot ({running}/{limit})");
            Ok(Some((
                WaitReason::Capacity,
                Some(WaitDetail::SlotCap(label)),
            )))
        };
        if !recovery && let Some(wait) = state.batch_launch_wait(task)? {
            return Ok(Some((wait, None)));
        }
        if !recovery
            && !state
                .dispatch_mode()
                .allows_launch(state.first_launch(task)?)
        {
            return Ok(Some((WaitReason::DispatchPaused, None)));
        }
        let identity = task.identity();
        let route = match self.resolve_project(state, identity) {
            Ok(route) => route,
            Err(ServiceError::Project) if state.has_unbound_registered_repository(identity) => {
                return Ok(Some((
                    WaitReason::HostUnknown,
                    Some(WaitDetail::Observation(
                        "Waiting for T3 to discover the registered repository checkout.",
                    )),
                )));
            }
            Err(error) => return Err(error),
        };
        if let Some(limit) = route.slots {
            let running = state
                .store
                .occupied_project_slots(&identity.id, &route.repositories)?
                .saturating_add(state.reserved_project_slots(&identity.id, &route.repositories));
            if running >= limit {
                return blocked("project", running, limit);
            }
        } else if !recovery {
            return Ok(Some((WaitReason::ProjectArchived, None)));
        }
        let limits = slot_limits(state);
        let mut occupied = state.store.occupied_slots(&identity.id)?;
        for (id, reservation) in &state.slot_reservations {
            if id != &identity.id {
                occupied.add(reservation.weight);
            }
        }
        match limits.blocks(occupied, task.weight()) {
            Some(SlotBlock::Total) => blocked("total", occupied.total, limits.total),
            Some(SlotBlock::Heavy { running, limit }) => blocked("heavy", running, limit),
            None => Ok(None),
        }
    }
}

impl State {
    pub(super) fn enqueue_capacity(&mut self, task: &Task) -> Result<(), StoreError> {
        let id = &task.identity().id;
        if self.slot_reservations.contains_key(id) {
            return Ok(());
        }
        if !self
            .capacity_waiters
            .iter()
            .any(|(_, _, _, waiting)| waiting == id)
        {
            self.capacity_waiters.insert((
                std::cmp::Reverse(task.weight().is_heavy()),
                task.queue_priority(),
                self.store.admission_order(id)?,
                id.clone(),
            ));
        }
        Ok(())
    }

    pub(super) fn reserve_slot(&mut self, task: &Task) {
        if occupied_slot(task) {
            return;
        }
        let id = &task.identity().id;
        self.remove_capacity_waiter(id);
        self.slot_reservations.insert(
            id.clone(),
            SlotReservation {
                repository: task.identity().repository.to_ascii_lowercase(),
                weight: task.weight(),
            },
        );
    }

    pub(super) fn release_slot(&mut self, id: &str) -> bool {
        self.slot_reservations.remove(id).is_some()
    }

    pub(super) fn reconcile_slot_reservation(&mut self, task: &Task, reweighed: bool) {
        let id = &task.identity().id;
        if occupied_slot(task) {
            self.slot_reservations.remove(id);
        } else if task.phase().is_terminal()
            || task.phase() == Phase::Queued
            || task.hold().is_some()
            || task.question().is_some()
        {
            if self.release_slot(id) {
                self.wake_capacity(Instant::now());
            }
        } else if reweighed && let Some(reservation) = self.slot_reservations.get_mut(id) {
            reservation.weight = task.weight();
            self.wake_capacity(Instant::now());
        }
    }

    pub(super) fn slot_occupancy_with_reservations(
        &self,
    ) -> Result<nucleus_store::SlotOccupancy, StoreError> {
        let mut occupancy = self.store.slot_occupancy()?;
        for reservation in self.slot_reservations.values() {
            occupancy.slots.add(reservation.weight);
            let entry = occupancy
                .repositories
                .entry(reservation.repository.clone())
                .or_default();
            entry.running = entry.running.saturating_add(1);
        }
        Ok(occupancy)
    }

    fn reserved_project_slots(&self, except: &str, repositories: &[String]) -> u32 {
        self.slot_reservations
            .iter()
            .filter(|(id, reservation)| {
                id.as_str() != except
                    && repositories
                        .iter()
                        .any(|repo| repo.eq_ignore_ascii_case(&reservation.repository))
            })
            .count()
            .try_into()
            .unwrap_or(u32::MAX)
    }

    pub(super) fn remove_capacity_waiter(&mut self, id: &str) -> bool {
        let before = self.capacity_waiters.len();
        self.capacity_waiters
            .retain(|(_, _, _, waiting)| waiting != id);
        self.capacity_waiters.len() != before
    }

    pub(super) fn record_project_dispatch(&mut self, repository: &str, at_ms: u64) {
        self.dispatch_seq = self.dispatch_seq.saturating_add(1);
        let origin = repository.to_ascii_lowercase();
        let next = (at_ms, self.dispatch_seq);
        self.last_dispatched
            .entry(origin)
            .and_modify(|current| {
                if next > *current {
                    *current = next;
                }
            })
            .or_insert(next);
    }

    pub(super) fn seed_project_dispatch(&mut self, repository: &str, at_ms: u64) {
        if at_ms == 0 {
            return;
        }
        let origin = repository.to_ascii_lowercase();
        let seeded = (at_ms, 0);
        self.last_dispatched
            .entry(origin)
            .and_modify(|current| {
                if seeded > *current {
                    *current = seeded;
                }
            })
            .or_insert(seeded);
    }

    pub(super) fn wake_capacity(&mut self, now: Instant) {
        if !self.capacity_waiters.is_empty() {
            self.schedule.wake_capacity(now);
        }
    }
}

pub(super) fn occupied_slot(task: &Task) -> bool {
    !task.phase().is_terminal()
        && task
            .run()
            .and_then(nucleus_core::Run::last_send_at_ms)
            .is_some()
}

pub(super) fn slot_limits(state: &State) -> Slots {
    state.settings.dispatch.as_ref().map_or_else(
        || nucleus_store::DispatchSettings::default().slots(),
        nucleus_store::DispatchSettings::slots,
    )
}
