//! Speak channel background orchestration: microphone capture, streaming STT, draft translation, and OSC delivery.
//!
//! Splits responsibilities into cohesive submodules:
//! - `controller`: Main-thread [`SpeakController`] handle, command queue, and HUD state application.
//! - `chatbox`: 10-second two-sentence per-language merging (`ChatboxHistoryMerger`) and configurable max-char truncation (default 144).
//! - `draft_translation`: Manual-edit debounced preview translation and send-time multi-language translation.
//! - `osc_sender`: Rate-limited UDP OSC delivery task and `/chatbox/typing` coordination.
//! - `transcript`: Committed/partial sentence accumulation (`SpeakTranscriptBuffer`).
//! - `waveform`: 14-bar rolling audio meter ring buffer (`WaveformRing`).

mod chatbox;
mod controller;
mod draft_translation;
mod osc_sender;
mod transcript;
mod waveform;

pub use chatbox::{ChatboxHistoryMerger, SpeakTranslateTargets, CHATBOX_PREV_RETENTION};
pub use controller::SpeakController;
pub use transcript::SpeakTranscriptBuffer;
pub use waveform::{WaveformRing, WAVEFORM_BAR_COUNT};

use crate::provider_audio::{InputKind, ProviderAudioTx};
use chatbox::{
    aggregate_draft, compose_manual_preview_utterance, format_grouped_orig_only,
    format_grouped_translations_only, truncate_chars, visible_draft, ChatboxUtterance,
    PreviewUtterance,
};
use osc_sender::{OscTaskMsg, Outbox};

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use vrc_audio::{start_tagged_mic_capture, AudioEvent, MicCaptureHandle};
use vrc_core::{
    AudioConfig, DesktopEditTranslateMode, ResolvedModel, SharedUsageStore, SpeakProviderConfig,
    UsageSnapshot,
};
#[cfg(test)]
use vrc_speech::DashScopeParaformerProvider;
use vrc_speech::{
    build_stt_provider, build_text_translator, format_hud_error_detail, pcm16_to_le_bytes,
    AudioUsageTracker, DashScopeTextTranslator, SpeechToTextProvider, SttAudioInput,
    SttProviderEvent, SttTokenUsage,
};

/// Aggregate 4 x 16ms frames (64ms = 2048 bytes @ 16kHz PCM16) per WebSocket binary frame.
const PCM_AGGREGATE_BYTES: usize = 2048;
/// Maximum transient reconnect attempts before resting until next speech onset.
const MAX_RECONNECT_ATTEMPTS: u32 = 4;
const TRANSLATION_FAILED: &str = "翻译失败，已保留草稿";
const TRANSLATION_FAILED_FALLBACK: &str = "翻译失败";

/// Idle timeout after the last draft text change before turning off `/chatbox/typing`.
const DRAFT_TYPING_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Commands sent from the UI/main loop thread to the background `SpeakSessionManager`.
#[derive(Debug, Clone)]
pub enum SpeakCommand {
    StartListening,
    StopListening,
    Clear,
    SendText(String),
    SetAutoSend(bool),
    SetTranslateTargets(SpeakTranslateTargets),
    SetSendTranslationOnly(bool),
    SetManualEditMode {
        enabled: bool,
        translate_mode: DesktopEditTranslateMode,
    },
    SyncManualDraft {
        text: String,
        translate_now: bool,
        translate_debounced: bool,
    },
    SetManualLimitReached(bool),
    /// Notify that the user's draft input box text changed (`true`, refreshes idle timeout)
    /// or that draft typing ended explicitly (`false`, e.g. emptied, blurred, or closed).
    SetDraftTyping(bool),
    SendManualDraft(String),
    UpdateModels {
        speak: SpeakProviderConfig,
        asr: Option<ResolvedModel>,
        translate: Option<ResolvedModel>,
    },
    UpdateAudioConfig(AudioConfig),
    ResetUsage,
    Shutdown,
}

/// Non-blocking UI updates sent from `SpeakSessionManager` back to the main thread.
#[derive(Debug, Clone)]
pub enum SpeakUiUpdate {
    GenerationAdvanced(u64),
    MicName(String),
    Status {
        generation: u64,
        text: String,
        /// 0 = gray (idle / VAD inactive), 1 = green (recognizing), 3 = red (connecting / error)
        level: i32,
        vad_active: bool,
        /// Detailed error explanation shown in the unified HUD footer (empty when healthy).
        error_detail: String,
    },
    WaveformLevel(f32),
    Transcript {
        generation: u64,
        text: String,
        translation_text: String,
        original_text: String,
        char_count: usize,
    },
    /// Fine-grained speech delta for desktop manual editable input (inserted at active caret).
    SpeechChunk {
        generation: u64,
        session_id: u64,
        text: String,
        is_final: bool,
    },
    /// Live translation preview / hint update for desktop manual editable mode without clobbering draft text.
    ManualTranslationPreview {
        generation: u64,
        translation_text: String,
        hint: String,
        char_count: usize,
    },
    RetryManualDraft {
        job_id: u64,
        text: String,
    },
    ClearManualRetries,
    ChatboxSent(String),
    ChatboxTyping(bool),
    UsageUpdated(UsageSnapshot),
}

struct ActiveSttSession {
    generation: u64,
    session_id: u64,
    audio_tx: ProviderAudioTx<SttAudioInput>,
    cancel_tx: watch::Sender<bool>,
    connected_since: Option<Instant>,
    pcm_accum: Vec<u8>,
}

struct SessionEvent {
    generation: u64,
    session_id: u64,
    model: Arc<str>,
    event: SttProviderEvent,
}

