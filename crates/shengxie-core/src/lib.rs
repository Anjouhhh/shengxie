//! Shengxie's pure logic. Nothing here depends on Tauri, the OS or C++, so it
//! builds and tests on any Linux CI runner. Wiring lives in `src-tauri`.

pub mod binding_policy;
pub mod dictation_queue;
pub mod gate;
pub mod hotkey_guard;
pub mod model_caps;
pub mod transcription_backend;
