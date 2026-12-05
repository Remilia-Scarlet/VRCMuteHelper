use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use vrc_audio::{start_mic_capture, AudioEvent, MicCaptureHandle};
use vrc_core::{
    token_cost_cny, AppConfig, AudioConfig, OscClient, OscConfig, SpeakProviderConfig, UsageStats,
};
use vrc_render::{Model, ModelRc, SpeakHudHost, VecModel};
use vrc_speech::{
    pcm16_to_le_bytes, AudioUsageTracker, DashScopeParaformerProvider, SpeechToTextProvider,
    SttAudioInput, SttEvent, SttProviderEvent, SttTokenUsage,
};

/// Number of vertical bars displayed in the Speak HUD header waveform visualizer.
pub const WAVEFORM_BAR_COUNT: usize = 14;
/// Aggregate 4 x 16ms frames (64ms = 2048 bytes @ 16kHz PCM16) per WebSocket binary frame.
const PCM_AGGREGATE_BYTES: usize = 2048;
/// Maximum transient reconnect attempts before resting until next speech onset.
const MAX_RECONNECT_ATTEMPTS: u32 = 4;
/// Retention window during which the previous utterance stays on line 1 (`prev\ncurr`)
/// so a short follow-up utterance does not immediately wipe it out in VRChat's Chatbox.
pub const CHATBOX_PREV_RETENTION: Duration = Duration::from_secs(10);

/// Keeps the most recent sent utterance for `retention` so a quick follow-up utterance
/// merges as `prev\ncurr` (when `<= max_chars`) instead of overwriting it in VRChat.
#[derive(Debug, Clone)]
pub struct ChatboxHistoryMerger {
    max_chars: usize,
    retention: Duration,
    last_sent: Option<(String, Instant)>,
}

impl ChatboxHistoryMerger {
    pub fn new(max_chars: usize, retention: Duration) -> Self {
        Self {
            max_chars: max_chars.max(1),
            retention,
            last_sent: None,
        }
    }

    pub fn clear(&mut self) {
        self.last_sent = None;
    }

    /// Build the OSC chatbox payload for `curr` at `now`, merging with the previous single
    /// utterance (`prev\ncurr`) if within `retention` and `<= max_chars`; otherwise sends `curr` alone.
    pub fn compose_at(&mut self, curr: &str, now: Instant) -> Option<String> {
        let trimmed = curr.trim();
        if trimmed.is_empty() {
            return None;
        }
        let payload = if let Some((ref prev, sent_at)) = self.last_sent {
            if now.saturating_duration_since(sent_at) <= self.retention {
                let merged = format!("{prev}\n{trimmed}");
                if merged.chars().count() <= self.max_chars {
                    merged
                } else {
                    trimmed.to_string()
                }
            } else {
                trimmed.to_string()
            }
        } else {
            trimmed.to_string()
        };
        self.last_sent = Some((trimmed.to_string(), now));
        Some(payload)
    }
}

/// Combines committed final sentences with per-session currently streaming partial sentences.
/// Tracking partials by `session_id` ensures a finishing utterance's final/auto-send never
/// wipes or merges with a newly started overlapping utterance's partial text.
#[derive(Debug, Default, Clone)]
pub struct SpeakTranscriptBuffer {
    committed: Vec<String>,
    active_by_session: Vec<(u64, String)>,
}

impl SpeakTranscriptBuffer {
    #[cfg(test)]
    pub fn apply_event(&mut self, ev: SttEvent) {
        self.apply_session_event(0, ev);
    }

    pub fn apply_session_event(&mut self, session_id: u64, ev: SttEvent) {
        let trimmed = ev.text.trim();
        if trimmed.is_empty() {
            return;
        }
        if ev.is_final {
            self.active_by_session.retain(|(sid, _)| *sid != session_id);
            self.committed.push(trimmed.to_string());
        } else if let Some((_, existing)) = self
            .active_by_session
            .iter_mut()
            .find(|(sid, _)| *sid == session_id)
        {
            *existing = trimmed.to_string();
        } else {
            self.active_by_session
                .push((session_id, trimmed.to_string()));
        }
    }

    /// Promote any residual non-final partial text for `session_id` into `committed`.
    /// Returns `true` if text was promoted.
    pub fn commit_session_active(&mut self, session_id: u64) -> bool {
        if let Some(pos) = self
            .active_by_session
            .iter()
            .position(|(sid, _)| *sid == session_id)
        {
            let (_, text) = self.active_by_session.remove(pos);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                self.committed.push(trimmed.to_string());
                return true;
            }
        }
        false
    }

    /// Drain all committed final text into a single string while preserving any active partial
    /// text belonging to other overlapping sessions.
    pub fn take_committed_text(&mut self) -> String {
        let mut out = String::new();
        for s in self.committed.drain(..) {
            append_segment(&mut out, &s);
        }
        out
    }

    pub fn clear(&mut self) {
        self.committed.clear();
        self.active_by_session.clear();
    }

    pub fn set_final_exact(&mut self, text: String) {
        self.committed.clear();
        self.active_by_session.clear();
        if !text.is_empty() {
            self.committed.push(text);
        }
    }

    pub fn full_text(&self) -> String {
        let mut out = String::new();
        for s in &self.committed {
            append_segment(&mut out, s);
        }
        for (_, partial) in &self.active_by_session {
            append_segment(&mut out, partial);
        }
        out
    }
}

fn append_segment(out: &mut String, seg: &str) {
    if seg.is_empty() {
        return;
    }
    if !out.is_empty() {
        let prev_ascii = out.chars().last().map_or(false, |c| c.is_ascii_alphanumeric());
        let next_ascii = seg.chars().next().map_or(false, |c| c.is_ascii_alphanumeric());
        if prev_ascii && next_ascii {
            out.push(' ');
        }
    }
    out.push_str(seg);
}

/// Sliding ring buffer for the 14-bar Speak HUD waveform with silence-settled dirty gating.
#[derive(Debug, Clone)]
pub struct WaveformRing {
    bars: [f32; WAVEFORM_BAR_COUNT],
    settled_silent: bool,
}

impl Default for WaveformRing {
    fn default() -> Self {
        Self {
            bars: [0.0; WAVEFORM_BAR_COUNT],
            settled_silent: true,
        }
    }
}