struct SpeakTranslateOutcome {
    generation: u64,
    job_id: u64,
    // Keep per-sentence successes so a failed batch can retry only the missing lines.
    group: Vec<ChatboxUtterance>,
    usage: Vec<(String, SttTokenUsage)>,
    confirmed: bool,
    last_error: Option<String>,
}

/// Background event-driven coordinator owning the microphone handle, Bailian STT sessions,
/// generation-stamped cancellation, reconnect backoff, and paced OSC sending.
pub struct SpeakSessionManager {
    audio_cfg: AudioConfig,
    speak_cfg: SpeakProviderConfig,
    max_chars: usize,
    auto_send: bool,
    translate_targets: SpeakTranslateTargets,
    send_translation_only: bool,
    translator: Option<DashScopeTextTranslator>,
    translation_failed: bool,
    translation_error_detail: Option<String>,
    provider: Arc<dyn SpeechToTextProvider>,
    asr_billing_model: Option<String>,
    translate_model_fingerprint: String,
    usage: Arc<AudioUsageTracker>,
    usage_store: Option<SharedUsageStore>,
    last_usage_emit: Instant,
    last_usage_unsaved: bool,
    cmd_rx: mpsc::UnboundedReceiver<SpeakCommand>,
    ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
    outbox: Outbox,

    generation: u64,
    next_session_id: u64,
    next_translate_job_id: u64,
    listening: bool,
    mic: Option<MicCaptureHandle>,
    mic_failed: bool,
    mic_error_detail: Option<String>,
    audio_rx: Option<mpsc::Receiver<(usize, AudioEvent)>>,
    audio_generation: usize,
    active_stt: Option<ActiveSttSession>,
    finishing_cancels: Vec<(u64, watch::Sender<bool>)>,
    stt_event_tx: mpsc::Sender<SessionEvent>,
    stt_event_rx: mpsc::Receiver<SessionEvent>,
    translate_tx: mpsc::UnboundedSender<SpeakTranslateOutcome>,
    translate_rx: mpsc::UnboundedReceiver<SpeakTranslateOutcome>,
    translate_cancels: Vec<(u64, watch::Sender<bool>)>,
    /// Maps unique translation `job_id` -> `PreviewUtterance::id` for non-desktop manual preview jobs.
    preview_job_targets: std::collections::HashMap<u64, u64>,

    transcript: SpeakTranscriptBuffer,
    preview_utterances: Vec<PreviewUtterance>,
    manual_edit_mode: bool,
    edit_translate_mode: DesktopEditTranslateMode,
    manual_draft_text: String,
    manual_cached_orig: String,
    manual_cached_translations: Vec<(&'static str, String)>,
    manual_translation_dirty: bool,
    manual_latest_translate_job_id: Option<u64>,
    manual_translate_deadline: Option<Instant>,
    manual_active_partials: Vec<(u64, String)>,
    speech_open: bool,
    /// Deadline after which manual/VR draft typing automatically turns off `/chatbox/typing`.
    draft_typing_deadline: Option<Instant>,
    limit_reached: bool,
    reconnect_deadline: Option<Instant>,
    reconnect_attempts: u32,
    fatal_error_latched: bool,
}

impl SpeakSessionManager {
    fn new(
        audio_cfg: AudioConfig,
        speak_cfg: SpeakProviderConfig,
        max_chars: usize,
        auto_send: bool,
        provider: Arc<dyn SpeechToTextProvider>,
        usage_store: Option<SharedUsageStore>,
        cmd_rx: mpsc::UnboundedReceiver<SpeakCommand>,
        ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
        osc_tx: mpsc::UnboundedSender<OscTaskMsg>,
    ) -> Self {
        let (stt_event_tx, stt_event_rx) = mpsc::channel(64);
        let (translate_tx, translate_rx) = mpsc::unbounded_channel();
        let clamped_max = max_chars.max(1);
        let translate_targets = SpeakTranslateTargets::from_config(&speak_cfg);
        let send_translation_only = speak_cfg.send_translation_only;
        let translator = DashScopeTextTranslator::from_speak_config(&speak_cfg).ok();
        let translate_model_fingerprint =
            format!("{}|{}", speak_cfg.translate_base_url, speak_cfg.translate_model);
        Self {
            audio_cfg,
            speak_cfg,
            max_chars: clamped_max,
            auto_send,
            translate_targets,
            send_translation_only,
            translator,
            translation_failed: false,
            translation_error_detail: None,
            provider,
            asr_billing_model: None,
            translate_model_fingerprint,
            usage: Arc::new(AudioUsageTracker::default()),
            usage_store,
            last_usage_emit: Instant::now() - Duration::from_secs(1),
            last_usage_unsaved: false,
            cmd_rx,
            ui_tx,
            outbox: Outbox::new(osc_tx),
            generation: 0,
            next_session_id: 1,
            next_translate_job_id: 1,
            listening: false,
            mic: None,
            mic_failed: false,
            mic_error_detail: None,
            audio_rx: None,
            audio_generation: 0,
            active_stt: None,
            finishing_cancels: Vec::new(),
            stt_event_tx,
            stt_event_rx,
            translate_tx,
            translate_rx,
            translate_cancels: Vec::new(),
            preview_job_targets: std::collections::HashMap::new(),
            transcript: SpeakTranscriptBuffer::default(),
            preview_utterances: Vec::new(),
            manual_edit_mode: false,
            edit_translate_mode: DesktopEditTranslateMode::default(),
            manual_draft_text: String::new(),
            manual_cached_orig: String::new(),
            manual_cached_translations: Vec::new(),
            manual_translation_dirty: false,
            manual_latest_translate_job_id: None,
            manual_translate_deadline: None,
            manual_active_partials: Vec::new(),
            speech_open: false,
            draft_typing_deadline: None,
            limit_reached: false,
            reconnect_deadline: None,
            reconnect_attempts: 0,
            fatal_error_latched: false,
        }
    }

