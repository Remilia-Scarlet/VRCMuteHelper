//! 14-bar rolling microphone level ring buffer (`WaveformRing`) with silence-settled dirty gating.

/// Number of vertical bars displayed in the Speak HUD header waveform visualizer.
pub const WAVEFORM_BAR_COUNT: usize = 14;

/// Sliding ring buffer for the 14-bar Speak HUD waveform with silence-settled dirty gating.
#[derive(Debug, Clone)]
pub struct WaveformRing {
    bars: [f32; WAVEFORM_BAR_COUNT],
    settled_silent: bool,
}

impl Default for WaveformRing {
    fn default() -> Self {
        Self {
            bars: [0.0; WAVEFORM_BAR_COUNT],
            settled_silent: true,
        }
    }
}

impl WaveformRing {
    /// Shift in a new normalized input level (`0.0..=1.0`).
    /// Returns `Some(bars)` only when the visual state actually changed (avoids redundant redraws).
    pub fn push_level(&mut self, level: f32) -> Option<[f32; WAVEFORM_BAR_COUNT]> {
        let clamped = level.clamp(0.0, 1.0);
        let effective = if clamped < 0.015 { 0.0 } else { clamped };
        self.bars.copy_within(1.., 0);
        self.bars[WAVEFORM_BAR_COUNT - 1] = effective;

        let all_zero = self.bars.iter().all(|&v| v == 0.0);
        if all_zero {
            if self.settled_silent {
                return None;
            }
            self.settled_silent = true;
            return Some(self.bars);
        }

        self.settled_silent = false;
        Some(self.bars)
    }

    pub fn clear(&mut self) -> Option<[f32; WAVEFORM_BAR_COUNT]> {
        if self.settled_silent {
            return None;
        }
        self.bars = [0.0; WAVEFORM_BAR_COUNT];
        self.settled_silent = true;
        Some(self.bars)
    }
}
