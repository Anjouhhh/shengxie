use crate::actions::ACTION_MAP;
use crate::managers::audio::AudioRecordingManager;
use crate::managers::transcription::TranscriptionManager;
use crate::settings::ShortcutActivation;
use log::{debug, error, warn};
use serde::{Deserialize, Serialize};
use shengxie_core::dictation_queue::{press_while_busy, PressWhileBusy};
use specta::Type;
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tauri_specta::Event;

const DEBOUNCE: Duration = Duration::from_millis(30);
const RELEASE_GRACE: Duration = Duration::from_millis(50);

/// Recording phase events for windows that follow along (onboarding's Try it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum RecordingPhase {
    /// Recording began.
    Started,
    /// The key came up before the hold threshold (or the binding toggles):
    /// recording stays on until the next press.
    Locked,
    /// Recording ended; transcription follows.
    Stopped,
    /// The session was cancelled.
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct RecordingStateEvent {
    pub phase: RecordingPhase,
}

fn emit_recording_phase(app: &AppHandle, phase: RecordingPhase) {
    if let Err(e) = (RecordingStateEvent { phase }).emit(app) {
        warn!("Failed to emit recording state {phase:?}: {e}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PttAction {
    Passthrough,
    DeferRelease,
    CancelRelease,
}

/// A key-up deferred by `RELEASE_GRACE` so a synthesized X11 auto-repeat
/// press can cancel it (#1539). When the grace elapses the hold is resolved
/// by [`CoordinatorState::finish_hold`].
struct PendingRelease {
    binding_id: String,
    hotkey_string: String,
    deadline: Instant,
    /// When the key actually went up. The hold duration is measured to this
    /// instant, not to the grace expiry.
    released_at: Instant,
    /// Holds at least this long stop recording; shorter ones lock it on.
    /// Push-to-talk passes zero so every release stops.
    hold_threshold: Duration,
}

/// Bookkeeping for the key press that started the current recording.
struct Hold {
    pressed_at: Instant,
    /// Recording outlives the key: the next press stops it, releases are
    /// ignored. Always set for toggle; set for hold-or-toggle once a release
    /// has been classified as a tap.
    locked: bool,
}

/// Pipeline lifecycle.
#[derive(Debug, PartialEq, Eq)]
enum Stage {
    /// Not recording, nothing being processed.
    Idle,
    /// Recording. Earlier sentences may still be processing (the new one
    /// then waits its turn once it stops).
    Recording(String), // binding_id
    /// Not recording; one or more stopped sentences are still being
    /// transcribed or inserted.
    Processing,
}

/// A keyboard/signal edge for a transcribe binding.
struct InputEvent {
    binding_id: String,
    hotkey_string: String,
    is_pressed: bool,
    mode: ShortcutActivation,
    /// Hold-or-toggle: minimum press duration that counts as a hold.
    hold_threshold: Duration,
    /// External triggers (SIGUSR2, CLI flags) rather than physical keys.
    /// They fire on every edge by design and must never be debounced —
    /// dropping one desyncs toggle parity and wedges recording on.
    external: bool,
    /// When the sender observed the edge, not when the coordinator thread
    /// dequeues it. The coordinator executes `Effect::Start` inline, and the
    /// first activation after startup spends hundreds of milliseconds
    /// initializing the microphone; a release queued behind that block must
    /// still be measured from the real key-up, or a short tap classifies as
    /// a hold and the just-started recording stops with zero samples
    /// (#2089). The loop passes this as the `now` of `on_input`.
    received_at: Instant,
}

impl InputEvent {
    /// The hold duration at or above which a release stops recording.
    fn effective_hold_threshold(&self) -> Duration {
        match self.mode {
            ShortcutActivation::HoldOrToggle => self.hold_threshold,
            // Every release stops; toggle never defers releases at all.
            ShortcutActivation::PushToTalk | ShortcutActivation::Toggle => Duration::ZERO,
        }
    }
}

/// A side effect decided by [`CoordinatorState`]; the coordinator thread is
/// the only executor. Keeping decisions pure lets tests drive the exact
/// production transitions without a Tauri `AppHandle` or real timers.
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Start {
        binding_id: String,
        hotkey_string: String,
    },
    Stop {
        binding_id: String,
        hotkey_string: String,
        /// This sentence's place in line; see `dictation_turns`.
        ticket: u64,
    },
    /// A press while the queue is full: say the previous sentence is still
    /// being processed. The microphone stays closed.
    RefuseBusy { binding_id: String },
}

/// Commands processed sequentially by the coordinator thread.
enum Command {
    Input(InputEvent),
    Cancel,
    CancelShortcut {
        pressed: bool,
    },
    #[cfg(windows)]
    WindowsEscapePress,
    ProcessingFinished {
        ticket: u64,
    },
    /// The overlay's "cancel this sentence" button, naming the sentence the
    /// overlay showed when it was clicked.
    CancelSentence {
        sentence: u64,
    },
}

/// Decide whether a key-up should be deferred (so auto-repeat can cancel it)
/// or a key-down cancels a deferred release. `hold_to_talk` is whether a
/// release currently ends the session: true for push-to-talk and for an
/// unlocked hold-or-toggle session, false for toggle and a locked session.
/// `held_binding` is the binding whose key we believe is down — the one
/// recording.
fn classify_ptt_event(
    pending_release_binding: Option<&str>,
    is_pressed: bool,
    hold_to_talk: bool,
    binding_id: &str,
    held_binding: Option<&str>,
) -> PttAction {
    if !hold_to_talk {
        return PttAction::Passthrough;
    }

    if is_pressed {
        if pending_release_binding == Some(binding_id) {
            PttAction::CancelRelease
        } else {
            PttAction::Passthrough
        }
    } else if held_binding == Some(binding_id) && pending_release_binding.is_none() {
        PttAction::DeferRelease
    } else {
        PttAction::Passthrough
    }
}

/// Pure lifecycle state machine: owns every transition decision (release
/// grace, hold-vs-tap classification, debounce, the busy-pipeline queue,
/// cancel, drain). Produces [`Effect`]s instead of touching the app, so unit
/// tests exercise the real production logic.
///
/// All three activation modes run through one machine. A recording starts on
/// key-down in every mode; what differs is how it ends:
///
/// * push-to-talk — every release stops (hold threshold of zero)
/// * toggle — releases are ignored, the next press stops (locked from the start)
/// * hold-or-toggle — a release after a long hold stops; a release after a
///   short tap locks the session, and the next press stops
///
/// A press while earlier sentences are still being transcribed or inserted
/// records the new sentence at once (Shengxie, RAK-16). Upstream Handy only
/// remembered the press and opened the microphone after the drain, so a
/// sentence spoken meanwhile was lost. The stopped sentence then waits its
/// turn (`dictation_turns`); at most `QUEUE_LIMIT` waits behind the one in
/// progress, and a press beyond that is refused with a notice.
struct CoordinatorState {
    // Latched at Start and shared with the action so a recording started
    // behind another sentence never acquires a live stream of its own.
    queued_recording: bool,
    cancel_key_armed: bool,
    cancel_key_down: bool,
    unload_after_discard: bool,
    stage: Stage,
    hold: Option<Hold>,
    last_press: Option<Instant>,
    pending_release: Option<PendingRelease>,
    /// Tickets of stopped sentences not yet finished, oldest first.
    in_flight: Vec<u64>,
    /// Older tickets may still be draining, but a full cancel already took effect.
    cancelled_before: u64,
    /// The next ticket. Never reused, also across a panic reset, so a late
    /// finish from before the reset can't be taken for a newer sentence.
    next_ticket: u64,
    /// Ticket reserved for the take being recorded, from its start. It names
    /// the sentence on the overlay before it stops and keeps naming it after.
    recording_ticket: Option<u64>,
    /// The sentence whose overlay and tray state are showing, if any. Only
    /// that sentence can be cancelled from the overlay, so a click on an
    /// overlay that has since moved on never reaches another sentence.
    ui_owner: Option<u64>,
    /// Stopped sentences cancelled one by one (the overlay's button while an
    /// earlier sentence still runs), until their pipelines report back.
    withdrawn: Vec<u64>,
}

impl CoordinatorState {
    fn new() -> Self {
        Self::starting_at(1)
    }

    fn starting_at(next_ticket: u64) -> Self {
        Self {
            queued_recording: false,
            cancel_key_armed: false,
            cancel_key_down: false,
            unload_after_discard: false,
            stage: Stage::Idle,
            hold: None,
            last_press: None,
            pending_release: None,
            in_flight: Vec::new(),
            cancelled_before: next_ticket,
            next_ticket,
            recording_ticket: None,
            ui_owner: None,
            withdrawn: Vec::new(),
        }
    }

    /// Back to a fresh state after a panicking effect, keeping the ticket
    /// counter.
    fn reset(&mut self) {
        *self = Self::starting_at(self.next_ticket);
    }

    /// Deadline of the deferred release, if any — drives `recv_timeout`.
    fn grace_deadline(&self) -> Option<Instant> {
        self.pending_release.as_ref().map(|p| p.deadline)
    }

    /// Whether the current recording outlives the key, so releases are
    /// ignored and the next press ends it.
    fn is_locked(&self) -> bool {
        self.hold.as_ref().is_some_and(|h| h.locked)
    }

    /// A recording is running and outlives its key (a tap, or toggle mode).
    fn is_recording_locked(&self) -> bool {
        matches!(self.stage, Stage::Recording(_)) && self.is_locked()
    }

    /// The stage once no recording runs: processing while sentences remain.
    fn settle(&mut self) {
        self.queued_recording = false;
        self.hold = None;
        self.recording_ticket = None;
        self.stage = if self.in_flight.is_empty() {
            self.disarm_cancel_key();
            Stage::Idle
        } else {
            Stage::Processing
        };
    }

    fn on_input(&mut self, input: InputEvent, now: Instant) -> Option<Effect> {
        let pending_release_binding = self
            .pending_release
            .as_ref()
            .map(|pending| pending.binding_id.as_str());
        let held_binding = match &self.stage {
            Stage::Recording(id) => Some(id.as_str()),
            Stage::Processing | Stage::Idle => None,
        };
        let hold_to_talk = input.mode != ShortcutActivation::Toggle && !self.is_locked();

        match classify_ptt_event(
            pending_release_binding,
            input.is_pressed,
            hold_to_talk,
            &input.binding_id,
            held_binding,
        ) {
            PttAction::CancelRelease => {
                self.pending_release = None;
                return None;
            }
            PttAction::DeferRelease => {
                self.pending_release = Some(PendingRelease {
                    hold_threshold: input.effective_hold_threshold(),
                    binding_id: input.binding_id,
                    hotkey_string: input.hotkey_string,
                    deadline: now + RELEASE_GRACE,
                    released_at: now,
                });
                return None;
            }
            PttAction::Passthrough => {}
        }

        // Debounce rapid-fire press events (key repeat / double-tap).
        // Releases in the hold modes are deferred above to absorb X11 auto-repeat.
        // External triggers are exempt: each one is a deliberate edge from the
        // user's own integration, and dropping it desyncs toggle parity.
        if input.is_pressed && !input.external {
            if self
                .last_press
                .is_some_and(|t| now.duration_since(t) < DEBOUNCE)
            {
                debug!("Debounced press for '{}'", input.binding_id);
                return None;
            }
            self.last_press = Some(now);
        }

        if input.is_pressed {
            match &self.stage {
                Stage::Idle => {
                    // Toggle never ends on a release: locked from the start.
                    let locked = input.mode == ShortcutActivation::Toggle;
                    return Some(self.begin_recording(
                        input.binding_id,
                        input.hotkey_string,
                        now,
                        locked,
                    ));
                }
                Stage::Processing => {
                    return Some(match press_while_busy(self.in_flight.len()) {
                        PressWhileBusy::Record => {
                            debug!(
                                "Recording '{}' while {} earlier sentence(s) finish",
                                input.binding_id,
                                self.in_flight.len()
                            );
                            let locked = input.mode == ShortcutActivation::Toggle;
                            self.begin_recording(input.binding_id, input.hotkey_string, now, locked)
                        }
                        PressWhileBusy::RefuseQueueFull => {
                            debug!(
                                "Refusing press for '{}': {} sentences already waiting",
                                input.binding_id,
                                self.in_flight.len()
                            );
                            Effect::RefuseBusy {
                                binding_id: input.binding_id,
                            }
                        }
                    });
                }
                Stage::Recording(id) if id == &input.binding_id => {
                    // A locked session ends on the next press. In toggle mode
                    // every press ends it, even if the recording began under a
                    // hold mode (the setting changed mid-recording) — otherwise
                    // nothing but Escape could stop it.
                    if self.is_locked() || input.mode == ShortcutActivation::Toggle {
                        return Some(self.begin_processing(input.binding_id, input.hotkey_string));
                    }
                    // The key is still held (its release will end this
                    // recording), so a repeated press means nothing.
                    debug!("Ignoring press for '{}': key is held", input.binding_id);
                }
                _ => debug!(
                    "Ignoring press for '{}': another binding is recording",
                    input.binding_id
                ),
            }
        } else if hold_to_talk
            && matches!(&self.stage, Stage::Recording(id) if id == &input.binding_id)
        {
            // A release that was not deferred (one is already pending for this
            // binding): resolve it immediately rather than dropping it.
            let threshold = input.effective_hold_threshold();
            return self.finish_hold(input.binding_id, input.hotkey_string, now, threshold);
        }
        None
    }

    /// The `RELEASE_GRACE` window elapsed with no cancelling press arriving:
    /// resolve the deferred release against the live recording.
    fn on_grace_expired(&mut self) -> Option<Effect> {
        let pending = self.pending_release.take()?;
        match &self.stage {
            Stage::Recording(id) if *id == pending.binding_id => self.finish_hold(
                pending.binding_id,
                pending.hotkey_string,
                pending.released_at,
                pending.hold_threshold,
            ),
            _ => None,
        }
    }

    /// The key that started the current recording has been released for real.
    /// A hold at least `threshold` long stops recording; anything shorter was a
    /// tap, which locks the session on until the next press.
    fn finish_hold(
        &mut self,
        binding_id: String,
        hotkey_string: String,
        released_at: Instant,
        threshold: Duration,
    ) -> Option<Effect> {
        let held = self
            .hold
            .as_ref()
            .map(|h| released_at.saturating_duration_since(h.pressed_at))
            // No hold bookkeeping means we cannot tell a tap from a hold;
            // stopping is the safe reading (it is what push-to-talk always did).
            .unwrap_or(Duration::MAX);
        if held >= threshold {
            return Some(self.begin_processing(binding_id, hotkey_string));
        }
        if let Some(hold) = &mut self.hold {
            debug!("Tap ({held:?}) for '{binding_id}': recording locked on until the next press");
            hold.locked = true;
        }
        None
    }

    /// Classify on the same thread as Start/Stop, not from the keyboard
    /// thread's potentially stale snapshot of the microphone or queue.
    fn on_cancel(&mut self, source: CancelSource) -> CancelScope {
        self.pending_release = None;
        if matches!(self.stage, Stage::Recording(_)) {
            let discard_only = source == CancelSource::Shortcut && self.queued_recording;
            self.settle();
            if discard_only {
                // The earlier FinishGuard may have skipped unload while this
                // take was still recording, even if its finish is already queued.
                self.unload_after_discard = !self.in_flight.is_empty();
                // The UI belonged to the discarded take; see `hand_back_ui`.
                self.ui_owner = None;
                self.disarm_if_no_cancellable_work();
                return CancelScope::QueuedRecording;
            }
        }
        self.unload_after_discard = false;
        self.cancelled_before = self.next_ticket;
        self.ui_owner = None;
        self.disarm_cancel_key();
        CancelScope::All
    }

    /// The overlay's button for `sentence`, the sentence it showed when
    /// clicked. A sentence that no longer owns the overlay (a click that
    /// arrives late, a second click) cancels nothing. Otherwise only that
    /// sentence goes while an earlier one is still running: a queued take is
    /// discarded, a stopped one waiting behind the earlier one is withdrawn.
    /// With nothing earlier running it is the whole dictation, cancelled as
    /// before.
    fn on_cancel_sentence(&mut self, sentence: u64) -> CancelScope {
        if self.ui_owner != Some(sentence) {
            return CancelScope::Ignored;
        }
        if matches!(self.stage, Stage::Recording(_)) && self.recording_ticket == Some(sentence) {
            if self.queued_recording {
                // Same scoped discard as the cancel shortcut.
                return self.on_cancel(CancelSource::Shortcut);
            }
            return self.on_cancel(CancelSource::Explicit);
        }
        if !self.is_live(sentence) {
            return CancelScope::Ignored;
        }
        if self
            .in_flight
            .iter()
            .any(|&t| t < sentence && self.is_live(t))
        {
            // The executor withdraws it only if it is really still waiting;
            // see `on_withdrawn`.
            return CancelScope::QueuedSentence(sentence);
        }
        self.on_cancel(CancelSource::Explicit)
    }

    /// The executor took the waiting `sentence` out of line.
    fn on_withdrawn(&mut self, sentence: u64) {
        self.withdrawn.push(sentence);
        self.ui_owner = None;
        self.disarm_if_no_cancellable_work();
    }

    /// After a discard or withdrawal: the surviving sentence whose overlay
    /// and tray were put back (`None` when it had already ended) owns them.
    fn hand_back_ui(&mut self, restored: Option<u64>) {
        self.ui_owner = restored.filter(|&t| self.is_live(t));
    }

    /// A stopped sentence that is still running and not cancelled.
    fn is_live(&self, ticket: u64) -> bool {
        ticket >= self.cancelled_before
            && self.in_flight.contains(&ticket)
            && !self.withdrawn.contains(&ticket)
    }

    /// The sentence that gets the overlay and tray back after a later one
    /// was discarded or withdrawn: the newest one still running.
    fn survivor(&self) -> Option<u64> {
        self.in_flight
            .iter()
            .copied()
            .filter(|&t| self.is_live(t))
            .max()
    }

    fn disarm_cancel_key(&mut self) {
        // Unregistration can lose key-up; do not carry the latch into a new take.
        self.cancel_key_armed = false;
        self.cancel_key_down = false;
    }

    fn disarm_if_no_cancellable_work(&mut self) {
        if !self.in_flight.iter().any(|&ticket| self.is_live(ticket)) {
            self.disarm_cancel_key();
        }
    }

    #[cfg(any(windows, test))]
    fn accepts_non_repeating_cancel_press(&self) -> bool {
        self.cancel_key_armed
    }

    fn on_cancel_key(&mut self, pressed: bool) -> bool {
        // Ignore late edges after full cancel or drain, while the backend
        // finishes unregistering the shortcut asynchronously.
        if !self.cancel_key_armed {
            return false;
        }
        // A repeated key-down must not first cancel B, then cancel A.
        let was_down = std::mem::replace(&mut self.cancel_key_down, pressed);
        pressed && !was_down
    }

    /// One sentence's pipeline finished (inserted, or ended without text).
    /// Returns true if a discarded recording deferred its unload until now.
    fn on_processing_finished(&mut self, ticket: u64) -> bool {
        // Only a sentence the coordinator is waiting on counts. After a
        // panicked stop the state was reset; a late finish from before it
        // must not end a newer recording or processing stage (#2408).
        let Some(position) = self.in_flight.iter().position(|t| *t == ticket) else {
            debug!("Ignoring pipeline finish for unknown ticket {ticket}");
            return false;
        };
        self.in_flight.remove(position);
        self.withdrawn.retain(|&t| t != ticket);
        if self.ui_owner == Some(ticket) {
            self.ui_owner = None;
        }
        if self.stage == Stage::Processing {
            if self.in_flight.is_empty() {
                self.settle();
                return std::mem::take(&mut self.unload_after_discard);
            }
            self.disarm_if_no_cancellable_work();
        }
        false
    }

    /// Reconcile the optimistic `Stage::Recording` after the executor reports
    /// whether recording actually began (microphone access can be denied).
    fn on_start_result(&mut self, binding_id: &str, started: bool) {
        if matches!(&self.stage, Stage::Recording(id) if id == binding_id) {
            if started {
                self.ui_owner = self.recording_ticket;
                self.cancel_key_armed = true;
                // The new take now owns the model's recording lifecycle.
                self.unload_after_discard = false;
            } else {
                self.settle();
            }
        }
    }

    /// Optimistic transition to `Recording`; rolled back via
    /// [`CoordinatorState::on_start_result`] if the effect fails to start
    /// recording for real.
    fn begin_recording(
        &mut self,
        binding_id: String,
        hotkey_string: String,
        pressed_at: Instant,
        locked: bool,
    ) -> Effect {
        self.queued_recording = !self.in_flight.is_empty();
        self.recording_ticket = Some(self.next_ticket);
        self.next_ticket += 1;
        self.stage = Stage::Recording(binding_id.clone());
        self.hold = Some(Hold { pressed_at, locked });
        Effect::Start {
            binding_id,
            hotkey_string,
        }
    }

    fn begin_processing(&mut self, binding_id: String, hotkey_string: String) -> Effect {
        let ticket = self.recording_ticket.take().unwrap_or_else(|| {
            let ticket = self.next_ticket;
            self.next_ticket += 1;
            ticket
        });
        self.in_flight.push(ticket);
        self.stage = Stage::Processing;
        self.queued_recording = false;
        self.hold = None;
        Effect::Stop {
            binding_id,
            hotkey_string,
            ticket,
        }
    }
}

/// Serialises all transcription lifecycle events through a single thread
/// to eliminate race conditions between keyboard shortcuts, signals, and
/// the async transcribe-paste pipeline. The thread is a thin shell: it
/// transports commands to the pure [`CoordinatorState`] and executes the
/// returned [`Effect`]s.
pub struct TranscriptionCoordinator {
    tx: Sender<Command>,
}

pub fn is_transcribe_binding(id: &str) -> bool {
    id == "transcribe" || id == "transcribe_with_post_process"
}

impl TranscriptionCoordinator {
    pub fn new(app: AppHandle) -> Self {
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut state = CoordinatorState::new();

                loop {
                    let cmd = if let Some(deadline) = state.grace_deadline() {
                        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                            Ok(cmd) => cmd,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let was_locked = state.is_recording_locked();
                                if let Some(effect) = state.on_grace_expired() {
                                    run_effect_guarded(&app, &mut state, effect);
                                }
                                if !was_locked && state.is_recording_locked() {
                                    emit_recording_phase(&app, RecordingPhase::Locked);
                                }
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(cmd) => cmd,
                            Err(_) => break,
                        }
                    };

                    let was_locked = state.is_recording_locked();
                    match cmd {
                        Command::Input(input) => {
                            // Hold durations are measured edge-to-edge via the
                            // sender's stamp, so time spent blocked in a prior
                            // effect (first-activation mic init) cannot turn a
                            // tap into a hold (#2089).
                            let now = input.received_at;
                            if let Some(effect) = state.on_input(input, now) {
                                run_effect_guarded(&app, &mut state, effect);
                            }
                        }
                        Command::Cancel => cancel(&app, &mut state, CancelSource::Explicit),
                        Command::CancelShortcut { pressed } => {
                            if state.on_cancel_key(pressed) {
                                cancel(&app, &mut state, CancelSource::Shortcut);
                            }
                        }
                        #[cfg(windows)]
                        Command::WindowsEscapePress => {
                            if state.accepts_non_repeating_cancel_press() {
                                cancel(&app, &mut state, CancelSource::Shortcut);
                            }
                        }
                        Command::CancelSentence { sentence } => {
                            cancel_sentence(&app, &mut state, sentence)
                        }
                        Command::ProcessingFinished { ticket } => {
                            let was_armed = state.cancel_key_armed;
                            let unload = state.on_processing_finished(ticket);
                            if was_armed && !state.cancel_key_armed {
                                unregister_cancel_after_dictation(&app);
                            }
                            if unload {
                                app.state::<Arc<TranscriptionManager>>()
                                    .maybe_unload_immediately(
                                        "discarded queued recording after drain",
                                    );
                            }
                        }
                    }
                    if !was_locked && state.is_recording_locked() {
                        emit_recording_phase(&app, RecordingPhase::Locked);
                    }
                }
                debug!("Transcription coordinator exited");
            }));
            if let Err(e) = result {
                error!("Transcription coordinator panicked: {}", panic_message(&*e));
            }
        });

        Self { tx }
    }

    /// Send a keyboard input event for a transcribe binding. `hold_threshold`
    /// only matters for [`ShortcutActivation::HoldOrToggle`].
    pub fn send_input(
        &self,
        binding_id: &str,
        hotkey_string: &str,
        is_pressed: bool,
        mode: ShortcutActivation,
        hold_threshold: Duration,
    ) {
        self.send(
            binding_id,
            hotkey_string,
            is_pressed,
            mode,
            hold_threshold,
            false,
        );
    }

    /// Send an external trigger (SIGUSR2, CLI flag). Always a toggle press,
    /// always exempt from debounce — see [`InputEvent::external`].
    pub fn send_external_input(&self, binding_id: &str, source: &str) {
        self.send(
            binding_id,
            source,
            true,
            ShortcutActivation::Toggle,
            Duration::ZERO,
            true,
        );
    }

    fn send(
        &self,
        binding_id: &str,
        hotkey_string: &str,
        is_pressed: bool,
        mode: ShortcutActivation,
        hold_threshold: Duration,
        external: bool,
    ) {
        if self
            .tx
            .send(Command::Input(InputEvent {
                binding_id: binding_id.to_string(),
                hotkey_string: hotkey_string.to_string(),
                is_pressed,
                mode,
                hold_threshold,
                external,
                received_at: Instant::now(),
            }))
            .is_err()
        {
            warn!("Transcription coordinator channel closed");
        }
    }

    pub fn request_cancel(&self) {
        self.send_cancel_command(Command::Cancel);
    }

    /// The overlay's "cancel this sentence" button for the sentence it showed.
    pub fn request_cancel_sentence(&self, sentence: u64) {
        self.send_cancel_command(Command::CancelSentence { sentence });
    }

    pub fn send_cancel_key(&self, pressed: bool) {
        self.send_cancel_command(Command::CancelShortcut { pressed });
    }

    #[cfg(windows)]
    pub fn windows_escape_sender(&self) -> impl Fn() + Send + 'static {
        let tx = self.tx.clone();
        move || {
            let _ = tx.send(Command::WindowsEscapePress);
        }
    }

    fn send_cancel_command(&self, command: Command) {
        if self.tx.send(command).is_err() {
            warn!("Transcription coordinator channel closed");
        }
    }

    /// A stopped sentence's pipeline finished; see `dictation_turns`.
    pub fn notify_processing_finished(&self, ticket: u64) {
        if self
            .tx
            .send(Command::ProcessingFinished { ticket })
            .is_err()
        {
            warn!("Transcription coordinator channel closed");
        }
    }
}

