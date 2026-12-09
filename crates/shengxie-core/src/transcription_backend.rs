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
    /// Language hint (ISO code); `None` lets the backend decide.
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
                detected_language: None,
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
}
