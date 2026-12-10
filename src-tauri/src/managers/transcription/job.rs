//! Background transcription, always chunked: chunks are the unit of
//! progress, of yielding to dictation, and of retry. Each chunk is decoded
//! through the [`TranscriptionBackend`] interface (R4-53).

use anyhow::Result;
use log::{debug, info, warn};
use shengxie_core::transcription_backend::{
    BackendError, TranscriptionBackend, TranscriptionOutput, TranscriptionRequest,
};
use std::time::Instant;

use super::backend::{into_anyhow, LocalChunks};
use super::{
    agreed, post_process_transcription_text, real_time_factor, BatchContext, Transcription,
    TranscriptionManager,
};
use crate::audio_toolkit::chunking::Chunker;
use crate::managers::audio::create_detector;

/// Tries per chunk when a dictation's cancel interrupts it.
const MAX_CHUNK_ATTEMPTS: usize = 3;

/// Audio handed to the chunker at a time: the first chunk is transcribed
/// without scoring the whole file first. Cuts match the whole-file plan (a
/// rare short blip at a feed boundary can nudge one within its pause).
const FEED_SAMPLES: usize = 60 * 16_000;

/// What a background transcription asks of whoever runs it.
pub trait ChunkControl {
    /// Called before each feed to the chunker and before each chunk is
    /// decoded. Blocks while dictation is using the engine; `false` stops the
    /// transcription.
    fn proceed(&self) -> bool;
    /// `done` of `total` samples are transcribed.
    fn progress(&self, done: usize, total: usize);
}

impl TranscriptionManager {
    /// Transcribe `audio` chunk by chunk with the selected model, one
    /// paragraph per chunk. `None` if `control` stopped it.
    pub fn transcribe_in_chunks(
        &self,
        audio: Vec<f32>,
        control: &dyn ChunkControl,
    ) -> Result<Option<Transcription>> {
        let started = Instant::now();
        let total = audio.len();
        if total == 0 {
            return Ok(Some(Transcription {
                text: String::new(),
                language: None,
            }));
        }

        self.touch_activity();
        self.initiate_model_load(false);
        // Read once: the model can't change until the job ends.
        let BatchContext {
            settings,
            active_model,
            setup,
            info,
            ..
        } = self.batch_context(&audio)?;
        let chunk_backend = LocalChunks::new(self, &active_model, &info, &setup);

        let backend = settings.vad_backend;
        let app_handle = self.app_handle.clone();
        let traits = super::policy::ModelTraits::of(&info);
        let mut chunker = Chunker::new(
            Box::new(move || create_detector(backend, &app_handle)),
            traits.max_chunk_samples,
            traits.target_chunk_samples,
        );
        let mut pieces = audio.chunks(FEED_SAMPLES);

        let mut transcripts: Vec<TranscriptionOutput> = Vec::new();
        let mut done = 0;
        control.progress(done, total);
        loop {
            // Scoring waits out dictation too, and stops on cancel.
            if !control.proceed() {
                return Ok(None);
            }
            let (chunks, last) = match pieces.next() {
                Some(piece) => (chunker.push(piece), false),
                None => (chunker.finish(), true),
            };
            for chunk in chunks {
                let len = chunk.len();
                let Some(transcript) = decode_chunk(
                    &chunk_backend,
                    &chunk,
                    &setup.applied_language_hint,
                    &settings.custom_words,
                    control,
                )?
                else {
                    return Ok(None);
                };
                transcripts.push(transcript);
                done += len;
                control.progress(done, total);
            }
            if last {
                break;
            }
        }

        debug!("Transcribed {} chunks in the background", transcripts.len());
        let language = setup.spoken_language(
            agreed(transcripts.iter().map(|t| t.detected_language.clone())).as_deref(),
        );
        let paragraphs: Vec<String> = transcripts
            .into_iter()
            .map(|t| {
                let output_language = setup.output_language(&settings, t.detected_language);
                post_process_transcription_text(
                    t.text,
                    &settings,
                    setup.custom_words_prompted(),
                    &output_language,
                    &setup.languages,
                )
            })
            .filter(|p| !p.trim().is_empty())
            .collect();

        let elapsed_secs = started.elapsed().as_secs_f64();
        let audio_secs = total as f64 / 16_000.0;
        info!(
            "Background transcription of {:.1}s of audio in {} paragraphs took {:.1}s ({:.1}x real time)",
            audio_secs,
            paragraphs.len(),
            elapsed_secs,
            real_time_factor(audio_secs, elapsed_secs)
        );
        Ok(Some(Transcription {
            text: paragraphs.join("\n\n"),
            language: Some(language),
        }))
    }
}

