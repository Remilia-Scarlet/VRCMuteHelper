use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use vrc_audio::{start_loopback_capture, AudioEvent, LoopbackCaptureHandle, LoopbackStatus};
use vrc_core::{
    AppConfig, AudioConfig, SharedUsageStore, SpeakProviderConfig, TranslateMode,
    TranslateProviderConfig, UsageSnapshot,
};
use vrc_render::{Color, Model, ModelRc, SubtitleItem, TranslateHudHost, VecModel};
use vrc_speech::{
    detect_rough_source_lang, looks_like_mandarin_chinese, pcm16_to_le_bytes,
    DashScopeLiveTranslateProvider, DashScopeParaformerProvider, DashScopeTextTranslator,
    LiveTranslateProvider, SpeechError, SpeechToTextProvider, SttAudioInput, SttProviderEvent,
    SttTokenUsage, TranslateAudioInput, TranslateEvent, TranslateProviderEvent,
};

/// Aggregate 4 x 16ms frames (64ms = 2048 bytes @ 16kHz PCM16) per WS frame.
const PCM_AGGREGATE_BYTES: usize = 2048;
/// Trailing silence appended on SpeechEnd in `speaker_detection` mode to nudge server turn end.
const TRAILING_SILENCE_CHUNKS: usize = 8; // 8 * 64ms = 512ms
/// Maximum transient reconnect attempts before resting until next speech onset.
const MAX_RECONNECT_ATTEMPTS: u32 = 4;

/// Commands sent from the main VR / preview / settings loop to `TranslateSessionManager`.
#[derive(Debug, Clone)]
pub enum TranslateCommand {
    StartListening,
    StopListening,
    Clear,
    UpdateProviderConfig {
        translate: TranslateProviderConfig,
        fallback_speak_api_key: String,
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
    },
    Subtitles {
        generation: u64,
        items: Vec<SubtitleEntry>,
    },
    UsageUpdated(UsageSnapshot),
}

/// Pure-Rust subtitle item decoupled from Slint types for unit testing and cross-thread transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleEntry {
    pub utterance_id: String,
    pub speaker_id: String,
    pub source_lang: String,
    pub original_text: String,
    pub translated_text: String,
    pub is_final: bool,
    /// When `true` (Mandarin Chinese with `skip_chinese_translation` enabled), display only the
    /// raw `original_text` as a single primary line and ignore server-paraphrased translations.
    pub single_line_original: bool,
}

impl SubtitleEntry {
    pub fn to_slint_item(&self) -> SubtitleItem {
        let (r, g, b) = speaker_color_rgb(&self.speaker_id);
        let (translated_text, original_text) = if self.single_line_original {
            (self.original_text.clone(), String::new())
        } else {
            (self.translated_text.clone(), self.original_text.clone())
        };
        SubtitleItem {
            speaker_id: self.speaker_id.clone().into(),
            speaker_color: Color::from_rgb_u8(r, g, b),
            source_lang: self.source_lang.clone().into(),
            original_text: original_text.into(),
            translated_text: translated_text.into(),
            is_final: self.is_final,
        }
    }
}

/// Deterministic high-contrast badge color palette for `S1`..`S6`+.
pub fn speaker_color_rgb(speaker_id: &str) -> (u8, u8, u8) {
    const PALETTE: &[(u8, u8, u8)] = &[
        (56, 189, 248),  // S1: sky blue
        (251, 146, 60),  // S2: warm orange
        (167, 139, 250), // S3: soft violet
        (52, 211, 153),  // S4: mint green
        (244, 114, 182), // S5: rose pink
        (250, 204, 21),  // S6: amber gold
    ];
    let digits: String = speaker_id.chars().filter(|c| c.is_ascii_digit()).collect();
    let idx = digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .unwrap_or(0);
    PALETTE[idx % PALETTE.len()]
}

fn is_mandarin_utterance(source_lang: &str, original_text: &str) -> bool {
    let lang = source_lang.trim().to_lowercase();
    if !lang.is_empty() {
        if lang == "yue" || lang == "cantonese" {
            return false;
        }
        if lang == "zh" || lang == "zh-cn" || lang == "cmn" || lang == "chinese" {
            // Double-check original text for Cantonese markers in case ASR tagged Cantonese as `zh`.
            return original_text.trim().is_empty() || looks_like_mandarin_chinese(original_text);
        }
        // Explicit non-Chinese language tag (ja / en / ko / etc.)
        return false;
    }
    !original_text.trim().is_empty() && looks_like_mandarin_chinese(original_text)
}

/// Rolling buffer of recent translated subtitles with in-place streaming updates and
/// single-line original-text passthrough for Mandarin Chinese when `skip_chinese_translation` is on.
#[derive(Debug, Clone)]
pub struct SubtitleBuffer {
    entries: Vec<SubtitleEntry>,
    max_visible_lines: usize,
}

