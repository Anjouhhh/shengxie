//! The bundled, offline model catalog.
//!
//! `catalog.json` is a verbatim copy of the `@handy-computer/models` package's
//! catalog (the version pinned in `package.json`; `bun run check:catalog`
//! keeps the two identical). It lists every model transcribe.cpp publishes,
//! with pinned revisions, per-quant hashes and benchmark results, and marks
//! the curated subset. It is compiled into the binary so Handy ships a
//! complete model list with zero network access.
//!
//! Shengxie offers the models in its overlay at the package's default quant.
//!
//! Each entry is normalised into a [`ModelDescriptor`] — the same source-agnostic
//! shape every other producer (HF discovery, on-disk scans, the legacy table)
//! yields — so the catalog is "just another producer". Its explicit capabilities
//! become a [`CapabilityProbe`] with confident `Some(..)` values; the runtime
//! `GgufHeaderProber` is the same shape with `None` where a header omits a key,
//! which is why the two are interchangeable (the catalog is a baked probe).

use std::collections::{BTreeSet, HashMap, HashSet};

use once_cell::sync::Lazy;
use serde::Deserialize;
use shengxie_core::model_caps::{EntryDescription, ModelCaps, Overlay, OverlayEntry};

use crate::managers::model::{default_quant_file, ModelDescriptor, ModelSource, QuantFile};
use crate::managers::model_capabilities::{CapabilityProbe, Compatibility};

/// Catalog schema this loader understands. The package bumps it on any
/// breaking change; additive fields are ignored.
const SCHEMA: u32 = 2;

/// Base URLs tried in order when the Hugging Face download fails. The full
/// file URL is `{mirror}/{repo_id}/{revision}/{filename}` — the same three
/// values that form the HF resolve URL, so a mirror is a plain static host.
/// `scripts/mirror_models.py` populates it from this catalog.
const MIRRORS: &[&str] = &["https://blob.handy.computer"];

