//! Shengxie: old-CPU advisory (plan T0, review S1 / decision R4-15).
//!
//! The Windows x64 build ships ggml with `dynamic-backends` and
//! `GGML_CPU_ALL_VARIANTS`, so the CPU backend is picked at runtime per
//! instruction set and inference runs in the worker subprocess. A CPU without
//! AVX2 is therefore slow, not a crash. We only warn the user once; we never
//! block model downloads or model loading because of it.
//!
//! The upstream crash report the research cited (cjpais/Handy#537, "App
//! crashes on CPUs without FMA3/AVX2 support") was filed against Handy 0.6.10
//! (crash logs also from 0.8.3) and closed on 2026-07-03, before v0.10.3.

use std::path::Path;

/// What the CPU check concludes. Advisory only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuSpeed {
    /// AVX2 available (or not an x86 CPU): no notice.
    Normal,
    /// No AVX2: transcription works but is noticeably slower.
    Slow,
}

/// How the model manager must treat a CPU verdict. Every field except the
/// notice is `true` for every verdict: the check never gates models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelPolicy {
    pub allow_download: bool,
    pub allow_load: bool,
    pub show_slow_notice: bool,
}

/// User-facing text of the first-launch notice.
pub const SLOW_CPU_NOTICE: &str = "此 CPU 较旧，转写会明显变慢";

/// Name of the marker file (in the app data dir) that records the notice was shown.
const NOTICE_MARKER: &str = "cpu-slow-notice-shown";

pub fn cpu_check() -> CpuSpeed {
    cpu_check_with(host_has_avx2)
}

/// Same as [`cpu_check`] with the AVX2 probe injected (tests).
pub fn cpu_check_with(has_avx2: impl FnOnce() -> bool) -> CpuSpeed {
    if has_avx2() {
        CpuSpeed::Normal
    } else {
        CpuSpeed::Slow
    }
}

pub fn model_policy(speed: CpuSpeed) -> ModelPolicy {
    ModelPolicy {
        allow_download: true,
        allow_load: true,
        show_slow_notice: speed == CpuSpeed::Slow,
    }
}

/// Whether the first-launch notice should be shown now, given the data dir.
/// Shown once: after it is shown the marker file exists.
pub fn should_show_notice(speed: CpuSpeed, data_dir: &Path) -> bool {
    model_policy(speed).show_slow_notice && !data_dir.join(NOTICE_MARKER).exists()
}

pub fn mark_notice_shown(data_dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(data_dir.join(NOTICE_MARKER), b"")
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn host_has_avx2() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
fn host_has_avx2() -> bool {
    // Not an x86 CPU: AVX2 is meaningless, never warn.
    true
}

/// Show the one-time "old CPU" notice if needed. Never blocks startup and
/// never touches the model manager.
#[cfg(target_os = "windows")]
pub fn notify_if_slow_cpu(app: &tauri::AppHandle) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

    let speed = cpu_check();
    if speed == CpuSpeed::Slow {
        log::warn!("CPU has no AVX2; transcription will be slower (models stay enabled)");
    }
    let data_dir = match crate::portable::app_data_dir(app) {
        Ok(dir) => dir,
        Err(e) => {
            log::warn!("CPU notice: cannot resolve app data dir: {e}");
            return;
        }
    };
    if !should_show_notice(speed, &data_dir) {
        return;
    }
    app.dialog()
        .message(SLOW_CPU_NOTICE)
        .title("声写")
        .kind(MessageDialogKind::Warning)
        .show(|_| {});
    if let Err(e) = mark_notice_shown(&data_dir) {
        log::warn!("CPU notice: cannot write marker: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_avx2_is_slow() {
        assert_eq!(cpu_check_with(|| false), CpuSpeed::Slow);
        assert_eq!(cpu_check_with(|| true), CpuSpeed::Normal);
    }

    #[test]
    fn slow_cpu_never_blocks_models() {
        for speed in [CpuSpeed::Slow, CpuSpeed::Normal] {
            let policy = model_policy(speed);
            assert!(policy.allow_download, "{speed:?} must not block downloads");
            assert!(policy.allow_load, "{speed:?} must not block loading");
        }
        assert!(model_policy(CpuSpeed::Slow).show_slow_notice);
        assert!(!model_policy(CpuSpeed::Normal).show_slow_notice);
    }

    #[test]
    fn notice_shown_once() {
        let dir = std::env::temp_dir().join(format!(
            "shengxie-cpu-notice-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(should_show_notice(CpuSpeed::Slow, &dir));
        assert!(!should_show_notice(CpuSpeed::Normal, &dir));
        mark_notice_shown(&dir).unwrap();
        assert!(!should_show_notice(CpuSpeed::Slow, &dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_probe_runs() {
        // Smoke: the real probe must not panic on the CI host.
        let _ = cpu_check();
    }
}
