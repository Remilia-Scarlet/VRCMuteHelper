//! Apply editor and language changes to preview tasks without cancelling confirmed sends.

use super::{
    SpeakSessionManager, SpeakTranslateTargets, chatbox::ChatboxUtterance, manual_draft,
    translation::TranslationPurpose,
};
use manual_draft::{DraftAction, DraftTrigger};
use tokio::time::Instant;
use tracing::info;
use vrc_core::{DesktopEditTranslateMode, SpeakProviderConfig};

impl SpeakSessionManager {
    pub(super) fn cancel_in_flight_preview_translations(&mut self) {
        self.manual.cancel_preview();
        self.cancel_preview_jobs();
    }

    fn cancel_preview_jobs(&mut self) {
        if self.translations.cancel_previews()
            && self.capture.listening()
            && !self.recognition.speech_open()
            && !self.recognition.retry().is_fatal()
            && !self.limit_reached
        {
            // Idle resolves to the outstanding confirmation or sticky error, if any.
            self.emit_status("待命", 0, false);
        }
    }

    pub(super) fn emit_transcript(&self) {
        let _ = self.ui_tx.send(self.preview.render(
            &self.policy,
            self.limit_reached,
            self.generation,
        ));
    }

    pub(super) fn emit_manual_translation_preview(&self, hint: String) {
        let _ = self
            .ui_tx
            .send(self.manual.render(&self.policy, self.generation, hint));
    }

