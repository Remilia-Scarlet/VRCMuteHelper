//! Read-only speech preview. Reserve sentence positions at confirmation, never at completion.

use super::{
    SpeakPolicy, SpeakTranscriptBuffer, SpeakTranslateTargets, SpeakUiUpdate,
    chatbox::{
        ChatboxUtterance, PreviewUtterance, aggregate_draft, compose_manual_preview_utterance,
        format_grouped_orig_only, format_grouped_translations_only, truncate_chars, visible_draft,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct UtteranceId(pub(super) u64);
#[derive(Default)]
pub(super) struct SpeechPreview {
    pub(super) transcript: SpeakTranscriptBuffer,
    pub(super) utterances: Vec<PreviewUtterance>,
    next: u64,
}

impl SpeechPreview {
    pub(super) fn clear(&mut self) {
        // A previous confirmed send may still need its reserved retry position.
        self.transcript.clear();
        self.utterances.clear();
    }

    pub(super) fn reserve(&mut self, count: usize) -> UtteranceId {
        let first = UtteranceId(self.next);
        self.next += count as u64;
        first
    }

    pub(super) fn restore(&mut self, first: UtteranceId, group: Vec<ChatboxUtterance>) {
        let index = self.utterances.partition_point(|u| u.id < first);
        self.utterances.splice(
            index..index,
            group
                .into_iter()
                .enumerate()
                .map(|(offset, item)| PreviewUtterance {
                    id: UtteranceId(first.0 + offset as u64),
                    orig: item.orig,
                    translations: item.translations,
                }),
        );
    }

    pub(super) fn commit(&mut self) -> Option<(UtteranceId, String)> {
        let text = self.transcript.take_committed_text();
        let orig = text.trim();
        if orig.is_empty() {
            return None;
        }
        let id = self.reserve(1);
        self.utterances.push(PreviewUtterance {
            id,
            orig: orig.into(),
            translations: Vec::new(),
        });
        Some((id, orig.into()))
    }

    pub(super) fn invalidate_translations(&mut self) {
        for u in &mut self.utterances {
            u.translations.clear();
        }
    }

    pub(super) fn translated(&self, targets: SpeakTranslateTargets) -> bool {
        self.utterances
            .iter()
            .all(|u| !u.ordered_translations(targets).is_empty())
    }

    pub(super) fn merge(
        &mut self,
        id: UtteranceId,
        group: &[ChatboxUtterance],
        targets: SpeakTranslateTargets,
    ) -> Option<bool> {
        let u = self.utterances.iter_mut().find(|u| u.id == id)?;
        for (code, text) in aggregate_draft(group).translations {
            if let Some((_, existing)) = u.translations.iter_mut().find(|(c, _)| *c == code) {
                *existing = text;
            } else {
                u.translations.push((code, text));
            }
        }
        Some(!u.ordered_translations(targets).is_empty())
    }

    pub(super) fn missing(
        &self,
        targets: SpeakTranslateTargets,
    ) -> Vec<(UtteranceId, String, Vec<&'static str>)> {
        self.utterances
            .iter()
            .filter_map(|u| {
                let codes = u.missing_codes(targets);
                (!codes.is_empty()).then(|| (u.id, u.orig.clone(), codes))
            })
            .collect()
    }

    pub(super) fn render(
        &self,
        policy: &SpeakPolicy,
        limit_reached: bool,
        generation: u64,
    ) -> SpeakUiUpdate {
        let translation_only = policy.translation_only();
        let (text, translation_text, original_text) = if self.utterances.is_empty() {
            let mut raw = self.transcript.full_text();
            if limit_reached && !translation_only {
                raw = truncate_chars(&raw, policy.max_chars);
            }
            (raw.clone(), String::new(), raw)
        } else {
            let (joined, agg) = compose_manual_preview_utterance(
                &self.utterances,
                &self.transcript.full_text(),
                policy.targets(),
                policy.max_chars,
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
        SpeakUiUpdate::Transcript {
            generation,
            text,
            translation_text,
            original_text,
            char_count,
        }
    }

    pub(super) fn confirmation(
        &self,
        snapshot: &str,
        policy: &SpeakPolicy,
        limit_reached: bool,
    ) -> Option<Vec<ChatboxUtterance>> {
        let tail = self.transcript.full_text();
        let only = policy.translation_only();
        if self.utterances.is_empty() {
            // In auto mode a final may have consumed the displayed partial before the click.
            if policy.auto_send && tail.trim() != snapshot && !limit_reached {
                return None;
            }
            let source = if limit_reached && truncate_chars(&tail, policy.max_chars) == snapshot {
                &tail
            } else {
                snapshot
            };
            return Some(vec![ChatboxUtterance::new(source, &[])]);
        }
        // A rendered preview may contain translations. Never translate it as source text.
        let group = visible_draft(
            &self.utterances,
            &tail,
            policy.targets(),
            policy.max_chars,
            only,
        );
        let (rendered, _) = compose_manual_preview_utterance(
            &self.utterances,
            &tail,
            policy.targets(),
            policy.max_chars,
            only,
        );
        if snapshot != rendered && snapshot != format_grouped_orig_only(&group) {
            return None;
        }
        Some(group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverse_failure_preserves_batch_order_across_clear() {
        let mut p = SpeechPreview::default();
        let a = p.reserve(2);
        p.clear();
        let b = p.reserve(1);
        p.restore(b, vec![ChatboxUtterance::new("c", &[])]);
        p.restore(
            a,
            vec![
                ChatboxUtterance::new("a", &[]),
                ChatboxUtterance::new("b", &[]),
            ],
        );
        assert_eq!(
            p.utterances
                .iter()
                .map(|u| u.orig.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert!(p.utterances.windows(2).all(|w| w[0].id < w[1].id));
    }
}
