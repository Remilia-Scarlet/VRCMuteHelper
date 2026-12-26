//! Plan B cascade translation driver: streaming ASR finalization + parallel text translation tasks.

use std::sync::Arc;

use tokio::sync::watch;
use tracing::warn;
use vrc_speech::{
    detect_rough_source_lang, looks_like_mandarin_chinese, SpeechError, SttAudioInput, SttEvent,
    SttTokenUsage, TranslateEvent,
};

use super::{
    provider::{asr_model, Stream},
    TranslateSessionManager,
};

pub(super) enum CascadeTranslationMsg {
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

impl TranslateSessionManager {
    pub(super) fn ensure_cascade_asr_session(&mut self) {
        if let Some(sess) = &self.active_cascade_asr {
            if sess.connected {
                self.emit_status("识别中", 1);
            }
            return;
        }
        let provider = Arc::clone(&self.cascade_asr_provider);
        let model: Arc<str> = if self.cascade_asr_billing_model.trim().is_empty() {
            asr_model(&self.translate_cfg).into()
        } else {
            self.cascade_asr_billing_model.clone().into()
        };
        self.active_cascade_asr = Some(Stream::spawn(
            self,
            model,
            move |audio, events, cancel| async move {
                provider.run_session(audio, events, cancel).await
            },
        ));
    }

    pub(super) fn on_cascade_speech_end(&mut self) {
        if let Some(mut sess) = self.active_cascade_asr.take() {
            sess.flush(SttAudioInput::PcmBytes);
            sess.finish(self, SttAudioInput::Finish);
        }
        if !self.fatal_error_latched {
            self.emit_idle_status();
        }
    }

    fn upsert_partial(&mut self, session_id: u64, stt: SttEvent) {
        let list = self.partials.entry(session_id).or_default();
        if let Some(existing) = list.iter_mut().find(|p| p.sentence_id == stt.sentence_id) {
            *existing = stt;
        } else {
            list.push(stt);
        }
    }

    /// Return true only when this sentence was still an unconfirmed ASR hypothesis.
    fn remove_partial(&mut self, session_id: u64, sentence_id: &str) -> bool {
        let Some(list) = self.partials.get_mut(&session_id) else {
            return false;
        };
        let before = list.len();
        list.retain(|p| p.sentence_id != sentence_id);
        let removed = list.len() != before;
        if list.is_empty() {
            self.partials.remove(&session_id);
        }
        removed
    }

    pub(super) fn on_transcript(&mut self, session_id: u64, stt: SttEvent) {
        let text = stt.text.trim().to_owned();
        if text.is_empty() {
            // A confirmed source awaiting MT also looks pending on the HUD. Only an
            // actual ASR partial can be withdrawn by an empty final.
            if stt.is_final && self.remove_partial(session_id, &stt.sentence_id) {
                let utterance_id = format!("cas_{session_id}_{}", stt.sentence_id);
                if self.subtitles.remove_pending(&utterance_id) {
                    self.emit_subtitles();
                }
            }
            return;
        }
        let utterance_id = format!("cas_{session_id}_{}", stt.sentence_id);
        // A superseded finishing session may either finalize its existing visible partial,
        // or deliver a final short utterance when it has no unfinalized partial blocking it
        // (including a short trailing 2nd sentence after an earlier finalized sentence).
        // Unknown extra sentences while a partial is still pending remain ignored so late
        // server noise cannot reorder newer subtitles.
        if session_id != self.next_session_id {
            let has_pending_partial = self.partials.contains_key(&session_id);
            let finishing_existing_partial = self.subtitles.is_pending(&utterance_id)
                && self.partials.get(&session_id).is_some_and(|list| {
                    list.iter()
                        .any(|partial| partial.sentence_id == stt.sentence_id)
                });
            let trailing_final_short_utterance = stt.is_final
                && !has_pending_partial
                && !self
                    .subtitles
                    .entries()
                    .iter()
                    .any(|e| e.utterance_id == utterance_id);
            if !finishing_existing_partial && !trailing_final_short_utterance {
                return;
            }
            if !stt.is_final {
                // Keep the fallback for providers that omit a final, without
                // publishing stale intermediate text over newer subtitles.
                self.upsert_partial(session_id, stt);
                return;
            }
        }
        self.emitted_cascade_sessions.insert(session_id);
        let skip = self.skip_mt(&text);
        self.subtitles.upsert(
            TranslateEvent {
                utterance_id: utterance_id.clone(),
                speaker_id: "S1".into(),
                source_lang: detect_rough_source_lang(&text).into(),
                original_text: text.clone(),
                translated_text: String::new(),
                is_final: stt.is_final && skip,
            },
            self.translate_cfg.skip_chinese_translation,
            &self.translate_cfg.target_language,
        );
        self.emit_subtitles();
        if stt.is_final {
            self.remove_partial(session_id, &stt.sentence_id);
            self.finalize_source(utterance_id, text, skip);
        } else {
            // Keep this outside the active audio stream: partials may arrive before
            // or after SpeechEnd, while another ASR task is already transcribing.
            self.upsert_partial(session_id, stt);
        }
    }

