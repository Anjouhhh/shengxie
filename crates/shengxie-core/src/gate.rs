//! The "too short to type" gate (plan v4 Task 3). A recording that is too
//! short, or that the VAD heard almost no speech in, ends quietly: nothing is
//! transcribed, pasted or saved, and no error is shown.

/// What one stopped recording measured before any padding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStats {
    /// How much audio the microphone delivered, in ms.
    pub capture_ms: u32,
    /// Frames the VAD classified as speech × frame length, in ms. Only the
    /// detector's own per-frame verdicts count, not the pre-roll or hangover
    /// frames that smoothing keeps around speech.
    pub speech_ms: u32,
}

/// Shortest recording that can produce text.
pub const MIN_CAPTURE_MS: u32 = 300;
/// Least speech a recording must contain to produce text.
pub const MIN_SPEECH_MS: u32 = 200;

/// Whether a recording goes on to transcription. True exactly when it lasted
/// at least [`MIN_CAPTURE_MS`] and held at least [`MIN_SPEECH_MS`] of speech.
pub fn should_emit(s: &CaptureStats) -> bool {
    s.capture_ms >= MIN_CAPTURE_MS && s.speech_ms >= MIN_SPEECH_MS
}

/// `samples` of 16 kHz audio in whole ms, saturating at `u32::MAX`.
pub fn samples_to_ms(samples: u64, sample_rate: u32) -> u32 {
    if sample_rate == 0 {
        return 0;
    }
    u32::try_from(samples.saturating_mul(1000) / u64::from(sample_rate)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(capture_ms: u32, speech_ms: u32) -> CaptureStats {
        CaptureStats {
            capture_ms,
            speech_ms,
        }
    }

    #[test]
    fn gate_boundaries() {
        assert!(!should_emit(&stats(299, 1000)));
        assert!(should_emit(&stats(300, 200)));
        assert!(!should_emit(&stats(300, 199)));
        assert!(!should_emit(&stats(5000, 199)));
        assert!(!should_emit(&stats(0, 0)));
    }

    #[test]
    fn samples_convert_to_whole_ms() {
        assert_eq!(samples_to_ms(16_000, 16_000), 1000);
        assert_eq!(samples_to_ms(4_799, 16_000), 299);
        assert_eq!(samples_to_ms(4_800, 16_000), 300);
        assert_eq!(samples_to_ms(0, 16_000), 0);
        assert_eq!(samples_to_ms(1, 0), 0);
        assert_eq!(samples_to_ms(u64::MAX, 16_000), u32::MAX);
    }
}
