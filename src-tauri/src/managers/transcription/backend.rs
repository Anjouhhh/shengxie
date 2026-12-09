//! The local transcribe-cpp engine behind the backend interface (R4-53).
//!
//! A batch transcription asks [`TranscriptionBackend`] for text and passes
//! only what the model's capabilities allow: a whole clip through
//! [`LocalBatch`], a background job's chunks through [`LocalChunks`]. These
//! are the interface's only implementations in V1; there is no network code.
//! The live (streaming) path does not go through it yet.

use std::cell::RefCell;

use shengxie_core::model_caps::ModelCaps;
use shengxie_core::transcription_backend::{
    hotwords_for, BackendError, TranscriptionBackend, TranscriptionOutput, TranscriptionRequest,
};

use transcribe_cpp::RunOptions;

use super::{BatchContext, RunOutcome, RunSetup, TranscriptionManager};
use crate::engine_supervisor::{CancelMark, EngineError, LoadedInfo};

/// One batch transcription on the loaded model.
pub(super) struct LocalBatch<'a> {
    manager: &'a TranscriptionManager,
    mark: CancelMark,
    caps: ModelCaps,
    language: Option<String>,
    custom_words: Vec<String>,
    /// Taken by the run. A chunked run can settle the language on its first
    /// chunk, so the setup it ends with is put back for post-processing.
    batch: RefCell<Option<BatchContext>>,
    setup: RefCell<Option<RunSetup>>,
}

impl<'a> LocalBatch<'a> {
    pub(super) fn new(
        manager: &'a TranscriptionManager,
        mark: CancelMark,
        batch: BatchContext,
    ) -> Self {
        Self {
            manager,
            mark,
            caps: loaded_caps(&batch.active_model, &batch.info),
            language: batch.setup.applied_language_hint.clone(),
            custom_words: batch.settings.custom_words.clone(),
            batch: RefCell::new(Some(batch)),
            setup: RefCell::new(None),
        }
    }

    /// The request for `audio`: the language already resolved for this
    /// transcription, and the custom words only if the model takes them.
    pub(super) fn request(&self, audio: Vec<f32>) -> TranscriptionRequest {
        TranscriptionRequest::new(audio, self.language.clone(), &self.custom_words, &self.caps)
    }

    pub(super) fn into_outcome(self, output: TranscriptionOutput) -> RunOutcome {
        let setup = self
            .setup
            .into_inner()
            .expect("a successful run leaves its setup");
        RunOutcome {
            setup,
            text: output.text,
            model_detected_language: output.detected_language,
        }
    }
}

impl TranscriptionBackend for LocalBatch<'_> {
    fn caps(&self) -> &ModelCaps {
        &self.caps
    }

    fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<TranscriptionOutput, BackendError> {
        let mut batch = self
            .batch
            .borrow_mut()
            .take()
            .ok_or(BackendError::NotLoaded)?;
        // The language was resolved with the run setup (detection included);
        // the request only carries it, so this backend does not re-decide it.
        debug_assert_eq!(request.language, batch.setup.applied_language_hint);
        // Self-enforcing: whatever the caller sent, hotwords reach the model
        // only when its capabilities say it takes them.
        batch.setup.run_options.vocabulary = hotwords_for(&self.caps, &request.hotwords);
        let outcome = self
            .manager
            .transcribe_cpp(self.mark, batch, request.audio)
            .map_err(from_engine)?;
        *self.setup.borrow_mut() = Some(outcome.setup);
        Ok(TranscriptionOutput {
            text: outcome.text,
            detected_language: outcome.model_detected_language,
        })
    }
}

/// The chunks of one background transcription on the loaded model. Each
/// call is one chunk, run under a fresh cancel mark: a dictation's cancel
/// stops only the chunk it caught, which the job may then try again.
pub(super) struct LocalChunks<'a> {
    manager: &'a TranscriptionManager,
    caps: ModelCaps,
    run_options: RunOptions,
    applied_language_hint: Option<String>,
    active_model: String,
}

impl<'a> LocalChunks<'a> {
    pub(super) fn new(
        manager: &'a TranscriptionManager,
        active_model: &str,
        info: &LoadedInfo,
        setup: &RunSetup,
    ) -> Self {
        Self {
            manager,
            caps: loaded_caps(active_model, info),
            run_options: setup.run_options.clone(),
            applied_language_hint: setup.applied_language_hint.clone(),
            active_model: active_model.to_string(),
        }
    }
}

impl TranscriptionBackend for LocalChunks<'_> {
    fn caps(&self) -> &ModelCaps {
        &self.caps
    }

    fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<TranscriptionOutput, BackendError> {
        debug_assert_eq!(request.language, self.applied_language_hint);
        let mut run_options = self.run_options.clone();
        // Same rule as a whole clip: hotwords only if the model takes them.
        run_options.vocabulary = hotwords_for(&self.caps, &request.hotwords);
        let mark = self.manager.engine.cancel_mark();
        self.manager
            .run_batch(mark, request.audio, &run_options, &self.active_model)
            .map(|transcript| TranscriptionOutput {
                text: transcript.text,
                detected_language: transcript.language,
            })
            .map_err(from_engine)
    }
}

/// The capabilities of the model a batch runs on, refined with what the
/// loaded model reported. Unlisted (custom) models count as local.
fn loaded_caps(model_id: &str, info: &LoadedInfo) -> ModelCaps {
    crate::catalog::declared_caps(model_id)
        .cloned()
        .unwrap_or_else(|| ModelCaps::unlisted(model_id))
        .refine(info.capabilities.max_audio_ms, info.supports_vocabulary)
        .with_streaming(info.capabilities.supports_streaming)
}

/// Same messages as before the interface existed.
fn from_engine(e: EngineError) -> BackendError {
    match e {
        EngineError::Cancelled => BackendError::Cancelled,
        e => BackendError::Failed(format!("transcribe-cpp transcription failed: {}", e)),
    }
}

/// Back to the error a transcription has always returned: a cancel stays
/// [`EngineError::Cancelled`], anything else keeps its message.
pub(super) fn into_anyhow(e: BackendError) -> anyhow::Error {
    match e {
        BackendError::Cancelled => EngineError::Cancelled.into(),
        BackendError::Failed(message) => anyhow::anyhow!(message),
        e => anyhow::anyhow!(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interface changes no error a caller sees: a cancel is still an
    /// `EngineError::Cancelled`, a failure keeps the message it had.
    #[test]
    fn errors_keep_their_old_form() {
        let cancelled = into_anyhow(from_engine(EngineError::Cancelled));
        assert!(matches!(
            cancelled.downcast_ref::<EngineError>(),
            Some(EngineError::Cancelled)
        ));
        let failed = || EngineError::Failed("worker exited".into());
        assert_eq!(
            into_anyhow(from_engine(failed())).to_string(),
            super::super::engine_error(failed()).to_string()
        );
        assert_eq!(
            into_anyhow(BackendError::NotLoaded).to_string(),
            "Model is not loaded for transcription."
        );
    }
}
