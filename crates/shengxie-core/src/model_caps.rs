//! Model capabilities (`ModelCaps`) and the catalog overlay.
//!
//! The overlay file (`src-tauri/src/catalog/shengxie.json`) is the only place
//! that names models: the allowlist is its id set and it holds the one
//! recommended slot. Everything else — chunk limits, default candidates, the
//! hotword target — is computed from capabilities, never from a model id.

use serde::{Deserialize, Serialize};

/// Hard ceiling for one chunk, whatever the model claims.
pub const CHUNK_CEILING_MS: i64 = 40_000;
/// Preferred chunk length when the model allows it.
pub const CHUNK_TARGET_MS: i64 = 30_000;
/// Headroom kept below a model's limit when choosing the target cut point.
pub const CHUNK_HEADROOM_MS: i64 = 5_000;

/// One model in the overlay file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OverlayEntry {
    pub id: String,
    pub rank: u32,
    pub recommended: bool,
    pub gpu_recommended: bool,
    /// Declared hotword (vocabulary) support; replaced by the loaded value.
    pub vocabulary: bool,
    /// Set to true only after RC report items A10 (CPU) and A11 pass.
    #[serde(default)]
    pub hotword_verified: bool,
    /// Optional language plan written by T1 (e.g. `"fixed:zh"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_plan: Option<String>,
    /// License and credits shown before downloading the artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ModelAttribution>,
    /// The backend runs remotely and has no local artifact (R4-53). No V1
    /// entry sets it; absent means false, so existing overlays parse as-is.
    #[serde(default)]
    pub requires_network: bool,
    /// What a network entry says about itself: it has no upstream catalog
    /// model to read these from. Required exactly when `requires_network`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub describes: Option<EntryDescription>,
}

/// A model described by its own overlay entry instead of the upstream
/// catalog (R4-53: a network backend has no downloadable model there).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EntryDescription {
    pub name: String,
    pub description: String,
    /// Language codes it transcribes.
    pub languages: Vec<String>,
    /// Longest audio in one request; absent = no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_audio_seconds: Option<f64>,
    #[serde(default)]
    pub streaming: bool,
    #[serde(default)]
    pub translate: bool,
    #[serde(default)]
    pub language_detection: bool,
}

// `Overlay::validate` admits only a finite, non-negative
// `max_audio_seconds`, so equality is reflexive.
impl Eq for EntryDescription {}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelAttribution {
    pub license: String,
    pub credit: String,
}

/// The overlay file: allowlist, order and the recommended slot.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    pub models: Vec<OverlayEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayError {
    Parse(String),
    Empty,
    DuplicateId(String),
    DuplicateRank(u32),
    /// The recommended slot must be held by exactly one model.
    RecommendedCount(usize),
    /// A network entry without its own description, or a local entry with
    /// one (local entries are described by the upstream catalog).
    Description(String),
}

impl std::fmt::Display for OverlayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "overlay is not valid JSON: {e}"),
            Self::Empty => write!(f, "overlay lists no models"),
            Self::DuplicateId(id) => write!(f, "overlay lists {id} twice"),
            Self::DuplicateRank(r) => write!(f, "overlay uses rank {r} twice"),
            Self::RecommendedCount(n) => {
                write!(f, "overlay must recommend exactly one model, found {n}")
            }
            Self::Description(id) => write!(
                f,
                "{id}: a network entry needs a valid description of its own, and only a network entry has one"
            ),
        }
    }
}

impl std::error::Error for OverlayError {}

impl Overlay {
    /// Parse and validate an overlay file.
    pub fn parse(json: &str) -> Result<Self, OverlayError> {
        let overlay: Overlay =
            serde_json::from_str(json).map_err(|e| OverlayError::Parse(e.to_string()))?;
        overlay.validate()?;
        Ok(overlay)
    }

