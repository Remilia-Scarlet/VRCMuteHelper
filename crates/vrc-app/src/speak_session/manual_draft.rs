//! Editor snapshot, per-session voice anchors, and cache validity independent of the UI thread.

use super::{
    SpeakPolicy, SpeakUiUpdate,
    chatbox::{ChatboxUtterance, aggregate_draft, format_grouped_translations_only},
    translation::JobId,
};
use std::time::Duration;
use tokio::time::Instant;
use vrc_core::DesktopEditTranslateMode;
#[cfg(test)]
use vrc_core::SpeakProviderConfig;

/// Debounce delay after manual typing stops before triggering live re-translation preview.
const MANUAL_EDIT_TRANSLATE_DEBOUNCE: Duration = Duration::from_millis(600);

/// Scheduling is exclusive; cached translations can remain visible during a new request.
#[derive(Default)]
enum Schedule {
    #[default]
    Idle,
    Waiting(Instant),
    Running(JobId),
}

/// A policy refresh bypasses cached coverage; restoring text must not trigger a network call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DraftTrigger {
    Refresh,
    Immediate,
    Debounce,
    Restore,
}

/// The coordinator executes these effects after the draft has updated its own state.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DraftAction {
    None,
    Clear,
    OnSendOnly,
    Cached,
    Translate,
    Debounce,
}

#[derive(Default)]
pub(super) struct ManualDraft {
    text: String,
    original: String,
    translations: Vec<(&'static str, String)>,
    dirty: bool,
    schedule: Schedule,
    partials: Vec<(u64, String)>,
}

impl ManualDraft {
    /// Retired ASR streams cannot finalize their partials; existing text previews stay valid.
    pub(super) fn clear_partials(&mut self) {
        self.partials.clear();
    }

    pub(super) fn invalidate(&mut self) {
        self.cancel_preview();
        self.original.clear();
        self.translations.clear();
        self.dirty = !self.text.trim().is_empty();
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn dirty(&self) -> bool {
        self.dirty
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.schedule {
            Schedule::Waiting(at) => Some(at),
            _ => None,
        }
    }

    pub(super) fn translating(&self) -> bool {
        matches!(self.schedule, Schedule::Running(_))
    }

    pub(super) fn cancel_preview(&mut self) {
        self.schedule = Schedule::Idle;
    }

    pub(super) fn started(&mut self, id: JobId) {
        self.schedule = Schedule::Running(id);
    }

    /// A changed snapshot invalidates the pending job even when the editor requests no new work.
    pub(super) fn replace(&mut self, text: String) -> bool {
        let changed = self.text.trim() != text.trim();
        self.text = text;
        if changed {
            self.cancel_preview();
        }
        changed
    }

    /// Re-evaluate cached coverage after an edit, or force a refresh on a policy change.
    pub(super) fn plan_translation(
        &mut self,
        policy: &SpeakPolicy,
        trigger: DraftTrigger,
        now: Instant,
    ) -> DraftAction {
        if !policy.targets().any() || self.text.trim().is_empty() {
            self.invalidate();
            self.dirty = false;
            return DraftAction::Clear;
        }
        if policy.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
            self.invalidate();
            return DraftAction::OnSendOnly;
        }
        if trigger != DraftTrigger::Refresh && self.covers(policy, self.text.trim()) {
            self.cancel_preview();
            return DraftAction::Cached;
        }
        self.dirty = true;
        if matches!(trigger, DraftTrigger::Immediate | DraftTrigger::Refresh) {
            self.cancel_preview();
            DraftAction::Translate
        } else if trigger == DraftTrigger::Debounce {
            self.schedule = Schedule::Waiting(now + MANUAL_EDIT_TRANSLATE_DEBOUNCE);
            DraftAction::Debounce
        } else {
            DraftAction::None
        }
    }

    pub(super) fn apply(&mut self, id: JobId, group: &[ChatboxUtterance]) -> bool {
        if !matches!(self.schedule, Schedule::Running(current) if current == id) {
            return false;
        }
        self.cancel_preview();
        let draft = aggregate_draft(group);
        self.original = draft.orig;
        self.translations = draft.translations;
        self.dirty = self.translations.is_empty();
        true
    }

    pub(super) fn speech(&mut self, ev_session_id: u64, stt: vrc_speech::SttEvent) -> String {
        let trimmed = stt.text.trim().to_string();
        if stt.is_final {
            self.partials.retain(|(sid, _)| *sid != ev_session_id);
        } else if !trimmed.is_empty() {
            if let Some((_, existing)) = self
                .partials
                .iter_mut()
                .find(|(sid, _)| *sid == ev_session_id)
            {
                *existing = trimmed.clone();
            } else {
                self.partials.push((ev_session_id, trimmed.clone()));
            }
        }
        trimmed
    }