static OVERLAY: Lazy<Overlay> = Lazy::new(|| {
    Overlay::parse(include_str!("shengxie.json")).expect("bundled Shengxie overlay is valid")
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogRoot {
    schema: u32,
    /// The transcribe.cpp release the catalog was built from.
    #[cfg_attr(not(test), allow(dead_code))]
    transcribe_cpp: String,
    models: Vec<CatalogModel>,
    /// Catalog id of the spoken-language detector for transcription models
    /// without their own language detection.
    #[serde(default)]
    language_detector: Option<String>,
    /// Benchmark results keyed by catalog id.
    #[serde(default)]
    results: HashMap<String, ModelResults>,
}

/// One model as written in `catalog.json`. Only the fields Handy needs are
/// declared; serde ignores the rest (license, parameters, …).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogModel {
    /// Stable package id: the HF repo name without `-gguf`.
    id: String,
    name: String,
    /// Editorial copy; empty for models that aren't curated.
    description: String,
    /// HF repo id, e.g. `handy-computer/whisper-small-gguf`.
    repository: String,
    /// Commit the files and hashes are pinned to. Both HF acquisition and
    /// mirror keys use it, so downloaded bytes provably match the hashes.
    revision: String,
    /// The loader architecture (`general.architecture`).
    family: String,
    languages: Vec<String>,
    capabilities: CatalogCaps,
    max_audio_seconds: Option<f64>,
    long_form_strategy: Option<String>,
    /// Key of the default file in `files`.
    quant: String,
    /// `asr`, `langid`, `vad` or `diarize`; only `asr` models transcribe.
    role: String,
    /// Oldest transcribe.cpp release that can load these files.
    #[cfg_attr(not(test), allow(dead_code))]
    min_engine: Option<String>,
    /// Every published file, keyed by quant.
    files: HashMap<String, CatalogFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogCaps {
    streaming: bool,
    translate: bool,
    language_detection: bool,
    #[serde(default)]
    timestamps: bool,
}

#[derive(Deserialize)]
struct CatalogFile {
    filename: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize, Default)]
struct ModelResults {
    /// Error percent per language identity, measured at the default quant.
    #[serde(default)]
    accuracy: HashMap<String, AccuracyCell>,
    #[serde(default)]
    performance: Performance,
}

#[derive(Deserialize)]
struct AccuracyCell {
    error: f64,
}

#[derive(Deserialize, Default)]
struct Performance {
    /// Real-time factor on the benchmark GPU (Vulkan).
    accelerated: Option<f64>,
    cpu: Option<f64>,
}

impl CatalogModel {
    fn default_file(&self) -> Option<&CatalogFile> {
        self.files.get(&self.quant)
    }

    /// Handy uses a flat models directory for mirror downloads, so only
    /// transcription models with root-level default files can be offered.
    /// Must match `offered_models` in `scripts/mirror_models.py`.
    fn is_offered(&self) -> bool {
        self.role == "asr"
            && self
                .default_file()
                .is_some_and(|file| !file.filename.contains('/'))
    }

    /// Files ordered largest first, so the list reads F32 → Q4 like the HF repo.
    fn quant_files(&self) -> Vec<QuantFile> {
        let mut files: Vec<QuantFile> = self
            .files
            .iter()
            .map(|(quant, file)| QuantFile {
                filename: file.filename.clone(),
                quant: quant.clone(),
                size_bytes: file.size,
            })
            .collect();
        files.sort_by_key(|f| std::cmp::Reverse(f.size_bytes));
        files
    }
}

// ───────────────────────── scores ─────────────────────────
// The list's 0–100 bars, from the package's benchmarks with the formulas the
// previous generator used.

/// speed = 100·(1 − e^(−rtf/8)), growing toward 100.
const SPEED_SCALE: f64 = 8.0;
/// accuracy = 100·e^(−error/15), decaying from 100.
const ACCURACY_SCALE: f64 = 15.0;
/// No benchmark speed (too heavy to measure): assume slow.
const SPEED_FLOOR: f64 = 10.0;

fn speed_score(results: Option<&ModelResults>) -> f32 {
    let rtf = results.and_then(|r| r.performance.accelerated.or(r.performance.cpu));
    let score = match rtf {
        Some(rtf) if rtf > 0.0 => 100.0 * (1.0 - (-rtf / SPEED_SCALE).exp()),
        _ => SPEED_FLOOR,
    };
    score.round() as f32
}

/// Accuracy on English when measured, else on the model's first language.
fn accuracy_score(model: &CatalogModel, results: Option<&ModelResults>) -> f32 {
    let Some(results) = results else {
        return 0.0;
    };
    let headline = std::iter::once("en".to_string())
        .chain(model.languages.first().map(|l| language_identity(l)))
        .find_map(|language| results.accuracy.get(&language));
    headline
        .map(|cell| (100.0 * (-cell.error / ACCURACY_SCALE).exp()).round() as f32)
        .unwrap_or(0.0)
}

/// The package's language identity (its `languageIdentity`): base code, with
/// the aliases its benchmark keys use.
pub(crate) fn language_identity(language: &str) -> String {
    crate::managers::model::canonical_language_code(&language.to_ascii_lowercase()).to_string()
}

// ───────────────────────── descriptions ─────────────────────────

/// A factual one-liner for models the package has no editorial copy for.
fn generated_description(model: &CatalogModel) -> String {
    let mut features = Vec::new();
    if model.capabilities.translate {
        features.push("translation");
    }
    if model.capabilities.language_detection {
        features.push("auto language detection");
    }
    if model.capabilities.streaming {
        features.push("streaming");
    }
    if model.capabilities.timestamps {
        features.push("timestamps");
    }

    let languages: BTreeSet<String> = model
        .languages
        .iter()
        .map(|l| language_identity(l))
        .collect();
    let base = if languages.len() > 1 {
        format!("{}-language speech-to-text", languages.len())
    } else {
        let name = match languages.iter().next().map(String::as_str) {
            None | Some("en") => "English",
            Some("ar") => "Arabic",
            Some("ja") => "Japanese",
            Some("ko") => "Korean",
            Some("ru") => "Russian",
            Some("uk") => "Ukrainian",
            Some("vi") => "Vietnamese",
            Some("zh") => "Chinese",
            Some(other) => other,
        };
        format!("{name} speech-to-text")
    };

    if features.is_empty() {
        format!("{base}.")
    } else {
        format!("{base} with {}.", features.join(", "))
    }
}

impl CatalogModel {
    fn descriptor(&self, entry: &OverlayEntry) -> ModelDescriptor {
        let m = self;
        // The default download file. Its name is folded into the id so a catalog
        // entry collides (dedups) with the very same file later discovered in
        // the HF cache — both compute `"{repo_id}/{filename}"`.
        let files = m.quant_files();
        let default_filename = default_quant_file(&files, Some(&m.quant))
            .map(|f| f.filename.clone())
            .unwrap_or_default();
        let results = ROOT.results.get(&m.id);

        ModelDescriptor {
            id: format!("{}/{}", m.repository, default_filename),
            source: ModelSource::HuggingFace {
                repo_id: m.repository.clone(),
                // Acquire at the pin: `resolve/<sha>` is immutable (CDN-friendly)
                // and guarantees the bytes match the catalog's hashes.
                revision: m.revision.clone(),
            },
            name: m.name.clone(),
            description: if m.description.is_empty() {
                generated_description(m)
            } else {
                m.description.clone()
            },
            caps: CapabilityProbe {
                verdict: Compatibility::Compatible, // published by transcribe.cpp
                display_name: None,
                architecture: Some(m.family.clone()),
                variant: None,
                languages: Some(m.languages.clone()),
                supports_streaming: Some(m.capabilities.streaming),
                supports_translation: Some(m.capabilities.translate),
                supports_language_detect: Some(m.capabilities.language_detection),
            },
            files,
            default_quant: Some(m.quant.clone()),
            // ModelInfo / the UI bars use 0.0–1.0.
            speed_score: speed_score(results) / 100.0,
            accuracy_score: accuracy_score(m, results) / 100.0,
            recommended_rank: Some(entry.rank),
            recommended: entry.recommended,
        }
    }
}

/// The raw parsed catalog. Kept alive (not consumed) so data that deliberately
/// stays out of [`ModelDescriptor`] (mirrors, results) can
/// be looked up separately.
static ROOT: Lazy<CatalogRoot> = Lazy::new(|| {
    let root: CatalogRoot = serde_json::from_str(include_str!("catalog.json"))
        .expect("bundled catalog.json is valid JSON matching the catalog schema");
    assert_eq!(
        root.schema, SCHEMA,
        "bundled catalog.json has an unsupported schema"
    );
    root
});

/// Transcription models: the only role Handy can load. Language ID, VAD and
/// diarization models are published alongside them but produce no text.
fn transcription_models() -> impl Iterator<Item = &'static CatalogModel> {
    ROOT.models.iter().filter(|m| m.role == "asr")
}