    pub fn validate(&self) -> Result<(), OverlayError> {
        if self.models.is_empty() {
            return Err(OverlayError::Empty);
        }
        let mut ids = std::collections::HashSet::new();
        let mut ranks = std::collections::HashSet::new();
        for m in &self.models {
            if !ids.insert(m.id.as_str()) {
                return Err(OverlayError::DuplicateId(m.id.clone()));
            }
            if !ranks.insert(m.rank) {
                return Err(OverlayError::DuplicateRank(m.rank));
            }
            if m.requires_network != m.describes.is_some() {
                return Err(OverlayError::Description(m.id.clone()));
            }
            let limit = m.describes.as_ref().and_then(|d| d.max_audio_seconds);
            if limit.is_some_and(|secs| !secs.is_finite() || secs < 0.0) {
                return Err(OverlayError::Description(m.id.clone()));
            }
        }
        let recommended = self.models.iter().filter(|m| m.recommended).count();
        if recommended != 1 {
            return Err(OverlayError::RecommendedCount(recommended));
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&OverlayEntry> {
        self.models.iter().find(|m| m.id == id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.get(id).is_some()
    }
}

/// Where a `ModelCaps` value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum CapSource {
    /// Catalog plus overlay, before the model is loaded.
    Declared,
    /// Refined with what the loaded model reported.
    Loaded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ModelCaps {
    pub id: String,
    pub rank: u32,
    pub recommended: bool,
    /// Longest audio the model takes in one run; 0 = no limit.
    pub max_audio_ms: i64,
    /// The catalog's `longFormStrategy == "soft-window"`.
    pub soft_window: bool,
    /// `None` = unknown (neither declared nor loaded).
    pub vocabulary: Option<bool>,
    pub gpu_recommended: bool,
    pub hotword_verified: bool,
    /// Auto language needs the separate detector (download it alongside).
    pub needs_language_detector: bool,
    /// Runs on a remote service instead of a downloaded artifact (R4-53).
    pub requires_network: bool,
    /// Takes a whole clip in one request.
    pub batch: bool,
    /// Decodes while audio is still arriving. `None` = unknown.
    pub streaming: Option<bool>,
    pub source: CapSource,
}

impl ModelCaps {
    /// Declared capabilities: catalog values plus the overlay entry.
    /// `needs_language_detector` starts false; set it with
    /// [`ModelCaps::with_language_detector`] from the catalog's languages.
    pub fn declared(
        id: &str,
        max_audio_ms: i64,
        soft_window: bool,
        overlay: &OverlayEntry,
    ) -> Self {
        Self {
            id: id.to_string(),
            rank: overlay.rank,
            recommended: overlay.recommended,
            max_audio_ms: max_audio_ms.max(0),
            soft_window,
            vocabulary: Some(overlay.vocabulary),
            gpu_recommended: overlay.gpu_recommended,
            hotword_verified: overlay.hotword_verified,
            needs_language_detector: false,
            requires_network: overlay.requires_network,
            batch: true,
            streaming: None,
            source: CapSource::Declared,
        }
    }

    /// Capabilities of a local model the overlay does not list (a custom
    /// model): nothing declared, so it ranks last and is never recommended.
    /// Call [`ModelCaps::refine`] once it is loaded.
    pub fn unlisted(id: &str) -> Self {
        Self {
            id: id.to_string(),
            rank: u32::MAX,
            recommended: false,
            max_audio_ms: 0,
            soft_window: false,
            vocabulary: None,
            gpu_recommended: false,
            hotword_verified: false,
            needs_language_detector: false,
            requires_network: false,
            batch: true,
            streaming: None,
            source: CapSource::Declared,
        }
    }

    pub fn with_streaming(mut self, streaming: bool) -> Self {
        self.streaming = Some(streaming);
        self
    }

    /// Whether loading needs a downloaded artifact. Only a network backend
    /// does without one; every local model still needs its file.
    pub fn needs_local_artifact(&self) -> bool {
        !self.requires_network
    }

    pub fn with_language_detector(mut self, needs: bool) -> Self {
        self.needs_language_detector = needs;
        self
    }

    /// Replace declared values with what the loaded model reported
    /// (`LoadedInfo.capabilities.max_audio_ms`, `LoadedInfo.supports_vocabulary`).
    pub fn refine(mut self, loaded_max_audio_ms: i64, loaded_vocabulary: bool) -> Self {
        self.max_audio_ms = loaded_max_audio_ms.max(0);
        self.vocabulary = Some(loaded_vocabulary);
        self.source = CapSource::Loaded;
        self
    }

    /// Chunk ceiling in ms: `min(40 s, max_audio_ms)`; 0 means no limit → 40 s.
    pub fn max_chunk_ms(&self) -> i64 {
        chunk_limits_ms(self.max_audio_ms).0
    }

    /// Preferred cut point, leaving headroom under the hard ceiling.
    pub fn target_chunk_ms(&self) -> i64 {
        chunk_limits_ms(self.max_audio_ms).1
    }

    pub fn max_chunk_samples(&self, rate: usize) -> usize {
        chunk_limits_samples(self.max_audio_ms, rate).0
    }

    pub fn target_chunk_samples(&self, rate: usize) -> usize {
        chunk_limits_samples(self.max_audio_ms, rate).1
    }
}

fn chunk_limits_ms(max_audio_ms: i64) -> (i64, i64) {
    let max = if max_audio_ms <= 0 {
        CHUNK_CEILING_MS
    } else {
        max_audio_ms.min(CHUNK_CEILING_MS)
    };
    // A tiny model limit may not leave five seconds of headroom; the
    // fallback must still remain positive and never exceed the limit.
    let target = CHUNK_TARGET_MS
        .min(max - CHUNK_HEADROOM_MS)
        .max(1_000)
        .min(max);
    (max, target)
}

pub fn chunk_limits_samples(max_audio_ms: i64, rate: usize) -> (usize, usize) {
    let (max, target) = chunk_limits_ms(max_audio_ms);
    (ms_to_samples(max, rate), ms_to_samples(target, rate))
}

fn ms_to_samples(ms: i64, rate: usize) -> usize {
    (ms.max(0) as u128 * rate as u128 / 1000) as usize
}

fn by_rank(all: &[ModelCaps]) -> Vec<&ModelCaps> {
    let mut sorted: Vec<&ModelCaps> = all.iter().collect();
    sorted.sort_by_key(|c| c.rank);
    sorted
}

/// Models offered by default (no GPU needed), best rank first.
pub fn default_candidates(all: &[ModelCaps]) -> Vec<&ModelCaps> {
    by_rank(all)
        .into_iter()
        .filter(|c| !c.gpu_recommended)
        .collect()
}

/// The model the A11 hotword gate is measured on: by rank, the first with
/// `vocabulary == Some(true)` that does not need a GPU.
pub fn hotword_candidate(all: &[ModelCaps]) -> Option<&ModelCaps> {
    by_rank(all)
        .into_iter()
        .find(|c| c.vocabulary == Some(true) && !c.gpu_recommended)
}

/// The hotword candidate, only once it is verified (UI switch target).
pub fn hotword_recommended(all: &[ModelCaps]) -> Option<&ModelCaps> {
    hotword_candidate(all).filter(|c| c.hotword_verified)
}

/// Whether "auto" language on a model needs the separate detector. Same rule
/// as upstream `language_detection::policy::requires_language_detector`: the
/// model cannot detect by itself and hears more than one language. `canonical`
/// is the caller's language-code canonicaliser (upstream
/// `canonical_language_code`), so both sides compare codes the same way.
pub fn requires_language_detector<F>(detects: bool, languages: &[String], canonical: F) -> bool
where
    F: Fn(&str) -> String,
{
    if detects {
        return false;
    }
    let Some(first) = languages.first() else {
        return false;
    };
    let first = canonical(first);
    languages.iter().skip(1).any(|l| canonical(l) != first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(rank: u32, recommended: bool) -> OverlayEntry {
        OverlayEntry {
            id: format!("model-{rank}"),
            rank,
            recommended,
            gpu_recommended: false,
            vocabulary: false,
            hotword_verified: false,
            language_plan: None,
            attribution: None,
            requires_network: false,
            describes: None,
        }
    }

    #[test]
    fn overlay_rejects_zero_or_two_recommended() {
        let none = Overlay {
            models: vec![entry(1, false), entry(2, false)],
        };
        assert_eq!(none.validate(), Err(OverlayError::RecommendedCount(0)));
        let two = Overlay {
            models: vec![entry(1, true), entry(2, true)],
        };
        assert_eq!(two.validate(), Err(OverlayError::RecommendedCount(2)));
    }

    #[test]
    fn overlay_rejects_duplicates() {
        let mut dup = entry(2, false);
        dup.id = "model-1".into();
        let overlay = Overlay {
            models: vec![entry(1, true), dup],
        };
        assert_eq!(
            overlay.validate(),
            Err(OverlayError::DuplicateId("model-1".into()))
        );
    }

    #[test]
    fn overlay_rejects_unknown_fields() {
        let json = r#"{"models":[{"id":"a","rank":1,"recommended":true,"gpuRecommended":false,"vocabulary":false,"hotwordVerified":false,"typo":1}]}"#;
        assert!(matches!(Overlay::parse(json), Err(OverlayError::Parse(_))));
    }

    #[test]
    fn refine_takes_loaded_values() {
        let caps = ModelCaps::declared("model-1", 30_000, true, &entry(1, true));
        assert_eq!(caps.source, CapSource::Declared);
        assert_eq!(caps.vocabulary, Some(false));
        let loaded = caps.refine(20_000, true);
        assert_eq!(loaded.source, CapSource::Loaded);
        assert_eq!(loaded.max_audio_ms, 20_000);
        assert_eq!(loaded.vocabulary, Some(true));
    }

    #[test]
    fn requires_network_defaults_to_false() {
        let json = r#"{"models":[{"id":"a","rank":1,"recommended":true,"gpuRecommended":false,"vocabulary":false}]}"#;
        let overlay = Overlay::parse(json).unwrap();
        assert!(!overlay.models[0].requires_network);
        let caps = ModelCaps::declared("a", 0, false, &overlay.models[0]);
        assert!(!caps.requires_network);
        assert!(caps.needs_local_artifact());
        assert!(caps.batch);
        assert_eq!(caps.streaming, None);
        assert_eq!(caps.with_streaming(true).streaming, Some(true));
    }

    #[test]
    fn network_entry_needs_no_local_artifact() {
        let json = r#"{"models":[{"id":"a","rank":1,"recommended":true,"gpuRecommended":false,"vocabulary":true,"requiresNetwork":true,"describes":{"name":"A","description":"Remote.","languages":["zh"]}}]}"#;
        let overlay = Overlay::parse(json).unwrap();
        let described = overlay.models[0].describes.as_ref().unwrap();
        assert_eq!(described.max_audio_seconds, None);
        assert!(!described.streaming);
        let caps = ModelCaps::declared("a", 0, false, &overlay.models[0]);
        assert!(caps.requires_network);
        assert!(!caps.needs_local_artifact());
        // Loading refines the limits; it never turns a network entry local.
        assert!(caps.refine(0, true).requires_network);
    }

    /// R4-53①: a network entry describes itself (no upstream model to read
    /// it from); a local entry must not, so the two never mix.
    #[test]
    fn only_network_entries_describe_themselves() {
        let mut remote = entry(1, true);
        remote.requires_network = true;
        let one = |m: OverlayEntry| Overlay { models: vec![m] }.validate();
        assert_eq!(
            one(remote.clone()),
            Err(OverlayError::Description("model-1".into()))
        );
        remote.describes = Some(EntryDescription {
            name: "Remote".into(),
            description: "Remote.".into(),
            languages: vec!["zh".into()],
            max_audio_seconds: None,
            streaming: false,
            translate: false,
            language_detection: false,
        });
        assert_eq!(one(remote.clone()), Ok(()));
        for bad in [f64::NAN, f64::INFINITY, -1.0] {
            let mut broken = remote.clone();
            broken.describes.as_mut().unwrap().max_audio_seconds = Some(bad);
            assert_eq!(
                one(broken),
                Err(OverlayError::Description("model-1".into()))
            );
        }
        remote.requires_network = false;
        assert_eq!(
            one(remote),
            Err(OverlayError::Description("model-1".into()))
        );
    }

    #[test]
    fn unlisted_model_is_local_and_unranked() {
        let caps = ModelCaps::unlisted("custom");
        assert!(caps.needs_local_artifact());
        assert!(!caps.recommended);
        assert_eq!(caps.rank, u32::MAX);
        assert_eq!(caps.vocabulary, None);
        let loaded = caps.refine(10_000, true);
        assert_eq!(loaded.vocabulary, Some(true));
        assert_eq!(loaded.source, CapSource::Loaded);
    }

    #[test]
    fn small_limits_keep_a_positive_target() {
        let caps = ModelCaps::declared("m", 4_000, false, &entry(1, true));
        assert_eq!(caps.max_chunk_ms(), 4_000);
        assert_eq!(caps.target_chunk_ms(), 1_000);
        let tiny = caps.refine(500, false);
        assert_eq!(tiny.target_chunk_ms(), 500);
    }

    #[test]
    fn language_detector_rule() {
        let id = |s: &str| s.to_string();
        let langs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(requires_language_detector(false, &langs(&["zh", "en"]), id));
        assert!(!requires_language_detector(true, &langs(&["zh", "en"]), id));
        assert!(!requires_language_detector(false, &langs(&["zh"]), id));
        assert!(!requires_language_detector(false, &[], id));
    }
}