impl WaveformRing {
    /// Shift in a new normalized input level (`0.0..=1.0`).
    /// Returns `Some(bars)` only when the visual state actually changed (avoids redundant redraws).
    pub fn push_level(&mut self, level: f32) -> Option<[f32; WAVEFORM_BAR_COUNT]> {
        let clamped = level.clamp(0.0, 1.0);
        let effective = if clamped < 0.015 { 0.0 } else { clamped };
        self.bars.copy_within(1.., 0);
        self.bars[WAVEFORM_BAR_COUNT - 1] = effective;

        let all_zero = self.bars.iter().all(|&v| v == 0.0);
        if all_zero {
            if self.settled_silent {
                return None;
            }
            self.settled_silent = true;
            return Some(self.bars);
        }

        self.settled_silent = false;
        Some(self.bars)
    }

    pub fn clear(&mut self) -> Option<[f32; WAVEFORM_BAR_COUNT]> {
        if self.settled_silent {
            return None;
        }
        self.bars = [0.0; WAVEFORM_BAR_COUNT];
        self.settled_silent = true;
        Some(self.bars)
    }
}

/// Commands sent from the UI/main loop thread to the background `SpeakSessionManager`.
#[derive(Debug, Clone)]
pub enum SpeakCommand {
    StartListening,
    StopListening,
    Clear,
    SendText(String),
    SetAutoSend(bool),
    UpdateProviderConfig(SpeakProviderConfig),
    UpdateAudioConfig(AudioConfig),
    ResetUsage,
    Shutdown,
}

/// Snapshot of live session + persisted daily/monthly server-reported token usage & exact CNY cost.
#[derive(Debug, Clone)]
pub struct UsageSnapshot {
    pub session_input_tokens: u64,
    pub session_output_tokens: u64,
    pub session_cost_cny: f64,
    pub stats: UsageStats,
}

impl UsageSnapshot {
    pub fn session_total_tokens(&self) -> u64 {
        self.session_input_tokens
            .saturating_add(self.session_output_tokens)
    }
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
    },
    WaveformLevel(f32),
    Transcript {
        generation: u64,
        text: String,
    },
    UsageUpdated(UsageSnapshot),
}

struct ActiveSttSession {
    generation: u64,
    session_id: u64,
    audio_tx: mpsc::Sender<SttAudioInput>,
    cancel_tx: watch::Sender<bool>,
    connected: bool,
    pcm_accum: Vec<u8>,
}

/// Background event-driven coordinator owning the microphone handle, Bailian STT sessions,
/// generation-stamped cancellation, idle sleep, reconnect backoff, and paced OSC sending.
pub struct SpeakSessionManager {
    audio_cfg: AudioConfig,
    speak_cfg: SpeakProviderConfig,
    max_chars: usize,
    auto_send: bool,
    chatbox_merger: ChatboxHistoryMerger,
    provider: Arc<dyn SpeechToTextProvider>,
    usage: Arc<AudioUsageTracker>,
    usage_path: Option<PathBuf>,
    usage_stats: UsageStats,
    session_input_tokens: u64,
    session_output_tokens: u64,
    session_cost_cny: f64,
    usage_dirty: bool,
    last_usage_emit: Instant,
    cmd_rx: mpsc::UnboundedReceiver<SpeakCommand>,
    ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
    osc_tx: mpsc::UnboundedSender<OscTaskMsg>,

    generation: u64,
    next_session_id: u64,
    listening: bool,
    mic: Option<MicCaptureHandle>,
    audio_rx: Option<mpsc::Receiver<AudioEvent>>,
    active_stt: Option<ActiveSttSession>,
    finishing_cancels: Vec<(u64, watch::Sender<bool>)>,
    stt_event_tx: mpsc::Sender<(u64, u64, SttProviderEvent)>,
    stt_event_rx: mpsc::Receiver<(u64, u64, SttProviderEvent)>,

    transcript: SpeakTranscriptBuffer,
    speech_open: bool,
    limit_reached: bool,
    idle_sleep_deadline: Option<Instant>,
    reconnect_deadline: Option<Instant>,
    reconnect_attempts: u32,
    fatal_error_latched: bool,
}

enum OscTaskMsg {
    SendText(String),
    Typing(bool),
}

impl SpeakSessionManager {
    fn new(
        audio_cfg: AudioConfig,
        speak_cfg: SpeakProviderConfig,
        max_chars: usize,
        auto_send: bool,
        provider: Arc<dyn SpeechToTextProvider>,
        usage_path: Option<PathBuf>,
        cmd_rx: mpsc::UnboundedReceiver<SpeakCommand>,
        ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
        osc_tx: mpsc::UnboundedSender<OscTaskMsg>,
    ) -> Self {
        let (stt_event_tx, stt_event_rx) = mpsc::channel(64);
        let usage_stats = usage_path
            .as_deref()
            .map(UsageStats::load_or_default)
            .unwrap_or_default();
        let clamped_max = max_chars.max(1);
        Self {
            audio_cfg,
            speak_cfg,
            max_chars: clamped_max,
            auto_send,
            chatbox_merger: ChatboxHistoryMerger::new(clamped_max, CHATBOX_PREV_RETENTION),
            provider,
            usage: Arc::new(AudioUsageTracker::default()),
            usage_path,
            usage_stats,
            session_input_tokens: 0,
            session_output_tokens: 0,
            session_cost_cny: 0.0,
            usage_dirty: false,
            last_usage_emit: Instant::now() - Duration::from_secs(1),
            cmd_rx,
            ui_tx,
            osc_tx,
            generation: 0,
            next_session_id: 1,
            listening: false,
            mic: None,
            audio_rx: None,
            active_stt: None,
            finishing_cancels: Vec::new(),
            stt_event_tx,
            stt_event_rx,
            transcript: SpeakTranscriptBuffer::default(),
            speech_open: false,
            limit_reached: false,
            idle_sleep_deadline: None,
            reconnect_deadline: None,
            reconnect_attempts: 0,
            fatal_error_latched: false,
        }
    }

