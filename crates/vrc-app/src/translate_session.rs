//! Translate channel background orchestration: loopback capture, dual-mode translation, and subtitle state.
//!
//! Splits responsibilities into cohesive submodules:
//! - `controller`: Main-thread [`TranslateController`] handle, command queue, and HUD `VecModel` sync.
//! - `provider`: Unified provider construction and event normalization for hot-reloadable sessions.
//! - `live`: Plan A end-to-end Realtime LiveTranslate session lifecycle and idle timeout handling.
//! - `cascade`: Plan B cascade ASR + streaming text translation with Mandarin skip heuristic.
//! - `subtitle`: Rolling speaker-attributed subtitle buffer (`SubtitleBuffer`) and speaker color palette.

mod cascade;
mod controller;
mod live;
mod provider;
mod subtitle;
#[cfg(test)]
mod tests;

use crate::session_common::{ReconnectState, retry_detail, wait_deadline};
use cascade::CascadeState;
pub use controller::TranslateController;
use live::LiveState;
use provider::{Envelope, Event, Providers};
use std::collections::{HashMap, HashSet};
#[allow(unused_imports)] // Preserve the public subtitle helpers at their original paths.
pub use subtitle::{
    DEFAULT_SUBTITLE_BUFFER_CAPACITY, SubtitleBuffer, SubtitleEntry, speaker_color_rgb,
};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{info, warn};
use vrc_audio::{AudioEvent, LoopbackCaptureHandle, LoopbackStatus, start_tagged_loopback_capture};
use vrc_core::{
    AudioConfig, ResolvedModel, SharedHistoryStore, SharedUsageStore, TranslateMode,
    TranslateProviderConfig, UsageSnapshot,
};
use vrc_speech::{SpeechError, SttAudioInput, TranslateAudioInput, format_hud_error_detail};

/// Commands sent from the main VR / preview / settings loop to `TranslateSessionManager`.
#[derive(Debug, Clone)]
pub enum TranslateCommand {
    StartListening,
    StopListening,
    Clear,
    UpdateModels {
        translate: TranslateProviderConfig,
        /// Refresh labels for future requests without retiring the active stream.
        billing_only: bool,
        live: Option<ResolvedModel>,
        cascade_asr: Option<ResolvedModel>,
        cascade_translate: Option<ResolvedModel>,
    },
    UpdateAudioConfig(AudioConfig),
    Shutdown,
}

/// Non-blocking UI updates sent from `TranslateSessionManager` back to the main thread.
#[derive(Debug, Clone)]
pub enum TranslateUiUpdate {
    GenerationAdvanced(u64),
    SourceLabel(String),
    Status {
        generation: u64,
        text: String,
        /// 0 = gray (idle/waiting), 1 = green (active), 2 = amber (warn/waiting proc), 3 = red (err)
        level: i32,
        /// Detailed error explanation shown in the unified HUD footer (empty when healthy).
        error_detail: String,
    },
    Subtitles {
        generation: u64,
        items: Vec<SubtitleEntry>,
    },
    UsageUpdated(UsageSnapshot),
}

/// Owns capture, event ordering and subtitles across model changes. Live and Cascade own
/// their active streams; finishing streams stay cancellable until their terminal event.
pub struct TranslateSessionManager {
    audio_cfg: AudioConfig,
    translate_cfg: TranslateProviderConfig,
    usage_store: SharedUsageStore,
    history_store: Option<SharedHistoryStore>,
    recorded_utterances: HashSet<String>,
    providers: Providers,
    live: LiveState,
    cascade: CascadeState,
    retry: ReconnectState,

    cmd_rx: mpsc::UnboundedReceiver<TranslateCommand>,
    ui_tx: mpsc::UnboundedSender<TranslateUiUpdate>,

    generation: u64,
    next_session_id: u64,
    last_successful_session_id: u64,
    listening: bool,
    loopback: Option<LoopbackCaptureHandle>,
    audio_rx: Option<mpsc::Receiver<(usize, AudioEvent)>>,
    audio_generation: usize,
    last_source_status: Option<LoopbackStatus>,

