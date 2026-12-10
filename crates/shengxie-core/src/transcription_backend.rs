//! The transcription backend interface (decision R4-53).
//!
//! Callers decode through [`TranscriptionBackend`] and decide by
//! [`ModelCaps`], never by asking whether the model is local. V1 has one
//! implementation, the local transcribe-cpp engine, and no network code; a
//! cloud provider would be a second implementation of the same trait.
//!
//! The call is synchronous and blocking, like the engine it wraps.

use crate::model_caps::ModelCaps;

/// One clip to transcribe: 16 kHz mono PCM plus what the caller resolved.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptionRequest {
    pub audio: Vec<f32>,
    /// The user's language choice as a hint (ISO code); `None` lets the
    /// backend decide. A backend may refine it (the local engine runs its
    /// own language plan and detection from the same setting) and reports
    /// the language it used in [`RunReport`].
    pub language: Option<String>,
    /// Hotwords in priority order. Empty unless the backend's capabilities
    /// say it takes them; build requests with [`TranscriptionRequest::new`].
    pub hotwords: Vec<String>,
}

impl TranscriptionRequest {
    /// A request for a backend with `caps`. The custom words go along as
    /// hotwords only when `caps.vocabulary` is `Some(true)`.
    pub fn new(
        audio: Vec<f32>,
        language: Option<String>,
        custom_words: &[String],
        caps: &ModelCaps,
    ) -> Self {
        Self {
            audio,
            language,
            hotwords: hotwords_for(caps, custom_words),
        }
    }
}

/// The custom words a backend with `caps` is given as hotwords: all of them
/// when it supports vocabulary, none when it does not or it is unknown.
pub fn hotwords_for(caps: &ModelCaps, custom_words: &[String]) -> Vec<String> {
    if caps.vocabulary == Some(true) {
        custom_words.to_vec()
    } else {
        Vec::new()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptionOutput {
    pub text: String,
    /// The language the backend detected, if it reported one.
    pub detected_language: Option<String>,
    /// How the run was set up, for post-processing. A backend that reports
    /// nothing leaves the default: its own language choice, no hotwords.
    pub report: RunReport,
}

/// How a backend ran one request: what post-processing (output language,
/// fuzzy correction) needs to know, without knowing which backend it was.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    /// The language the run was in; `None` when the backend chose it itself.
    pub language: Option<String>,
    /// How [`RunReport::language`] was chosen.
    pub language_origin: LanguageOrigin,
    /// The language code the backend was actually told, if any.
    pub language_hint: Option<String>,
    /// The languages the backend hears (empty when it did not say).
    pub languages: Vec<String>,
    /// The output was translated to English.
    pub translated: bool,
    /// The request's hotwords reached the model, so fuzzy correction with
    /// the same words is not needed.
    pub hotwords_applied: bool,
}

/// How a run's language was chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LanguageOrigin {
    /// The user's selected language.
    Selected,
    /// The backend decided: its own detection, or its only language.
    #[default]
    Model,
    /// A language detector picked it before the run.
    Detected,
    /// Picked without detecting (too little speech, detector unavailable).
    Fallback,
}

/// Why a transcription produced no text. Non-exhaustive: a network backend
/// can add its own kinds (connection, auth, quota) without changing callers,
/// which must keep a catch-all arm.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendError {
    /// No model is ready to run.
    NotLoaded,
    /// The caller cancelled the transcription.
    Cancelled,
    /// The backend ran and failed; the message says why.
    Failed(String),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotLoaded => write!(f, "Model is not loaded for transcription."),
            Self::Cancelled => write!(f, "Transcription cancelled"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for BackendError {}

/// Something that turns a clip into text.
pub trait TranscriptionBackend {
    /// What this backend can do; callers branch on this only.
    fn caps(&self) -> &ModelCaps;

    /// Transcribe one whole clip. Blocks until done or cancelled.
    fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<TranscriptionOutput, BackendError>;
}

/// Opens the backend for a model. A registry is a list of these: adding a
/// provider means adding one implementation and one registry line, never
/// changing the caller. `C` is whatever the app's backends are built from.
pub trait BackendFactory<C: ?Sized>: Sync {
    /// Whether this factory runs models with these capabilities.
    fn serves(&self, caps: &ModelCaps) -> bool;

    /// The backend for a model with `caps`, ready to transcribe. Anything a
    /// backend must have first (a loaded engine, a key) is checked here.
    fn open<'a>(
        &self,
        ctx: &'a C,
        caps: &ModelCaps,
    ) -> Result<Box<dyn TranscriptionBackend + 'a>, BackendError>;
}

/// Why no backend could be opened for a model: no registered factory
/// serves its capabilities.
pub fn no_backend(caps: &ModelCaps) -> BackendError {
    BackendError::Failed(format!("No transcription backend for model {}", caps.id))
}

