//! Rolling speaker-attributed subtitle buffer (`SubtitleBuffer`), speaker palette, and Slint item conversion.

use vrc_render::{Color, SubtitleItem};
use vrc_speech::{looks_like_mandarin_chinese, TranslateEvent};

/// Pure-Rust subtitle item decoupled from Slint types for unit testing and cross-thread transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleEntry {
    pub utterance_id: String,
    pub speaker_id: String,
    pub source_lang: String,
    pub original_text: String,
    pub translated_text: String,
    pub is_final: bool,
    /// When `true` (Mandarin Chinese with `skip_chinese_translation` enabled), display only the
    /// raw `original_text` as a single primary line and ignore server-paraphrased translations.
    pub single_line_original: bool,
    /// Tracks whether this finalized entry has already been persisted to history so repeated
    /// updates never append duplicate lines.
    recorded: bool,
    /// Tracks whether this finalized entry has already been evaluated for OSC bubble dispatch so
    /// enabling sync never replays old subtitles and aborted partials never broadcast.
    osc_dispatched: bool,
}

impl SubtitleEntry {
    pub fn to_slint_item(&self) -> SubtitleItem {
        let (r, g, b) = speaker_color_rgb(&self.speaker_id);
        let (translated_text, original_text) = if self.single_line_original {
            (self.original_text.clone(), String::new())
        } else {
            (self.translated_text.clone(), self.original_text.clone())
        };
        SubtitleItem {
            speaker_id: self.speaker_id.clone().into(),
            speaker_color: Color::from_rgb_u8(r, g, b),
            source_lang: self.source_lang.clone().into(),
            original_text: original_text.into(),
            translated_text: translated_text.into(),
            is_final: self.is_final,
        }
    }
}

/// Deterministic high-contrast badge color palette for `S1`..`S6`+.
pub fn speaker_color_rgb(speaker_id: &str) -> (u8, u8, u8) {
    const PALETTE: &[(u8, u8, u8)] = &[
        (56, 189, 248),  // S1: sky blue
        (251, 146, 60),  // S2: warm orange
        (167, 139, 250), // S3: soft violet
        (52, 211, 153),  // S4: mint green
        (244, 114, 182), // S5: rose pink
        (250, 204, 21),  // S6: amber gold
    ];
    let digits: String = speaker_id.chars().filter(|c| c.is_ascii_digit()).collect();
    let idx = digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .unwrap_or(0);
    PALETTE[idx % PALETTE.len()]
}

fn is_mandarin_utterance(source_lang: &str, original_text: &str) -> bool {
    let lang = source_lang.trim().to_lowercase();
    if !lang.is_empty() {
        if lang == "yue" || lang == "cantonese" {
            return false;
        }
        if lang == "zh" || lang == "zh-cn" || lang == "cmn" || lang == "chinese" {
            // Double-check original text for Cantonese markers in case ASR tagged Cantonese as `zh`.
            return original_text.trim().is_empty() || looks_like_mandarin_chinese(original_text);
        }
        // Explicit non-Chinese language tag (ja / en / ko / etc.)
        return false;
    }
    !original_text.trim().is_empty() && looks_like_mandarin_chinese(original_text)
}

/// Default rolling history capacity for [`SubtitleBuffer`].
///
/// Kept large enough to fill tall/portrait Translate HUD windows without leaving empty space
/// at the top, while still bounding memory and Slint layout work during long sessions.
/// Actual visible count is determined naturally by the HUD's viewport height and clipping.
pub const DEFAULT_SUBTITLE_BUFFER_CAPACITY: usize = 50;

/// Rolling buffer of recent translated subtitles with in-place streaming updates and
/// single-line original-text passthrough for Mandarin Chinese when `skip_chinese_translation` is on.
#[derive(Debug, Clone)]
pub struct SubtitleBuffer {
    entries: Vec<SubtitleEntry>,
    max_entries: usize,
}

impl Default for SubtitleBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_SUBTITLE_BUFFER_CAPACITY)
    }
}

