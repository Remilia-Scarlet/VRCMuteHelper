//! Retry tracking for layered desktop overlay frame uploads.

use anyhow::Result;
use tracing::warn;
use vrc_core::HudKind;

/// Slint consumes its dirty flag before Win32 sees the frame. Keep retrying the
/// latest buffered pixels until the upload succeeds, even without another redraw.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PresentState {
    Clean,
    Forced,
    Retry,
}

impl PresentState {
    pub(super) fn present_if_needed(
        &mut self,
        hud: HudKind,
        redrawn: bool,
        upload: impl FnOnce() -> Result<()>,
    ) {
        if !redrawn && *self == Self::Clean {
            return;
        }
        match upload() {
            Ok(()) => *self = Self::Clean,
            Err(err) => {
                if *self != Self::Retry {
                    warn!(?hud, ?err, "Desktop overlay upload failed; will retry");
                }
                *self = Self::Retry;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn failed_redraw_and_forced_upload_retry_without_another_redraw() {
        for (mut state, redrawn) in [(PresentState::Clean, true), (PresentState::Forced, false)] {
            state.present_if_needed(HudKind::Speak, redrawn, || Err(anyhow!("allocation")));
            assert_eq!(state, PresentState::Retry);
            let mut attempts = 0;
            state.present_if_needed(HudKind::Speak, false, || {
                attempts += 1;
                Err(anyhow!("upload"))
            });
            assert_eq!(attempts, 1);
            assert_eq!(state, PresentState::Retry);
            state.present_if_needed(HudKind::Speak, false, || Ok(()));
            assert_eq!(state, PresentState::Clean);
            state.present_if_needed(HudKind::Speak, false, || panic!("clean frame uploaded"));
        }
    }
}
