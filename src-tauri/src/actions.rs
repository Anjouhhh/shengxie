#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::apple_intelligence;
use crate::audio_feedback::{play_feedback_sound, play_feedback_sound_blocking, SoundType};
use crate::audio_toolkit::VadPolicy;
use crate::dictation_turns;
use crate::managers::audio::{recording_notice_code, AudioRecordingManager};
use crate::managers::history::HistoryManager;
use crate::managers::model::ModelManager;
use crate::managers::transcription::policy::{live_decode, LiveDecode, ModelTraits};
use crate::managers::transcription::StreamWorkKind;
use crate::managers::transcription::{Transcription, TranscriptionManager};
use crate::notices::{self, Notice, NoticeCode, NoticeSource};
use crate::settings::{get_settings, AppSettings, OverlayStyle, APPLE_INTELLIGENCE_PROVIDER_ID};
use crate::shortcut;
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils::{
    self, show_processing_overlay, show_recording_overlay, show_transcribing_overlay, OverlayOwner,
};
use log::{debug, error, warn};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use shengxie_core::gate::CaptureStats;
use specta::Type;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tauri_specta::Event;

/// How a dictation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptionOutcome {
    /// The text was typed.
    Typed,
    /// Nothing was heard, so nothing was typed.
    Empty,
    /// The microphone sent only digital silence (e.g. muted).
    Silent,
    /// Transcribing or pasting failed.
    Failed,
}

/// Emitted when a dictation finishes (not on cancel); onboarding uses it to measure speed.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct TranscriptionCompleteEvent {
    pub outcome: TranscriptionOutcome,
    pub audio_seconds: f64,
    pub wait_seconds: f64,
}

fn emit_transcription_complete(
    app: &AppHandle,
    outcome: TranscriptionOutcome,
    sample_count: usize,
    stop_time: Instant,
) {
    let event = TranscriptionCompleteEvent {
        outcome,
        audio_seconds: sample_count as f64
            / crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE as f64,
        wait_seconds: stop_time.elapsed().as_secs_f64(),
    };
    if let Err(e) = event.emit(app) {
        warn!("Failed to emit transcription complete: {e}");
    }
}

/// Nothing to type: `Silent` if the microphone sent only zeros, else `Empty`.
fn empty_outcome(input_silent: bool) -> TranscriptionOutcome {
    if input_silent {
        TranscriptionOutcome::Silent
    } else {
        TranscriptionOutcome::Empty
    }
}

/// Ends a dictation that has nothing to type. A microphone that sent only
/// digital silence (muted, or the wrong default device) gets a notice, so it
/// doesn't look like the model missed the speech (#1899).
fn finish_without_text(
    app: &AppHandle,
    owner: OverlayOwner,
    input_silent: bool,
    sample_count: usize,
    stop_time: Instant,
) {
    let session = owner.session;
    end_ui(session);
    if input_silent {
        warn!("The microphone sent only digital silence; nothing was transcribed");
        raise_for_session(
            app,
            owner,
            Notice::new(NoticeCode::MicrophoneSilent, NoticeSource::Dictation),
        );
        if owns_ui(session) {
            set_tray_state(app, TrayIconState::Idle, Some(owner));
        }
    } else {
        release_ui(app, owner);
    }
    emit_transcription_complete(app, empty_outcome(input_silent), sample_count, stop_time);
}

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Deadline for the whole post-processing step, retries included. The HTTP
/// client only bounds connecting, so an endpoint that accepts the request and
/// never answers would otherwise hold the dictation until a proxy gives up.
const POST_PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Bumped per recording session, so a late paste from an earlier session
/// doesn't reset the tray or hide the overlay of a newer one.
static RECORDING_SESSION: AtomicU64 = AtomicU64::new(0);

/// The recording session that started the live decode, if any. Only that
/// sentence may tear it down: a sentence recorded while an earlier one is
/// still processing never starts one (RAK-16), and must not cancel the
/// earlier sentence's.
static LIVE_DECODE_SESSION: AtomicU64 = AtomicU64::new(0);

/// The recording session whose sentence the overlay and tray show. A new
/// recording takes them over; when that later sentence is discarded or
/// withdrawn while this one still runs, they are handed back
/// ([`restore_sentence_ui`]).
static UI_SESSION: AtomicU64 = AtomicU64::new(0);

/// Whether the overlay and tray still belong to the sentence that was
/// recorded as `session`. A sentence recorded while this one was processing
/// (RAK-16) takes them over, and this one must then leave them alone.
fn owns_ui(session: u64) -> bool {
    UI_SESSION.load(Ordering::SeqCst) == session
}

/// The recording session that owns the overlay and tray now. The overlay
/// compares it with the owner each state carries, where the state is applied,
/// and drops states from any other session. It is never used to name the
/// sentence a state shows: that comes with the state.
pub fn ui_session() -> u64 {
    UI_SESSION.load(Ordering::SeqCst)
}

/// The overlay and tray belong to no sentence (a discarded take that had
/// nobody to hand them back to). Sessions start at 1.
pub fn release_ui_owner() {
    UI_SESSION.store(0, Ordering::SeqCst);
}

/// What a stopped sentence would show if it owned the overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiPhase {
    Transcribing,
    Processing,
}

/// A stopped sentence whose overlay and tray could still be handed back.
struct UiSentence {
    session: u64,
    ticket: u64,
    phase: UiPhase,
    /// Its UI was handed back after a later sentence was dropped.
    restored: bool,
}

/// Stopped sentences that have not reached their final UI step yet. Handing
/// the UI back and a sentence's final step take this lock, so a sentence that
/// has ended is never shown again.
static UI_SENTENCES: std::sync::Mutex<Vec<UiSentence>> = std::sync::Mutex::new(Vec::new());

fn ui_sentences() -> std::sync::MutexGuard<'static, Vec<UiSentence>> {
    UI_SENTENCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The sentence reached its final UI step: it can no longer be handed the UI
/// back. Call before deciding, from [`owns_ui`], whether to clear the UI.
fn end_ui(session: u64) {
    ui_sentences().retain(|sentence| sentence.session != session);
}