/// Text of a panic payload. `{:?}` on `Box<dyn Any>` prints only
/// `Any { .. }`, which hid the cause in upstream #2408.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text
    } else {
        "<non-string panic payload>"
    }
}

/// Runs one effect so that a panic inside it (for example in tray, overlay or
/// other UI work on the start path, upstream #2408) cannot end the
/// coordinator thread and leave the hotkey dead. On a panic the message is
/// logged, `recover` abandons whatever the effect had begun, and the state
/// returns to Idle so the next press starts normally. Returns whether the
/// effect completed.
fn run_effect_isolated(
    state: &mut CoordinatorState,
    effect: Effect,
    run: impl FnOnce(&mut CoordinatorState, Effect),
    recover: impl FnOnce(),
) -> bool {
    let outcome =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut *state, effect)));
    match outcome {
        Ok(()) => true,
        Err(payload) => {
            error!(
                "Transcription coordinator effect panicked; cancelling and returning to idle: {}",
                panic_message(&*payload)
            );
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(recover)) {
                error!(
                    "Cancelling after a coordinator panic also panicked: {}",
                    panic_message(&*payload)
                );
            }
            state.reset();
            false
        }
    }
}

fn run_effect_guarded(app: &AppHandle, state: &mut CoordinatorState, effect: Effect) {
    run_effect_isolated(
        state,
        effect,
        |state, effect| run_effect(app, state, effect),
        || {
            // Not cancel_current_operation: its queued Cancel would reach the
            // coordinator after the reset and could end a newer recording.
            crate::utils::abandon_current_operation(app);
        },
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelSource {
    Shortcut,
    /// Tray ("cancel all") and CLI requests retain whole-pipeline
    /// cancellation. The overlay's button names its sentence instead; see
    /// [`CoordinatorState::on_cancel_sentence`].
    Explicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelScope {
    QueuedRecording,
    /// A stopped sentence waiting behind an earlier one, withdrawn alone.
    QueuedSentence(u64),
    All,
    /// A stale overlay click: nothing is cancelled.
    Ignored,
}

impl CancelScope {
    fn apply(self, discard_recording: impl FnOnce(), cancel_all: impl FnOnce()) {
        match self {
            Self::QueuedRecording => discard_recording(),
            Self::All => cancel_all(),
            // Callers handle a withdrawn sentence themselves.
            Self::QueuedSentence(_) | Self::Ignored => {}
        }
    }
}

fn unregister_cancel_after_dictation(app: &AppHandle) {
    // Do not let a shortcut backend panic skip actual capture/decode cleanup.
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::shortcut::unregister_cancel_shortcut(app);
    })) {
        error!(
            "Cancel shortcut cleanup panicked: {}",
            panic_message(&*payload)
        );
    }
}