    pub async fn run(mut self) {
        loop {
            let idle_sleep = async {
                match self.idle_sleep_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let reconnect_sleep = async {
                match self.reconnect_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let recv_audio = async {
                match self.audio_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<AudioEvent>>().await,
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
                            self.auto_send = enabled;
                            info!(auto_send = enabled, "Updated Speak auto-send mode");
                        }
                        Some(SpeakCommand::UpdateProviderConfig(new_cfg)) => {
                            self.handle_update_provider_config(new_cfg);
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
                    if let Some((ev_gen, ev_session_id, ev)) = maybe_stt {
                        self.handle_stt_event(ev_gen, ev_session_id, ev);
                    }
                }
                maybe_audio = recv_audio => {
                    if let Some(ev) = maybe_audio {
                        self.handle_audio_event(ev);
                    }
                }
                _ = idle_sleep => {
                    self.idle_sleep_deadline = None;
                    self.handle_idle_sleep();
                }
                _ = reconnect_sleep => {
                    self.reconnect_deadline = None;
                    if self.listening && self.speech_open && self.active_stt.is_none() && !self.fatal_error_latched && !self.limit_reached {
                        self.spawn_stt_session();
                    }
                }
            }
        }
    }

    fn emit_status(&self, text: impl Into<String>, level: i32, vad_active: bool) {
        let _ = self.ui_tx.send(SpeakUiUpdate::Status {
            generation: self.generation,
            text: text.into(),
            level,
            vad_active,
        });
    }

    fn emit_transcript(&self) {
        let _ = self.ui_tx.send(SpeakUiUpdate::Transcript {
            generation: self.generation,
            text: self.transcript.full_text(),
        });
    }

    fn emit_usage(&mut self) {
        self.last_usage_emit = Instant::now();
        let _ = self.ui_tx.send(SpeakUiUpdate::UsageUpdated(UsageSnapshot {
            session_input_tokens: self.session_input_tokens,
            session_output_tokens: self.session_output_tokens,
            session_cost_cny: self.session_cost_cny,
            stats: self.usage_stats.clone(),
        }));
    }

    fn record_streamed_bytes(&mut self, byte_len: usize) {
        if byte_len == 0 {
            return;
        }
        self.usage.record_bytes(byte_len);
    }

    fn record_token_usage_delta(&mut self, delta: SttTokenUsage) {
        if delta.is_empty() {
            return;
        }
        let cost = token_cost_cny(
            delta.input_tokens,
            delta.output_tokens,
            &self.speak_cfg.model,
        );
        self.session_input_tokens = self
            .session_input_tokens
            .saturating_add(delta.input_tokens);
        self.session_output_tokens = self
            .session_output_tokens
            .saturating_add(delta.output_tokens);
        self.session_cost_cny += cost;
        self.usage_stats.record_tokens(
            delta.input_tokens,
            delta.output_tokens,
            &self.speak_cfg.model,
        );
        self.usage_dirty = true;

        if self.last_usage_emit.elapsed() >= Duration::from_millis(250) {
            self.emit_usage();
        }
    }

    fn flush_usage_to_disk(&mut self, force_emit: bool) {
        if self.usage_dirty {
            self.usage_dirty = false;
            if let Some(ref path) = self.usage_path {
                if let Err(err) = self.usage_stats.save(path) {
                    warn!(%err, path = %path.display(), "Failed to persist usage.json");
                }
            }
            self.emit_usage();
        } else if force_emit {
            self.emit_usage();
        }
    }

    fn handle_reset_usage(&mut self) {
        self.session_input_tokens = 0;
        self.session_output_tokens = 0;
        self.session_cost_cny = 0.0;
        self.usage_stats.reset_all();
        self.usage_dirty = true;
        self.flush_usage_to_disk(true);
        info!("Reset local speech usage statistics");
    }

    fn set_typing(&self, typing: bool) {
        let _ = self.osc_tx.send(OscTaskMsg::Typing(typing));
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

        // Drain any stale audio frames already queued in the audio channel and reset VAD Pre-roll.
        if let Some(rx) = self.audio_rx.as_mut() {
            while rx.try_recv().is_ok() {}
        }
        if let Some(mic) = self.mic.as_ref() {
            mic.request_vad_reset();
        }

        self.speech_open = false;
        self.idle_sleep_deadline = None;
        self.reconnect_deadline = None;
        self.reconnect_attempts = 0;
        self.fatal_error_latched = false;
        self.set_typing(false);

        if clear_transcript {
            self.limit_reached = false;
            self.transcript.clear();
            self.emit_transcript();
        }
    }

    fn send_chatbox_utterance(&mut self, text: &str) {
        if let Some(payload) = self.chatbox_merger.compose_at(text, Instant::now()) {
            let _ = self.osc_tx.send(OscTaskMsg::SendText(payload));
        }
    }

    fn handle_start_listening(&mut self) {
        if self.listening {
            return;
        }
        self.listening = true;
        self.chatbox_merger.clear();
        // Clear any stale preview transcript left over from the previous time Speak HUD was open.
        self.generation = self.generation.saturating_add(1);
        let _ = self
            .ui_tx
            .send(SpeakUiUpdate::GenerationAdvanced(self.generation));
        self.limit_reached = false;
        self.transcript.clear();
        self.emit_transcript();

        self.fatal_error_latched = false;
        self.reconnect_attempts = 0;
        self.reconnect_deadline = None;
        self.idle_sleep_deadline = None;

        let (audio_tx, audio_rx) = mpsc::channel(128);
        match start_mic_capture(&self.audio_cfg, audio_tx) {
            Ok(handle) => {
                let name = handle.device_name().to_string();
                let _ = self.ui_tx.send(SpeakUiUpdate::MicName(name));
                self.mic = Some(handle);
                self.audio_rx = Some(audio_rx);
                self.emit_status("待命", 0, false);
            }
            Err(err) => {
                warn!(%err, "Failed to open microphone capture");
                let _ = self.ui_tx.send(SpeakUiUpdate::MicName(String::new()));
                self.emit_status("麦克风异常", 3, false);
            }
        }
    }

    fn handle_stop_listening(&mut self) {
        if !self.listening && self.mic.is_none() && self.active_stt.is_none() {
            return;
        }
        self.listening = false;
        self.limit_reached = false;
        self.chatbox_merger.clear();
        self.advance_generation_and_hard_cancel(false);
        self.flush_usage_to_disk(false);
        self.mic = None; // Drops cpal::Stream immediately -> OS mic indicator turns off
        self.audio_rx = None;
        self.emit_status("待命", 0, false);
        let _ = self.ui_tx.send(SpeakUiUpdate::WaveformLevel(0.0));
        info!("Stopped Speak microphone capture and closed STT session");
    }

    fn handle_clear(&mut self) {
        self.chatbox_merger.clear();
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

    fn handle_send_text(&mut self, text: String) {
        self.send_chatbox_utterance(&text);
        self.advance_generation_and_hard_cancel(true);
        self.flush_usage_to_disk(false);
        if self.listening && self.mic.is_some() {
            self.emit_status("待命", 0, false);
        }
    }

    fn handle_update_provider_config(&mut self, new_cfg: SpeakProviderConfig) {
        self.speak_cfg = new_cfg.clone();
        self.provider = Arc::new(DashScopeParaformerProvider::new(new_cfg));
        self.advance_generation_and_hard_cancel(false);
        if self.listening && self.mic.is_some() {
            self.emit_status("待命", 0, false);
        }
        info!(
            base_url = %self.speak_cfg.base_url,
            model = %self.speak_cfg.model,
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

        let (audio_tx, audio_rx) = mpsc::channel(128);
        match start_mic_capture(&self.audio_cfg, audio_tx) {
            Ok(handle) => {
                let name = handle.device_name().to_string();
                let _ = self.ui_tx.send(SpeakUiUpdate::MicName(name.clone()));
                self.mic = Some(handle);
                self.audio_rx = Some(audio_rx);
                self.emit_status("待命", 0, false);
                info!(
                    device = %name,
                    local_vad = self.audio_cfg.local_vad_enabled,
                    sensitivity = self.audio_cfg.vad_sensitivity,
                    hangover_ms = self.audio_cfg.vad_silence_threshold_ms,
                    "Hot-reloaded microphone capture and VAD parameters"
                );
            }
            Err(err) => {
                warn!(%err, "Failed to reopen microphone after audio config update");
                let _ = self.ui_tx.send(SpeakUiUpdate::MicName(String::new()));
                self.emit_status("麦克风异常", 3, false);
            }
        }
    }

    fn handle_audio_event(&mut self, ev: AudioEvent) {
        if !self.listening {
            return;
        }
        match ev {
            AudioEvent::InputLevel(level) => {
                let _ = self.ui_tx.send(SpeakUiUpdate::WaveformLevel(level));
            }
            AudioEvent::DeviceError(msg) => {
                warn!(error = %msg, "Microphone device reported stream error");
                self.emit_status("麦克风异常", 3, false);
            }
            AudioEvent::SpeechStart => {
                if self.limit_reached {
                    // Character limit already reached: stop recognition until user sends or clears.
                    return;
                }
                self.speech_open = true;
                self.idle_sleep_deadline = None;
                self.set_typing(true);

                if self.fatal_error_latched {
                    // Do not reconnect in a loop after a fatal auth/key error; wait for user Clear/reopen.
                    return;
                }

                if let Some(sess) = self.active_stt.as_ref() {
                    if sess.connected {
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
                if self.active_stt.is_none() && self.reconnect_deadline.is_none() {
                    self.spawn_stt_session();
                }
                let sent_bytes = if let Some(sess) = self.active_stt.as_mut() {
                    let bytes = pcm16_to_le_bytes(&samples);
                    sess.pcm_accum.extend_from_slice(&bytes);
                    if sess.pcm_accum.len() >= PCM_AGGREGATE_BYTES {
                        let chunk = std::mem::replace(
                            &mut sess.pcm_accum,
                            Vec::with_capacity(PCM_AGGREGATE_BYTES),
                        );
                        let len = chunk.len();
                        let _ = sess.audio_tx.try_send(SttAudioInput::PcmBytes(chunk));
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
                self.speech_open = false;
                self.set_typing(false);
                self.idle_sleep_deadline = None;

                // Flush any remaining sub-64ms tail bytes and immediately trigger graceful
                // `finish-task` so cloud ASR returns `sentence_end: true` promptly instead of
                // stalling until idle timeout (works for both `streaming` and `message` models
                // without streaming extra silence tokens).
                let mut tail_bytes = 0usize;
                if let Some(mut sess) = self.active_stt.take() {
                    if !sess.pcm_accum.is_empty() {
                        let tail = std::mem::take(&mut sess.pcm_accum);
                        tail_bytes = tail.len();
                        let _ = sess.audio_tx.try_send(SttAudioInput::PcmBytes(tail));
                    }
                    let _ = sess.audio_tx.try_send(SttAudioInput::Finish);
                    // Retain `cancel_tx` without sending `true` so Clear/Close can still hard-cancel,
                    // while dropping `audio_tx` guarantees the provider sends `finish-task`.
                    self.finishing_cancels.push((sess.session_id, sess.cancel_tx));
                    debug!(
                        gen = sess.generation,
                        session_id = sess.session_id,
                        "Local VAD SpeechEnd reached; sent graceful finish-task"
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

    fn handle_idle_sleep(&mut self) {
        if self.speech_open {
            return;
        }
        if let Some(sess) = self.active_stt.take() {
            debug!(
                gen = sess.generation,
                session_id = sess.session_id,
                streamed_secs = format_args!("{:.1}", self.usage.total_seconds()),
                "Idle silence timeout reached; sending graceful finish-task"
            );
            let _ = sess.audio_tx.try_send(SttAudioInput::Finish);
            // Retain `cancel_tx` without sending `true` so the provider completes `finish-task`
            // -> `task-finished` gracefully while Clear/Close can still hard-cancel.
            self.finishing_cancels.push((sess.session_id, sess.cancel_tx));
        }
    }

    fn spawn_stt_session(&mut self) {
        let gen = self.generation;
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        let (audio_tx, audio_rx) = mpsc::channel(128);
        let (raw_ev_tx, mut raw_ev_rx) = mpsc::channel(64);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let provider = Arc::clone(&self.provider);
        let fwd_tx = self.stt_event_tx.clone();

        tokio::spawn(async move {
            let fwd = tokio::spawn(async move {
                while let Some(ev) = raw_ev_rx.recv().await {
                    if fwd_tx.send((gen, session_id, ev)).await.is_err() {
                        break;
                    }
                }
            });
            let _ = provider.run_session(audio_rx, raw_ev_tx, cancel_rx).await;
            let _ = fwd.await;
        });

        self.active_stt = Some(ActiveSttSession {
            generation: gen,
            session_id,
            audio_tx,
            cancel_tx,
            connected: false,
            pcm_accum: Vec::with_capacity(PCM_AGGREGATE_BYTES),
        });
        self.emit_status("连接中", 3, self.speech_open);
    }

    fn auto_send_committed_if_nonempty(&mut self) {
        let ready = self.transcript.take_committed_text();
        let trimmed = ready.trim();
        if !trimmed.is_empty() {
            let to_send: String = if trimmed.chars().count() > self.max_chars {
                trimmed.chars().take(self.max_chars).collect()
            } else {
                trimmed.to_string()
            };
            self.send_chatbox_utterance(&to_send);
        }
    }

    fn handle_stt_event(&mut self, ev_gen: u64, ev_session_id: u64, ev: SttProviderEvent) {
        // Always account server-reported token billing even if the utterance generation was
        // just cancelled/cleared — those tokens were still billed by Bailian.
        if let SttProviderEvent::TokenUsageDelta(delta) = ev {
            self.record_token_usage_delta(delta);
            return;
        }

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

        match ev {
            SttProviderEvent::TokenUsageDelta(_) => unreachable!(),
            SttProviderEvent::Connected => {
                let is_active = self
                    .active_stt
                    .as_ref()
                    .map_or(false, |s| s.session_id == ev_session_id);
                if is_active {
                    self.reconnect_attempts = 0;
                    if let Some(sess) = self.active_stt.as_mut() {
                        sess.connected = true;
                    }
                    if self.speech_open {
                        self.emit_status("识别中", 1, true);
                    } else {
                        self.emit_status("待命", 0, false);
                    }
                }
            }
            SttProviderEvent::Transcript(stt) => {
                let is_final = stt.is_final;
                self.transcript.apply_session_event(ev_session_id, stt);
                if self.auto_send && is_final {
                    self.auto_send_committed_if_nonempty();
                    self.emit_transcript();
                } else {
                    let full = self.transcript.full_text();
                    if full.chars().count() >= self.max_chars {
                        let truncated: String = full.chars().take(self.max_chars).collect();
                        self.transcript.set_final_exact(truncated);
                        self.limit_reached = true;
                        // Immediately stop recognition and hard-cancel the active Bailian stream.
                        self.advance_generation_and_hard_cancel(false);
                        self.flush_usage_to_disk(false);
                        self.emit_transcript();
                        self.emit_status("字数已满", 2, false);
                        info!(
                            max_chars = self.max_chars,
                            "Speak preview reached character cap; truncated text and stopped recognition"
                        );
                    } else {
                        self.emit_transcript();
                    }
                }
            }
            SttProviderEvent::Finished => {
                self.flush_usage_to_disk(false);
                if self.transcript.commit_session_active(ev_session_id) {
                    if self.auto_send {
                        self.auto_send_committed_if_nonempty();
                    }
                    self.emit_transcript();
                }
                if self
                    .active_stt
                    .as_ref()
                    .map_or(false, |s| s.session_id == ev_session_id)
                {
                    self.active_stt = None;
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
                    self.fatal_error_latched = true;
                    self.emit_status(err.hud_status_text(), 3, false);
                } else if is_active {
                    warn!(%err, session_id = ev_session_id, attempt = self.reconnect_attempts + 1, "Transient STT error");
                    if self.listening
                        && self.speech_open
                        && self.reconnect_attempts < MAX_RECONNECT_ATTEMPTS
                    {
                        let backoff_secs = 1u64 << self.reconnect_attempts.min(3);
                        self.reconnect_attempts += 1;
                        self.reconnect_deadline =
                            Some(Instant::now() + Duration::from_secs(backoff_secs));
                        self.emit_status("重连中", 3, true);
                    } else {
                        self.emit_status(err.hud_status_text(), 3, false);
                    }
                } else {
                    // Transient error on an already-finishing session: flush any partial text so it
                    // isn't stranded, without disturbing a newly opened active session.
                    warn!(%err, session_id = ev_session_id, "Transient STT error on finishing session");
                    if self.transcript.commit_session_active(ev_session_id) {
                        if self.auto_send {
                            self.auto_send_committed_if_nonempty();
                        }
                        self.emit_transcript();
                    }
                }
            }
        }
    }
}

/// Paced OSC sender loop running on the background tokio runtime.
async fn run_osc_sender(osc_cfg: OscConfig, mut rx: mpsc::UnboundedReceiver<OscTaskMsg>) {
    let mut client = match OscClient::new(osc_cfg.clone()) {
        Ok(c) => c,
        Err(err) => {
            warn!(%err, "Failed to create background OscClient");
            return;
        }
    };
    let mut last_typing: Option<bool> = None;

    while let Some(msg) = rx.recv().await {
        match msg {
            OscTaskMsg::Typing(typing) => {
                if last_typing == Some(typing) {
                    continue;
                }
                last_typing = Some(typing);
                if let Err(err) = client.send_typing(typing) {
                    warn!(%err, "Failed to send OSC /chatbox/typing");
                }
            }
            OscTaskMsg::SendText(text) => {
                last_typing = Some(false);
                let _ = client.send_typing(false);
                let chunks = client.split_message(&text);
                for chunk in chunks {
                    let wait = client.remaining_cooldown();
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    if let Err(err) = client.send_chatbox_input(&chunk, true) {
                        warn!(%err, "Failed to send OSC /chatbox/input");
                    } else {
                        info!(chars = chunk.chars().count(), "Sent Speak text to VRChat OSC");
                    }
                }
            }
        }
    }
}

/// Main-thread handle bridging Slint `SpeakHudHost` with the background `tokio` Speak pipeline.
pub struct SpeakController {
    _runtime: tokio::runtime::Runtime,
    cmd_tx: mpsc::UnboundedSender<SpeakCommand>,
    ui_rx: mpsc::UnboundedReceiver<SpeakUiUpdate>,
    wave_ring: WaveformRing,
    wave_model: Rc<VecModel<f32>>,
    ui_generation: u64,
    listening_requested: bool,
    pending_usage: Option<UsageSnapshot>,
}

impl SpeakController {
    pub fn spawn(cfg: &AppConfig, usage_path: PathBuf) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("vrc-speak-rt")
            .enable_all()
            .build()?;

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, osc_rx) = mpsc::unbounded_channel();

        let osc_cfg = cfg.osc.clone();
        let max_chars = osc_cfg.max_chars_per_message;
        let auto_send = osc_cfg.auto_send;
        let audio_cfg = cfg.audio.clone();
        let speak_cfg = cfg.speak_provider.clone();
        let provider: Arc<dyn SpeechToTextProvider> =
            Arc::new(DashScopeParaformerProvider::new(speak_cfg.clone()));

        runtime.spawn(run_osc_sender(osc_cfg, osc_rx));
        runtime.spawn(
            SpeakSessionManager::new(
                audio_cfg,
                speak_cfg,
                max_chars,
                auto_send,
                provider,
                Some(usage_path),
                cmd_rx,
                ui_tx,
                osc_tx,
            )
            .run(),
        );

        let wave_model = Rc::new(VecModel::from(vec![0.0f32; WAVEFORM_BAR_COUNT]));
        Ok(Self {
            _runtime: runtime,
            cmd_tx,
            ui_rx,
            wave_ring: WaveformRing::default(),
            wave_model,
            ui_generation: 0,
            listening_requested: false,
            pending_usage: None,
        })
    }

    /// Take the latest live usage snapshot emitted since the last frame, if any.
    pub fn take_usage_update(&mut self) -> Option<UsageSnapshot> {
        self.pending_usage.take()
    }

    /// Bind the shared waveform `VecModel` to the Slint `SpeakHud` once after creation.
    pub fn attach_hud(&self, speak_hud: &SpeakHudHost) {
        speak_hud
            .ui
            .set_wave_bars(ModelRc::from(Rc::clone(&self.wave_model)));
        speak_hud.ui.set_status_text("待命".into());
        speak_hud.ui.set_status_level(0);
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
            speak_hud.ui.set_preview_text("".into());
            speak_hud.ui.set_char_count(0);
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
                SpeakUiUpdate::GenerationAdvanced(gen) => {
                    if gen > self.ui_generation {
                        self.ui_generation = gen;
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
                } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    speak_hud.ui.set_status_text(text.into());
                    speak_hud.ui.set_status_level(level);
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
                SpeakUiUpdate::Transcript { generation, text } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    let count = text.chars().count() as i32;
                    speak_hud.ui.set_preview_text(text.into());
                    speak_hud.ui.set_char_count(count);
                    changed = true;
                }
                SpeakUiUpdate::UsageUpdated(snap) => {
                    self.pending_usage = Some(snap);
                }
            }
        }
        changed
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(SpeakCommand::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_buffer_merges_cjk_and_english_cleanly() {
        let mut buf = SpeakTranscriptBuffer::default();
        buf.apply_event(SttEvent {
            sentence_id: "1".into(),
            text: "你好".into(),
            is_final: false,
        });
        assert_eq!(buf.full_text(), "你好");

        buf.apply_event(SttEvent {
            sentence_id: "1".into(),
            text: "你好，世界。".into(),
            is_final: true,
        });
        buf.apply_event(SttEvent {
            sentence_id: "2".into(),
            text: "Hello".into(),
            is_final: true,
        });
        buf.apply_event(SttEvent {
            sentence_id: "3".into(),
            text: "VRChat".into(),
            is_final: false,
        });
        assert_eq!(buf.full_text(), "你好，世界。Hello VRChat");

        buf.clear();
        assert_eq!(buf.full_text(), "");
    }

    #[test]
    fn waveform_ring_suppresses_redundant_silence_updates() {
        let mut ring = WaveformRing::default();
        assert!(ring.push_level(0.0).is_none());
        let first = ring.push_level(0.5).expect("non-zero emits");
        assert_eq!(first[WAVEFORM_BAR_COUNT - 1], 0.5);

        // Drain 14 silence frames -> last one transitions back to all zeros, subsequent ones return None
        let mut emitted = 0;
        for _ in 0..WAVEFORM_BAR_COUNT {
            if ring.push_level(0.0).is_some() {
                emitted += 1;
            }
        }
        assert_eq!(emitted, WAVEFORM_BAR_COUNT);
        assert!(ring.push_level(0.0).is_none());
    }

    #[tokio::test]
    async fn stale_generation_transcript_is_silently_dropped() {
        struct DummyProvider;
        #[async_trait::async_trait]
        impl SpeechToTextProvider for DummyProvider {
            async fn run_session(
                &self,
                _audio_rx: mpsc::Receiver<SttAudioInput>,
                _event_tx: mpsc::Sender<SttProviderEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> Result<(), vrc_speech::SpeechError> {
                Ok(())
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, _osc_rx) = mpsc::unbounded_channel();

        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            144,
            false,
            Arc::new(DummyProvider),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );

        // Generation 0 receives a valid transcript
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "s1".into(),
                text: "旧句子".into(),
                is_final: false,
            }),
        );
        assert_eq!(mgr.transcript.full_text(), "旧句子");

        // User clicks Clear -> generation increments to 1 and transcript clears
        mgr.handle_clear();
        assert_eq!(mgr.generation, 1);
        assert_eq!(mgr.transcript.full_text(), "");

        // Late in-flight packet from generation 0 arrives -> MUST be ignored!
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "s1".into(),
                text: "迟到的旧句子".into(),
                is_final: true,
            }),
        );
        assert_eq!(mgr.transcript.full_text(), "");

        // Drain UI updates and ensure no stale transcript was emitted after Clear
        let mut last_transcript = None;
        while let Ok(u) = ui_rx.try_recv() {
            if let SpeakUiUpdate::Transcript { text, .. } = u {
                last_transcript = Some(text);
            }
        }
        assert_eq!(last_transcript.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn reopening_speak_clears_residual_transcript() {
        struct DummyProvider;
        #[async_trait::async_trait]
        impl SpeechToTextProvider for DummyProvider {
            async fn run_session(
                &self,
                _audio_rx: mpsc::Receiver<SttAudioInput>,
                _event_tx: mpsc::Sender<SttProviderEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> Result<(), vrc_speech::SpeechError> {
                Ok(())
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, _osc_rx) = mpsc::unbounded_channel();

        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            144,
            false,
            Arc::new(DummyProvider),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );

        // Residual transcript from previous open session
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "s1".into(),
                text: "上次未发送的残留文字".into(),
                is_final: true,
            }),
        );
        assert_eq!(mgr.transcript.full_text(), "上次未发送的残留文字");

        // Close and reopen Speak HUD
        mgr.handle_stop_listening();
        mgr.handle_start_listening();

        assert_eq!(mgr.transcript.full_text(), "");
        let mut last_transcript = None;
        while let Ok(u) = ui_rx.try_recv() {
            if let SpeakUiUpdate::Transcript { text, .. } = u {
                last_transcript = Some(text);
            }
        }
        assert_eq!(last_transcript.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn exceeding_max_chars_truncates_and_stops_recognition() {
        struct DummyProvider;
        #[async_trait::async_trait]
        impl SpeechToTextProvider for DummyProvider {
            async fn run_session(
                &self,
                _audio_rx: mpsc::Receiver<SttAudioInput>,
                _event_tx: mpsc::Sender<SttProviderEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> Result<(), vrc_speech::SpeechError> {
                Ok(())
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, _osc_rx) = mpsc::unbounded_channel();

        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            6,
            false,
            Arc::new(DummyProvider),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        mgr.listening = true;
        let (audio_tx, _audio_rx) = mpsc::channel(4);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        mgr.active_stt = Some(ActiveSttSession {
            generation: 0,
            session_id: 1,
            audio_tx,
            cancel_tx,
            connected: true,
            pcm_accum: Vec::new(),
        });

        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "s1".into(),
                text: "一二三四五六七八九".into(),
                is_final: false,
            }),
        );

        assert_eq!(mgr.transcript.full_text(), "一二三四五六");
        assert!(mgr.limit_reached);
        assert!(mgr.active_stt.is_none());
        assert!(*cancel_rx.borrow(), "active STT session must be hard-cancelled");

        // Subsequent SpeechStart while limit_reached must NOT spawn a new STT session
        mgr.handle_audio_event(AudioEvent::SpeechStart);
        assert!(mgr.active_stt.is_none());

        // Clear lifts the limit so recognition can resume
        mgr.handle_clear();
        assert!(!mgr.limit_reached);
        assert_eq!(mgr.transcript.full_text(), "");
    }

    #[test]
    fn chatbox_merger_keeps_two_sentences_within_10s_and_respects_char_limit() {
        let mut merger = ChatboxHistoryMerger::new(20, CHATBOX_PREV_RETENTION);
        let t0 = Instant::now();

        // 1st utterance sent alone
        assert_eq!(merger.compose_at("第一句很长的话。", t0).as_deref(), Some("第一句很长的话。"));

        // 2nd utterance within 10s -> merged with newline (8 + 1 + 2 = 11 <= 20)
        let t1 = t0 + Duration::from_secs(4);
        assert_eq!(
            merger.compose_at("嗯。", t1).as_deref(),
            Some("第一句很长的话。\n嗯。")
        );

        // 3rd utterance within 10s -> keeps ONLY 2nd + 3rd, never 3 lines!
        let t2 = t1 + Duration::from_secs(3);
        assert_eq!(
            merger.compose_at("走吧。", t2).as_deref(),
            Some("嗯。\n走吧。")
        );

        // Exceeding 20 chars when merged (3 + 1 + 17 = 21 > 20) -> sends new utterance alone!
        let t3 = t2 + Duration::from_secs(2);
        let long_new = "一二三四五六七八九十一二三四五六七";
        assert_eq!(long_new.chars().count(), 17);
        assert_eq!(merger.compose_at(long_new, t3).as_deref(), Some(long_new));

        // After > 10s -> retention expired, sends new utterance alone
        let t4 = t3 + Duration::from_secs(11);
        assert_eq!(merger.compose_at("对了。", t4).as_deref(), Some("对了。"));

        // Clear resets history immediately
        merger.clear();
        assert_eq!(
            merger.compose_at("重新开始。", t4 + Duration::from_secs(1)).as_deref(),
            Some("重新开始。")
        );
    }

    #[tokio::test]
    async fn auto_send_and_manual_send_share_two_sentence_merge_rule() {
        struct DummyProvider;
        #[async_trait::async_trait]
        impl SpeechToTextProvider for DummyProvider {
            async fn run_session(
                &self,
                _audio_rx: mpsc::Receiver<SttAudioInput>,
                _event_tx: mpsc::Sender<SttProviderEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> Result<(), vrc_speech::SpeechError> {
                Ok(())
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            144,
            true,
            Arc::new(DummyProvider),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );

        // Partial does not auto-send yet
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:1".into(),
                text: "今天天气".into(),
                is_final: false,
            }),
        );
        assert_eq!(mgr.transcript.full_text(), "今天天气");
        assert!(osc_rx.try_recv().is_err());

        // Final sentence 1 -> auto-sends and clears preview
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:1".into(),
                text: "今天天气真不错。".into(),
                is_final: true,
            }),
        );
        assert_eq!(mgr.transcript.full_text(), "");
        match osc_rx.try_recv().expect("osc 1") {
            OscTaskMsg::SendText(t) => assert_eq!(t, "今天天气真不错。"),
            _ => panic!("expected SendText"),
        }

        // Final sentence 2 within 10s -> auto-sends merged 2 lines
        mgr.handle_stt_event(
            0,
            2,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:2".into(),
                text: "嗯。".into(),
                is_final: true,
            }),
        );
        assert_eq!(mgr.transcript.full_text(), "");
        match osc_rx.try_recv().expect("osc 2") {
            OscTaskMsg::SendText(t) => assert_eq!(t, "今天天气真不错。\n嗯。"),
            _ => panic!("expected SendText"),
        }

        // Manual send right after -> shares the exact same rule (merges with "嗯。")
        mgr.handle_send_text("去拍照吧。".to_string());
        let mut sent_texts = Vec::new();
        while let Ok(msg) = osc_rx.try_recv() {
            if let OscTaskMsg::SendText(t) = msg {
                sent_texts.push(t);
            }
        }
        assert_eq!(sent_texts, vec!["嗯。\n去拍照吧。".to_string()]);
    }