/// Hands the overlay and tray back to the stopped sentence `ticket` after a
/// later sentence was discarded or withdrawn. Shows its real phase (no
/// overlay with the overlay style off), with its cancel button. Returns false,
/// changing nothing, if that sentence has already reached its final UI step.
/// Runs on the coordinator thread, like every recording start.
pub fn restore_sentence_ui(app: &AppHandle, ticket: u64) -> bool {
    let mut sentences = ui_sentences();
    let Some(sentence) = sentences.iter_mut().find(|s| s.ticket == ticket) else {
        return false;
    };
    sentence.restored = true;
    UI_SESSION.store(sentence.session, Ordering::SeqCst);
    // Its own ticket, from its own record. A sentence that had the Live panel
    // gets the compact form back (its live text went with the panel), and its
    // later phases follow in that form (see `show_processing_phase`).
    let owner = OverlayOwner {
        session: sentence.session,
        sentence: Some(ticket),
    };
    set_tray_state(app, TrayIconState::Transcribing, Some(owner));
    match sentence.phase {
        UiPhase::Transcribing => show_transcribing_overlay(app, owner),
        UiPhase::Processing => show_processing_overlay(app, owner),
    }
    true
}

/// Moves the sentence to post-processing and, if it still owns the overlay,
/// shows that: on the Live panel it was recorded with, or in the compact form
/// once its UI was handed back. Under the same lock as [`restore_sentence_ui`],
/// so a hand-back and this step never miss each other.
fn show_processing_phase(
    app: &AppHandle,
    tm: &TranscriptionManager,
    owner: OverlayOwner,
    use_streaming_overlay: bool,
) {
    let mut sentences = ui_sentences();
    // A sentence without a turn has no record (it can't be handed back) but
    // still shows its phase while it owns the overlay.
    let restored = match sentences.iter_mut().find(|s| s.session == owner.session) {
        Some(sentence) => {
            sentence.phase = UiPhase::Processing;
            sentence.restored
        }
        None => false,
    };
    if !owns_ui(owner.session) {
        return;
    }
    match processing_display(use_streaming_overlay, restored) {
        ProcessingDisplay::LivePanel => tm.emit_stream_working(owner, StreamWorkKind::Polishing),
        ProcessingDisplay::Compact => show_processing_overlay(app, owner),
    }
}

/// Where a sentence's post-processing phase is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessingDisplay {
    /// On the Live panel it was recorded with.
    LivePanel,
    /// In the compact overlay.
    Compact,
}

/// A sentence whose UI was handed back shows the compact overlay from then on,
/// even if it was recorded with the Live panel: that panel left with the later
/// sentence, so a Live-only phase change would not be seen.
fn processing_display(use_streaming_overlay: bool, restored: bool) -> ProcessingDisplay {
    if use_streaming_overlay && !restored {
        ProcessingDisplay::LivePanel
    } else {
        ProcessingDisplay::Compact
    }
}

/// The coordinator's ticket for the take it is about to start (0: none);
/// taken by that start. Both run on the coordinator thread.
static NEXT_TAKE: AtomicU64 = AtomicU64::new(0);

/// Names the take the next start records, for its overlay.
pub fn announce_take(ticket: Option<u64>) {
    NEXT_TAKE.store(ticket.unwrap_or(0), Ordering::SeqCst);
}

/// The stopped sentence that owns the overlay and tray, if any.
pub fn sentence_owning_ui() -> Option<u64> {
    let session = UI_SESSION.load(Ordering::SeqCst);
    ui_sentences()
        .iter()
        .find(|sentence| sentence.session == session)
        .map(|sentence| sentence.ticket)
}

/// The sentence `ticket` gave up its turn (its pipeline is over). A sentence
/// that was handed the UI back and ended without its final UI step (a panic)
/// clears what it still shows.
pub fn sentence_ended(app: &AppHandle, ticket: u64) {
    let mut sentences = ui_sentences();
    let Some(index) = sentences.iter().position(|s| s.ticket == ticket) else {
        return;
    };
    let sentence = sentences.remove(index);
    drop(sentences);
    if sentence.restored && owns_ui(sentence.session) {
        let owner = OverlayOwner {
            session: sentence.session,
            sentence: Some(ticket),
        };
        utils::hide_overlay_for(app, owner);
        set_tray_state(app, TrayIconState::Idle, Some(owner));
    }
}

/// Back to idle on screen, unless a newer recording owns the overlay and tray.
fn release_ui(app: &AppHandle, owner: OverlayOwner) {
    end_ui(owner.session);
    if owns_ui(owner.session) {
        utils::hide_overlay_for(app, owner);
        set_tray_state(app, TrayIconState::Idle, Some(owner));
    }
}

/// Raises a dictation notice on the overlay if this sentence still owns it.
fn raise_for_session(app: &AppHandle, owner: OverlayOwner, notice: Notice) {
    if owns_ui(owner.session) {
        notices::raise_for(app, notice, owner);
    } else {
        notices::raise_without_overlay(app, notice);
    }
}

/// What becomes of a stopped recording, decided before anything is
/// transcribed. Only `Transcribe` reaches the engine, history and paste.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AfterStop {
    /// Cancelled (Escape, lock screen): end without text, quietly.
    Cancelled,
    /// Nothing was recorded, or not recording; a muted microphone still
    /// gets its notice (#1899).
    NoAudio,
    /// The "too short" gate (plan v4 Task 3): under 300 ms, or under 200 ms
    /// of speech. Ends quietly — no text, no history, no error.
    TooShort,
    /// Wait for the turn, then transcribe and insert.
    Transcribe,
}

pub(crate) fn after_stop(
    cancelled: bool,
    samples: Option<&[f32]>,
    stats: &CaptureStats,
) -> AfterStop {
    if cancelled {
        AfterStop::Cancelled
    } else if samples.is_none_or(<[f32]>::is_empty) {
        AfterStop::NoAudio
    } else if !shengxie_core::gate::should_emit(stats) {
        AfterStop::TooShort
    } else {
        AfterStop::Transcribe
    }
}

/// Waits until every sentence stopped before this one has finished. False
/// when this sentence's turn can no longer come (treated as cancelled).
async fn wait_for_turn(guard: &FinishGuard) -> bool {
    match &guard.turn {
        Some(turn) => turn.wait().await,
        None => true,
    }
}

