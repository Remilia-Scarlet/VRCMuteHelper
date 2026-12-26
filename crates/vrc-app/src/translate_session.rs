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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{info, warn};
use vrc_audio::{start_tagged_loopback_capture, AudioEvent, LoopbackCaptureHandle, LoopbackStatus};
use vrc_core::{
    AudioConfig, ResolvedModel, SharedUsageStore, TranslateMode, TranslateProviderConfig,
    UsageSnapshot,
};
use vrc_speech::{
    format_hud_error_detail, pcm16_to_le_bytes, DashScopeTextTranslator, LiveTranslateProvider,
    SpeechError, SpeechToTextProvider, SttAudioInput, SttEvent, TextTranslationProvider,
    TranslateAudioInput,
};

use cascade::CascadeTranslationMsg;
pub use controller::TranslateController;
use provider::{Envelope, Event, Providers, Stream};
#[allow(unused_imports)] // Preserve the public subtitle helpers at their original paths.
pub use subtitle::{speaker_color_rgb, SubtitleBuffer, SubtitleEntry};

/// Aggregate 4 x 16ms frames (64ms = 2048 bytes @ 16kHz PCM16) per WS frame.
const PCM_AGGREGATE_BYTES: usize = 2048;
/// Maximum transient reconnect attempts before resting until next speech onset.
const MAX_RECONNECT_ATTEMPTS: u32 = 4;

/// Commands sent from the main VR / preview / settings loop to `TranslateSessionManager`.
#[derive(Debug, Clone)]
pub enum TranslateCommand {
    StartListening,
    StopListening,
    Clear,
    #[cfg(test)]
    UpdateProviderConfig {
        translate: TranslateProviderConfig,
        fallback_speak_api_key: String,
    },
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

/// Background coordinator for the Translate HUD supporting both Plan A (LiveTranslate Realtime)
/// and Plan B (Cascade Qwen-Audio 3.1 ASR + Streaming Text Translation).
pub struct TranslateSessionManager {
    audio_cfg: AudioConfig,
    translate_cfg: TranslateProviderConfig,
    fallback_speak_api_key: String,
    usage_store: SharedUsageStore,

    live_provider: Arc<dyn LiveTranslateProvider>,
    cascade_asr_provider: Arc<dyn SpeechToTextProvider>,
    cascade_translator: Option<Arc<dyn TextTranslationProvider>>,
    use_registry_readiness: bool,
    live_model_configured: bool,
    live_provider_enabled: bool,
    live_model_ready: bool,
    cascade_asr_configured: bool,
    cascade_asr_provider_enabled: bool,
    cascade_asr_ready: bool,
    cascade_mt_configured: bool,
    cascade_mt_provider_enabled: bool,
    cascade_mt_ready: bool,
    live_billing_model: String,
    cascade_asr_billing_model: String,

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

    active_live: Option<Stream<TranslateAudioInput>>,
    active_cascade_asr: Option<Stream<SttAudioInput>>,
    finishing: HashMap<u64, watch::Sender<bool>>,
    partials: HashMap<u64, Vec<SttEvent>>,
    emitted_cascade_sessions: HashSet<u64>,
    event_tx: mpsc::Sender<Envelope>,
    event_rx: mpsc::Receiver<Envelope>,
    in_flight_mt_cancels: Vec<watch::Sender<bool>>,
    mt_event_tx: mpsc::UnboundedSender<CascadeTranslationMsg>,
    mt_event_rx: mpsc::UnboundedReceiver<CascadeTranslationMsg>,
    recent_source_context: VecDeque<String>,

    subtitles: SubtitleBuffer,
    speech_open: bool,
    idle_sleep_deadline: Option<Instant>,
    reconnect_deadline: Option<Instant>,
    reconnect_attempts: u32,
    fatal_error_latched: bool,
    // Only a finishing stream's failure may be superseded by a newer handshake.
    finishing_fatal_session: Option<u64>,
}

impl TranslateSessionManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        audio_cfg: AudioConfig,
        translate_cfg: TranslateProviderConfig,
        fallback_speak_api_key: String,
        max_visible_lines: usize,
        usage_store: SharedUsageStore,
        live_provider: Arc<dyn LiveTranslateProvider>,
        cascade_asr_provider: Arc<dyn SpeechToTextProvider>,
        cascade_translator: Option<Arc<DashScopeTextTranslator>>,
        cmd_rx: mpsc::UnboundedReceiver<TranslateCommand>,
        ui_tx: mpsc::UnboundedSender<TranslateUiUpdate>,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (mt_event_tx, mt_event_rx) = mpsc::unbounded_channel();