impl SubtitleBuffer {
    pub fn new(max_visible_lines: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_visible_lines: max_visible_lines.clamp(1, 12),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn entries(&self) -> &[SubtitleEntry] {
        &self.entries
    }

    pub fn upsert(
        &mut self,
        ev: TranslateEvent,
        skip_chinese: bool,
        target_language: &str,
    ) {
        if ev.original_text.trim().is_empty() && ev.translated_text.trim().is_empty() {
            return;
        }

        let orig = ev.original_text.trim().to_string();
        let trans = ev.translated_text.trim().to_string();

        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.utterance_id == ev.utterance_id)
        {
            if !ev.speaker_id.is_empty() {
                existing.speaker_id = ev.speaker_id;
            }
            if !ev.source_lang.is_empty() {
                existing.source_lang = ev.source_lang;
            }
            if !orig.is_empty() {
                existing.original_text = orig;
            }
            if !trans.is_empty() {
                existing.translated_text = trans;
            }
            if ev.is_final {
                existing.is_final = true;
            }
            existing.single_line_original = skip_chinese
                && target_language.eq_ignore_ascii_case("zh")
                && is_mandarin_utterance(&existing.source_lang, &existing.original_text);
        } else {
            let single_line_original = skip_chinese
                && target_language.eq_ignore_ascii_case("zh")
                && is_mandarin_utterance(&ev.source_lang, &orig);
            self.entries.push(SubtitleEntry {
                utterance_id: ev.utterance_id,
                speaker_id: if ev.speaker_id.is_empty() {
                    "S1".to_string()
                } else {
                    ev.speaker_id
                },
                source_lang: ev.source_lang,
                original_text: orig,
                translated_text: trans,
                is_final: ev.is_final,
                single_line_original,
            });
            self.trim();
        }
    }

    /// Update only the translated text (used by Plan B streaming SSE translation fill-in).
    pub fn apply_translation_fill(
        &mut self,
        utterance_id: &str,
        translated_text: String,
        is_final: bool,
    ) -> bool {
        let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.utterance_id == utterance_id)
        else {
            return false;
        };

        let trans = translated_text.trim().to_string();
        if !trans.is_empty() {
            existing.translated_text = trans;
        }
        if is_final {
            existing.is_final = true;
        }
        true
    }

    fn trim(&mut self) {
        if self.entries.len() > self.max_visible_lines {
            let excess = self.entries.len() - self.max_visible_lines;
            self.entries.drain(0..excess);
        }
    }
}

struct ActiveLiveSession {
    generation: u64,
    audio_tx: mpsc::Sender<TranslateAudioInput>,
    cancel_tx: watch::Sender<bool>,
    connected: bool,
    pcm_accum: Vec<u8>,
}

struct ActiveCascadeAsrSession {
    session_id: u64,
    audio_tx: mpsc::Sender<SttAudioInput>,
    cancel_tx: watch::Sender<bool>,
    connected: bool,
    pcm_accum: Vec<u8>,
    last_partial_utterance_id: Option<String>,
    last_partial_text: String,
}

enum CascadeTranslationMsg {
    Delta {
        generation: u64,
        utterance_id: String,
        translated_text: String,
    },
    Done {
        generation: u64,
        utterance_id: String,
        translated_text: String,
        usage: SttTokenUsage,
        model: String,
    },
    Error {
        generation: u64,
        utterance_id: String,
        err: SpeechError,
    },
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
    cascade_translator: Option<Arc<DashScopeTextTranslator>>,

    cmd_rx: mpsc::UnboundedReceiver<TranslateCommand>,
    ui_tx: mpsc::UnboundedSender<TranslateUiUpdate>,

    generation: u64,
    next_session_id: u64,
    listening: bool,
    loopback: Option<LoopbackCaptureHandle>,
    audio_rx: Option<mpsc::Receiver<AudioEvent>>,
    last_source_status: Option<LoopbackStatus>,

    // Plan A state
    active_live: Option<ActiveLiveSession>,
    live_event_tx: mpsc::Sender<(u64, TranslateProviderEvent)>,
    live_event_rx: mpsc::Receiver<(u64, TranslateProviderEvent)>,

    // Plan B state
    active_cascade_asr: Option<ActiveCascadeAsrSession>,
    finishing_asr_cancels: Vec<(u64, watch::Sender<bool>)>,
    in_flight_mt_cancels: Vec<watch::Sender<bool>>,
    asr_event_tx: mpsc::Sender<(u64, u64, SttProviderEvent)>,
    asr_event_rx: mpsc::Receiver<(u64, u64, SttProviderEvent)>,
    mt_event_tx: mpsc::UnboundedSender<CascadeTranslationMsg>,
    mt_event_rx: mpsc::UnboundedReceiver<CascadeTranslationMsg>,
    recent_source_context: VecDeque<String>,

    subtitles: SubtitleBuffer,
    speech_open: bool,
    idle_sleep_deadline: Option<Instant>,
    reconnect_deadline: Option<Instant>,
    reconnect_attempts: u32,
    fatal_error_latched: bool,
}