/// Drop guard that finishes the transcription pipeline, including immediate
/// model unloading on early exits. It carries the sentence's turn
/// (`dictation_turns`): the paste thread takes the guard along, so the next
/// sentence goes only once this one's text is inserted.
struct FinishGuard {
    app: AppHandle,
    tm: Arc<TranscriptionManager>,
    turn: Option<dictation_turns::TurnGuard>,
}
impl Drop for FinishGuard {
    fn drop(&mut self) {
        // Let the next sentence go first; it tells the coordinator too.
        drop(self.turn.take());
        // A sentence still waiting, or one being recorded, needs the model.
        let recording = self
            .app
            .try_state::<Arc<AudioRecordingManager>>()
            .is_some_and(|rm| rm.is_recording());
        if !dictation_turns::is_busy() && !recording {
            self.tm.maybe_unload_immediately("transcription session");
        }
        // The pipeline just freed its large transient buffers (captured PCM,
        // WAV copy, engine scratch); hand the cached pages back to the OS so
        // they don't sit in malloc arenas until they get swapped out (#1792).
        crate::memory::trim_freed_memory();
    }
}

// Shortcut Action Trait
pub trait ShortcutAction: Send + Sync {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
    fn start_with_queue(
        &self,
        app: &AppHandle,
        binding_id: &str,
        shortcut_str: &str,
        _queued: bool,
    ) {
        self.start(app, binding_id, shortcut_str);
    }
}

// Transcribe Action
struct TranscribeAction {
    post_process: bool,
}

/// Field name for structured output JSON schema
const TRANSCRIPTION_FIELD: &str = "transcription";

/// Strip invisible Unicode characters that some LLMs may insert
fn strip_invisible_chars(s: &str) -> String {
    s.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}

/// Strip a leading `<think>...</think>` block. Some endpoints can't disable
/// reasoning, and some local servers put the reasoning text into `content`
/// instead of a separate field — without this the user would get the model's
/// chain of thought pasted along with the cleaned transcription.
fn strip_think_block(s: &str) -> &str {
    if let Some(rest) = s.trim_start().strip_prefix("<think>") {
        if let Some(end) = rest.find("</think>") {
            return rest[end + "</think>".len()..].trim_start();
        }
    }
    s
}

/// Build a system prompt from the user's prompt template.
/// Removes `${output}` placeholder since the transcription is sent as the user message.
fn build_system_prompt(prompt_template: &str) -> String {
    prompt_template.replace("${output}", "").trim().to_string()
}

/// Returns `true` when a transcription has no meaningful content to
/// post-process (empty or whitespace-only). Used to skip the post-processing
/// LLM call when nothing was actually transcribed, which would otherwise make
/// the model reply with an error message such as "you need to provide the
/// transcription".
fn is_blank_transcription(transcription: &str) -> bool {
    transcription.trim().is_empty()
}

fn non_blank_post_processed_text(text: String) -> Option<String> {
    if is_blank_transcription(&text) {
        warn!(
            "Post-processing returned an empty response. Falling back to original transcription."
        );
        None
    } else {
        Some(text)
    }
}

async fn complete_unless_cancelled<F, C>(operation: F, is_cancelled: C) -> Option<F::Output>
where
    F: Future,
    C: Fn() -> bool,
{
    tokio::pin!(operation);

    loop {
        if is_cancelled() {
            return None;
        }

        if let Ok(result) =
            tokio::time::timeout(CANCELLATION_POLL_INTERVAL, operation.as_mut()).await
        {
            return Some(result);
        }
    }
}

fn should_use_streaming_overlay(style: OverlayStyle, is_streaming: bool) -> bool {
    style == OverlayStyle::Live && is_streaming
}

/// What became of a transcription's post-processing.
#[derive(Debug, PartialEq, Eq)]
enum PostProcessOutcome {
    /// There was no speech to process.
    Skipped,
    Done(String),
    /// The user asked for it, but it couldn't run or produced nothing, so the
    /// transcript goes out as it is.
    Failed,
}

async fn post_process_transcription(
    settings: &AppSettings,
    transcription: &str,
) -> PostProcessOutcome {
    if is_blank_transcription(transcription) {
        debug!("Post-processing skipped because the transcription is empty");
        return PostProcessOutcome::Skipped;
    }

    let provider = match settings.active_post_process_provider().cloned() {
        Some(provider) => provider,
        None => {
            debug!("Post-processing enabled but no provider is selected");
            return PostProcessOutcome::Failed;
        }
    };

    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    if model.trim().is_empty() {
        debug!(
            "Post-processing skipped because provider '{}' has no model configured",
            provider.id
        );
        return PostProcessOutcome::Failed;
    }

    let selected_prompt_id = match &settings.post_process_selected_prompt_id {
        Some(id) => id.clone(),
        None => {
            debug!("Post-processing skipped because no prompt is selected");
            return PostProcessOutcome::Failed;
        }
    };

    let prompt = match settings
        .post_process_prompts
        .iter()
        .find(|prompt| prompt.id == selected_prompt_id)
    {
        Some(prompt) => prompt.prompt.clone(),
        None => {
            debug!(
                "Post-processing skipped because prompt '{}' was not found",
                selected_prompt_id
            );
            return PostProcessOutcome::Failed;
        }
    };

    if prompt.trim().is_empty() {
        debug!("Post-processing skipped because the selected prompt is empty");
        return PostProcessOutcome::Failed;
    }

    debug!(
        "Starting LLM post-processing with provider '{}' (model: {})",
        provider.id, model
    );

    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    // Ask these providers to skip reasoning/thinking — post-processing rarely
    // benefits from it and it adds seconds of latency. llm_client picks the
    // field the endpoint understands and retries without it if rejected.
    let disable_reasoning = matches!(provider.id.as_str(), "custom" | "openrouter");

    if provider.supports_structured_output {
        debug!("Using structured outputs for provider '{}'", provider.id);

        let system_prompt = build_system_prompt(&prompt);
        let user_content = transcription.to_string();

        // Handle Apple Intelligence separately since it uses native Swift APIs
        if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                if !apple_intelligence::check_apple_intelligence_availability() {
                    debug!(
                        "Apple Intelligence selected but not currently available on this device"
                    );
                    return PostProcessOutcome::Failed;
                }

                let token_limit = model.trim().parse::<i32>().unwrap_or(0);
                return match apple_intelligence::process_text_with_system_prompt(
                    &system_prompt,
                    &user_content,
                    token_limit,
                ) {
                    Ok(result) => {
                        if result.trim().is_empty() {
                            debug!("Apple Intelligence returned an empty response");
                            PostProcessOutcome::Failed
                        } else {
                            let result = strip_invisible_chars(&result);
                            debug!(
                                "Apple Intelligence post-processing succeeded. Output length: {} chars",
                                result.len()
                            );
                            PostProcessOutcome::Done(result)
                        }
                    }
                    Err(err) => {
                        error!("Apple Intelligence post-processing failed: {}", err);
                        PostProcessOutcome::Failed
                    }
                };
            }

            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                debug!("Apple Intelligence provider selected on unsupported platform");
                return PostProcessOutcome::Failed;
            }
        }

        // Define JSON schema for transcription output
        let json_schema = serde_json::json!({
            "type": "object",
            "properties": {
                (TRANSCRIPTION_FIELD): {
                    "type": "string",
                    "description": "The cleaned and processed transcription text"
                }
            },
            "required": [TRANSCRIPTION_FIELD],
            "additionalProperties": false
        });

        match crate::llm_client::send_chat_completion_with_schema(
            &provider,
            api_key.clone(),
            &model,
            user_content,
            Some(system_prompt),
            Some(json_schema),
            disable_reasoning,
        )
        .await
        {
            Ok(Some(content)) => {
                // Parse the JSON response to extract the transcription field
                let content = strip_think_block(&content);
                match serde_json::from_str::<serde_json::Value>(content) {
                    Ok(json) => {
                        if let Some(transcription_value) =
                            json.get(TRANSCRIPTION_FIELD).and_then(|t| t.as_str())
                        {
                            let result = strip_invisible_chars(transcription_value);
                            debug!(
                                "Structured output post-processing succeeded for provider '{}'. Output length: {} chars",
                                provider.id,
                                result.len()
                            );
                            return PostProcessOutcome::Done(result);
                        } else {
                            error!("Structured output response missing 'transcription' field");
                            return PostProcessOutcome::Done(strip_invisible_chars(content));
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to parse structured output JSON: {}. Returning raw content.",
                            e
                        );
                        return PostProcessOutcome::Done(strip_invisible_chars(content));
                    }
                }
            }
            Ok(None) => {
                error!("LLM API response has no content");
                return PostProcessOutcome::Failed;
            }
            Err(e) => {
                warn!(
                    "Structured output failed for provider '{}': {}. Falling back to legacy mode.",
                    provider.id, e
                );
                // Fall through to legacy mode below
            }
        }
    }

    // Legacy mode: Replace ${output} variable in the prompt with the actual text
    let processed_prompt = prompt.replace("${output}", transcription);
    debug!("Processed prompt length: {} chars", processed_prompt.len());

    match crate::llm_client::send_chat_completion(
        &provider,
        api_key,
        &model,
        processed_prompt,
        disable_reasoning,
    )
    .await
    {
        Ok(Some(content)) => {
            let content = strip_invisible_chars(strip_think_block(&content));
            debug!(
                "LLM post-processing succeeded for provider '{}'. Output length: {} chars",
                provider.id,
                content.len()
            );
            PostProcessOutcome::Done(content)
        }
        Ok(None) => {
            error!("LLM API response has no content");
            PostProcessOutcome::Failed
        }
        Err(e) => {
            error!(
                "LLM post-processing failed for provider '{}': {}. Falling back to original transcription.",
                provider.id,
                e
            );
            PostProcessOutcome::Failed
        }
    }
}