    fn resolved_translate_fingerprint(translate: Option<&ResolvedModel>) -> String {
        translate
            .map(|m| {
                format!(
                    "{}|{}|{}|{}|{}|{}",
                    m.ref_id,
                    m.endpoint_url,
                    m.model_name,
                    m.protocol.as_id(),
                    m.disable_thinking,
                    m.is_ready
                )
            })
            .unwrap_or_default()
    }

    pub(super) fn set_initial_resolved_models(
        &mut self,
        asr_billing_model: String,
        translate: Option<&ResolvedModel>,
        translator: Option<DashScopeTextTranslator>,
    ) {
        self.asr_billing_model = Some(asr_billing_model);
        self.translate_model_fingerprint = Self::resolved_translate_fingerprint(translate);
        self.translator = translator;
    }

    pub async fn run(mut self) {
        loop {
            let reconnect_sleep = async {
                match self.reconnect_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let manual_translate_sleep = async {
                match self.manual_translate_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let draft_typing_sleep = async {
                match self.draft_typing_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let recv_audio = async {
                match self.audio_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                biased;
                maybe_cmd = self.cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(SpeakCommand::StartListening) => self.handle_start_listening(),
                        Some(SpeakCommand::StopListening) => self.handle_stop_listening(),
                        Some(SpeakCommand::Clear) => self.handle_clear(),
                        Some(SpeakCommand::SendText(text)) => self.handle_send_text(text),
                        Some(SpeakCommand::SetAutoSend(enabled)) => {
                            if self.auto_send != enabled {
                                self.cancel_in_flight_preview_translations();
                            }
                            self.auto_send = enabled;
                            if enabled {
                                self.clear_manual_draft_state();
                                if self.draft_typing_deadline.take().is_some() {
                                    self.sync_typing_indicator();
                                }
                                if self.limit_reached {
                                    self.limit_reached = false;
                                    if self.listening
                                        && !self.fatal_error_latched
                                        && !self.speech_open
                                    {
                                        self.emit_status("待命", 0, false);
                                    }
                                }
                            } else if self.manual_edit_mode {
                                // Clear legacy read-only transcript/preview buffers so desktop
                                // manual SpeechChunk updates start cleanly without duplication.
                                self.transcript.clear();
                                self.preview_utterances.clear();
                            }
                            info!(auto_send = enabled, "Updated Speak auto-send mode");
                        }
                        Some(SpeakCommand::SetTranslateTargets(targets)) => {
                            self.handle_set_translate_targets(targets);
                        }
                        Some(SpeakCommand::SetSendTranslationOnly(enabled)) => {
                            self.speak_cfg.send_translation_only = enabled;
                            self.update_translation_policy();
                            if self.limit_reached && self.is_translation_only_active() {
                                self.limit_reached = false;
                                if self.listening
                                    && !self.fatal_error_latched
                                    && !self.speech_open
                                {
                                    self.emit_status("待命", 0, false);
                                }
                            }
                            if self.translation_failed
                                && self.listening
                                && self.mic.is_some()
                                && !self.fatal_error_latched
                                && !self.speech_open
                            {
                                self.emit_status("待命", 0, false);
                            }
                            info!(
                                send_translation_only = enabled,
                                "Updated Speak send-translation-only mode"
                            );
                            if self.is_desktop_manual_edit_active() {
                                self.emit_manual_translation_preview(self.current_manual_hint());
                            } else {
                                self.emit_transcript();
                            }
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
                            if self.listening {
                                self.handle_send_manual_draft(text);
                            }
                        }
                        Some(SpeakCommand::UpdateModels {
                            speak,
                            asr,
                            translate,
                        }) => {
                            self.handle_update_models(speak, asr, translate);
                        }
                        Some(SpeakCommand::UpdateAudioConfig(new_audio)) => {
                            self.handle_update_audio_config(new_audio);
                        }
                        Some(SpeakCommand::ResetUsage) => {
                            self.handle_reset_usage();
                        }
                        Some(SpeakCommand::Shutdown) | None => {
                            self.handle_stop_listening();
                            self.flush_usage_to_disk(true);
                            info!(
                                streamed_secs = format_args!("{:.1}", self.usage.total_seconds()),
                                "SpeakSessionManager shut down cleanly"
                            );
                            break;
                        }
                    }
                }
                maybe_stt = self.stt_event_rx.recv() => {
                    if let Some(ev) = maybe_stt {
                        self.handle_session_event(ev);
                    }
                }
                maybe_tr = self.translate_rx.recv() => {
                    if let Some(outcome) = maybe_tr {
                        self.handle_translate_outcome(outcome);
                    }
                }
                _ = reconnect_sleep => {
                    self.reconnect_deadline = None;
                    if self.listening && self.speech_open && self.active_stt.is_none() && !self.fatal_error_latched && !self.limit_reached {
                        self.spawn_stt_session();
                    }
                }
                _ = manual_translate_sleep => {
                    self.manual_translate_deadline = None;
                    self.trigger_manual_draft_translation_preview();
                }
                _ = draft_typing_sleep => {
                    if self.draft_typing_deadline.take().is_some() {
                        self.sync_typing_indicator();
                    }
                }
                maybe_audio = recv_audio => {
                    if let Some((generation, ev)) = maybe_audio {
                        self.handle_capture_event(generation, ev);
                    } else {
                        self.handle_mic_disconnect();
                    }
                }
            }
        }
    }

    fn emit_status(&self, text: impl Into<String>, level: i32, vad_active: bool) {
        self.emit_status_with_detail(text, level, vad_active, "");
    }

    fn emit_status_with_detail(
        &self,
        text: impl Into<String>,
        level: i32,
        vad_active: bool,
        error_detail: impl Into<String>,
    ) {
        let (text, level, vad_active, error_detail) = if self.listening && self.mic_failed {
            (
                "麦克风异常".to_string(),
                3,
                false,
                self.mic_error_detail
                    .clone()
                    .unwrap_or_else(|| "麦克风捕获异常，请检查设备连接".to_string()),
            )
        } else if level == 0 && self.translation_failed {
            (
                self.translation_failed_status_text().to_string(),
                3,
                vad_active,
                self.translation_error_detail
                    .clone()
                    .unwrap_or_else(|| "文本翻译失败，请检查模型配置或网络状态".to_string()),
            )
        } else if level == 0
            && self.listening
            && (self.outbox.translating() || !self.translate_cancels.is_empty())
        {
            ("翻译中".to_string(), 1, false, String::new())
        } else {
            (text.into(), level, vad_active, error_detail.into())
        };
        let _ = self.ui_tx.send(SpeakUiUpdate::Status {
            generation: self.generation,
            text,
            level,
            vad_active,
            error_detail,
        });
    }

    fn is_translation_only_active(&self) -> bool {
        self.send_translation_only && self.translate_targets.any()
    }

    pub(super) fn translation_failed_status_text(&self) -> &'static str {
        if self.is_translation_only_active() {
            TRANSLATION_FAILED
        } else {
            TRANSLATION_FAILED_FALLBACK
        }
    }

