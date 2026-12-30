//! Command dispatch and configuration reloads for the single Speak event loop.

use super::{SpeakCommand, SpeakSessionManager};
use crate::settings_actions::ModelChange;
use tracing::info;
use vrc_core::{AudioConfig, DesktopEditTranslateMode, ResolvedModel, SpeakProviderConfig};
use vrc_speech::build_stt_provider;

impl SpeakSessionManager {
    pub(super) fn handle_command(&mut self, cmd: Option<SpeakCommand>) -> bool {
        match cmd {
            Some(SpeakCommand::StartListening) => self.handle_start_listening(),
            Some(SpeakCommand::StopListening) => self.handle_stop_listening(),
            Some(SpeakCommand::Clear) => self.handle_clear(),
            Some(SpeakCommand::SendText(text)) => self.handle_send_text(text),
            Some(SpeakCommand::EnableAutoSend(text)) => {
                if !self.policy.auto_send {
                    if self.capture.listening() && !text.trim().is_empty() {
                        // Confirm while the manual cache and the retry destination still apply.
                        self.handle_send_manual_draft(text);
                    }
                    self.set_auto_send(true);
                }
            }
            Some(SpeakCommand::DisableAutoSend) => self.set_auto_send(false),
            Some(SpeakCommand::SetTranslateTargets(targets)) => {
                self.handle_set_translate_targets(targets);
            }
            Some(SpeakCommand::SetSendTranslationOnly(enabled)) => {
                self.set_translation_only(enabled)
            }
            Some(SpeakCommand::SetManualEditMode {
                enabled,
                translate_mode,
            }) => {
                self.handle_set_manual_edit_mode(enabled, translate_mode);
            }
            Some(SpeakCommand::SyncManualDraft {
                text,
                translate_now,
                translate_debounced,
            }) => {
                self.handle_sync_manual_draft(text, translate_now, translate_debounced);
            }
            Some(SpeakCommand::SetManualLimitReached(reached)) => {
                self.handle_set_manual_limit_reached(reached);
            }
            Some(SpeakCommand::SetDraftTyping(active)) => {
                self.handle_set_draft_typing(active);
            }
            Some(SpeakCommand::SendManualDraft(text)) => {
                if self.capture.listening() {
                    self.handle_send_manual_draft(text);
                }
            }
            Some(SpeakCommand::UpdateModels {
                speak,
                asr_change,
                mt_change,
                asr,
                translate,
                local_asr_pseudo_streaming,
            }) => {
                self.handle_update_models(
                    speak,
                    asr_change,
                    mt_change,
                    asr,
                    translate,
                    local_asr_pseudo_streaming,
                );
            }
            Some(SpeakCommand::UpdateAudioConfig(new_audio)) => {
                self.handle_update_audio_config(new_audio);
            }
            Some(SpeakCommand::ResetUsage) => {
                self.usage.reset();
            }
            Some(SpeakCommand::Shutdown) | None => {
                self.handle_stop_listening();
                self.usage.publish_snapshot(true);
                info!(
                    streamed_secs = format_args!("{:.1}", self.usage.total_seconds()),
                    "SpeakSessionManager shut down cleanly"
                );
                return true;
            }
        }
        false
    }

    fn set_auto_send(&mut self, enabled: bool) {
        if self.policy.auto_send != enabled {
            self.cancel_in_flight_preview_translations();
        }
        self.policy.auto_send = enabled;
        if enabled {
            self.manual.clear();
            if self.draft_typing_deadline.take().is_some() {
                self.sync_typing_indicator();
            }
            if self.limit_reached {
                self.limit_reached = false;
                if self.capture.listening()
                    && !self.recognition.retry().is_fatal()
                    && !self.recognition.speech_open()
                {
                    self.emit_status("待命", 0, false);
                }
            }
        } else if self.policy.manual_edit_mode {
            self.preview.clear();
        }
        info!(auto_send = enabled, "Updated Speak auto-send mode");
    }

