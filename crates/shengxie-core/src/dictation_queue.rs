//! Sentences spoken while an earlier one is still being transcribed or
//! inserted (plan v4 Review Focus 3: no sentence lost, repeated or
//! reordered).
//!
//! A press during that busy window records the new sentence right away; it
//! then waits its turn, and is transcribed and inserted only after every
//! earlier sentence has finished. At most [`QUEUE_LIMIT`] sentence waits
//! behind the one in progress; a press beyond that is refused with a notice
//! and does not open the microphone.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// Sentences that may wait behind the one being processed.
pub const QUEUE_LIMIT: usize = 1;

/// What a press does when no recording is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressWhileBusy {
    /// Open the microphone and record now; the sentence waits its turn.
    Record,
    /// The queue is full: say the previous sentence is still being processed
    /// and leave the microphone closed.
    RefuseQueueFull,
}

/// `in_flight` is the number of stopped sentences not yet finished (the one
/// being processed plus any waiting).
pub fn press_while_busy(in_flight: usize) -> PressWhileBusy {
    if in_flight > QUEUE_LIMIT {
        PressWhileBusy::RefuseQueueFull
    } else {
        PressWhileBusy::Record
    }
}

/// What [`DictationTurns::withdraw_waiting`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Withdrawal {
    /// It was waiting and is out of line now.
    Withdrawn,
    /// Its turn has come: every earlier sentence has finished.
    HasTurn,
    /// Not queued: never enqueued, or already finished.
    Gone,
}

/// Turn order for stopped sentences, in the order they were stopped. Each
/// sentence is enqueued once with an id that is never reused, waits for its
/// turn before transcribing, and is finished once its text is inserted or it
/// ended without text. Finishing a sentence that has not had its turn yet
/// (cancelled, failed early) just removes it.
pub struct DictationTurns {
    queue: Mutex<VecDeque<u64>>,
    changed: Condvar,
}

impl Default for DictationTurns {
    fn default() -> Self {
        Self::new()
    }
}

impl DictationTurns {
    pub const fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<u64>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a stopped sentence behind every earlier one.
    pub fn enqueue(&self, id: u64) {
        let mut queue = self.lock();
        if !queue.contains(&id) {
            queue.push_back(id);
        }
        self.changed.notify_all();
    }

    /// Stopped sentences not yet finished.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Whether `id` may transcribe and insert now.
    pub fn is_turn(&self, id: u64) -> bool {
        self.lock().front() == Some(&id)
    }

