//! Main-thread [`SpeakController`] handle bridging UI commands and HUD updates with `SpeakSessionManager`.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc;
use vrc_core::{AppConfig, SharedHistoryStore, SharedUsageStore, UsageSnapshot};
use vrc_render::{Model, ModelRc, SpeakHudHost, VecModel};
use vrc_speech::{SpeechToTextProvider, build_stt_provider};

use super::{
    SpeakCommand, SpeakSessionManager, SpeakUiUpdate, WAVEFORM_BAR_COUNT, WaveformRing,
    osc_sender::run_osc_sender,
};

/// Main-thread handle bridging Slint `SpeakHudHost` with the background `tokio` Speak pipeline.
pub struct SpeakController {
    session: tokio::task::JoinHandle<()>,
    osc: tokio::task::JoinHandle<()>,
    cmd_tx: mpsc::UnboundedSender<SpeakCommand>,
    ui_rx: mpsc::UnboundedReceiver<SpeakUiUpdate>,
    wave_ring: WaveformRing,
    wave_model: Rc<VecModel<f32>>,
    ui_generation: u64,
    listening_requested: bool,
    pending_usage: Option<UsageSnapshot>,
    pending_chatbox_sent: Option<String>,
    pending_chatbox_typing: Option<bool>,
    pending_speech_chunks: Vec<(u64, String, bool)>,
    pending_retry_draft: Option<String>,
    pending_manual_translation: Option<String>,
    retry_drafts: BTreeMap<u64, String>,
    pending_clear_acks: usize,
}

impl SpeakController {
    pub fn spawn(
        cfg: &AppConfig,
        runtime: &TokioHandle,
        usage_store: SharedUsageStore,
        history_store: SharedHistoryStore,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, osc_rx) = mpsc::unbounded_channel();

        let osc_cfg = cfg.osc.clone();
        let max_chars = osc_cfg.max_chars_per_message;
        let auto_send = osc_cfg.auto_send;
        let audio_cfg = cfg.audio.clone();
        let speak_cfg = cfg.speak_provider.clone();
        let resolved_asr = cfg.models.active_speak_asr();
        let resolved_mt = cfg.models.active_speak_translate();
        let provider: Arc<dyn SpeechToTextProvider> = build_stt_provider(
            resolved_asr.as_ref(),
            &speak_cfg,
            cfg.local_models.asr_pseudo_streaming,
        );
        let billing_model = resolved_asr
            .as_ref()
            .map(|m| m.billing_key())
            .unwrap_or_else(|| speak_cfg.model.clone());
        let recognition = super::Recognition::new(provider, billing_model);
        let osc = runtime.spawn(run_osc_sender(
            osc_cfg,
            osc_rx,
            ui_tx.clone(),
            Some(history_store),
        ));
        let mut manager = SpeakSessionManager::new(
            audio_cfg,
            speak_cfg,
            max_chars,
            auto_send,
            recognition,
            Some(usage_store),
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        manager.translations.replace_model(resolved_mt.as_ref());
        let session = runtime.spawn(manager.run());

        let wave_model = Rc::new(VecModel::from(vec![0.0f32; WAVEFORM_BAR_COUNT]));
        Self {
            session,
            osc,
            cmd_tx,
            ui_rx,
            wave_ring: WaveformRing::default(),
            wave_model,
            ui_generation: 0,
            listening_requested: false,
            pending_usage: None,
            pending_chatbox_sent: None,
            pending_chatbox_typing: None,
            pending_speech_chunks: Vec::new(),
            pending_retry_draft: None,
            pending_manual_translation: None,
            retry_drafts: BTreeMap::new(),
            pending_clear_acks: 0,
        }
    }

    /// Take the latest live usage snapshot emitted since the last frame, if any.
    pub fn take_usage_update(&mut self) -> Option<UsageSnapshot> {
        self.pending_usage.take()
    }

    /// Take the latest OSC Chatbox message payload sent since the last frame (for `--preview` simulator).
    #[cfg(windows)]
    pub fn take_chatbox_sent(&mut self) -> Option<String> {
        self.pending_chatbox_sent.take()
    }

    /// Take the latest OSC Chatbox typing indicator state since the last frame (for `--preview` simulator).
    #[cfg(windows)]
    pub fn take_chatbox_typing(&mut self) -> Option<bool> {
        self.pending_chatbox_typing.take()
    }