    fn emit_usage(&mut self, snap: UsageSnapshot, force: bool) {
        if !force
            && self.last_usage_unsaved == snap.unsaved
            && self.last_usage_emit.elapsed() < Duration::from_millis(250)
        {
            return;
        }
        self.last_usage_emit = Instant::now();
        self.last_usage_unsaved = snap.unsaved;
        let _ = self.ui_tx.send(SpeakUiUpdate::UsageUpdated(snap));
    }

    fn record_streamed_bytes(&mut self, byte_len: usize) {
        if byte_len == 0 {
            return;
        }
        self.usage.record_bytes(byte_len);
    }

    fn record_token_usage_for_model(&mut self, delta: SttTokenUsage, model: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(ref store) = self.usage_store {
            match store.record_tokens(delta.input_tokens, delta.output_tokens, model) {
                Ok(snap) => self.emit_usage(snap, false),
                Err(err) => {
                    warn!(%err, "Failed to persist usage.json");
                    self.emit_usage(store.snapshot(), false);
                }
            }
        }
    }

    fn flush_usage_to_disk(&mut self, force_emit: bool) {
        if let Some(store) = &self.usage_store {
            self.emit_usage(store.snapshot(), force_emit);
        }
    }

    fn handle_reset_usage(&mut self) {
        if let Some(ref store) = self.usage_store {
            match store.reset_all() {
                Ok(snap) => self.emit_usage(snap, true),
                Err(err) => {
                    warn!(%err, "Failed to reset usage.json");
                    self.emit_usage(store.snapshot(), true);
                    return;
                }
            }
        }
        info!("Reset local speech usage statistics");
    }

    /// Synchronize VRChat `/chatbox/typing` from the logical OR of active speech and
    /// active draft editing so neither source prematurely clears the other.
    fn sync_typing_indicator(&self) {
        self.outbox
            .typing(self.speech_open || self.draft_typing_deadline.is_some());
    }

    fn handle_set_draft_typing(&mut self, active: bool) {
        if active {
            if !self.listening {
                return;
            }
            self.draft_typing_deadline = Some(Instant::now() + DRAFT_TYPING_IDLE_TIMEOUT);
            self.sync_typing_indicator();
        } else if self.draft_typing_deadline.take().is_some() {
            self.sync_typing_indicator();
        }
    }

    fn advance_generation_and_hard_cancel(&mut self, clear_transcript: bool) {
        self.generation = self.generation.saturating_add(1);
        let _ = self
            .ui_tx
            .send(SpeakUiUpdate::GenerationAdvanced(self.generation));

        if let Some(sess) = self.active_stt.take() {
            let _ = sess.cancel_tx.send(true);
            debug!(
                old_gen = sess.generation,
                session_id = sess.session_id,
                new_gen = self.generation,
                "Hard-cancelled active STT session"
            );
        }
        for (sid, cancel_tx) in self.finishing_cancels.drain(..) {
            let _ = cancel_tx.send(true);
            debug!(
                session_id = sid,
                new_gen = self.generation,
                "Hard-cancelled finishing STT session"
            );
        }
        self.cancel_in_flight_preview_translations();
        self.manual_active_partials.clear();
        self.manual_translate_deadline = None;
        // A worker can still publish old frames after a one-time drain. Filter at
        // consumption without discarding the first SpeechStart from the new epoch.
        if let Some(mic) = self.mic.as_ref() {
            self.audio_generation = mic.reset_generation();
        }

        self.speech_open = false;
        self.draft_typing_deadline = None;
        self.reconnect_deadline = None;
        self.reconnect_attempts = 0;
        self.fatal_error_latched = false;
        self.sync_typing_indicator();

        if clear_transcript {
            self.translation_failed = false;
            self.translation_error_detail = None;
            self.limit_reached = false;
            self.transcript.clear();
            self.preview_utterances.clear();
            self.clear_manual_draft_state();
            if !self.is_desktop_manual_edit_active() {
                self.emit_transcript();
            } else {
                self.emit_manual_translation_preview(String::new());
            }
        }
    }