/// Every language a transcription model in the catalog hears, as identities:
/// the languages the frontend's picker offers (its `LANGUAGES`).
static LANGUAGES: Lazy<HashSet<String>> = Lazy::new(|| {
    transcription_models()
        .flat_map(|m| m.languages.iter().map(|l| language_identity(l)))
        .collect()
});

/// Whether the picker offers this language identity.
pub fn offers_language(identity: &str) -> bool {
    LANGUAGES.contains(identity)
}

/// One row per overlay entry. A local entry names a downloadable ASR model in
/// the bundled upstream catalog, which describes it. A network entry (R4-53;
/// none in V1) has no such model and carries its own description, so adding
/// one changes only the overlay. Callers decide whether a download is needed
/// only through `ModelCaps::needs_local_artifact`.
fn build_catalog(overlay: &Overlay) -> Result<Vec<(ModelDescriptor, ModelCaps)>, String> {
    let mut rows = Vec::with_capacity(overlay.models.len());
    for entry in &overlay.models {
        rows.push(match &entry.describes {
            Some(described) => described_row(entry, described),
            None => upstream_row(entry)?,
        });
    }
    rows.sort_by_key(|(_, caps)| caps.rank);
    Ok(rows)
}

/// A row from the upstream catalog model the entry names.
fn upstream_row(entry: &OverlayEntry) -> Result<(ModelDescriptor, ModelCaps), String> {
    let model = transcription_models()
        .find(|m| m.id == entry.id && m.is_offered())
        .ok_or_else(|| {
            format!(
                "{}: overlay entry does not identify an offered ASR model",
                entry.id
            )
        })?;
    let descriptor = model.descriptor(entry);
    let caps = declared_row_caps(
        entry,
        &model.languages,
        model.capabilities.language_detection,
        model.capabilities.streaming,
        model.max_audio_seconds,
        model.long_form_strategy.as_deref() == Some("soft-window"),
    );
    Ok((descriptor, caps))
}