    finishing: HashMap<u64, watch::Sender<bool>>,
    event_tx: mpsc::Sender<Envelope>,
    event_rx: mpsc::Receiver<Envelope>,
    subtitles: SubtitleBuffer,
    speech_open: bool,
    // Only a finishing stream's failure may be superseded by a newer handshake.
    finishing_fatal_session: Option<u64>,
}

impl TranslateSessionManager {
    fn new(
        audio_cfg: AudioConfig,
        translate_cfg: TranslateProviderConfig,
        max_entries: usize,
        usage_store: SharedUsageStore,
        history_store: Option<SharedHistoryStore>,
        providers: Providers,
        cmd_rx: mpsc::UnboundedReceiver<TranslateCommand>,
        ui_tx: mpsc::UnboundedSender<TranslateUiUpdate>,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel(128);
        Self {
            audio_cfg,
            translate_cfg,
            usage_store,
            history_store,
            recorded_utterances: HashSet::new(),
            providers,
            live: LiveState::default(),
            cascade: CascadeState::new(),
            retry: ReconnectState::default(),
            cmd_rx,
            ui_tx,
            generation: 0,
            next_session_id: 0,
            last_successful_session_id: 0,
            listening: false,
            loopback: None,
            audio_rx: None,
            audio_generation: 0,
            last_source_status: None,
            finishing: HashMap::new(),
            event_tx,
            event_rx,
            subtitles: SubtitleBuffer::new(max_entries),
            speech_open: false,
            finishing_fatal_session: None,
        }
    }

