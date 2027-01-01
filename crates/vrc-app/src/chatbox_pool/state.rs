//! Pure bubble pool state machine, line/char budgeting, and language-grouped formatting.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// Retention window during which recent Speak or Translate entries remain eligible in the
/// head-bubble pool (and during which Speak preempts incoming Translate messages).
pub const CHATBOX_RETENTION: Duration = Duration::from_secs(10);

/// VRChat Chatbox hard maximum visible line count.
pub const CHATBOX_MAX_LINES: usize = 9;

/// Window during which a recently sent Translate bubble is presumed visible in VRChat so
/// unchecking "同步发送到OSC" sends a silent empty packet to dismiss it.
pub const TRANSLATE_BUBBLE_ACTIVE_WINDOW: Duration = Duration::from_secs(30);

/// Canonical display order for translated lines (all placed above the original Chinese text).
const TRANSLATION_LANG_ORDER: &[&str] = &["en", "ja", "ko"];

/// Truncate `text` to at most `max_chars` Unicode scalar values.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Count logical display lines in `text` (`0` when empty).
pub(super) fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.split('\n').count()
    }
}

/// Return `true` when `text` fits within both `max_chars` Unicode scalar values and `max_lines`.
fn fits_budget(text: &str, max_chars: usize, max_lines: usize) -> bool {
    text.chars().count() <= max_chars && line_count(text) <= max_lines
}

/// Keep at most `max_lines` lines from `text` while staying within `max_chars`.
fn clamp_lines(text: &str, max_chars: usize, max_lines: usize) -> String {
    let limit = max_lines.max(1);
    let joined = text.split('\n').take(limit).collect::<Vec<_>>().join("\n");
    truncate_chars(&joined, max_chars)
}