/// A row from the entry's own description: no artifact, nothing to download.
fn described_row(entry: &OverlayEntry, d: &EntryDescription) -> (ModelDescriptor, ModelCaps) {
    let descriptor = ModelDescriptor {
        id: entry.id.clone(),
        source: ModelSource::Local,
        name: d.name.clone(),
        description: d.description.clone(),
        caps: CapabilityProbe {
            verdict: Compatibility::Unknown,
            display_name: Some(d.name.clone()),
            architecture: None,
            variant: None,
            languages: Some(d.languages.clone()),
            supports_streaming: Some(d.streaming),
            supports_translation: Some(d.translate),
            supports_language_detect: Some(d.language_detection),
        },
        files: Vec::new(),
        default_quant: None,
        speed_score: 0.0,
        accuracy_score: 0.0,
        recommended_rank: Some(entry.rank),
        recommended: entry.recommended,
    };
    let caps = declared_row_caps(
        entry,
        &d.languages,
        d.language_detection,
        d.streaming,
        d.max_audio_seconds,
        false,
    );
    (descriptor, caps)
}

/// Declared capabilities for a row, the same rule whoever describes it.
fn declared_row_caps(
    entry: &OverlayEntry,
    languages: &[String],
    detects: bool,
    streaming: bool,
    max_audio_seconds: Option<f64>,
    soft_window: bool,
) -> ModelCaps {
    let detector = crate::language_detection::policy::requires_language_detector(
        &crate::language_detection::policy::ModelLanguages {
            languages,
            detects,
            streaming,
        },
    );
    ModelCaps::declared(
        &entry.id,
        (max_audio_seconds.unwrap_or_default() * 1000.0).round() as i64,
        soft_window,
        entry,
    )
    .with_language_detector(detector)
    .with_streaming(streaming)
}

/// The overlay a network entry would join, plus that entry: an id no
/// upstream catalog model has, described by the entry itself. Test data
/// only; V1 ships no such entry and no network code.
#[cfg(test)]
fn overlay_with_network_entry() -> Overlay {
    let entry: OverlayEntry = serde_json::from_str(
        r#"{"id":"test-network-stub","rank":99,"recommended":false,"gpuRecommended":false,"vocabulary":true,"requiresNetwork":true,"describes":{"name":"Network stub","description":"Test only.","languages":["zh","en"],"maxAudioSeconds":120,"languageDetection":true}}"#,
    )
    .unwrap();
    let mut overlay = OVERLAY.clone();
    overlay.models.push(entry);
    overlay.validate().unwrap();
    overlay
}