    fn set_translation_only(&mut self, enabled: bool) {
        self.update_policy(|cfg| cfg.send_translation_only = enabled);
        if self.limit_reached && self.policy.translation_only() {
            self.limit_reached = false;
            if self.capture.listening()
                && !self.recognition.retry().is_fatal()
                && !self.recognition.speech_open()
            {
                self.emit_status("待命", 0, false);
            }
        }
        if self.translations.error.is_some()
            && self.capture.listening()
            && self.capture.running()
            && !self.recognition.retry().is_fatal()
            && !self.recognition.speech_open()
        {
            self.emit_status("待命", 0, false);
        }
        info!(
            send_translation_only = enabled,
            "Updated Speak send-translation-only mode"
        );
        if self.policy.manual_edit_active() {
            self.emit_manual_translation_preview(self.current_manual_hint());
        } else {
            self.emit_transcript();
        }
    }

    fn handle_update_models(
        &mut self,
        new_cfg: SpeakProviderConfig,
        asr_change: ModelChange,
        mt_change: ModelChange,
        asr: Option<ResolvedModel>,
        translate: Option<ResolvedModel>,
        local_asr_pseudo_streaming: bool,
    ) {
        // HUD commands own language and privacy toggles; an older queued settings snapshot
        // must not undo a toggle made between saving and dispatching the model edit.
        self.update_policy(|cfg| {
            cfg.model = new_cfg.model;
            cfg.provider = new_cfg.provider;
            cfg.api_key = new_cfg.api_key;
            cfg.base_url = new_cfg.base_url;
            cfg.translate_model = new_cfg.translate_model;
            cfg.translate_base_url = new_cfg.translate_base_url;
        });
        if asr_change != ModelChange::Unchanged {
            let billing_model = asr
                .as_ref()
                .map(ResolvedModel::billing_key)
                .unwrap_or_else(|| self.policy.config().model.clone());
            let provider = build_stt_provider(
                asr.as_ref(),
                self.policy.config(),
                local_asr_pseudo_streaming,
            );
            self.recognition.replace_provider(provider, billing_model);
        }
        if mt_change != ModelChange::Unchanged {
            self.translations.replace_model(translate.as_ref());
        }
        if asr_change == ModelChange::Reload {
            self.retire_recognition();
            self.capture.reset_generation();
            self.sync_typing_indicator();
        }
        if mt_change == ModelChange::Reload {
            self.translations.error = None;
            self.translations.cancel_previews();
            // Invalidate cached translations from the old model so subsequent previews/sends
            // re-translate with the newly selected model.
            self.manual.invalidate();
            self.preview.invalidate_translations();
            if self.policy.manual_edit_active() {
                if self.policy.targets().any() && !self.manual.text().trim().is_empty() {
                    if self.policy.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
                        self.emit_manual_translation_preview(
                            "已切换翻译模型，发送时将重新翻译".to_string(),
                        );
                    } else {
                        self.emit_manual_translation_preview(String::new());
                        self.trigger_manual_draft_translation_preview();
                    }
                } else {
                    self.emit_manual_translation_preview(String::new());
                }
            } else {
                self.emit_transcript();
            }
        }
        if (asr_change == ModelChange::Reload || mt_change == ModelChange::Reload)
            && self.capture.running()
            && !self.recognition.speech_open()
            && !self.recognition.retry().is_fatal()
            && !self.limit_reached
        {
            self.emit_status("待命", 0, false);
        }
        info!(?asr_change, ?mt_change, "Applied Speak model changes");
    }

    fn handle_update_audio_config(&mut self, new_audio: AudioConfig) {
        self.capture.config = new_audio;
        if !self.capture.listening() {
            info!(
                device = %self.capture.config.microphone_device,
                sensitivity = self.capture.config.vad_sensitivity,
                hangover_ms = self.capture.config.vad_silence_threshold_ms,
                "Updated Speak audio configuration (will apply on next listen)"
            );
            return;
        }

        // Reopening drops the old audio receiver. Pending text translations and typing
        // belong to the editor, not the device being replaced.
        self.retire_recognition();
        self.sync_typing_indicator();
        self.open_mic();
    }
}