    pub(super) fn finish_failed_cascade_partial(&mut self, session_id: u64) {
        self.emitted_cascade_sessions.remove(&session_id);
        let Some(list) = self.partials.remove(&session_id) else {
            return;
        };
        let mut changed = false;
        for stt in list {
            let utterance_id = format!("cas_{session_id}_{}", stt.sentence_id);
            if self
                .subtitles
                .apply_translation_fill(&utterance_id, String::new(), true)
            {
                changed = true;
            }
        }
        if changed {
            self.emit_subtitles();
        }
    }

    pub(super) fn promote_partial(&mut self, session_id: u64) {
        let Some(list) = self.partials.get(&session_id).cloned() else {
            return;
        };
        for mut stt in list {
            let utterance_id = format!("cas_{session_id}_{}", stt.sentence_id);
            if !self.subtitles.is_pending(&utterance_id) {
                self.remove_partial(session_id, &stt.sentence_id);
                continue;
            }
            stt.is_final = true;
            self.on_transcript(session_id, stt);
        }
    }

    fn skip_mt(&self, text: &str) -> bool {
        self.translate_cfg.skip_chinese_translation
            && self
                .translate_cfg
                .target_language
                .eq_ignore_ascii_case("zh")
            && looks_like_mandarin_chinese(text)
    }

    fn finalize_source(&mut self, utterance_id: String, text: String, skip: bool) {
        if !skip {
            self.spawn_cascade_translation(self.generation, utterance_id, text.clone());
        }
        self.recent_source_context.push_back(text);
        if self.recent_source_context.len() > 2 {
            self.recent_source_context.pop_front();
        }
    }

    fn spawn_cascade_translation(
        &mut self,
        generation: u64,
        utterance_id: String,
        source_text: String,
    ) {
        let Some(translator) = self.cascade_translator.as_ref().map(Arc::clone) else {
            self.subtitles
                .apply_translation_fill(&utterance_id, String::new(), true);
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
                .translate_streaming(&source_text, &context, cancel_rx, &mut move |acc| {
                    let _ = delta_tx.send(CascadeTranslationMsg::Delta {
                        generation,
                        utterance_id: delta_utt.clone(),
                        translated_text: acc.to_string(),
                    });
                })
                .await;

            match res {
                Ok(done) => {
                    let _ = mt_tx.send(CascadeTranslationMsg::Done {
                        generation,
                        utterance_id,
                        translated_text: done.translated_text,
                        usage: done.usage,
                        model,
                    });
                }
                Err(SpeechError::Cancelled) => {}
                Err(err) => {
                    let _ = mt_tx.send(CascadeTranslationMsg::Error {
                        generation,
                        utterance_id,
                        err,
                    });
                }
            }
        });
    }

    pub(super) fn handle_cascade_mt_msg(&mut self, msg: CascadeTranslationMsg) {
        match msg {
            CascadeTranslationMsg::Delta {
                generation,
                utterance_id,
                translated_text,
            } => {
                if generation != self.generation {
                    return;
                }
                if self
                    .subtitles
                    .apply_translation_fill(&utterance_id, translated_text, false)
                {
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
                    self.emit_usage(self.usage_store.record_tokens(
                        usage.input_tokens,
                        usage.output_tokens,
                        &model,
                    ));
                }
                if generation != self.generation {
                    return;
                }
                if self
                    .subtitles
                    .apply_translation_fill(&utterance_id, translated_text, true)
                {
                    self.emit_subtitles();
                }
                self.in_flight_mt_cancels.retain(|tx| !tx.is_closed());
            }
            CascadeTranslationMsg::Error {
                generation,
                utterance_id,
                err,
            } => {
                if generation != self.generation {
                    return;
                }
                warn!(%err, %utterance_id, "Cascade text translation failed");
                self.in_flight_mt_cancels.retain(|tx| !tx.is_closed());
                // Keep the original text visible and finalize the entry instead of leaving "译文中…" forever
                if self
                    .subtitles
                    .apply_translation_fill(&utterance_id, String::new(), true)
                {
                    self.emit_subtitles();
                }
                if err.is_fatal() {
                    // Immediately abort running ASR and any remaining in-flight MT tasks so a
                    // fatal MT error (e.g. invalid API key / exhausted balance) cannot keep
                    // billing ASR while repeating dead MT requests.
                    self.finishing_fatal_session = None;
                    self.fatal_error_latched = true;
                    self.speech_open = false;
                    self.reconnect_deadline = None;
                    if let Some(sess) = self.active_cascade_asr.take() {
                        let _ = sess.cancel_tx.send(true);
                    }
                    for (_, cancel_tx) in self.finishing.drain() {
                        let _ = cancel_tx.send(true);
                    }
                    for cancel_tx in self.in_flight_mt_cancels.drain(..) {
                        let _ = cancel_tx.send(true);
                    }
                    self.partials.clear();
                    self.emitted_cascade_sessions.clear();
                    if self.subtitles.finish_pending() {
                        self.emit_subtitles();
                    }
                    self.emit_status_with_detail(
                        err.hud_status_text(),
                        3,
                        format!("文本翻译失败：{}", err.hud_error_detail()),
                    );
                }
            }
        }
    }
}