/// The declared capabilities of that test network entry, built exactly as
/// a bundled row is.
#[cfg(test)]
pub(crate) fn network_entry_caps() -> ModelCaps {
    build_catalog(&overlay_with_network_entry())
        .expect("the test overlay builds")
        .into_iter()
        .map(|(_, caps)| caps)
        .find(|caps| caps.requires_network)
        .expect("the test overlay has a network entry")
}

static CATALOG_ROWS: Lazy<Vec<(ModelDescriptor, ModelCaps)>> =
    Lazy::new(|| build_catalog(&OVERLAY).expect("bundled overlay only lists offered ASR models"));

/// Every model in the Shengxie overlay, normalised into registry descriptors.
pub static CATALOG: Lazy<Vec<ModelDescriptor>> = Lazy::new(|| {
    CATALOG_ROWS
        .iter()
        .map(|(descriptor, _)| descriptor.clone())
        .collect()
});

/// The offered (default quant) registry ID; catalog short IDs are not
/// accepted for operations on the registry.
pub fn is_offered(id: &str) -> bool {
    CATALOG_ROWS.iter().any(|(desc, _)| desc.id == id)
}

/// Resolve the default artifact's registry ID or the short overlay ID.
pub fn declared_caps(id: &str) -> Option<&'static ModelCaps> {
    CATALOG_ROWS
        .iter()
        .find(|(desc, caps)| desc.id == id || caps.id == id)
        .map(|(_, caps)| caps)
}

/// Whether `id` runs on a network backend and so has no artifact to
/// download (R4-53). False for every V1 model and for unlisted models.
pub fn requires_network(id: &str) -> bool {
    declared_caps(id).is_some_and(|caps| caps.requires_network)
}

/// The spoken-language detector the catalog names (`languageDetector`): the
/// Q8_0 file Shengxie fetches, and the labels it can
/// tell apart.
pub struct LanguageDetectorFile {
    pub repo_id: String,
    pub revision: String,
    pub filename: String,
    pub size_bytes: u64,
    sha256: String,
    /// The detector's own codes (`iw`, `jw`, `tl`, `no` included).
    pub labels: Vec<String>,
}

pub static LANGUAGE_DETECTOR: Lazy<Option<LanguageDetectorFile>> = Lazy::new(|| {
    let id = ROOT.language_detector.as_deref()?;
    let model = ROOT
        .models
        .iter()
        .find(|m| m.id == id && m.role == "langid")?;
    let file = model.files.get("Q8_0")?;
    Some(LanguageDetectorFile {
        repo_id: model.repository.clone(),
        revision: model.revision.clone(),
        filename: file.filename.clone(),
        size_bytes: file.size,
        sha256: file.sha256.clone(),
        labels: model.languages.clone(),
    })
});

/// A mirror copy of a catalog model's file, with the expected content hash for
/// end-to-end verification. Mirrors are untrusted bit-pipes: the sha256 here
/// (from the catalog compiled into the binary) is the trust anchor.
pub struct MirrorFile {
    pub url: String,
    pub sha256: String,
    /// Catalog size — drives progress totals and resume sanity checks.
    pub size_bytes: u64,
}

/// Ordered mirror URLs for an offered catalog model's file — any listed quant,
/// not just the default — or empty when the model isn't offered from the
/// catalog. `model_id` is the registry id (`"{repo_id}/{filename}"`). (The
/// mirror only hosts default quants; a miss there just 404s and the caller
/// reports it, so listing every quant here costs nothing.)
pub fn mirror_fallbacks(model_id: &str) -> Vec<MirrorFile> {
    let Some((m, file)) = transcription_models()
        .filter(|m| m.is_offered())
        .find_map(|m| {
            m.files
                .values()
                .find(|f| format!("{}/{}", m.repository, f.filename) == model_id)
                .map(|f| (m, f))
        })
    else {
        return Vec::new();
    };
    mirror_files(
        &m.repository,
        &m.revision,
        &file.filename,
        &file.sha256,
        file.size,
    )
}