    #[tokio::test]
    async fn speech_end_immediately_sends_finish_without_hard_cancel() {
        struct DummyProvider;
        #[async_trait::async_trait]
        impl SpeechToTextProvider for DummyProvider {
            async fn run_session(
                &self,
                _audio_rx: mpsc::Receiver<SttAudioInput>,
                _event_tx: mpsc::Sender<SttProviderEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> Result<(), vrc_speech::SpeechError> {
                Ok(())
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            144,
            true,
            Arc::new(DummyProvider),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        mgr.listening = true;
        mgr.speech_open = true;

        let (audio_tx, mut audio_rx) = mpsc::channel(8);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        mgr.active_stt = Some(ActiveSttSession {
            generation: 0,
            session_id: 1,
            audio_tx,
            cancel_tx,
            connected: true,
            pcm_accum: vec![1, 2, 3, 4],
        });

        mgr.handle_audio_event(AudioEvent::SpeechEnd);

        // Active STT moved to finishing; tail bytes flushed followed immediately by Finish
        assert!(mgr.active_stt.is_none());
        assert!(mgr.idle_sleep_deadline.is_none());
        assert!(!*cancel_rx.borrow(), "SpeechEnd must NOT hard-cancel the finishing session");

        match audio_rx.try_recv().expect("tail pcm") {
            SttAudioInput::PcmBytes(b) => assert_eq!(b, vec![1, 2, 3, 4]),
            other => panic!("expected PcmBytes tail, got {other:?}"),
        }
        assert!(matches!(audio_rx.try_recv(), Ok(SttAudioInput::Finish)));

        // Final arrives from finishing session -> immediately auto-sends
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:1".into(),
                text: "最后一句立刻发出去。".into(),
                is_final: true,
            }),
        );
        let mut sent = Vec::new();
        while let Ok(msg) = osc_rx.try_recv() {
            if let OscTaskMsg::SendText(t) = msg {
                sent.push(t);
            }
        }
        assert_eq!(sent, vec!["最后一句立刻发出去。".to_string()]);
        assert_eq!(mgr.transcript.full_text(), "");
    }

