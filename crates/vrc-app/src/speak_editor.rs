//! Desktop manual-mode Speak HUD draft editor state machine.
//!
//! Coordinates Slint `TextInput` cursor/selection operations, inline Windows IMM32 IME
//! preedit/commit updates, and streaming voice-to-text insertion at the active caret
//! position without clobbering user typing.

use std::cell::Cell;
use std::rc::Rc;

use vrc_render::{Key, SharedString, SpeakHudHost};

/// Active byte-range anchor `[start..end]` inside `SpeakHud::draft_text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    start: usize,
    end: usize,
}

impl ByteRange {
    fn is_valid_in(self, text: &str) -> bool {
        self.start <= self.end
            && self.end <= text.len()
            && text.is_char_boundary(self.start)
            && text.is_char_boundary(self.end)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VoiceAnchor {
    session_id: u64,
    range: ByteRange,
}

#[derive(Debug, Clone)]
struct QueuedSpeechChunk {
    session_id: u64,
    text: String,
    is_final: bool,
}

/// Outcome returned by `SpeakDraftEditor` mutation helpers so the caller can notify
/// `SpeakSessionManager` about updated draft text / translation triggers / char limits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DraftSyncHint {
    /// Latest committed/visible draft text (excluding any uncommitted IME preedit text).
    pub draft_text: Option<String>,
    /// Trigger immediate translation (e.g. voice utterance finalized).
    pub translate_now: bool,
    /// Schedule debounced translation after typing pause (~600ms).
    pub translate_debounced: bool,
    /// Set when a voice insertion hit `max_chars` (`Some(true)`) or edits dropped below (`Some(false)`).
    pub limit_reached_changed: Option<bool>,
}

/// Manages inline IME composition and live caret-position voice insertion on top of `SpeakHud`.
pub struct SpeakDraftEditor {
    /// Set to `true` while programmatically mutating `TextInput` so Slint's `draft-edited`
    /// callback does not misclassify internal updates as user typing.
    suppress_edit_callback: Rc<Cell<bool>>,
    /// Active Windows IME preedit range highlighted inside `draft_text`.
    ime_anchor: Option<ByteRange>,
    /// Active streaming STT partial ranges `[start..end]` keyed by `session_id` so overlapping
    /// finishing + newly started sessions update in place without clobbering each other.
    voice_anchors: Vec<VoiceAnchor>,
    /// Speech chunks arriving while an IME composition is in progress are deferred until
    /// composition commits/ends so we never disturb active pinyin/kana preedit.
    deferred_speech: Vec<QueuedSpeechChunk>,
    /// Tracks whether `limit_reached` was asserted by desktop voice insertion.
    voice_limit_reached: bool,
    /// Latest live translation text cached from backend (for local char count computation).
    cached_translation_text: String,
}

impl SpeakDraftEditor {
    pub fn new(suppress_edit_callback: Rc<Cell<bool>>) -> Self {
        Self {
            suppress_edit_callback,
            ime_anchor: None,
            voice_anchors: Vec::new(),
            deferred_speech: Vec::new(),
            voice_limit_reached: false,
            cached_translation_text: String::new(),
        }
    }

    pub fn is_ime_composing(&self) -> bool {
        self.ime_anchor.is_some()
    }

    /// Update cached translation text (used to keep `char_count` accurate while user edits).
    pub fn set_cached_translation(&mut self, translation_text: String) {
        self.cached_translation_text = translation_text;
    }

    /// Return the clean draft text with any uncommitted IME preedit stripped out.
    pub fn clean_draft_text(&self, hud: &SpeakHudHost) -> String {
        let raw = hud.ui.get_draft_text().to_string();
        if let Some(ime) = self.ime_anchor {
            if ime.is_valid_in(&raw) {
                let mut cleaned = String::with_capacity(raw.len() - (ime.end - ime.start));
                cleaned.push_str(&raw[..ime.start]);
                cleaned.push_str(&raw[ime.end..]);
                return cleaned;
            }
        }
        raw
    }

    /// Recompute and update the HUD character counter (`char_count`) and preview mirror.
    pub fn sync_hud_counters(&self, hud: &SpeakHudHost) {
        let draft = self.clean_draft_text(hud);
        let translation_only = hud.ui.get_send_translation_only()
            && (hud.ui.get_translate_en()
                || hud.ui.get_translate_ja()
                || hud.ui.get_translate_ko());
        let count = if draft.trim().is_empty() {
            0
        } else if translation_only {
            if self.cached_translation_text.is_empty() {
                0
            } else {
                self.cached_translation_text.chars().count()
            }
        } else if !self.cached_translation_text.is_empty() {
            self.cached_translation_text.chars().count() + 1 + draft.chars().count()
        } else {
            draft.chars().count()
        };
        hud.ui.set_char_count(count as i32);
        hud.ui.set_preview_text(draft.clone().into());
        hud.ui.set_preview_original_text(draft.into());
    }