fn cancel(app: &AppHandle, state: &mut CoordinatorState, source: CancelSource) {
    let was_busy = state.stage != Stage::Idle;
    let scope = state.on_cancel(source);
    apply_cancel(app, state, scope, was_busy);
}

/// The overlay's "cancel this sentence" button.
fn cancel_sentence(app: &AppHandle, state: &mut CoordinatorState, sentence: u64) {
    let was_busy = state.stage != Stage::Idle;
    let scope = state.on_cancel_sentence(sentence);
    if scope == CancelScope::Ignored {
        debug!("Overlay cancel for sentence {sentence} ignored: it no longer owns the overlay");
        return;
    }
    apply_cancel(app, state, scope, was_busy);
}

fn apply_cancel(app: &AppHandle, state: &mut CoordinatorState, scope: CancelScope, was_busy: bool) {
    let still_processing = state.stage == Stage::Processing;
    let mut restored = None;
    let mut handed_back = scope == CancelScope::QueuedRecording;
    let mut nothing = false;
    // Do not let UI cleanup panics kill the coordinator.
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match scope {
        CancelScope::QueuedSentence(ticket) => {
            use crate::dictation_turns::Withdrawal;
            match crate::dictation_turns::withdraw(ticket) {
                Withdrawal::Withdrawn => {
                    state.on_withdrawn(ticket);
                    handed_back = true;
                    restored = state
                        .survivor()
                        .filter(|&t| crate::actions::restore_sentence_ui(app, t));
                }
                // Every earlier sentence has already given up its turn (its
                // report is still on the way): this one is all that is left.
                Withdrawal::HasTurn => {
                    state.on_cancel(CancelSource::Explicit);
                    crate::utils::cancel_all_dictation_work(app);
                }
                // It has already ended by itself: nothing to cancel.
                Withdrawal::Gone => nothing = true,
            }
        }
        CancelScope::QueuedRecording => {
            restored =
                crate::utils::discard_queued_recording(app, still_processing, state.survivor());
        }
        scope => scope.apply(|| {}, || crate::utils::cancel_all_dictation_work(app)),
    })) {
        error!(
            "Dictation cancellation panicked: {}",
            panic_message(&*payload)
        );
    }
    // A full cancel disables Esc even if cancelled work has yet to drain.
    // After a scoped discard it stays armed only for any surviving sentence.
    if !state.cancel_key_armed {
        unregister_cancel_after_dictation(app);
    }
    if handed_back {
        state.hand_back_ui(restored);
    }
    if was_busy && !nothing {
        emit_recording_phase(app, RecordingPhase::Cancelled);
    }
}

fn run_effect(app: &AppHandle, state: &mut CoordinatorState, effect: Effect) {
    match effect {
        Effect::Start {
            binding_id,
            hotkey_string,
        } => {
            // The overlay this start shows is the new take's.
            crate::actions::announce_take(state.recording_ticket);
            let started = start(app, &binding_id, &hotkey_string, state.queued_recording);
            crate::actions::announce_take(None);
            state.on_start_result(&binding_id, started);
            if !started {
                // A start can fail before or after taking the overlay over.
                state.hand_back_ui(crate::actions::sentence_owning_ui());
            }
            if started {
                emit_recording_phase(app, RecordingPhase::Started);
            }
        }
        Effect::Stop {
            binding_id,
            hotkey_string,
            ticket,
        } => {
            // Finishes the ticket if the stop below never claims it.
            let _unclaimed = crate::dictation_turns::hand_over(app, ticket);
            stop(app, &binding_id, &hotkey_string);
            emit_recording_phase(app, RecordingPhase::Stopped);
        }
        Effect::RefuseBusy { binding_id } => {
            debug!("Press for '{binding_id}' refused: the previous sentence is still processing");
            crate::notices::raise(
                app,
                crate::notices::Notice::new(
                    crate::notices::NoticeCode::PreviousSentenceProcessing,
                    crate::notices::NoticeSource::Dictation,
                ),
            );
        }
    }
}

/// Execute a start effect; returns whether recording actually began, so the
/// state machine can roll back its optimistic transition on failure.
fn start(app: &AppHandle, binding_id: &str, hotkey_string: &str, queued: bool) -> bool {
    let Some(action) = ACTION_MAP.get(binding_id) else {
        warn!("No action in ACTION_MAP for '{binding_id}'");
        return false;
    };
    action.start_with_queue(app, binding_id, hotkey_string, queued);
    let recording = app
        .try_state::<Arc<AudioRecordingManager>>()
        .is_some_and(|a| a.is_recording());
    if !recording {
        debug!("Start for '{binding_id}' did not begin recording; staying idle");
    }
    recording
}

