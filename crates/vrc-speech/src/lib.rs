//! Speech-to-text and live translation provider traits (implemented in Phase 3 & 4).

use serde::{Deserialize, Serialize};

/// Streaming STT event emitted for the Speak HUD.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttEvent {
    pub sentence_id: String,
    pub text: String,
    pub is_final: bool,
}

/// Streaming speaker-diarized translation event emitted for the Translate HUD.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslateEvent {
    pub utterance_id: String,
    pub speaker_id: String,
    pub source_lang: String,
    pub original_text: String,
    pub translated_text: String,
    pub is_final: bool,
}