pub(crate) struct ProcessedTranscription {
    pub final_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    /// `final_text` is the bare transcript because post-processing failed.
    pub post_process_failed: bool,
}

pub(crate) async fn process_transcription_output(
    app: &AppHandle,
    transcription: &str,
    post_process: bool,
) -> ProcessedTranscription {
    let settings = get_settings(app);
    let mut final_text = transcription.to_string();
    let mut post_processed_text: Option<String> = None;
    let mut post_process_prompt: Option<String> = None;
    let mut post_process_failed = false;

    if post_process {
        // A reply that's blank once cleaned is no better than none.
        let outcome = match tokio::time::timeout(
            POST_PROCESS_TIMEOUT,
            post_process_transcription(&settings, &final_text),
        )
        .await
        {
            Ok(PostProcessOutcome::Done(text)) => non_blank_post_processed_text(text)
                .map_or(PostProcessOutcome::Failed, PostProcessOutcome::Done),
            Ok(outcome) => outcome,
            Err(_) => {
                warn!(
                    "Post-processing timed out after {:?}; pasting the original transcription",
                    POST_PROCESS_TIMEOUT
                );
                PostProcessOutcome::Failed
            }
        };
        match outcome {
            PostProcessOutcome::Skipped => {}
            PostProcessOutcome::Failed => post_process_failed = true,
            PostProcessOutcome::Done(processed_text) => {
                post_processed_text = Some(processed_text.clone());
                final_text = processed_text;

                if let Some(prompt_id) = &settings.post_process_selected_prompt_id {
                    if let Some(prompt) = settings
                        .post_process_prompts
                        .iter()
                        .find(|prompt| &prompt.id == prompt_id)
                    {
                        post_process_prompt = Some(prompt.prompt.clone());
                    }
                }
            }
        }
    }

    ProcessedTranscription {
        final_text,
        post_processed_text,
        post_process_prompt,
        post_process_failed,
    }
}

