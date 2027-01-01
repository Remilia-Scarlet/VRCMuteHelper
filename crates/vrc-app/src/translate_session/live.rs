//! Plan A Realtime LiveTranslate session management, silence commit padding, and idle finish timer.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use tracing::debug;
use vrc_speech::{TranslateAudioInput, TranslateEvent};

use super::{TranslateSessionManager, provider::Stream};
use crate::provider_audio::{InputKind, PCM_AGGREGATE_BYTES};

/// Trailing silence appended on SpeechEnd in `speaker_detection` mode to nudge server turn end.
const TRAILING_SILENCE_CHUNKS: usize = 8; // 8 * 64ms = 512ms

/// The idle deadline belongs to the live stream, never to a finishing predecessor.
#[derive(Default)]
pub(super) struct LiveState {
    pub(super) active: Option<Stream<TranslateAudioInput>>,
    pub(super) idle_deadline: Option<Instant>,
}

impl LiveState {
    pub(super) fn take(&mut self) -> Option<Stream<TranslateAudioInput>> {
        self.idle_deadline = None;
        self.active.take()
    }

    fn end_turn(&mut self, diarization: bool, idle_secs: u64) {
        if let Some(sess) = &mut self.active {
            sess.audio_tx.flush_pcm(TranslateAudioInput::PcmBytes);
            if diarization {
                for _ in 0..TRAILING_SILENCE_CHUNKS {
                    sess.audio_tx.try_send_pcm(
                        vec![0; PCM_AGGREGATE_BYTES],
                        TranslateAudioInput::PcmBytes,
                        InputKind::TrailingSilence,
                    );
                }
            } else {
                sess.audio_tx
                    .try_send(TranslateAudioInput::Commit, InputKind::Commit);
            }
            self.idle_deadline = Some(Instant::now() + Duration::from_secs(idle_secs.max(5)));
        }
    }
}

impl TranslateSessionManager {
    pub(super) fn ensure_live_session(&mut self) {
        if let Some(sess) = &self.live.active {
            if sess.connected_since.is_some() {
                self.emit_status("翻译中", 1);
            }
            return;
        }
        let provider = Arc::clone(&self.providers.live);
        let model = self.providers.live_label.clone();
        self.live.active = Some(Stream::spawn(
            self,
            model,
            move |audio, events, cancel| async move {
                provider.run_session(audio, events, cancel).await
            },
        ));
    }

    pub(super) fn on_live_speech_end(&mut self) {
        self.live.end_turn(
            self.translate_cfg.enable_speaker_diarization,
            self.translate_cfg.idle_timeout_secs,
        );
        if !self.retry.is_fatal() {
            self.emit_idle_status();
        }
    }

    pub(super) fn finish_idle_live(&mut self) {
        if let Some(sess) = self.live.take() {
            debug!(session_id = sess.session_id, "LiveTranslate idle timeout");
            sess.finish(self, TranslateAudioInput::Finish);
            if self.listening && !self.retry.is_fatal() {
                self.emit_idle_status();
            }
        }
    }

    pub(super) fn on_live_update(&mut self, session_id: u64, mut tr: TranslateEvent) {
        // Server item IDs only identify a turn within one WebSocket.
        tr.utterance_id = format!("live_{session_id}_{}", tr.utterance_id);
        if self.finishing.contains_key(&session_id)
            && (!tr.is_final || !self.subtitles.is_pending(&tr.utterance_id))
        {
            return;
        }
        self.subtitles.upsert(
            tr,
            self.translate_cfg.skip_chinese_translation,
            &self.translate_cfg.target_language,
        );
        self.publish_subtitles();
    }
}
