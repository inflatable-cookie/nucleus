//! Admission for foreground checkout allocation and background trash removal.
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(crate) struct CheckoutIo(Mutex<State>);

#[derive(Default)]
struct State {
    repositories: BTreeSet<String>,
    pruning: bool,
}

pub(crate) struct Permit {
    io: Arc<CheckoutIo>,
    repository: Option<String>,
}

impl CheckoutIo {
    pub(crate) fn allocation(self: &Arc<Self>, repository: String) -> Option<Permit> {
        let mut state = self.0.lock().expect("checkout I/O lock poisoned");
        if state.pruning
            || state.repositories.len() >= 2
            || !state.repositories.insert(repository.clone())
        {
            return None;
        }
        Some(Permit {
            io: Arc::clone(self),
            repository: Some(repository),
        })
    }

    pub(crate) fn pruning_available(&self) -> bool {
        let state = self.0.lock().expect("checkout I/O lock poisoned");
        !state.pruning && state.repositories.is_empty()
    }

    pub(crate) fn pruning(self: &Arc<Self>) -> Option<Permit> {
        let mut state = self.0.lock().expect("checkout I/O lock poisoned");
        if state.pruning || !state.repositories.is_empty() {
            return None;
        }
        state.pruning = true;
        Some(Permit {
            io: Arc::clone(self),
            repository: None,
        })
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let Ok(mut state) = self.io.0.lock() else {
            return;
        };
        if let Some(repository) = &self.repository {
            state.repositories.remove(repository);
        } else {
            state.pruning = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_limits_and_pruning_share_admission() {
        let io = Arc::new(CheckoutIo::default());
        let first = io.allocation("one".into()).unwrap();
        assert!(io.allocation("one".into()).is_none());
        let second = io.allocation("two".into()).unwrap();
        assert!(io.allocation("three".into()).is_none());
        assert!(io.pruning().is_none());
        drop(first);
        drop(second);
        let prune = io.pruning().unwrap();
        assert!(io.allocation("one".into()).is_none());
        drop(prune);
        assert!(io.allocation("one".into()).is_some());
    }
    #[test]
    fn concurrent_allocations_respect_both_limits() {
        use std::sync::{Barrier, mpsc};
        let io = Arc::new(CheckoutIo::default());
        let start = Arc::new(Barrier::new(5));
        let finish = Arc::new(Barrier::new(5));
        let (sender, receiver) = mpsc::channel();
        std::thread::scope(|scope| {
            for name in ["one", "one", "two", "three"] {
                let io = Arc::clone(&io);
                let start = Arc::clone(&start);
                let finish = Arc::clone(&finish);
                let sender = sender.clone();
                scope.spawn(move || {
                    start.wait();
                    let permit = io.allocation(name.into());
                    sender.send((name, permit.is_some())).unwrap();
                    finish.wait();
                    drop(permit);
                });
            }
            start.wait();
            let admitted: Vec<_> = (0..4)
                .map(|_| receiver.recv().unwrap())
                .filter(|(_, admitted)| *admitted)
                .collect();
            finish.wait();
            assert_eq!(admitted.len(), 2);
            assert_ne!(admitted[0].0, admitted[1].0);
        });
    }

    #[test]
    fn dropping_a_permit_does_not_panic_when_the_lock_is_poisoned() {
        let io = Arc::new(CheckoutIo::default());
        let permit = io.allocation("one".into()).unwrap();
        let poisoned = Arc::clone(&io);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.0.lock().unwrap();
            panic!("poison checkout I/O mutex");
        })
        .join();
        assert!(io.0.is_poisoned());
        drop(permit);
    }
}
