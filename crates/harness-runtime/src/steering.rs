//! Mid-run user input.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

/// A queue of user messages typed while a run is in progress.
///
/// The agent drains the queue at every step boundary, so a queued message is
/// seen by the model at its next turn without interrupting the tool that is
/// running. A run does not finish while messages are still queued.
#[derive(Clone, Debug, Default)]
pub struct Steering {
    queue: Arc<Mutex<VecDeque<String>>>,
}

impl Steering {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a message. Blank messages are ignored.
    pub fn push(&self, message: impl Into<String>) {
        let message: String = message.into();
        if !message.trim().is_empty() {
            self.lock().push_back(message);
        }
    }

    /// Take every queued message, oldest first.
    #[must_use]
    pub fn drain(&self) -> Vec<String> {
        self.lock().drain(..).collect()
    }

    /// Remove and return queued messages without delivering them, for example
    /// to put them back into an input box after a cancelled run.
    #[must_use]
    pub fn take_unsent(&self) -> Vec<String> {
        self.drain()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<String>> {
        self.queue.lock().expect("steering queue lock poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_is_fifo_shared_between_clones_and_skips_blank_input() {
        let steering = Steering::new();
        let handle = steering.clone();
        handle.push("first");
        handle.push("   \n");
        handle.push("second");
        assert_eq!(steering.len(), 2);
        assert_eq!(steering.drain(), ["first", "second"]);
        assert!(handle.is_empty());
        assert!(steering.take_unsent().is_empty());
    }
}