    #[tokio::test]
    async fn overlapping_finishing_and_new_session_stay_isolated() {
        struct DummyProvider;
        #[async_trait::async_trait]
        impl SpeechToTextProvider for DummyProvider {
            async fn run_session(
                &self,
                _audio_rx: mpsc::Receiver<SttAudioInput>,
                _event_tx: mpsc::Sender<SttProviderEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> Result<(), vrc_speech::SpeechError> {
                Ok(())
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            144,
            true,
            Arc::new(DummyProvider),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        mgr.listening = true;

        // Session 1 has partial text, then SpeechEnd sends Finish
        let (a1_tx, _a1_rx) = mpsc::channel(4);
        let (c1_tx, _c1_rx) = watch::channel(false);
        mgr.active_stt = Some(ActiveSttSession {
            generation: 0,
            session_id: 1,
            audio_tx: a1_tx,
            cancel_tx: c1_tx,
            connected: true,
            pcm_accum: Vec::new(),
        });
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:1".into(),
                text: "第一句".into(),
                is_final: false,
            }),
        );
        mgr.handle_audio_event(AudioEvent::SpeechEnd);

        // User immediately starts speaking sentence 2 -> session 2 becomes active and emits partial first
        let (a2_tx, _a2_rx) = mpsc::channel(4);
        let (c2_tx, _c2_rx) = watch::channel(false);
        mgr.speech_open = true;
        mgr.active_stt = Some(ActiveSttSession {
            generation: 0,
            session_id: 2,
            audio_tx: a2_tx,
            cancel_tx: c2_tx,
            connected: true,
            pcm_accum: Vec::new(),
        });
        mgr.handle_stt_event(
            0,
            2,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:1".into(),
                text: "第二句开头".into(),
                is_final: false,
            }),
        );

        // Now session 1 finishes and sends its final + Finished
        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:1".into(),
                text: "第一句。".into(),
                is_final: true,
            }),
        );
        mgr.handle_stt_event(0, 1, SttProviderEvent::Finished);

        // Only sentence 1 was sent; sentence 2's partial and active session MUST survive intact
        let mut sent = Vec::new();
        while let Ok(msg) = osc_rx.try_recv() {
            if let OscTaskMsg::SendText(t) = msg {
                sent.push(t);
            }
        }
        assert_eq!(sent, vec!["第一句。".to_string()]);
        assert_eq!(mgr.transcript.full_text(), "第二句开头");
        assert_eq!(mgr.active_stt.as_ref().map(|s| s.session_id), Some(2));
    }

    #[tokio::test]
    async fn finished_without_final_flushes_residual_partial_on_auto_send() {
        struct DummyProvider;
        #[async_trait::async_trait]
        impl SpeechToTextProvider for DummyProvider {
            async fn run_session(
                &self,
                _audio_rx: mpsc::Receiver<SttAudioInput>,
                _event_tx: mpsc::Sender<SttProviderEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> Result<(), vrc_speech::SpeechError> {
                Ok(())
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            144,
            true,
            Arc::new(DummyProvider),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );

        mgr.handle_stt_event(
            0,
            1,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "sid:1".into(),
                text: "收到".into(),
                is_final: false,
            }),
        );
        mgr.handle_stt_event(0, 1, SttProviderEvent::Finished);

        let mut sent = Vec::new();
        while let Ok(msg) = osc_rx.try_recv() {
            if let OscTaskMsg::SendText(t) = msg {
                sent.push(t);
            }
        }
        assert_eq!(sent, vec!["收到".to_string()]);
        assert_eq!(mgr.transcript.full_text(), "");
    }
}