    /// Clear stale cached and displayed translation previews whenever the committed draft is empty.
    /// Returns `true` if any stale translation text or hint was cleared.
    fn clear_translation_if_empty(&mut self, hud: &SpeakHudHost, clean: &str) -> bool {
        if !clean.trim().is_empty() {
            return false;
        }
        let had_stale = !self.cached_translation_text.is_empty()
            || !hud.ui.get_preview_translation_text().is_empty()
            || !hud.ui.get_translation_hint().is_empty();
        self.cached_translation_text.clear();
        hud.ui.set_preview_translation_text("".into());
        hud.ui.set_translation_hint("".into());
        had_stale
    }

    /// Break any active streaming voice anchor when the user moves the caret, clicks inside
    /// the editor, or manually edits text so subsequent STT refreshes never overwrite manual edits.
    /// Restore a previously failed manual draft into the editor without scheduling an
    /// immediate re-translation (preserving the failure hint until the user edits or resends).
    pub fn restore_retry_draft(
        &mut self,
        hud: &SpeakHudHost,
        text: &str,
        max_chars: usize,
        translation_only: bool,
    ) -> DraftSyncHint {
        self.voice_anchors.clear();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return DraftSyncHint::default();
        }
        let mut hint =
            self.on_speech_chunk(hud, 0, trimmed, true, max_chars, translation_only);
        hint.translate_now = false;
        hint.translate_debounced = false;
        hint
    }

    pub fn detach_voice_anchor(&mut self) {
        self.voice_anchors.clear();
    }

    /// Called when the user edits text directly via keyboard (char input, Backspace, Ctrl+V, etc.).
    pub fn on_user_edited(&mut self, hud: &SpeakHudHost, max_chars: usize) -> DraftSyncHint {
        self.voice_anchors.clear();
        // Direct user edits (e.g. Ctrl+V / Backspace / Delete / Undo) invalidate any previously
        // recorded inline IME preedit byte range; drop the stale anchor so subsequent IME events
        // cannot delete or overwrite unrelated characters.
        self.ime_anchor = None;
        let clean = self.clean_draft_text(hud);
        self.clear_translation_if_empty(hud, &clean);
        self.sync_hud_counters(hud);

        let mut hint = DraftSyncHint {
            draft_text: Some(clean.clone()),
            translate_now: false,
            translate_debounced: !self.is_ime_composing(),
            limit_reached_changed: None,
        };

        // If user deleted text below `max_chars` after hitting the voice cap, re-enable voice capture.
        if self.voice_limit_reached && clean.chars().count() < max_chars {
            self.voice_limit_reached = false;
            hint.limit_reached_changed = Some(false);
        }
        let deferred_hint = self.flush_deferred_speech(hud, max_chars);
        if deferred_hint.draft_text.is_some() {
            hint.draft_text = deferred_hint.draft_text;
            hint.translate_now |= deferred_hint.translate_now;
            hint.translate_debounced |= deferred_hint.translate_debounced;
            if deferred_hint.limit_reached_changed.is_some() {
                hint.limit_reached_changed = deferred_hint.limit_reached_changed;
            }
        }
        hint
    }

    /// Reset all draft & anchor state (after Send, Clear, or reopening Speak HUD).
    pub fn clear_all(&mut self, hud: &SpeakHudHost) {
        self.ime_anchor = None;
        self.voice_anchors.clear();
        self.deferred_speech.clear();
        self.voice_limit_reached = false;
        self.cached_translation_text.clear();

        self.with_suppressed_edit(|| {
            hud.ui.set_draft_text("".into());
            hud.ui.set_preview_text("".into());
            hud.ui.set_preview_translation_text("".into());
            hud.ui.set_preview_original_text("".into());
            hud.ui.set_translation_hint("".into());
            hud.ui.set_char_count(0);
        });
    }

    /// Load existing read-only preview text into the editable draft box (e.g. when toggling
    /// auto-send OFF while text is already displayed).
    pub fn seed_from_preview(&mut self, hud: &SpeakHudHost) {
        let existing_orig = hud.ui.get_preview_original_text().to_string();
        let existing_preview = hud.ui.get_preview_text().to_string();
        let seed = if !existing_orig.is_empty() {
            existing_orig
        } else {
            existing_preview
        };
        self.cached_translation_text = hud.ui.get_preview_translation_text().to_string();
        self.voice_anchors.clear();
        self.ime_anchor = None;
        self.deferred_speech.clear();
        if hud.ui.get_draft_text().as_str() != seed.as_str() {
            self.with_suppressed_edit(|| {
                hud.ui.set_draft_text(seed.into());
            });
        }
        self.sync_hud_counters(hud);
    }

