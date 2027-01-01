//! Speak-side translation target selection, manual preview formatting, and re-exports of
//! shared bubble-pool formatting helpers from [`crate::chatbox_pool`].

use vrc_core::SpeakProviderConfig;

#[cfg(test)]
pub use crate::chatbox_pool::{CHATBOX_RETENTION as CHATBOX_PREV_RETENTION, ChatboxHistoryMerger};
pub use crate::chatbox_pool::{
    ChatboxUtterance, fit_single_utterance, format_grouped_orig_only,
    format_grouped_translations_only, format_grouped_utterances, truncate_chars,
};

/// Which target languages are enabled on the Speak HUD (`翻译：[ ]英语 [ ]日语 [ ]韩语`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpeakTranslateTargets {
    pub en: bool,
    pub ja: bool,
    pub ko: bool,
}

impl SpeakTranslateTargets {
    pub fn from_config(cfg: &SpeakProviderConfig) -> Self {
        Self {
            en: cfg.translate_en,
            ja: cfg.translate_ja,
            ko: cfg.translate_ko,
        }
    }

    pub fn enabled_codes(&self) -> Vec<&'static str> {
        let mut out = Vec::with_capacity(3);
        if self.en {
            out.push("en");
        }
        if self.ja {
            out.push("ja");
        }
        if self.ko {
            out.push("ko");
        }
        out
    }

    pub fn any(&self) -> bool {
        self.en || self.ja || self.ko
    }
}

pub(super) fn missing_codes_for(
    u: &ChatboxUtterance,
    targets: SpeakTranslateTargets,
) -> Vec<&'static str> {
    u.missing_codes_in(targets.enabled_codes())
}

#[derive(Debug, Clone)]
pub(super) struct PreviewUtterance {
    pub(super) id: super::preview::UtteranceId,
    pub(super) orig: String,
    pub(super) translations: Vec<(&'static str, String)>,
}

impl PreviewUtterance {
    pub(super) fn ordered_translations(
        &self,
        targets: SpeakTranslateTargets,
    ) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for code in targets.enabled_codes() {
            if let Some((_, text)) = self.translations.iter().find(|(c, _)| *c == code) {
                let t = text.trim();
                if !t.is_empty() {
                    out.push((code, t.to_string()));
                }
            }
        }
        out
    }

    pub(super) fn missing_codes(&self, targets: SpeakTranslateTargets) -> Vec<&'static str> {
        targets
            .enabled_codes()
            .into_iter()
            .filter(|code| !self.translations.iter().any(|(c, _)| c == code))
            .collect()
    }
}

/// Select the visible suffix before fitting the final packet. Keep the original source intact
/// for translation, even if the last sentence alone exceeds the Chatbox limit.
pub(super) fn visible_draft(
    utterances: &[PreviewUtterance],
    active_partial: &str,
    targets: SpeakTranslateTargets,
    max_chars: usize,
    translation_only: bool,
) -> Vec<ChatboxUtterance> {
    let mut group: Vec<_> = utterances
        .iter()
        .map(|u| ChatboxUtterance::new(&u.orig, &u.ordered_translations(targets)))
        .collect();
    let tail = active_partial.trim();
    if !tail.is_empty() {
        group.push(ChatboxUtterance::new(tail, &[]));
    }
    let first = suffix_start(&group, max_chars, translation_only);
    group.drain(..first);
    group
}

fn suffix_start(group: &[ChatboxUtterance], max_chars: usize, translation_only: bool) -> usize {
    let mut used = 0;
    for (index, item) in group.iter().enumerate().rev() {
        let lines = item
            .translations
            .iter()
            .map(|(_, s)| s.as_str())
            .chain((!translation_only && !item.orig.is_empty()).then_some(item.orig.as_str()));
        // Grouping changes the order, not the number of characters or line separators.
        for line in lines {
            used += usize::from(used > 0) + line.chars().count();
        }
        if used > max_chars {
            return (index + 1).min(group.len() - 1);
        }
    }
    0
}

pub(super) fn completed_translations(
    group: &[ChatboxUtterance],
    max_chars: usize,
) -> Vec<(&'static str, String)> {
    if group.iter().any(|u| u.translations.is_empty()) {
        // A cached translation must not turn a failed retry into a successful send.
        return Vec::new();
    }
    let first = suffix_start(group, max_chars, true);
    aggregate_draft(&group[first..]).translations
}

/// Build the rendered text and aggregated `ChatboxUtterance` for committed manual-mode preview
/// utterances (+ optional streaming partial) within `max_chars`, grouped by language
/// (translations above Chinese) and dropping oldest sentences first, then Chinese if still over.
///
/// When `translation_only` is `true`, `max_chars` is budgeted strictly against the translated
/// lines while keeping the original Chinese lines in the returned `ChatboxUtterance` for dimmed
/// preview display.
pub(super) fn compose_manual_preview_utterance(
    utterances: &[PreviewUtterance],
    active_partial: &str,
    targets: SpeakTranslateTargets,
    max_chars: usize,
    translation_only: bool,
) -> (String, ChatboxUtterance) {
    let group = visible_draft(
        utterances,
        active_partial,
        targets,
        max_chars,
        translation_only,
    );
    let mut draft = aggregate_draft(&group);
    if translation_only {
        let orig = std::mem::take(&mut draft.orig);
        let (_, mut fitted) = fit_single_utterance(&draft, max_chars);
        fitted.orig = orig;
        (
            format_grouped_utterances(std::slice::from_ref(&fitted)),
            fitted,
        )
    } else {
        fit_single_utterance(&draft, max_chars)
    }
}

pub(super) fn aggregate_draft(group: &[ChatboxUtterance]) -> ChatboxUtterance {
    let translations: Vec<_> = group
        .iter()
        .flat_map(|u| u.translations.iter().cloned())
        .collect();
    ChatboxUtterance::new(&format_grouped_orig_only(group), &translations)
}

/// Render committed manual-mode preview utterances (+ optional streaming partial) within `max_chars`,
/// aggregated by language (translations above Chinese) and dropping oldest sentences first, then
/// Chinese if still over.
#[cfg(test)]
pub(super) fn compose_manual_preview(
    utterances: &[PreviewUtterance],
    active_partial: &str,
    targets: SpeakTranslateTargets,
    max_chars: usize,
) -> String {
    compose_manual_preview_utterance(utterances, active_partial, targets, max_chars, false).0
}