/// One chunk through `backend`, tried again when a dictation's cancel
/// interrupts it, up to [`MAX_CHUNK_ATTEMPTS`] tries. The custom words go
/// along only if the backend's capabilities take them. `None` if `control`
/// stopped it; any other error ends the transcription with the message it
/// always had.
fn decode_chunk(
    backend: &dyn TranscriptionBackend,
    chunk: &[f32],
    language: &Option<String>,
    custom_words: &[String],
    control: &dyn ChunkControl,
) -> Result<Option<TranscriptionOutput>> {
    let mut attempts = 0;
    loop {
        if !control.proceed() {
            return Ok(None);
        }
        attempts += 1;
        let request = TranscriptionRequest::new(
            chunk.to_vec(),
            language.clone(),
            custom_words,
            backend.caps(),
        );
        match backend.transcribe(request) {
            Ok(output) => return Ok(Some(output)),
            Err(BackendError::Cancelled) if attempts < MAX_CHUNK_ATTEMPTS => {
                warn!("A background chunk was cancelled; trying it again");
            }
            Err(e) => return Err(into_anyhow(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_supervisor::EngineError;
    use shengxie_core::model_caps::ModelCaps;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// A backend that answers from a script and records every request.
    struct ScriptedBackend {
        caps: ModelCaps,
        answers: RefCell<VecDeque<Result<TranscriptionOutput, BackendError>>>,
        requests: RefCell<Vec<TranscriptionRequest>>,
    }

    impl ScriptedBackend {
        fn new(vocabulary: bool, answers: Vec<Result<TranscriptionOutput, BackendError>>) -> Self {
            let mut caps = ModelCaps::unlisted("scripted");
            caps.vocabulary = Some(vocabulary);
            Self {
                caps,
                answers: RefCell::new(answers.into()),
                requests: RefCell::new(Vec::new()),
            }
        }
    }

    impl TranscriptionBackend for ScriptedBackend {
        fn caps(&self) -> &ModelCaps {
            &self.caps
        }

        fn transcribe(
            &self,
            request: TranscriptionRequest,
        ) -> Result<TranscriptionOutput, BackendError> {
            self.requests.borrow_mut().push(request);
            self.answers
                .borrow_mut()
                .pop_front()
                .expect("the script ran out")
        }
    }

    /// Proceeds a fixed number of times, then stops the job.
    struct Control {
        proceeds_left: Cell<usize>,
    }

    impl ChunkControl for Control {
        fn proceed(&self) -> bool {
            let left = self.proceeds_left.get();
            self.proceeds_left.set(left.saturating_sub(1));
            left > 0
        }
        fn progress(&self, _done: usize, _total: usize) {}
    }

    fn go() -> Control {
        Control {
            proceeds_left: Cell::new(usize::MAX),
        }
    }

    fn text(t: &str) -> Result<TranscriptionOutput, BackendError> {
        Ok(TranscriptionOutput {
            text: t.into(),
            detected_language: Some("zh".into()),
            ..Default::default()
        })
    }

    fn words() -> Vec<String> {
        vec!["Shengxie".into()]
    }

    /// R4-53: a background chunk is decoded by the backend interface, with
    /// the chunk's audio, the resolved language, and hotwords only when the
    /// backend's capabilities take them.
    #[test]
    fn chunks_decode_through_the_backend_interface() {
        let chunk = vec![0.25_f32; 8];
        let lang = Some("zh".to_string());
        for vocabulary in [true, false] {
            let backend = ScriptedBackend::new(vocabulary, vec![text("ni hao")]);
            let output = decode_chunk(&backend, &chunk, &lang, &words(), &go())
                .unwrap()
                .unwrap();
            assert_eq!(output.text, "ni hao");
            assert_eq!(output.detected_language.as_deref(), Some("zh"));
            let requests = backend.requests.borrow();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].audio, chunk);
            assert_eq!(requests[0].language, lang);
            let expected = if vocabulary { words() } else { Vec::new() };
            assert_eq!(requests[0].hotwords, expected);
        }
    }

    /// Retry and cancel behave as before the interface: a cancelled chunk is
    /// tried again up to three times in all, the third cancel ends the job as
    /// an `EngineError::Cancelled`, a failure ends it at once with its
    /// message, and a stop from the control runs nothing.
    #[test]
    fn chunk_retry_and_stop_are_unchanged() {
        let chunk = vec![0.0_f32; 4];
        let cancelled = || Err(BackendError::Cancelled);

        let backend = ScriptedBackend::new(false, vec![cancelled(), cancelled(), text("ok")]);
        let output = decode_chunk(&backend, &chunk, &None, &[], &go()).unwrap();
        assert_eq!(output.unwrap().text, "ok");
        assert_eq!(backend.requests.borrow().len(), 3);

        let backend = ScriptedBackend::new(false, vec![cancelled(), cancelled(), cancelled()]);
        let err = decode_chunk(&backend, &chunk, &None, &[], &go()).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<EngineError>(),
            Some(EngineError::Cancelled)
        ));
        assert_eq!(backend.requests.borrow().len(), MAX_CHUNK_ATTEMPTS);

        let failed = "transcribe-cpp transcription failed: worker exited";
        let backend = ScriptedBackend::new(false, vec![Err(BackendError::Failed(failed.into()))]);
        let err = decode_chunk(&backend, &chunk, &None, &[], &go()).unwrap_err();
        assert_eq!(err.to_string(), failed);
        assert_eq!(backend.requests.borrow().len(), 1);

        // Stopped before the first try, and between a cancel and its retry.
        let backend = ScriptedBackend::new(false, vec![]);
        let stop = Control {
            proceeds_left: Cell::new(0),
        };
        assert!(decode_chunk(&backend, &chunk, &None, &[], &stop)
            .unwrap()
            .is_none());
        assert!(backend.requests.borrow().is_empty());
        let backend = ScriptedBackend::new(false, vec![cancelled()]);
        let once = Control {
            proceeds_left: Cell::new(1),
        };
        assert!(decode_chunk(&backend, &chunk, &None, &[], &once)
            .unwrap()
            .is_none());
        assert_eq!(backend.requests.borrow().len(), 1);
    }
}