    /// Drain pending fine-grained speech chunks emitted for desktop manual editable mode.
    #[cfg(windows)]
    pub fn take_speech_chunks(&mut self) -> Vec<(u64, String, bool)> {
        std::mem::take(&mut self.pending_speech_chunks)
    }

    /// Take a failed manual draft restored for retry, if the editor is ready to accept it.
    #[cfg(windows)]
    pub fn take_retry_draft(&mut self) -> Option<String> {
        self.pending_retry_draft.take()
    }

    /// Record local `Clear` requests so stale queued/in-flight retry drafts are discarded
    /// immediately rather than popping back into the cleared editor before backend ack.
    #[cfg(windows)]
    pub fn note_local_clear(&mut self, count: usize) {
        self.pending_clear_acks = self.pending_clear_acks.saturating_add(count);
        self.retry_drafts.clear();
        self.pending_retry_draft = None;
    }

    /// Take the latest manual-mode translation preview text (for syncing local editor counters).
    #[cfg(windows)]
    pub fn take_manual_translation_text(&mut self) -> Option<String> {
        self.pending_manual_translation.take()
    }

    /// Bind the shared waveform `VecModel` to the Slint `SpeakHud` once after creation.
    pub fn attach_hud(&self, speak_hud: &SpeakHudHost) {
        speak_hud
            .ui
            .set_wave_bars(ModelRc::from(Rc::clone(&self.wave_model)));
        speak_hud.ui.set_status_text("待命".into());
        speak_hud.ui.set_status_level(0);
        speak_hud.ui.set_error_detail("".into());
        speak_hud.ui.set_vad_active(false);
    }

    pub fn command_sender(&self) -> mpsc::UnboundedSender<SpeakCommand> {
        self.cmd_tx.clone()
    }

    /// Synchronize Speak HUD visibility with microphone + STT listening lifecycle.
    ///
    /// When transitioning from hidden -> visible, immediately clears any residual preview text
    /// on the HUD so stale text never flashes before the background task confirms.
    pub fn set_listening(&mut self, enabled: bool, speak_hud: &SpeakHudHost) {
        if self.listening_requested == enabled {
            return;
        }
        self.listening_requested = enabled;
        if enabled {
            speak_hud.ui.set_draft_text("".into());
            speak_hud.ui.set_preview_text("".into());
            speak_hud.ui.set_preview_translation_text("".into());
            speak_hud.ui.set_preview_original_text("".into());
            speak_hud.ui.set_translation_hint("".into());
            speak_hud.ui.set_error_detail("".into());
            speak_hud.ui.set_char_count(0);
            self.pending_speech_chunks.clear();
            self.pending_manual_translation = Some(String::new());
        }
        let cmd = if enabled {
            SpeakCommand::StartListening
        } else {
            SpeakCommand::StopListening
        };
        let _ = self.cmd_tx.send(cmd);
    }