    fn handle_start_listening(&mut self) {
        if self.listening {
            return;
        }
        self.listening = true;
        self.outbox.clear();
        self.translation_failed = false;
        self.translation_error_detail = None;
        // Clear any stale preview transcript left over from the previous time Speak HUD was open.
        self.generation = self.generation.saturating_add(1);
        let _ = self
            .ui_tx
            .send(SpeakUiUpdate::GenerationAdvanced(self.generation));
        self.limit_reached = false;
        self.transcript.clear();
        self.preview_utterances.clear();
        self.clear_manual_draft_state();
        self.cancel_in_flight_preview_translations();
        if !self.is_desktop_manual_edit_active() {
            self.emit_transcript();
        } else {
            self.emit_manual_translation_preview(String::new());
        }
        self.fatal_error_latched = false;
        self.reconnect_attempts = 0;
        self.reconnect_deadline = None;

        self.open_mic();
    }

    fn open_mic(&mut self) {
        let (audio_tx, audio_rx) = mpsc::channel(128);
        match start_tagged_mic_capture(&self.audio_cfg, audio_tx) {
            Ok(handle) => {
                self.audio_generation = 0;
                self.mic_failed = false;
                self.mic_error_detail = None;
                let name = handle.device_name().to_string();
                let _ = self.ui_tx.send(SpeakUiUpdate::MicName(name));
                self.mic = Some(handle);
                self.audio_rx = Some(audio_rx);
                self.emit_status("待命", 0, false);
            }
            Err(err) => {
                self.mic_failed = true;
                self.mic_error_detail = Some(format_hud_error_detail(&format!(
                    "麦克风打开失败：{err}"
                )));
                warn!(%err, "Failed to open microphone capture");
                let _ = self.ui_tx.send(SpeakUiUpdate::MicName(String::new()));
                self.emit_status("麦克风异常", 3, false);
            }
        }
    }

    fn handle_stop_listening(&mut self) {
        self.outbox.clear();
        let _ = self.ui_tx.send(SpeakUiUpdate::ClearManualRetries);
        self.translation_failed = false;
        self.translation_error_detail = None;
        self.mic_failed = false;
        self.mic_error_detail = None;
        self.listening = false;
        self.limit_reached = false;
        self.advance_generation_and_hard_cancel(false);
        self.flush_usage_to_disk(false);
        self.mic = None; // Drops cpal::Stream immediately -> OS mic indicator turns off
        self.audio_rx = None;
        self.emit_status("待命", 0, false);
        let _ = self.ui_tx.send(SpeakUiUpdate::WaveformLevel(0.0));
        info!("Stopped Speak microphone capture and closed STT session");
    }

    fn handle_clear(&mut self) {
        self.outbox.clear();
        let _ = self.ui_tx.send(SpeakUiUpdate::ClearManualRetries);
        self.advance_generation_and_hard_cancel(true);
        self.flush_usage_to_disk(false);
        if self.listening {
            if self.mic.is_some() {
                self.emit_status("待命", 0, false);
            } else {
                self.emit_status("麦克风异常", 3, false);
            }
        }
    }

    #[cfg(test)]
    fn handle_update_provider_config(&mut self, new_cfg: SpeakProviderConfig) {
        let translate_model_changed = self.speak_cfg.translate_model != new_cfg.translate_model
            || self.speak_cfg.base_url != new_cfg.base_url;
        self.speak_cfg = new_cfg.clone();
        self.asr_billing_model = None;
        self.translate_model_fingerprint = format!(
            "{}|{}",
            self.speak_cfg.translate_base_url, self.speak_cfg.translate_model
        );
        self.update_translation_policy();
        self.translator = DashScopeTextTranslator::from_speak_config(&self.speak_cfg).ok();
        self.provider = Arc::new(DashScopeParaformerProvider::new(new_cfg));
        self.finish_provider_reload(translate_model_changed);
    }

    fn handle_update_models(
        &mut self,
        new_cfg: SpeakProviderConfig,
        asr: Option<ResolvedModel>,
        translate: Option<ResolvedModel>,
    ) {
        let next_mt_fp = Self::resolved_translate_fingerprint(translate.as_ref());
        let translate_model_changed = self.translate_model_fingerprint != next_mt_fp;
        self.speak_cfg = new_cfg;
        self.translate_model_fingerprint = next_mt_fp;
        self.asr_billing_model = asr.as_ref().map(ResolvedModel::billing_key);
        self.update_translation_policy();
        self.translator = build_text_translator(translate.as_ref(), "en").map(|a| (*a).clone());
        self.provider = build_stt_provider(asr.as_ref(), &self.speak_cfg);
        self.finish_provider_reload(translate_model_changed);
    }

    fn finish_provider_reload(&mut self, translate_model_changed: bool) {
        self.translation_failed = false;
        self.translation_error_detail = None;
        self.advance_generation_and_hard_cancel(false);
        if translate_model_changed {
            // Invalidate cached translations from the old model so subsequent previews/sends
            // re-translate with the newly selected model.
            self.manual_cached_translations.clear();
            self.manual_translation_dirty = !self.manual_draft_text.trim().is_empty();
            for u in &mut self.preview_utterances {
                u.translations.clear();
            }
            if self.is_desktop_manual_edit_active() {
                if self.translate_targets.any() && !self.manual_draft_text.trim().is_empty() {
                    if self.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
                        self.emit_manual_translation_preview(
                            "已切换翻译模型，发送时将重新翻译".to_string(),
                        );
                    } else {
                        self.trigger_manual_draft_translation_preview();
                    }
                } else {
                    self.emit_manual_translation_preview(String::new());
                }
            } else {
                self.emit_transcript();
            }
        }
        if self.listening && self.mic.is_some() {
            self.emit_status("待命", 0, false);
        }
        info!(
            base_url = %self.speak_cfg.base_url,
            model = %self.asr_billing_model.as_deref().unwrap_or(self.speak_cfg.model.as_str()),
            translate_model = %self.speak_cfg.translate_model,
            "Hot-reloaded Speak provider configuration"
        );
    }

