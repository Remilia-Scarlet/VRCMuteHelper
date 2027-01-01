//! Plan B cascade translation driver: streaming ASR finalization + parallel text translation tasks.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use tracing::warn;
use vrc_speech::{
    SpeechError, SttAudioInput, SttEvent, SttTokenUsage, TextTranslationProvider, TranslateEvent,
    detect_rough_source_lang, looks_like_mandarin_chinese,
};

use super::{TranslateSessionManager, provider::Stream};

/// Partials outlive SpeechEnd. Keep them separate from the active stream until its terminal event.
pub(super) struct CascadeState {
    pub(super) active: Option<Stream<SttAudioInput>>,
    pub(super) partials: HashMap<u64, Vec<SttEvent>>,
    pub(super) context: VecDeque<String>,
    pub(super) cancels: Vec<watch::Sender<bool>>,
    tx: mpsc::UnboundedSender<CascadeTranslationMsg>,
    pub(super) results: mpsc::UnboundedReceiver<CascadeTranslationMsg>,
}

impl CascadeState {
    pub(super) fn new() -> Self {
        let (tx, results) = mpsc::unbounded_channel();
        Self {
            active: None,
            partials: HashMap::new(),
            context: VecDeque::with_capacity(2),
            cancels: Vec::new(),
            tx,
            results,
        }
    }

    /// Stop both stages but retain the results queue for late billing events.
    pub(super) fn cancel(&mut self) {
        if let Some(stream) = self.active.take() {
            let _ = stream.cancel_tx.send(true);
        }
        for cancel in self.cancels.drain(..) {
            let _ = cancel.send(true);
        }
        self.partials.clear();
        self.context.clear();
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
}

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
        if let Some(sess) = &self.cascade.active {
            if sess.connected_since.is_some() {
                self.emit_status("识别中", 1);
            }
            return;
        }
        let provider = Arc::clone(&self.providers.asr);
        let model = self.providers.asr_label.clone();
        self.cascade.active = Some(Stream::spawn(
            self,
            model,
            move |audio, events, cancel| async move {
                provider.run_session(audio, events, cancel).await
            },
        ));
    }

    pub(super) fn on_cascade_speech_end(&mut self) {
        if let Some(mut sess) = self.cascade.active.take() {
            sess.audio_tx.flush_pcm(SttAudioInput::PcmBytes);
            sess.finish(self, SttAudioInput::Finish);
        }
        if !self.retry.is_fatal() {
            self.emit_idle_status();
        }
    }

    pub(super) fn on_transcript(&mut self, session_id: u64, stt: SttEvent) {
        let text = stt.text.trim().to_owned();
        if text.is_empty() {
            // A confirmed source awaiting MT also looks pending on the HUD. Only an
            // actual ASR partial can be withdrawn by an empty final.
            if stt.is_final && self.cascade.remove_partial(session_id, &stt.sentence_id) {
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
            let has_pending_partial = self.cascade.partials.contains_key(&session_id);
            let finishing_existing_partial = self.subtitles.is_pending(&utterance_id)
                && self.cascade.partials.get(&session_id).is_some_and(|list| {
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
                self.cascade.upsert_partial(session_id, stt);
                return;
            }
        }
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
        self.publish_subtitles();
        if stt.is_final {
            self.cascade.remove_partial(session_id, &stt.sentence_id);
            self.finalize_source(utterance_id, text, skip);
        } else {
            // Keep this outside the active audio stream: partials may arrive before
            // or after SpeechEnd, while another ASR task is already transcribing.
            self.cascade.upsert_partial(session_id, stt);
        }
    }

    pub(super) fn finish_failed_cascade_partial(&mut self, session_id: u64) {
        let Some(list) = self.cascade.partials.remove(&session_id) else {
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
            // Aborted ASR partials finalized on stream error must not broadcast untranslated text to OSC.
            self.subtitles.mark_all_finals_osc_dispatched();
            self.publish_subtitles();
        }
    }

    pub(super) fn promote_partial(&mut self, session_id: u64) {
        let Some(list) = self.cascade.partials.get(&session_id).cloned() else {
            return;
        };
        for mut stt in list {
            let utterance_id = format!("cas_{session_id}_{}", stt.sentence_id);
            if !self.subtitles.is_pending(&utterance_id) {
                self.cascade.remove_partial(session_id, &stt.sentence_id);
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
            if let Some(translator) = &self.providers.translator {
                self.cascade.spawn_translation(
                    Arc::clone(translator),
                    self.generation,
                    utterance_id,
                    text.clone(),
                );
            } else {
                self.subtitles
                    .apply_translation_fill(&utterance_id, String::new(), true);
                self.publish_subtitles();
            }
        }
        self.cascade.remember(text);
    }
}

impl CascadeState {
    /// Include skipped sentences, but never send the current sentence as its own context.
    fn remember(&mut self, text: String) {
        if self.context.len() == 2 {
            self.context.pop_front();
        }
        self.context.push_back(text);
    }

    fn spawn_translation(
        &mut self,
        translator: Arc<dyn TextTranslationProvider>,
        generation: u64,
        utterance_id: String,
        source_text: String,
    ) {
        let context: Vec<String> = self.context.iter().cloned().collect();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.cancels.push(cancel_tx);
        let mt_tx = self.tx.clone();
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
}

impl TranslateSessionManager {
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
                    self.publish_subtitles();
                }
                self.cascade.cancels.retain(|tx| !tx.is_closed());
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
                self.cascade.cancels.retain(|tx| !tx.is_closed());
                // Keep the original text visible and finalize the entry instead of leaving "译文中…" forever
                if self
                    .subtitles
                    .apply_translation_fill(&utterance_id, String::new(), true)
                {
                    // Failed MT (untranslated or partially streamed) must not broadcast to OSC.
                    self.subtitles.mark_all_finals_osc_dispatched();
                    self.publish_subtitles();
                }
                if err.is_fatal() {
                    // Immediately abort running ASR and any remaining in-flight MT tasks so a
                    // fatal MT error (e.g. invalid API key / exhausted balance) cannot keep
                    // billing ASR while repeating dead MT requests.
                    self.finishing_fatal_session = None;
                    self.retry.latch_fatal();
                    self.speech_open = false;
                    self.cascade.cancel();
                    self.cancel_finishing();
                    if self.subtitles.finish_pending() {
                        // Aborted partials promoted after a fatal MT error must not broadcast to OSC.
                        self.subtitles.mark_all_finals_osc_dispatched();
                        self.publish_subtitles();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_signals_in_flight_translations_and_clears_partials_and_context() {
        let mut state = CascadeState::new();
        let (tx1, rx1) = watch::channel(false);
        let (tx2, rx2) = watch::channel(false);
        state.cancels.push(tx1);
        state.cancels.push(tx2);
        state.upsert_partial(
            1,
            SttEvent {
                sentence_id: "s1".into(),
                text: "hello".into(),
                is_final: false,
            },
        );
        state.remember("prev".into());

        state.cancel();

        assert!(*rx1.borrow() && *rx2.borrow());
        assert!(state.cancels.is_empty());
        assert!(state.partials.is_empty());
        assert!(state.context.is_empty());
    }
}
