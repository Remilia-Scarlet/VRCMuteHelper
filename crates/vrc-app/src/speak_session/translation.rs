//! Jobs carry their original destination. Only preview cancellation is owned here; Outbox owns confirmations.

use super::{chatbox::ChatboxUtterance, preview::UtteranceId};
use tokio::sync::{mpsc, watch};
use tracing::warn;
use vrc_core::ResolvedModel;
use vrc_speech::{
    DashScopeTextTranslator, SttTokenUsage, build_text_translator, format_hud_error_detail,
};

/// Identifies one translation request, independent of sentence IDs and STT resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct JobId(pub(super) u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetryTarget {
    /// Wait for an empty manual editor, even if auto-send was enabled after confirmation.
    Editor,
    /// First reserved position for restoring a speech group in confirmation order.
    Speech(UtteranceId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TranslationPurpose {
    ManualPreview,
    UtterancePreview(UtteranceId),
    ConfirmedSend(RetryTarget),
}

struct PendingPreview {
    id: JobId,
    purpose: TranslationPurpose,
    languages: Vec<&'static str>,
    cancel: watch::Sender<bool>,
}

pub(super) struct SpeakTranslateOutcome {
    pub(super) generation: u64,
    pub(super) job_id: JobId,
    // Keep per-sentence successes so a failed batch can retry only the missing lines.
    pub(super) group: Vec<ChatboxUtterance>,
    pub(super) usage: Vec<(String, SttTokenUsage)>,
    pub(super) purpose: TranslationPurpose,
    pub(super) last_error: Option<String>,
}

pub(super) struct TranslationJobs {
    translator: Option<DashScopeTextTranslator>,
    fingerprint: String,
    next_id: u64,
    previews: Vec<PendingPreview>,
    tx: mpsc::UnboundedSender<SpeakTranslateOutcome>,
    pub(super) results: mpsc::UnboundedReceiver<SpeakTranslateOutcome>,
    pub(super) error: Option<String>,
}

impl TranslationJobs {
    pub(super) fn new() -> Self {
        let (tx, results) = mpsc::unbounded_channel();
        Self {
            translator: None,
            fingerprint: String::new(),
            next_id: 1,
            previews: Vec::new(),
            tx,
            results,
            error: None,
        }
    }

    fn resolved_translate_fingerprint(translate: Option<&ResolvedModel>) -> String {
        translate
            .map(|m| {
                format!(
                    "{}|{}|{}|{}|{}|{}",
                    m.ref_id,
                    m.endpoint_url,
                    m.model_name,
                    m.protocol.as_id(),
                    m.disable_thinking,
                    m.is_ready
                )
            })
            .unwrap_or_default()
    }

    pub(super) fn replace_model(&mut self, model: Option<&ResolvedModel>) -> bool {
        let next = Self::resolved_translate_fingerprint(model);
        self.translator = build_text_translator(model, "en").map(|a| (*a).clone());
        let changed = self.fingerprint != next;
        self.fingerprint = next;
        changed
    }

    pub(super) fn available(&self) -> bool {
        self.translator.is_some()
    }
    pub(super) fn has_previews(&self) -> bool {
        !self.previews.is_empty()
    }

    #[cfg(test)]
    pub(super) fn set_test_translator(&mut self, translator: Option<DashScopeTextTranslator>) {
        self.translator = translator;
    }
    #[cfg(test)]
    pub(super) fn simulate_preview(
        &mut self,
        id: JobId,
        purpose: TranslationPurpose,
        cancel: watch::Sender<bool>,
    ) {
        self.previews.push(PendingPreview {
            id,
            purpose,
            languages: vec![],
            cancel,
        });
    }
    #[cfg(test)]
    pub(super) fn pending(&self) -> Vec<(JobId, Vec<&'static str>)> {
        self.previews
            .iter()
            .map(|p| (p.id, p.languages.clone()))
            .collect()
    }
    #[cfg(test)]
    pub(super) fn next_job(&self) -> JobId {
        JobId(self.next_id)
    }

    pub(super) fn allocate(&mut self) -> JobId {
        let id = JobId(self.next_id);
        self.next_id += 1;
        id
    }

    pub(super) fn cancel_previews(&mut self) -> bool {
        let pending = self.has_previews();
        for job in self.previews.drain(..) {
            let _ = job.cancel.send(true);
        }
        pending
    }

    /// Only a live registration may apply a result, even within the same STT generation.
    pub(super) fn complete_preview(&mut self, id: JobId) -> bool {
        let Some(index) = self.previews.iter().position(|job| job.id == id) else {
            return false;
        };
        self.previews.swap_remove(index);
        true
    }

    /// Transfer the cancellation handle to Outbox for confirmations only. If no translator
    /// is available, return the complete group for fallback or retry without spawning work.
    pub(super) fn spawn(
        &mut self,
        job_id: JobId,
        generation: u64,
        purpose: TranslationPurpose,
        group: Vec<ChatboxUtterance>,
        mut lang_codes: Vec<&'static str>,
    ) -> Result<Option<watch::Sender<bool>>, Vec<ChatboxUtterance>> {
        // Only live requests for the same sentence cover missing languages. Confirmations
        // must never depend on a preview that a later edit can cancel.
        if matches!(purpose, TranslationPurpose::UtterancePreview(_)) {
            lang_codes.retain(|code| {
                !self
                    .previews
                    .iter()
                    .any(|p| p.purpose == purpose && p.languages.contains(code))
            });
            if lang_codes.is_empty() {
                return Ok(None);
            }
        }
        let Some(translator) = self.translator.clone().filter(|_| !lang_codes.is_empty()) else {
            return Err(group);
        };
        let (cancel, cancel_rx) = watch::channel(false);
        let confirmation = if matches!(purpose, TranslationPurpose::ConfirmedSend(_)) {
            Some(cancel)
        } else {
            self.previews.push(PendingPreview {
                id: job_id,
                purpose,
                languages: lang_codes.clone(),
                cancel,
            });
            None
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let outcome = translate_batch(
                translator, job_id, generation, purpose, group, lang_codes, cancel_rx,
            )
            .await;
            let _ = tx.send(outcome);
        });
        Ok(confirmation)
    }
}