    fn handle_update_audio_config(&mut self, new_audio: AudioConfig) {
        self.audio_cfg = new_audio;
        if !self.listening {
            info!(
                device = %self.audio_cfg.microphone_device,
                local_vad = self.audio_cfg.local_vad_enabled,
                sensitivity = self.audio_cfg.vad_sensitivity,
                hangover_ms = self.audio_cfg.vad_silence_threshold_ms,
                "Updated Speak audio configuration (will apply on next listen)"
            );
            return;
        }

        // Reopen microphone stream cleanly with the newly selected device & VAD parameters.
        self.advance_generation_and_hard_cancel(false);
        self.mic = None;
        self.audio_rx = None;
        self.open_mic();
    }

    fn handle_mic_disconnect(&mut self) {
        self.audio_rx = None;
        self.mic = None;
        self.mic_failed = true;
        self.mic_error_detail =
            Some("麦克风音频流已断开，请检查设备连接或在设置中重新选择麦克风".to_string());
        // A full event queue can lose both DeviceError and the final SpeechEnd.
        if self.speech_open {
            self.handle_audio_event(AudioEvent::SpeechEnd);
        }
        let _ = self.ui_tx.send(SpeakUiUpdate::MicName(String::new()));
        self.emit_status("麦克风异常", 3, false);
    }

    fn handle_capture_event(&mut self, generation: usize, ev: AudioEvent) {
        if generation >= self.audio_generation || matches!(ev, AudioEvent::DeviceError(_)) {
            self.handle_audio_event(ev);
        }
    }

    fn handle_audio_event(&mut self, ev: AudioEvent) {
        if !self.listening {
            return;
        }
        match ev {
            AudioEvent::SourceStatus(_) => {}
            AudioEvent::InputLevel(level) => {
                let _ = self.ui_tx.send(SpeakUiUpdate::WaveformLevel(level));
            }
            AudioEvent::DeviceError(msg) => {
                warn!(error = %msg, "Microphone device reported stream error");
                self.mic_failed = true;
                self.mic_error_detail = Some(format_hud_error_detail(&format!(
                    "麦克风设备异常：{msg}"
                )));
                self.emit_status("麦克风异常", 3, false);
            }
            AudioEvent::SpeechStart => {
                self.mic_failed = false;
                self.mic_error_detail = None;
                if self.limit_reached || self.speech_open {
                    return;
                }
                // A new VAD onset, not a successful handshake, starts a new retry budget.
                self.reconnect_attempts = 0;
                self.reconnect_deadline = None;
                self.speech_open = true;
                self.sync_typing_indicator();

                if self.fatal_error_latched {
                    // Do not reconnect in a loop after a fatal auth/key error; wait for user Clear/reopen.
                    return;
                }

                if let Some(sess) = self.active_stt.as_ref() {
                    if sess.connected_since.is_some() {
                        self.emit_status("识别中", 1, true);
                    } else {
                        self.emit_status("连接中", 3, true);
                    }
                } else {
                    self.spawn_stt_session();
                }
            }
            AudioEvent::PcmFrame(samples) => {
                if !self.speech_open || self.fatal_error_latched || self.limit_reached {
                    return;
                }
                // Only SpeechStart and the backoff timer may initiate connections.
                let sent_bytes = if let Some(sess) = self.active_stt.as_mut() {
                    let bytes = pcm16_to_le_bytes(&samples);
                    sess.pcm_accum.extend_from_slice(&bytes);
                    if sess.pcm_accum.len() >= PCM_AGGREGATE_BYTES {
                        let chunk = std::mem::replace(
                            &mut sess.pcm_accum,
                            Vec::with_capacity(PCM_AGGREGATE_BYTES),
                        );
                        let len = chunk.len();
                        sess.audio_tx
                            .try_send(SttAudioInput::PcmBytes(chunk), InputKind::Pcm);
                        len
                    } else {
                        0
                    }
                } else {
                    0
                };
                if sent_bytes > 0 {
                    self.record_streamed_bytes(sent_bytes);
                }
            }
            AudioEvent::SpeechEnd => {
                // Reset closes the capture gate after the draft has already been consumed.
                if !self.speech_open {
                    return;
                }
                self.speech_open = false;
                self.reconnect_deadline = None;
                self.sync_typing_indicator();

                // Flush any remaining sub-64ms tail bytes and immediately trigger graceful
                // `finish-task` so cloud ASR returns `sentence_end: true` promptly instead of
                // stalling until idle timeout (works for both `streaming` and `message` models
                // without streaming extra silence tokens).
                let mut tail_bytes = 0usize;
                if let Some(mut sess) = self.active_stt.take() {
                    if !sess.pcm_accum.is_empty() {
                        let tail = std::mem::take(&mut sess.pcm_accum);
                        tail_bytes = tail.len();
                        sess.audio_tx
                            .try_send(SttAudioInput::PcmBytes(tail), InputKind::Pcm);
                    }
                    sess.audio_tx
                        .try_send(SttAudioInput::Finish, InputKind::Finish);
                    // Retain `cancel_tx` without sending `true` so Clear/Close can still hard-cancel,
                    // while dropping `audio_tx` guarantees the provider sends `finish-task`.
                    self.finishing_cancels
                        .push((sess.session_id, sess.cancel_tx));
                    debug!(
                        generation = sess.generation,
                        session_id = sess.session_id,
                        "Local VAD SpeechEnd reached; requested graceful finish-task"
                    );
                }
                if tail_bytes > 0 {
                    self.record_streamed_bytes(tail_bytes);
                }
                self.flush_usage_to_disk(false);

                if !self.fatal_error_latched && !self.limit_reached {
                    self.emit_status("待命", 0, false);
                }
            }
        }
    }