    /// Blocks until it is `id`'s turn. Returns false if `id` is not queued
    /// (never enqueued, or already finished), so a caller never waits forever
    /// on a sentence that cannot come up.
    pub fn wait_turn(&self, id: u64) -> bool {
        let mut queue = self.lock();
        loop {
            match queue.front() {
                Some(front) if *front == id => return true,
                _ if !queue.contains(&id) => return false,
                _ => {
                    queue = self
                        .changed
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    /// Takes `id` out of line only while it is still waiting behind an
    /// earlier sentence, and wakes the waiters (its own wait then returns
    /// false). A sentence whose turn has come is left alone, so two sentences
    /// never run at once.
    pub fn withdraw_waiting(&self, id: u64) -> Withdrawal {
        let mut queue = self.lock();
        match queue.iter().position(|queued| *queued == id) {
            None => Withdrawal::Gone,
            Some(0) => Withdrawal::HasTurn,
            Some(index) => {
                queue.remove(index);
                self.changed.notify_all();
                Withdrawal::Withdrawn
            }
        }
    }

    /// Removes `id` wherever it is and wakes the waiters. Returns whether it
    /// was queued.
    pub fn finish(&self, id: u64) -> bool {
        let mut queue = self.lock();
        let before = queue.len();
        queue.retain(|queued| *queued != id);
        let removed = queue.len() != before;
        self.changed.notify_all();
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn one_sentence_may_wait_behind_the_one_in_progress() {
        assert_eq!(press_while_busy(0), PressWhileBusy::Record);
        assert_eq!(press_while_busy(1), PressWhileBusy::Record);
        assert_eq!(press_while_busy(2), PressWhileBusy::RefuseQueueFull);
        assert_eq!(press_while_busy(3), PressWhileBusy::RefuseQueueFull);
    }

    #[test]
    fn turns_follow_stop_order() {
        let turns = DictationTurns::new();
        turns.enqueue(7);
        turns.enqueue(8);
        assert!(turns.is_turn(7));
        assert!(!turns.is_turn(8));
        assert!(turns.finish(7));
        assert!(turns.is_turn(8));
        assert!(turns.finish(8));
        assert!(turns.is_empty());
    }

    #[test]
    fn a_later_sentence_finishing_early_does_not_jump_the_queue() {
        let turns = DictationTurns::new();
        turns.enqueue(1);
        turns.enqueue(2);
        turns.enqueue(3);
        assert!(turns.finish(2));
        assert!(turns.is_turn(1));
        assert!(turns.finish(1));
        assert!(turns.is_turn(3));
    }

    #[test]
    fn waiting_on_an_unknown_or_finished_sentence_returns_at_once() {
        let turns = DictationTurns::new();
        assert!(!turns.wait_turn(5));
        turns.enqueue(5);
        assert!(turns.finish(5));
        assert!(!turns.finish(5));
        assert!(!turns.wait_turn(5));
    }

    #[test]
    fn only_a_waiting_sentence_can_be_withdrawn() {
        let turns = Arc::new(DictationTurns::new());
        turns.enqueue(1);
        turns.enqueue(2);
        let waiter = {
            let turns = Arc::clone(&turns);
            thread::spawn(move || turns.wait_turn(2))
        };
        assert_eq!(turns.withdraw_waiting(1), Withdrawal::HasTurn);
        assert_eq!(turns.withdraw_waiting(2), Withdrawal::Withdrawn);
        assert!(!waiter.join().unwrap(), "its wait ends without a turn");
        assert_eq!(turns.withdraw_waiting(2), Withdrawal::Gone);
        assert!(turns.is_turn(1), "the earlier sentence keeps its turn");
        turns.finish(1);
        turns.enqueue(3);
        assert_eq!(turns.withdraw_waiting(3), Withdrawal::HasTurn);
    }

    #[test]
    fn enqueue_is_idempotent() {
        let turns = DictationTurns::new();
        turns.enqueue(1);
        turns.enqueue(1);
        assert_eq!(turns.len(), 1);
    }

    #[test]
    fn the_next_sentence_waits_until_the_previous_one_finishes() {
        let turns = Arc::new(DictationTurns::new());
        turns.enqueue(1);
        turns.enqueue(2);
        let log = Arc::new(Mutex::new(Vec::new()));

        let second = {
            let turns = Arc::clone(&turns);
            let log = Arc::clone(&log);
            thread::spawn(move || {
                assert!(turns.wait_turn(2));
                log.lock().unwrap().push("insert 2");
                turns.finish(2);
            })
        };
        thread::sleep(Duration::from_millis(50));
        assert!(log.lock().unwrap().is_empty(), "2 must not go before 1");
        assert!(turns.wait_turn(1));
        log.lock().unwrap().push("insert 1");
        turns.finish(1);
        second.join().unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["insert 1", "insert 2"]);
        assert!(turns.is_empty());
    }

    #[test]
    fn a_waiter_whose_sentence_is_cancelled_wakes_up() {
        let turns = Arc::new(DictationTurns::new());
        turns.enqueue(1);
        turns.enqueue(2);
        let waiter = {
            let turns = Arc::clone(&turns);
            thread::spawn(move || turns.wait_turn(2))
        };
        thread::sleep(Duration::from_millis(20));
        turns.finish(2);
        assert!(!waiter.join().unwrap());
        assert!(turns.is_turn(1));
    }
}
