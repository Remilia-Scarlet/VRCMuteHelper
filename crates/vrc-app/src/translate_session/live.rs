//! Plan A Realtime LiveTranslate session management, silence commit padding, and idle finish timer.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use tracing::debug;
use vrc_speech::{TranslateAudioInput, TranslateEvent};

use super::{provider::Stream, TranslateSessionManager, PCM_AGGREGATE_BYTES};
use crate::provider_audio::InputKind;

/// Trailing silence appended on SpeechEnd in `speaker_detection` mode to nudge server turn end.
const TRAILING_SILENCE_CHUNKS: usize = 8; // 8 * 64ms = 512ms

impl TranslateSessionManager {
    pub(super) fn ensure_live_session(&mut self) {
        if let Some(sess) = &self.active_live {
            if sess.connected {
                self.emit_status("翻译中", 1);
            }
            return;
        }
        let provider = Arc::clone(&self.live_provider);
        let model: Arc<str> = if self.live_billing_model.trim().is_empty() {
            Arc::from(self.translate_cfg.model.trim())
        } else {
            self.live_billing_model.clone().into()
        };
        self.active_live = Some(Stream::spawn(
            self,
            model,
            move |audio, events, cancel| async move {
                provider.run_session(audio, events, cancel).await
            },
        ));
    }

    pub(super) fn on_live_speech_end(&mut self) {
        if let Some(sess) = &mut self.active_live {
            sess.flush(TranslateAudioInput::PcmBytes);
            if self.translate_cfg.enable_speaker_diarization {
                // Push short trailing silence so cloud `speaker_detection` finalizes the turn cleanly,
                // then stop streaming during room silence.
                let silence_chunk = vec![0u8; PCM_AGGREGATE_BYTES];
                for _ in 0..TRAILING_SILENCE_CHUNKS {
                    sess.audio_tx.try_send(
                        TranslateAudioInput::PcmBytes(silence_chunk.clone()),
                        InputKind::TrailingSilence,
                    );
                }
            } else {
                // Manual mode (`turn_detection: null`): explicitly commit utterance immediately.
                sess.audio_tx
                    .try_send(TranslateAudioInput::Commit, InputKind::Commit);
            }
            let idle_secs = self.translate_cfg.idle_timeout_secs.max(5);
            self.idle_sleep_deadline = Some(Instant::now() + Duration::from_secs(idle_secs));
        }
        if !self.fatal_error_latched {
            self.emit_idle_status();
        }
    }

    pub(super) fn finish_idle_live(&mut self) {
        self.idle_sleep_deadline = None;
        if let Some(sess) = self.active_live.take() {
            debug!(session_id = sess.session_id, "LiveTranslate idle timeout");
            sess.finish(self, TranslateAudioInput::Finish);
            if self.listening && !self.fatal_error_latched {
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
        self.emit_subtitles();
    }
}