    fn spawn_stt_session(&mut self) {
        let generation = self.generation;
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        let (audio_tx, audio_rx) = mpsc::channel(128);
        let (raw_ev_tx, mut raw_ev_rx) = mpsc::channel(64);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let provider = Arc::clone(&self.provider);
        let model: Arc<str> = Arc::from(
            self.asr_billing_model
                .as_deref()
                .unwrap_or(self.speak_cfg.model.as_str()),
        );
        let fwd_tx = self.stt_event_tx.clone();

        tokio::spawn(async move {
            let fwd = tokio::spawn(async move {
                while let Some(ev) = raw_ev_rx.recv().await {
                    let stamped = SessionEvent {
                        generation,
                        session_id,
                        model: Arc::clone(&model),
                        event: ev,
                    };
                    if fwd_tx.send(stamped).await.is_err() {
                        break;
                    }
                }
            });
            let _ = provider.run_session(audio_rx, raw_ev_tx, cancel_rx).await;
            let _ = fwd.await;
        });

        self.active_stt = Some(ActiveSttSession {
            generation,
            session_id,
            audio_tx: ProviderAudioTx::new(audio_tx, "Speak", session_id),
            cancel_tx,
            connected_since: None,
            pcm_accum: Vec::with_capacity(PCM_AGGREGATE_BYTES),
        });
        self.emit_status("连接中", 3, self.speech_open);
    }

    fn handle_session_event(&mut self, ev: SessionEvent) {
        // Usage survives cancellation and belongs to the model that started this session.
        match ev.event {
            SttProviderEvent::TokenUsageDelta(delta) => {
                self.record_token_usage_for_model(delta, &ev.model);
            }
            event => self.handle_stt_event(ev.generation, ev.session_id, event),
        }
    }

    fn schedule_reconnect(&mut self, exhausted_status: &str, error_detail: String) {
        if self.listening
            && self.speech_open
            && !self.fatal_error_latched
            && !self.limit_reached
            && self.reconnect_attempts < MAX_RECONNECT_ATTEMPTS
        {
            let backoff = Duration::from_secs(1 << self.reconnect_attempts);
            self.reconnect_attempts += 1;
            let attempt = self.reconnect_attempts;
            self.reconnect_deadline = Some(Instant::now() + backoff);
            let reconnect_detail = if error_detail.is_empty() {
                format!("连接中断，正在尝试第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次重连…")
            } else {
                format!("正在重连（第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次）：{error_detail}")
            };
            self.emit_status_with_detail("重连中", 3, true, reconnect_detail);
        } else {
            self.emit_status_with_detail(exhausted_status, 3, false, error_detail);
        }
    }