    /// Cancel and erase any uncommitted inline IME preedit text (e.g. on focus loss or Esc),
    /// then flush any speech chunks that arrived while composing so voice input is never lost.
    pub fn cancel_ime_preedit(
        &mut self,
        hud: &SpeakHudHost,
        max_chars: usize,
    ) -> DraftSyncHint {
        let had_preedit = self.ime_anchor.is_some();
        if let Some(ime) = self.ime_anchor.take() {
            self.replace_existing_range(hud, ime, "", false);
        }
        let mut hint = self.flush_deferred_speech(hud, max_chars);
        if had_preedit {
            let clean = self.clean_draft_text(hud);
            self.clear_translation_if_empty(hud, &clean);
            self.sync_hud_counters(hud);
            if hint.draft_text.is_none() {
                hint.draft_text = Some(clean.clone());
            }
            if self.voice_limit_reached && clean.chars().count() < max_chars {
                self.voice_limit_reached = false;
                hint.limit_reached_changed = Some(false);
            }
        }
        hint
    }

    pub fn on_ime_start(&mut self) {
        // Detach active streaming voice anchor so IME typing starts cleanly at caret.
        self.voice_anchors.clear();
    }

    /// Update inline IME composition (preedit) string at the active caret and highlight it as
    /// a selection so the user clearly distinguishes uncommitted pinyin/kana from committed text.
    pub fn on_ime_preedit(&mut self, hud: &SpeakHudHost, preedit: &str) {
        self.voice_anchors.clear();
        if let Some(prev) = self.ime_anchor {
            if preedit.is_empty() {
                self.replace_existing_range(hud, prev, "", false);
                self.ime_anchor = None;
            } else if let Some(next) = self.replace_existing_range(hud, prev, preedit, true) {
                self.ime_anchor = Some(next);
            } else {
                self.ime_anchor = None;
            }
        } else if !preedit.is_empty() {
            self.ime_anchor = self.insert_at_caret_or_end(hud, preedit, false, true);
        }
        self.sync_hud_counters(hud);
    }

    /// Commit finalized IME string at the current preedit range (or active caret), then flush
    /// any speech chunks that arrived while composing.
    pub fn on_ime_commit(
        &mut self,
        hud: &SpeakHudHost,
        committed: &str,
        max_chars: usize,
    ) -> DraftSyncHint {
        self.voice_anchors.clear();
        if let Some(prev) = self.ime_anchor.take() {
            self.replace_existing_range(hud, prev, committed, false);
        } else if !committed.is_empty() {
            let _ = self.insert_at_caret_or_end(hud, committed, false, false);
        }

        let mut hint = self.flush_deferred_speech(hud, max_chars);
        let clean = self.clean_draft_text(hud);
        self.clear_translation_if_empty(hud, &clean);
        self.sync_hud_counters(hud);
        hint.draft_text = Some(clean.clone());
        if !hint.translate_now {
            hint.translate_debounced = true;
        }
        if self.voice_limit_reached && clean.chars().count() < max_chars {
            self.voice_limit_reached = false;
            hint.limit_reached_changed = Some(false);
        }
        hint
    }

    /// End IME composition session: remove any leftover uncommitted preedit and flush deferred speech.
    pub fn on_ime_end(&mut self, hud: &SpeakHudHost, max_chars: usize) -> DraftSyncHint {
        let had_preedit = self.ime_anchor.is_some();
        if let Some(prev) = self.ime_anchor.take() {
            self.replace_existing_range(hud, prev, "", false);
        }
        let mut hint = self.flush_deferred_speech(hud, max_chars);
        let clean = self.clean_draft_text(hud);
        let cleared_stale = self.clear_translation_if_empty(hud, &clean);
        self.sync_hud_counters(hud);
        if (had_preedit || cleared_stale) && hint.draft_text.is_none() {
            hint.draft_text = Some(clean.clone());
        }
        if self.voice_limit_reached && clean.chars().count() < max_chars {
            self.voice_limit_reached = false;
            hint.limit_reached_changed = Some(false);
        }
        hint
    }

    /// Insert or update a streaming speech recognition chunk at the active caret (or end if unfocused).
    pub fn on_speech_chunk(
        &mut self,
        hud: &SpeakHudHost,
        session_id: u64,
        text: &str,
        is_final: bool,
        max_chars: usize,
        translation_only: bool,
    ) -> DraftSyncHint {
        let trimmed = text.trim();
        if trimmed.is_empty() && !is_final {
            return DraftSyncHint::default();
        }

        if self.is_ime_composing() {
            self.deferred_speech.push(QueuedSpeechChunk {
                session_id,
                text: trimmed.to_string(),
                is_final,
            });
            return DraftSyncHint::default();
        }

        self.apply_speech_chunk_now(hud, session_id, trimmed, is_final, max_chars, translation_only)
    }

