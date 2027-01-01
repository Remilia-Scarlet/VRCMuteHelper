//! Coordinate preview requests, ordered confirmations, privacy checks and retry recovery.

use super::{
    SpeakSessionManager, SpeakUiUpdate,
    chatbox::{self, ChatboxUtterance, aggregate_draft, format_grouped_orig_only, truncate_chars},
    translation::{JobId, RetryTarget, SpeakTranslateOutcome, TranslationPurpose},
};
use tracing::warn;

impl SpeakSessionManager {
    pub(super) fn translation_error(&mut self, detail: Option<String>) {
        self.record_translation_error(detail, true);
    }

    pub(super) fn record_translation_error(
        &mut self,
        detail: Option<String>,
        update_preview: bool,
    ) {
        let status_text = self.translation_failed_status_text();
        let detail = detail
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "文本翻译失败，请检查模型配置或网络状态".to_string());
        self.translations.error = Some(detail.clone());
        if update_preview {
            if self.policy.manual_edit_active() {
                self.emit_manual_translation_preview(status_text.to_string());
            } else {
                self.emit_transcript();
            }
        }
        self.emit_status_with_detail(status_text, 3, self.recognition.speech_open(), detail);
    }

    fn restore_failed_group(
        &mut self,
        job_id: JobId,
        target: RetryTarget,
        group: Vec<ChatboxUtterance>,
        error_detail: Option<String>,
    ) {
        if let (RetryTarget::Speech(first), false) = (target, self.policy.manual_edit_active()) {
            // Do not put failures in the STT buffer: a later auto-final drains it.
            self.preview.restore(first, group);
        } else {
            // The editor has optimistically cleared the confirmed snapshot. Never replace
            // a newer draft with this older one; the controller waits for an empty editor.
            let _ = self.ui_tx.send(SpeakUiUpdate::RetryManualDraft {
                job_id: job_id.0,
                text: format_grouped_orig_only(&group),
            });
        }
        self.translation_error(error_detail);
    }

    pub(super) fn finish_send(
        &mut self,
        job: Option<(JobId, RetryTarget)>,
        orig: &str,
        translations: &[(&'static str, String)],
    ) -> bool {
        self.finish_group(job, vec![ChatboxUtterance::new(orig, translations)], None)
    }

    fn finish_group(
        &mut self,
        job: Option<(JobId, RetryTarget)>,
        group: Vec<ChatboxUtterance>,
        error_detail: Option<String>,
    ) -> bool {
        let mut text = aggregate_draft(&group);
        let history_orig = text.orig.clone();
        // A later settings change must never relax privacy for an in-flight confirmation.
        let translation_only = self.policy.translation_only()
            || job.and_then(|(id, _)| self.outbox.translation_only(id)) == Some(true);
        if translation_only {
            text.translations = chatbox::completed_translations(&group, self.policy.max_chars);
            if text.translations.is_empty() {
                self.outbox.finish(job.map(|j| j.0), None, String::new(), false);
                let (id, target) = job.unwrap_or_else(|| {
                    (self.translations.allocate(), self.retry_target(group.len()))
                });
                self.restore_failed_group(id, target, group, error_detail);
                return false;
            }
            text.orig.clear();
        }
        self.outbox
            .finish(job.map(|j| j.0), Some(text), history_orig, translation_only);
        true
    }

    pub(super) fn handle_send_manual_draft(&mut self, text: String) {
        let snapshot = text.trim();
        if snapshot.is_empty() {
            return;
        }
        // The final edit/IME commit may not have reached SyncManualDraft yet.
        self.confirm_group(vec![self.manual.confirmation(snapshot, &self.policy)]);
    }

    pub(super) fn handle_send_text(&mut self, text: String) {
        let snapshot = text.trim();
        if snapshot.is_empty() || !self.capture.listening() {
            return;
        }
        match self
            .preview
            .confirmation(snapshot, &self.policy, self.limit_reached)
        {
            Some(group) => self.confirm_group(group),
            None => self.emit_transcript(),
        }
    }

    fn confirm_group(&mut self, group: Vec<ChatboxUtterance>) {
        let only = self.policy.translation_only();
        let targets = self.policy.targets();
        // Translate whenever any sentence in the group is missing any enabled target language.
        let translate = targets.any()
            && group
                .iter()
                .any(|u| !chatbox::missing_codes_for(u, targets).is_empty());
        if translate && only && !self.translations.available() && !self.policy.manual_edit_active()
        {
            self.translation_error(Some(
                "未配置可用翻译模型或 API Key，请前往「设置 -> 模型设置」检查".to_string(),
            ));
            return;
        }
        self.reset_recognition();
        self.clear_drafts();
        self.usage.publish_snapshot(false);
        if translate {
            self.start_confirmation(group);
        } else {
            self.finish_group(None, group, None);
            self.emit_status("待命", 0, false);
        }
    }

    fn retry_target(&mut self, count: usize) -> RetryTarget {
        if self.policy.manual_edit_active() {
            RetryTarget::Editor
        } else {
            RetryTarget::Speech(self.preview.reserve(count))
        }
    }

    fn start_confirmation(&mut self, group: Vec<ChatboxUtterance>) {
        let target = self.retry_target(group.len());
        self.start_translation(
            TranslationPurpose::ConfirmedSend(target),
            group,
            self.policy.targets().enabled_codes(),
        );
    }

    pub(super) fn start_translation(
        &mut self,
        purpose: TranslationPurpose,
        group: Vec<ChatboxUtterance>,
        codes: Vec<&'static str>,
    ) {
        let job_id = self.translations.allocate();
        match self
            .translations
            .spawn(job_id, self.generation, purpose, group, codes)
        {
            Ok(Some(cancel)) => self
                .outbox
                .reserve(job_id, self.policy.translation_only(), cancel),
            Ok(None) => {
                if purpose == TranslationPurpose::ManualPreview {
                    self.manual.started(job_id);
                    self.emit_manual_translation_preview("正在翻译...".into());
                }
            }
            Err(group) => {
                warn!("Speak translation unavailable");
                let missing_detail = Some(
                    "未配置可用翻译模型或 API Key，请前往「设置 -> 模型设置」检查".to_string(),
                );
                if let TranslationPurpose::ConfirmedSend(target) = purpose {
                    if self.policy.translation_only() {
                        self.restore_failed_group(job_id, target, group, missing_detail);
                    } else {
                        self.finish_group(None, group, None);
                        self.record_translation_error(missing_detail, false);
                    }
                } else {
                    self.translation_error(missing_detail);
                }
                return;
            }
        }
        if !self.recognition.speech_open()
            && !self.recognition.retry().is_fatal()
            && !self.limit_reached
        {
            self.emit_status("翻译中", 1, false);
        }
    }

    pub(super) fn handle_translate_outcome(&mut self, outcome: SpeakTranslateOutcome) {
        // Billing survives cancellation and stays attached to the model that did the work.
        for (model, usage) in outcome.usage {
            self.usage.record_token_usage_for_model(usage, &model);
        }
        if !matches!(outcome.purpose, TranslationPurpose::ConfirmedSend(_))
            && !self
                .translations
                .complete_preview(outcome.job_id, outcome.generation)
        {
            return;
        }
        match outcome.purpose {
            TranslationPurpose::ConfirmedSend(target) => {
                // Confirmations outlive recognition generations but not explicit queue resets.
                if self.outbox.translation_only(outcome.job_id).is_none() {
                    return;
                }
                let last_error = outcome.last_error.clone();
                if !self.finish_group(
                    Some((outcome.job_id, target)),
                    outcome.group,
                    outcome.last_error,
                ) {
                    return;
                }
                if let Some(err_detail) = last_error {
                    // Even when original text or partial translations were sent to Chatbox,
                    // surface the translation failure in the Speak HUD error banner.
                    self.record_translation_error(Some(err_detail), false);
                    return;
                }
                if self.preview.translated(self.policy.targets()) {
                    self.translations.error = None;
                }
            }
            TranslationPurpose::ManualPreview => {
                if !self.policy.manual_edit_active()
                    || !self.manual.apply(outcome.job_id, &outcome.group)
                {
                    return;
                }
                if outcome.last_error.is_some()
                    || (self.manual.dirty() && self.policy.translation_only())
                {
                    self.translation_error(outcome.last_error);
                    return;
                }
                self.translations.error = None;
                self.emit_manual_translation_preview(String::new());
            }
            TranslationPurpose::UtterancePreview(id) => {
                let Some(translated) =
                    self.preview
                        .merge(id, &outcome.group, self.policy.targets())
                else {
                    return;
                };
                if outcome.last_error.is_some() || (self.policy.translation_only() && !translated) {
                    self.translation_error(outcome.last_error);
                    return;
                }
                if self.preview.translated(self.policy.targets()) {
                    self.translations.error = None;
                }
                self.emit_transcript();
            }
        }
        if self.capture.listening()
            && !self.recognition.speech_open()
            && !self.recognition.retry().is_fatal()
            && !self.limit_reached
            && !self.translations.has_previews()
        {
            self.emit_status("待命", 0, false);
        }
    }

    pub(super) fn auto_send_committed_if_nonempty(&mut self) {
        let ready = self.preview.transcript.take_committed_text();
        let trimmed = ready.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.policy.targets().any() {
            self.start_confirmation(vec![ChatboxUtterance::new(trimmed, &[])]);
        } else {
            let to_send = truncate_chars(trimmed, self.policy.max_chars);
            self.finish_send(None, &to_send, &[]);
        }
    }

    pub(super) fn commit_manual_with_translation_if_enabled(&mut self) {
        if !self.policy.targets().any() {
            return;
        }
        if let Some((id, orig)) = self.preview.commit() {
            self.start_translation(
                TranslationPurpose::UtterancePreview(id),
                vec![ChatboxUtterance::new(&orig, &[])],
                self.policy.targets().enabled_codes(),
            );
        }
    }
}
