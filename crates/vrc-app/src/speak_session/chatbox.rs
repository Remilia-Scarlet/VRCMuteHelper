//! Chatbox multi-language formatting, 10-second two-sentence merging (`ChatboxHistoryMerger`), and configurable max-char truncation (default 144).

use std::time::Duration;

use tokio::time::Instant;
use vrc_core::SpeakProviderConfig;

/// Retention window during which the previous utterance stays on line 1 (`prev\ncurr`)
/// so a short follow-up utterance does not immediately wipe it out in VRChat's Chatbox.
pub const CHATBOX_PREV_RETENTION: Duration = Duration::from_secs(10);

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

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Canonical display order for translated lines (all placed above the original Chinese text).
const TRANSLATION_LANG_ORDER: &[&str] = &["en", "ja", "ko"];

/// Structured utterance with original text and language-tagged translations so consecutive
/// utterances can be aggregated by language (`EN1\nEN2\nZH1\nZH2`) instead of interleaved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ChatboxUtterance {
    pub(super) orig: String,
    pub(super) translations: Vec<(&'static str, String)>,
}

impl ChatboxUtterance {
    pub(super) fn new(orig: &str, translations: &[(&'static str, String)]) -> Self {
        let orig = orig.trim().to_string();
        let mut normalized: Vec<(&'static str, String)> = Vec::new();
        for (code, text) in translations {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((_, existing)) = normalized.iter_mut().find(|(c, _)| c == code) {
                existing.push('\n');
                existing.push_str(trimmed);
            } else {
                normalized.push((*code, trimmed.to_string()));
            }
        }
        Self {
            orig,
            translations: normalized,
        }
    }

    fn is_empty(&self) -> bool {
        self.orig.is_empty() && self.translations.is_empty()
    }

    pub(super) fn missing_codes(&self, targets: SpeakTranslateTargets) -> Vec<&'static str> {
        targets
            .enabled_codes()
            .into_iter()
            .filter(|code| {
                !self
                    .translations
                    .iter()
                    .any(|(c, t)| c == code && !t.trim().is_empty())
            })
            .collect()
    }
}

/// Format one or more utterances aggregated by language, with translations placed ABOVE the
/// original Chinese text:
/// - single utterance: `en\nja\norig`
/// - multiple utterances: `en_1\nen_2\nja_1\nja_2\norig_1\norig_2`
fn format_grouped_utterances(utterances: &[ChatboxUtterance]) -> String {
    let mut lang_codes: Vec<&'static str> = Vec::new();
    for &code in TRANSLATION_LANG_ORDER {
        if utterances.iter().any(|u| {
            u.translations
                .iter()
                .any(|(c, t)| *c == code && !t.trim().is_empty())
        }) {
            lang_codes.push(code);
        }
    }
    for u in utterances {
        for (code, text) in &u.translations {
            if !text.trim().is_empty() && !lang_codes.contains(code) {
                lang_codes.push(*code);
            }
        }
    }

    let mut lines: Vec<&str> = Vec::new();
    for code in lang_codes {
        for u in utterances {
            for (c, text) in &u.translations {
                if *c == code {
                    let t = text.trim();
                    if !t.is_empty() {
                        lines.push(t);
                    }
                }
            }
        }
    }
    for u in utterances {
        let orig = u.orig.trim();
        if !orig.is_empty() {
            lines.push(orig);
        }
    }
    lines.join("\n")
}

/// Format only the translation lines of one or more utterances aggregated by language.
pub(super) fn format_grouped_translations_only(utterances: &[ChatboxUtterance]) -> String {
    let mut lang_codes: Vec<&'static str> = Vec::new();
    for &code in TRANSLATION_LANG_ORDER {
        if utterances.iter().any(|u| {
            u.translations
                .iter()
                .any(|(c, t)| *c == code && !t.trim().is_empty())
        }) {
            lang_codes.push(code);
        }
    }
    for u in utterances {
        for (code, text) in &u.translations {
            if !text.trim().is_empty() && !lang_codes.contains(code) {
                lang_codes.push(*code);
            }
        }
    }

    let mut lines: Vec<&str> = Vec::new();
    for code in lang_codes {
        for u in utterances {
            for (c, text) in &u.translations {
                if *c == code {
                    let t = text.trim();
                    if !t.is_empty() {
                        lines.push(t);
                    }
                }
            }
        }
    }
    lines.join("\n")
}

/// Format only the original Chinese lines of one or more utterances.
pub(super) fn format_grouped_orig_only(utterances: &[ChatboxUtterance]) -> String {
    let lines: Vec<&str> = utterances
        .iter()
        .map(|u| u.orig.trim())
        .filter(|s| !s.is_empty())
        .collect();
    lines.join("\n")
}

/// Format a single utterance within `max_chars`, prioritizing dropping the Chinese original if
/// `translations + "\n" + orig` exceeds `max_chars`.
/// Returns both the rendered text and the fitted `ChatboxUtterance` to retain in history.
fn fit_single_utterance(u: &ChatboxUtterance, max_chars: usize) -> (String, ChatboxUtterance) {
    let full = format_grouped_utterances(std::slice::from_ref(u));
    if full.chars().count() <= max_chars {
        return (full, u.clone());
    }

    if !u.translations.is_empty() {
        let trans_only_u = ChatboxUtterance {
            orig: String::new(),
            translations: u.translations.clone(),
        };
        let trans_only = format_grouped_utterances(std::slice::from_ref(&trans_only_u));
        if trans_only.chars().count() <= max_chars {
            return (trans_only, trans_only_u);
        }
        let mut ordered_codes: Vec<&'static str> = Vec::new();
        for &code in TRANSLATION_LANG_ORDER {
            if u.translations.iter().any(|(c, _)| *c == code) {
                ordered_codes.push(code);
            }
        }
        for (code, _) in &u.translations {
            if !ordered_codes.contains(code) {
                ordered_codes.push(*code);
            }
        }
        // Budget `max_chars` sequentially per language instead of splitting a flat truncated
        // string on `\n`, which would misalign language labels whenever any translation itself
        // contains internal line breaks.
        let mut remaining = max_chars;
        let mut fitted_trans: Vec<(&'static str, String)> = Vec::new();
        for code in ordered_codes {
            let Some((_, raw_text)) = u.translations.iter().find(|(c, _)| *c == code) else {
                continue;
            };
            let text = raw_text.trim();
            if text.is_empty() {
                continue;
            }
            let sep = usize::from(!fitted_trans.is_empty());
            if remaining <= sep {
                break;
            }
            remaining -= sep;
            let piece = truncate_chars(text, remaining);
            let used = piece.chars().count();
            if used > 0 {
                remaining -= used;
                fitted_trans.push((code, piece));
            }
        }
        let fitted_u = ChatboxUtterance {
            orig: String::new(),
            translations: fitted_trans,
        };
        let rendered = format_grouped_utterances(std::slice::from_ref(&fitted_u));
        return (rendered, fitted_u);
    }

    let truncated = truncate_chars(u.orig.trim(), max_chars);
    (
        truncated.clone(),
        ChatboxUtterance {
            orig: truncated,
            translations: Vec::new(),
        },
    )
}

/// Keeps the most recent sent utterance for `retention` so a quick follow-up utterance
/// merges grouped by language (`en_1\nen_2\norig_1\norig_2`, when `<= max_chars`) instead of
/// overwriting it in VRChat.
///
/// When translations are enabled, length-limit fallback strictly follows:
/// 1. `prev + curr` aggregated by language (if within retention & `<= max_chars`)
/// 2. Drop previous sentence: `curr_translations\ncurr_orig` (if `<= max_chars`)
/// 3. Drop Chinese original: `curr_translations` (truncated to `max_chars` if still over).
#[derive(Debug, Clone)]
pub struct ChatboxHistoryMerger {
    max_chars: usize,
    retention: Duration,
    last_sent: Option<(ChatboxUtterance, Instant)>,
}

impl ChatboxHistoryMerger {
    pub fn new(max_chars: usize, retention: Duration) -> Self {
        Self {
            max_chars: max_chars.max(1),
            retention,
            last_sent: None,
        }
    }

    pub fn clear(&mut self) {
        self.last_sent = None;
    }

    /// Build the OSC chatbox payload for `curr` at `now`, merging with the previous single
    /// utterance (`prev\ncurr`) if within `retention` and `<= max_chars`; otherwise sends `curr` alone.
    #[cfg(test)]
    pub fn compose_at(&mut self, curr: &str, now: Instant) -> Option<String> {
        self.compose_with_translations_at(curr, &[], now)
    }

    /// Build the OSC chatbox payload for `(orig, translations)` at `now`, grouping consecutive
    /// utterances by language (translations above `orig`) and applying the priority rule:
    /// 1) keep previous + current aggregated by language if `<= max_chars`;
    /// 2) else drop previous sentence;
    /// 3) if still `> max_chars`, drop Chinese `orig` and keep translations only.
    pub fn compose_with_translations_at(
        &mut self,
        orig: &str,
        translations: &[(&'static str, String)],
        now: Instant,
    ) -> Option<String> {
        let curr = ChatboxUtterance::new(orig, translations);
        if curr.is_empty() {
            return None;
        }

        if let Some((ref prev, sent_at)) = self.last_sent {
            if now.saturating_duration_since(sent_at) <= self.retention {
                let merged = format_grouped_utterances(&[prev.clone(), curr.clone()]);
                if merged.chars().count() <= self.max_chars {
                    self.last_sent = Some((curr, now));
                    return Some(merged);
                }
            }
        }

        let (single, fitted) = fit_single_utterance(&curr, self.max_chars);
        self.last_sent = Some((fitted, now));
        Some(single)
    }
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