    fn flush_deferred_speech(&mut self, hud: &SpeakHudHost, max_chars: usize) -> DraftSyncHint {
        if self.deferred_speech.is_empty() {
            return DraftSyncHint::default();
        }
        let translation_only = hud.ui.get_send_translation_only()
            && (hud.ui.get_translate_en()
                || hud.ui.get_translate_ja()
                || hud.ui.get_translate_ko());
        let chunks = std::mem::take(&mut self.deferred_speech);
        let mut combined = DraftSyncHint::default();
        for ch in chunks {
            let step = self.apply_speech_chunk_now(
                hud,
                ch.session_id,
                &ch.text,
                ch.is_final,
                max_chars,
                translation_only,
            );
            if step.draft_text.is_some() {
                combined.draft_text = step.draft_text;
            }
            combined.translate_now |= step.translate_now;
            combined.translate_debounced |= step.translate_debounced;
            if step.limit_reached_changed.is_some() {
                combined.limit_reached_changed = step.limit_reached_changed;
            }
        }
        combined
    }

    /// Keep sibling streaming voice anchors aligned after `[replaced.start..replaced.end]`
    /// is replaced with `new_len` UTF-8 bytes.
    fn shift_voice_anchors_after_replace(
        &mut self,
        replaced: ByteRange,
        new_len: usize,
        owner_session_id: Option<u64>,
    ) {
        let old_len = replaced.end - replaced.start;
        let delta = new_len as isize - old_len as isize;
        self.voice_anchors.retain_mut(|anchor| {
            if Some(anchor.session_id) == owner_session_id {
                return true;
            }
            if anchor.range.end <= replaced.start {
                true
            } else if anchor.range.start >= replaced.end {
                anchor.range.start = (anchor.range.start as isize + delta) as usize;
                anchor.range.end = (anchor.range.end as isize + delta) as usize;
                true
            } else {
                // Overlapped an edited region; drop stale anchor so it won't corrupt text.
                false
            }
        });
    }

    fn apply_speech_chunk_now(
        &mut self,
        hud: &SpeakHudHost,
        session_id: u64,
        trimmed: &str,
        is_final: bool,
        max_chars: usize,
        translation_only: bool,
    ) -> DraftSyncHint {
        let mut hint = DraftSyncHint::default();

        if trimmed.is_empty() {
            if is_final {
                if let Some(idx) = self
                    .voice_anchors
                    .iter()
                    .position(|a| a.session_id == session_id)
                {
                    let anchor = self.voice_anchors.remove(idx);
                    if self
                        .replace_existing_range(hud, anchor.range, "", false)
                        .is_some()
                    {
                        self.shift_voice_anchors_after_replace(anchor.range, 0, None);
                    }
                    let clean = self.clean_draft_text(hud);
                    self.clear_translation_if_empty(hud, &clean);
                    self.sync_hud_counters(hud);
                    if self.voice_limit_reached
                        && (translation_only || clean.chars().count() < max_chars)
                    {
                        self.voice_limit_reached = false;
                        hint.limit_reached_changed = Some(false);
                    }
                    hint.draft_text = Some(clean);
                    hint.translate_now = true;
                }
            }
            return hint;
        }

        let existing_idx = self
            .voice_anchors
            .iter()
            .position(|a| a.session_id == session_id);
        let updated_range = if let Some(idx) = existing_idx {
            let old_range = self.voice_anchors[idx].range;
            let cur = hud.ui.get_draft_text().to_string();
            let replacement =
                format_voice_segment_with_leading_space(&cur, old_range.start, trimmed);
            if let Some(new_range) =
                self.replace_existing_range(hud, old_range, &replacement, false)
            {
                self.shift_voice_anchors_after_replace(
                    old_range,
                    new_range.end - new_range.start,
                    Some(session_id),
                );
                Some(new_range)
            } else {
                // Stale anchor range; drop it and fall back to inserting at caret/end.
                self.voice_anchors.remove(idx);
                let before_len = hud.ui.get_draft_text().len();
                let inserted = self.insert_at_caret_or_end(hud, trimmed, true, false);
                if let Some(new_range) = inserted {
                    let after_len = hud.ui.get_draft_text().len();
                    let new_len = new_range.end - new_range.start;
                    let old_len = before_len.saturating_add(new_len).saturating_sub(after_len);
                    self.shift_voice_anchors_after_replace(
                        ByteRange {
                            start: new_range.start,
                            end: new_range.start + old_len,
                        },
                        new_len,
                        Some(session_id),
                    );
                }
                inserted
            }
        } else {
            let before_len = hud.ui.get_draft_text().len();
            let inserted = self.insert_at_caret_or_end(hud, trimmed, true, false);
            if let Some(new_range) = inserted {
                let after_len = hud.ui.get_draft_text().len();
                let new_len = new_range.end - new_range.start;
                let old_len = before_len.saturating_add(new_len).saturating_sub(after_len);
                self.shift_voice_anchors_after_replace(
                    ByteRange {
                        start: new_range.start,
                        end: new_range.start + old_len,
                    },
                    new_len,
                    Some(session_id),
                );
            }
            inserted
        };

        if is_final {
            // Only retire this session's anchor so concurrent newer sessions keep theirs intact.
            self.voice_anchors.retain(|a| a.session_id != session_id);
            hint.translate_now = true;
        } else if let Some(range) = updated_range {
            if let Some(anchor) = self
                .voice_anchors
                .iter_mut()
                .find(|a| a.session_id == session_id)
            {
                anchor.range = range;
            } else {
                self.voice_anchors.push(VoiceAnchor { session_id, range });
            }
        }

        let clean = self.clean_draft_text(hud);
        self.clear_translation_if_empty(hud, &clean);
        self.sync_hud_counters(hud);
        hint.draft_text = Some(clean.clone());

        if translation_only {
            if self.voice_limit_reached {
                self.voice_limit_reached = false;
                hint.limit_reached_changed = Some(false);
            }
        } else if clean.chars().count() >= max_chars {
            if !self.voice_limit_reached {
                self.voice_limit_reached = true;
                hint.limit_reached_changed = Some(true);
            }
        }
        hint
    }