/// Normalize a Translate subtitle payload into a single line by replacing line breaks with spaces.
fn normalize_translate_line(text: &str) -> String {
    text.split(['\r', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Structured utterance with original text and language-tagged translations so consecutive
/// Speak utterances can be aggregated by language (`EN1\nEN2\nZH1\nZH2`) instead of interleaved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatboxUtterance {
    /// Original utterance text (typically Chinese).
    pub orig: String,
    /// Ordered language-tagged translation entries `(iso_code, translated_text)`.
    pub translations: Vec<(&'static str, String)>,
}

impl ChatboxUtterance {
    /// Build a normalized utterance, dropping empty translations and merging duplicate language tags.
    pub fn new(orig: &str, translations: &[(&'static str, String)]) -> Self {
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

    /// Return `true` when both original text and all translations are empty.
    pub fn is_empty(&self) -> bool {
        self.orig.is_empty() && self.translations.is_empty()
    }

    /// Return target language codes requested by `enabled_codes` that have no non-empty translation.
    pub fn missing_codes_in<'a>(&self, enabled_codes: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        enabled_codes
            .into_iter()
            .filter(|code| {
                !self
                    .translations
                    .iter()
                    .any(|(c, t)| *c == *code && !t.trim().is_empty())
            })
            .collect()
    }
}

/// Format one or more utterances aggregated by language, with translations placed ABOVE the
/// original Chinese text:
/// - single utterance: `en\nja\norig`
/// - multiple utterances: `en_1\nen_2\nja_1\nja_2\norig_1\norig_2`
pub fn format_grouped_utterances(utterances: &[ChatboxUtterance]) -> String {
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
pub fn format_grouped_translations_only(utterances: &[ChatboxUtterance]) -> String {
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
pub fn format_grouped_orig_only(utterances: &[ChatboxUtterance]) -> String {
    let lines: Vec<&str> = utterances
        .iter()
        .map(|u| u.orig.trim())
        .filter(|s| !s.is_empty())
        .collect();
    lines.join("\n")
}

/// Format a single utterance within `max_chars` (no line cap beyond `usize::MAX`), prioritizing
/// dropping the Chinese original if `translations + "\n" + orig` exceeds `max_chars`.
pub fn fit_single_utterance(u: &ChatboxUtterance, max_chars: usize) -> (String, ChatboxUtterance) {
    fit_single_utterance_limits(u, max_chars, usize::MAX)
}

/// Format a single utterance within both `max_chars` and `max_lines`, prioritizing dropping the
/// Chinese original first, then budgeting translations sequentially per language and line cap.
fn fit_single_utterance_limits(
    u: &ChatboxUtterance,
    max_chars: usize,
    max_lines: usize,
) -> (String, ChatboxUtterance) {
    let line_cap = max_lines.max(1);
    let full = format_grouped_utterances(std::slice::from_ref(u));
    if fits_budget(&full, max_chars, line_cap) {
        return (full, u.clone());
    }

    if !u.translations.is_empty() {
        let trans_only_u = ChatboxUtterance {
            orig: String::new(),
            translations: u.translations.clone(),
        };
        let trans_only = format_grouped_utterances(std::slice::from_ref(&trans_only_u));
        if fits_budget(&trans_only, max_chars, line_cap) {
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
        // Budget `max_chars` and `line_cap` sequentially per language instead of splitting a flat
        // truncated string on `\n`, which would misalign language labels when translations wrap.
        let mut remaining_chars = max_chars;
        let mut remaining_lines = line_cap;
        let mut fitted_trans: Vec<(&'static str, String)> = Vec::new();
        for code in ordered_codes {
            if remaining_lines == 0 {
                break;
            }
            let Some((_, raw_text)) = u.translations.iter().find(|(c, _)| *c == code) else {
                continue;
            };
            let text = raw_text.trim();
            if text.is_empty() {
                continue;
            }
            let sep = usize::from(!fitted_trans.is_empty());
            if remaining_chars <= sep {
                break;
            }
            remaining_chars -= sep;
            let piece = clamp_lines(text, remaining_chars, remaining_lines);
            let used_chars = piece.chars().count();
            if used_chars > 0 {
                remaining_chars -= used_chars;
                remaining_lines = remaining_lines.saturating_sub(line_count(&piece));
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

    let truncated = clamp_lines(u.orig.trim(), max_chars, line_cap);
    (
        truncated.clone(),
        ChatboxUtterance {
            orig: truncated,
            translations: Vec::new(),
        },
    )
}

/// Shared pure state machine for the VRChat Chatbox head-bubble pool.
///
/// Enforces:
/// - **Speak priority preemption**: sending from Speak clears Translate entries and locks out
///   incoming Translate messages for `retention` (10s).
/// - **Multi-sentence packing**: keeps as many recent entries as fit within `retention`,
///   `max_chars` (default 144), and `max_lines` (9).
/// - **Separate formatting**: Speak aggregates consecutive utterances by language (translations
///   above Chinese); Translate stacks normalized single-line entries chronologically.
#[derive(Debug, Clone)]
pub struct ChatboxPoolState {
    max_chars: usize,
    max_lines: usize,
    retention: Duration,
    speak_lock_until: Option<Instant>,
    speak_entries: VecDeque<(ChatboxUtterance, Instant)>,
    translate_sync_enabled: bool,
    translate_entries: VecDeque<(String, Instant)>,
    last_translate_sent_at: Option<Instant>,
}

impl ChatboxPoolState {
    /// Create a pool enforcing `max_chars`, [`CHATBOX_MAX_LINES`], and `retention`.
    pub fn new(max_chars: usize, retention: Duration) -> Self {
        Self {
            max_chars: max_chars.max(1),
            max_lines: CHATBOX_MAX_LINES,
            retention,
            speak_lock_until: None,
            speak_entries: VecDeque::new(),
            translate_sync_enabled: false,
            translate_entries: VecDeque::new(),
            last_translate_sent_at: None,
        }
    }

    /// Return `true` while Speak's preemption window is still active at `now`.
    pub fn is_speak_active(&self, now: Instant) -> bool {
        self.speak_lock_until.is_some_and(|until| now < until)
    }

    /// Expire stale Speak/Translate entries and release Speak preemption once its window ends.
    pub fn expire_if_needed(&mut self, now: Instant) {
        if self.speak_lock_until.is_some_and(|until| now >= until) {
            self.speak_lock_until = None;
            self.speak_entries.clear();
        }
        while self
            .speak_entries
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= self.retention)
        {
            self.speak_entries.pop_front();
        }
        while self
            .translate_entries
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= self.retention)
        {
            self.translate_entries.pop_front();
        }
        if self
            .last_translate_sent_at
            .is_some_and(|at| now.saturating_duration_since(at) > TRANSLATE_BUBBLE_ACTIVE_WINDOW)
        {
            self.last_translate_sent_at = None;
        }
    }

    /// Add a Speak utterance, preempting Translate and returning the merged OSC payload.
    ///
    /// Length/line overflow drops the oldest Speak utterances first; if even the newest utterance
    /// overflows, drops Chinese original text first and then budgets translations.
    pub fn compose_speak_at(
        &mut self,
        utterance: ChatboxUtterance,
        now: Instant,
    ) -> Option<String> {
        if utterance.is_empty() {
            return None;
        }
        self.expire_if_needed(now);
        self.translate_entries.clear();
        self.last_translate_sent_at = None;
        self.speak_lock_until = Some(now + self.retention);
        self.speak_entries.push_back((utterance, now));

        let all: Vec<ChatboxUtterance> = self.speak_entries.iter().map(|(u, _)| u.clone()).collect();
        for start in 0..all.len() {
            let rendered = format_grouped_utterances(&all[start..]);
            if fits_budget(&rendered, self.max_chars, self.max_lines) {
                self.speak_entries.drain(..start);
                return Some(rendered);
            }
        }

        // Single newest utterance still exceeds budget: fit it individually and keep only it.
        let (newest, _) = self.speak_entries.pop_back()?;
        self.speak_entries.clear();
        let (rendered, fitted) = fit_single_utterance_limits(&newest, self.max_chars, self.max_lines);
        self.speak_entries.push_back((fitted, now));
        Some(rendered)
    }

    /// Clear buffered Speak merge history without ending `speak_lock_until` or wiping the bubble.
    ///
    /// Keeps Speak preemption intact after Clear/Close/privacy toggles so incoming Translate
    /// subtitles cannot prematurely overwrite the currently displayed Speak bubble.
    pub fn reset_speak(&mut self) {
        self.speak_entries.clear();
    }

    /// Enqueue a finalized Translate subtitle line if sync is enabled and Speak is not active.
    ///
    /// Returns `true` when the normalized entry was accepted into the pool.
    pub fn push_translate_at(&mut self, text: &str, now: Instant) -> bool {
        self.expire_if_needed(now);
        if !self.translate_sync_enabled || self.is_speak_active(now) {
            return false;
        }
        let normalized = normalize_translate_line(text);
        if normalized.is_empty() {
            return false;
        }
        self.translate_entries.push_back((normalized, now));
        true
    }

    /// Render the latest Translate pool snapshot within `retention`, `max_chars`, and `max_lines`.
    pub fn render_translate_at(&mut self, now: Instant) -> Option<String> {
        self.expire_if_needed(now);
        if !self.translate_sync_enabled
            || self.is_speak_active(now)
            || self.translate_entries.is_empty()
        {
            return None;
        }

        let len = self.translate_entries.len();
        for start in 0..len {
            let joined = self
                .translate_entries
                .iter()
                .skip(start)
                .map(|(line, _)| line.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if fits_budget(&joined, self.max_chars, self.max_lines) {
                self.translate_entries.drain(..start);
                return Some(joined);
            }
        }

        let (newest, _) = self.translate_entries.pop_back()?;
        self.translate_entries.clear();
        let truncated = clamp_lines(&newest, self.max_chars, self.max_lines);
        self.translate_entries.push_back((truncated.clone(), now));
        Some(truncated)
    }

    /// Record the timestamp of the latest successful Translate OSC dispatch.
    pub fn mark_translate_sent(&mut self, now: Instant) {
        self.last_translate_sent_at = Some(now);
    }

    /// Forget any recently-sent Translate bubble marker after an explicit clear.
    pub fn clear_translate_sent_marker(&mut self) {
        self.last_translate_sent_at = None;
    }

    /// Enable or disable Translate OSC synchronization.
    ///
    /// Returns `true` when disabling should schedule a silent empty packet to dismiss an active
    /// Translate head bubble (i.e. Speak is not preempting and a Translate bubble was sent within
    /// [`TRANSLATE_BUBBLE_ACTIVE_WINDOW`]).
    pub fn set_translate_sync(&mut self, enabled: bool, now: Instant) -> bool {
        self.expire_if_needed(now);
        self.translate_sync_enabled = enabled;
        self.translate_entries.clear();
        if enabled {
            return false;
        }
        let should_clear = !self.is_speak_active(now) && self.last_translate_sent_at.is_some();
        if !should_clear {
            self.last_translate_sent_at = None;
        }
        should_clear
    }
}

/// Compatibility wrapper around [`ChatboxPoolState`] for Speak-only merging tests and helpers.
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct ChatboxHistoryMerger {
    pool: ChatboxPoolState,
}

#[cfg(test)]
impl ChatboxHistoryMerger {
    /// Create a merger retaining Speak utterances for `retention` within `max_chars` and 9 lines.
    pub fn new(max_chars: usize, retention: Duration) -> Self {
        Self {
            pool: ChatboxPoolState::new(max_chars, retention),
        }
    }

    /// Clear retained Speak merge history.
    pub fn clear(&mut self) {
        self.pool.reset_speak();
    }

    /// Borrow the underlying pool state (used by `speak_session` unit tests).
    pub(crate) fn pool_mut(&mut self) -> &mut ChatboxPoolState {
        &mut self.pool
    }

    /// Compose a plain-text Speak payload at `now`.
    pub fn compose_at(&mut self, curr: &str, now: Instant) -> Option<String> {
        self.compose_with_translations_at(curr, &[], now)
    }

    /// Compose a language-grouped Speak payload for `(orig, translations)` at `now`.
    pub fn compose_with_translations_at(
        &mut self,
        orig: &str,
        translations: &[(&'static str, String)],
        now: Instant,
    ) -> Option<String> {
        self.pool
            .compose_speak_at(ChatboxUtterance::new(orig, translations), now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speak_merges_more_than_two_short_sentences_grouped_by_language() {
        let mut pool = ChatboxPoolState::new(144, CHATBOX_RETENTION);
        let t0 = Instant::now();
        assert_eq!(
            pool.compose_speak_at(
                ChatboxUtterance::new("一", &[("en", "1".into())]),
                t0
            )
            .as_deref(),
            Some("1\n一")
        );
        assert_eq!(
            pool.compose_speak_at(
                ChatboxUtterance::new("二", &[("en", "2".into())]),
                t0 + Duration::from_secs(2)
            )
            .as_deref(),
            Some("1\n2\n一\n二")
        );
        assert_eq!(
            pool.compose_speak_at(
                ChatboxUtterance::new("三", &[("en", "3".into())]),
                t0 + Duration::from_secs(4)
            )
            .as_deref(),
            Some("1\n2\n3\n一\n二\n三")
        );
        // After 10s from sentence 1, sentence 1 expires while 2 and 3 remain.
        assert_eq!(
            pool.compose_speak_at(
                ChatboxUtterance::new("四", &[("en", "4".into())]),
                t0 + Duration::from_secs(11)
            )
            .as_deref(),
            Some("2\n3\n4\n二\n三\n四")
        );
    }

    #[test]
    fn translate_respects_line_and_char_limits_and_normalizes_newlines() {
        let mut pool = ChatboxPoolState::new(144, CHATBOX_RETENTION);
        let t0 = Instant::now();
        assert!(!pool.push_translate_at("未开启时忽略", t0));
        assert!(!pool.set_translate_sync(true, t0));
        assert!(pool.push_translate_at("第一行\r\n接续", t0));
        assert_eq!(pool.render_translate_at(t0).as_deref(), Some("第一行 接续"));

        for i in 1..=10 {
            assert!(pool.push_translate_at(&format!("L{i}"), t0 + Duration::from_millis(i * 100)));
        }
        let rendered = pool.render_translate_at(t0 + Duration::from_secs(2)).unwrap();
        let lines: Vec<&str> = rendered.split('\n').collect();
        assert_eq!(lines.len(), CHATBOX_MAX_LINES);
        assert_eq!(lines.first().copied(), Some("L2"));
        assert_eq!(lines.last().copied(), Some("L10"));

        // Over-long single entry truncates to max_chars.
        let mut tiny = ChatboxPoolState::new(5, CHATBOX_RETENTION);
        tiny.set_translate_sync(true, t0);
        assert!(tiny.push_translate_at("你好世界和平", t0));
        assert_eq!(tiny.render_translate_at(t0).as_deref(), Some("你好世界和"));
    }

    #[test]
    fn speak_preempts_translate_for_10s_and_reset_keeps_preemption_lock() {
        let mut pool = ChatboxPoolState::new(144, CHATBOX_RETENTION);
        let t0 = Instant::now();
        pool.set_translate_sync(true, t0);
        assert!(pool.push_translate_at("对方说的话", t0));
        assert_eq!(pool.render_translate_at(t0).as_deref(), Some("对方说的话"));
        pool.mark_translate_sent(t0);

        // Speak preempts and wipes Translate entries immediately.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            pool.compose_speak_at(ChatboxUtterance::new("我来说", &[]), t1)
                .as_deref(),
            Some("我来说")
        );
        assert!(pool.is_speak_active(t1));
        assert!(!pool.push_translate_at("抢占期间的字幕", t1 + Duration::from_secs(2)));
        assert_eq!(pool.render_translate_at(t1 + Duration::from_secs(2)), None);

        // Speak reset clears merge buffer without ending preemption lock.
        pool.reset_speak();
        assert!(pool.is_speak_active(t1 + Duration::from_secs(5)));
        assert!(!pool.push_translate_at("仍被抢占", t1 + Duration::from_secs(5)));
        // Unchecking sync during Speak preemption must NOT request clearing Speak's bubble.
        assert!(!pool.set_translate_sync(false, t1 + Duration::from_secs(5)));
        pool.set_translate_sync(true, t1 + Duration::from_secs(6));

        // After 10s since Speak, preemption expires and Translate starts fresh.
        let t_after = t1 + Duration::from_secs(10);
        assert!(!pool.is_speak_active(t_after));
        assert!(pool.push_translate_at("恢复同步", t_after));
        assert_eq!(pool.render_translate_at(t_after).as_deref(), Some("恢复同步"));
    }

    #[test]
    fn disable_translate_sync_requests_clear_only_within_active_window() {
        let mut pool = ChatboxPoolState::new(144, CHATBOX_RETENTION);
        let t0 = Instant::now();
        pool.set_translate_sync(true, t0);
        // Never sent anything -> no empty packet needed.
        assert!(!pool.set_translate_sync(false, t0));

        // Sent within 30s -> clear requested.
        pool.set_translate_sync(true, t0);
        pool.mark_translate_sent(t0);
        assert!(pool.set_translate_sync(false, t0 + Duration::from_secs(15)));

        // Sent more than 30s ago -> no empty packet needed.
        pool.set_translate_sync(true, t0);
        pool.mark_translate_sent(t0);
        assert!(!pool.set_translate_sync(false, t0 + Duration::from_secs(31)));
    }
}
