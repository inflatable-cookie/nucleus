use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// Names of work still running in this engine, including detached blocking calls.
#[derive(Clone, Debug, Default)]
pub struct BackgroundWork(Arc<Mutex<BTreeMap<String, usize>>>);

impl BackgroundWork {
    /// Track an operation until its guard is dropped by the worker that runs it.
    #[must_use]
    pub fn start(&self, name: impl Into<String>) -> ActiveOperation {
        let name = name.into();
        *self.operations().entry(name.clone()).or_default() += 1;
        ActiveOperation {
            work: self.clone(),
            name,
        }
    }

    /// Take a snapshot without waiting for any of the tracked work to finish.
    #[must_use]
    pub fn active(&self) -> Vec<String> {
        self.operations()
            .iter()
            .map(|(name, count)| {
                if *count == 1 {
                    name.clone()
                } else {
                    format!("{name} ({count})")
                }
            })
            .collect()
    }

    fn operations(&self) -> MutexGuard<'_, BTreeMap<String, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps an operation visible until the work has returned or been cancelled.
#[derive(Debug)]
pub struct ActiveOperation {
    work: BackgroundWork,
    name: String,
}

impl Drop for ActiveOperation {
    fn drop(&mut self) {
        let mut operations = self.work.operations();
        if let Some(count) = operations.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                operations.remove(&self.name);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_operations_are_counted_until_the_last_finishes() {
        let work = BackgroundWork::default();
        let first = work.start("checkout pruning");
        let second = work.clone().start("checkout pruning");

        assert_eq!(work.active(), ["checkout pruning (2)"]);
        drop(first);
        assert_eq!(work.active(), ["checkout pruning"]);
        drop(second);
        assert!(work.active().is_empty());
    }

    #[test]
    fn activity_can_still_be_read_and_cleared_after_lock_poisoning() {
        let work = BackgroundWork::default();
        let operation = work.start("checkout pruning");
        let panic = std::panic::catch_unwind(|| {
            let _guard = work.operations();
            panic!("poison the activity lock");
        });

        assert!(panic.is_err());
        assert_eq!(work.active(), ["checkout pruning"]);
        drop(operation);
        assert!(work.active().is_empty());
    }
}
