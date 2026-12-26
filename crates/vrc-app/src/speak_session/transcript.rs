//! Per-session partial and committed sentence transcript buffer (`SpeakTranscriptBuffer`).

use vrc_speech::SttEvent;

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
            if ev.is_final {
                // An explicit empty final retracts any earlier interim partial for this session
                // so stream completion cannot later promote retracted noise.
                self.active_by_session.retain(|(sid, _)| *sid != session_id);
            }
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

    /// Discard any residual non-final partial text for `session_id` without promoting it.
    /// Returns `true` if a non-empty entry was removed.
    pub fn discard_session_active(&mut self, session_id: u64) -> bool {
        if let Some(pos) = self
            .active_by_session
            .iter()
            .position(|(sid, _)| *sid == session_id)
        {
            let (_, text) = self.active_by_session.remove(pos);
            return !text.trim().is_empty();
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
        let prev_ascii = out
            .chars()
            .last()
            .map_or(false, |c| c.is_ascii_alphanumeric());
        let next_ascii = seg
            .chars()
            .next()
            .map_or(false, |c| c.is_ascii_alphanumeric());
        if prev_ascii && next_ascii {
            out.push(' ');
        }
    }
    out.push_str(seg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_final_retracts_pending_partial_without_committing_noise() {
        let mut buf = SpeakTranscriptBuffer::default();
        buf.apply_session_event(
            1,
            SttEvent {
                sentence_id: "dg_1".into(),
                text: "噪音误识别".into(),
                is_final: false,
            },
        );
        assert_eq!(buf.full_text(), "噪音误识别");

        buf.apply_session_event(
            1,
            SttEvent {
                sentence_id: "dg_1".into(),
                text: String::new(),
                is_final: true,
            },
        );
        assert_eq!(buf.full_text(), "");
        assert!(!buf.commit_session_active(1));
        assert_eq!(buf.take_committed_text(), "");
    }
}