fn stop(app: &AppHandle, binding_id: &str, hotkey_string: &str) {
    let Some(action) = ACTION_MAP.get(binding_id) else {
        warn!("No action in ACTION_MAP for '{binding_id}'");
        return;
    };
    action.stop(app, binding_id, hotkey_string);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_to_talk_release_while_recording_defers_release() {
        assert_eq!(
            classify_ptt_event(None, false, true, "transcribe", Some("transcribe")),
            PttAction::DeferRelease
        );
    }

    #[test]
    fn push_to_talk_press_matching_pending_release_cancels_release() {
        assert_eq!(
            classify_ptt_event(
                Some("transcribe"),
                true,
                true,
                "transcribe",
                Some("transcribe")
            ),
            PttAction::CancelRelease
        );
    }

    #[test]
    fn toggle_mode_press_and_release_pass_through() {
        assert_eq!(
            classify_ptt_event(
                Some("transcribe"),
                true,
                false,
                "transcribe",
                Some("transcribe")
            ),
            PttAction::Passthrough
        );
        assert_eq!(
            classify_ptt_event(None, false, false, "transcribe", Some("transcribe")),
            PttAction::Passthrough
        );
    }

    #[test]
    fn press_for_different_binding_than_pending_release_passes_through() {
        assert_eq!(
            classify_ptt_event(
                Some("transcribe"),
                true,
                true,
                "transcribe_with_post_process",
                Some("transcribe")
            ),
            PttAction::Passthrough
        );
    }

    #[test]
    fn press_matching_pending_release_cancels_without_recording_state() {
        assert_eq!(
            classify_ptt_event(Some("transcribe"), true, true, "transcribe", None),
            PttAction::CancelRelease
        );
    }

    // ---------------------------------------------------------------------
    // Sequence-level regression coverage for issue #1539.
    //
    // Under X11 key auto-repeat, holding a push-to-talk key does not emit one
    // long press. It emits the initial press followed by a stream of
    // synthesized release/press pairs, then a single genuine release on key-up.
    // Before the fix, every synthesized release passed straight through and
    // stopped recording, so holding the key "rapidly toggled" recording on and
    // off. The fix defers each release for a short grace window and cancels it
    // when the matching auto-repeat press arrives.
    //
    // The unit tests above assert the classifiers in isolation. The harness
    // below drives the real `CoordinatorState` through whole event sequences
    // — the same `on_input` / `on_grace_expired` handlers the coordinator
    // thread runs — so a burst can be exercised deterministically without a
    // Tauri AppHandle or real timers, and the tests can never drift from the
    // production transitions.
    // ---------------------------------------------------------------------

    const BINDING: &str = "transcribe";

    #[derive(Clone, Copy)]
    enum Ev {
        /// A key-down event (real initial press or a synthesized auto-repeat press).
        Press,
        /// A key-up event (synthesized auto-repeat release or the genuine key-up).
        Release,
        /// The `RELEASE_GRACE` window elapsed with no cancelling press arriving.
        Grace,
    }

    struct DriveResult {
        starts: u32,
        stops: u32,
        stage: Stage,
    }

    fn ptt_input(is_pressed: bool) -> InputEvent {
        InputEvent {
            binding_id: BINDING.to_string(),
            hotkey_string: BINDING.to_string(),
            is_pressed,
            mode: ShortcutActivation::PushToTalk,
            hold_threshold: Duration::ZERO,
            external: false,
            received_at: Instant::now(),
        }
    }

    /// Feeds an event sequence to a real [`CoordinatorState`] the way the
    /// coordinator thread would; effects are counted instead of executed.
    fn drive(events: &[Ev]) -> DriveResult {
        let mut state = CoordinatorState::new();
        let mut clock = Instant::now();
        let mut starts = 0u32;
        let mut stops = 0u32;

        for ev in events {
            // Auto-repeat events arrive a few ms apart, well inside DEBOUNCE.
            clock += Duration::from_millis(5);

            let effect = match ev {
                Ev::Grace => state.on_grace_expired(),
                Ev::Press | Ev::Release => {
                    state.on_input(ptt_input(matches!(ev, Ev::Press)), clock)
                }
            };
            match effect {
                Some(Effect::Start { .. }) => starts += 1,
                Some(Effect::Stop { .. }) => stops += 1,
                Some(Effect::RefuseBusy { .. }) => panic!("nothing is processing here"),
                None => {}
            }
        }

        DriveResult {
            starts,
            stops,
            stage: state.stage,
        }
    }

    /// Initial press plus several synthesized release/press pairs, as X11 emits
    /// while a push-to-talk key is held down.
    fn autorepeat_burst() -> Vec<Ev> {
        let mut events = vec![Ev::Press];
        for _ in 0..6 {
            events.push(Ev::Release);
            events.push(Ev::Press);
        }
        events
    }

    /// Regression for #1539: a burst of X11 auto-repeat release/press pairs must
    /// not stop recording. Before the fix the first synthesized release stopped
    /// recording immediately (stops == 1, stage left Recording), which produced
    /// the rapid on/off toggling. With the fix the releases are coalesced and
    /// recording stays continuously active for the whole burst.
    #[test]
    fn x11_autorepeat_burst_does_not_toggle_recording() {
        let result = drive(&autorepeat_burst());
        assert_eq!(result.starts, 1, "recording should start exactly once");
        assert_eq!(
            result.stops, 0,
            "synthesized auto-repeat releases must not stop recording mid-burst"
        );
        assert_eq!(
            result.stage,
            Stage::Recording(BINDING.to_string()),
            "recording must remain active across the entire auto-repeat burst"
        );
    }

    /// Complements the burst test: once the key is genuinely released and the
    /// grace window elapses with no re-press, recording stops exactly once. This
    /// proves the debounce only coalesces synthesized releases and does not wedge
    /// the coordinator or swallow the real key-up.
    #[test]
    fn genuine_release_after_grace_stops_recording_once() {
        let mut events = autorepeat_burst();
        events.push(Ev::Release); // genuine key-up
        events.push(Ev::Grace); // grace window elapses, no cancelling press
        let result = drive(&events);
        assert_eq!(result.starts, 1, "recording should start exactly once");
        assert_eq!(
            result.stops, 1,
            "a genuine release should stop recording exactly once"
        );
        assert_eq!(result.stage, Stage::Processing);
    }

    // ---------------------------------------------------------------------
    // Sequence-level coverage of the busy-pipeline and cancel paths, driven
    // through the real machine.
    // ---------------------------------------------------------------------

    fn toggle_input(external: bool) -> InputEvent {
        toggle_input_for(BINDING, external)
    }

    fn toggle_input_for(binding_id: &str, external: bool) -> InputEvent {
        InputEvent {
            binding_id: binding_id.to_string(),
            hotkey_string: binding_id.to_string(),
            is_pressed: true,
            mode: ShortcutActivation::Toggle,
            hold_threshold: Duration::ZERO,
            external,
            received_at: Instant::now(),
        }
    }

    /// Start and stop one toggle recording so the machine sits in `Processing`.
    fn drive_into_processing(state: &mut CoordinatorState, now: Instant) {
        let effect = state.on_input(toggle_input(true), now);
        assert!(matches!(effect, Some(Effect::Start { .. })));
        let effect = state.on_input(toggle_input(true), now + Duration::from_millis(100));
        assert!(matches!(effect, Some(Effect::Stop { .. })));
        assert_eq!(state.stage, Stage::Processing);
    }

    const OTHER_BINDING: &str = "transcribe_with_post_process";

    /// External triggers fire on every edge by design (e.g. SIGUSR2 sent on
    /// both key press and release). Two edges inside the debounce window must
    /// both be honoured, or the parity desyncs and recording wedges on.
    #[test]
    fn external_edges_inside_debounce_window_are_not_dropped() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();

        let effect = state.on_input(toggle_input(true), now);
        assert!(matches!(effect, Some(Effect::Start { .. })));

        let effect = state.on_input(toggle_input(true), now + Duration::from_millis(5));
        assert!(
            matches!(effect, Some(Effect::Stop { .. })),
            "second external edge inside DEBOUNCE must stop the recording"
        );
        assert_eq!(state.stage, Stage::Processing);
    }

    /// Physical keyboard presses keep the debounce: a repeat inside the window
    /// is still dropped and recording stays active.
    #[test]
    fn keyboard_press_inside_debounce_window_is_still_dropped() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();

        let effect = state.on_input(toggle_input(false), now);
        assert!(matches!(effect, Some(Effect::Start { .. })));

        let effect = state.on_input(toggle_input(false), now + Duration::from_millis(5));
        assert!(
            effect.is_none(),
            "keyboard repeat inside DEBOUNCE must be debounced"
        );
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));
    }

    /// If the start effect fails to begin recording (e.g. microphone access
    /// denied), the optimistic transition rolls back to idle.
    #[test]
    fn failed_start_rolls_back_to_idle() {
        let mut state = CoordinatorState::new();

        let effect = state.on_input(ptt_input(true), Instant::now());
        assert!(matches!(effect, Some(Effect::Start { .. })));

        state.on_start_result(BINDING, false);
        assert_eq!(state.stage, Stage::Idle);
    }

    // ---------------------------------------------------------------------
    // Hold-or-toggle (the combined mode from #147) and the two legacy modes,
    // driven through the real machine on a synthetic clock. Recording starts
    // on key-down in every mode; the tests pin how each mode ends it.
    // ---------------------------------------------------------------------

    const HOLD_THRESHOLD: Duration = Duration::from_millis(300);

    /// S6 / upstream #2408: a failure on the start path (there, a tray icon
    /// update returning E_FAIL) must not end the coordinator. The effect
    /// runner panics the way the tray path did; the coordinator logs it,
    /// cancels once, returns to Idle, and the next press starts recording.
    #[test]
    fn tray_update_failure_no_panic() {
        let mode = ShortcutActivation::PushToTalk;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();
        let recovered = std::cell::Cell::new(0);

        let effect = state.on_input(input(mode, true), t0).expect("press starts");
        assert!(matches!(effect, Effect::Start { .. }));
        let completed = run_effect_isolated(
            &mut state,
            effect,
            |_, _| panic!("tray icon error: unspecified error (os error -2147467259)"),
            || recovered.set(recovered.get() + 1),
        );
        assert!(!completed);
        assert_eq!(
            recovered.get(),
            1,
            "the half-started take is cancelled once"
        );
        assert_eq!(state.stage, Stage::Idle);

        // The release of the failed take is harmless, and the hotkey still works.
        let _ = state.on_input(input(mode, false), t0 + ms(100));
        let _ = state.on_grace_expired();
        let effect = state
            .on_input(input(mode, true), t0 + ms(1_000))
            .expect("the next press starts again");
        let mut started = false;
        assert!(run_effect_isolated(
            &mut state,
            effect,
            |state, effect| {
                if let Effect::Start { binding_id, .. } = effect {
                    started = true;
                    state.on_start_result(&binding_id, true);
                }
            },
            || recovered.set(recovered.get() + 1),
        ));
        assert!(started);
        assert_eq!(recovered.get(), 1);
        assert!(matches!(state.stage, Stage::Recording(_)));

        // A panicking recovery is contained as well.
        let mut state = CoordinatorState::new();
        let effect = state.on_input(input(mode, true), t0 + ms(5_000)).unwrap();
        assert!(!run_effect_isolated(
            &mut state,
            effect,
            |_, _| panic!("start failed"),
            || panic!("cancel failed too"),
        ));
        assert_eq!(state.stage, Stage::Idle);
    }

    /// A stop that panics after its pipeline started: the coordinator resets
    /// to Idle, the next press records, and the old pipeline's late finish
    /// does not end that new recording.
    #[test]
    fn late_finish_after_stop_panic_keeps_new_recording() {
        let mode = ShortcutActivation::PushToTalk;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        let start = state.on_input(input(mode, true), t0).unwrap();
        assert!(run_effect_isolated(
            &mut state,
            start,
            |state, effect| {
                if let Effect::Start { binding_id, .. } = effect {
                    state.on_start_result(&binding_id, true);
                }
            },
            || {}
        ));
        assert!(state.on_input(input(mode, false), t0 + ms(800)).is_none());
        let stop = state.on_grace_expired().expect("the release stops");
        let Effect::Stop {
            ticket: old_ticket, ..
        } = &stop
        else {
            panic!("expected Stop, got {stop:?}");
        };
        let old_ticket = *old_ticket;
        assert_eq!(state.stage, Stage::Processing);
        assert!(!run_effect_isolated(
            &mut state,
            stop,
            |_, _| panic!("tray icon error after the pipeline was spawned"),
            || {}
        ));
        assert_eq!(state.stage, Stage::Idle);

        let start = state.on_input(input(mode, true), t0 + ms(2_000)).unwrap();
        assert!(run_effect_isolated(
            &mut state,
            start,
            |state, effect| {
                if let Effect::Start { binding_id, .. } = effect {
                    state.on_start_result(&binding_id, true);
                }
            },
            || {}
        ));
        assert!(matches!(state.stage, Stage::Recording(_)));

        // The first pipeline finishes late.
        state.on_processing_finished(old_ticket);
        assert!(
            matches!(state.stage, Stage::Recording(_)),
            "a stale finish must not end the new recording"
        );
        // The reset kept the ticket counter: the new sentence gets a new one.
        assert!(state.on_input(input(mode, false), t0 + ms(2_800)).is_none());
        match state.on_grace_expired() {
            Some(Effect::Stop { ticket, .. }) => assert!(ticket > old_ticket),
            other => panic!("expected Stop, got {other:?}"),
        }
    }

    #[test]
    fn panic_message_shows_string_payloads() {
        let text = std::panic::catch_unwind(|| panic!("static text")).unwrap_err();
        assert_eq!(panic_message(&*text), "static text");
        let owned = std::panic::catch_unwind(|| panic!("formatted {}", 42)).unwrap_err();
        assert_eq!(panic_message(&*owned), "formatted 42");
        let other = std::panic::catch_unwind(|| std::panic::panic_any(7_u8)).unwrap_err();
        assert_eq!(panic_message(&*other), "<non-string panic payload>");
    }

    fn input(mode: ShortcutActivation, is_pressed: bool) -> InputEvent {
        InputEvent {
            binding_id: BINDING.to_string(),
            hotkey_string: BINDING.to_string(),
            is_pressed,
            mode,
            hold_threshold: HOLD_THRESHOLD,
            external: false,
            received_at: Instant::now(),
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Hold-or-toggle: a key held past the threshold is push-to-talk — the
    /// (deferred) release stops recording.
    #[test]
    fn hold_or_toggle_long_hold_stops_on_release() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        assert!(matches!(
            state.on_input(input(mode, true), t0),
            Some(Effect::Start { .. })
        ));
        assert!(state.on_input(input(mode, false), t0 + ms(800)).is_none());
        assert!(
            matches!(state.on_grace_expired(), Some(Effect::Stop { .. })),
            "an 800ms hold must stop when its release grace elapses"
        );
        assert_eq!(state.stage, Stage::Processing);
    }

    /// Hold-or-toggle: a tap keeps recording (locked on); the next press stops.
    #[test]
    fn hold_or_toggle_tap_locks_recording_until_next_press() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        assert!(matches!(
            state.on_input(input(mode, true), t0),
            Some(Effect::Start { .. })
        ));
        assert!(state.on_input(input(mode, false), t0 + ms(120)).is_none());
        assert!(
            state.on_grace_expired().is_none(),
            "a 120ms tap must not stop recording"
        );
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));
        assert!(state.is_locked());

        // Seconds later the user presses again to finish.
        let stop = state.on_input(input(mode, true), t0 + ms(5000));
        assert!(matches!(stop, Some(Effect::Stop { .. })));
        assert_eq!(state.stage, Stage::Processing);
        // The release of that stopping press lands in the busy window and is
        // ignored: it starts nothing.
        assert!(state.on_input(input(mode, false), t0 + ms(5080)).is_none());
        assert!(state.on_grace_expired().is_none());
        state.on_processing_finished(ticket_of(&stop));
        assert_eq!(state.stage, Stage::Idle);
    }

    /// Regression for #2089: the first activation after startup blocks the
    /// coordinator thread in `Effect::Start` while the microphone initializes
    /// (~400ms in the report). A short tap whose release is queued behind
    /// that block must still classify as a tap. The loop therefore measures
    /// the hold from the sender's `received_at` stamps (edge-to-edge), never
    /// from its own dequeue time; this drives the machine with exactly those
    /// stamps. Before the fix the release was stamped at dequeue — after the
    /// init — so a 150ms tap measured past the 300ms threshold, the
    /// just-started recording stopped on the spot, and the transcription
    /// came back empty.
    #[test]
    fn auto_mode_tap_survives_first_activation_start_latency() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        let mut press = input(mode, true);
        press.received_at = t0;
        assert!(matches!(
            state.on_input(press, t0),
            Some(Effect::Start { .. })
        ));

        // The user taps: the key really goes up 150ms in, while the
        // coordinator is still blocked initializing the microphone. The
        // release carries the edge time, not the much later dequeue time.
        let mut release = input(mode, false);
        release.received_at = t0 + ms(150);
        assert!(state.on_input(release, t0 + ms(150)).is_none());
        assert!(
            state.on_grace_expired().is_none(),
            "a 150ms tap measured edge-to-edge must not stop the recording"
        );
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));
        assert!(state.is_locked(), "the tap must lock the session on");

        // The next press — long after the drain of that empty start — is what
        // ends the session, per tap semantics.
        let mut stop_press = input(mode, true);
        stop_press.received_at = t0 + ms(5000);
        assert!(matches!(
            state.on_input(stop_press, t0 + ms(5000)),
            Some(Effect::Stop { .. })
        ));
    }

    /// Hold-or-toggle: a locked session ignores stray releases — only a press
    /// ends it.
    #[test]
    fn hold_or_toggle_locked_session_ignores_release() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        state.on_input(input(mode, true), t0);
        state.on_input(input(mode, false), t0 + ms(100));
        assert!(state.on_grace_expired().is_none());
        assert!(state.is_locked());

        assert!(state.on_input(input(mode, false), t0 + ms(900)).is_none());
        assert!(
            state.grace_deadline().is_none(),
            "no release may be deferred once locked"
        );
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));
    }

    /// Hold-or-toggle: while the key is genuinely held, extra presses do not
    /// stop the recording (that is the release's job).
    #[test]
    fn hold_or_toggle_press_while_held_is_ignored() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        state.on_input(input(mode, true), t0);
        assert!(state.on_input(input(mode, true), t0 + ms(400)).is_none());
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));
        assert!(!state.is_locked());
    }

    /// Hold-or-toggle under X11 auto-repeat: the synthesized release/press
    /// pairs must not be misread as taps. The hold is measured from the
    /// original key-down to the genuine key-up.
    #[test]
    fn hold_or_toggle_autorepeat_burst_is_one_long_hold() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();
        let mut clock = t0;

        assert!(matches!(
            state.on_input(input(mode, true), clock),
            Some(Effect::Start { .. })
        ));
        // ~600ms of auto-repeat pairs a few ms apart.
        for _ in 0..60 {
            clock += ms(5);
            assert!(state.on_input(input(mode, false), clock).is_none());
            clock += ms(5);
            assert!(state.on_input(input(mode, true), clock).is_none());
            assert!(
                state.grace_deadline().is_none(),
                "auto-repeat press must cancel the deferred release"
            );
        }
        assert!(!state.is_locked(), "no tap may be classified mid-burst");

        clock += ms(5);
        assert!(state.on_input(input(mode, false), clock).is_none());
        assert!(
            matches!(state.on_grace_expired(), Some(Effect::Stop { .. })),
            "the genuine release after a ~600ms hold must stop recording"
        );
    }

    /// Toggle: releases never stop, the next press does. (Toggle is the
    /// combined machine with the session locked from the start.)
    #[test]
    fn toggle_mode_ignores_release_and_stops_on_next_press() {
        let mode = ShortcutActivation::Toggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        assert!(matches!(
            state.on_input(input(mode, true), t0),
            Some(Effect::Start { .. })
        ));
        assert!(state.is_locked());
        assert!(state.on_input(input(mode, false), t0 + ms(100)).is_none());
        assert!(
            state.grace_deadline().is_none(),
            "toggle never defers releases"
        );
        assert!(state.on_input(input(mode, false), t0 + ms(3000)).is_none());
        assert!(matches!(
            state.on_input(input(mode, true), t0 + ms(4000)),
            Some(Effect::Stop { .. })
        ));
    }

    /// Push-to-talk: even a very short press stops on release — there is no
    /// tap-to-lock in this mode (hold threshold of zero).
    #[test]
    fn push_to_talk_short_press_still_stops_on_release() {
        let mode = ShortcutActivation::PushToTalk;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        assert!(matches!(
            state.on_input(input(mode, true), t0),
            Some(Effect::Start { .. })
        ));
        assert!(state.on_input(input(mode, false), t0 + ms(40)).is_none());
        assert!(matches!(
            state.on_grace_expired(),
            Some(Effect::Stop { .. })
        ));
    }

    /// Cancel (Escape) during a locked hold-or-toggle session resets cleanly so
    /// the next press starts a fresh recording rather than stopping a dead one.
    #[test]
    fn hold_or_toggle_cancel_clears_locked_session() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        state.on_input(input(mode, true), t0);
        state.on_input(input(mode, false), t0 + ms(100));
        assert!(state.on_grace_expired().is_none());
        assert!(state.is_locked());

        state.on_cancel(CancelSource::Shortcut);
        assert_eq!(state.stage, Stage::Idle);
        assert!(!state.is_locked());
        assert!(matches!(
            state.on_input(input(mode, true), t0 + ms(2000)),
            Some(Effect::Start { .. })
        ));
    }

    /// Switching to toggle while an unlocked hold recording is running must not
    /// strand it: in toggle mode a press always stops.
    #[test]
    fn toggle_press_stops_recording_started_as_hold() {
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        state.on_input(input(ShortcutActivation::HoldOrToggle, true), t0);
        assert!(!state.is_locked());
        assert!(matches!(
            state.on_input(input(ShortcutActivation::Toggle, true), t0 + ms(2000)),
            Some(Effect::Stop { .. })
        ));
    }

    // Hold-vs-tap classification while the previous transcription is busy.
    fn hold_or_toggle_into_processing(state: &mut CoordinatorState, t0: Instant) {
        let mode = ShortcutActivation::HoldOrToggle;
        assert!(matches!(
            state.on_input(input(mode, true), t0),
            Some(Effect::Start { .. })
        ));
        assert!(state.on_input(input(mode, false), t0 + ms(800)).is_none());
        assert!(matches!(
            state.on_grace_expired(),
            Some(Effect::Stop { .. })
        ));
        assert_eq!(state.stage, Stage::Processing);
    }

    // ---------------------------------------------------------------------
    // A press while earlier sentences are still being transcribed or
    // inserted (plan v4 Review Focus 3; RAK-16, Chief 2026-12-10). Upstream
    // remembered the press and opened the microphone only after the drain,
    // so a sentence spoken in between was lost. Shengxie records it at once,
    // queues it (one sentence at most) and inserts it after the earlier one.
    // ---------------------------------------------------------------------

    fn ticket_of(effect: &Option<Effect>) -> u64 {
        match effect {
            Some(Effect::Stop { ticket, .. }) => *ticket,
            other => panic!("expected Stop, got {other:?}"),
        }
    }

    /// PTT press → deferred release → grace: one sentence stopped.
    fn ptt_sentence(
        state: &mut CoordinatorState,
        pressed: Instant,
        held: Duration,
    ) -> Option<Effect> {
        let start = state.on_input(ptt_input(true), pressed);
        assert!(
            matches!(start, Some(Effect::Start { .. })),
            "the press must open the microphone at once, got {start:?}"
        );
        state.on_start_result(BINDING, true);
        assert!(state.on_input(ptt_input(false), pressed + held).is_none());
        state.on_grace_expired()
    }

    /// The Review Focus 3 pin: a second sentence spoken while the first is
    /// still transcribing is recorded from its own key-down, waits its turn,
    /// and both are inserted exactly once, in the order they were spoken,
    /// even when the second transcribes faster. A third press while both are
    /// pending is refused with a notice, never silently dropped, and opens no
    /// microphone. The pipelines here are threads standing in for
    /// transcription + paste; turn order is the production
    /// `DictationTurns`, and finishes go back through `on_processing_finished`
    /// the way `dictation_turns::finish` sends them.
    #[test]
    fn press_while_transcribing_is_pinned() {
        use shengxie_core::dictation_queue::DictationTurns;
        use std::sync::{mpsc, Arc, Mutex};

        let turns = Arc::new(DictationTurns::new());
        let inserted = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (finished_tx, finished_rx) = mpsc::channel::<u64>();
        let spawn_pipeline = |ticket: u64, text: &'static str, transcribe: Duration| {
            turns.enqueue(ticket);
            let turns = Arc::clone(&turns);
            let inserted = Arc::clone(&inserted);
            let finished_tx = finished_tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(transcribe);
                assert!(turns.wait_turn(ticket));
                inserted.lock().unwrap().push(text);
                turns.finish(ticket);
                finished_tx.send(ticket).unwrap();
            })
        };

        let mut state = CoordinatorState::new();
        let t0 = Instant::now();

        // Sentence A: spoken and stopped; its pipeline is slow.
        let a = ticket_of(&ptt_sentence(&mut state, t0, ms(1_500)));
        assert_eq!(state.stage, Stage::Processing);
        let pipeline_a = spawn_pipeline(a, "A", ms(150));

        // Sentence B: pressed while A transcribes. Recording starts on this
        // key-down, not after A drains.
        let b = ticket_of(&ptt_sentence(&mut state, t0 + ms(1_600), ms(900)));
        assert_ne!(a, b);
        assert_eq!(state.in_flight, vec![a, b]);
        assert_eq!(state.stage, Stage::Processing);
        let pipeline_b = spawn_pipeline(b, "B", ms(10));

        // A third press with A processing and B queued: refused with a notice.
        let refused = state.on_input(ptt_input(true), t0 + ms(2_700));
        assert!(
            matches!(refused, Some(Effect::RefuseBusy { .. })),
            "a press beyond the queue must be refused out loud, got {refused:?}"
        );
        assert_eq!(state.stage, Stage::Processing, "no microphone opened");
        assert!(state.on_input(ptt_input(false), t0 + ms(2_800)).is_none());
        assert!(state.on_grace_expired().is_none());
        assert_eq!(
            state.in_flight,
            vec![a, b],
            "the refused press queued nothing"
        );

        pipeline_a.join().unwrap();
        pipeline_b.join().unwrap();
        drop(finished_tx);
        let finish_order: Vec<u64> = finished_rx.iter().collect();
        assert_eq!(finish_order, vec![a, b]);
        for ticket in &finish_order {
            state.on_processing_finished(*ticket);
        }

        assert_eq!(
            *inserted.lock().unwrap(),
            vec!["A", "B"],
            "no sentence lost, repeated or reordered"
        );
        assert!(turns.is_empty());
        assert!(state.in_flight.is_empty());
        assert_eq!(state.stage, Stage::Idle);

        // Once drained, the hotkey works as usual.
        let c = ptt_sentence(&mut state, t0 + ms(4_000), ms(500));
        assert!(matches!(c, Some(Effect::Stop { .. })));
    }

    /// Rewrites upstream `press_during_processing_starts_after_drain`: the
    /// press while busy starts recording at once instead of after the drain.
    #[test]
    fn press_during_processing_starts_at_once() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();

        let first = ptt_sentence(&mut state, now, ms(100));
        let first = ticket_of(&first);

        let effect = state.on_input(ptt_input(true), now + ms(200));
        assert!(
            matches!(effect, Some(Effect::Start { .. })),
            "busy pipeline must record now, not remember"
        );
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));

        // The earlier sentence finishing does not touch the new recording.
        state.on_processing_finished(first);
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));
        assert!(state.in_flight.is_empty());
    }

    /// Rewrites upstream `ptt_tap_inside_busy_window_nets_noop`: a 40 ms
    /// push-to-talk tap while busy is recorded and queued, not dropped. (A
    /// clip that short then ends quietly at the "too short" gate, exactly as
    /// it would when idle.)
    #[test]
    fn ptt_tap_inside_busy_window_records_and_queues() {
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();
        hold_or_toggle_into_processing(&mut state, t0);

        assert!(matches!(
            state.on_input(ptt_input(true), t0 + ms(1000)),
            Some(Effect::Start { .. })
        ));
        assert!(state.on_input(ptt_input(false), t0 + ms(1040)).is_none());
        assert!(matches!(
            state.on_grace_expired(),
            Some(Effect::Stop { .. })
        ));
        assert_eq!(state.in_flight.len(), 2);
        assert_eq!(state.stage, Stage::Processing);
    }

    /// Rewrites upstream `hold_or_toggle_completed_hold_during_processing_nets_noop`:
    /// a 600 ms hold that ends while the earlier sentence is still processing
    /// was recorded the whole time and is queued, not forgotten.
    #[test]
    fn hold_or_toggle_completed_hold_during_processing_is_recorded() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();
        hold_or_toggle_into_processing(&mut state, t0);

        assert!(matches!(
            state.on_input(input(mode, true), t0 + ms(1000)),
            Some(Effect::Start { .. })
        ));
        assert!(state.on_input(input(mode, false), t0 + ms(1600)).is_none());
        assert!(
            matches!(state.on_grace_expired(), Some(Effect::Stop { .. })),
            "a 600ms hold stops and queues its sentence"
        );
        assert_eq!(state.in_flight.len(), 2);
    }

    /// Hold-or-toggle tap while busy: recording starts at once and the tap
    /// locks it on, as it would when idle; the next press stops it.
    #[test]
    fn hold_or_toggle_tap_during_processing_locks_new_recording() {
        let mode = ShortcutActivation::HoldOrToggle;
        let mut state = CoordinatorState::new();
        let t0 = Instant::now();
        hold_or_toggle_into_processing(&mut state, t0);

        assert!(matches!(
            state.on_input(input(mode, true), t0 + ms(1000)),
            Some(Effect::Start { .. })
        ));
        assert!(state.on_input(input(mode, false), t0 + ms(1100)).is_none());
        assert!(state.on_grace_expired().is_none());
        assert!(state.is_recording_locked());
        assert!(matches!(
            state.on_input(input(mode, true), t0 + ms(3000)),
            Some(Effect::Stop { .. })
        ));
        assert_eq!(state.in_flight.len(), 2);
    }

    /// Toggle triggers while busy: the first press records, the second
    /// stops, so parity holds without remembering anything.
    #[test]
    fn toggle_presses_during_processing_record_and_stop() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        drive_into_processing(&mut state, now);

        assert!(matches!(
            state.on_input(toggle_input(true), now + ms(200)),
            Some(Effect::Start { .. })
        ));
        assert!(matches!(
            state.on_input(toggle_input(true), now + ms(300)),
            Some(Effect::Stop { .. })
        ));
        assert_eq!(state.in_flight.len(), 2);
        assert_eq!(state.stage, Stage::Processing);
    }

    /// The queue holds one sentence behind the one in progress. A press
    /// beyond it is refused (notice, no microphone) in every mode; once the
    /// oldest finishes, a press records again.
    #[test]
    fn press_beyond_the_queue_is_refused_until_one_finishes() {
        for mode in [
            ShortcutActivation::PushToTalk,
            ShortcutActivation::HoldOrToggle,
            ShortcutActivation::Toggle,
        ] {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let first = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
            let _second = ticket_of(&ptt_sentence(&mut state, now + ms(600), ms(500)));

            let effect = state.on_input(input(mode, true), now + ms(1_200));
            assert!(
                matches!(&effect, Some(Effect::RefuseBusy { binding_id }) if binding_id == BINDING),
                "{mode:?}: expected RefuseBusy, got {effect:?}"
            );
            assert_eq!(state.stage, Stage::Processing);
            assert_eq!(state.in_flight.len(), 2);

            state.on_processing_finished(first);
            assert_eq!(state.stage, Stage::Processing);
            assert!(
                matches!(
                    state.on_input(input(mode, true), now + ms(1_400)),
                    Some(Effect::Start { .. })
                ),
                "{mode:?}: one slot free again"
            );
        }
    }

    /// Escape during the queued recording ends that recording; the stage
    /// goes back to processing (not idle) until the earlier sentence's
    /// pipeline reports back.
    #[test]
    fn cancel_during_queued_recording_waits_for_earlier_sentence() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let first = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(600)),
            Some(Effect::Start { .. })
        ));

        assert_eq!(
            state.on_cancel(CancelSource::Shortcut),
            CancelScope::QueuedRecording
        );
        assert_eq!(state.stage, Stage::Processing);
        assert_eq!(state.in_flight, vec![first]);

        assert!(
            state.on_processing_finished(first),
            "discard defers cleanup until A ends"
        );
        assert_eq!(state.stage, Stage::Idle);
        assert!(!state.on_processing_finished(first), "no duplicate unload");
    }

    #[test]
    fn esc_during_queued_recording_keeps_earlier_sentence() {
        use crate::actions::{after_stop, AfterStop};
        use shengxie_core::gate::CaptureStats;
        use std::cell::Cell;

        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        let cancel_generation = Cell::new(0);
        let generation_at_stop = cancel_generation.get();

        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(600)),
            Some(Effect::Start { .. })
        ));
        assert!(state.queued_recording);
        let b_discarded = Cell::new(false);
        assert!(state.on_cancel_key(true));
        state.on_cancel(CancelSource::Shortcut).apply(
            || b_discarded.set(true),
            || cancel_generation.set(cancel_generation.get() + 1),
        );
        assert!(b_discarded.get());
        assert!(
            state.cancel_key_armed,
            "the earlier sentence is still cancellable"
        );
        assert!(!state.on_cancel_key(true), "holding Esc cannot cancel A");
        assert!(!state.on_cancel_key(false));
        assert!(state.on_input(ptt_input(false), now + ms(700)).is_none());
        assert!(state.on_grace_expired().is_none());
        assert_eq!(state.in_flight, [a], "B never gets a pipeline ticket");

        let samples = [0.5; 16];
        let stats = CaptureStats {
            capture_ms: 500,
            speech_ms: 300,
        };
        let mut inserted = Vec::new();
        let mut history = Vec::new();
        if after_stop(
            cancel_generation.get() != generation_at_stop,
            Some(&samples),
            &stats,
        ) == AfterStop::Transcribe
        {
            inserted.push(a);
            history.push(a);
        }
        state.on_processing_finished(a);
        assert_eq!(inserted, [a]);
        assert_eq!(history, [a]);
        assert_eq!(state.stage, Stage::Idle);
        assert_ne!(
            ticket_of(&ptt_sentence(&mut state, now + ms(900), ms(500))),
            a
        );
    }

    #[test]
    fn esc_while_only_processing_cancels_in_flight() {
        use crate::actions::{after_stop, AfterStop};
        use shengxie_core::gate::CaptureStats;
        use std::cell::Cell;

        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        let b = ticket_of(&ptt_sentence(&mut state, now + ms(600), ms(500)));
        let cancel_generation = Cell::new(0);
        let generations_at_stop = [(a, 0), (b, 0)];
        assert!(state.on_cancel_key(true));
        state.on_cancel(CancelSource::Shortcut).apply(
            || panic!("no recording to discard"),
            || cancel_generation.set(1),
        );
        assert_eq!(state.stage, Stage::Processing);
        assert_eq!(state.in_flight, [a, b]);
        for (ticket, generation) in generations_at_stop {
            assert_eq!(
                after_stop(
                    cancel_generation.get() != generation,
                    None,
                    &CaptureStats::default()
                ),
                AfterStop::Cancelled
            );
            state.on_processing_finished(ticket);
        }
        assert_eq!(state.stage, Stage::Idle);
    }

    #[test]
    fn a_queued_take_stays_recording_only_after_the_earlier_sentence_finishes() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(600)),
            Some(Effect::Start { .. })
        ));
        state.on_processing_finished(a);
        assert!(state.queued_recording);
        assert_eq!(
            state.on_cancel(CancelSource::Shortcut),
            CancelScope::QueuedRecording
        );
        assert_eq!(state.stage, Stage::Idle);
    }

    #[test]
    fn late_esc_while_idle_does_not_swallow_the_next_recordings_first_esc() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        assert!(state.on_cancel_key(true));
        assert_eq!(state.on_cancel(CancelSource::Shortcut), CancelScope::All);
        assert!(!state.on_cancel_key(true)); // Hold/repeat while cancelled work drains.
        state.on_processing_finished(a);
        assert!(!state.cancel_key_down);
        assert!(!state.on_cancel_key(true)); // Late edge before unregister; no release.
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(700)),
            Some(Effect::Start { .. })
        ));
        state.on_start_result(BINDING, true);
        assert!(state.on_cancel_key(true));
        assert_eq!(state.on_cancel(CancelSource::Shortcut), CancelScope::All);
    }

    #[test]
    fn windows_cancel_presses_need_no_release_message_between_dictations() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(600)),
            Some(Effect::Start { .. })
        ));
        state.on_start_result(BINDING, true);
        assert!(state.accepts_non_repeating_cancel_press());
        assert_eq!(
            state.on_cancel(CancelSource::Shortcut),
            CancelScope::QueuedRecording
        );
        assert_eq!(state.in_flight, [a]);
        state.on_processing_finished(a);
        assert_eq!(state.stage, Stage::Idle);
        assert!(!state.accepts_non_repeating_cancel_press());

        // The Windows smoke probe covers which injected edges produce a press
        // as the Windows hook is disarmed and re-armed. No release message reaches this layer.
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(700)),
            Some(Effect::Start { .. })
        ));
        state.on_start_result(BINDING, true);
        assert!(state.accepts_non_repeating_cancel_press());
        assert_eq!(state.on_cancel(CancelSource::Shortcut), CancelScope::All);
        assert_eq!(state.stage, Stage::Idle);
    }

    #[test]
    fn full_cancel_disarms_escape_while_draining_until_a_recording_starts() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let _a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        assert!(state.on_cancel_key(true));
        assert_eq!(state.on_cancel(CancelSource::Shortcut), CancelScope::All);
        assert_eq!(state.stage, Stage::Processing);
        assert!(!state.cancel_key_armed);
        assert!(!state.on_cancel_key(false));
        assert!(
            !state.on_cancel_key(true),
            "ignore even a fresh press while disarmed"
        );
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(700)),
            Some(Effect::Start { .. })
        ));
        state.on_start_result(BINDING, true);
        assert!(state.on_cancel_key(true));
        assert_eq!(
            state.on_cancel(CancelSource::Shortcut),
            CancelScope::QueuedRecording
        );
        assert!(
            !state.cancel_key_armed,
            "only the previously cancelled ticket remains"
        );
    }

    #[test]
    fn explicit_cancel_remains_global_during_a_queued_recording() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(600)),
            Some(Effect::Start { .. })
        ));
        assert!(state.queued_recording);
        assert_eq!(state.on_cancel(CancelSource::Explicit), CancelScope::All);
        assert_eq!(state.stage, Stage::Processing);
        assert_eq!(state.in_flight, [a]);
    }

    /// A queued recording whose microphone fails to open rolls back to the
    /// processing stage, not idle.
    #[test]
    fn failed_start_while_busy_rolls_back_to_processing() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let _first = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        assert!(matches!(
            state.on_input(ptt_input(true), now + ms(600)),
            Some(Effect::Start { .. })
        ));
        state.on_start_result(BINDING, false);
        assert_eq!(state.stage, Stage::Processing);
    }

    /// Another binding pressed while the queued recording runs is ignored,
    /// as it is during any recording.
    #[test]
    fn other_binding_during_queued_recording_is_ignored() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        drive_into_processing(&mut state, now);
        assert!(matches!(
            state.on_input(toggle_input(true), now + ms(200)),
            Some(Effect::Start { .. })
        ));
        assert!(state
            .on_input(toggle_input_for(OTHER_BINDING, true), now + ms(300))
            .is_none());
        assert_eq!(state.stage, Stage::Recording(BINDING.to_string()));
    }

    /// Finishes arrive by ticket; an unknown or repeated one changes nothing.
    #[test]
    fn unknown_or_repeated_finish_is_ignored() {
        let mut state = CoordinatorState::new();
        let now = Instant::now();
        let first = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
        state.on_processing_finished(first + 100);
        assert_eq!(state.stage, Stage::Processing);
        state.on_processing_finished(first);
        state.on_processing_finished(first);
        assert_eq!(state.stage, Stage::Idle);
    }

    // ---------------------------------------------------------------------
    // "Too short to type" pipeline tests (plan v4 Task 3). Synthetic audio,
    // no human voice, goes through the production capture sink and the
    // production smoothing (pre-roll, onset, hangover) around a stand-in
    // detector: frame energy instead of Silero, so the tests are
    // deterministic and need no model file. The stop route then decides;
    // only `AfterStop::Transcribe` reaches the engine, history and paste, so
    // every other route means no paste, no history entry and no error
    // notice. The coordinator half checks the state returns to idle and the
    // next sentence works.
    // ---------------------------------------------------------------------

    mod too_short {
        use super::super::*;
        use super::{ms, ptt_input, ticket_of};
        use crate::actions::{after_stop, AfterStop};
        use crate::audio_toolkit::audio::{
            AudioFrameCallback, CaptureSink, CaptureVad, LevelCallback, VadPolicy,
        };
        use crate::audio_toolkit::vad::{
            frames_for_duration_ms, SmoothedVad, VadFrame, VoiceActivityDetector,
            VAD_OFFLINE_HANGOVER_MS, VAD_ONSET_MS, VAD_PREFILL_MS, VAD_STREAMING_HANGOVER_MS,
        };
        use handy_recorder::{AudioChunk, Sink};
        use shengxie_core::gate::CaptureStats;

        /// Silero's frame: 32 ms at 16 kHz.
        const FRAME: usize = 512;
        const RATE: usize = 16_000;

        /// Voiced when a frame's RMS exceeds 0.05.
        struct EnergyVad;

        impl VoiceActivityDetector for EnergyVad {
            fn push_frame<'a>(&'a mut self, frame: &'a [f32]) -> anyhow::Result<VadFrame<'a>> {
                let energy = frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32;
                Ok(if energy.sqrt() > 0.05 {
                    VadFrame::Speech(frame)
                } else {
                    VadFrame::Noise
                })
            }

            fn frame_samples(&self) -> usize {
                FRAME
            }
        }

        /// The capture VAD `create_capture_vad` builds, around `EnergyVad`.
        fn capture_vad() -> CaptureVad {
            let smoothed = SmoothedVad::new(
                Box::new(EnergyVad),
                frames_for_duration_ms(VAD_PREFILL_MS, FRAME),
                frames_for_duration_ms(VAD_OFFLINE_HANGOVER_MS, FRAME),
                frames_for_duration_ms(VAD_ONSET_MS, FRAME),
            );
            CaptureVad::new(
                Box::new(smoothed),
                frames_for_duration_ms(VAD_OFFLINE_HANGOVER_MS, FRAME),
                frames_for_duration_ms(VAD_STREAMING_HANGOVER_MS, FRAME),
            )
        }

        struct Recorded {
            samples: Vec<f32>,
            stats: CaptureStats,
            input_silent: bool,
        }

        /// Delivers `audio` the way handy-recorder does (whole frames, the
        /// last one zero-padded) and stops.
        fn record(audio: &[f32]) -> Recorded {
            let (ready, _ready_rx) = std::sync::mpsc::channel();
            let on_levels: LevelCallback = Arc::new(|_| {});
            let on_audio: AudioFrameCallback = Arc::new(|_| {});
            let mut sink = CaptureSink::new(
                capture_vad(),
                VadPolicy::Offline,
                on_levels,
                on_audio,
                ready,
            );
            for real in audio.chunks(FRAME) {
                let mut chunk = real.to_vec();
                chunk.resize(FRAME, 0.0);
                sink.process_chunk(AudioChunk {
                    samples: &chunk,
                    sample_rate: RATE as u32,
                    channels: 1,
                    valid_frames: real.len(),
                });
            }
            let captured = sink.finish();
            Recorded {
                samples: captured.samples,
                stats: captured.stats,
                input_silent: captured.input_silent,
            }
        }

        fn samples(duration: Duration) -> usize {
            (duration.as_millis() as usize) * RATE / 1000
        }

        /// A room-quiet floor: tiny deterministic noise, not digital zeros.
        fn quiet(duration: Duration) -> Vec<f32> {
            let mut seed = 0x2545_f491_u32;
            (0..samples(duration))
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.002
                })
                .collect()
        }

        /// Loud broadband noise (a click, a cough, a bump).
        fn noise(duration: Duration) -> Vec<f32> {
            let mut seed = 0x9e37_79b9_u32;
            (0..samples(duration))
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
                })
                .collect()
        }

        /// A steady 220 Hz tone standing in for voiced speech.
        fn tone(duration: Duration) -> Vec<f32> {
            (0..samples(duration))
                .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / RATE as f32).sin())
                .collect()
        }

        fn route(recorded: &Recorded, cancelled: bool) -> AfterStop {
            after_stop(
                cancelled,
                Some(recorded.samples.as_slice()),
                &recorded.stats,
            )
        }

        /// The coordinator side of a rejected sentence: its pipeline ends
        /// without text and reports back; the state is idle again.
        fn reject_through_coordinator(state: &mut CoordinatorState, at: Instant) {
            let stop = super::ptt_sentence(state, at, ms(400));
            let ticket = ticket_of(&stop);
            assert_eq!(state.stage, Stage::Processing);
            state.on_processing_finished(ticket);
            assert_eq!(state.stage, Stage::Idle, "back to idle after a quiet end");
        }

        #[test]
        fn silence_2s_no_output() {
            let recorded = record(&quiet(ms(2_000)));
            assert!(
                !recorded.input_silent,
                "a quiet room is not a muted microphone"
            );
            assert_eq!(recorded.stats.capture_ms, 2_000);
            assert_eq!(recorded.stats.speech_ms, 0);
            assert_ne!(route(&recorded, false), AfterStop::Transcribe);

            let mut state = CoordinatorState::new();
            reject_through_coordinator(&mut state, Instant::now());
        }

        #[test]
        fn noise_burst_150ms_no_output() {
            let mut audio = quiet(ms(512));
            audio.extend(noise(ms(150)));
            audio.extend(quiet(ms(800)));
            let recorded = record(&audio);
            assert!(
                recorded.samples.len() > samples(ms(150)),
                "smoothing let the burst through with its pre-roll and hangover"
            );
            assert!(recorded.stats.capture_ms >= 300);
            assert!(
                recorded.stats.speech_ms < 200,
                "only the detector's own frames count: {:?}",
                recorded.stats
            );
            assert_eq!(route(&recorded, false), AfterStop::TooShort);

            let mut state = CoordinatorState::new();
            reject_through_coordinator(&mut state, Instant::now());
        }

        #[test]
        fn zero_samples_no_output() {
            let recorded = record(&[]);
            assert!(
                !recorded.input_silent,
                "no audio arrived: says nothing about the mic"
            );
            assert_eq!(
                (recorded.stats.capture_ms, recorded.stats.speech_ms),
                (0, 0)
            );
            assert_eq!(route(&recorded, false), AfterStop::NoAudio);
            assert_eq!(
                after_stop(false, None, &CaptureStats::default()),
                AfterStop::NoAudio
            );

            let mut state = CoordinatorState::new();
            reject_through_coordinator(&mut state, Instant::now());
        }

        #[test]
        fn esc_cancel_no_output() {
            let recorded = record(&tone(ms(1_500)));
            assert_eq!(route(&recorded, true), AfterStop::Cancelled);

            // Escape while recording: the coordinator ends the take at once.
            let mut state = CoordinatorState::new();
            let t0 = Instant::now();
            assert!(matches!(
                state.on_input(ptt_input(true), t0),
                Some(Effect::Start { .. })
            ));
            state.on_cancel(CancelSource::Shortcut);
            assert_eq!(state.stage, Stage::Idle);
        }

        #[test]
        fn short_tap_no_output() {
            // 250 ms of "speech": long enough for the VAD, too short to type.
            let recorded = record(&tone(ms(250)));
            assert!(recorded.stats.capture_ms < 300);
            assert_eq!(route(&recorded, false), AfterStop::TooShort);
        }

        #[test]
        fn idle_after_reject_next_works() {
            let mut state = CoordinatorState::new();
            let t0 = Instant::now();
            let rejected = record(&noise(ms(100)));
            assert_ne!(route(&rejected, false), AfterStop::Transcribe);
            reject_through_coordinator(&mut state, t0);

            let mut audio = quiet(ms(300));
            audio.extend(tone(ms(1_200)));
            audio.extend(quiet(ms(300)));
            let next = record(&audio);
            assert!(next.stats.speech_ms >= 1_000, "{:?}", next.stats);
            assert_eq!(route(&next, false), AfterStop::Transcribe);
            let stop = super::ptt_sentence(&mut state, t0 + ms(2_000), ms(1_800));
            assert!(matches!(stop, Some(Effect::Stop { .. })));
        }
    }

    /// RAK-16 M1 S1/S2: the overlay's "cancel this sentence" button names
    /// the sentence it shows. Only the owner of the overlay can be
    /// cancelled from it; a click that arrives after the overlay changed hands
    /// cancels nothing.
    mod overlay_cancel {
        use super::*;

        /// A stopped, then B recording behind it and owning the overlay.
        fn a_then_b_recording(state: &mut CoordinatorState, now: Instant) -> (u64, u64) {
            let a = ticket_of(&ptt_sentence(state, now, ms(500)));
            assert_eq!(
                state.ui_owner,
                Some(a),
                "A keeps the overlay after it stops"
            );
            assert!(matches!(
                state.on_input(ptt_input(true), now + ms(600)),
                Some(Effect::Start { .. })
            ));
            state.on_start_result(BINDING, true);
            assert!(state.queued_recording);
            let b = state.ui_owner.expect("B owns the overlay once it records");
            assert!(b > a);
            (a, b)
        }

        #[test]
        fn b_recording_drops_only_b_and_a_gets_the_overlay_back_and_ends_once() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let (a, b) = a_then_b_recording(&mut state, now);

            assert_eq!(state.on_cancel_sentence(b), CancelScope::QueuedRecording);
            assert_eq!(state.stage, Stage::Processing);
            assert_eq!(state.in_flight, [a]);
            assert!(state.cancel_key_armed, "A is still cancellable");
            // The executor put A's overlay and tray back.
            state.hand_back_ui(Some(a));
            assert_eq!(state.ui_owner, Some(a));

            // B's key comes up later: nothing new starts or stops.
            assert!(state.on_input(ptt_input(false), now + ms(700)).is_none());
            assert!(state.on_grace_expired().is_none());
            // A finishes normally, exactly once.
            assert!(state.on_processing_finished(a));
            assert_eq!(state.stage, Stage::Idle);
            assert_eq!(state.ui_owner, None);
            assert!(!state.on_processing_finished(a), "no second finish");
        }

        #[test]
        fn repeated_and_late_clicks_cancel_nothing() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let (a, b) = a_then_b_recording(&mut state, now);
            assert_eq!(state.on_cancel_sentence(b), CancelScope::QueuedRecording);
            state.hand_back_ui(Some(a));

            // A second click on B's overlay, and a made-up ID.
            assert_eq!(state.on_cancel_sentence(b), CancelScope::Ignored);
            assert_eq!(state.on_cancel_sentence(b + 100), CancelScope::Ignored);
            assert_eq!(state.in_flight, [a], "A untouched");
            assert_eq!(state.ui_owner, Some(a));

            // A ends; a late click on its overlay cancels nothing either,
            // not even the next sentence.
            assert!(state.on_processing_finished(a));
            assert_eq!(state.on_cancel_sentence(a), CancelScope::Ignored);
            let c = ticket_of(&ptt_sentence(&mut state, now + ms(2_000), ms(500)));
            assert_eq!(state.ui_owner, Some(c));
            assert_eq!(state.on_cancel_sentence(a), CancelScope::Ignored);
            assert_eq!(state.on_cancel_sentence(b), CancelScope::Ignored);
            assert_eq!(state.in_flight, [c], "C untouched");
        }

        /// A click on A's overlay that arrives after B started (the overlay
        /// already moved to B) cancels neither A nor B.
        #[test]
        fn click_for_a_after_b_took_the_overlay_cancels_nothing() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let (a, b) = a_then_b_recording(&mut state, now);
            assert_eq!(state.on_cancel_sentence(a), CancelScope::Ignored);
            assert!(matches!(state.stage, Stage::Recording(_)));
            assert_eq!(state.in_flight, [a]);
            assert_eq!(state.ui_owner, Some(b));
        }

        #[test]
        fn after_dropping_b_a_can_be_cancelled_from_its_overlay() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let (a, b) = a_then_b_recording(&mut state, now);
            assert_eq!(state.on_cancel_sentence(b), CancelScope::QueuedRecording);
            state.hand_back_ui(Some(a));
            assert_eq!(state.on_cancel_sentence(a), CancelScope::All);
            assert!(!state.cancel_key_armed);
            assert_eq!(state.ui_owner, None);
            // A's pipeline drains as cancelled.
            assert!(!state.on_processing_finished(a));
            assert_eq!(state.stage, Stage::Idle);
        }

        /// A ended before its overlay could be handed back: it is not shown
        /// again, and no click can reach it.
        #[test]
        fn a_already_ended_is_not_revived() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let (a, b) = a_then_b_recording(&mut state, now);
            assert_eq!(state.on_cancel_sentence(b), CancelScope::QueuedRecording);
            state.hand_back_ui(None);
            assert_eq!(state.ui_owner, None);
            assert_eq!(state.on_cancel_sentence(a), CancelScope::Ignored);
            // A's finish was already queued; a stale hand-back for a finished
            // sentence is refused too.
            assert!(state.on_processing_finished(a));
            state.hand_back_ui(Some(a));
            assert_eq!(state.ui_owner, None);
        }

        /// B stopped and waiting its turn behind A: only B is withdrawn.
        #[test]
        fn b_waiting_behind_a_is_withdrawn_alone() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
            let b = ticket_of(&ptt_sentence(&mut state, now + ms(600), ms(500)));
            assert_eq!(state.ui_owner, Some(b));
            assert_eq!(state.on_cancel_sentence(b), CancelScope::QueuedSentence(b));
            // B was still waiting, so the executor took it out of line.
            state.on_withdrawn(b);
            assert_eq!(
                state.in_flight,
                [a, b],
                "B reports back when its pipeline ends"
            );
            assert!(state.cancel_key_armed, "A is still cancellable");
            state.hand_back_ui(Some(a));
            assert_eq!(state.ui_owner, Some(a));
            assert_eq!(state.on_cancel_sentence(b), CancelScope::Ignored, "repeat");

            // B's pipeline ends (its wait for the turn returns false).
            assert!(!state.on_processing_finished(b));
            assert_eq!(state.in_flight, [a]);
            assert_eq!(state.ui_owner, Some(a));
            // A ends normally, once.
            state.on_processing_finished(a);
            assert_eq!(state.stage, Stage::Idle);
            assert!(!state.cancel_key_armed);
        }

        /// The withdrawn B no longer keeps the cancel key armed once A ends,
        /// and the survivor for the hand-back is never the withdrawn one.
        #[test]
        fn withdrawn_sentence_is_not_a_survivor() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
            let b = ticket_of(&ptt_sentence(&mut state, now + ms(600), ms(500)));
            assert_eq!(state.on_cancel_sentence(b), CancelScope::QueuedSentence(b));
            state.on_withdrawn(b);
            assert_eq!(state.survivor(), Some(a));
            state.on_processing_finished(a);
            assert_eq!(state.survivor(), None);
            assert!(
                !state.cancel_key_armed,
                "only the withdrawn B is left: nothing to cancel"
            );
            state.on_processing_finished(b);
            assert_eq!(state.stage, Stage::Idle);
        }

        /// B's turn already came (A gave it up; A's report is still on the
        /// way): B is not withdrawn mid-run, the executor cancels what is left
        /// instead, and nothing earlier is live any more.
        #[test]
        fn b_whose_turn_came_is_cancelled_in_full_not_withdrawn() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
            let b = ticket_of(&ptt_sentence(&mut state, now + ms(600), ms(500)));
            assert_eq!(state.on_cancel_sentence(b), CancelScope::QueuedSentence(b));
            // Executor: Withdrawal::HasTurn.
            assert_eq!(state.on_cancel(CancelSource::Explicit), CancelScope::All);
            assert!(state.withdrawn.is_empty());
            assert!(!state.is_live(b));
            assert!(!state.cancel_key_armed);
            assert!(!state.on_processing_finished(a));
            assert!(!state.on_processing_finished(b));
            assert_eq!(state.stage, Stage::Idle);
        }

        /// Alone, the overlay's button cancels the whole dictation as before,
        /// whether recording or processing; tray and CLI stay "cancel all".
        #[test]
        fn single_sentence_and_cancel_all() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            assert!(matches!(
                state.on_input(ptt_input(true), now),
                Some(Effect::Start { .. })
            ));
            state.on_start_result(BINDING, true);
            let a = state.ui_owner.unwrap();
            assert_eq!(state.on_cancel_sentence(a), CancelScope::All);
            assert_eq!(state.stage, Stage::Idle);

            let a = ticket_of(&ptt_sentence(&mut state, now + ms(1_000), ms(500)));
            assert_eq!(state.on_cancel_sentence(a), CancelScope::All);
            state.on_processing_finished(a);

            // Tray/CLI: everything, also with a queued take.
            let (a, _b) = a_then_b_recording(&mut state, now + ms(3_000));
            assert_eq!(state.on_cancel(CancelSource::Explicit), CancelScope::All);
            assert_eq!(state.ui_owner, None);
            assert_eq!(state.in_flight, [a]);
        }

        /// The cancel shortcut's discard also hands the overlay back.
        #[test]
        fn shortcut_discard_clears_b_as_owner() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let (a, b) = a_then_b_recording(&mut state, now);
            assert_eq!(
                state.on_cancel(CancelSource::Shortcut),
                CancelScope::QueuedRecording
            );
            assert_eq!(state.ui_owner, None);
            state.hand_back_ui(state.survivor());
            assert_eq!(state.ui_owner, Some(a));
            assert_eq!(state.on_cancel_sentence(b), CancelScope::Ignored);
        }

        /// RAK-16 M1 QA (aae908b): an overlay state carries the owner its
        /// producer fixed (session and ticket) and is applied only while
        /// that session still owns the overlay. The screen below applies
        /// states in main-thread order the way `overlay.rs` does; the click
        /// sends whatever ticket the shown state came with.
        mod producer_owned_states {
            use super::*;
            use crate::overlay::{OverlayOwner, OverlayShow};

            #[derive(Default)]
            struct Screen {
                /// `actions::UI_SESSION`: the session owning the overlay.
                ui_session: u64,
                shown: Option<OverlayShow>,
                text: (String, String),
                live_phase: Option<(&'static str, &'static str)>,
                ready: bool,
            }

            impl Screen {
                /// A show as applied on the main thread.
                fn apply(&mut self, owner: OverlayOwner, state: &str) {
                    if owner.is_current(self.ui_session) {
                        self.shown = Some(owner.show(state));
                        if state == "recording" || state == "streaming" {
                            self.text = (String::new(), String::new());
                            self.ready = false;
                            if state == "streaming" {
                                self.live_phase = Some(("listening", "transcribing"));
                            }
                        }
                    }
                }

                fn apply_stream_text(
                    &mut self,
                    owner: OverlayOwner,
                    committed: &str,
                    tentative: &str,
                ) {
                    if self.shown.as_ref().and_then(|s| s.owner) == Some(owner) {
                        self.text = (committed.to_string(), tentative.to_string());
                    }
                }

                fn apply_stream_phase(
                    &mut self,
                    owner: OverlayOwner,
                    phase: &'static str,
                    kind: &'static str,
                ) {
                    if self.shown.as_ref().and_then(|s| s.owner) == Some(owner) {
                        self.live_phase = Some((phase, kind));
                    }
                }

                fn apply_ready(&mut self, owner: OverlayOwner) {
                    if self.shown.as_ref().and_then(|s| s.owner) == Some(owner) {
                        self.ready = true;
                    }
                }

                fn phase(&self) -> &str {
                    self.shown.as_ref().map_or("hidden", |s| s.state.as_str())
                }

                /// The ticket the × sends (none: it does nothing).
                fn click(&self) -> Option<u64> {
                    self.shown
                        .as_ref()
                        .and_then(|s| s.owner)
                        .and_then(|o| o.sentence)
                }
            }

            fn owner(session: u64, ticket: u64) -> OverlayOwner {
                OverlayOwner {
                    session,
                    sentence: Some(ticket),
                }
            }

            /// QA's A→B order: A passed `owns_ui(A)` and produced its
            /// processing state; B's start took the overlay before that state
            /// was applied. Either main-thread order of A's and B's shows.
            #[test]
            fn stale_a_phase_never_reaches_b_overlay_or_its_ticket() {
                for b_show_first in [false, true] {
                    let mut state = CoordinatorState::new();
                    let now = Instant::now();
                    let mut screen = Screen::default();
                    let (session_a, session_b) = (1, 2);

                    let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
                    screen.ui_session = session_a;
                    screen.apply(owner(session_a, a), "recording");
                    screen.apply(owner(session_a, a), "transcribing");
                    // A's worker decides to show processing (fixed owner A).
                    let a_processing = owner(session_a, a);

                    // B starts: the overlay is B's from here.
                    assert!(matches!(
                        state.on_input(ptt_input(true), now + ms(600)),
                        Some(Effect::Start { .. })
                    ));
                    state.on_start_result(BINDING, true);
                    let b = state.ui_owner.expect("B owns the overlay");
                    screen.ui_session = session_b;

                    if b_show_first {
                        screen.apply(owner(session_b, b), "recording");
                        screen.apply(a_processing, "processing");
                        assert_eq!((screen.phase(), screen.click()), ("recording", Some(b)));
                    } else {
                        screen.apply(a_processing, "processing");
                        // A's last admitted state is still up, with A's own
                        // ticket: a click there is stale and cancels nothing.
                        assert_eq!((screen.phase(), screen.click()), ("transcribing", Some(a)));
                        assert_eq!(
                            state.on_cancel_sentence(screen.click().unwrap()),
                            CancelScope::Ignored
                        );
                        assert_eq!(state.in_flight, [a]);
                        assert!(matches!(state.stage, Stage::Recording(_)));
                        screen.apply(owner(session_b, b), "recording");
                        assert_eq!((screen.phase(), screen.click()), ("recording", Some(b)));
                    }
                    assert_ne!(screen.phase(), "processing", "A's stale phase never shows");

                    // The × on what is shown (B recording) drops only B.
                    assert_eq!(
                        state.on_cancel_sentence(screen.click().unwrap()),
                        CancelScope::QueuedRecording
                    );
                    assert_eq!(state.in_flight, [a], "A survives");
                    assert_eq!(state.stage, Stage::Processing);
                    state.hand_back_ui(Some(a));
                    assert!(state.on_processing_finished(a), "A ends once");
                    assert_eq!(state.stage, Stage::Idle);
                }
            }

            /// QA's B→C order: A is done, B processes with its turn and C
            /// records. B's processing state produced before C started is
            /// applied after: it never takes C's ticket, so no click on what
            /// is shown can drop C by mistake.
            #[test]
            fn stale_b_phase_never_carries_c_ticket() {
                for c_show_first in [false, true] {
                    let mut state = CoordinatorState::new();
                    let now = Instant::now();
                    let mut screen = Screen::default();
                    let (session_a, session_b, session_c) = (1, 2, 3);

                    let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
                    screen.ui_session = session_a;
                    screen.apply(owner(session_a, a), "transcribing");
                    let b = ticket_of(&ptt_sentence(&mut state, now + ms(600), ms(500)));
                    screen.ui_session = session_b;
                    screen.apply(owner(session_b, b), "recording");
                    screen.apply(owner(session_b, b), "transcribing");
                    state.on_processing_finished(a);
                    assert_eq!(state.in_flight, [b], "B is current");
                    let b_processing = owner(session_b, b);

                    // C starts recording behind B.
                    assert!(matches!(
                        state.on_input(ptt_input(true), now + ms(2_000)),
                        Some(Effect::Start { .. })
                    ));
                    state.on_start_result(BINDING, true);
                    let c = state.ui_owner.expect("C owns the overlay");
                    assert_ne!(c, b);
                    screen.ui_session = session_c;

                    if c_show_first {
                        screen.apply(owner(session_c, c), "recording");
                        screen.apply(b_processing, "processing");
                    } else {
                        screen.apply(b_processing, "processing");
                        assert_eq!((screen.phase(), screen.click()), ("transcribing", Some(b)));
                        // Two late clicks on B's overlay, with B's own ticket.
                        for _ in 0..2 {
                            assert_eq!(
                                state.on_cancel_sentence(screen.click().unwrap()),
                                CancelScope::Ignored
                            );
                        }
                        assert_eq!(state.in_flight, [b]);
                        screen.apply(owner(session_c, c), "recording");
                    }
                    assert_eq!((screen.phase(), screen.click()), ("recording", Some(c)));
                    // B is still live and current; nothing has dropped C.
                    assert!(state.is_live(b));
                    assert!(matches!(state.stage, Stage::Recording(_)));
                    assert_eq!(state.recording_ticket, Some(c));
                    // Only a click on C's own overlay drops C, and only C.
                    assert_eq!(
                        state.on_cancel_sentence(screen.click().unwrap()),
                        CancelScope::QueuedRecording
                    );
                    assert!(state.is_live(b), "B survives");
                }
            }

            /// After a full cancel, or a discarded take with nobody to hand
            /// the overlay back to, no sentence owns it (`release_ui_owner`):
            /// a state any of them still had queued is dropped.
            #[test]
            fn states_queued_before_the_overlay_was_released_stay_dropped() {
                let mut state = CoordinatorState::new();
                let now = Instant::now();
                let mut screen = Screen::default();
                let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
                screen.ui_session = 1;
                screen.apply(owner(1, a), "transcribing");
                let a_processing = owner(1, a);
                assert_eq!(state.on_cancel(CancelSource::Explicit), CancelScope::All);
                // cancel_all_dictation_work: release, then hide.
                screen.ui_session = 0;
                screen.shown = None;
                screen.apply(a_processing, "processing");
                assert_eq!((screen.phase(), screen.click()), ("hidden", None));
                // The next recording owns it as usual.
                screen.ui_session = 2;
                screen.apply(owner(2, a + 1), "recording");
                assert_eq!(screen.phase(), "recording");
                // A notice names no sentence: its × does nothing.
                screen.shown = Some(OverlayShow {
                    state: "notice".into(),
                    owner: None,
                });
                assert_eq!(screen.click(), None);
            }

            /// Live A is cancelled and independent Live B starts streaming:
            /// late text, phase, and recording-ready from A are dropped by
            /// owner check, so B's panel stays clean and × cancels only B.
            #[test]
            fn stale_live_a_text_phase_and_ready_never_reach_live_b_or_its_cancel() {
                let mut state = CoordinatorState::new();
                let now = Instant::now();
                let mut screen = Screen::default();
                let (session_a, session_b) = (1, 2);

                assert!(matches!(
                    state.on_input(ptt_input(true), now),
                    Some(Effect::Start { .. })
                ));
                state.on_start_result(BINDING, true);
                let a = state.ui_owner.expect("A owns the overlay");
                let owner_a = owner(session_a, a);
                screen.ui_session = session_a;
                screen.apply(owner_a, "streaming");

                // Cancel Live A via ×.
                assert_eq!(state.on_cancel_sentence(a), CancelScope::All);
                screen.ui_session = 0;
                screen.shown = None;

                // Start independent Live B.
                assert!(matches!(
                    state.on_input(ptt_input(true), now + ms(100)),
                    Some(Effect::Start { .. })
                ));
                state.on_start_result(BINDING, true);
                let b = state.ui_owner.expect("B owns the overlay");
                assert_ne!(a, b);
                let owner_b = owner(session_b, b);
                screen.ui_session = session_b;
                screen.apply(owner_b, "streaming");

                // Deliver late A text, phase, and ready after B is shown.
                screen.apply_stream_text(owner_a, "OLD A:", "alpha");
                screen.apply_stream_phase(owner_a, "working", "polishing");
                screen.apply_ready(owner_a);

                assert_eq!(screen.text, (String::new(), String::new()));
                assert_eq!(screen.live_phase, Some(("listening", "transcribing")));
                assert!(!screen.ready);
                assert_eq!(screen.click(), Some(b));

                // Clicking × cancels B (not A, and nothing else).
                assert_eq!(
                    state.on_cancel_sentence(screen.click().unwrap()),
                    CancelScope::All
                );
            }

            /// A handed back after B is dropped: its own record names it, so
            /// its overlay follows its later phases and ends; a stale state of
            /// the dropped B can't come back, and a click cancels A alone.
            #[test]
            fn handed_back_a_follows_its_phases_and_b_stays_gone() {
                let mut state = CoordinatorState::new();
                let now = Instant::now();
                let mut screen = Screen::default();
                let (session_a, session_b) = (1, 2);
                let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
                screen.ui_session = session_a;
                screen.apply(owner(session_a, a), "transcribing");
                assert!(matches!(
                    state.on_input(ptt_input(true), now + ms(600)),
                    Some(Effect::Start { .. })
                ));
                state.on_start_result(BINDING, true);
                let b = state.ui_owner.unwrap();
                screen.ui_session = session_b;
                let b_recording = owner(session_b, b);
                screen.apply(b_recording, "recording");

                assert_eq!(
                    state.on_cancel_sentence(screen.click().unwrap()),
                    CancelScope::QueuedRecording
                );
                // restore_sentence_ui: A's session owns the overlay again and
                // shows A's real phase with A's own ticket.
                state.hand_back_ui(Some(a));
                screen.ui_session = session_a;
                screen.apply(owner(session_a, a), "transcribing");
                // A state B had queued arrives late: dropped.
                screen.apply(b_recording, "recording");
                assert_eq!((screen.phase(), screen.click()), ("transcribing", Some(a)));
                screen.apply(owner(session_a, a), "processing");
                assert_eq!((screen.phase(), screen.click()), ("processing", Some(a)));
                // Repeated clicks on B's old ticket cancel nothing.
                assert_eq!(state.on_cancel_sentence(b), CancelScope::Ignored);
                assert_eq!(
                    state.on_cancel_sentence(screen.click().unwrap()),
                    CancelScope::All
                );
                assert_eq!(state.on_cancel_sentence(a), CancelScope::Ignored, "repeat");
            }
        }

        /// A failed queued start keeps whichever sentence still owns the UI.
        #[test]
        fn failed_queued_start_leaves_ownership_to_the_executor() {
            let mut state = CoordinatorState::new();
            let now = Instant::now();
            let a = ticket_of(&ptt_sentence(&mut state, now, ms(500)));
            assert!(matches!(
                state.on_input(ptt_input(true), now + ms(600)),
                Some(Effect::Start { .. })
            ));
            state.on_start_result(BINDING, false);
            assert_eq!(state.ui_owner, Some(a), "unchanged until the executor says");
            state.hand_back_ui(None);
            assert_eq!(state.ui_owner, None);
        }
    }
}