impl SubtitleBuffer {
    /// Create a buffer retaining at most `max_entries` (clamped to at least `1`) recent items.
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_entries: max_entries.max(1),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Keep the visible text, but stop showing a pending translation after cancellation.
    pub(super) fn finish_pending(&mut self) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if !entry.is_final {
                entry.is_final = true;
                changed = true;
            }
        }
        changed
    }

    /// Finalize pending subtitles belonging to a specific session prefix (e.g. `live_{id}_`)
    /// so disconnected/finished sessions do not leave stale pending entries behind.
    pub(super) fn finish_pending_with_prefix(&mut self, prefix: &str) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if !entry.is_final && entry.utterance_id.starts_with(prefix) {
                entry.is_final = true;
                changed = true;
            }
        }
        changed
    }

    pub fn entries(&self) -> &[SubtitleEntry] {
        &self.entries
    }

    /// Visit each finalized entry that has not yet been persisted to history, marking it recorded.
    pub(super) fn for_each_unrecorded_final(&mut self, mut record: impl FnMut(&SubtitleEntry)) {
        for entry in &mut self.entries {
            if entry.is_final && !entry.recorded {
                entry.recorded = true;
                record(entry);
            }
        }
    }

    /// Visit each finalized entry that has not yet been evaluated for OSC dispatch, marking it
    /// dispatched regardless of whether sync is currently enabled.
    pub(super) fn for_each_undispatched_final(&mut self, mut dispatch: impl FnMut(&SubtitleEntry)) {
        for entry in &mut self.entries {
            if entry.is_final && !entry.osc_dispatched {
                entry.osc_dispatched = true;
                dispatch(entry);
            }
        }
    }

    /// Mark all currently finalized entries as already processed for OSC dispatch so aborted
    /// partials promoted during `Clear` or session resets are never sent to VRChat Chatbox.
    pub(super) fn mark_all_finals_osc_dispatched(&mut self) {
        for entry in &mut self.entries {
            if entry.is_final {
                entry.osc_dispatched = true;
            }
        }
    }

    /// Remove a retracted hypothesis; return false if already finalized or scrolled out.
    pub(super) fn remove_pending(&mut self, utterance_id: &str) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|e| e.is_final || e.utterance_id != utterance_id);
        self.entries.len() != before
    }

    pub(super) fn is_pending(&self, utterance_id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.utterance_id == utterance_id && !entry.is_final)
    }

    pub fn upsert(&mut self, ev: TranslateEvent, skip_chinese: bool, target_language: &str) {
        if ev.original_text.trim().is_empty() && ev.translated_text.trim().is_empty() {
            return;
        }

        let orig = ev.original_text.trim().to_string();
        let trans = ev.translated_text.trim().to_string();

        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.utterance_id == ev.utterance_id)
        {
            if !ev.speaker_id.is_empty() {
                existing.speaker_id = ev.speaker_id;
            }
            if !ev.source_lang.is_empty() {
                existing.source_lang = ev.source_lang;
            }
            if !orig.is_empty() {
                existing.original_text = orig;
            }
            if !trans.is_empty() {
                existing.translated_text = trans;
            }
            if ev.is_final {
                existing.is_final = true;
            }
            existing.single_line_original = skip_chinese
                && target_language.eq_ignore_ascii_case("zh")
                && is_mandarin_utterance(&existing.source_lang, &existing.original_text);
        } else {
            let single_line_original = skip_chinese
                && target_language.eq_ignore_ascii_case("zh")
                && is_mandarin_utterance(&ev.source_lang, &orig);
            self.entries.push(SubtitleEntry {
                utterance_id: ev.utterance_id,
                speaker_id: if ev.speaker_id.is_empty() {
                    "S1".to_string()
                } else {
                    ev.speaker_id
                },
                source_lang: ev.source_lang,
                original_text: orig,
                translated_text: trans,
                is_final: ev.is_final,
                single_line_original,
                recorded: false,
                osc_dispatched: false,
            });
            self.trim();
        }
    }

    /// Update only the translated text (used by Plan B streaming SSE translation fill-in).
    pub fn apply_translation_fill(
        &mut self,
        utterance_id: &str,
        translated_text: String,
        is_final: bool,
    ) -> bool {
        let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.utterance_id == utterance_id)
        else {
            return false;
        };

        let trans = translated_text.trim().to_string();
        if !trans.is_empty() {
            existing.translated_text = trans;
        }
        if is_final {
            existing.is_final = true;
        }
        true
    }

    fn trim(&mut self) {
        if self.entries.len() > self.max_entries {
            let excess = self.entries.len() - self.max_entries;
            self.entries.drain(0..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_buffer_updates_in_place_trims_and_shows_single_line_mandarin_original() {
        let mut buf = SubtitleBuffer::new(2);

        // Plan B phase 1: Japanese source arrives first before translation
        buf.upsert(
            TranslateEvent {
                utterance_id: "u1".into(),
                speaker_id: "S1".into(),
                source_lang: "ja".into(),
                original_text: "こんばんは".into(),
                translated_text: String::new(),
                is_final: false,
            },
            true,
            "zh",
        );
        assert_eq!(buf.entries().len(), 1);
        assert_eq!(buf.entries()[0].original_text, "こんばんは");
        assert!(buf.entries()[0].translated_text.is_empty());
        assert!(!buf.entries()[0].single_line_original);
        assert!(!buf.entries()[0].is_final);

        // Plan B phase 2: streaming translation fills in place
        assert!(buf.apply_translation_fill("u1", "晚上好".into(), false));
        assert_eq!(buf.entries()[0].translated_text, "晚上好");
        assert!(!buf.entries()[0].is_final);
        assert!(buf.apply_translation_fill("u1", "晚上好！".into(), true));
        assert_eq!(buf.entries()[0].translated_text, "晚上好！");
        assert!(buf.entries()[0].is_final);

        // Plan A Mandarin utterance (even when paraphrased by model) renders single-line raw original
        buf.upsert(
            TranslateEvent {
                utterance_id: "u2".into(),
                speaker_id: "S2".into(),
                source_lang: "".into(),
                original_text: "不对，你个小号咋玩啊".into(),
                translated_text: "不对，你这个小号怎么玩啊？".into(),
                is_final: true,
            },
            true,
            "zh",
        );
        assert_eq!(buf.entries().len(), 2);
        assert!(buf.entries()[1].single_line_original);
        let slint_mandarin = buf.entries()[1].to_slint_item();
        assert_eq!(
            slint_mandarin.translated_text.as_str(),
            "不对，你个小号咋玩啊"
        );
        assert_eq!(slint_mandarin.original_text.as_str(), "");

        // Cantonese keeps both translation & original (not collapsed as Mandarin)
        buf.upsert(
            TranslateEvent {
                utterance_id: "u3".into(),
                speaker_id: "S3".into(),
                source_lang: "zh".into(),
                original_text: "係呀，不如一陣間影張相啦！".into(),
                translated_text: "是啊，不如待会儿拍张照吧！".into(),
                is_final: true,
            },
            true,
            "zh",
        );
        assert_eq!(buf.entries().len(), 2);
        assert_eq!(buf.entries()[0].utterance_id, "u2");
        assert_eq!(buf.entries()[1].utterance_id, "u3");
        assert!(!buf.entries()[1].single_line_original);
        let slint_yue = buf.entries()[1].to_slint_item();
        assert_eq!(
            slint_yue.translated_text.as_str(),
            "是啊，不如待会儿拍张照吧！"
        );
        assert_eq!(
            slint_yue.original_text.as_str(),
            "係呀，不如一陣間影張相啦！"
        );
    }

    #[test]
    fn speaker_color_palette_cycles_cleanly() {
        assert_eq!(speaker_color_rgb("S1"), (56, 189, 248));
        assert_eq!(speaker_color_rgb("S2"), (251, 146, 60));
        assert_eq!(speaker_color_rgb("S7"), speaker_color_rgb("S1"));
    }

    #[test]
    fn subtitle_buffer_default_retains_tall_window_history_and_evicts_oldest_over_capacity() {
        let mut buf = SubtitleBuffer::default();
        let total = DEFAULT_SUBTITLE_BUFFER_CAPACITY + 15;
        for i in 0..total {
            buf.upsert(
                TranslateEvent {
                    utterance_id: format!("u{i}"),
                    speaker_id: "S1".into(),
                    source_lang: "ja".into(),
                    original_text: format!("原文 {i}"),
                    translated_text: format!("译文 {i}"),
                    is_final: true,
                },
                false,
                "zh",
            );
        }

        assert_eq!(buf.entries().len(), DEFAULT_SUBTITLE_BUFFER_CAPACITY);
        assert_eq!(buf.entries().first().unwrap().utterance_id, "u15");
        assert_eq!(
            buf.entries().last().unwrap().utterance_id,
            format!("u{}", total - 1)
        );
    }

    #[test]
    fn subtitle_buffer_clamps_zero_capacity_to_one() {
        let mut buf = SubtitleBuffer::new(0);
        for i in 0..3 {
            buf.upsert(
                TranslateEvent {
                    utterance_id: format!("u{i}"),
                    speaker_id: "S1".into(),
                    source_lang: "en".into(),
                    original_text: format!("line {i}"),
                    translated_text: format!("行 {i}"),
                    is_final: true,
                },
                false,
                "zh",
            );
        }
        assert_eq!(buf.entries().len(), 1);
        assert_eq!(buf.entries()[0].utterance_id, "u2");
    }
}
