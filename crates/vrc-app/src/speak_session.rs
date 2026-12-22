use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use vrc_audio::{start_mic_capture, AudioEvent, MicCaptureHandle};
use vrc_core::{
    AppConfig, AudioConfig, DesktopEditTranslateMode, OscClient, OscConfig, SharedUsageStore,
    SpeakProviderConfig, UsageSnapshot,
};
use vrc_render::{Model, ModelRc, SpeakHudHost, VecModel};
use vrc_speech::{
    pcm16_to_le_bytes, AudioUsageTracker, DashScopeParaformerProvider, DashScopeTextTranslator,
    SpeechToTextProvider, SttAudioInput, SttEvent, SttProviderEvent, SttTokenUsage,
};

/// Number of vertical bars displayed in the Speak HUD header waveform visualizer.
pub const WAVEFORM_BAR_COUNT: usize = 14;
/// Aggregate 4 x 16ms frames (64ms = 2048 bytes @ 16kHz PCM16) per WebSocket binary frame.
const PCM_AGGREGATE_BYTES: usize = 2048;
/// Maximum transient reconnect attempts before resting until next speech onset.
const MAX_RECONNECT_ATTEMPTS: u32 = 4;
/// Debounce delay after manual typing stops before triggering live re-translation preview.
const MANUAL_EDIT_TRANSLATE_DEBOUNCE: Duration = Duration::from_millis(600);
/// Retention window during which the previous utterance stays on line 1 (`prev\ncurr`)
/// so a short follow-up utterance does not immediately wipe it out in VRChat's Chatbox.
pub const CHATBOX_PREV_RETENTION: Duration = Duration::from_secs(10);

/// Which target languages are enabled on the Speak HUD (`翻译：[ ]英语 [ ]日语 [ ]韩语`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpeakTranslateTargets {
    pub en: bool,
    pub ja: bool,
    pub ko: bool,
}

impl SpeakTranslateTargets {
    pub fn from_config(cfg: &SpeakProviderConfig) -> Self {
        Self {
            en: cfg.translate_en,
            ja: cfg.translate_ja,
            ko: cfg.translate_ko,
        }
    }