/// The one batch transcription path every caller uses: the first factory in
/// `registry` that serves `caps` opens the backend, which gets a request
/// built against its own capabilities. The caller sees only the neutral
/// request and output, never which backend ran.
pub fn transcribe_with<C: ?Sized>(
    registry: &[&dyn BackendFactory<C>],
    ctx: &C,
    caps: &ModelCaps,
    audio: Vec<f32>,
    language: Option<String>,
    custom_words: &[String],
) -> Result<TranscriptionOutput, BackendError> {
    let factory = registry
        .iter()
        .find(|factory| factory.serves(caps))
        .ok_or_else(|| no_backend(caps))?;
    let backend = factory.open(ctx, caps)?;
    let request = TranscriptionRequest::new(audio, language, custom_words, backend.caps());
    backend.transcribe(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_caps::OverlayEntry;
    use std::cell::RefCell;

    fn caps(vocabulary: Option<bool>) -> ModelCaps {
        let mut caps = ModelCaps::unlisted("m");
        caps.vocabulary = vocabulary;
        caps
    }

    fn words() -> Vec<String> {
        vec!["Shengxie".into(), "Rakazo".into()]
    }

    #[test]
    fn hotwords_only_when_vocabulary_is_supported() {
        assert_eq!(hotwords_for(&caps(Some(true)), &words()), words());
        assert!(hotwords_for(&caps(Some(false)), &words()).is_empty());
        assert!(hotwords_for(&caps(None), &words()).is_empty());
        let req = TranscriptionRequest::new(vec![0.0; 4], None, &words(), &caps(Some(false)));
        assert!(req.hotwords.is_empty());
        let req =
            TranscriptionRequest::new(vec![0.0; 4], Some("zh".into()), &words(), &caps(Some(true)));
        assert_eq!(req.hotwords, words());
        assert_eq!(req.language.as_deref(), Some("zh"));
    }

    /// A stand-in backend: the caller only goes through the trait and caps.
    struct Fake {
        caps: ModelCaps,
        seen: RefCell<Vec<TranscriptionRequest>>,
    }

    impl TranscriptionBackend for Fake {
        fn caps(&self) -> &ModelCaps {
            &self.caps
        }
        fn transcribe(
            &self,
            request: TranscriptionRequest,
        ) -> Result<TranscriptionOutput, BackendError> {
            if request.audio.is_empty() {
                return Err(BackendError::Failed("no audio".into()));
            }
            self.seen.borrow_mut().push(request);
            Ok(TranscriptionOutput {
                text: "ok".into(),
                ..Default::default()
            })
        }
    }

    fn run(backend: &dyn TranscriptionBackend, audio: Vec<f32>) -> Result<String, BackendError> {
        let request = TranscriptionRequest::new(audio, None, &words(), backend.caps());
        backend.transcribe(request).map(|out| out.text)
    }

    #[test]
    fn callers_use_the_trait_and_caps_only() {
        let entry: OverlayEntry = serde_json::from_str(
            r#"{"id":"cloud","rank":9,"recommended":false,"gpuRecommended":false,"vocabulary":true,"requiresNetwork":true}"#,
        )
        .unwrap();
        let fake = Fake {
            caps: ModelCaps::declared("cloud", 0, false, &entry),
            seen: RefCell::new(Vec::new()),
        };
        assert!(!fake.caps().needs_local_artifact());
        assert_eq!(run(&fake, vec![0.0; 4]), Ok("ok".into()));
        assert_eq!(fake.seen.borrow()[0].hotwords, words());
        assert_eq!(
            run(&fake, Vec::new()),
            Err(BackendError::Failed("no audio".into()))
        );
    }

    /// Stands in for a local engine with nothing loaded: it only opens once
    /// a model is loaded, which never happens here.
    struct NothingLoaded;

    impl BackendFactory<()> for NothingLoaded {
        fn serves(&self, caps: &ModelCaps) -> bool {
            caps.needs_local_artifact()
        }
        fn open<'a>(
            &self,
            _: &'a (),
            _: &ModelCaps,
        ) -> Result<Box<dyn TranscriptionBackend + 'a>, BackendError> {
            Err(BackendError::NotLoaded)
        }
    }

    /// A network-shaped stand-in (no network code): answers from memory.
    struct Remote;

    impl BackendFactory<()> for Remote {
        fn serves(&self, caps: &ModelCaps) -> bool {
            caps.requires_network
        }
        fn open<'a>(
            &self,
            _: &'a (),
            caps: &ModelCaps,
        ) -> Result<Box<dyn TranscriptionBackend + 'a>, BackendError> {
            Ok(Box::new(Fake {
                caps: caps.clone(),
                seen: RefCell::new(Vec::new()),
            }))
        }
    }

    fn cloud_caps() -> ModelCaps {
        let entry: OverlayEntry = serde_json::from_str(
            r#"{"id":"cloud","rank":9,"recommended":false,"gpuRecommended":false,"vocabulary":true,"requiresNetwork":true}"#,
        )
        .unwrap();
        ModelCaps::declared("cloud", 0, false, &entry)
    }

    /// R4-53①: the registry picks the backend by capabilities. With no local
    /// model loaded, a network entry still transcribes through the same
    /// path; a local entry gets the local factory's own error; a model no
    /// factory serves gets a plain error, not a local fallback.
    #[test]
    fn registry_picks_the_backend_by_caps() {
        let registry: [&dyn BackendFactory<()>; 2] = [&NothingLoaded, &Remote];
        let out =
            transcribe_with(&registry, &(), &cloud_caps(), vec![0.0; 4], None, &words()).unwrap();
        assert_eq!(out.text, "ok");
        assert_eq!(out.report, RunReport::default());

        let local = ModelCaps::unlisted("local");
        assert_eq!(
            transcribe_with(&registry, &(), &local, vec![0.0; 4], None, &words()),
            Err(BackendError::NotLoaded)
        );

        let local_only: [&dyn BackendFactory<()>; 1] = [&NothingLoaded];
        assert_eq!(
            transcribe_with(
                &local_only,
                &(),
                &cloud_caps(),
                vec![0.0; 4],
                None,
                &words()
            ),
            Err(no_backend(&cloud_caps()))
        );
        assert_eq!(
            no_backend(&cloud_caps()).to_string(),
            "No transcription backend for model cloud"
        );
    }
}