    fn handle_stt_event(&mut self, ev_gen: u64, ev_session_id: u64, ev: SttProviderEvent) {
        if matches!(ev, SttProviderEvent::Finished | SttProviderEvent::Error(_)) {
            self.finishing_cancels
                .retain(|(sid, _)| *sid != ev_session_id);
        }

        if ev_gen != self.generation {
            debug!(
                ev_gen,
                ev_session_id,
                current_gen = self.generation,
                "Dropped stale STT event from cancelled generation"
            );
            return;
        }

        // Bypass emits one onset for the entire capture. A real transcript, or a
        // sustained connection during silence, earns a fresh retry budget. A handshake
        // alone must not turn a connect/disconnect loop into unlimited retries.
        if !self.audio_cfg.local_vad_enabled
            && self.active_stt.as_ref().is_some_and(|s| {
                s.session_id == ev_session_id
                    && (matches!(&ev, SttProviderEvent::Transcript(t) if !t.text.trim().is_empty())
                        || s.connected_since
                            .is_some_and(|at| at.elapsed() >= Duration::from_secs(30)))
            })
        {
            self.reconnect_attempts = 0;
        }
        match ev {
            SttProviderEvent::TokenUsageDelta(_) => unreachable!(),
            SttProviderEvent::Connected => {
                let is_active = self
                    .active_stt
                    .as_ref()
                    .map_or(false, |s| s.session_id == ev_session_id);
                if is_active {
                    if let Some(sess) = self.active_stt.as_mut() {
                        sess.connected_since = Some(Instant::now());
                    }
                    if self.speech_open {
                        self.emit_status("识别中", 1, true);
                    } else {
                        self.emit_status("待命", 0, false);
                    }
                }
            }
            SttProviderEvent::Transcript(stt) => {
                if self.is_desktop_manual_edit_active() {
                    let trimmed = stt.text.trim().to_string();
                    if stt.is_final {
                        self.manual_active_partials
                            .retain(|(sid, _)| *sid != ev_session_id);
                    } else if !trimmed.is_empty() {
                        if let Some((_, existing)) = self
                            .manual_active_partials
                            .iter_mut()
                            .find(|(sid, _)| *sid == ev_session_id)
                        {
                            *existing = trimmed.clone();
                        } else {
                            self.manual_active_partials
                                .push((ev_session_id, trimmed.clone()));
                        }
                    }
                    let _ = self.ui_tx.send(SpeakUiUpdate::SpeechChunk {
                        generation: self.generation,
                        session_id: ev_session_id,
                        text: trimmed,
                        is_final: stt.is_final,
                    });
                    return;
                }

                let is_final = stt.is_final;
                self.transcript.apply_session_event(ev_session_id, stt);
                if self.auto_send && is_final {
                    self.auto_send_committed_if_nonempty();
                    self.emit_transcript();
                } else if !self.auto_send && is_final && self.translate_targets.any() {
                    self.commit_manual_with_translation_if_enabled();
                    self.emit_transcript();
                } else {
                    let full = self.transcript.full_text();
                    if !self.is_translation_only_active() && full.chars().count() >= self.max_chars
                    {
                        // Keep the complete last ASR update for a manual translation.
                        // Only its preview and the eventual OSC payload must fit.
                        let source = if self.translate_targets.any() {
                            full
                        } else {
                            truncate_chars(&full, self.max_chars)
                        };
                        self.transcript.set_final_exact(source);
                        if self.auto_send {
                            // Hands-free auto-send: flush the capped utterance immediately and
                            // restart cleanly on the next speech onset instead of latching dead.
                            self.auto_send_committed_if_nonempty();
                            self.advance_generation_and_hard_cancel(false);
                            self.flush_usage_to_disk(false);
                            self.emit_transcript();
                            if self.listening && !self.fatal_error_latched {
                                self.emit_status("待命", 0, false);
                            }
                            info!(
                                max_chars = self.max_chars,
                                "Auto-send partial reached character cap; flushed and reset recognition"
                            );
                        } else {
                            self.limit_reached = true;
                            // Immediately stop recognition and hard-cancel the active Bailian stream.
                            self.advance_generation_and_hard_cancel(false);
                            self.flush_usage_to_disk(false);
                            self.emit_transcript();
                            self.emit_status("字数已满", 2, false);
                            info!(
                                max_chars = self.max_chars,
                                "Speak preview reached character cap; stopped recognition"
                            );
                        }
                    } else {
                        self.emit_transcript();
                    }
                }
            }
            SttProviderEvent::Finished => {
                self.flush_usage_to_disk(false);
                self.commit_residual(ev_session_id);
                if self
                    .active_stt
                    .as_ref()
                    .map_or(false, |s| s.session_id == ev_session_id)
                {
                    self.active_stt = None;
                    // Normal SpeechEnd already moved this stream to finishing_cancels.
                    // A server-initiated finish during bypass gets no new VAD onset.
                    if self.speech_open && !self.fatal_error_latched {
                        self.schedule_reconnect(
                            "识别提前结束",
                            "语音识别连接被服务端提前关闭".to_string(),
                        );
                    }
                }
                if self.listening
                    && !self.speech_open
                    && !self.fatal_error_latched
                    && !self.limit_reached
                {
                    self.emit_status("待命", 0, false);
                }
            }
            SttProviderEvent::Error(err) => {
                let is_active = self
                    .active_stt
                    .as_ref()
                    .map_or(false, |s| s.session_id == ev_session_id);
                if is_active {
                    self.active_stt = None;
                }
                if err.is_fatal() {
                    warn!(%err, session_id = ev_session_id, "Fatal STT error (will not auto-retry)");
                    self.cleanup_failed_session_partial(ev_session_id, is_active);
                    self.fatal_error_latched = true;
                    self.reconnect_deadline = None;
                    if self.speech_open {
                        // In bypass mode (no local VAD SpeechEnd), explicitly drop the VRChat
                        // /chatbox/typing indicator when a fatal error halts recognition.
                        self.speech_open = false;
                        self.sync_typing_indicator();
                    }
                    self.emit_status_with_detail(
                        err.hud_status_text(),
                        3,
                        false,
                        err.hud_error_detail(),
                    );
                } else if is_active {
                    warn!(%err, session_id = ev_session_id, attempt = self.reconnect_attempts + 1, "Transient STT error");
                    self.cleanup_failed_session_partial(ev_session_id, true);
                    self.schedule_reconnect(err.hud_status_text(), err.hud_error_detail());
                } else {
                    // Transient error on an already-finishing session: flush any partial text so it
                    // isn't stranded, without disturbing a newly opened active session.
                    warn!(%err, session_id = ev_session_id, "Transient STT error on finishing session");
                    self.commit_residual(ev_session_id);
                }
            }
        }
    }

    /// Clear or settle residual non-final partial text belonging to a failed STT session so it
    /// cannot remain permanently stuck in the preview after the session terminates.
    fn cleanup_failed_session_partial(&mut self, ev_session_id: u64, is_active: bool) {
        if self.is_desktop_manual_edit_active() {
            // Finalize the desktop editor's voice anchor for this failed session cleanly.
            self.commit_residual(ev_session_id);
        } else if is_active && self.auto_send {
            // In auto-send mode, discard an interrupted active partial instead of firing a
            // half-recognized utterance into VRChat.
            if self.transcript.discard_session_active(ev_session_id) {
                self.emit_transcript();
            }
        } else if self.transcript.discard_session_active(ev_session_id) {
            self.emit_transcript();
        }
    }

    fn commit_residual(&mut self, ev_session_id: u64) {
        if self.is_desktop_manual_edit_active() {
            if let Some(pos) = self
                .manual_active_partials
                .iter()
                .position(|(sid, _)| *sid == ev_session_id)
            {
                let (_, residual) = self.manual_active_partials.remove(pos);
                if !residual.trim().is_empty() {
                    let _ = self.ui_tx.send(SpeakUiUpdate::SpeechChunk {
                        generation: self.generation,
                        session_id: ev_session_id,
                        text: residual,
                        is_final: true,
                    });
                }
            }
        } else if self.transcript.commit_session_active(ev_session_id) {
            if self.auto_send {
                self.auto_send_committed_if_nonempty();
            } else if self.translate_targets.any() {
                self.commit_manual_with_translation_if_enabled();
            }
            self.emit_transcript();
        }
    }
}

#[cfg(test)]
mod regression;

#[cfg(test)]
mod tests;