    /// Drain all pending non-blocking updates from the background Speak task and apply them to Slint.
    /// Returns `true` if any UI property changed (used by `--preview` to mark scene dirty).
    pub fn poll_ui(&mut self, speak_hud: &SpeakHudHost) -> bool {
        let mut changed = false;
        while let Ok(update) = self.ui_rx.try_recv() {
            match update {
                SpeakUiUpdate::GenerationAdvanced(generation) => {
                    if generation > self.ui_generation {
                        self.ui_generation = generation;
                        self.pending_speech_chunks.clear();
                    }
                    if let Some(bars) = self.wave_ring.clear() {
                        for (i, v) in bars.into_iter().enumerate() {
                            self.wave_model.set_row_data(i, v);
                        }
                        changed = true;
                    }
                }
                SpeakUiUpdate::MicName(name) => {
                    speak_hud.ui.set_mic_name(name.into());
                    changed = true;
                }
                SpeakUiUpdate::Status {
                    generation,
                    text,
                    level,
                    vad_active,
                    error_detail,
                } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    speak_hud.ui.set_status_text(text.into());
                    speak_hud.ui.set_status_level(level);
                    speak_hud.ui.set_error_detail(error_detail.into());
                    speak_hud.ui.set_vad_active(vad_active);
                    changed = true;
                }
                SpeakUiUpdate::WaveformLevel(level) => {
                    if let Some(bars) = self.wave_ring.push_level(level) {
                        for (i, v) in bars.into_iter().enumerate() {
                            self.wave_model.set_row_data(i, v);
                        }
                        changed = true;
                    }
                }
                SpeakUiUpdate::Transcript {
                    generation,
                    text,
                    translation_text,
                    original_text,
                    char_count,
                } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    // In desktop manual edit mode, draft text and translation previews are driven
                    // exclusively by `SpeechChunk` + `ManualTranslationPreview`; ignore any in-flight
                    // legacy `Transcript` left over from a just-disabled auto-send transition.
                    if speak_hud.ui.get_editable_mode() && !speak_hud.ui.get_auto_send() {
                        continue;
                    }
                    speak_hud.ui.set_preview_text(text.into());
                    speak_hud
                        .ui
                        .set_preview_translation_text(translation_text.into());
                    speak_hud.ui.set_preview_original_text(original_text.into());
                    speak_hud.ui.set_char_count(char_count as i32);
                    changed = true;
                }
                SpeakUiUpdate::SpeechChunk {
                    generation,
                    session_id,
                    text,
                    is_final,
                } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    self.pending_speech_chunks
                        .push((session_id, text, is_final));
                    changed = true;
                }
                SpeakUiUpdate::ManualTranslationPreview {
                    generation,
                    translation_text,
                    hint,
                    char_count,
                } => {
                    if generation < self.ui_generation || speak_hud.ui.get_auto_send() {
                        continue;
                    }
                    speak_hud
                        .ui
                        .set_preview_translation_text(translation_text.clone().into());
                    speak_hud.ui.set_translation_hint(hint.into());
                    speak_hud.ui.set_char_count(char_count as i32);
                    self.pending_manual_translation = Some(translation_text);
                    changed = true;
                }
                SpeakUiUpdate::RetryManualDraft { job_id, text } => {
                    if self.pending_clear_acks == 0 {
                        self.retry_drafts.insert(job_id, text);
                    }
                }
                SpeakUiUpdate::ClearManualRetries => {
                    self.pending_clear_acks = self.pending_clear_acks.saturating_sub(1);
                    self.retry_drafts.clear();
                    self.pending_retry_draft = None;
                }
                SpeakUiUpdate::ChatboxSent(text) => {
                    self.pending_chatbox_sent = Some(text);
                    changed = true;
                }
                SpeakUiUpdate::ChatboxTyping(typing) => {
                    self.pending_chatbox_typing = Some(typing);
                    changed = true;
                }
                SpeakUiUpdate::UsageUpdated(snap) => {
                    self.pending_usage = Some(snap);
                }
            }
        }
        // Let the editor restore a failed draft through its regular caret/IME path without
        // pretending it is a fresh STT final (which would immediately re-trigger translation).
        if self.pending_clear_acks == 0
            && self.pending_retry_draft.is_none()
            && !self.retry_drafts.is_empty()
            && self.listening_requested
            && speak_hud.ui.get_editable_mode()
            && !speak_hud.ui.get_auto_send()
            && speak_hud.ui.get_draft_text().is_empty()
            && self.pending_speech_chunks.is_empty()
        {
            if let Some((_, text)) = self.retry_drafts.pop_first() {
                self.pending_retry_draft = Some(text);
                changed = true;
            }
        }
        changed
    }

    pub async fn shutdown(self) -> Result<(), tokio::task::JoinError> {
        let _ = self.cmd_tx.send(SpeakCommand::Shutdown);
        let (session, osc) = tokio::join!(self.session, self.osc);
        session.and(osc)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::config_save::ConfigSave;
    use crate::speak_input::SpeakInput;
    use vrc_render::VrcSlintPlatform;

    fn test_harness() -> (
        SpeakHudHost,
        SpeakInput,
        SpeakController,
        mpsc::UnboundedSender<SpeakUiUpdate>,
        mpsc::UnboundedReceiver<SpeakCommand>,
    ) {
        let _ = VrcSlintPlatform::install();
        let mut hud = SpeakHudHost::new(840, 350).unwrap();
        hud.ui.set_auto_send(false);
        hud.ui.set_editable_mode(true);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();
        let save = ConfigSave::new(Rc::default(), Default::default());
        save.edit(|cfg| cfg.osc.auto_send = false);
        let input = SpeakInput::new(&hud, cmd_tx.clone(), &save);
        let _ = hud.surface.render_if_needed();
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(SpeakCommand::SetManualEditMode { enabled: true, .. })
        ));

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let session = rt.spawn(async {});
        let osc = rt.spawn(async {});
        let ctrl = SpeakController {
            session,
            osc,
            cmd_tx,
            ui_rx,
            wave_ring: WaveformRing::default(),
            wave_model: Rc::new(VecModel::from(vec![0.0f32; WAVEFORM_BAR_COUNT])),
            ui_generation: 0,
            listening_requested: true,
            pending_usage: None,
            pending_chatbox_sent: None,
            pending_chatbox_typing: None,
            pending_speech_chunks: Vec::new(),
            pending_retry_draft: None,
            pending_manual_translation: None,
            retry_drafts: BTreeMap::new(),
            pending_clear_acks: 0,
        };
        (hud, input, ctrl, ui_tx, cmd_rx)
    }

    #[test]
    fn manual_retry_waits_until_auto_is_off_and_editor_is_empty() {
        let (hud, mut input, mut ctrl, ui_tx, mut cmd_rx) = test_harness();
        hud.ui.set_draft_text("待翻译".into());
        hud.ui.invoke_toggle_auto_send();
        assert_eq!(input.mode_change(&hud), Some(true));
        assert!(
            matches!(cmd_rx.try_recv(),Ok(SpeakCommand::EnableAutoSend(text)) if text=="待翻译")
        );
        ui_tx
            .send(SpeakUiUpdate::RetryManualDraft {
                job_id: 1,
                text: "待翻译".into(),
            })
            .unwrap();
        input.poll(&mut ctrl, &hud, true);
        assert!(hud.ui.get_draft_text().is_empty());
        hud.ui.invoke_toggle_auto_send();
        assert_eq!(input.mode_change(&hud), Some(false));
        input.poll(&mut ctrl, &hud, true);
        assert_eq!(hud.ui.get_draft_text().as_str(), "待翻译");
    }

    #[test]
    fn clear_cancels_queued_retry_draft_before_backend_ack() {
        let (hud, mut input, mut ctrl, ui_tx, mut cmd_rx) = test_harness();
        hud.ui.set_draft_text("第二句".into());
        ui_tx
            .send(SpeakUiUpdate::RetryManualDraft {
                job_id: 1,
                text: "第一句失败草稿".into(),
            })
            .unwrap();

        // While the editor holds a newer draft, the failed draft waits in `retry_drafts`.
        input.poll(&mut ctrl, &hud, true);
        assert_eq!(hud.ui.get_draft_text().as_str(), "第二句");

        // User clears the draft; backend has not yet processed `SpeakCommand::Clear`
        // and echoed `SpeakUiUpdate::ClearManualRetries`.
        input.clear(&hud);
        assert!(matches!(cmd_rx.try_recv(), Ok(SpeakCommand::Clear)));

        // Next UI frame must not pop the stale failed draft back into the cleared editor.
        input.poll(&mut ctrl, &hud, true);
        assert!(
            hud.ui.get_draft_text().is_empty(),
            "cleared editor unexpectedly restored stale failed draft: {:?}",
            hud.ui.get_draft_text()
        );
    }

    #[test]
    fn restored_retry_draft_does_not_immediately_retranslate_or_clobber_error_hint() {
        let (hud, mut input, mut ctrl, ui_tx, mut cmd_rx) = test_harness();
        hud.ui.set_translation_hint("翻译失败，已保留草稿".into());
        ui_tx
            .send(SpeakUiUpdate::RetryManualDraft {
                job_id: 1,
                text: "失败待重试草稿".into(),
            })
            .unwrap();

        input.poll(&mut ctrl, &hud, true);
        assert_eq!(hud.ui.get_draft_text().as_str(), "失败待重试草稿");

        let mut immediate_retranslate = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if matches!(
                cmd,
                SpeakCommand::SyncManualDraft {
                    translate_now: true,
                    ..
                }
            ) {
                immediate_retranslate = true;
            }
        }
        assert!(
            !immediate_retranslate,
            "restoring a failed retry draft must not trigger an immediate SyncManualDraft(translate_now=true) retry"
        );
    }
}