    pub(super) fn take_partial(&mut self, session: u64) -> Option<String> {
        let index = self.partials.iter().position(|(id, _)| *id == session)?;
        Some(self.partials.remove(index).1)
    }

    fn ordered_translations(&self, policy: &SpeakPolicy) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for code in policy.targets().enabled_codes() {
            if let Some((_, text)) = self.translations.iter().find(|(c, _)| *c == code) {
                let t = text.trim();
                if !t.is_empty() {
                    out.push((code, t.to_string()));
                }
            }
        }
        out
    }

    fn covers(&self, policy: &SpeakPolicy, orig_trimmed: &str) -> bool {
        if self.dirty || self.original != orig_trimmed {
            return false;
        }
        policy.targets().enabled_codes().iter().all(|code| {
            self.translations
                .iter()
                .any(|(c, t)| c == code && !t.trim().is_empty())
        })
    }

    fn compute_manual_char_count(&self, policy: &SpeakPolicy, translation_text: &str) -> usize {
        if policy.translation_only() {
            translation_text.chars().count()
        } else if !translation_text.is_empty() && !self.text.is_empty() {
            translation_text.chars().count() + 1 + self.text.chars().count()
        } else if !translation_text.is_empty() {
            translation_text.chars().count()
        } else {
            self.text.chars().count()
        }
    }

    pub(super) fn confirmation(&self, snapshot: &str, policy: &SpeakPolicy) -> ChatboxUtterance {
        let cached = if self.covers(policy, snapshot) {
            self.ordered_translations(policy)
        } else {
            Vec::new()
        };
        ChatboxUtterance::new(snapshot, &cached)
    }

    pub(super) fn render(
        &self,
        policy: &SpeakPolicy,
        generation: u64,
        hint: String,
    ) -> SpeakUiUpdate {
        let ordered = self.ordered_translations(policy);
        let trans_u = ChatboxUtterance::new("", &ordered);
        let translation_text = format_grouped_translations_only(std::slice::from_ref(&trans_u));
        let char_count = self.compute_manual_char_count(policy, &translation_text);
        SpeakUiUpdate::ManualTranslationPreview {
            generation,
            translation_text,
            hint,
            char_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editing_replaces_deadline_and_on_send_only_cancels_preview() {
        let mut draft = ManualDraft::default();
        let mut policy = SpeakPolicy::new(
            SpeakProviderConfig {
                translate_en: true,
                ..Default::default()
            },
            144,
            false,
        );
        policy.edit_translate_mode = DesktopEditTranslateMode::AutoDebounce;
        let now = Instant::now();
        draft.replace("初稿".into());
        assert_eq!(
            draft.plan_translation(&policy, DraftTrigger::Debounce, now),
            DraftAction::Debounce
        );
        draft.replace("新内容".into());
        let later = now + Duration::from_millis(200);
        draft.plan_translation(&policy, DraftTrigger::Debounce, later);
        assert_eq!(
            draft.deadline(),
            Some(later + MANUAL_EDIT_TRANSLATE_DEBOUNCE)
        );
        draft.started(JobId(1));
        assert!(draft.deadline().is_none());
        policy.edit_translate_mode = DesktopEditTranslateMode::OnSendOnly;
        assert_eq!(
            draft.plan_translation(&policy, DraftTrigger::Refresh, later),
            DraftAction::OnSendOnly
        );
        assert!(!draft.apply(JobId(1), &[]));
        assert_eq!(draft.text(), "新内容");
    }

    #[test]
    fn latest_result_only_and_ime_snapshot_must_match() {
        let mut draft = ManualDraft {
            schedule: Schedule::Running(JobId(2)),
            ..Default::default()
        };
        let policy = SpeakPolicy::new(
            SpeakProviderConfig {
                translate_en: true,
                ..Default::default()
            },
            144,
            false,
        );
        assert!(!draft.apply(JobId(1), &[]));
        assert!(draft.apply(
            JobId(2),
            &[ChatboxUtterance::new("你好", &[("en", "hello".into())])]
        ));
        assert!(
            draft
                .confirmation("你好呀", &policy)
                .translations
                .is_empty()
        );
        assert_eq!(draft.confirmation("你好", &policy).translations.len(), 1);
        draft.invalidate();
        assert!(draft.original.is_empty() && draft.translations.is_empty());
        assert!(!draft.translating() && draft.deadline().is_none());
        assert!(draft.confirmation("你好", &policy).translations.is_empty());
    }
}
