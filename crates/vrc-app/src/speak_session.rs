//! Speak channel background orchestration: microphone capture, streaming STT, draft translation, and OSC delivery.
//!
//! Splits responsibilities into cohesive submodules:
//! - `controller`: Main-thread [`SpeakController`] handle, command queue, and HUD state application.
//! - `chatbox`: 10-second two-sentence per-language merging (`ChatboxHistoryMerger`) and configurable max-char truncation (default 144).
//! - `capture` and `recognition`: independent audio epochs, active and finishing STT streams.
//! - `manual_draft` and `preview`: editable and read-only text snapshots.
//! - `translation` and `sending`: cancellable previews and ordered confirmations.
//! - `commands`, `editing`, `speech`: synchronous transitions coordinated by this task.
//! - `policy`, `reconnect`, `usage`: effective preferences, retry budget and metering.
//! - `osc_sender`: Rate-limited UDP OSC delivery task and `/chatbox/typing` coordination.
//! - `transcript`: Committed/partial sentence accumulation (`SpeakTranscriptBuffer`).
//! - `waveform`: 14-bar rolling audio meter ring buffer (`WaveformRing`).

mod capture;
mod chatbox;
mod commands;
mod controller;
mod editing;
mod manual_draft;
mod osc_sender;
mod policy;
mod preview;
mod recognition;
mod reconnect;
mod sending;
mod speech;
mod transcript;
mod translation;
mod usage;
mod waveform;

use capture::MicCapture;
use manual_draft::ManualDraft;
use policy::SpeakPolicy;
use preview::SpeechPreview;
use recognition::Recognition;
use translation::{JobId, TranslationJobs};
use usage::UsageReporter;

pub use chatbox::{CHATBOX_PREV_RETENTION, ChatboxHistoryMerger, SpeakTranslateTargets};
pub use controller::SpeakController;
pub use transcript::SpeakTranscriptBuffer;
pub use waveform::{WAVEFORM_BAR_COUNT, WaveformRing};

use osc_sender::{OscTaskMsg, Outbox};
use std::time::Duration;
#[cfg(test)]
use {
    crate::provider_audio::ProviderAudioTx,
    chatbox::{
        ChatboxUtterance, PreviewUtterance, compose_manual_preview_utterance,
        format_grouped_orig_only, format_grouped_translations_only, visible_draft,
    },
    preview::UtteranceId,
    recognition::ActiveSttSession,
    std::sync::Arc,
    tokio::sync::watch,
    translation::{RetryTarget, SpeakTranslateOutcome, TranslationPurpose},
    vrc_audio::AudioEvent,
    vrc_speech::{
        DashScopeParaformerProvider, DashScopeTextTranslator, SpeechToTextProvider, SttAudioInput,
        SttProviderEvent, SttTokenUsage,
    },
};

