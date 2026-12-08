//! Model capability tests. Model ids live only in `tests/fixtures/*.json`
//! (S-8); this file refers to models by rank.

use std::collections::HashMap;

use serde::Deserialize;
use shengxie_core::model_caps::{
    default_candidates, hotword_candidate, hotword_recommended, requires_language_detector,
    CapSource, ModelCaps, Overlay,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogCaps {
    max_audio_seconds: f64,
    long_form_strategy: String,
    language_detection: bool,
    languages: Vec<String>,
}

#[derive(Deserialize)]
struct Fixture {
    overlay: serde_json::Value,
    catalog: HashMap<String, CatalogCaps>,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!("fixtures/v1_models.json")).expect("fixture parses")
}

/// Same canonicalisation the app uses for this purpose: the base code.
fn base_code(code: &str) -> String {
    code.split(['-', '_'])
        .next()
        .unwrap_or(code)
        .to_ascii_lowercase()
}

fn caps_from(overlay: &Overlay, catalog: &HashMap<String, CatalogCaps>) -> Vec<ModelCaps> {
    overlay
        .models
        .iter()
        .map(|entry| {
            let c = &catalog[&entry.id];
            ModelCaps::declared(
                &entry.id,
                (c.max_audio_seconds * 1000.0).round() as i64,
                c.long_form_strategy == "soft-window",
                entry,
            )
            .with_language_detector(requires_language_detector(
                c.language_detection,
                &c.languages,
                base_code,
            ))
        })
        .collect()
}

fn ranks(list: &[&ModelCaps]) -> Vec<u32> {
    list.iter().map(|c| c.rank).collect()
}

fn by_rank(all: &[ModelCaps], rank: u32) -> &ModelCaps {
    all.iter().find(|c| c.rank == rank).expect("rank exists")
}

#[test]
fn overlay_fixture_is_valid_and_recommends_one() {
    let fx = fixture();
    let overlay = Overlay::parse(&fx.overlay.to_string()).expect("valid overlay");
    assert_eq!(overlay.models.len(), 3);
    assert_eq!(overlay.models.iter().filter(|m| m.recommended).count(), 1);
}

#[test]
fn default_candidates_and_hotword_recommended() {
    let fx = fixture();
    let mut overlay = Overlay::parse(&fx.overlay.to_string()).unwrap();

    let all = caps_from(&overlay, &fx.catalog);
    assert_eq!(ranks(&default_candidates(&all)), vec![1, 2]);
    assert_eq!(hotword_candidate(&all).map(|c| c.rank), Some(2));
    assert!(all.iter().all(|c| !c.hotword_verified));
    assert_eq!(hotword_recommended(&all).map(|c| c.rank), None);

    // Verify rank 2 → it becomes the hotword recommendation.
    overlay
        .models
        .iter_mut()
        .find(|m| m.rank == 2)
        .unwrap()
        .hotword_verified = true;
    let all = caps_from(&overlay, &fx.catalog);
    assert_eq!(hotword_recommended(&all).map(|c| c.rank), Some(2));

    // Rank 2 now needs a GPU → no CPU hotword candidate at all.
    overlay
        .models
        .iter_mut()
        .find(|m| m.rank == 2)
        .unwrap()
        .gpu_recommended = true;
    let all = caps_from(&overlay, &fx.catalog);
    assert_eq!(hotword_candidate(&all).map(|c| c.rank), None);
    assert_eq!(hotword_recommended(&all).map(|c| c.rank), None);
    assert_eq!(ranks(&default_candidates(&all)), vec![1]);
}

#[test]
fn needs_language_detector_from_catalog_data() {
    // Fixture catalog fields are copied from catalog.json. The src-tauri test
    // `needs_language_detector_uses_upstream_rule` repeats this on the real
    // catalog with upstream's canonicaliser.
    let fx = fixture();
    let overlay = Overlay::parse(&fx.overlay.to_string()).unwrap();
    let all = caps_from(&overlay, &fx.catalog);
    assert!(!by_rank(&all, 1).needs_language_detector);
    assert!(by_rank(&all, 2).needs_language_detector);
    assert!(!by_rank(&all, 3).needs_language_detector);
}

#[test]
fn caps_chunk_limit_values() {
    let fx = fixture();
    let overlay = Overlay::parse(&fx.overlay.to_string()).unwrap();
    let entry = &overlay.models[0];
    const RATE: usize = 16_000;

    let capped = ModelCaps::declared(&entry.id, 30_000, true, entry);
    assert_eq!(capped.max_chunk_samples(RATE), 30 * RATE);
    assert_eq!(capped.target_chunk_samples(RATE), 25 * RATE);

    let unlimited = ModelCaps::declared(&entry.id, 0, false, entry);
    assert_eq!(unlimited.max_chunk_samples(RATE), 40 * RATE);
    assert_eq!(unlimited.target_chunk_samples(RATE), 30 * RATE);

    let long = ModelCaps::declared(&entry.id, 5_218_560, false, entry);
    assert_eq!(long.max_chunk_samples(RATE), 40 * RATE);
    assert_eq!(long.target_chunk_samples(RATE), 30 * RATE);

    // Loaded values win over declared ones.
    let refined = unlimited.refine(30_000, true);
    assert_eq!(refined.source, CapSource::Loaded);
    assert_eq!(refined.max_chunk_samples(RATE), 30 * RATE);
}

#[test]
fn rank1_is_soft_window_with_30s_limit() {
    let fx = fixture();
    let overlay = Overlay::parse(&fx.overlay.to_string()).unwrap();
    let all = caps_from(&overlay, &fx.catalog);
    let first = by_rank(&all, 1);
    assert!(first.recommended);
    assert!(first.soft_window);
    assert_eq!(first.max_audio_ms, 30_000);
    assert_eq!(first.source, CapSource::Declared);
}