    fn with_suppressed_edit<R>(&self, f: impl FnOnce() -> R) -> R {
        let prev = self.suppress_edit_callback.replace(true);
        let res = f();
        self.suppress_edit_callback.set(prev);
        res
    }

    /// Replace an already-known valid UTF-8 byte range `[range.start..range.end]` inside `draft_text`.
    /// Preserves caret at the end of `replacement` (or selects `replacement` if `select_result` is true).
    fn replace_existing_range(
        &self,
        hud: &SpeakHudHost,
        range: ByteRange,
        replacement: &str,
        select_result: bool,
    ) -> Option<ByteRange> {
        let cur = hud.ui.get_draft_text().to_string();
        if !range.is_valid_in(&cur) {
            return None;
        }

        if hud.ui.invoke_draft_has_focus() {
            self.with_suppressed_edit(|| {
                hud.ui
                    .invoke_set_draft_selection(range.start as i32, range.end as i32);
                if replacement.is_empty() {
                    if range.start < range.end {
                        let bs = SharedString::from(Key::Backspace);
                        hud.surface.inject_key_pressed(bs.clone());
                        hud.surface.inject_key_released(bs);
                    }
                } else {
                    let s = SharedString::from(replacement);
                    hud.surface.inject_key_pressed(s.clone());
                    hud.surface.inject_key_released(s);
                    if select_result {
                        let new_end = range.start + replacement.len();
                        hud.ui
                            .invoke_set_draft_selection(range.start as i32, new_end as i32);
                    }
                }
            });
        } else {
            let mut next = cur;
            next.replace_range(range.start..range.end, replacement);
            self.with_suppressed_edit(|| {
                hud.ui.set_draft_text(next.into());
            });
        }

        Some(ByteRange {
            start: range.start,
            end: range.start + replacement.len(),
        })
    }

    /// Insert `text` at the live `TextInput` caret (replacing any active selection) when focused,
    /// or append to the end of `draft_text` when unfocused.
    ///
    /// Uses an ephemeral Private-Use-Area sentinel within the same pre-render frame to discover
    /// the exact UTF-8 byte offset of the caret without any visual flash.
    fn insert_at_caret_or_end(
        &self,
        hud: &SpeakHudHost,
        text: &str,
        voice_spacing: bool,
        select_result: bool,
    ) -> Option<ByteRange> {
        if text.is_empty() {
            return None;
        }

        if hud.ui.invoke_draft_has_focus() {
            let cur = hud.ui.get_draft_text().to_string();
            let sentinel = pick_unused_sentinel(&cur);
            let sentinel_str = sentinel.to_string();

            let mut inserted_range = None;
            self.with_suppressed_edit(|| {
                let s_key = SharedString::from(sentinel_str.as_str());
                hud.surface.inject_key_pressed(s_key.clone());
                hud.surface.inject_key_released(s_key);

                let with_sentinel = hud.ui.get_draft_text().to_string();
                if let Some(start) = with_sentinel.find(sentinel) {
                    let sentinel_end = start + sentinel.len_utf8();
                    let final_text = if voice_spacing {
                        format_voice_segment_with_leading_space(&with_sentinel, start, text)
                    } else {
                        text.to_string()
                    };
                    hud.ui
                        .invoke_set_draft_selection(start as i32, sentinel_end as i32);
                    let rep_key = SharedString::from(final_text.as_str());
                    hud.surface.inject_key_pressed(rep_key.clone());
                    hud.surface.inject_key_released(rep_key);
                    let end = start + final_text.len();
                    if select_result {
                        hud.ui.invoke_set_draft_selection(start as i32, end as i32);
                    }
                    inserted_range = Some(ByteRange { start, end });
                }
            });
            return inserted_range;
        }

        // Unfocused fallback: append to end of draft (e.g. player speaking while focused on VRChat).
        let mut cur = hud.ui.get_draft_text().to_string();
        let start = cur.len();
        let final_text = if voice_spacing {
            format_voice_segment_with_leading_space(&cur, start, text)
        } else {
            text.to_string()
        };
        cur.push_str(&final_text);
        let end = cur.len();
        self.with_suppressed_edit(|| {
            hud.ui.set_draft_text(cur.into());
        });
        Some(ByteRange { start, end })
    }
}

