//! Runtime preferences. The provider configuration is the sole source of target and privacy flags.

use super::SpeakTranslateTargets;
use vrc_core::{DesktopEditTranslateMode, SpeakProviderConfig};

pub(super) struct SpeakPolicy {
    config: SpeakProviderConfig,
    pub(super) max_chars: usize,
    pub(super) auto_send: bool,
    pub(super) manual_edit_mode: bool,
    pub(super) edit_translate_mode: DesktopEditTranslateMode,
}

impl SpeakPolicy {
    pub(super) fn new(config: SpeakProviderConfig, max_chars: usize, auto_send: bool) -> Self {
        Self {
            config,
            max_chars: max_chars.max(1),
            auto_send,
            manual_edit_mode: false,
            edit_translate_mode: Default::default(),
        }
    }

    pub(super) fn config(&self) -> &SpeakProviderConfig {
        &self.config
    }

    pub(super) fn targets(&self) -> SpeakTranslateTargets {
        SpeakTranslateTargets::from_config(&self.config)
    }

    pub(super) fn translation_only(&self) -> bool {
        self.config.send_translation_only && self.targets().any()
    }

    pub(super) fn manual_edit_active(&self) -> bool {
        self.manual_edit_mode && !self.auto_send
    }

    /// Return true when the outbox must enforce a newly enabled translation-only policy.
    pub(super) fn change(&mut self, edit: impl FnOnce(&mut SpeakProviderConfig)) -> bool {
        let was_only = self.translation_only();
        edit(&mut self.config);
        !was_only && self.translation_only()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn privacy_requires_both_flags_in_either_order() {
        for first in [true, false] {
            let mut p = SpeakPolicy::new(Default::default(), 0, false);
            assert_eq!(p.max_chars, 1);
            assert!(!p.change(|c| {
                c.translate_en = first;
                c.send_translation_only = !first;
            }));
            assert!(p.change(|c| {
                c.translate_en = true;
                c.send_translation_only = true;
            }));
            assert!(!p.change(|c| c.translate_ja = true));
        }
    }
}