fn build_cascade_asr_cfg(
    tr: &TranslateProviderConfig,
    fallback_speak_api_key: &str,
) -> SpeakProviderConfig {
    let mut cfg = SpeakProviderConfig::default();
    if !tr.cascade_asr_base_url.trim().is_empty() {
        cfg.base_url = tr.cascade_asr_base_url.trim().to_string();
    }
    if !tr.cascade_asr_model.trim().is_empty() {
        cfg.model = tr.cascade_asr_model.trim().to_string();
    }
    cfg.api_key = tr
        .resolve_api_key(fallback_speak_api_key)
        .unwrap_or_default();
    cfg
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
        let (live_event_tx, live_event_rx) = mpsc::channel(128);
        let (asr_event_tx, asr_event_rx) = mpsc::channel(128);
        let (mt_event_tx, mt_event_rx) = mpsc::unbounded_channel();

        Self {
            audio_cfg,
            translate_cfg,
            fallback_speak_api_key,
            usage_store,
            live_provider,
            cascade_asr_provider,
            cascade_translator,
            cmd_rx,
            ui_tx,
            generation: 0,
            next_session_id: 0,
            listening: false,
            loopback: None,
            audio_rx: None,
            last_source_status: None,
            active_live: None,
            live_event_tx,
            live_event_rx,
            active_cascade_asr: None,
            finishing_asr_cancels: Vec::new(),
            in_flight_mt_cancels: Vec::new(),
            asr_event_tx,
            asr_event_rx,
            mt_event_tx,
            mt_event_rx,
            recent_source_context: VecDeque::with_capacity(4),
            subtitles: SubtitleBuffer::new(max_visible_lines),
            speech_open: false,
            idle_sleep_deadline: None,
            reconnect_deadline: None,
            reconnect_attempts: 0,
            fatal_error_latched: false,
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
                        std::future::pending::<Option<AudioEvent>>().await
                    }
                } => {
                    match audio_ev {
                        Some(ev) => self.handle_audio_event(ev),
                        None => {
                            self.audio_rx = None;
                            self.loopback = None;
                        }
                    }
                }
                Some((gen, ev)) = self.live_event_rx.recv() => {
                    self.handle_live_event(gen, ev);
                }
                Some((gen, sid, ev)) = self.asr_event_rx.recv() => {
                    self.handle_cascade_asr_event(gen, sid, ev);
                }
                Some(mt_msg) = self.mt_event_rx.recv() => {
                    self.handle_cascade_mt_msg(mt_msg);
                }
                _ = sleep_fut => {
                    self.idle_sleep_deadline = None;
                    if let Some(sess) = self.active_live.take() {
                        debug!(gen = sess.generation, "LiveTranslate idle timeout; gracefully closing session");
                        let _ = sess.audio_tx.try_send(TranslateAudioInput::Finish);
                        if self.listening && !self.fatal_error_latched {
                            self.emit_idle_status();
                        }
                    }
                }
                _ = reconnect_fut => {
                    self.reconnect_deadline = None;
                    if self.listening && !self.fatal_error_latched && self.speech_open {
                        match self.translate_cfg.mode {
                            TranslateMode::LiveTranslate => self.ensure_live_session(),
                            TranslateMode::CascadeAsrMt => self.ensure_cascade_asr_session(),
                        }
                    }
                }
            }
        }
    }

    fn advance_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        let _ = self
            .ui_tx
            .send(TranslateUiUpdate::GenerationAdvanced(self.generation));
        self.generation
    }

    fn cancel_all_network(&mut self) {
        if let Some(sess) = self.active_live.take() {
            let _ = sess.cancel_tx.send(true);
        }
        if let Some(sess) = self.active_cascade_asr.take() {
            let _ = sess.cancel_tx.send(true);
        }
        for (_, cancel_tx) in self.finishing_asr_cancels.drain(..) {
            let _ = cancel_tx.send(true);
        }
        for cancel_tx in self.in_flight_mt_cancels.drain(..) {
            let _ = cancel_tx.send(true);
        }
        self.idle_sleep_deadline = None;
        self.reconnect_deadline = None;
    }

    fn emit_status(&self, text: impl Into<String>, level: i32) {
        let _ = self.ui_tx.send(TranslateUiUpdate::Status {
            generation: self.generation,
            text: text.into(),
            level,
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

    fn rebuild_providers(&mut self) {
        self.live_provider = Arc::new(DashScopeLiveTranslateProvider::new(
            self.translate_cfg.clone(),
            self.fallback_speak_api_key.clone(),
        ));
        let asr_cfg = build_cascade_asr_cfg(&self.translate_cfg, &self.fallback_speak_api_key);
        self.cascade_asr_provider = Arc::new(DashScopeParaformerProvider::new(asr_cfg));
        self.cascade_translator = DashScopeTextTranslator::from_config(
            &self.translate_cfg,
            &self.fallback_speak_api_key,
        )
        .ok()
        .map(Arc::new);
    }

    fn handle_command(&mut self, cmd: TranslateCommand) {
        match cmd {
            TranslateCommand::StartListening => self.start_listening(),
            TranslateCommand::StopListening => self.stop_listening(),
            TranslateCommand::Clear => {
                self.advance_generation();
                self.cancel_all_network();
                self.subtitles.clear();
                self.recent_source_context.clear();
                self.speech_open = false;
                if let Some(lb) = &self.loopback {
                    lb.request_vad_reset();
                }
                self.emit_subtitles();
                if self.listening && !self.fatal_error_latched {
                    self.emit_idle_status();
                }
            }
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
                self.reconnect_attempts = 0;
                self.advance_generation();
                self.cancel_all_network();
                self.speech_open = false;
                if self.listening {
                    if self
                        .translate_cfg
                        .resolve_api_key(&self.fallback_speak_api_key)
                        .is_none()
                    {
                        self.fatal_error_latched = true;
                        self.emit_status("未配置 Key", 3);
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
        self.reconnect_attempts = 0;
        self.speech_open = false;
        self.advance_generation();
        self.cancel_all_network();

        if self
            .translate_cfg
            .resolve_api_key(&self.fallback_speak_api_key)
            .is_none()
        {
            self.fatal_error_latched = true;
            self.emit_status("未配置 Key", 3);
        }

        self.restart_loopback();
    }

    fn restart_loopback(&mut self) {
        self.loopback = None;
        self.audio_rx = None;
        self.last_source_status = None;

        let (audio_tx, audio_rx) = mpsc::channel(256);
        match start_loopback_capture(&self.audio_cfg, audio_tx) {
            Ok(handle) => {
                self.loopback = Some(handle);
                self.audio_rx = Some(audio_rx);
                if !self.fatal_error_latched {
                    self.emit_idle_status();
                }
            }
            Err(err) => {
                warn!(%err, "Failed to start Translate loopback capture");
                self.emit_status("音频捕获异常", 3);
                let _ = self
                    .ui_tx
                    .send(TranslateUiUpdate::SourceLabel("捕获失败".to_string()));
            }
        }
    }

    fn stop_listening(&mut self) {
        if !self.listening && self.loopback.is_none() && self.active_live.is_none() {
            return;
        }
        self.listening = false;
        self.speech_open = false;
        self.advance_generation();
        self.cancel_all_network();
        self.loopback = None;
        self.audio_rx = None;
        self.last_source_status = None;
        self.emit_status("已暂停", 0);
    }

    fn handle_audio_event(&mut self, ev: AudioEvent) {
        match ev {
            AudioEvent::SourceStatus(status) => {
                let label = status.hud_label();
                let waiting = matches!(status, LoopbackStatus::WaitingForProcess(_));
                self.last_source_status = Some(status);
                let _ = self.ui_tx.send(TranslateUiUpdate::SourceLabel(label));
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
                self.emit_status("音频异常", 3);
            }
            AudioEvent::SpeechStart => {
                if !self.listening || self.fatal_error_latched {
                    return;
                }
                self.speech_open = true;
                self.idle_sleep_deadline = None;
                self.reconnect_deadline = None;
                match self.translate_cfg.mode {
                    TranslateMode::LiveTranslate => self.ensure_live_session(),
                    TranslateMode::CascadeAsrMt => self.ensure_cascade_asr_session(),
                }
            }
            AudioEvent::PcmFrame(samples) => {
                if !self.listening || !self.speech_open || self.fatal_error_latched {
                    return;
                }
                let bytes = pcm16_to_le_bytes(&samples);
                match self.translate_cfg.mode {
                    TranslateMode::LiveTranslate => {
                        if let Some(sess) = &mut self.active_live {
                            sess.pcm_accum.extend_from_slice(&bytes);
                            if sess.pcm_accum.len() >= PCM_AGGREGATE_BYTES {
                                let chunk = std::mem::take(&mut sess.pcm_accum);
                                let _ = sess.audio_tx.try_send(TranslateAudioInput::PcmBytes(chunk));
                            }
                        }
                    }
                    TranslateMode::CascadeAsrMt => {
                        if let Some(sess) = &mut self.active_cascade_asr {
                            sess.pcm_accum.extend_from_slice(&bytes);
                            if sess.pcm_accum.len() >= PCM_AGGREGATE_BYTES {
                                let chunk = std::mem::take(&mut sess.pcm_accum);
                                let _ = sess.audio_tx.try_send(SttAudioInput::PcmBytes(chunk));
                            }
                        }
                    }
                }
            }
            AudioEvent::SpeechEnd => {
                if !self.listening {
                    return;
                }
                self.speech_open = false;
                match self.translate_cfg.mode {
                    TranslateMode::LiveTranslate => self.on_live_speech_end(),
                    TranslateMode::CascadeAsrMt => self.on_cascade_speech_end(),
                }
            }
        }
    }

    // =========================================================================
    // Plan A: LiveTranslate Realtime (`qwen3.8 / 3.5-livetranslate-flash-realtime`)
    // =========================================================================

    fn ensure_live_session(&mut self) {
        if self.active_live.is_some() {
            if self.active_live.as_ref().map_or(false, |s| s.connected) {
                self.emit_status("翻译中", 1);
            }
            return;
        }

        let gen = self.generation;
        let (audio_tx, audio_rx) = mpsc::channel(128);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (local_ev_tx, mut local_ev_rx) = mpsc::channel(128);

        let provider = Arc::clone(&self.live_provider);
        let forward_tx = self.live_event_tx.clone();

        self.emit_status("连接中", 2);

        tokio::spawn(async move {
            let fwd = forward_tx.clone();
            let forward_handle = tokio::spawn(async move {
                while let Some(ev) = local_ev_rx.recv().await {
                    if fwd.send((gen, ev)).await.is_err() {
                        break;
                    }
                }
            });

            let res = provider.run_session(audio_rx, local_ev_tx, cancel_rx).await;
            let _ = forward_handle.await;

            match res {
                Ok(()) => {}
                Err(SpeechError::Cancelled) => {}
                Err(err) => {
                    let _ = forward_tx
                        .send((gen, TranslateProviderEvent::Error(err)))
                        .await;
                }
            }
        });

        self.active_live = Some(ActiveLiveSession {
            generation: gen,
            audio_tx,
            cancel_tx,
            connected: false,
            pcm_accum: Vec::with_capacity(PCM_AGGREGATE_BYTES * 2),
        });
    }

    fn on_live_speech_end(&mut self) {
        if let Some(sess) = &mut self.active_live {
            if !sess.pcm_accum.is_empty() {
                let tail = std::mem::take(&mut sess.pcm_accum);
                let _ = sess.audio_tx.try_send(TranslateAudioInput::PcmBytes(tail));
            }
            if self.translate_cfg.enable_speaker_diarization {
                // Push short trailing silence so cloud `speaker_detection` finalizes the turn cleanly,
                // then stop streaming during room silence.
                let silence_chunk = vec![0u8; PCM_AGGREGATE_BYTES];
                for _ in 0..TRAILING_SILENCE_CHUNKS {
                    let _ = sess
                        .audio_tx
                        .try_send(TranslateAudioInput::PcmBytes(silence_chunk.clone()));
                }
            } else {
                // Manual mode (`turn_detection: null`): explicitly commit utterance immediately.
                let _ = sess.audio_tx.try_send(TranslateAudioInput::Commit);
            }
            let idle_secs = self.translate_cfg.idle_timeout_secs.max(5);
            self.idle_sleep_deadline = Some(Instant::now() + Duration::from_secs(idle_secs));
        }
        if !self.fatal_error_latched {
            self.emit_idle_status();
        }
    }

    fn handle_live_event(&mut self, gen: u64, ev: TranslateProviderEvent) {
        // Always account token usage even if generation advanced
        if let TranslateProviderEvent::TokenUsageDelta(u) = ev {
            match self.usage_store.record_detailed_tokens(
                u.audio_input_tokens,
                u.text_input_tokens,
                u.text_output_tokens,
                u.audio_output_tokens,
                &self.translate_cfg.model,
            ) {
                Ok(snap) => {
                    let _ = self.ui_tx.send(TranslateUiUpdate::UsageUpdated(snap));
                }
                Err(err) => warn!(%err, "Failed to persist LiveTranslate usage.json"),
            }
            return;
        }

        if gen != self.generation {
            return;
        }

        match ev {
            TranslateProviderEvent::Connected => {
                self.reconnect_attempts = 0;
                if let Some(sess) = &mut self.active_live {
                    sess.connected = true;
                }
                self.emit_status(if self.speech_open { "翻译中" } else { "监听中(同传)" }, 1);
            }
            TranslateProviderEvent::Update(tr) => {
                self.subtitles.upsert(
                    tr,
                    self.translate_cfg.skip_chinese_translation,
                    &self.translate_cfg.target_language,
                );
                self.emit_subtitles();
            }
            TranslateProviderEvent::Finished => {
                self.active_live = None;
                self.idle_sleep_deadline = None;
                if self.listening && !self.fatal_error_latched {
                    self.emit_idle_status();
                }
            }
            TranslateProviderEvent::Error(err) => {
                self.active_live = None;
                self.idle_sleep_deadline = None;
                self.handle_provider_error(err);
            }
            TranslateProviderEvent::TokenUsageDelta(_) => {}
        }
    }

    // =========================================================================
    // Plan B: Cascade (`qwen-audio-3.1-asr-flash-streaming` + SSE Text Translate)
    // =========================================================================

    fn ensure_cascade_asr_session(&mut self) {
        if self.active_cascade_asr.is_some() {
            if self
                .active_cascade_asr
                .as_ref()
                .map_or(false, |s| s.connected)
            {
                self.emit_status("识别中", 1);
            }
            return;
        }

        let gen = self.generation;
        self.next_session_id = self.next_session_id.wrapping_add(1);
        let session_id = self.next_session_id;

        let (audio_tx, audio_rx) = mpsc::channel(128);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (local_ev_tx, mut local_ev_rx) = mpsc::channel(128);

        let provider = Arc::clone(&self.cascade_asr_provider);
        let forward_tx = self.asr_event_tx.clone();

        self.emit_status("连接中", 2);

        tokio::spawn(async move {
            let fwd = forward_tx.clone();
            let forward_handle = tokio::spawn(async move {
                while let Some(ev) = local_ev_rx.recv().await {
                    if fwd.send((gen, session_id, ev)).await.is_err() {
                        break;
                    }
                }
            });

            let res = provider.run_session(audio_rx, local_ev_tx, cancel_rx).await;
            let _ = forward_handle.await;

            match res {
                Ok(()) => {}
                Err(SpeechError::Cancelled) => {}
                Err(err) => {
                    let _ = forward_tx
                        .send((gen, session_id, SttProviderEvent::Error(err)))
                        .await;
                }
            }
        });

        self.active_cascade_asr = Some(ActiveCascadeAsrSession {
            session_id,
            audio_tx,
            cancel_tx,
            connected: false,
            pcm_accum: Vec::with_capacity(PCM_AGGREGATE_BYTES * 2),
            last_partial_utterance_id: None,
            last_partial_text: String::new(),
        });
    }

    fn on_cascade_speech_end(&mut self) {
        if let Some(mut sess) = self.active_cascade_asr.take() {
            if !sess.pcm_accum.is_empty() {
                let tail = std::mem::take(&mut sess.pcm_accum);
                let _ = sess.audio_tx.try_send(SttAudioInput::PcmBytes(tail));
            }
            let _ = sess.audio_tx.try_send(SttAudioInput::Finish);
            self.finishing_asr_cancels
                .push((sess.session_id, sess.cancel_tx));
        }
        if !self.fatal_error_latched {
            self.emit_idle_status();
        }
    }

    fn handle_cascade_asr_event(&mut self, gen: u64, session_id: u64, ev: SttProviderEvent) {
        if let SttProviderEvent::TokenUsageDelta(u) = ev {
            match self.usage_store.record_tokens(
                u.input_tokens,
                u.output_tokens,
                &self.translate_cfg.cascade_asr_model,
            ) {
                Ok(snap) => {
                    let _ = self.ui_tx.send(TranslateUiUpdate::UsageUpdated(snap));
                }
                Err(err) => warn!(%err, "Failed to persist Cascade ASR usage.json"),
            }
            return;
        }

        if gen != self.generation {
            return;
        }

        let is_active = self
            .active_cascade_asr
            .as_ref()
            .map_or(false, |s| s.session_id == session_id);

        match ev {
            SttProviderEvent::Connected => {
                self.reconnect_attempts = 0;
                if let Some(sess) = &mut self.active_cascade_asr {
                    if sess.session_id == session_id {
                        sess.connected = true;
                    }
                }
                self.emit_status("识别中", 1);
            }
            SttProviderEvent::Transcript(stt) => {
                let text = stt.text.trim().to_string();
                if text.is_empty() {
                    return;
                }
                let utterance_id = format!("cas_{session_id}_{}", stt.sentence_id);
                let rough_lang = detect_rough_source_lang(&text).to_string();

                if let Some(sess) = &mut self.active_cascade_asr {
                    if sess.session_id == session_id {
                        if stt.is_final {
                            sess.last_partial_utterance_id = None;
                            sess.last_partial_text.clear();
                        } else {
                            sess.last_partial_utterance_id = Some(utterance_id.clone());
                            sess.last_partial_text = text.clone();
                        }
                    }
                }

                let is_mandarin_skip = self.translate_cfg.skip_chinese_translation
                    && self
                        .translate_cfg
                        .target_language
                        .eq_ignore_ascii_case("zh")
                    && looks_like_mandarin_chinese(&text);

                // Phase 1 of Plan B: show source transcript IMMEDIATELY on HUD before translation arrives!
                // If Mandarin Chinese with skip enabled, render cleanly as single-line original and skip MT.
                self.subtitles.upsert(
                    TranslateEvent {
                        utterance_id: utterance_id.clone(),
                        speaker_id: "S1".to_string(),
                        source_lang: rough_lang,
                        original_text: text.clone(),
                        translated_text: String::new(),
                        is_final: stt.is_final && is_mandarin_skip,
                    },
                    self.translate_cfg.skip_chinese_translation,
                    &self.translate_cfg.target_language,
                );
                self.emit_subtitles();

                if stt.is_final {
                    if !is_mandarin_skip {
                        self.spawn_cascade_translation(gen, utterance_id, text.clone());
                    }
                    self.recent_source_context.push_back(text);
                    while self.recent_source_context.len() > 2 {
                        self.recent_source_context.pop_front();
                    }
                }
            }
            SttProviderEvent::Finished => {
                self.finishing_asr_cancels
                    .retain(|(sid, _)| *sid != session_id);
                if is_active {
                    if let Some(sess) = self.active_cascade_asr.take() {
                        // Promote residual partial if server never emitted sentence_end=true
                        if let Some(utt_id) = sess.last_partial_utterance_id {
                            let text = sess.last_partial_text.trim().to_string();
                            if !text.is_empty() {
                                let skip_mt = self.translate_cfg.skip_chinese_translation
                                    && self
                                        .translate_cfg
                                        .target_language
                                        .eq_ignore_ascii_case("zh")
                                    && looks_like_mandarin_chinese(&text);
                                if skip_mt {
                                    self.subtitles.apply_translation_fill(
                                        &utt_id,
                                        String::new(),
                                        true,
                                    );
                                    self.emit_subtitles();
                                } else {
                                    self.spawn_cascade_translation(gen, utt_id, text);
                                }
                            }
                        }
                    }
                }
                if self.listening && !self.fatal_error_latched && self.active_cascade_asr.is_none() {
                    self.emit_idle_status();
                }
            }
            SttProviderEvent::Error(err) => {
                self.finishing_asr_cancels
                    .retain(|(sid, _)| *sid != session_id);
                if is_active {
                    self.active_cascade_asr = None;
                }
                if err.is_fatal() || is_active {
                    self.handle_provider_error(err);
                }
            }
            SttProviderEvent::TokenUsageDelta(_) => {}
        }
    }

    fn spawn_cascade_translation(&mut self, gen: u64, utterance_id: String, source_text: String) {
        let Some(translator) = self.cascade_translator.as_ref().map(Arc::clone) else {
            self.subtitles.apply_translation_fill(
                &utterance_id,
                String::new(),
                true,
            );
            self.emit_subtitles();
            return;
        };

        let context: Vec<String> = self.recent_source_context.iter().cloned().collect();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.in_flight_mt_cancels.push(cancel_tx);
        let mt_tx = self.mt_event_tx.clone();
        let model = translator.model().to_string();

        tokio::spawn(async move {
            let delta_tx = mt_tx.clone();
            let delta_utt = utterance_id.clone();
            let res = translator
                .translate_streaming(&source_text, &context, cancel_rx, move |acc| {
                    let _ = delta_tx.send(CascadeTranslationMsg::Delta {
                        generation: gen,
                        utterance_id: delta_utt.clone(),
                        translated_text: acc.to_string(),
                    });
                })
                .await;

            match res {
                Ok(done) => {
                    let _ = mt_tx.send(CascadeTranslationMsg::Done {
                        generation: gen,
                        utterance_id,
                        translated_text: done.translated_text,
                        usage: done.usage,
                        model,
                    });
                }
                Err(SpeechError::Cancelled) => {}
                Err(err) => {
                    let _ = mt_tx.send(CascadeTranslationMsg::Error {
                        generation: gen,
                        utterance_id,
                        err,
                    });
                }
            }
        });
    }

    fn handle_cascade_mt_msg(&mut self, msg: CascadeTranslationMsg) {
        match msg {
            CascadeTranslationMsg::Delta {
                generation,
                utterance_id,
                translated_text,
            } => {
                if generation != self.generation {
                    return;
                }
                if self.subtitles.apply_translation_fill(
                    &utterance_id,
                    translated_text,
                    false,
                ) {
                    self.emit_subtitles();
                }
            }
            CascadeTranslationMsg::Done {
                generation,
                utterance_id,
                translated_text,
                usage,
                model,
            } => {
                if !usage.is_empty() {
                    match self
                        .usage_store
                        .record_tokens(usage.input_tokens, usage.output_tokens, &model)
                    {
                        Ok(snap) => {
                            let _ = self.ui_tx.send(TranslateUiUpdate::UsageUpdated(snap));
                        }
                        Err(err) => warn!(%err, "Failed to persist Cascade MT usage.json"),
                    }
                }
                if generation != self.generation {
                    return;
                }
                if self.subtitles.apply_translation_fill(
                    &utterance_id,
                    translated_text,
                    true,
                ) {
                    self.emit_subtitles();
                }
                self.in_flight_mt_cancels.retain(|tx| !tx.is_closed());
            }
            CascadeTranslationMsg::Error {
                generation,
                utterance_id,
                err,
            } => {
                warn!(%err, %utterance_id, "Cascade text translation failed");
                self.in_flight_mt_cancels.retain(|tx| !tx.is_closed());
                if generation != self.generation {
                    return;
                }
                // Keep the original text visible and finalize the entry instead of leaving "译文中…" forever
                if self.subtitles.apply_translation_fill(
                    &utterance_id,
                    String::new(),
                    true,
                ) {
                    self.emit_subtitles();
                }
                if err.is_fatal() {
                    self.fatal_error_latched = true;
                    self.emit_status(err.hud_status_text(), 3);
                }
            }
        }
    }

    fn handle_provider_error(&mut self, err: SpeechError) {
        if err.is_fatal() {
            warn!(%err, "Translate provider fatal error; latching until config update");
            self.fatal_error_latched = true;
            self.emit_status(err.hud_status_text(), 3);
            return;
        }
        warn!(%err, attempts = self.reconnect_attempts, "Translate transient error");
        if self.reconnect_attempts < MAX_RECONNECT_ATTEMPTS && self.listening {
            let delay_secs = 1u64 << self.reconnect_attempts;
            self.reconnect_attempts += 1;
            self.reconnect_deadline = Some(Instant::now() + Duration::from_secs(delay_secs));
            self.emit_status("重连中", 3);
        } else {
            self.emit_status(err.hud_status_text(), 3);
        }
    }
}

/// Main-thread handle driving the background `TranslateSessionManager` on the shared tokio runtime.
pub struct TranslateController {
    cmd_tx: mpsc::UnboundedSender<TranslateCommand>,
    ui_rx: mpsc::UnboundedReceiver<TranslateUiUpdate>,
    items_model: Rc<VecModel<SubtitleItem>>,
    ui_generation: u64,
    listening_requested: bool,
    pending_usage: Option<UsageSnapshot>,
}

impl TranslateController {
    pub fn spawn(
        cfg: &AppConfig,
        runtime_handle: &TokioHandle,
        usage_store: SharedUsageStore,
        items_model: Rc<VecModel<SubtitleItem>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();

        let audio_cfg = cfg.audio.clone();
        let tr_cfg = cfg.translate_provider.clone();
        let speak_key = cfg.speak_provider.api_key.clone();
        let max_lines = cfg.windows.translate.max_visible_lines;

        let live_provider: Arc<dyn LiveTranslateProvider> = Arc::new(
            DashScopeLiveTranslateProvider::new(tr_cfg.clone(), speak_key.clone()),
        );
        let asr_cfg = build_cascade_asr_cfg(&tr_cfg, &speak_key);
        let cascade_asr_provider: Arc<dyn SpeechToTextProvider> =
            Arc::new(DashScopeParaformerProvider::new(asr_cfg));
        let cascade_translator = DashScopeTextTranslator::from_config(&tr_cfg, &speak_key)
            .ok()
            .map(Arc::new);

        runtime_handle.spawn(
            TranslateSessionManager::new(
                audio_cfg,
                tr_cfg,
                speak_key,
                max_lines,
                usage_store,
                live_provider,
                cascade_asr_provider,
                cascade_translator,
                cmd_rx,
                ui_tx,
            )
            .run(),
        );

        Self {
            cmd_tx,
            ui_rx,
            items_model,
            ui_generation: 0,
            listening_requested: false,
            pending_usage: None,
        }
    }

    pub fn command_sender(&self) -> mpsc::UnboundedSender<TranslateCommand> {
        self.cmd_tx.clone()
    }

    pub fn take_usage_update(&mut self) -> Option<UsageSnapshot> {
        self.pending_usage.take()
    }

    pub fn attach_hud(&self, translate_hud: &TranslateHudHost) {
        translate_hud
            .ui
            .set_items(ModelRc::from(Rc::clone(&self.items_model)));
        translate_hud.ui.set_status_text("待命".into());
        translate_hud.ui.set_status_level(0);
    }

    pub fn set_listening(&mut self, enabled: bool) {
        if self.listening_requested == enabled {
            return;
        }
        self.listening_requested = enabled;
        let cmd = if enabled {
            TranslateCommand::StartListening
        } else {
            TranslateCommand::StopListening
        };
        let _ = self.cmd_tx.send(cmd);
    }

    /// Drain pending non-blocking updates and apply to `TranslateHudHost`.
    pub fn poll_ui(&mut self, translate_hud: &TranslateHudHost) -> bool {
        let mut changed = false;
        while let Ok(update) = self.ui_rx.try_recv() {
            match update {
                TranslateUiUpdate::GenerationAdvanced(gen) => {
                    if gen > self.ui_generation {
                        self.ui_generation = gen;
                    }
                }
                TranslateUiUpdate::SourceLabel(label) => {
                    translate_hud.ui.set_source_label(label.into());
                    changed = true;
                }
                TranslateUiUpdate::Status {
                    generation,
                    text,
                    level,
                } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    translate_hud.ui.set_status_text(text.into());
                    translate_hud.ui.set_status_level(level);
                    changed = true;
                }
                TranslateUiUpdate::Subtitles { generation, items } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    self.items_model.set_vec(
                        items.into_iter().map(|e| e.to_slint_item()).collect::<Vec<_>>(),
                    );
                    changed = true;
                }
                TranslateUiUpdate::UsageUpdated(snap) => {
                    self.pending_usage = Some(snap);
                }
            }
        }
        changed
    }

    /// Push a sample subtitle locally (used by `--preview` `Space` shortcut).
    pub fn push_preview_sample(&self, item: SubtitleItem, max_visible_lines: usize) {
        self.items_model.push(item);
        while self.items_model.row_count() > max_visible_lines.max(1) {
            self.items_model.remove(0);
        }
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(TranslateCommand::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_buffer_updates_in_place_trims_and_shows_single_line_mandarin_original() {
        let mut buf = SubtitleBuffer::new(2);

        // Plan B phase 1: Japanese source arrives first before translation
        buf.upsert(
            TranslateEvent {
                utterance_id: "u1".into(),
                speaker_id: "S1".into(),
                source_lang: "ja".into(),
                original_text: "こんばんは".into(),
                translated_text: String::new(),
                is_final: false,
            },
            true,
            "zh",
        );
        assert_eq!(buf.entries().len(), 1);
        assert_eq!(buf.entries()[0].original_text, "こんばんは");
        assert!(buf.entries()[0].translated_text.is_empty());
        assert!(!buf.entries()[0].single_line_original);
        assert!(!buf.entries()[0].is_final);

        // Plan B phase 2: streaming translation fills in place
        assert!(buf.apply_translation_fill("u1", "晚上好".into(), false));
        assert_eq!(buf.entries()[0].translated_text, "晚上好");
        assert!(!buf.entries()[0].is_final);
        assert!(buf.apply_translation_fill("u1", "晚上好！".into(), true));
        assert_eq!(buf.entries()[0].translated_text, "晚上好！");
        assert!(buf.entries()[0].is_final);

        // Plan A Mandarin utterance (even when paraphrased by model) renders single-line raw original
        buf.upsert(
            TranslateEvent {
                utterance_id: "u2".into(),
                speaker_id: "S2".into(),
                source_lang: "".into(),
                original_text: "不对，你个小号咋玩啊".into(),
                translated_text: "不对，你这个小号怎么玩啊？".into(),
                is_final: true,
            },
            true,
            "zh",
        );
        assert_eq!(buf.entries().len(), 2);
        assert!(buf.entries()[1].single_line_original);
        let slint_mandarin = buf.entries()[1].to_slint_item();
        assert_eq!(slint_mandarin.translated_text.as_str(), "不对，你个小号咋玩啊");
        assert_eq!(slint_mandarin.original_text.as_str(), "");

        // Cantonese keeps both translation & original (not collapsed as Mandarin)
        buf.upsert(
            TranslateEvent {
                utterance_id: "u3".into(),
                speaker_id: "S3".into(),
                source_lang: "zh".into(),
                original_text: "係呀，不如一陣間影張相啦！".into(),
                translated_text: "是啊，不如待会儿拍张照吧！".into(),
                is_final: true,
            },
            true,
            "zh",
        );
        assert_eq!(buf.entries().len(), 2);
        assert_eq!(buf.entries()[0].utterance_id, "u2");
        assert_eq!(buf.entries()[1].utterance_id, "u3");
        assert!(!buf.entries()[1].single_line_original);
        let slint_yue = buf.entries()[1].to_slint_item();
        assert_eq!(slint_yue.translated_text.as_str(), "是啊，不如待会儿拍张照吧！");
        assert_eq!(slint_yue.original_text.as_str(), "係呀，不如一陣間影張相啦！");
    }

    #[test]
    fn speaker_color_palette_cycles_cleanly() {
        assert_eq!(speaker_color_rgb("S1"), (56, 189, 248));
        assert_eq!(speaker_color_rgb("S2"), (251, 146, 60));
        assert_eq!(speaker_color_rgb("S7"), speaker_color_rgb("S1"));
    }
}