/// Ordered mirror URLs for the language detector's file.
pub fn language_detector_mirrors() -> Vec<MirrorFile> {
    LANGUAGE_DETECTOR.as_ref().map_or_else(Vec::new, |d| {
        mirror_files(
            &d.repo_id,
            &d.revision,
            &d.filename,
            &d.sha256,
            d.size_bytes,
        )
    })
}

fn mirror_files(
    repository: &str,
    revision: &str,
    filename: &str,
    sha256: &str,
    size_bytes: u64,
) -> Vec<MirrorFile> {
    MIRRORS
        .iter()
        .map(|base| MirrorFile {
            url: format!(
                "{}/{}/{}/{}",
                base.trim_end_matches('/'),
                repository,
                revision,
                filename
            ),
            sha256: sha256.to_string(),
            size_bytes,
        })
        .collect()
}

/// The catalog descriptor + specific `files[]` entry owning `filename`,
/// matched across every listed quant (not just the default) of every offered
/// transcription model. `repo_id`, when given, must also match — the HF-cache
/// scan uses it to keep a foreign repo that happens to reuse a catalog
/// filename from masquerading as ours.
pub fn file_in_catalog(
    filename: &str,
    repo_id: Option<&str>,
) -> Option<(&'static ModelDescriptor, &'static QuantFile)> {
    let catalog: &'static Vec<ModelDescriptor> = Lazy::force(&CATALOG);
    catalog.iter().find_map(|d| {
        if let Some(repo) = repo_id {
            match &d.source {
                ModelSource::HuggingFace { repo_id: r, .. } if r == repo => {}
                _ => return None,
            }
        }
        d.files
            .iter()
            .find(|f| f.filename == filename)
            .map(|f| (d, f))
    })
}

/// Editorial recommended rank keyed by descriptor id (the same id the model
/// registry uses). Built once from the catalog.
static RANK_BY_ID: Lazy<HashMap<String, u32>> = Lazy::new(|| {
    CATALOG
        .iter()
        .filter_map(|d| d.recommended_rank.map(|r| (d.id.clone(), r)))
        .collect()
});

