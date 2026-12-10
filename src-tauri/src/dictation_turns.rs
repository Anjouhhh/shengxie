//! Keeps sentences in order when one is spoken while the previous one is
//! still being transcribed or inserted (plan v4 Review Focus 3, RAK-16).
//!
//! The coordinator gives every stopped sentence a ticket and hands it to the
//! transcribe action here before calling its `stop`. The action claims it as
//! a [`TurnGuard`], waits for its turn before transcribing, and keeps the
//! guard until its text is inserted (the paste thread holds it) or the
//! sentence ends without text. Dropping the guard finishes the turn and tells
//! the coordinator, so the next sentence may go.

use crate::transcription_coordinator::TranscriptionCoordinator;
use log::warn;
use shengxie_core::dictation_queue::DictationTurns;
use std::sync::{Mutex, PoisonError};
use tauri::{AppHandle, Manager};

static TURNS: DictationTurns = DictationTurns::new();
/// The ticket of the stop being executed, between the coordinator handing it
/// over and the action claiming it.
static HANDED: Mutex<Option<u64>> = Mutex::new(None);

fn handed() -> std::sync::MutexGuard<'static, Option<u64>> {
    HANDED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a stopped sentence is still being processed. A recording that
/// starts meanwhile is queued: it records only, and is decoded in batch when
/// its turn comes, so it never runs a live decode beside the earlier one.
pub fn is_busy() -> bool {
    !TURNS.is_empty()
}

/// Queues `ticket` behind every earlier sentence and offers it to the stop
/// that is about to run. Returns a guard that finishes the ticket if that
/// stop never claims it (it panicked, or the action doesn't take turns).
pub fn hand_over(app: &AppHandle, ticket: u64) -> Unclaimed {
    TURNS.enqueue(ticket);
    *handed() = Some(ticket);
    Unclaimed {
        app: app.clone(),
        ticket,
    }
}

/// Claims the ticket handed over for the stop now running.
pub fn claim(app: &AppHandle) -> Option<TurnGuard> {
    handed().take().map(|ticket| TurnGuard {
        app: app.clone(),
        ticket,
    })
}

/// Finishes a handed-over ticket nobody claimed.
pub struct Unclaimed {
    app: AppHandle,
    ticket: u64,
}

impl Drop for Unclaimed {
    fn drop(&mut self) {
        let mut slot = handed();
        if *slot == Some(self.ticket) {
            *slot = None;
            drop(slot);
            warn!("Stop did not claim its turn {}; finishing it", self.ticket);
            finish(&self.app, self.ticket);
        }
    }
}

/// One sentence's place in line. Held until its text is inserted or it ends
/// without text; dropping it (also on unwind) lets the next sentence go.
pub struct TurnGuard {
    app: AppHandle,
    ticket: u64,
}

impl TurnGuard {
    /// Waits, off the async runtime's worker threads, until every earlier
    /// sentence has finished. Returns false if this turn can no longer come
    /// up (already finished), which the caller treats as cancelled.
    pub async fn wait(&self) -> bool {
        let ticket = self.ticket;
        if TURNS.is_turn(ticket) {
            return true;
        }
        tauri::async_runtime::spawn_blocking(move || TURNS.wait_turn(ticket))
            .await
            .unwrap_or(false)
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        finish(&self.app, self.ticket);
    }
}

fn finish(app: &AppHandle, ticket: u64) {
    TURNS.finish(ticket);
    if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
        coordinator.notify_processing_finished(ticket);
    }
}