/// Run sentences in order, filling each sentence's missing languages concurrently.
async fn translate_batch(
    translator: DashScopeTextTranslator,
    job_id: JobId,
    generation: u64,
    purpose: TranslationPurpose,
    mut group: Vec<ChatboxUtterance>,
    lang_codes: Vec<&'static str>,
    cancel_rx: watch::Receiver<bool>,
) -> SpeakTranslateOutcome {
    let model_name = translator.model().to_string();
    let mut usage_list: Vec<(String, SttTokenUsage)> = Vec::new();
    let mut last_error: Option<String> = None;
    // Preserve cached translations and sentence order. Translate only target
    // languages missing on each sentence so newly enabled languages are filled
    // without wasting tokens re-translating already cached ones.
    for item in group.iter_mut() {
        let missing: Vec<&'static str> = lang_codes
            .iter()
            .copied()
            .filter(|code| {
                !item
                    .translations
                    .iter()
                    .any(|(c, t)| c == code && !t.trim().is_empty())
            })
            .collect();
        if missing.is_empty() {
            continue;
        }
        let had_translations = !item.translations.is_empty();
        let mut join_set = tokio::task::JoinSet::new();
        for code in missing {
            let tr = translator.clone();
            let src = item.orig.clone();
            let cancel = cancel_rx.clone();
            join_set.spawn(async move {
                let res = tr
                    .translate_streaming_to(code, &src, &[], cancel, |_| {})
                    .await;
                (code, res)
            });
        }
        let mut added = false;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((code, Ok(res))) => {
                    if !res.usage.is_empty() {
                        usage_list.push((model_name.clone(), res.usage));
                    }
                    if !res.translated_text.trim().is_empty() {
                        item.translations.push((code, res.translated_text));
                        added = true;
                    }
                }
                Ok((_, Err(vrc_speech::SpeechError::Cancelled))) => {}
                Ok((code, Err(err))) => {
                    warn!(?job_id, code, %err, "Speak translation failed for target language");
                    last_error = Some(err.hud_error_detail());
                }
                Err(err) => {
                    warn!(?job_id, %err, "Speak translation task panicked/cancelled");
                    last_error = Some(format_hud_error_detail(&format!("翻译任务异常：{err}")));
                }
            }
        }
        if (!had_translations && !added) || *cancel_rx.borrow() {
            break;
        }
    }

    SpeakTranslateOutcome {
        generation,
        job_id,
        group,
        usage: usage_list,
        purpose,
        last_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_job_cannot_claim_a_new_preview_in_the_same_generation() {
        let mut jobs = TranslationJobs::new();
        let first = jobs.allocate();
        let (tx, rx) = watch::channel(false);
        jobs.simulate_preview(first, TranslationPurpose::ManualPreview, tx);
        jobs.cancel_previews();
        assert!(*rx.borrow());
        let next = jobs.allocate();
        jobs.simulate_preview(
            next,
            TranslationPurpose::ManualPreview,
            watch::channel(false).0,
        );
        assert!(!jobs.complete_preview(first));
        assert!(jobs.complete_preview(next));
        assert!(!jobs.complete_preview(next));
    }
}