/// Recommended rank for a model id (lower = higher priority). Returns
/// `u32::MAX` for unranked/unknown ids so they sort last in an ascending sort.
pub fn rank_of(model_id: &str) -> u32 {
    RANK_BY_ID.get(model_id).copied().unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managers::model_capabilities::KNOWN_ARCHES;

    #[test]
    fn catalog_parses_and_offers_models() {
        assert!(!CATALOG.is_empty(), "bundled catalog should offer models");
    }

    #[test]
    fn ids_are_unique() {
        let mut ids: Vec<&str> = CATALOG.iter().map(|d| d.id.as_str()).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(before, ids.len(), "catalog descriptor ids must be unique");
    }

    #[test]
    fn names_a_language_detector() {
        let detector = LANGUAGE_DETECTOR
            .as_ref()
            .expect("catalog names a language detector");
        assert!(detector.filename.ends_with(".gguf"));
        assert!(detector.labels.iter().any(|l| l == "en"));
        assert!(detector.labels.iter().any(|l| l == "iw"));
    }

    #[test]
    fn only_transcription_models_are_loaded() {
        // Language ID (ecapa_tdnn), VAD (silero_vad) and diarization
        // (sortformer) models are published but produce no transcription text.
        for arch in ["ecapa_tdnn", "silero_vad", "sortformer"] {
            assert!(
                CATALOG
                    .iter()
                    .all(|d| d.caps.architecture.as_deref() != Some(arch)),
                "{arch} must not be in the transcription catalog"
            );
        }
    }

    #[test]
    fn allowlisted_models_are_offered_at_the_package_default() {
        for m in transcription_models().filter(|m| OVERLAY.contains(&m.id)) {
            let id = format!("{}/{}", m.repository, m.default_file().unwrap().filename);
            let desc = CATALOG
                .iter()
                .find(|d| d.id == id)
                .expect("ASR model is offered");
            assert_eq!(desc.default_quant.as_deref(), Some(m.quant.as_str()));
            assert_eq!(m.quant, "Q8_0");
        }
    }

    #[test]
    fn scores_are_normalised_0_to_1() {
        for d in CATALOG.iter() {
            assert!((0.0..=1.0).contains(&d.speed_score), "{} speed", d.id);
            assert!((0.0..=1.0).contains(&d.accuracy_score), "{} acc", d.id);
        }
    }

    #[test]
    fn every_description_is_filled() {
        for d in CATALOG.iter() {
            assert!(!d.description.is_empty(), "{}: empty description", d.id);
        }
    }

    #[test]
    fn catalog_only_allowlisted_models() {
        let actual: BTreeSet<_> = CATALOG_ROWS
            .iter()
            .map(|(_, caps)| caps.id.as_str())
            .collect();
        let expected: BTreeSet<_> = OVERLAY
            .models
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(CATALOG.iter().filter(|d| d.recommended).count(), 1);
    }

    #[test]
    fn bundled_models_have_license_and_credit() {
        for entry in &OVERLAY.models {
            let data = entry.attribution.as_ref().expect("model needs attribution");
            assert!(!data.license.trim().is_empty());
            assert!(!data.credit.trim().is_empty());
        }
    }

    #[test]
    fn adding_model_needs_only_overlay() {
        #[derive(Deserialize)]
        struct Extra {
            model: OverlayEntry,
        }
        let fixture: Extra = serde_json::from_str(include_str!(
            "../../../crates/shengxie-core/tests/fixtures/add_model.json"
        ))
        .unwrap();
        let entry = fixture.model;
        assert!(!OVERLAY.contains(&entry.id));
        let m = transcription_models().find(|m| m.id == entry.id).unwrap();
        let mut overlay = OVERLAY.clone();
        overlay.models.push(entry.clone());
        overlay.validate().unwrap();
        let rows = build_catalog(&overlay).unwrap();
        assert_eq!(rows.len(), OVERLAY.models.len() + 1);
        let (desc, caps) = rows.iter().find(|(_, c)| c.id == entry.id).unwrap();
        assert_eq!(desc.name, m.name);
        assert_eq!(caps.rank, entry.rank);
        assert_eq!(
            caps.max_audio_ms,
            (m.max_audio_seconds.unwrap_or_default() * 1000.0).round() as i64
        );
        assert_eq!(caps.vocabulary, Some(entry.vocabulary));
    }

    /// R4-53① (B2): a network entry needs only the overlay. It is not looked
    /// up in the upstream catalog, has nothing to download, and keeps the
    /// same capability rules as a local entry.
    #[test]
    fn network_entry_needs_only_overlay() {
        let overlay = overlay_with_network_entry();
        assert!(!transcription_models().any(|m| m.id == "test-network-stub"));
        let rows = build_catalog(&overlay).unwrap();
        assert_eq!(rows.len(), OVERLAY.models.len() + 1);
        let (desc, caps) = rows
            .iter()
            .find(|(_, c)| c.id == "test-network-stub")
            .unwrap();
        assert_eq!(desc.id, "test-network-stub");
        assert_eq!(desc.name, "Network stub");
        assert!(desc.files.is_empty());
        assert!(matches!(desc.source, ModelSource::Local));
        assert!(caps.requires_network);
        assert!(!caps.needs_local_artifact());
        assert_eq!(caps.max_audio_ms, 120_000);
        assert_eq!(caps.vocabulary, Some(true));
        assert_eq!(caps.streaming, Some(false));
        assert!(!caps.needs_language_detector, "it detects by itself");
        // The bundled rows are unchanged by the addition.
        for (bundled, (_, caps)) in CATALOG_ROWS.iter().zip(rows.iter()) {
            assert_eq!(&bundled.1, caps);
        }
    }

    /// V1 ships the three-model allowlist and no network entry (R3-21,
    /// R4-13, A6 offline proof unchanged).
    #[test]
    fn bundled_overlay_is_offline() {
        assert_eq!(OVERLAY.models.len(), 3);
        assert_eq!(CATALOG.len(), 3);
        for entry in &OVERLAY.models {
            assert!(!entry.requires_network, "{}", entry.id);
            assert!(entry.describes.is_none(), "{}", entry.id);
        }
        for (_, caps) in CATALOG_ROWS.iter() {
            assert!(!caps.requires_network, "{}", caps.id);
            assert!(caps.needs_local_artifact(), "{}", caps.id);
        }
    }

    #[test]
    fn needs_language_detector_uses_upstream_rule() {
        let needs = |rank| {
            CATALOG_ROWS
                .iter()
                .find(|(_, c)| c.rank == rank)
                .unwrap()
                .1
                .needs_language_detector
        };
        assert!(!needs(1));
        assert!(needs(2));
        assert!(!needs(3));
    }

    #[test]
    fn every_offered_model_has_mirror_fallbacks_with_hashes() {
        // The mirror fallback is the safety net for HF outages and blocked
        // networks; an offered entry without one silently loses that net.
        // A network entry (R4-53) has no artifact and so no mirror.
        for (d, _) in CATALOG_ROWS
            .iter()
            .filter(|(_, caps)| caps.needs_local_artifact())
        {
            let mirrors = mirror_fallbacks(&d.id);
            assert!(!mirrors.is_empty(), "{}: no mirror fallbacks", d.id);
            for m in &mirrors {
                assert_eq!(m.sha256.len(), 64, "{}: mirror entry lacks a sha256", d.id);
                assert!(m.size_bytes > 0, "{}: mirror entry lacks a size", d.id);
                assert!(m.url.starts_with("https://"), "{}: bad url {}", d.id, m.url);
            }
        }
    }

    #[test]
    fn catalog_matches_the_engine_handy_ships() {
        // Every model must be loadable by the transcribe-cpp crate we link.
        let cargo = include_str!("../../Cargo.toml");
        let engine = cargo
            .lines()
            .find_map(|line| {
                line.strip_prefix("transcribe-cpp = { version = \"")
                    .and_then(|rest| rest.split('"').next())
            })
            .expect("Cargo.toml pins a transcribe-cpp version");
        let parse = |v: &str| -> Vec<u32> {
            v.trim_start_matches('v')
                .split(['.', '-', '+'])
                .take(3)
                .map(|p| p.parse().unwrap_or(0))
                .collect()
        };
        assert!(
            parse(&ROOT.transcribe_cpp) <= parse(engine),
            "catalog built for transcribe.cpp {} but Handy links {}",
            ROOT.transcribe_cpp,
            engine
        );
        for m in transcription_models() {
            if let Some(min) = &m.min_engine {
                assert!(
                    parse(min) <= parse(engine),
                    "{} needs transcribe.cpp {min}, Handy links {engine}",
                    m.id
                );
            }
        }
    }

    #[test]
    fn catalog_architectures_are_known_to_capability_probe() {
        let missing: BTreeSet<&str> = CATALOG
            .iter()
            .filter_map(|d| d.caps.architecture.as_deref())
            .filter(|arch| !KNOWN_ARCHES.contains(arch))
            .collect();

        assert!(
            missing.is_empty(),
            "catalog architecture(s) missing from KNOWN_ARCHES: {:?}",
            missing
        );
    }

    #[test]
    fn generated_descriptions_read_naturally() {
        let gigaam = transcription_models()
            .find(|m| m.id == "gigaam-v3-ctc")
            .unwrap();
        assert!(generated_description(gigaam).starts_with("Russian speech-to-text"));
        let whisper = transcription_models()
            .find(|m| m.id == "whisper-tiny")
            .unwrap();
        assert!(generated_description(whisper).contains("-language speech-to-text with"));
    }
}