    /// Drive capture, providers and timers until shutdown or the command channel closes.
    pub async fn run(mut self) {
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(TranslateCommand::Shutdown) | None => {
                            self.stop_listening();
                            break;
                        }
                        Some(other) => self.handle_command(other),
                    }
                }
                audio_ev = async {
                    if let Some(rx) = &mut self.audio_rx {
                        rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    match audio_ev {
                        Some((generation, ev)) => self.handle_capture_event(generation, ev),
                        None => {
                            self.detach_loopback();
                            self.emit_status_with_detail(
                                "音频捕获异常",
                                3,
                                "音频捕获通道意外关闭，请检查系统音频设备或在设置中重新选择",
                            );
                        }
                    }
                }
                Some(envelope) = self.event_rx.recv() => self.handle_provider_event(envelope),
                Some(mt_msg) = self.cascade.results.recv() => {
                    self.handle_cascade_mt_msg(mt_msg);
                }
                _ = wait_deadline(self.live.idle_deadline) => self.finish_idle_live(),
                _ = wait_deadline(self.retry.deadline()) => {
                    self.retry.take_deadline();
                    if self.listening && !self.retry.is_fatal() && self.speech_open {
                        self.ensure_session();
                    }
                }
            }
        }
    }

    fn reset_sessions(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let _ = self
            .ui_tx
            .send(TranslateUiUpdate::GenerationAdvanced(self.generation));
        self.speech_open = false;
        self.last_successful_session_id = 0;
        self.finishing_fatal_session = None;
        self.retry.onset();
        if let Some(sess) = self.live.take() {
            let _ = sess.cancel_tx.send(true);
        }
        self.cascade.cancel();
        self.cancel_finishing();
        if self.subtitles.finish_pending() {
            self.emit_subtitles();
        }
    }

    fn cancel_finishing(&mut self) {
        for (_, cancel) in self.finishing.drain() {
            let _ = cancel.send(true);
        }
    }

    fn reset_capture_gate(&mut self) {
        self.reset_sessions();
        // Drain only the existing backlog. An in-flight Start/PCM racing this
        // drain is rejected by its epoch; never drain the new one-shot onset.
        let queued = self.audio_rx.as_ref().map_or(0, mpsc::Receiver::len);
        for _ in 0..queued {
            let Some((_, event)) = self.audio_rx.as_mut().and_then(|rx| rx.try_recv().ok()) else {
                break;
            };
            match event {
                AudioEvent::SourceStatus(status) => self.set_source(Some(status)),
                AudioEvent::DeviceError(_) => self.set_source(None),
                _ => {}
            }
        }
        if let Some(lb) = &self.loopback {
            self.audio_generation = lb.reset_generation();
        }
    }

    fn emit_status(&self, text: impl Into<String>, level: i32) {
        self.emit_status_with_detail(text, level, "");
    }

    fn emit_status_with_detail(
        &self,
        text: impl Into<String>,
        level: i32,
        error_detail: impl Into<String>,
    ) {
        let _ = self.ui_tx.send(TranslateUiUpdate::Status {
            generation: self.generation,
            text: text.into(),
            level,
            error_detail: error_detail.into(),
        });
    }

    fn emit_idle_status(&self) {
        match &self.last_source_status {
            Some(LoopbackStatus::WaitingForProcess(_)) => {
                self.emit_status("等待游戏", 2);
            }
            _ => {
                let label = match self.translate_cfg.mode {
                    TranslateMode::LiveTranslate => "监听中(同传)",
                    TranslateMode::CascadeAsrMt => "监听中(级联)",
                };
                self.emit_status(label, 0);
            }
        }
    }

    /// Persist any newly finalized subtitle entries once per `utterance_id`.
    fn record_finalized_subtitles(&mut self) {
        let Some(store) = self.history_store.as_ref() else {
            return;
        };
        for entry in self.subtitles.entries() {
            if !entry.is_final {
                continue;
            }
            if !self.recorded_utterances.insert(entry.utterance_id.clone()) {
                continue;
            }
            store.record_translate(
                &entry.speaker_id,
                &entry.source_lang,
                &entry.original_text,
                &entry.translated_text,
                entry.single_line_original,
            );
        }
        // Bound dedup set memory during very long sessions while keeping active finalized buffer IDs.
        if self.recorded_utterances.len() > 4096 {
            let active_ids: HashSet<String> = self
                .subtitles
                .entries()
                .iter()
                .filter(|e| e.is_final)
                .map(|e| e.utterance_id.clone())
                .collect();
            self.recorded_utterances = active_ids;
        }
    }

    fn emit_subtitles(&mut self) {
        self.record_finalized_subtitles();
        let _ = self.ui_tx.send(TranslateUiUpdate::Subtitles {
            generation: self.generation,
            items: self.subtitles.entries().to_vec(),
        });
    }

    fn handle_command(&mut self, cmd: TranslateCommand) {
        match cmd {
            TranslateCommand::StartListening => self.start_listening(),
            TranslateCommand::StopListening => self.stop_listening(),
            TranslateCommand::Clear => {
                // Finalize and record any non-empty pending utterances before clearing the HUD.
                self.subtitles.finish_pending();
                self.record_finalized_subtitles();
                self.subtitles.clear();
                self.reset_capture_gate();
                self.emit_subtitles();
                if self.listening && !self.retry.is_fatal() {
                    self.emit_idle_status();
                }
            }
            TranslateCommand::UpdateModels {
                translate,
                billing_only,
                live,
                cascade_asr,
                cascade_translate,
            } => {
                info!(
                    mode = ?translate.mode,
                    live_model = ?live.as_ref().map(|m| &m.ref_id),
                    cascade_asr = ?cascade_asr.as_ref().map(|m| &m.ref_id),
                    cascade_mt = ?cascade_translate.as_ref().map(|m| &m.ref_id),
                    target = %translate.target_language,
                    "Hot-reloading Translate multi-provider model configuration"
                );
                self.translate_cfg = translate;
                self.providers = Providers::build_from_models(
                    &self.translate_cfg,
                    live.as_ref(),
                    cascade_asr.as_ref(),
                    cascade_translate.as_ref(),
                );
                // Running streams and translation tasks own their original billing labels.
                if billing_only {
                    return;
                }
                self.retry.clear_fatal();
                self.reset_capture_gate();
                if self.listening {
                    if let Some((err_status, err_detail)) =
                        self.providers.unavailable(self.translate_cfg.mode)
                    {
                        self.retry.latch_fatal();
                        self.emit_status_with_detail(err_status, 3, err_detail);
                    } else {
                        self.emit_idle_status();
                    }
                }
            }
            TranslateCommand::UpdateAudioConfig(audio) => {
                info!(
                    mode = ?audio.translate_capture_mode,
                    proc = %audio.target_process_name,
                    playback = %audio.fallback_playback_device,
                    "Hot-reloading Translate loopback audio configuration"
                );
                self.audio_cfg = audio;
                if self.listening {
                    self.restart_loopback();
                }
            }
            TranslateCommand::Shutdown => {}
        }
    }

    fn start_listening(&mut self) {
        if self.listening {
            return;
        }
        self.listening = true;
        self.retry.clear_fatal();
        self.restart_loopback();

        if let Some((err_status, err_detail)) = self.providers.unavailable(self.translate_cfg.mode)
        {
            self.retry.latch_fatal();
            self.emit_status_with_detail(err_status, 3, err_detail);
        }
    }

    fn set_source(&mut self, source: Option<LoopbackStatus>) {
        let label = source
            .as_ref()
            .map(LoopbackStatus::hud_label)
            .unwrap_or_default();
        self.last_source_status = source;
        let _ = self.ui_tx.send(TranslateUiUpdate::SourceLabel(label));
    }

    fn detach_loopback(&mut self) {
        self.reset_sessions();
        self.audio_rx = None;
        self.audio_generation = 0;
        if let Some(lb) = self.loopback.take() {
            // Signal stop immediately and join the capture thread off the async worker pool so a
            // stalled WASAPI activation timeout (up to 5s) never blocks Tokio tasks.
            lb.signal_stop();
            tokio::task::spawn_blocking(move || drop(lb));
        }
        self.set_source(None);
    }

    fn restart_loopback(&mut self) {
        self.detach_loopback();
        let (audio_tx, audio_rx) = mpsc::channel(256);
        match start_tagged_loopback_capture(&self.audio_cfg, audio_tx) {
            Ok(handle) => {
                self.loopback = Some(handle);
                self.audio_rx = Some(audio_rx);
                if !self.retry.is_fatal() {
                    self.emit_idle_status();
                }
            }
            Err(err) => {
                warn!(%err, "Failed to start Translate loopback capture");
                self.emit_status_with_detail(
                    "音频捕获异常",
                    3,
                    format_hud_error_detail(&format!("音频捕获启动失败：{err}")),
                );
                let _ = self
                    .ui_tx
                    .send(TranslateUiUpdate::SourceLabel("捕获失败".to_string()));
            }
        }
    }

    fn stop_listening(&mut self) {
        if !self.listening && self.loopback.is_none() {
            return;
        }
        self.listening = false;
        self.detach_loopback();
        self.emit_status("已暂停", 0);
    }

    fn ensure_session(&mut self) {
        match self.translate_cfg.mode {
            TranslateMode::LiveTranslate => self.ensure_live_session(),
            TranslateMode::CascadeAsrMt => self.ensure_cascade_asr_session(),
        }
    }

    fn begin_speech(&mut self) {
        if self.retry.is_fatal() || self.speech_open {
            return;
        }
        self.speech_open = true;
        self.live.idle_deadline = None;
        self.retry.onset();
        self.ensure_session();
    }

    fn handle_capture_event(&mut self, generation: usize, ev: AudioEvent) {
        // Source/error notifications describe the device, not an utterance.
        // Gaps can advance capture independently, so the reset epoch is a floor.
        if generation < self.audio_generation
            && !matches!(ev, AudioEvent::SourceStatus(_) | AudioEvent::DeviceError(_))
        {
            return;
        }
        self.handle_audio_event(ev);
    }

    fn handle_audio_event(&mut self, ev: AudioEvent) {
        if !self.listening {
            return;
        }
        match ev {
            AudioEvent::SourceStatus(status) => {
                let waiting = matches!(status, LoopbackStatus::WaitingForProcess(_));
                if self
                    .last_source_status
                    .as_ref()
                    .is_some_and(|old| *old != status)
                {
                    self.reset_sessions();
                }
                self.set_source(Some(status));
                if !self.retry.is_fatal() {
                    if waiting {
                        self.emit_status("等待游戏", 2);
                    } else if !self.speech_open {
                        self.emit_idle_status();
                    }
                }
            }
            AudioEvent::InputLevel(_) => {
                // Translate HUD has no waveform strip; ignore level updates.
            }
            AudioEvent::DeviceError(msg) => {
                warn!(%msg, "Translate loopback stream error");
                self.set_source(None);
                // The worker already reset the gate and ordered this before any
                // replacement source/onset. Don't drain the first fresh segment.
                self.reset_sessions();
                self.emit_status_with_detail(
                    "音频异常",
                    3,
                    format_hud_error_detail(&format!("音频捕获设备异常：{msg}")),
                );
            }
            AudioEvent::SpeechStart => self.begin_speech(),
            AudioEvent::PcmFrame(samples) => {
                if self.retry.is_fatal() {
                    return;
                }
                if !self.speech_open {
                    if self.audio_cfg.local_vad_enabled {
                        return;
                    }
                    // Only current-epoch PCM reaches this fallback (e.g. after
                    // a server-ended session while the bypass gate stays open).
                    self.begin_speech();
                }
                match self.translate_cfg.mode {
                    TranslateMode::LiveTranslate => {
                        if let Some(sess) = &mut self.live.active {
                            sess.audio_tx
                                .push_pcm(&samples, TranslateAudioInput::PcmBytes);
                        }
                    }
                    TranslateMode::CascadeAsrMt => {
                        if let Some(sess) = &mut self.cascade.active {
                            sess.audio_tx.push_pcm(&samples, SttAudioInput::PcmBytes);
                        }
                    }
                }
            }
            AudioEvent::SpeechEnd => {
                if !self.speech_open {
                    return;
                }
                self.speech_open = false;
                self.retry.take_deadline();
                match self.translate_cfg.mode {
                    TranslateMode::LiveTranslate => self.on_live_speech_end(),
                    TranslateMode::CascadeAsrMt => self.on_cascade_speech_end(),
                }
            }
        }
    }

    fn emit_usage(&self, result: Result<UsageSnapshot, vrc_core::ConfigError>) {
        let snapshot = result.unwrap_or_else(|err| {
            warn!(%err, "Failed to persist Translate usage");
            self.usage_store.snapshot()
        });
        let _ = self.ui_tx.send(TranslateUiUpdate::UsageUpdated(snapshot));
    }

    fn handle_provider_event(&mut self, envelope: Envelope) {
        let Envelope {
            generation,
            session_id,
            model,
            event,
        } = envelope;
        // Usage is independent of UI ownership. A cleared or reconfigured stream
        // can still have metered events waiting in the queue.
        let usage = match event {
            Event::LiveUsage(u) => Some(self.usage_store.record_detailed_tokens(
                u.audio_input_tokens,
                u.text_input_tokens,
                u.text_output_tokens,
                u.audio_output_tokens,
                &model,
            )),
            Event::AsrUsage(u) => Some(self.usage_store.record_tokens(
                u.input_tokens,
                u.output_tokens,
                &model,
            )),
            _ => None,
        };
        if let Some(result) = usage {
            self.emit_usage(result);
            return;
        }
        if generation != self.generation {
            return;
        }

        let live = self
            .live
            .active
            .as_ref()
            .is_some_and(|s| s.session_id == session_id);
        let asr = self
            .cascade
            .active
            .as_ref()
            .is_some_and(|s| s.session_id == session_id);
        let active = live || asr;
        if !active && !self.finishing.contains_key(&session_id) {
            return;
        }
        // A newer connection attempt alone doesn't disprove a late auth failure
        // for the same configuration. A reply from the new server does.
        if matches!(
            event,
            Event::Connected | Event::Update(_) | Event::Transcript(_)
        ) {
            self.last_successful_session_id = self.last_successful_session_id.max(session_id);
            if self
                .finishing_fatal_session
                .is_some_and(|id| id < session_id)
            {
                self.finishing_fatal_session = None;
                self.retry.clear_fatal();
                if !self.speech_open {
                    self.emit_idle_status();
                }
            }
        }
        // Bypass emits one onset for the entire capture. Only real output, or a sustained
        // connection during silence, earns a fresh retry budget; a handshake alone must not
        // turn a connect/disconnect loop into unlimited retries.
        let active_connected_since = if live {
            self.live.active.as_ref().and_then(|s| s.connected_since)
        } else if asr {
            self.cascade.active.as_ref().and_then(|s| s.connected_since)
        } else {
            None
        };
        if active && !self.audio_cfg.local_vad_enabled {
            let real_progress = match &event {
                Event::Transcript(t) => !t.text.trim().is_empty(),
                Event::Update(tr) => {
                    !tr.original_text.trim().is_empty() || !tr.translated_text.trim().is_empty()
                }
                _ => false,
            };
            self.retry.observe(real_progress, active_connected_since);
        }
        match event {
            Event::Connected if active => {
                if let Some(sess) = &mut self.live.active {
                    sess.connected_since = Some(Instant::now());
                } else if let Some(sess) = &mut self.cascade.active {
                    sess.connected_since = Some(Instant::now());
                }
                if self.speech_open && !self.retry.is_fatal() {
                    self.emit_status(if live { "翻译中" } else { "识别中" }, 1);
                }
            }
            Event::Update(tr) => {
                self.on_live_update(session_id, tr);
            }
            Event::Transcript(stt) => self.on_transcript(session_id, stt),
            Event::Finished | Event::Error(_) => {
                self.finishing.remove(&session_id);
                if live {
                    self.live.take();
                } else if asr {
                    self.cascade.active = None;
                }
                if self
                    .subtitles
                    .finish_pending_with_prefix(&format!("live_{session_id}_"))
                {
                    self.emit_subtitles();
                }
                if let Event::Error(err) = event {
                    self.finish_failed_cascade_partial(session_id);
                    self.handle_provider_error(session_id, active, err);
                } else {
                    self.promote_partial(session_id);
                    if active && self.listening && !self.retry.is_fatal() {
                        if !self.audio_cfg.local_vad_enabled && self.speech_open {
                            // Bypass keeps `speech_open` alive across the capture. Apply
                            // backoff/budget on unexpected server finish so the next PCM
                            // frame cannot trigger an unbounded reconnect storm.
                            self.schedule_reconnect(
                                "识别提前结束",
                                "语音识别连接被服务端提前关闭".to_string(),
                            );
                        } else {
                            self.speech_open = false;
                            self.emit_idle_status();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn schedule_reconnect(&mut self, exhausted_status: &str, error_detail: String) {
        if let Some(attempt) = (self.listening && self.speech_open)
            .then(|| self.retry.schedule(Instant::now()))
            .flatten()
        {
            let reconnect_detail = retry_detail(attempt, &error_detail);
            self.emit_status_with_detail("重连中", 3, reconnect_detail);
        } else {
            self.emit_status_with_detail(exhausted_status, 3, error_detail);
        }
    }

    fn handle_provider_error(&mut self, session_id: u64, active: bool, err: SpeechError) {
        if err.is_fatal() {
            if !active
                && (session_id < self.last_successful_session_id
                    || self
                        .finishing_fatal_session
                        .is_some_and(|id| id > session_id)
                    || (self.retry.is_fatal() && self.finishing_fatal_session.is_none()))
            {
                return;
            }
            self.finishing_fatal_session = (!active).then_some(session_id);
            warn!(%err, "Translate provider fatal error; suspending new sessions");
            self.retry.latch_fatal();
            self.emit_status_with_detail(err.hud_status_text(), 3, err.hud_error_detail());
            return;
        }
        if !active || self.retry.is_fatal() {
            return;
        }
        warn!(%err, attempts = self.retry.attempts(), "Translate transient error");
        self.schedule_reconnect(err.hud_status_text(), err.hud_error_detail());
    }
}
