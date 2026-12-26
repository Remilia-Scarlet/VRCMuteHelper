//! Route capture and provider events to recognition, metering and the active editor.

use super::{
    MAX_RECONNECT_ATTEMPTS, SpeakSessionManager, SpeakUiUpdate,
    chatbox::truncate_chars,
    recognition::{self, SessionEvent},
};
use tracing::{debug, info, warn};
use vrc_audio::AudioEvent;
use vrc_speech::{SttProviderEvent, format_hud_error_detail};

impl SpeakSessionManager {
    pub(super) fn handle_mic_disconnect(&mut self) {
        self.capture.disconnect();
        // A full event queue can lose both DeviceError and the final SpeechEnd.
        if self.recognition.speech_open() {
            self.handle_audio_event(AudioEvent::SpeechEnd);
        }
        let _ = self.ui_tx.send(SpeakUiUpdate::MicName(String::new()));
        self.emit_status("麦克风异常", 3, false);
    }

    pub(super) fn handle_capture_event(&mut self, generation: usize, ev: AudioEvent) {
        if self.capture.accepts(generation, &ev) {
            self.handle_audio_event(ev);
        }
    }

    pub(super) fn handle_audio_event(&mut self, ev: AudioEvent) {
        if !self.capture.listening() {
            return;
        }
        match ev {
            AudioEvent::SourceStatus(_) => {}
            AudioEvent::InputLevel(level) => {
                let _ = self.ui_tx.send(SpeakUiUpdate::WaveformLevel(level));
            }
            AudioEvent::DeviceError(msg) => {
                warn!(error = %msg, "Microphone device reported stream error");
                self.capture
                    .stream_error(Some(format_hud_error_detail(&format!(
                        "麦克风设备异常：{msg}"
                    ))));
                self.emit_status("麦克风异常", 3, false);
            }
            AudioEvent::SpeechStart => {
                self.capture.stream_error(None);
                if self.limit_reached || !self.recognition.begin_speech() {
                    return;
                }
                self.sync_typing_indicator();

                if let Some(sess) = self.recognition.active() {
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
                if !self.limit_reached {
                    let bytes = self.recognition.push_pcm(&samples);
                    self.usage.record_streamed_bytes(bytes);
                }
            }
            AudioEvent::SpeechEnd => {
                let Some(tail) = self.recognition.end_speech() else {
                    return;
                };
                self.sync_typing_indicator();
                self.usage.record_streamed_bytes(tail);
                self.usage.publish_snapshot(false);

                if !self.recognition.retry().is_fatal() && !self.limit_reached {
                    self.emit_status("待命", 0, false);
                }
            }
        }
    }

    pub(super) fn spawn_stt_session(&mut self) {
        self.recognition.spawn(self.generation);
        self.emit_status("连接中", 3, self.recognition.speech_open());
    }

    pub(super) fn handle_session_event(&mut self, ev: SessionEvent) {
        // Usage survives cancellation and belongs to the model that started this session.
        match ev.event {
            SttProviderEvent::TokenUsageDelta(delta) => {
                self.usage.record_token_usage_for_model(delta, &ev.model);
            }
            event => self.handle_stt_event(ev.generation, ev.session_id, event),
        }
    }

    fn schedule_reconnect(&mut self, exhausted_status: &str, error_detail: String) {
        let eligible =
            self.capture.listening() && self.recognition.speech_open() && !self.limit_reached;
        if let Some(attempt) = eligible
            .then(|| self.recognition.schedule_retry())
            .flatten()
        {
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

    pub(super) fn handle_stt_event(
        &mut self,
        ev_gen: u64,
        ev_session_id: u64,
        ev: SttProviderEvent,
    ) {
        if ev_gen != self.generation {
            debug!(
                ev_gen,
                ev_session_id,
                current_gen = self.generation,
                "Dropped stale STT event from cancelled generation"
            );
            return;
        }
        let is_active = match self.recognition.observe(
            ev_session_id,
            &ev,
            !self.capture.config.local_vad_enabled,
        ) {
            recognition::SessionRole::Active => true,
            recognition::SessionRole::Finishing => false,
            recognition::SessionRole::Unknown => return,
        };
        match ev {
            SttProviderEvent::TokenUsageDelta(_) => unreachable!(),
            SttProviderEvent::Connected => {
                if is_active {
                    if self.recognition.speech_open() {
                        self.emit_status("识别中", 1, true);
                    } else {
                        self.emit_status("待命", 0, false);
                    }
                }
            }
            SttProviderEvent::Transcript(stt) => {
                self.handle_transcript(ev_session_id, stt);
            }
            SttProviderEvent::Finished => {
                self.usage.publish_snapshot(false);
                self.commit_residual(ev_session_id);
                if is_active {
                    // Normal SpeechEnd already moved this stream to the finishing set.
                    // A server-initiated finish during bypass gets no new VAD onset.
                    if self.recognition.speech_open() && !self.recognition.retry().is_fatal() {
                        self.schedule_reconnect(
                            "识别提前结束",
                            "语音识别连接被服务端提前关闭".to_string(),
                        );
                    }
                }
                if self.capture.listening()
                    && !self.recognition.speech_open()
                    && !self.recognition.retry().is_fatal()
                    && !self.limit_reached
                {
                    self.emit_status("待命", 0, false);
                }
            }
            SttProviderEvent::Error(err) => {
                if err.is_fatal() {
                    warn!(%err, session_id = ev_session_id, "Fatal STT error (will not auto-retry)");
                    self.cleanup_failed_session_partial(ev_session_id);
                    let open = self.recognition.speech_open();
                    self.recognition.fail();
                    if open {
                        self.sync_typing_indicator();
                    }
                    self.emit_status_with_detail(
                        err.hud_status_text(),
                        3,
                        false,
                        err.hud_error_detail(),
                    );
                } else if is_active {
                    warn!(%err, session_id = ev_session_id, attempt = self.recognition.retry().attempts() + 1, "Transient STT error");
                    self.cleanup_failed_session_partial(ev_session_id);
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

    fn handle_transcript(&mut self, ev_session_id: u64, stt: vrc_speech::SttEvent) {
        if self.policy.manual_edit_active() {
            let is_final = stt.is_final;
            let trimmed = self.manual.speech(ev_session_id, stt);
            let _ = self.ui_tx.send(SpeakUiUpdate::SpeechChunk {
                generation: self.generation,
                session_id: ev_session_id,
                text: trimmed,
                is_final,
            });
            return;
        }

        let is_final = stt.is_final;
        self.preview
            .transcript
            .apply_session_event(ev_session_id, stt);
        if self.policy.auto_send && is_final {
            self.auto_send_committed_if_nonempty();
            self.emit_transcript();
        } else if !self.policy.auto_send && is_final && self.policy.targets().any() {
            self.commit_manual_with_translation_if_enabled();
            self.emit_transcript();
        } else {
            let full = self.preview.transcript.full_text();
            if !self.policy.translation_only() && full.chars().count() >= self.policy.max_chars {
                // Keep the complete last ASR update for a manual translation.
                // Only its preview and the eventual OSC payload must fit.
                let source = if self.policy.targets().any() {
                    full
                } else {
                    truncate_chars(&full, self.policy.max_chars)
                };
                self.preview.transcript.set_final_exact(source);
                if self.policy.auto_send {
                    // Hands-free auto-send: flush the capped utterance immediately and
                    // restart cleanly on the next speech onset instead of latching dead.
                    self.auto_send_committed_if_nonempty();
                    self.reset_recognition();
                    self.usage.publish_snapshot(false);
                    self.emit_transcript();
                    if self.capture.listening() && !self.recognition.retry().is_fatal() {
                        self.emit_status("待命", 0, false);
                    }
                    info!(
                        max_chars = self.policy.max_chars,
                        "Auto-send partial reached character cap; flushed and reset recognition"
                    );
                } else {
                    self.limit_reached = true;
                    // Immediately stop recognition and hard-cancel the active Bailian stream.
                    self.reset_recognition();
                    self.usage.publish_snapshot(false);
                    self.emit_transcript();
                    self.emit_status("字数已满", 2, false);
                    info!(
                        max_chars = self.policy.max_chars,
                        "Speak preview reached character cap; stopped recognition"
                    );
                }
            } else {
                self.emit_transcript();
            }
        }
    }

    /// Clear or settle residual non-final partial text belonging to a failed STT session so it
    /// cannot remain permanently stuck in the preview after the session terminates.
    fn cleanup_failed_session_partial(&mut self, ev_session_id: u64) {
        if self.policy.manual_edit_active() {
            // Finalize the desktop editor's voice anchor for this failed session cleanly.
            self.commit_residual(ev_session_id);
        } else if self
            .preview
            .transcript
            .discard_session_active(ev_session_id)
        {
            self.emit_transcript();
        }
    }

    fn commit_residual(&mut self, ev_session_id: u64) {
        if self.policy.manual_edit_active() {
            if let Some(residual) = self.manual.take_partial(ev_session_id) {
                if !residual.trim().is_empty() {
                    let _ = self.ui_tx.send(SpeakUiUpdate::SpeechChunk {
                        generation: self.generation,
                        session_id: ev_session_id,
                        text: residual,
                        is_final: true,
                    });
                }
            }
        } else if self.preview.transcript.commit_session_active(ev_session_id) {
            if self.policy.auto_send {
                self.auto_send_committed_if_nonempty();
            } else if self.policy.targets().any() {
                self.commit_manual_with_translation_if_enabled();
            }
            self.emit_transcript();
        }
    }
}