fn pick_unused_sentinel(haystack: &str) -> char {
    for code in 0xE000u32..=0xE0FFu32 {
        if let Some(ch) = char::from_u32(code) {
            if !haystack.contains(ch) {
                return ch;
            }
        }
    }
    '\u{F8FF}'
}

fn format_voice_segment_with_leading_space(full_text: &str, insert_at: usize, seg: &str) -> String {
    if seg.is_empty() || insert_at == 0 || !full_text.is_char_boundary(insert_at) {
        return seg.to_string();
    }
    let prev_ascii = full_text[..insert_at]
        .chars()
        .last()
        .map_or(false, |c| c.is_ascii_alphanumeric());
    let next_ascii = seg
        .chars()
        .next()
        .map_or(false, |c| c.is_ascii_alphanumeric());
    if prev_ascii && next_ascii {
        let mut out = String::with_capacity(seg.len() + 1);
        out.push(' ');
        out.push_str(seg);
        out
    } else {
        seg.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vrc_render::VrcSlintPlatform;

    fn make_editable_hud() -> (SpeakHudHost, SpeakDraftEditor) {
        let _ = VrcSlintPlatform::install();
        let mut hud = SpeakHudHost::new(840, 350).expect("create SpeakHudHost");
        hud.ui.set_editable_mode(true);
        hud.ui.set_auto_send(false);
        hud.ui.set_locked(false);
        let _ = hud.surface.render_if_needed();
        hud.surface.inject_window_active(true);
        hud.ui.invoke_focus_draft();
        let suppress = Rc::new(Cell::new(false));
        let editor = SpeakDraftEditor::new(suppress);
        (hud, editor)
    }

    #[test]
    fn ime_preedit_replaces_in_place_and_commits_cleanly() {
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_draft_text("今天去吃饭".into());
        // Place caret after "今天" (byte offset 6)
        hud.ui.invoke_set_draft_selection(6, 6);

        editor.on_ime_start();
        editor.on_ime_preedit(&hud, "xiang");
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天xiang去吃饭");
        assert_eq!(editor.clean_draft_text(&hud), "今天去吃饭");

        editor.on_ime_preedit(&hud, "xiang'chi");
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天xiang'chi去吃饭");

        let hint = editor.on_ime_commit(&hud, "想吃火锅", 144);
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天想吃火锅去吃饭");
        assert!(!editor.is_ime_composing());
        assert_eq!(hint.draft_text.as_deref(), Some("今天想吃火锅去吃饭"));
        assert!(hint.translate_debounced);
    }

    #[test]
    fn voice_inserts_at_caret_replaces_selection_and_updates_partial_in_place() {
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_draft_text("今天想去吃烤肉吗".into());
        // Select "烤肉" (bytes 15..21)
        let start = "今天想去吃".len() as i32;
        let end = "今天想去吃烤肉".len() as i32;
        hud.ui.invoke_set_draft_selection(start, end);

        let h1 = editor.on_speech_chunk(&hud, 1, "火", false, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天想去吃火吗");
        assert!(!h1.translate_now);

        let h2 = editor.on_speech_chunk(&hud, 1, "火锅", true, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天想去吃火锅吗");
        assert!(h2.translate_now);

        // Follow-up utterance continues right after "火锅"
        let h3 = editor.on_speech_chunk(&hud, 2, "或者串串", true, 144, false);
        assert_eq!(
            hud.ui.get_draft_text().as_str(),
            "今天想去吃火锅或者串串吗"
        );
        assert!(h3.translate_now);
    }

    #[test]
    fn manual_edit_detaches_active_voice_anchor_without_overwriting_typing() {
        let (hud, mut editor) = make_editable_hud();
        let _ = editor.on_speech_chunk(&hud, 10, "你好", false, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "你好");

        // User manually types "世界" while partial is still open
        let s = SharedString::from("世界");
        hud.surface.inject_key_pressed(s.clone());
        hud.surface.inject_key_released(s);
        let _ = editor.on_user_edited(&hud, 144);
        assert_eq!(hud.ui.get_draft_text().as_str(), "你好世界");

        // Subsequent late update from session 10 must not overwrite "世界"
        let _ = editor.on_speech_chunk(&hud, 10, "呀", true, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "你好世界呀");
    }

    #[test]
    fn unfocused_voice_appends_to_end_with_ascii_spacing() {
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_draft_text("Hello".into());
        hud.ui.invoke_clear_draft_focus();

        let _ = editor.on_speech_chunk(&hud, 1, "VRChat", true, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "Hello VRChat");
    }

    #[test]
    fn ime_cancel_removes_preedit_cleanly() {
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_draft_text("测试".into());
        let end = "测试".len() as i32;
        hud.ui.invoke_set_draft_selection(end, end);

        editor.on_ime_start();
        editor.on_ime_preedit(&hud, "ceshi");
        assert_eq!(hud.ui.get_draft_text().as_str(), "测试ceshi");

        editor.on_ime_end(&hud, 144);
        assert_eq!(hud.ui.get_draft_text().as_str(), "测试");
    }

    #[test]
    fn auto_send_empty_box_arms_input_and_disarms_when_speech_arrives() {
        let _ = VrcSlintPlatform::install();
        let mut hud = SpeakHudHost::new(840, 350).expect("create SpeakHudHost");
        hud.ui.set_editable_mode(true);
        hud.ui.set_auto_send(true);
        hud.ui.set_locked(false);
        hud.ui.set_preview_text("".into());
        let _ = hud.surface.render_if_needed();

        // While auto-send is ON and box is empty, user can focus the editor to arm typing
        hud.surface.inject_window_active(true);
        hud.ui.invoke_focus_draft();
        assert!(hud.ui.invoke_draft_has_focus());

        // Typing into the armed box accepts text immediately
        let s = SharedString::from("a");
        hud.surface.inject_key_pressed(s.clone());
        hud.surface.inject_key_released(s);
        assert_eq!(hud.ui.get_draft_text().as_str(), "a");

        // Reset back to empty armed auto-send, then simulate incoming speech preview
        hud.ui.set_draft_text("".into());
        hud.ui.set_preview_text("正在识别的语音".into());
        hud.ui.invoke_clear_draft_focus();
        let _ = hud.surface.render_if_needed();
        assert!(!hud.ui.invoke_draft_has_focus());

        // Once speech text is present under auto-send, typing must not edit draft_text
        let b = SharedString::from("b");
        hud.surface.inject_key_pressed(b.clone());
        hud.surface.inject_key_released(b);
        assert_eq!(hud.ui.get_draft_text().as_str(), "");
    }

    /// Bug #4: Overlapping STT sessions (a finishing utterance and a newly started one)
    /// must update their own ranges independently without duplicating text or wiping the
    /// newer session's anchor.
    #[test]
    fn overlapping_stt_sessions_do_not_duplicate_or_drop_each_others_anchors() {
        let (hud, mut editor) = make_editable_hud();

        let _ = editor.on_speech_chunk(&hud, 1, "今天天气", false, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天天气");

        // Utterance 2 starts while utterance 1 is still finishing.
        let _ = editor.on_speech_chunk(&hud, 2, "真好", false, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天天气真好");

        // Utterance 1 delivers its late final result -> should replace "今天天气" in place
        // and leave session 2's anchor intact.
        let _ = editor.on_speech_chunk(&hud, 1, "今天天气不错。", true, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天天气不错。真好");

        // Utterance 2 delivers its final result -> should replace "真好" in place.
        let _ = editor.on_speech_chunk(&hud, 2, "真好啊", true, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "今天天气不错。真好啊");
    }

    #[test]
    fn cancel_ime_preedit_flushes_deferred_speech_and_user_edit_clears_stale_ime_anchor() {
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_draft_text("前缀".into());
        let end = "前缀".len() as i32;
        hud.ui.invoke_set_draft_selection(end, end);

        // User begins IME composition while speech arrives -> speech is deferred.
        editor.on_ime_preedit(&hud, "nihao");
        assert!(editor.is_ime_composing());
        let _ = editor.on_speech_chunk(&hud, 1, "语音不丢", true, 144, false);

        // Focus loss cancels preedit ("nihao"), but must flush deferred speech instead of dropping it.
        let hint = editor.cancel_ime_preedit(&hud, 144);
        assert!(!editor.is_ime_composing());
        assert_eq!(hud.ui.get_draft_text().as_str(), "前缀语音不丢");
        assert_eq!(hint.draft_text.as_deref(), Some("前缀语音不丢"));

        // Direct user edit while an IME anchor exists must invalidate the stale anchor.
        editor.on_ime_preedit(&hud, "abc");
        assert!(editor.is_ime_composing());
        hud.ui.set_draft_text("手动粘贴覆盖".into());
        let _ = editor.on_user_edited(&hud, 144);
        assert!(!editor.is_ime_composing());
        // Cancelling afterwards must leave the pasted text untouched.
        let _ = editor.cancel_ime_preedit(&hud, 144);
        assert_eq!(hud.ui.get_draft_text().as_str(), "手动粘贴覆盖");
    }

    #[test]
    fn deleting_all_draft_text_resets_char_count_and_clears_stale_translation() {
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_translate_en(true);
        hud.ui.set_send_translation_only(false);
        hud.ui.set_draft_text("你好".into());
        hud.ui.set_preview_translation_text("Hello".into());
        hud.ui.set_translation_hint("旧提示".into());
        editor.set_cached_translation("Hello".into());
        editor.sync_hud_counters(&hud);
        assert_eq!(hud.ui.get_char_count(), "Hello".len() as i32 + 1 + 2);

        // User selects all and deletes draft text.
        hud.ui.set_draft_text("".into());
        let _ = editor.on_user_edited(&hud, 144);
        assert_eq!(hud.ui.get_char_count(), 0);
        assert_eq!(hud.ui.get_preview_translation_text().as_str(), "");
        assert_eq!(hud.ui.get_translation_hint().as_str(), "");
    }

    #[test]
    fn empty_final_retracts_streaming_partial_from_draft_and_resets_counter() {
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_translate_en(true);
        hud.ui.set_send_translation_only(false);
        editor.set_cached_translation("Old".into());

        let _ = editor.on_speech_chunk(&hud, 7, "误识别", false, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "误识别");
        assert!(hud.ui.get_char_count() > 0);

        let hint = editor.on_speech_chunk(&hud, 7, "", true, 144, false);
        assert_eq!(hud.ui.get_draft_text().as_str(), "");
        assert_eq!(hint.draft_text.as_deref(), Some(""));
        assert!(hint.translate_now);
        assert_eq!(hud.ui.get_char_count(), 0);
        assert_eq!(hud.ui.get_preview_translation_text().as_str(), "");
    }

    #[test]
    fn cancelling_ime_preedit_over_selected_text_clears_stale_translation_and_syncs_empty() {
        // (a) Esc ends IME directly while preedit replaces the entire previous draft.
        let (hud, mut editor) = make_editable_hud();
        hud.ui.set_translate_en(true);
        hud.ui.set_send_translation_only(false);
        hud.ui.set_draft_text("你好".into());
        hud.ui.set_preview_translation_text("Hello".into());
        hud.ui.set_translation_hint("旧提示".into());
        editor.set_cached_translation("Hello".into());
        hud.ui.invoke_set_draft_selection(0, "你好".len() as i32);

        editor.on_ime_preedit(&hud, "ni");
        let hint = editor.on_ime_end(&hud, 144);
        assert_eq!(hud.ui.get_draft_text().as_str(), "");
        assert_eq!(hud.ui.get_char_count(), 0);
        assert_eq!(hud.ui.get_preview_translation_text().as_str(), "");
        assert_eq!(hud.ui.get_translation_hint().as_str(), "");
        assert_eq!(hint.draft_text.as_deref(), Some(""));

        // (b) Backspace empties preedit via on_ime_preedit("") before on_ime_end fires.
        hud.ui.set_draft_text("你好".into());
        hud.ui.set_preview_translation_text("Hello".into());
        hud.ui.set_translation_hint("旧提示".into());
        editor.set_cached_translation("Hello".into());
        hud.ui.invoke_set_draft_selection(0, "你好".len() as i32);

        editor.on_ime_preedit(&hud, "ni");
        editor.on_ime_preedit(&hud, "");
        assert!(!editor.is_ime_composing());
        let hint = editor.on_ime_end(&hud, 144);
        assert_eq!(hud.ui.get_draft_text().as_str(), "");
        assert_eq!(hud.ui.get_char_count(), 0);
        assert_eq!(hud.ui.get_preview_translation_text().as_str(), "");
        assert_eq!(hud.ui.get_translation_hint().as_str(), "");
        assert_eq!(hint.draft_text.as_deref(), Some(""));

        // (c) Focus loss cancels preedit via cancel_ime_preedit.
        hud.ui.set_draft_text("你好".into());
        hud.ui.set_preview_translation_text("Hello".into());
        hud.ui.set_translation_hint("旧提示".into());
        editor.set_cached_translation("Hello".into());
        hud.ui.invoke_set_draft_selection(0, "你好".len() as i32);

        editor.on_ime_preedit(&hud, "ni");
        let hint = editor.cancel_ime_preedit(&hud, 144);
        assert_eq!(hud.ui.get_draft_text().as_str(), "");
        assert_eq!(hud.ui.get_char_count(), 0);
        assert_eq!(hud.ui.get_preview_translation_text().as_str(), "");
        assert_eq!(hud.ui.get_translation_hint().as_str(), "");
        assert_eq!(hint.draft_text.as_deref(), Some(""));
    }

    #[test]
    fn normal_ime_commit_followed_by_ime_end_does_not_emit_redundant_sync() {
        let (hud, mut editor) = make_editable_hud();
        editor.on_ime_preedit(&hud, "nihao");
        let commit_hint = editor.on_ime_commit(&hud, "你好", 144);
        assert_eq!(commit_hint.draft_text.as_deref(), Some("你好"));
        assert!(commit_hint.translate_debounced);

        let end_hint = editor.on_ime_end(&hud, 144);
        assert_eq!(end_hint.draft_text, None);
        assert!(!end_hint.translate_now);
        assert!(!end_hint.translate_debounced);
    }
}