impl ShortcutAction for TranscribeAction {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        self.start_with_queue(app, binding_id, shortcut_str, dictation_turns::is_busy());
    }

    fn start_with_queue(
        &self,
        app: &AppHandle,
        binding_id: &str,
        _shortcut_str: &str,
        queued: bool,
    ) {
        let start_time = Instant::now();
        debug!("TranscribeAction::start called for binding: {}", binding_id);

        // Load model in the background
        let tm = app.state::<Arc<TranscriptionManager>>();
        let rm = app.state::<Arc<AudioRecordingManager>>();

        // Load ASR model and VAD model in parallel
        let kickoff_started = Instant::now();
        // An empty selection has nothing to load; the check below says so.
        let selected_model = get_settings(app).selected_model;
        let load_started = !selected_model.is_empty() && tm.initiate_model_load(true);
        let rm_clone = Arc::clone(&rm);
        std::thread::spawn(move || {
            if let Err(e) = rm_clone.preload_vad() {
                debug!("VAD pre-load failed: {}", e);
            }
        });
        let kickoff_elapsed = kickoff_started.elapsed();

        // Don't open the mic if nothing can transcribe the recording. A load
        // started above reports its own failure; one already running doesn't.
        if !tm.is_model_loaded() {
            if selected_model.is_empty() {
                warn!("Not starting recording: no model is selected");
                tm.raise_no_model_selected();
                return;
            }
            if let Err(e) = app
                .state::<Arc<ModelManager>>()
                .get_model_path(&selected_model)
            {
                warn!("Not starting recording: no model can transcribe it ({})", e);
                if !load_started {
                    tm.raise_model_load_failed(&selected_model, &e);
                }
                return;
            }
        }

        let binding_id = binding_id.to_string();
        let session = RECORDING_SESSION.fetch_add(1, Ordering::SeqCst) + 1;
        // This take's ticket, named by the coordinator for this start: every
        // overlay state of the recording carries it from here.
        let take = NEXT_TAKE.swap(0, Ordering::SeqCst);
        let owner = OverlayOwner {
            session,
            sentence: (take != 0).then_some(take),
        };
        UI_SESSION.store(session, Ordering::SeqCst);
        let tray_started = Instant::now();
        set_tray_state(app, TrayIconState::Recording, Some(owner));
        let tray_elapsed = tray_started.elapsed();

        // Get the microphone mode to determine audio feedback timing
        let plan_started = Instant::now();
        let settings = get_settings(app);
        let is_always_on = settings.always_on_microphone;

        let selected_model_info = app
            .state::<Arc<ModelManager>>()
            .get_model_info(&settings.selected_model);

        // Use the app-facing model capability as the single pre-recording source
        // for live streaming decisions. Unknown support is represented as false
        // until the model registry is updated by discovery or runtime load.
        let model_supports_streaming = selected_model_info
            .as_ref()
            .map(|m| m.supports_streaming)
            .unwrap_or(false);
        let vad_policy = if !settings.vad_enabled {
            VadPolicy::Disabled
        } else if model_supports_streaming {
            VadPolicy::Streaming
        } else {
            VadPolicy::Offline
        };
        // Before the model loads, whether it keeps its accuracy on long audio
        // is unknown, so assume not: the worker decides again with the loaded
        // model, and a wrong guess costs only an idle worker.
        let expected_model = ModelTraits::with_limit(model_supports_streaming, false, 0);
        // A sentence recorded while an earlier one is still processing waits
        // its turn and is decoded in batch then, so it never runs a live
        // decode on the engine beside the earlier one (RAK-16).
        if queued {
            debug!("Earlier sentence still processing; recording without live decode");
        }
        if !queued && live_decode(expected_model, settings.long_form_chunking) != LiveDecode::None {
            tm.start_stream(owner);
            LIVE_DECODE_SESSION.store(session, Ordering::SeqCst);
        }
        let plan_elapsed = plan_started.elapsed();

        // Sizing the overlay follows the same advertised capability. A model that
        // doesn't stream (or whose capability is not known yet) gets the compact
        // pill instead of an oversized transparent live window.
        let overlay_started = Instant::now();
        match settings.overlay_style {
            // A queued recording has no live decode to show.
            OverlayStyle::Live if model_supports_streaming && !queued => {
                utils::show_streaming_overlay(app, owner)
            }
            OverlayStyle::Live | OverlayStyle::Minimal => show_recording_overlay(app, owner),
            OverlayStyle::None => {} // show_overlay_state no-ops on None anyway
        }
        // Everything above runs before capture can begin, so each span here is
        // added keypress->capture latency.
        debug!(
            "start-path pre-recording steps: model_kickoff={:?} tray={:?} settings+stream_plan={:?} overlay={:?}",
            kickoff_elapsed,
            tray_elapsed,
            plan_elapsed,
            overlay_started.elapsed()
        );
        debug!("Microphone mode - always_on: {}", is_always_on);

        let mut recording_error: Option<anyhow::Error> = None;
        let recording_start_time = Instant::now();
        match rm.try_start_recording(&binding_id, vad_policy) {
            Ok(readiness) => {
                debug!(
                    "Recording request accepted in {:?}; waiting for first microphone samples",
                    recording_start_time.elapsed()
                );
                let generation = readiness.generation();
                let app_clone = app.clone();
                let rm_clone = Arc::clone(&rm);
                std::thread::spawn(move || {
                    if !readiness.wait() {
                        debug!("Microphone readiness wait ended without receiving samples");
                        return;
                    }

                    // Development-only preview hook for evaluating the brief
                    // arming animation on hardware that normally starts too fast
                    // to make it visible.
                    #[cfg(debug_assertions)]
                    if let Ok(delay_ms) = std::env::var("HANDY_DEBUG_MIC_READY_DELAY_MS")
                        .unwrap_or_default()
                        .parse::<u64>()
                    {
                        let delay_ms = delay_ms.min(10_000);
                        if delay_ms > 0 {
                            debug!("Delaying microphone-ready cue by {delay_ms}ms for UI preview");
                            std::thread::sleep(Duration::from_millis(delay_ms));
                        }
                    }

                    if !rm_clone.is_recording_readiness_current(generation) {
                        debug!("Microphone became ready for an inactive recording");
                        return;
                    }

                    debug!("Microphone is receiving samples; recording is ready");
                    utils::emit_recording_ready(&app_clone, owner);

                    // The start chime is a readiness cue, so it must follow the
                    // first real input callback rather than Stream::play() or a
                    // fixed delay. The helper returns immediately when feedback
                    // is disabled; mute still follows the same readiness point.
                    if rm_clone.is_recording_readiness_current(generation) {
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                    }
                    if rm_clone.is_recording_readiness_current(generation) {
                        rm_clone.apply_mute();
                    }
                });
            }
            Err(e) => {
                debug!("Failed to start recording: {}", e);
                recording_error = Some(e);
            }
        }

        if recording_error.is_none() {
            // Dynamically register the cancel shortcut in a separate task to avoid deadlock
            shortcut::register_cancel_shortcut(app);
        } else {
            // Starting failed (for example due to blocked microphone permissions).
            // Revert UI state so we don't stay stuck in the recording overlay.
            // A queued recording started no live decode; the one running
            // belongs to the earlier sentence.
            if !queued {
                tm.cancel_stream();
            }
            set_tray_state(app, TrayIconState::Idle, Some(owner));
            if let Some(err) = recording_error {
                notices::raise_for(
                    app,
                    Notice::new(recording_notice_code(&err), NoticeSource::Dictation)
                        .with_detail(format!("{err:#}")),
                    owner,
                );
            }
        }

        debug!(
            "TranscribeAction::start completed in {:?}",
            start_time.elapsed()
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        // Prevent a slow microphone from emitting a ready event or start chime
        // after the user has already requested stop.
        app.state::<Arc<AudioRecordingManager>>()
            .invalidate_recording_readiness();

        let stop_time = Instant::now();
        debug!("TranscribeAction::stop called for binding: {}", binding_id);

        let ah = app.clone();
        let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
        let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
        let hm = Arc::clone(&app.state::<Arc<HistoryManager>>());

        // The overlay and tray belong to this sentence until a newer
        // recording starts.
        let session = RECORDING_SESSION.load(Ordering::SeqCst);
        // Whether the live decode running, if any, is this sentence's own
        // (a queued sentence has none; the running one is the earlier one's).
        let owns_stream = LIVE_DECODE_SESSION.load(Ordering::SeqCst) == session;
        // This sentence's turn, handed over by the coordinator (RAK-16). Its
        // ticket is the one this take was recorded under; every overlay state
        // of this sentence carries it from here.
        let turn = dictation_turns::claim(app);
        if turn.is_none() {
            warn!("Stop for '{binding_id}' has no turn; it will not wait for earlier sentences");
        }
        let ticket = turn.as_ref().map(dictation_turns::TurnGuard::ticket);
        let owner = OverlayOwner {
            session,
            sentence: ticket,
        };

        set_tray_state(app, TrayIconState::Transcribing, Some(owner));
        // Stop should give immediate visual feedback. Live streaming can keep
        // the larger panel, but it still switches from listening to a working
        // spinner while the stream finalizes. Non-streaming paths use the
        // compact transcribing pill (None no-ops in show_*).
        let style = get_settings(app).overlay_style;
        // Capture this before finalizing the stream so every later working state
        // targets the same overlay that was shown for this transcription.
        let use_streaming_overlay =
            should_use_streaming_overlay(style, owns_stream && tm.is_streaming());
        if use_streaming_overlay {
            tm.emit_stream_working(owner, StreamWorkKind::Transcribing);
        } else {
            show_transcribing_overlay(app, owner);
        }

        // Unmute before playing audio feedback so the stop sound is audible
        rm.remove_mute();

        // Play audio feedback for recording stop
        play_feedback_sound(app, SoundType::Stop);

        let binding_id = binding_id.to_string(); // Clone binding_id for the async task
        let post_process = self.post_process;
        let cancel_generation = rm.cancel_generation();
        // Withdrawn alone from the overlay (a later sentence while an earlier
        // one runs): every cancellation check below also sees that.
        if let Some(ticket) = ticket {
            ui_sentences().push(UiSentence {
                session,
                ticket,
                phase: UiPhase::Transcribing,
                restored: false,
            });
        }
        let cancelled = {
            let rm = Arc::clone(&rm);
            move || {
                rm.was_cancelled_since(cancel_generation)
                    || ticket.is_some_and(dictation_turns::is_withdrawn)
            }
        };

        // Collect the recording here, before returning to the coordinator, so
        // a sentence started right after this one finds the recorder idle and
        // can never be collected as this one's audio (RAK-16). This blocks the
        // coordinator for the user's extra recording buffer, if set.
        let stop_recording_time = Instant::now();
        let stopped = rm.stop_recording(&binding_id, cancel_generation);
        if owns_stream {
            // Every frame of this recording has been fed (the recorder has
            // stopped); anything recorded from here on belongs to the next
            // sentence and must not reach this one's live decode.
            tm.seal_live_feed();
        }
        // Read now: the next recording replaces them when it stops.
        let input_silent = rm.last_input_silent();
        let capture_stats = rm.last_capture_stats();
        debug!(
            "Recording stopped in {:?}: {} samples, {:?}",
            stop_recording_time.elapsed(),
            stopped.as_ref().map_or(0, Vec::len),
            capture_stats
        );

        tauri::async_runtime::spawn(async move {
            let guard = FinishGuard {
                app: ah.clone(),
                tm: Arc::clone(&tm),
                turn,
            };
            debug!(
                "Starting async transcription task for binding: {}",
                binding_id
            );

            let route = after_stop(cancelled(), stopped.as_deref(), &capture_stats);
            if let Some(samples) = stopped {
                if route == AfterStop::Cancelled {
                    debug!("Transcription operation cancelled after recording stop");
                    if owns_stream {
                        tm.cancel_stream();
                    }
                    release_ui(&ah, owner);
                    return;
                }

                if route == AfterStop::NoAudio {
                    debug!("Recording produced no audio samples; skipping persistence");
                    // Tear down any streaming worker so its channel doesn't leak
                    // and block the next start_stream.
                    if owns_stream {
                        tm.cancel_stream();
                    }
                    finish_without_text(&ah, owner, input_silent, 0, stop_time);
                } else if route == AfterStop::TooShort {
                    // Too short, or almost no speech: end quietly. Nothing is
                    // transcribed, inserted or saved, and no error is shown.
                    debug!("Recording too short to type ({capture_stats:?}); ending quietly");
                    if owns_stream {
                        tm.cancel_stream();
                    }
                    release_ui(&ah, owner);
                    emit_transcription_complete(&ah, TranscriptionOutcome::Empty, 0, stop_time);
                } else if !wait_for_turn(&guard).await || cancelled() {
                    debug!("Transcription operation cancelled while waiting for its turn");
                    if owns_stream {
                        tm.cancel_stream();
                    }
                    release_ui(&ah, owner);
                } else {
                    // Save WAV concurrently with transcription
                    let sample_count = samples.len();
                    let file_name = format!("handy-{}.wav", chrono::Utc::now().timestamp_millis());
                    let wav_path = hm.recordings_dir().join(&file_name);
                    let wav_path_for_verify = wav_path.clone();
                    let samples_for_wav = samples.clone();
                    let wav_handle = tauri::async_runtime::spawn_blocking(move || {
                        crate::audio_toolkit::save_wav_file(&wav_path, &samples_for_wav)
                    });

                    // Transcribe concurrently with WAV save: the live decode's
                    // result when it has one (all audio was already fed to it),
                    // otherwise a batch run of the samples. A cancel is surfaced
                    // as an error, so it never starts a batch run.
                    let transcription_time = Instant::now();
                    let transcription_result = tm.transcribe_recording(samples);

                    // Await WAV save and verify
                    let wav_saved = match wav_handle.await {
                        Ok(Ok(())) => {
                            match crate::audio_toolkit::verify_wav_file(
                                &wav_path_for_verify,
                                sample_count,
                            ) {
                                Ok(()) => true,
                                Err(e) => {
                                    error!("WAV verification failed: {}", e);
                                    false
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            error!("Failed to save WAV file: {}", e);
                            false
                        }
                        Err(e) => {
                            error!("WAV save task panicked: {}", e);
                            false
                        }
                    };

                    if cancelled() {
                        debug!("Transcription operation cancelled before output handling");
                        release_ui(&ah, owner);
                        return;
                    }

                    match transcription_result {
                        Ok(Transcription {
                            text: transcription,
                            language,
                        }) => {
                            debug!(
                                "Transcription completed in {:?}: '{}'",
                                transcription_time.elapsed(),
                                utils::redact_text(&transcription)
                            );

                            if post_process {
                                show_processing_phase(&ah, &tm, owner, use_streaming_overlay);
                            }
                            let Some(processed) = complete_unless_cancelled(
                                process_transcription_output(&ah, &transcription, post_process),
                                || cancelled(),
                            )
                            .await
                            else {
                                debug!("Transcription operation cancelled during output handling");
                                release_ui(&ah, owner);
                                return;
                            };

                            if cancelled() {
                                debug!("Transcription operation cancelled before paste");
                                release_ui(&ah, owner);
                                return;
                            }

                            // Save to history if WAV was saved
                            if wav_saved {
                                if let Err(err) = hm.save_entry(
                                    file_name,
                                    transcription,
                                    post_process,
                                    processed.post_processed_text.clone(),
                                    processed.post_process_prompt.clone(),
                                    language,
                                ) {
                                    error!("Failed to save history entry: {}", err);
                                }
                            }

                            // The user's hook only changes what gets pasted;
                            // history above keeps the text as produced.
                            let Some(final_text) = complete_unless_cancelled(
                                crate::transcription_hook::apply(&ah, processed.final_text),
                                || cancelled(),
                            )
                            .await
                            else {
                                debug!("Transcription operation cancelled during hook");
                                release_ui(&ah, owner);
                                return;
                            };

                            if final_text.is_empty() {
                                finish_without_text(
                                    &ah,
                                    owner,
                                    input_silent,
                                    sample_count,
                                    stop_time,
                                );
                            } else {
                                let ah_clone = ah.clone();
                                let paste_time = Instant::now();
                                let post_process_failed = processed.post_process_failed;
                                let cancelled_for_paste = cancelled.clone();
                                // Off the main thread: paste sleeps between steps, and a
                                // paste into Handy's own windows needs the main thread free.
                                std::thread::Builder::new()
                                    .name("paste".into())
                                    .spawn(move || {
                                        // Holds this sentence's turn until
                                        // its text is inserted.
                                        let _guard = guard;
                                        if cancelled_for_paste() {
                                            debug!(
                                                "Transcription operation cancelled before paste"
                                            );
                                            release_ui(&ah_clone, owner);
                                            return;
                                        }
                                        end_ui(session);

                                        // A new session may have taken over the
                                        // UI while this paste ran.
                                        let this_owns_ui = || owns_ui(session);
                                        let (outcome, notice) =
                                            match utils::paste(final_text, ah_clone.clone()) {
                                                Ok(utils::PasteOutcome::Pasted) => {
                                                    debug!(
                                                        "Text pasted successfully in {:?}",
                                                        paste_time.elapsed()
                                                    );
                                                    // Leave a newer session's notice alone.
                                                    if this_owns_ui() {
                                                        notices::clear(
                                                            &ah_clone,
                                                            NoticeSource::Dictation,
                                                        );
                                                    }
                                                    let notice = post_process_failed.then(|| {
                                                        Notice::new(
                                                            NoticeCode::PostProcessFailed,
                                                            NoticeSource::Dictation,
                                                        )
                                                    });
                                                    (TranscriptionOutcome::Typed, notice)
                                                }
                                                Ok(utils::PasteOutcome::Blocked) => (
                                                    TranscriptionOutcome::Failed,
                                                    Some(Notice::new(
                                                        NoticeCode::PasteBlockedElevated,
                                                        NoticeSource::Dictation,
                                                    )),
                                                ),
                                                Err(e) => {
                                                    error!("Failed to paste transcription: {}", e);
                                                    (
                                                        TranscriptionOutcome::Failed,
                                                        Some(Notice::new(
                                                            NoticeCode::PasteFailed,
                                                            NoticeSource::Dictation,
                                                        )),
                                                    )
                                                }
                                            };
                                        match (this_owns_ui(), notice) {
                                            (true, Some(notice)) => {
                                                notices::raise_for(&ah_clone, notice, owner)
                                            }
                                            (true, None) => {
                                                utils::hide_overlay_for(&ah_clone, owner)
                                            }
                                            (false, Some(notice)) => {
                                                notices::raise_without_overlay(&ah_clone, notice)
                                            }
                                            (false, None) => {}
                                        }
                                        set_tray_state(
                                            &ah_clone,
                                            TrayIconState::Idle,
                                            Some(owner),
                                        );
                                        emit_transcription_complete(
                                            &ah_clone,
                                            outcome,
                                            sample_count,
                                            stop_time,
                                        );
                                    })
                                    .map(|_| ())
                                    .unwrap_or_else(|e| {
                                        error!("Failed to start the paste thread: {:?}", e);
                                        release_ui(&ah, owner);
                                        emit_transcription_complete(
                                            &ah,
                                            TranscriptionOutcome::Failed,
                                            sample_count,
                                            stop_time,
                                        );
                                    });
                            }
                        }
                        Err(err) => {
                            if cancelled() {
                                debug!(
                                    "Transcription operation cancelled after transcription error"
                                );
                                release_ui(&ah, owner);
                                return;
                            }

                            error!("Transcription failed: {}", err);
                            end_ui(session);
                            raise_for_session(
                                &ah,
                                owner,
                                Notice::new(
                                    NoticeCode::TranscriptionFailed,
                                    NoticeSource::Dictation,
                                )
                                .with_detail(err.to_string()),
                            );
                            // Save entry with empty text so user can retry
                            if wav_saved {
                                if let Err(save_err) = hm.save_entry(
                                    file_name,
                                    String::new(),
                                    post_process,
                                    None,
                                    None,
                                    None,
                                ) {
                                    error!("Failed to save failed history entry: {}", save_err);
                                }
                            }
                            set_tray_state(&ah, TrayIconState::Idle, Some(owner));
                            emit_transcription_complete(
                                &ah,
                                TranscriptionOutcome::Failed,
                                sample_count,
                                stop_time,
                            );
                        }
                    }
                }
            } else {
                debug!("No samples retrieved from recording stop");
                // Tear down any streaming worker so its channel doesn't leak.
                if owns_stream {
                    tm.cancel_stream();
                }
                release_ui(&ah, owner);
                if !cancelled() {
                    emit_transcription_complete(&ah, TranscriptionOutcome::Empty, 0, stop_time);
                }
            }
        });

        debug!(
            "TranscribeAction::stop completed in {:?}",
            stop_time.elapsed()
        );
    }
}

// Test Action
struct TestAction;

impl ShortcutAction for TestAction {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Started - {} (App: {})", // Changed "Pressed" to "Started" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Stopped - {} (App: {})", // Changed "Released" to "Stopped" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }
}

// Static Action Map
pub static ACTION_MAP: Lazy<HashMap<String, Arc<dyn ShortcutAction>>> = Lazy::new(|| {
    let mut map = HashMap::new();
    map.insert(
        "transcribe".to_string(),
        Arc::new(TranscribeAction {
            post_process: false,
        }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "transcribe_with_post_process".to_string(),
        Arc::new(TranscribeAction { post_process: true }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "test".to_string(),
        Arc::new(TestAction) as Arc<dyn ShortcutAction>,
    );
    map
});

#[cfg(test)]
mod tests {
    use super::{
        complete_unless_cancelled, is_blank_transcription, non_blank_post_processed_text,
        post_process_transcription, should_use_streaming_overlay, strip_invisible_chars,
        strip_think_block, PostProcessOutcome,
    };
    use crate::settings::{get_default_settings, AppSettings, OverlayStyle};
    use std::future;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// Settings that run unstructured post-processing against `base_url`.
    fn post_process_settings(base_url: &str) -> AppSettings {
        let mut settings = get_default_settings();
        let provider = settings
            .post_process_providers
            .iter_mut()
            .find(|provider| provider.id == settings.post_process_provider_id)
            .expect("the default provider exists");
        provider.base_url = base_url.to_string();
        provider.supports_structured_output = false;
        let provider_id = provider.id.clone();
        settings
            .post_process_models
            .insert(provider_id, "model".to_string());
        settings.post_process_selected_prompt_id =
            settings.post_process_prompts.first().map(|p| p.id.clone());
        settings
    }

    /// Answers one chat completion request with `body`, and returns its URL.
    fn serve_once(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        format!("http://{address}")
    }

    fn run_post_process(settings: &AppSettings, transcription: &str) -> PostProcessOutcome {
        tauri::async_runtime::block_on(post_process_transcription(settings, transcription))
    }

    #[test]
    fn blank_speech_is_skipped_but_missing_setup_failed() {
        let settings = post_process_settings("http://127.0.0.1:1");
        assert_eq!(
            run_post_process(&settings, "  "),
            PostProcessOutcome::Skipped
        );

        let mut settings = post_process_settings("http://127.0.0.1:1");
        settings.post_process_models.clear();
        assert_eq!(
            run_post_process(&settings, "hello"),
            PostProcessOutcome::Failed
        );
    }

    #[test]
    fn a_post_processing_reply_is_done() {
        let url = serve_once(r#"{"choices":[{"message":{"content":"polished"}}]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            PostProcessOutcome::Done("polished".to_string())
        );
    }

    #[test]
    fn a_post_processing_reply_with_no_content_failed() {
        let url = serve_once(r#"{"choices":[]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            PostProcessOutcome::Failed
        );
    }

    #[test]
    fn blank_transcription_is_detected() {
        assert!(is_blank_transcription(""));
        assert!(is_blank_transcription("   "));
        assert!(is_blank_transcription("\t\n  \r\n"));
    }

    #[test]
    fn non_blank_transcription_is_kept() {
        assert!(!is_blank_transcription("hello"));
        assert!(!is_blank_transcription("  hello  "));
    }

    #[test]
    fn blank_post_processed_text_is_rejected() {
        for text in ["", "   ", "\t\n\r\n", "\u{00A0}\u{2003}"] {
            assert_eq!(non_blank_post_processed_text(text.to_string()), None);
        }
    }

    #[test]
    fn cleaned_empty_post_processed_text_is_rejected() {
        for text in [
            "\u{200B}\u{200C}\u{200D}\u{FEFF}",
            "<think>reasoning only</think>",
            "<think>reasoning only</think>\n\u{200B} ",
        ] {
            let text = strip_invisible_chars(strip_think_block(text));
            assert_eq!(non_blank_post_processed_text(text), None);
        }
    }

    #[test]
    fn non_blank_post_processed_text_is_preserved() {
        for text in ["Cleaned text.", "  정리된 문장입니다.\n", "0"] {
            assert_eq!(
                non_blank_post_processed_text(text.to_string()),
                Some(text.to_string())
            );
        }
    }

    #[test]
    fn completed_operation_returns_its_output() {
        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::ready("done"),
            || false,
        ));

        assert_eq!(result, Some("done"));
    }

    #[test]
    fn pending_operation_stops_after_cancellation() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            cancelled_for_thread.store(true, Ordering::Release);
        });

        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::pending::<()>(),
            || cancelled.load(Ordering::Acquire),
        ));

        cancel_thread.join().unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn leading_think_block_is_stripped() {
        assert_eq!(
            strip_think_block("<think>pondering...</think>Cleaned text."),
            "Cleaned text."
        );
        assert_eq!(
            strip_think_block("  \n<think>multi\nline</think>\n  Cleaned text."),
            "Cleaned text."
        );
    }

    #[test]
    fn content_without_think_block_is_unchanged() {
        assert_eq!(strip_think_block("Cleaned text."), "Cleaned text.");
        assert_eq!(
            strip_think_block("Mentions <think> mid-sentence."),
            "Mentions <think> mid-sentence."
        );
        // Unclosed block: leave untouched rather than guess
        assert_eq!(
            strip_think_block("<think>never closed"),
            "<think>never closed"
        );
    }

    #[test]
    fn handed_back_live_sentence_shows_post_processing_in_the_compact_overlay() {
        use super::{processing_display, ProcessingDisplay};
        assert_eq!(
            processing_display(true, false),
            ProcessingDisplay::LivePanel
        );
        // RAK-16: the Live panel left with the dropped later sentence.
        assert_eq!(processing_display(true, true), ProcessingDisplay::Compact);
        assert_eq!(processing_display(false, false), ProcessingDisplay::Compact);
        assert_eq!(processing_display(false, true), ProcessingDisplay::Compact);
    }

    #[test]
    fn live_overlay_uses_streaming_states_only_for_streaming_models() {
        assert!(should_use_streaming_overlay(OverlayStyle::Live, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::Live, false));
        assert!(!should_use_streaming_overlay(OverlayStyle::Minimal, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::None, true));
    }
}