    pub fn enabled_codes(&self) -> Vec<&'static str> {
        let mut out = Vec::with_capacity(3);
        if self.en {
            out.push("en");
        }
        if self.ja {
            out.push("ja");
        }
        if self.ko {
            out.push("ko");
        }
        out
    }

    pub fn any(&self) -> bool {
        self.en || self.ja || self.ko
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Canonical display order for translated lines (all placed above the original Chinese text).
const TRANSLATION_LANG_ORDER: &[&str] = &["en", "ja", "ko"];

/// Structured utterance with original text and language-tagged translations so consecutive
/// utterances can be aggregated by language (`EN1\nEN2\nZH1\nZH2`) instead of interleaved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ChatboxUtterance {
    orig: String,
    translations: Vec<(&'static str, String)>,
}

impl ChatboxUtterance {
    fn new(orig: &str, translations: &[(&'static str, String)]) -> Self {
        let orig = orig.trim().to_string();
        let mut normalized: Vec<(&'static str, String)> = Vec::new();
        for (code, text) in translations {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((_, existing)) = normalized.iter_mut().find(|(c, _)| c == code) {
                existing.push('\n');
                existing.push_str(trimmed);
            } else {
                normalized.push((*code, trimmed.to_string()));
            }
        }
        Self {
            orig,
            translations: normalized,
        }
    }

    fn is_empty(&self) -> bool {
        self.orig.is_empty() && self.translations.is_empty()
    }
}

/// Format one or more utterances aggregated by language, with translations placed ABOVE the
/// original Chinese text:
/// - single utterance: `en\nja\norig`
/// - multiple utterances: `en_1\nen_2\nja_1\nja_2\norig_1\norig_2`
fn format_grouped_utterances(utterances: &[ChatboxUtterance]) -> String {
    let mut lang_codes: Vec<&'static str> = Vec::new();
    for &code in TRANSLATION_LANG_ORDER {
        if utterances.iter().any(|u| {
            u.translations
                .iter()
                .any(|(c, t)| *c == code && !t.trim().is_empty())
        }) {
            lang_codes.push(code);
        }
    }
    for u in utterances {
        for (code, text) in &u.translations {
            if !text.trim().is_empty() && !lang_codes.contains(code) {
                lang_codes.push(*code);
            }
        }
    }

    let mut lines: Vec<&str> = Vec::new();
    for code in lang_codes {
        for u in utterances {
            for (c, text) in &u.translations {
                if *c == code {
                    let t = text.trim();
                    if !t.is_empty() {
                        lines.push(t);
                    }
                }
            }
        }
    }
    for u in utterances {
        let orig = u.orig.trim();
        if !orig.is_empty() {
            lines.push(orig);
        }
    }
    lines.join("\n")
}

/// Format only the translation lines of one or more utterances aggregated by language.
fn format_grouped_translations_only(utterances: &[ChatboxUtterance]) -> String {
    let mut lang_codes: Vec<&'static str> = Vec::new();
    for &code in TRANSLATION_LANG_ORDER {
        if utterances.iter().any(|u| {
            u.translations
                .iter()
                .any(|(c, t)| *c == code && !t.trim().is_empty())
        }) {
            lang_codes.push(code);
        }
    }
    for u in utterances {
        for (code, text) in &u.translations {
            if !text.trim().is_empty() && !lang_codes.contains(code) {
                lang_codes.push(*code);
            }
        }
    }

    let mut lines: Vec<&str> = Vec::new();
    for code in lang_codes {
        for u in utterances {
            for (c, text) in &u.translations {
                if *c == code {
                    let t = text.trim();
                    if !t.is_empty() {
                        lines.push(t);
                    }
                }
            }
        }
    }
    lines.join("\n")
}

/// Format only the original Chinese lines of one or more utterances.
fn format_grouped_orig_only(utterances: &[ChatboxUtterance]) -> String {
    let lines: Vec<&str> = utterances
        .iter()
        .map(|u| u.orig.trim())
        .filter(|s| !s.is_empty())
        .collect();
    lines.join("\n")
}

/// Format a single utterance within `max_chars`, prioritizing dropping the Chinese original if
/// `translations + "\n" + orig` exceeds `max_chars`.
/// Returns both the rendered text and the fitted `ChatboxUtterance` to retain in history.
fn fit_single_utterance(u: &ChatboxUtterance, max_chars: usize) -> (String, ChatboxUtterance) {
    let full = format_grouped_utterances(std::slice::from_ref(u));
    if full.chars().count() <= max_chars {
        return (full, u.clone());
    }

    if !u.translations.is_empty() {
        let trans_only_u = ChatboxUtterance {
            orig: String::new(),
            translations: u.translations.clone(),
        };
        let trans_only = format_grouped_utterances(std::slice::from_ref(&trans_only_u));
        if trans_only.chars().count() <= max_chars {
            return (trans_only, trans_only_u);
        }
        let truncated = truncate_chars(&trans_only, max_chars);
        let mut ordered_codes: Vec<&'static str> = Vec::new();
        for &code in TRANSLATION_LANG_ORDER {
            if u.translations.iter().any(|(c, _)| *c == code) {
                ordered_codes.push(code);
            }
        }
        for (code, _) in &u.translations {
            if !ordered_codes.contains(code) {
                ordered_codes.push(*code);
            }
        }
        let fitted_trans = if ordered_codes.len() == 1 {
            let trimmed = truncated.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![(ordered_codes[0], trimmed.to_string())]
            }
        } else {
            ordered_codes
                .into_iter()
                .zip(truncated.split('\n'))
                .filter_map(|(code, line)| {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some((code, trimmed.to_string()))
                    }
                })
                .collect()
        };
        return (
            truncated,
            ChatboxUtterance {
                orig: String::new(),
                translations: fitted_trans,
            },
        );
    }

    let truncated = truncate_chars(u.orig.trim(), max_chars);
    (
        truncated.clone(),
        ChatboxUtterance {
            orig: truncated,
            translations: Vec::new(),
        },
    )
}

/// Keeps the most recent sent utterance for `retention` so a quick follow-up utterance
/// merges grouped by language (`en_1\nen_2\norig_1\norig_2`, when `<= max_chars`) instead of
/// overwriting it in VRChat.
///
/// When translations are enabled, length-limit fallback strictly follows:
/// 1. `prev + curr` aggregated by language (if within retention & `<= max_chars`)
/// 2. Drop previous sentence: `curr_translations\ncurr_orig` (if `<= max_chars`)
/// 3. Drop Chinese original: `curr_translations` (truncated to `max_chars` if still over).
#[derive(Debug, Clone)]
pub struct ChatboxHistoryMerger {
    max_chars: usize,
    retention: Duration,
    last_sent: Option<(ChatboxUtterance, Instant)>,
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
    #[cfg(test)]
    pub fn compose_at(&mut self, curr: &str, now: Instant) -> Option<String> {
        self.compose_with_translations_at(curr, &[], now)
    }

    /// Build the OSC chatbox payload for `(orig, translations)` at `now`, grouping consecutive
    /// utterances by language (translations above `orig`) and applying the priority rule:
    /// 1) keep previous + current aggregated by language if `<= max_chars`;
    /// 2) else drop previous sentence;
    /// 3) if still `> max_chars`, drop Chinese `orig` and keep translations only.
    pub fn compose_with_translations_at(
        &mut self,
        orig: &str,
        translations: &[(&'static str, String)],
        now: Instant,
    ) -> Option<String> {
        let curr = ChatboxUtterance::new(orig, translations);
        if curr.is_empty() {
            return None;
        }

        if let Some((ref prev, sent_at)) = self.last_sent {
            if now.saturating_duration_since(sent_at) <= self.retention {
                let merged = format_grouped_utterances(&[prev.clone(), curr.clone()]);
                if merged.chars().count() <= self.max_chars {
                    self.last_sent = Some((curr, now));
                    return Some(merged);
                }
            }
        }

        let (single, fitted) = fit_single_utterance(&curr, self.max_chars);
        self.last_sent = Some((fitted, now));
        Some(single)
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
    SendManualDraft(String),
    UpdateProviderConfig(SpeakProviderConfig),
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
    ChatboxSent(String),
    ChatboxTyping(bool),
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

#[derive(Debug, Clone)]
struct PreviewUtterance {
    id: u64,
    orig: String,
    translations: Vec<(&'static str, String)>,
}

impl PreviewUtterance {
    fn ordered_translations(&self, targets: SpeakTranslateTargets) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for code in targets.enabled_codes() {
            if let Some((_, text)) = self.translations.iter().find(|(c, _)| *c == code) {
                let t = text.trim();
                if !t.is_empty() {
                    out.push((code, t.to_string()));
                }
            }
        }
        out
    }

    fn missing_codes(&self, targets: SpeakTranslateTargets) -> Vec<&'static str> {
        targets
            .enabled_codes()
            .into_iter()
            .filter(|code| !self.translations.iter().any(|(c, _)| c == code))
            .collect()
    }
}

/// Build the rendered text and aggregated `ChatboxUtterance` for committed manual-mode preview
/// utterances (+ optional streaming partial) within `max_chars`, grouped by language
/// (translations above Chinese) and dropping oldest sentences first, then Chinese if still over.
///
/// When `translation_only` is `true`, `max_chars` is budgeted strictly against the translated
/// lines while keeping the original Chinese lines in the returned `ChatboxUtterance` for dimmed
/// preview display.
fn compose_manual_preview_utterance(
    utterances: &[PreviewUtterance],
    active_partial: &str,
    targets: SpeakTranslateTargets,
    max_chars: usize,
    translation_only: bool,
) -> (String, ChatboxUtterance) {
    let active_trimmed = active_partial.trim();
    if utterances.is_empty() {
        let u = ChatboxUtterance::new(active_trimmed, &[]);
        return (active_trimmed.to_string(), u);
    }

    let structured: Vec<ChatboxUtterance> = utterances
        .iter()
        .map(|u| ChatboxUtterance::new(&u.orig, &u.ordered_translations(targets)))
        .collect();

    for start in 0..structured.len() {
        let mut group: Vec<ChatboxUtterance> = structured[start..].to_vec();
        if !active_trimmed.is_empty() {
            group.push(ChatboxUtterance::new(active_trimmed, &[]));
        }
        let budget_len = if translation_only {
            format_grouped_translations_only(&group).chars().count()
        } else {
            format_grouped_utterances(&group).chars().count()
        };
        if budget_len <= max_chars {
            let joined = format_grouped_utterances(&group);
            let mut orig_lines: Vec<&str> = Vec::new();
            let mut trans_merged: Vec<(&'static str, String)> = Vec::new();
            for u in &group {
                if !u.orig.is_empty() {
                    orig_lines.push(&u.orig);
                }
                for (code, text) in &u.translations {
                    if let Some((_, existing)) = trans_merged.iter_mut().find(|(c, _)| c == code) {
                        existing.push('\n');
                        existing.push_str(text);
                    } else {
                        trans_merged.push((*code, text.clone()));
                    }
                }
            }
            return (
                joined,
                ChatboxUtterance {
                    orig: orig_lines.join("\n"),
                    translations: trans_merged,
                },
            );
        }
    }

    // Even the single latest utterance exceeds `max_chars` -> prioritize removing Chinese.
    let last = structured.last().expect("non-empty utterances");
    if translation_only && !last.translations.is_empty() {
        let (_, mut fitted) = fit_single_utterance(last, max_chars);
        fitted.orig = last.orig.clone();
        let joined = format_grouped_utterances(std::slice::from_ref(&fitted));
        return (joined, fitted);
    }
    fit_single_utterance(last, max_chars)
}

/// Render committed manual-mode preview utterances (+ optional streaming partial) within `max_chars`,
/// aggregated by language (translations above Chinese) and dropping oldest sentences first, then
/// Chinese if still over.
#[cfg(test)]
fn compose_manual_preview(
    utterances: &[PreviewUtterance],
    active_partial: &str,
    targets: SpeakTranslateTargets,
    max_chars: usize,
) -> String {
    compose_manual_preview_utterance(utterances, active_partial, targets, max_chars, false).0
}

struct SpeakTranslateOutcome {
    generation: u64,
    job_id: u64,
    orig: String,
    translations: Vec<(&'static str, String)>,
    usage: Vec<(String, SttTokenUsage)>,
    auto_send: bool,
}

/// Background event-driven coordinator owning the microphone handle, Bailian STT sessions,
/// generation-stamped cancellation, idle sleep, reconnect backoff, and paced OSC sending.
pub struct SpeakSessionManager {
    audio_cfg: AudioConfig,
    speak_cfg: SpeakProviderConfig,
    max_chars: usize,
    auto_send: bool,
    translate_targets: SpeakTranslateTargets,
    send_translation_only: bool,
    translator: Option<DashScopeTextTranslator>,
    chatbox_merger: ChatboxHistoryMerger,
    provider: Arc<dyn SpeechToTextProvider>,
    usage: Arc<AudioUsageTracker>,
    usage_store: Option<SharedUsageStore>,
    last_usage_emit: Instant,
    cmd_rx: mpsc::UnboundedReceiver<SpeakCommand>,
    ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
    osc_tx: mpsc::UnboundedSender<OscTaskMsg>,

    generation: u64,
    next_session_id: u64,
    next_translate_job_id: u64,
    listening: bool,
    mic: Option<MicCaptureHandle>,
    audio_rx: Option<mpsc::Receiver<AudioEvent>>,
    active_stt: Option<ActiveSttSession>,
    finishing_cancels: Vec<(u64, watch::Sender<bool>)>,
    stt_event_tx: mpsc::Sender<(u64, u64, SttProviderEvent)>,
    stt_event_rx: mpsc::Receiver<(u64, u64, SttProviderEvent)>,
    translate_tx: mpsc::UnboundedSender<SpeakTranslateOutcome>,
    translate_rx: mpsc::UnboundedReceiver<SpeakTranslateOutcome>,
    translate_cancels: Vec<(u64, watch::Sender<bool>)>,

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
        Self {
            audio_cfg,
            speak_cfg,
            max_chars: clamped_max,
            auto_send,
            translate_targets,
            send_translation_only,
            translator,
            chatbox_merger: ChatboxHistoryMerger::new(clamped_max, CHATBOX_PREV_RETENTION),
            provider,
            usage: Arc::new(AudioUsageTracker::default()),
            usage_store,
            last_usage_emit: Instant::now() - Duration::from_secs(1),
            cmd_rx,
            ui_tx,
            osc_tx,
            generation: 0,
            next_session_id: 1,
            next_translate_job_id: 1,
            listening: false,
            mic: None,
            audio_rx: None,
            active_stt: None,
            finishing_cancels: Vec::new(),
            stt_event_tx,
            stt_event_rx,
            translate_tx,
            translate_rx,
            translate_cancels: Vec::new(),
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
            let manual_translate_sleep = async {
                match self.manual_translate_deadline {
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
                            if enabled {
                                self.clear_manual_draft_state();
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
                            self.send_translation_only = enabled;
                            self.speak_cfg.send_translation_only = enabled;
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
                        Some(SpeakCommand::SendManualDraft(text)) => {
                            self.handle_send_manual_draft(text);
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
                maybe_tr = self.translate_rx.recv() => {
                    if let Some(outcome) = maybe_tr {
                        self.handle_translate_outcome(outcome);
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
                _ = manual_translate_sleep => {
                    self.manual_translate_deadline = None;
                    self.trigger_manual_draft_translation_preview();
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

    fn is_translation_only_active(&self) -> bool {
        self.send_translation_only && self.translate_targets.any()
    }

    fn is_desktop_manual_edit_active(&self) -> bool {
        self.manual_edit_mode && !self.auto_send
    }

    fn clear_manual_draft_state(&mut self) {
        self.manual_draft_text.clear();
        self.manual_cached_orig.clear();
        self.manual_cached_translations.clear();
        self.manual_translation_dirty = false;
        self.manual_latest_translate_job_id = None;
        self.manual_translate_deadline = None;
        self.manual_active_partials.clear();
    }

    fn cancel_in_flight_preview_translations(&mut self) {
        for (_, cancel_tx) in self.translate_cancels.drain(..) {
            let _ = cancel_tx.send(true);
        }
        self.manual_latest_translate_job_id = None;
    }

    fn ordered_manual_cached_translations(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for code in self.translate_targets.enabled_codes() {
            if let Some((_, text)) = self.manual_cached_translations.iter().find(|(c, _)| *c == code)
            {
                let t = text.trim();
                if !t.is_empty() {
                    out.push((code, t.to_string()));
                }
            }
        }
        out
    }

    fn manual_cached_covers_all_targets(&self, orig_trimmed: &str) -> bool {
        if self.manual_translation_dirty || self.manual_cached_orig != orig_trimmed {
            return false;
        }
        self.translate_targets.enabled_codes().iter().all(|code| {
            self.manual_cached_translations
                .iter()
                .any(|(c, t)| c == code && !t.trim().is_empty())
        })
    }

    fn compute_manual_char_count(&self, translation_text: &str) -> usize {
        if self.is_translation_only_active() {
            translation_text.chars().count()
        } else if !translation_text.is_empty() && !self.manual_draft_text.is_empty() {
            translation_text.chars().count() + 1 + self.manual_draft_text.chars().count()
        } else if !translation_text.is_empty() {
            translation_text.chars().count()
        } else {
            self.manual_draft_text.chars().count()
        }
    }

    fn current_manual_hint(&self) -> String {
        if !self.translate_targets.any() || self.manual_draft_text.trim().is_empty() {
            return String::new();
        }
        if self.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
            return "已开启「仅在发送时翻译」，发送时将自动翻译".to_string();
        }
        if self.manual_latest_translate_job_id.is_some() {
            return "正在翻译...".to_string();
        }
        if self.manual_translate_deadline.is_some() {
            return "停手后将自动重译...".to_string();
        }
        String::new()
    }

    fn emit_manual_translation_preview(&self, hint: String) {
        let ordered = self.ordered_manual_cached_translations();
        let trans_u = ChatboxUtterance::new("", &ordered);
        let translation_text = format_grouped_translations_only(std::slice::from_ref(&trans_u));
        let char_count = self.compute_manual_char_count(&translation_text);
        let _ = self.ui_tx.send(SpeakUiUpdate::ManualTranslationPreview {
            generation: self.generation,
            translation_text,
            hint,
            char_count,
        });
    }

    fn handle_set_manual_edit_mode(
        &mut self,
        enabled: bool,
        translate_mode: DesktopEditTranslateMode,
    ) {
        let prev_mode = self.edit_translate_mode;
        self.manual_edit_mode = enabled;
        self.edit_translate_mode = translate_mode;
        info!(
            manual_edit_mode = enabled,
            ?translate_mode,
            "Updated desktop Speak manual edit mode"
        );
        if !enabled {
            self.clear_manual_draft_state();
            return;
        }
        if !self.is_desktop_manual_edit_active() {
            return;
        }
        if prev_mode != translate_mode && self.translate_targets.any() && !self.manual_draft_text.trim().is_empty() {
            match translate_mode {
                DesktopEditTranslateMode::OnSendOnly => {
                    self.manual_translate_deadline = None;
                    self.cancel_in_flight_preview_translations();
                    self.manual_cached_translations.clear();
                    self.manual_translation_dirty = true;
                    self.emit_manual_translation_preview(
                        "已开启「仅在发送时翻译」，发送时将自动翻译".to_string(),
                    );
                }
                DesktopEditTranslateMode::AutoDebounce => {
                    self.manual_translation_dirty = true;
                    self.trigger_manual_draft_translation_preview();
                }
            }
        }
    }

    fn handle_sync_manual_draft(
        &mut self,
        text: String,
        translate_now: bool,
        translate_debounced: bool,
    ) {
        self.manual_draft_text = text;
        let trimmed = self.manual_draft_text.trim().to_string();

        if self.limit_reached
            && (self.is_translation_only_active()
                || self.manual_draft_text.chars().count() < self.max_chars)
        {
            self.limit_reached = false;
            if self.listening && self.mic.is_some() && !self.fatal_error_latched {
                self.emit_status("待命", 0, false);
            }
        }

        if !self.is_desktop_manual_edit_active() {
            return;
        }

        if !self.translate_targets.any() || trimmed.is_empty() {
            self.manual_translate_deadline = None;
            self.cancel_in_flight_preview_translations();
            self.manual_cached_orig.clear();
            self.manual_cached_translations.clear();
            self.manual_translation_dirty = false;
            self.emit_manual_translation_preview(String::new());
            return;
        }

        if self.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
            self.manual_translate_deadline = None;
            self.cancel_in_flight_preview_translations();
            self.manual_cached_translations.clear();
            self.manual_translation_dirty = true;
            self.emit_manual_translation_preview(
                "已开启「仅在发送时翻译」，发送时将自动翻译".to_string(),
            );
            return;
        }

        if self.manual_cached_covers_all_targets(&trimmed) {
            self.manual_translate_deadline = None;
            self.emit_manual_translation_preview(String::new());
            return;
        }

        self.manual_translation_dirty = true;
        if translate_now {
            self.manual_translate_deadline = None;
            self.trigger_manual_draft_translation_preview();
        } else if translate_debounced {
            self.cancel_in_flight_preview_translations();
            self.manual_translate_deadline = Some(Instant::now() + MANUAL_EDIT_TRANSLATE_DEBOUNCE);
            self.emit_manual_translation_preview("停手后将自动重译...".to_string());
        }
    }

    fn handle_set_manual_limit_reached(&mut self, reached: bool) {
        if reached {
            if self.limit_reached {
                return;
            }
            self.limit_reached = true;
            self.advance_generation_and_hard_cancel(false);
            self.flush_usage_to_disk(false);
            self.emit_status("字数已满", 2, false);
            info!(
                max_chars = self.max_chars,
                "Desktop manual draft hit character cap during voice input; paused recognition"
            );
        } else if self.limit_reached {
            self.limit_reached = false;
            if self.listening && self.mic.is_some() && !self.fatal_error_latched {
                self.emit_status("待命", 0, false);
            }
            info!("Desktop manual draft dropped below character cap; resumed recognition");
        }
    }

    fn trigger_manual_draft_translation_preview(&mut self) {
        if !self.is_desktop_manual_edit_active()
            || !self.translate_targets.any()
            || self.edit_translate_mode != DesktopEditTranslateMode::AutoDebounce
        {
            return;
        }
        let orig = self.manual_draft_text.trim().to_string();
        if orig.is_empty() {
            return;
        }
        if self.translator.is_none() {
            self.emit_manual_translation_preview("未配置翻译 API Key".to_string());
            return;
        }
        self.cancel_in_flight_preview_translations();
        let job_id = self.alloc_translate_job_id();
        self.manual_latest_translate_job_id = Some(job_id);
        let codes = self.translate_targets.enabled_codes();
        self.emit_manual_translation_preview("正在翻译...".to_string());
        self.spawn_translation_job(job_id, orig, codes, false);
    }

    fn handle_send_manual_draft(&mut self, text: String) {
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }

        if self.translate_targets.any() && self.translator.is_some() {
            if self.manual_cached_covers_all_targets(&trimmed) {
                let ordered = self.ordered_manual_cached_translations();
                self.send_chatbox_utterance_with_translations(&trimmed, &ordered);
                self.advance_generation_and_hard_cancel(true);
                self.flush_usage_to_disk(false);
                if self.listening && self.mic.is_some() {
                    self.emit_status("待命", 0, false);
                }
                return;
            }
            let codes = self.translate_targets.enabled_codes();
            self.advance_generation_and_hard_cancel(true);
            let job_id = self.alloc_translate_job_id();
            self.spawn_translation_job(job_id, trimmed, codes, true);
            self.flush_usage_to_disk(false);
            return;
        }

        self.send_chatbox_utterance(&trimmed);
        self.advance_generation_and_hard_cancel(true);
        self.flush_usage_to_disk(false);
        if self.listening && self.mic.is_some() {
            self.emit_status("待命", 0, false);
        }
    }

    fn emit_transcript(&self) {
        let translation_only = self.is_translation_only_active();
        let (text, translation_text, original_text) = if self.preview_utterances.is_empty() {
            let raw = self.transcript.full_text();
            (raw.clone(), String::new(), raw)
        } else {
            let (joined, agg) = compose_manual_preview_utterance(
                &self.preview_utterances,
                &self.transcript.full_text(),
                self.translate_targets,
                self.max_chars,
                translation_only,
            );
            let trans = format_grouped_translations_only(std::slice::from_ref(&agg));
            let orig = format_grouped_orig_only(std::slice::from_ref(&agg));
            (joined, trans, orig)
        };
        let char_count = if translation_only {
            translation_text.chars().count()
        } else {
            text.chars().count()
        };
        let _ = self.ui_tx.send(SpeakUiUpdate::Transcript {
            generation: self.generation,
            text,
            translation_text,
            original_text,
            char_count,
        });
    }

    fn emit_usage(&mut self) {
        self.last_usage_emit = Instant::now();
        if let Some(ref store) = self.usage_store {
            let _ = self.ui_tx.send(SpeakUiUpdate::UsageUpdated(store.snapshot()));
        }
    }

    fn record_streamed_bytes(&mut self, byte_len: usize) {
        if byte_len == 0 {
            return;
        }
        self.usage.record_bytes(byte_len);
    }

    fn record_token_usage_delta(&mut self, delta: SttTokenUsage) {
        let model = self.speak_cfg.model.clone();
        self.record_token_usage_for_model(delta, &model);
    }

    fn record_token_usage_for_model(&mut self, delta: SttTokenUsage, model: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(ref store) = self.usage_store {
            match store.record_tokens(delta.input_tokens, delta.output_tokens, model) {
                Ok(snap) => {
                    if self.last_usage_emit.elapsed() >= Duration::from_millis(250) {
                        self.last_usage_emit = Instant::now();
                        let _ = self.ui_tx.send(SpeakUiUpdate::UsageUpdated(snap));
                    }
                }
                Err(err) => warn!(%err, "Failed to persist usage.json"),
            }
        }
    }

    fn flush_usage_to_disk(&mut self, force_emit: bool) {
        if force_emit || self.last_usage_emit.elapsed() >= Duration::from_millis(250) {
            self.emit_usage();
        }
    }

    fn handle_reset_usage(&mut self) {
        if let Some(ref store) = self.usage_store {
            match store.reset_all() {
                Ok(snap) => {
                    let _ = self.ui_tx.send(SpeakUiUpdate::UsageUpdated(snap));
                }
                Err(err) => warn!(%err, "Failed to reset usage.json"),
            }
        }
        info!("Reset local speech usage statistics");
    }

    fn set_typing(&self, typing: bool) {
        let _ = self.osc_tx.send(OscTaskMsg::Typing(typing));
        let _ = self.ui_tx.send(SpeakUiUpdate::ChatboxTyping(typing));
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
        for (jid, cancel_tx) in self.translate_cancels.drain(..) {
            let _ = cancel_tx.send(true);
            debug!(
                job_id = jid,
                new_gen = self.generation,
                "Hard-cancelled in-flight Speak translation job"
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
            self.preview_utterances.clear();
            self.clear_manual_draft_state();
            if !self.is_desktop_manual_edit_active() {
                self.emit_transcript();
            } else {
                self.emit_manual_translation_preview(String::new());
            }
        }
    }

    fn send_chatbox_utterance(&mut self, text: &str) {
        self.send_chatbox_utterance_with_translations(text, &[]);
    }

    fn send_chatbox_utterance_with_translations(
        &mut self,
        orig: &str,
        translations: &[(&'static str, String)],
    ) {
        let effective_orig = if self.send_translation_only && !translations.is_empty() {
            ""
        } else {
            orig
        };
        if let Some(payload) = self.chatbox_merger.compose_with_translations_at(
            effective_orig,
            translations,
            Instant::now(),
        ) {
            let _ = self.ui_tx.send(SpeakUiUpdate::ChatboxSent(payload.clone()));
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
        self.preview_utterances.clear();
        self.clear_manual_draft_state();
        for (_, cancel_tx) in self.translate_cancels.drain(..) {
            let _ = cancel_tx.send(true);
        }
        if !self.is_desktop_manual_edit_active() {
            self.emit_transcript();
        } else {
            self.emit_manual_translation_preview(String::new());
        }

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
        if !self.preview_utterances.is_empty() {
            let tail = self.transcript.full_text();
            let tail_trimmed = tail.trim();
            if !tail_trimmed.is_empty() {
                let job_id = self.alloc_translate_job_id();
                self.preview_utterances.push(PreviewUtterance {
                    id: job_id,
                    orig: tail_trimmed.to_string(),
                    translations: Vec::new(),
                });
            }

            let utterances = std::mem::take(&mut self.preview_utterances);
            if utterances.len() == 1 {
                let u = &utterances[0];
                let trans = u.ordered_translations(self.translate_targets);
                if self.translate_targets.any() && trans.is_empty() && self.translator.is_some() {
                    let orig = u.orig.clone();
                    let codes = self.translate_targets.enabled_codes();
                    self.advance_generation_and_hard_cancel(true);
                    let job_id = self.alloc_translate_job_id();
                    self.spawn_translation_job(job_id, orig, codes, true);
                    self.flush_usage_to_disk(false);
                    return;
                }
                self.send_chatbox_utterance_with_translations(&u.orig, &trans);
            } else {
                let (_, aggregated) = compose_manual_preview_utterance(
                    &utterances,
                    "",
                    self.translate_targets,
                    self.max_chars,
                    self.is_translation_only_active(),
                );
                self.send_chatbox_utterance_with_translations(
                    &aggregated.orig,
                    &aggregated.translations,
                );
            }
            self.advance_generation_and_hard_cancel(true);
            self.flush_usage_to_disk(false);
            if self.listening && self.mic.is_some() {
                self.emit_status("待命", 0, false);
            }
            return;
        }

        if self.translate_targets.any() && self.translator.is_some() && !text.trim().is_empty() {
            let orig = text.trim().to_string();
            let codes = self.translate_targets.enabled_codes();
            self.advance_generation_and_hard_cancel(true);
            let job_id = self.alloc_translate_job_id();
            self.spawn_translation_job(job_id, orig, codes, true);
            self.flush_usage_to_disk(false);
            return;
        }

        self.send_chatbox_utterance(&text);
        self.advance_generation_and_hard_cancel(true);
        self.flush_usage_to_disk(false);
        if self.listening && self.mic.is_some() {
            self.emit_status("待命", 0, false);
        }
    }

    fn handle_set_translate_targets(&mut self, targets: SpeakTranslateTargets) {
        self.translate_targets = targets;
        self.speak_cfg.translate_en = targets.en;
        self.speak_cfg.translate_ja = targets.ja;
        self.speak_cfg.translate_ko = targets.ko;
        info!(
            en = targets.en,
            ja = targets.ja,
            ko = targets.ko,
            "Updated Speak HUD translation target languages"
        );

        if self.is_desktop_manual_edit_active() {
            self.manual_translation_dirty = true;
            if !targets.any() || self.manual_draft_text.trim().is_empty() {
                self.manual_translate_deadline = None;
                self.cancel_in_flight_preview_translations();
                self.manual_cached_translations.clear();
                self.emit_manual_translation_preview(String::new());
            } else if self.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
                self.manual_translate_deadline = None;
                self.cancel_in_flight_preview_translations();
                self.manual_cached_translations.clear();
                self.emit_manual_translation_preview(
                    "已开启「仅在发送时翻译」，发送时将自动翻译".to_string(),
                );
            } else {
                self.manual_translate_deadline = None;
                self.trigger_manual_draft_translation_preview();
            }
            return;
        }

        if targets.any() && !self.auto_send {
            // Promote any committed raw Chinese text into `preview_utterances` so it can be translated.
            let committed = self.transcript.take_committed_text();
            let trimmed = committed.trim();
            if !trimmed.is_empty() {
                let id = self.alloc_translate_job_id();
                self.preview_utterances.push(PreviewUtterance {
                    id,
                    orig: trimmed.to_string(),
                    translations: Vec::new(),
                });
            }

            let pending_jobs: Vec<(u64, String, Vec<&'static str>)> = self
                .preview_utterances
                .iter()
                .filter_map(|u| {
                    let missing = u.missing_codes(targets);
                    if missing.is_empty() {
                        None
                    } else {
                        Some((u.id, u.orig.clone(), missing))
                    }
                })
                .collect();

            for (job_id, orig, missing) in pending_jobs {
                self.spawn_translation_job(job_id, orig, missing, false);
            }
        }

        self.emit_transcript();
    }

    fn handle_update_provider_config(&mut self, new_cfg: SpeakProviderConfig) {
        self.speak_cfg = new_cfg.clone();
        self.translate_targets = SpeakTranslateTargets::from_config(&self.speak_cfg);
        self.send_translation_only = self.speak_cfg.send_translation_only;
        self.translator = DashScopeTextTranslator::from_speak_config(&self.speak_cfg).ok();
        self.provider = Arc::new(DashScopeParaformerProvider::new(new_cfg));
        self.advance_generation_and_hard_cancel(false);
        if self.listening && self.mic.is_some() {
            self.emit_status("待命", 0, false);
        }
        info!(
            base_url = %self.speak_cfg.base_url,
            model = %self.speak_cfg.model,
            translate_model = %self.speak_cfg.translate_model,
            "Hot-reloaded Speak provider configuration"
        );
    }

    fn alloc_translate_job_id(&mut self) -> u64 {
        let id = self.next_translate_job_id;
        self.next_translate_job_id = self.next_translate_job_id.saturating_add(1);
        id
    }

    fn spawn_translation_job(
        &mut self,
        job_id: u64,
        orig: String,
        lang_codes: Vec<&'static str>,
        auto_send: bool,
    ) {
        if lang_codes.is_empty() {
            if auto_send {
                let to_send = truncate_chars(&orig, self.max_chars);
                self.send_chatbox_utterance(&to_send);
            }
            return;
        }

        let Some(translator) = self.translator.clone() else {
            warn!("Speak translation enabled but translator is not configured (missing API key); falling back to original text");
            if auto_send {
                let to_send = truncate_chars(&orig, self.max_chars);
                self.send_chatbox_utterance(&to_send);
            }
            return;
        };

        let gen = self.generation;
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.translate_cancels.push((job_id, cancel_tx));

        if !self.speech_open && !self.fatal_error_latched && !self.limit_reached {
            self.emit_status("翻译中", 1, false);
        }

        let tx = self.translate_tx.clone();
        let model_name = translator.model().to_string();

        tokio::spawn(async move {
            let mut join_set = tokio::task::JoinSet::new();
            for (idx, code) in lang_codes.into_iter().enumerate() {
                let tr = translator.clone();
                let src = orig.clone();
                let cancel = cancel_rx.clone();
                join_set.spawn(async move {
                    let res = tr
                        .translate_streaming_to(code, &src, &[], cancel, |_| {})
                        .await;
                    (idx, code, res)
                });
            }

            let mut results: Vec<(usize, &'static str, String)> = Vec::new();
            let mut usage_list: Vec<(String, SttTokenUsage)> = Vec::new();

            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((idx, code, Ok(res))) => {
                        if !res.usage.is_empty() {
                            usage_list.push((model_name.clone(), res.usage));
                        }
                        if !res.translated_text.trim().is_empty() {
                            results.push((idx, code, res.translated_text));
                        }
                    }
                    Ok((_, code, Err(vrc_speech::SpeechError::Cancelled))) => {
                        debug!(job_id, code, "Speak translation cancelled");
                    }
                    Ok((_, code, Err(err))) => {
                        warn!(job_id, code, %err, "Speak translation failed for target language");
                    }
                    Err(err) => {
                        warn!(job_id, %err, "Speak translation task panicked/cancelled");
                    }
                }
            }

            results.sort_by_key(|(idx, _, _)| *idx);
            let translations: Vec<(&'static str, String)> = results
                .into_iter()
                .map(|(_, code, text)| (code, text))
                .collect();

            let _ = tx.send(SpeakTranslateOutcome {
                generation: gen,
                job_id,
                orig,
                translations,
                usage: usage_list,
                auto_send,
            });
        });
    }

    fn handle_translate_outcome(&mut self, outcome: SpeakTranslateOutcome) {
        self.translate_cancels
            .retain(|(jid, _)| *jid != outcome.job_id);

        for (model, usage) in outcome.usage {
            self.record_token_usage_for_model(usage, &model);
        }

        if outcome.generation != self.generation {
            debug!(
                ev_gen = outcome.generation,
                job_id = outcome.job_id,
                current_gen = self.generation,
                "Dropped stale Speak translation outcome from cancelled generation"
            );
            return;
        }

        if outcome.auto_send {
            self.send_chatbox_utterance_with_translations(&outcome.orig, &outcome.translations);
        } else if self.is_desktop_manual_edit_active() {
            if self.manual_latest_translate_job_id == Some(outcome.job_id) {
                self.manual_latest_translate_job_id = None;
                self.manual_cached_orig = outcome.orig;
                self.manual_cached_translations = outcome.translations;
                self.manual_translation_dirty = false;
                self.emit_manual_translation_preview(String::new());
            }
        } else if let Some(u) = self
            .preview_utterances
            .iter_mut()
            .find(|u| u.id == outcome.job_id)
        {
            for (code, text) in outcome.translations {
                if let Some((_, existing)) = u.translations.iter_mut().find(|(c, _)| *c == code) {
                    *existing = text;
                } else {
                    u.translations.push((code, text));
                }
            }
            self.emit_transcript();
        }

        if self.listening
            && !self.speech_open
            && !self.fatal_error_latched
            && !self.limit_reached
            && self.translate_cancels.is_empty()
        {
            self.emit_status("待命", 0, false);
        }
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
            AudioEvent::SourceStatus(_) => {}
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
        if trimmed.is_empty() {
            return;
        }
        if self.translate_targets.any() {
            let job_id = self.alloc_translate_job_id();
            let codes = self.translate_targets.enabled_codes();
            self.spawn_translation_job(job_id, trimmed.to_string(), codes, true);
        } else {
            let to_send = truncate_chars(trimmed, self.max_chars);
            self.send_chatbox_utterance(&to_send);
        }
    }

    fn commit_manual_with_translation_if_enabled(&mut self) {
        if !self.translate_targets.any() {
            return;
        }
        let ready = self.transcript.take_committed_text();
        let trimmed = ready.trim();
        if trimmed.is_empty() {
            return;
        }
        let job_id = self.alloc_translate_job_id();
        self.preview_utterances.push(PreviewUtterance {
            id: job_id,
            orig: trimmed.to_string(),
            translations: Vec::new(),
        });
        let codes = self.translate_targets.enabled_codes();
        self.spawn_translation_job(job_id, trimmed.to_string(), codes, false);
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
                    if !self.is_translation_only_active() && full.chars().count() >= self.max_chars {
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
    runtime: tokio::runtime::Runtime,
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
    pending_manual_translation: Option<String>,
}

impl SpeakController {
    pub fn spawn(cfg: &AppConfig, usage_store: SharedUsageStore) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("vrc-speech-rt")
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
                Some(usage_store),
                cmd_rx,
                ui_tx,
                osc_tx,
            )
            .run(),
        );

        let wave_model = Rc::new(VecModel::from(vec![0.0f32; WAVEFORM_BAR_COUNT]));
        Ok(Self {
            runtime,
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
            pending_manual_translation: None,
        })
    }

    /// Borrow the shared `tokio` runtime handle so sibling controllers (Translate) reuse the same pool.
    pub fn runtime_handle(&self) -> TokioHandle {
        self.runtime.handle().clone()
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
                SpeakUiUpdate::GenerationAdvanced(gen) => {
                    if gen > self.ui_generation {
                        self.ui_generation = gen;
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
                    if generation < self.ui_generation {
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

    #[test]
    fn chatbox_merger_groups_by_language_and_prioritizes_dropping_prev_then_chinese() {
        // Limit = 30 chars
        let mut merger = ChatboxHistoryMerger::new(30, CHATBOX_PREV_RETENTION);
        let t0 = Instant::now();

        // 1) First sentence: translation ABOVE Chinese ("Hi!\n你好。" = 7 chars <= 30)
        assert_eq!(
            merger
                .compose_with_translations_at("你好。", &[("en", "Hi!".to_string())], t0)
                .as_deref(),
            Some("Hi!\n你好。")
        );

        // 2) Second short sentence within 10s: aggregated by language (EN together, ZH together)
        //    "Hi!\nGood morning!\n你好。\n早安！" = 25 chars <= 30
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(
            merger
                .compose_with_translations_at("早安！", &[("en", "Good morning!".to_string())], t1)
                .as_deref(),
            Some("Hi!\nGood morning!\n你好。\n早安！")
        );

        // 3) Third sentence: prev + curr > 30, so DROP previous sentence first ("优先移除上一句话")
        // curr = "Let's go play.\n我们一起去玩吧。" (14 + 1 + 8 = 23 <= 30)
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(
            merger
                .compose_with_translations_at(
                    "我们一起去玩吧。",
                    &[("en", "Let's go play.".to_string())],
                    t2
                )
                .as_deref(),
            Some("Let's go play.\n我们一起去玩吧。")
        );

        // 4) Fourth sentence: even single utterance (translation + Chinese) > 30,
        //    so DROP Chinese ("如果还超过长度，优先移除中文") and keep translation only!
        //    EN = "The weather is really nice!" (27 chars <= 30)
        //    ZH = "今天天气真是太好了！" (10 chars; 27 + 1 + 10 = 38 > 30)
        let t3 = t2 + Duration::from_secs(2);
        assert_eq!(
            merger
                .compose_with_translations_at(
                    "今天天气真是太好了！",
                    &[("en", "The weather is really nice!".to_string())],
                    t3
                )
                .as_deref(),
            Some("The weather is really nice!")
        );

        // 5) Multiple languages (EN + JA) across two utterances: grouped EN -> JA -> ZH
        let mut wide = ChatboxHistoryMerger::new(100, CHATBOX_PREV_RETENTION);
        assert_eq!(
            wide.compose_with_translations_at(
                "晚上好。",
                &[
                    ("en", "Good evening.".to_string()),
                    ("ja", "こんばんは。".to_string()),
                ],
                t0
            )
            .as_deref(),
            Some("Good evening.\nこんばんは。\n晚上好。")
        );
        assert_eq!(
            wide.compose_with_translations_at(
                "吃饭了吗？",
                &[
                    ("en", "Have you eaten?".to_string()),
                    ("ja", "ご飯食べた？".to_string()),
                ],
                t0 + Duration::from_secs(3)
            )
            .as_deref(),
            Some("Good evening.\nHave you eaten?\nこんばんは。\nご飯食べた？\n晚上好。\n吃饭了吗？")
        );
    }

    #[test]
    fn manual_preview_groups_by_language_and_applies_drop_prev_then_drop_chinese_priority() {
        let targets = SpeakTranslateTargets {
            en: true,
            ja: false,
            ko: false,
        };
        let u1 = PreviewUtterance {
            id: 1,
            orig: "你好。".into(),
            translations: vec![("en", "Hi!".into())],
        };
        let u2 = PreviewUtterance {
            id: 2,
            orig: "我们去拍照吧。".into(),
            translations: vec![("en", "Let's take photos.".into())],
        };

        // Both fit in 40 chars -> grouped by language (EN together, ZH together)
        assert_eq!(
            compose_manual_preview(&[u1.clone(), u2.clone()], "", targets, 40),
            "Hi!\nLet's take photos.\n你好。\n我们去拍照吧。"
        );

        // 28 chars: drops previous sentence u1 first, keeps u2 with EN + ZH (18 + 1 + 7 = 26 <= 28)
        assert_eq!(
            compose_manual_preview(&[u1.clone(), u2.clone()], "", targets, 28),
            "Let's take photos.\n我们去拍照吧。"
        );

        // 20 chars: even u2 alone is 26 > 20, so drops Chinese and keeps EN (18 <= 20)
        assert_eq!(
            compose_manual_preview(&[u1, u2], "", targets, 20),
            "Let's take photos."
        );
    }

    #[test]
    fn translation_only_mode_budgets_chars_by_translation_and_strips_chinese_on_send() {
        let targets = SpeakTranslateTargets {
            en: true,
            ja: false,
            ko: false,
        };
        let u1 = PreviewUtterance {
            id: 1,
            orig: "今天晚上我们一起去拍照吧。".into(),
            translations: vec![("en", "Let's take photos.".into())],
        };

        // Combined is 18 + 1 + 13 = 32 chars (> 20), but translation alone is 18 <= 20.
        // In translation_only mode, u1 fits and keeps orig for dimmed preview display.
        let (_, agg) = compose_manual_preview_utterance(&[u1], "", targets, 20, true);
        assert_eq!(
            format_grouped_translations_only(std::slice::from_ref(&agg)),
            "Let's take photos."
        );
        assert_eq!(
            format_grouped_orig_only(std::slice::from_ref(&agg)),
            "今天晚上我们一起去拍照吧。"
        );

        // Sending in send_translation_only mode emits ONLY the translation to OSC.
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();
        let mut speak_cfg = SpeakProviderConfig::default();
        speak_cfg.translate_en = true;
        speak_cfg.send_translation_only = true;
        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            speak_cfg,
            144,
            true,
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        let _ = cmd_tx;

        mgr.send_chatbox_utterance_with_translations(
            "你好。",
            &[("en", "Hello!".to_string())],
        );
        match osc_rx.try_recv().expect("osc payload") {
            OscTaskMsg::SendText(t) => assert_eq!(t, "Hello!"),
            _ => panic!("expected SendText"),
        }
    }

    #[tokio::test]
    async fn desktop_manual_mode_emits_speech_chunks_and_flushes_residual_on_finish() {
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, _osc_rx) = mpsc::unbounded_channel();
        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            SpeakProviderConfig::default(),
            144,
            false,
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);

        mgr.handle_stt_event(
            0,
            7,
            SttProviderEvent::Transcript(SttEvent {
                sentence_id: "s1".into(),
                text: "测试语音插入".into(),
                is_final: false,
            }),
        );
        mgr.handle_stt_event(0, 7, SttProviderEvent::Finished);

        let mut chunks = Vec::new();
        while let Ok(ev) = ui_rx.try_recv() {
            if let SpeakUiUpdate::SpeechChunk {
                session_id,
                text,
                is_final,
                ..
            } = ev
            {
                chunks.push((session_id, text, is_final));
            }
        }
        assert_eq!(
            chunks,
            vec![
                (7, "测试语音插入".to_string(), false),
                (7, "测试语音插入".to_string(), true),
            ]
        );
    }

    #[tokio::test]
    async fn desktop_manual_mode_on_send_only_skips_debounce_and_emits_hint() {
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, _osc_rx) = mpsc::unbounded_channel();
        let mut speak_cfg = SpeakProviderConfig::default();
        speak_cfg.api_key = "sk-dummy".to_string();
        speak_cfg.translate_en = true;
        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            speak_cfg,
            144,
            false,
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::OnSendOnly);
        mgr.handle_sync_manual_draft("你好世界".to_string(), false, true);

        assert!(
            mgr.manual_translate_deadline.is_none(),
            "OnSendOnly mode must not schedule debounced preview translation"
        );
        let mut hints = Vec::new();
        while let Ok(ev) = ui_rx.try_recv() {
            if let SpeakUiUpdate::ManualTranslationPreview { hint, .. } = ev {
                hints.push(hint);
            }
        }
        assert!(
            hints.iter().any(|h| h.contains("仅在发送时翻译")),
            "expected OnSendOnly hint, got {:?}",
            hints
        );
    }

    #[tokio::test]
    async fn desktop_manual_mode_auto_debounce_and_cached_send_reuse_translations() {
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();
        let mut speak_cfg = SpeakProviderConfig::default();
        speak_cfg.api_key = "sk-dummy".to_string();
        speak_cfg.translate_en = true;
        let mut mgr = SpeakSessionManager::new(
            AudioConfig::default(),
            speak_cfg,
            144,
            false,
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            None,
            cmd_rx,
            ui_tx,
            osc_tx,
        );
        mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);

        // User edits text -> schedules debounce deadline
        mgr.handle_sync_manual_draft("今晚一起玩吗".to_string(), false, true);
        assert!(mgr.manual_translate_deadline.is_some());

        // Simulate translation outcome completing for latest job
        mgr.manual_latest_translate_job_id = Some(42);
        mgr.handle_translate_outcome(SpeakTranslateOutcome {
            generation: mgr.generation,
            job_id: 42,
            orig: "今晚一起玩吗".to_string(),
            translations: vec![("en", "Want to play together tonight?".to_string())],
            usage: Vec::new(),
            auto_send: false,
        });
        assert!(!mgr.manual_translation_dirty);

        // Drain preview event and verify translation text arrived
        let mut saw_preview = false;
        while let Ok(ev) = ui_rx.try_recv() {
            if let SpeakUiUpdate::ManualTranslationPreview {
                translation_text, ..
            } = ev
            {
                if translation_text == "Want to play together tonight?" {
                    saw_preview = true;
                }
            }
        }
        assert!(saw_preview);

        // Sending matching draft reuses cached translation immediately without spawning a new job
        mgr.handle_send_manual_draft("今晚一起玩吗".to_string());
        let mut sent = Vec::new();
        while let Ok(msg) = osc_rx.try_recv() {
            if let OscTaskMsg::SendText(t) = msg {
                sent.push(t);
            }
        }
        assert_eq!(sent, vec!["Want to play together tonight?\n今晚一起玩吗"]);

        // Limit reached can be toggled on & cleared when user deletes text below cap
        mgr.handle_set_manual_limit_reached(true);
        assert!(mgr.limit_reached);
        mgr.handle_set_manual_limit_reached(false);
        assert!(!mgr.limit_reached);
    }
}