        let live_billing_model = translate_cfg.model.trim().to_string();
        let cascade_asr_billing_model = provider::asr_model(&translate_cfg);
        Self {
            audio_cfg,
            translate_cfg,
            fallback_speak_api_key,
            usage_store,
            live_provider,
            cascade_asr_provider,
            cascade_translator: cascade_translator.map(|mt| mt as Arc<dyn TextTranslationProvider>),
            use_registry_readiness: false,
            live_model_configured: true,
            live_provider_enabled: true,
            live_model_ready: true,
            cascade_asr_configured: true,
            cascade_asr_provider_enabled: true,
            cascade_asr_ready: true,
            cascade_mt_configured: false,
            cascade_mt_provider_enabled: true,
            cascade_mt_ready: true,
            live_billing_model,
            cascade_asr_billing_model,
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
            active_live: None,
            active_cascade_asr: None,
            finishing: HashMap::new(),
            partials: HashMap::new(),
            emitted_cascade_sessions: HashSet::new(),
            event_tx,
            event_rx,
            in_flight_mt_cancels: Vec::new(),
            mt_event_tx,
            mt_event_rx,
            recent_source_context: VecDeque::with_capacity(4),
            subtitles: SubtitleBuffer::new(max_visible_lines),
            speech_open: false,
            idle_sleep_deadline: None,
            reconnect_deadline: None,
            reconnect_attempts: 0,
            fatal_error_latched: false,
            finishing_fatal_session: None,
        }
    }

    pub async fn run(mut self) {
        loop {
            let sleep_fut = async {
                if let Some(dl) = self.idle_sleep_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let reconnect_fut = async {
                if let Some(dl) = self.reconnect_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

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
                Some(mt_msg) = self.mt_event_rx.recv() => {
                    self.handle_cascade_mt_msg(mt_msg);
                }
                _ = sleep_fut => self.finish_idle_live(),
                _ = reconnect_fut => {
                    self.reconnect_deadline = None;
                    if self.listening && !self.fatal_error_latched && self.speech_open {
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
        self.reconnect_attempts = 0;
        self.recent_source_context.clear();
        if let Some(sess) = self.active_live.take() {
            let _ = sess.cancel_tx.send(true);
        }
        if let Some(sess) = self.active_cascade_asr.take() {
            let _ = sess.cancel_tx.send(true);
        }
        self.partials.clear();
        self.emitted_cascade_sessions.clear();
        for (_, cancel_tx) in self.finishing.drain() {
            let _ = cancel_tx.send(true);
        }
        for cancel_tx in self.in_flight_mt_cancels.drain(..) {
            let _ = cancel_tx.send(true);
        }
        if self.subtitles.finish_pending() {
            self.emit_subtitles();
        }
        self.idle_sleep_deadline = None;
        self.reconnect_deadline = None;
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

    fn emit_subtitles(&self) {
        let _ = self.ui_tx.send(TranslateUiUpdate::Subtitles {
            generation: self.generation,
            items: self.subtitles.entries().to_vec(),
        });
    }

    pub(super) fn set_resolved_model_state(
        &mut self,
        live: Option<&ResolvedModel>,
        cascade_asr: Option<&ResolvedModel>,
        cascade_translate: Option<&ResolvedModel>,
    ) {
        self.use_registry_readiness = true;
        self.live_model_configured = live.is_some();
        self.live_provider_enabled = live.is_some_and(|m| m.provider_enabled);
        self.live_model_ready = live.is_some_and(|m| m.is_ready);
        self.cascade_asr_configured = cascade_asr.is_some();
        self.cascade_asr_provider_enabled = cascade_asr.is_some_and(|m| m.provider_enabled);
        self.cascade_asr_ready = cascade_asr.is_some_and(|m| m.is_ready);
        self.cascade_mt_configured = cascade_translate.is_some();
        self.cascade_mt_provider_enabled = cascade_translate.is_some_and(|m| m.provider_enabled);
        self.cascade_mt_ready = cascade_translate.is_some_and(|m| m.is_ready);
        self.live_billing_model = live
            .map(ResolvedModel::billing_key)
            .unwrap_or_else(|| self.translate_cfg.model.trim().to_string());
        self.cascade_asr_billing_model = cascade_asr
            .map(ResolvedModel::billing_key)
            .unwrap_or_else(|| provider::asr_model(&self.translate_cfg));
    }

    fn active_mode_unavailable_status(&self) -> Option<(&'static str, &'static str)> {
        if self.use_registry_readiness {
            match self.translate_cfg.mode {
                TranslateMode::LiveTranslate => {
                    if !self.live_model_configured {
                        Some((
                            "未配同传模型",
                            "尚未配置实时同传模型，请前往「设置 -> 模型设置」选择",
                        ))
                    } else if !self.live_provider_enabled {
                        Some((
                            "服务商已禁用",
                            "当前同传模型所属服务商已禁用，请前往「设置 -> 模型设置」启用或切换模型",
                        ))
                    } else if !self.live_model_ready {
                        Some((
                            "未配置 Key",
                            "当前同传模型尚未配置 API Key，请前往「设置 -> 模型设置」填写",
                        ))
                    } else {
                        None
                    }
                }
                TranslateMode::CascadeAsrMt => {
                    if !self.cascade_asr_configured {
                        Some((
                            "未配识别模型",
                            "尚未配置语音识别模型，请前往「设置 -> 模型设置」选择",
                        ))
                    } else if !self.cascade_asr_provider_enabled {
                        Some((
                            "服务商已禁用",
                            "当前语音识别模型所属服务商已禁用，请前往「设置 -> 模型设置」启用或切换模型",
                        ))
                    } else if !self.cascade_asr_ready {
                        Some((
                            "未配置 Key",
                            "当前语音识别模型尚未配置 API Key，请前往「设置 -> 模型设置」填写",
                        ))
                    } else if self.cascade_mt_configured && !self.cascade_mt_provider_enabled {
                        Some((
                            "翻译服务商已禁用",
                            "当前文本翻译模型所属服务商已禁用，请前往「设置 -> 模型设置」启用或切换模型",
                        ))
                    } else if self.cascade_mt_configured && !self.cascade_mt_ready {
                        Some((
                            "未配翻译 Key",
                            "当前文本翻译模型尚未配置 API Key，请前往「设置 -> 模型设置」填写",
                        ))
                    } else {
                        None
                    }
                }
            }
        } else if self
            .translate_cfg
            .resolve_api_key(&self.fallback_speak_api_key)
            .is_none()
        {
            Some((
                "未配置 Key",
                "尚未配置 API Key，请前往「设置 -> 模型设置」填写",
            ))
        } else {
            None
        }
    }

    #[cfg(test)]
    fn rebuild_providers(&mut self) {
        let providers = Providers::build(&self.translate_cfg, &self.fallback_speak_api_key);
        self.live_provider = providers.live;
        self.cascade_asr_provider = providers.asr;
        self.cascade_translator = providers
            .translator
            .map(|mt| mt as Arc<dyn TextTranslationProvider>);
        self.use_registry_readiness = false;
        self.live_billing_model = self.translate_cfg.model.trim().to_string();
        self.cascade_asr_billing_model = provider::asr_model(&self.translate_cfg);
    }

    fn handle_command(&mut self, cmd: TranslateCommand) {
        match cmd {
            TranslateCommand::StartListening => self.start_listening(),
            TranslateCommand::StopListening => self.stop_listening(),
            TranslateCommand::Clear => {
                self.subtitles.clear();
                self.reset_capture_gate();
                self.emit_subtitles();
                if self.listening && !self.fatal_error_latched {
                    self.emit_idle_status();
                }
            }
            #[cfg(test)]
            TranslateCommand::UpdateProviderConfig {
                translate,
                fallback_speak_api_key,
            } => {
                info!(
                    mode = ?translate.mode,
                    model = %translate.model,
                    cascade_mt = %translate.cascade_translate_model,
                    target = %translate.target_language,
                    "Hot-reloading Translate provider configuration"
                );
                self.translate_cfg = translate;
                self.fallback_speak_api_key = fallback_speak_api_key;
                self.rebuild_providers();
                self.fatal_error_latched = false;
                self.reset_capture_gate();
                if self.listening {
                    if let Some((err_status, err_detail)) = self.active_mode_unavailable_status() {
                        self.fatal_error_latched = true;
                        self.emit_status_with_detail(err_status, 3, err_detail);
                    } else {
                        self.emit_idle_status();
                    }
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
                let providers = Providers::build_from_models(
                    &self.translate_cfg,
                    live.as_ref(),
                    cascade_asr.as_ref(),
                    cascade_translate.as_ref(),
                );
                self.live_provider = providers.live;
                self.cascade_asr_provider = providers.asr;
                self.cascade_translator = providers
                    .translator
                    .map(|mt| mt as Arc<dyn TextTranslationProvider>);
                self.set_resolved_model_state(
                    live.as_ref(),
                    cascade_asr.as_ref(),
                    cascade_translate.as_ref(),
                );
                // Running streams and translation tasks own their original billing labels.
                if billing_only {
                    return;
                }
                self.fatal_error_latched = false;
                self.reset_capture_gate();
                if self.listening {
                    if let Some((err_status, err_detail)) = self.active_mode_unavailable_status() {
                        self.fatal_error_latched = true;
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
        self.fatal_error_latched = false;
        self.restart_loopback();

        if let Some((err_status, err_detail)) = self.active_mode_unavailable_status() {
            self.fatal_error_latched = true;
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
                if !self.fatal_error_latched {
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
        if self.fatal_error_latched || self.speech_open {
            return;
        }
        self.speech_open = true;
        self.idle_sleep_deadline = None;
        self.reconnect_deadline = None;
        // Each fresh speech segment gets its own reconnect budget instead of inheriting
        // exhausted attempts from an earlier utterance.
        self.reconnect_attempts = 0;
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
                if !self.fatal_error_latched {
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
                if self.fatal_error_latched {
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
                let bytes = pcm16_to_le_bytes(&samples);
                match self.translate_cfg.mode {
                    TranslateMode::LiveTranslate => {
                        if let Some(sess) = &mut self.active_live {
                            sess.push_pcm(&bytes, TranslateAudioInput::PcmBytes);
                        }
                    }
                    TranslateMode::CascadeAsrMt => {
                        if let Some(sess) = &mut self.active_cascade_asr {
                            sess.push_pcm(&bytes, SttAudioInput::PcmBytes);
                        }
                    }
                }
            }
            AudioEvent::SpeechEnd => {
                if !self.speech_open {
                    return;
                }
                self.speech_open = false;
                self.reconnect_deadline = None;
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
            .active_live
            .as_ref()
            .is_some_and(|s| s.session_id == session_id);
        let asr = self
            .active_cascade_asr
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
                self.fatal_error_latched = false;
                if !self.speech_open {
                    self.emit_idle_status();
                }
            }
        }
        // Bypass emits one onset for the entire capture. Only real output, or a sustained
        // connection during silence, earns a fresh retry budget; a handshake alone must not
        // turn a connect/disconnect loop into unlimited retries.
        let active_connected_since = if live {
            self.active_live.as_ref().and_then(|s| s.connected_since)
        } else if asr {
            self.active_cascade_asr
                .as_ref()
                .and_then(|s| s.connected_since)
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
            let stable_connection = active_connected_since
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(30));
            if real_progress || stable_connection {
                self.reconnect_attempts = 0;
            }
        }
        match event {
            Event::Connected if active => {
                if let Some(sess) = &mut self.active_live {
                    sess.connected = true;
                    sess.connected_since = Some(Instant::now());
                } else if let Some(sess) = &mut self.active_cascade_asr {
                    sess.connected = true;
                    sess.connected_since = Some(Instant::now());
                }
                if self.speech_open && !self.fatal_error_latched {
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
                    self.active_live = None;
                    self.idle_sleep_deadline = None;
                } else if asr {
                    self.active_cascade_asr = None;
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
                    self.emitted_cascade_sessions.remove(&session_id);
                    if active && self.listening && !self.fatal_error_latched {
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
        if self.reconnect_attempts < MAX_RECONNECT_ATTEMPTS && self.listening && self.speech_open {
            let delay_secs = 1u64 << self.reconnect_attempts;
            self.reconnect_attempts += 1;
            let attempt = self.reconnect_attempts;
            self.reconnect_deadline = Some(Instant::now() + Duration::from_secs(delay_secs));
            let reconnect_detail = if error_detail.is_empty() {
                format!("连接中断，正在尝试第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次重连…")
            } else {
                format!("正在重连（第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次）：{error_detail}")
            };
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
                    || (self.fatal_error_latched && self.finishing_fatal_session.is_none()))
            {
                return;
            }
            self.finishing_fatal_session = (!active).then_some(session_id);
            warn!(%err, "Translate provider fatal error; suspending new sessions");
            self.fatal_error_latched = true;
            self.emit_status_with_detail(err.hud_status_text(), 3, err.hud_error_detail());
            return;
        }
        if !active || self.fatal_error_latched {
            return;
        }
        warn!(%err, attempts = self.reconnect_attempts, "Translate transient error");
        self.schedule_reconnect(err.hud_status_text(), err.hud_error_detail());
    }
}