use tokio::{sync::mpsc, time::Instant};
use tracing::info;
use vrc_core::{
    AudioConfig, DesktopEditTranslateMode, ResolvedModel, SharedUsageStore, SpeakProviderConfig,
    UsageSnapshot,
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
    /// Confirm the editor's committed text before switching modes, as one ordered command.
    EnableAutoSend(String),
    /// Switch to manual mode without consuming the current preview.
    DisableAutoSend,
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
        asr_change: crate::settings_actions::ModelChange,
        mt_change: crate::settings_actions::ModelChange,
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

/// Single writer for Speak. Recognition follows `generation`; previews validate their
/// original registration across input-only reloads. Outbox owns confirmed sends.
pub struct SpeakSessionManager {
    generation: u64,
    cmd_rx: mpsc::UnboundedReceiver<SpeakCommand>,
    ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
    policy: SpeakPolicy,
    capture: MicCapture,
    recognition: Recognition,
    manual: ManualDraft,
    preview: SpeechPreview,
    translations: TranslationJobs,
    outbox: Outbox,
    usage: UsageReporter,
    limit_reached: bool,
    draft_typing_deadline: Option<Instant>,
}

async fn wait_deadline(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl SpeakSessionManager {
    fn new(
        audio_cfg: AudioConfig,
        speak_cfg: SpeakProviderConfig,
        max_chars: usize,
        auto_send: bool,
        recognition: Recognition,
        usage_store: Option<SharedUsageStore>,
        cmd_rx: mpsc::UnboundedReceiver<SpeakCommand>,
        ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
        osc_tx: mpsc::UnboundedSender<OscTaskMsg>,
    ) -> Self {
        Self {
            generation: 0,
            cmd_rx,
            usage: UsageReporter::new(usage_store, ui_tx.clone()),
            ui_tx,
            capture: MicCapture::new(audio_cfg),
            recognition,
            translations: TranslationJobs::new(),
            policy: SpeakPolicy::new(speak_cfg, max_chars, auto_send),
            manual: Default::default(),
            preview: Default::default(),
            outbox: Outbox::new(osc_tx),
            limit_reached: false,
            draft_typing_deadline: None,
        }
    }

    /// Drive commands before provider completions, timers and capture. Shutdown releases the mic.
    pub async fn run(mut self) {
        loop {
            let retry = self.recognition.retry().deadline();
            tokio::select! {
                biased;
                cmd = self.cmd_rx.recv() => {
                    if self.handle_command(cmd) { break; }
                }
                Some(event) = self.recognition.events.recv() => self.handle_session_event(event),
                Some(outcome) = self.translations.results.recv() => self.handle_translate_outcome(outcome),
                _ = wait_deadline(retry) => {
                    if self.recognition.take_retry() && self.capture.listening() && !self.limit_reached {
                        self.spawn_stt_session();
                    }
                }
                _ = wait_deadline(self.manual.deadline()) => {
                    self.manual.cancel_preview();
                    self.trigger_manual_draft_translation_preview();
                }
                _ = wait_deadline(self.draft_typing_deadline) => self.handle_set_draft_typing(false),
                audio = self.capture.recv() => match audio {
                    Some((generation, event)) => self.handle_capture_event(generation, event),
                    None => self.handle_mic_disconnect(),
                },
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
        let (text, level, vad_active, error_detail) = if let Some(detail) = self.capture.error() {
            ("麦克风异常".to_string(), 3, false, detail.to_owned())
        } else if let Some(detail) = self.translations.error.as_ref().filter(|_| level == 0) {
            (
                self.translation_failed_status_text().to_string(),
                3,
                vad_active,
                detail.clone(),
            )
        } else if level == 0
            && self.capture.listening()
            && (self.outbox.translating() || self.translations.has_previews())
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

    pub(super) fn translation_failed_status_text(&self) -> &'static str {
        if self.policy.translation_only() {
            TRANSLATION_FAILED
        } else {
            TRANSLATION_FAILED_FALLBACK
        }
    }

    /// Synchronize VRChat `/chatbox/typing` from the logical OR of active speech and
    /// active draft editing so neither source prematurely clears the other.
    fn sync_typing_indicator(&self) {
        self.outbox
            .typing(self.recognition.speech_open() || self.draft_typing_deadline.is_some());
    }

    fn handle_set_draft_typing(&mut self, active: bool) {
        if active {
            if !self.capture.listening() {
                return;
            }
            self.draft_typing_deadline = Some(Instant::now() + DRAFT_TYPING_IDLE_TIMEOUT);
            self.sync_typing_indicator();
        } else if self.draft_typing_deadline.take().is_some() {
            self.sync_typing_indicator();
        }
    }

    /// Drop queued voice chunks and retire ASR streams. A model-only ASR change keeps
    /// registered translations of already captured text alive across this boundary.
    fn retire_recognition(&mut self) {
        self.generation = self.generation.saturating_add(1);
        let _ = self
            .ui_tx
            .send(SpeakUiUpdate::GenerationAdvanced(self.generation));

        self.recognition.cancel_all();
        self.manual.clear_partials();
    }

    /// Retire old recognition and preview events without cancelling confirmed sends.
    fn advance_generation(&mut self) {
        self.retire_recognition();
        self.translations.cancel_previews();
        self.manual.cancel_preview();
    }

    /// Reset a live input gate, including the OSC typing indicator. Starting a stopped
    /// microphone needs only a fresh generation, not a spurious Typing(false) command.
    fn reset_recognition(&mut self) {
        self.advance_generation();
        self.capture.reset_generation();
        self.draft_typing_deadline = None;
        self.sync_typing_indicator();
    }

    fn clear_drafts(&mut self) {
        self.translations.error = None;
        self.limit_reached = false;
        self.preview.clear();
        self.manual.clear();
        if !self.policy.manual_edit_active() {
            self.emit_transcript();
        } else {
            self.emit_manual_translation_preview(String::new());
        }
    }

    fn handle_start_listening(&mut self) {
        if self.capture.listening() {
            return;
        }
        self.outbox.clear();
        self.advance_generation();
        self.clear_drafts();
        self.open_mic();
    }

    fn open_mic(&mut self) {
        let name = self.capture.open();
        let ready = name.is_some();
        let _ = self
            .ui_tx
            .send(SpeakUiUpdate::MicName(name.unwrap_or_default()));
        if ready {
            self.emit_status("待命", 0, false);
        } else {
            self.emit_status("麦克风异常", 3, false);
        }
    }

    fn handle_stop_listening(&mut self) {
        self.outbox.clear();
        let _ = self.ui_tx.send(SpeakUiUpdate::ClearManualRetries);
        self.translations.error = None;
        self.limit_reached = false;
        self.reset_recognition();
        self.usage.publish_snapshot(false);
        self.capture.stop();
        self.emit_status("待命", 0, false);
        let _ = self.ui_tx.send(SpeakUiUpdate::WaveformLevel(0.0));
        info!("Stopped Speak microphone capture and closed STT session");
    }

    fn handle_clear(&mut self) {
        self.outbox.clear();
        let _ = self.ui_tx.send(SpeakUiUpdate::ClearManualRetries);
        self.reset_recognition();
        self.clear_drafts();
        self.usage.publish_snapshot(false);
        if self.capture.listening() {
            if self.capture.running() {
                self.emit_status("待命", 0, false);
            } else {
                self.emit_status("麦克风异常", 3, false);
            }
        }
    }
}

#[cfg(test)]
mod regression;

#[cfg(test)]
mod tests;