    pub(super) fn current_manual_hint(&self) -> String {
        if !self.policy.targets().any() || self.manual.text().trim().is_empty() {
            return String::new();
        }
        if self.policy.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
            return "已开启「仅在发送时翻译」，发送时将自动翻译".to_string();
        }
        if self.manual.translating() {
            return "正在翻译...".to_string();
        }
        if self.manual.deadline().is_some() {
            return "停手后将自动重译...".to_string();
        }
        if self.translations.error.is_some() {
            return self.translation_failed_status_text().to_string();
        }
        String::new()
    }

    pub(super) fn handle_set_manual_edit_mode(
        &mut self,
        enabled: bool,
        translate_mode: DesktopEditTranslateMode,
    ) {
        let prev_mode = self.policy.edit_translate_mode;
        if self.policy.manual_edit_mode != enabled {
            self.cancel_in_flight_preview_translations();
        }
        self.policy.manual_edit_mode = enabled;
        self.policy.edit_translate_mode = translate_mode;
        info!(
            manual_edit_mode = enabled,
            ?translate_mode,
            "Updated desktop Speak manual edit mode"
        );
        if !enabled {
            self.manual.clear();
            return;
        }
        if !self.policy.manual_edit_active() {
            return;
        }
        if prev_mode != translate_mode
            && self.policy.targets().any()
            && !self.manual.text().trim().is_empty()
        {
            self.refresh_draft();
        }
    }

    fn refresh_draft(&mut self) {
        let action =
            self.manual
                .plan_translation(&self.policy, DraftTrigger::Refresh, Instant::now());
        self.apply_draft_action(action, false);
    }

    pub(super) fn handle_sync_manual_draft(
        &mut self,
        text: String,
        translate_now: bool,
        translate_debounced: bool,
    ) {
        let changed = self.manual.replace(text);
        if self.limit_reached
            && (self.policy.translation_only()
                || self.manual.text().chars().count() < self.policy.max_chars)
        {
            self.limit_reached = false;
            if self.capture.listening()
                && self.capture.running()
                && !self.recognition.retry().is_fatal()
            {
                self.emit_status("待命", 0, false);
            }
        }

        if self.policy.manual_edit_active() {
            let trigger = if translate_now {
                DraftTrigger::Immediate
            } else if translate_debounced {
                DraftTrigger::Debounce
            } else {
                DraftTrigger::Restore
            };
            let action = self
                .manual
                .plan_translation(&self.policy, trigger, Instant::now());
            if action == DraftAction::Clear {
                self.clear_translation_error();
            }
            if changed && action == DraftAction::None {
                self.cancel_preview_jobs();
            }
            // A restored retry draft must not overwrite its own failure banner.
            let keep_error = trigger == DraftTrigger::Restore && self.translations.error.is_some();
            self.apply_draft_action(action, keep_error);
        }
    }

    fn apply_draft_action(&mut self, action: DraftAction, keep_error: bool) {
        if action == DraftAction::None {
            return;
        }
        self.cancel_preview_jobs();
        match action {
            DraftAction::Clear => {
                self.emit_manual_translation_preview(String::new());
            }
            DraftAction::Cached => self.emit_manual_translation_preview(String::new()),
            DraftAction::OnSendOnly if !keep_error => {
                self.emit_manual_translation_preview(self.current_manual_hint())
            }
            DraftAction::Translate => self.trigger_manual_draft_translation_preview(),
            DraftAction::Debounce => {
                self.emit_manual_translation_preview(self.current_manual_hint())
            }
            DraftAction::None | DraftAction::OnSendOnly => {}
        }
    }

    fn clear_translation_error(&mut self) {
        if self.translations.error.take().is_some()
            && self.capture.running()
            && !self.recognition.retry().is_fatal()
            && !self.recognition.speech_open()
        {
            self.emit_status("待命", 0, false);
        }
    }

    pub(super) fn handle_set_manual_limit_reached(&mut self, reached: bool) {
        if reached {
            if self.limit_reached {
                return;
            }
            self.limit_reached = true;
            self.reset_recognition();
            self.usage.publish_snapshot(false);
            self.emit_status("字数已满", 2, false);
            info!(
                max_chars = self.policy.max_chars,
                "Desktop manual draft hit character cap during voice input; paused recognition"
            );
        } else if self.limit_reached {
            self.limit_reached = false;
            if self.capture.listening()
                && self.capture.running()
                && !self.recognition.retry().is_fatal()
            {
                self.emit_status("待命", 0, false);
            }
            info!("Desktop manual draft dropped below character cap; resumed recognition");
        }
    }

    pub(super) fn trigger_manual_draft_translation_preview(&mut self) {
        if !self.policy.manual_edit_active()
            || !self.policy.targets().any()
            || self.policy.edit_translate_mode != DesktopEditTranslateMode::AutoDebounce
        {
            return;
        }
        let orig = self.manual.text().trim().to_string();
        if orig.is_empty() {
            return;
        }
        if !self.translations.available() {
            self.record_translation_error(
                Some("未配置可用翻译模型或 API Key，请前往「设置 -> 模型设置」检查".to_string()),
                true,
            );
            return;
        }
        self.start_translation(
            TranslationPurpose::ManualPreview,
            vec![ChatboxUtterance::new(&orig, &[])],
            self.policy.targets().enabled_codes(),
        );
    }

    pub(super) fn update_policy(&mut self, change: impl FnOnce(&mut SpeakProviderConfig)) {
        if self.policy.change(change) {
            self.outbox.require_translations();
        }
    }

    pub(super) fn handle_set_translate_targets(&mut self, targets: SpeakTranslateTargets) {
        self.update_policy(|cfg| {
            cfg.translate_en = targets.en;
            cfg.translate_ja = targets.ja;
            cfg.translate_ko = targets.ko;
        });
        if !targets.any() {
            self.clear_translation_error();
        }
        info!(
            en = targets.en,
            ja = targets.ja,
            ko = targets.ko,
            "Updated Speak HUD translation target languages"
        );

        if self.policy.manual_edit_active() {
            self.refresh_draft();
            return;
        }

        if targets.any() && !self.policy.auto_send {
            // Promote committed source text before filling missing languages.
            self.preview.commit();
            for (id, orig, missing) in self.preview.missing(targets) {
                self.start_translation(
                    TranslationPurpose::UtterancePreview(id),
                    vec![ChatboxUtterance::new(&orig, &[])],
                    missing,
                );
            }
        } else if !targets.any() {
            self.cancel_preview_jobs();
        }

        self.emit_transcript();
    }
}
