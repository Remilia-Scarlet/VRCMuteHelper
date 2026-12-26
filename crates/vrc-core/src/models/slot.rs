//! Typed access to the five existing serialized scenario references.
use super::*;

/// A consumer of a model. The on-disk representation remains five optional reference fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelSlot {
    /// Microphone transcription.
    SpeakAsr,
    /// Outgoing message translation.
    SpeakTranslate,
    /// Simultaneous translation of incoming speech.
    TranslateLive,
    /// Transcription stage of incoming speech.
    TranslateCascadeAsr,
    /// Optional text translation of incoming transcripts.
    TranslateCascadeMt,
}

impl ModelSlot {
    /// All bindings, including those in the currently inactive Translate mode.
    pub const ALL: [Self; 5] = [
        Self::SpeakAsr,
        Self::SpeakTranslate,
        Self::TranslateLive,
        Self::TranslateCascadeAsr,
        Self::TranslateCascadeMt,
    ];

    /// Capability required for a nonempty binding.
    pub fn capability(self) -> ModelCapability {
        match self {
            Self::SpeakAsr | Self::TranslateCascadeAsr => ModelCapability::Asr,
            Self::SpeakTranslate | Self::TranslateCascadeMt => ModelCapability::Translate,
            Self::TranslateLive => ModelCapability::LiveTranslate,
        }
    }
}

impl ModelRegistry {
    /// Return the stored reference even if its provider is disabled or missing.
    pub fn selected_ref(&self, slot: ModelSlot) -> Option<&str> {
        match slot {
            ModelSlot::SpeakAsr => &self.speak_asr_ref,
            ModelSlot::SpeakTranslate => &self.speak_translate_ref,
            ModelSlot::TranslateLive => &self.translate_live_ref,
            ModelSlot::TranslateCascadeAsr => &self.translate_cascade_asr_ref,
            ModelSlot::TranslateCascadeMt => &self.translate_cascade_translate_ref,
        }
        .as_deref()
    }

    fn set_ref(&mut self, slot: ModelSlot, value: Option<String>) {
        match slot {
            ModelSlot::SpeakAsr => self.speak_asr_ref = value,
            ModelSlot::SpeakTranslate => self.speak_translate_ref = value,
            ModelSlot::TranslateLive => self.translate_live_ref = value,
            ModelSlot::TranslateCascadeAsr => self.translate_cascade_asr_ref = value,
            ModelSlot::TranslateCascadeMt => self.translate_cascade_translate_ref = value,
        }
    }

    /// Resolve only the selected model, returning `None` for missing or incompatible bindings.
    pub fn resolve_slot(&self, slot: ModelSlot) -> Option<ResolvedModel> {
        self.resolve_for(self.selected_ref(slot), slot.capability())
    }

    /// Select an existing compatible reference, or clear it with `None`/blank input.
    /// Returns whether the selection changed. Invalid input preserves the previous binding;
    /// disabled providers and providers without credentials may still be selected.
    pub fn select_model(
        &mut self,
        slot: ModelSlot,
        reference: Option<&str>,
    ) -> Result<bool, ModelEditError> {
        let reference = reference.map(str::trim).filter(|s| !s.is_empty());
        if let Some(value) = reference {
            let model = self.resolve(value).ok_or(ModelEditError::InvalidModelRef)?;
            if model.capability != slot.capability() {
                return Err(ModelEditError::CapabilityMismatch {
                    expected: slot.capability(),
                    actual: model.capability,
                });
            }
        }
        if self.selected_ref(slot) == reference {
            return Ok(false);
        }
        self.set_ref(slot, reference.map(str::to_owned));
        Ok(true)
    }

    /// Clear deleted or incompatible references without selecting a fallback provider.
    pub fn prune_dangling_refs(&mut self) {
        for slot in ModelSlot::ALL {
            if self.resolve_slot(slot).is_none() {
                self.set_ref(slot, None);
            }
        }
    }

    /// Enable the pinned provider and fill only unready slots with recommended bindings.
    /// Reject a blank key before attempting any catalog repair.
    pub fn enable_bailian_quickstart(&mut self, key: &str) -> Result<(), ModelEditError> {
        let key = key.trim();
        if key.is_empty() {
            return Err(ModelEditError::EmptyApiKey);
        }
        self.ensure_invariants();
        let provider = &mut self.providers[0];
        provider.api_key = key.to_owned();
        provider.enabled = true;
        let defaults = Self::default();
        for slot in ModelSlot::ALL {
            if !self.resolve_slot(slot).is_some_and(|m| m.is_ready) {
                self.set_ref(slot, defaults.selected_ref(slot).map(str::to_owned));
            }
        }
        Ok(())
    }

    /// Resolve the explicitly selected Speak ASR model (`None` if unset or deleted).
    ///
    /// Never silently falls back to another provider or model so users retain full control over
    /// which provider is invoked and billed.
    pub fn active_speak_asr(&self) -> Option<ResolvedModel> {
        self.resolve_slot(ModelSlot::SpeakAsr)
    }

    /// Resolve the active Speak text translation model (`None` if explicitly unset or not found).
    pub fn active_speak_translate(&self) -> Option<ResolvedModel> {
        self.resolve_slot(ModelSlot::SpeakTranslate)
    }

    /// Resolve the active Translate Live simultaneous translation model.
    pub fn active_translate_live(&self) -> Option<ResolvedModel> {
        self.resolve_slot(ModelSlot::TranslateLive)
    }

    /// Resolve the explicitly selected Translate Cascade ASR model (`None` if unset or deleted).
    pub fn active_translate_cascade_asr(&self) -> Option<ResolvedModel> {
        self.resolve_slot(ModelSlot::TranslateCascadeAsr)
    }

    /// Resolve the active Translate Cascade text translation model.
    pub fn active_translate_cascade_translate(&self) -> Option<ResolvedModel> {
        self.resolve_slot(ModelSlot::TranslateCascadeMt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_or_repeated_choices_leave_the_binding_untouched() {
        let mut registry = ModelRegistry::default();
        let before = registry.clone();
        let slot = ModelSlot::TranslateCascadeMt;
        assert!(
            !registry
                .select_model(slot, before.selected_ref(slot))
                .unwrap()
        );
        for invalid in ["bad", "bailian::missing"] {
            assert_eq!(
                registry.select_model(slot, Some(invalid)),
                Err(ModelEditError::InvalidModelRef)
            );
        }
        assert!(matches!(
            registry.select_model(slot, before.speak_asr_ref.as_deref()),
            Err(ModelEditError::CapabilityMismatch { .. })
        ));
        assert_eq!(registry, before);
        assert!(registry.select_model(slot, Some(" ")).unwrap());
        assert!(!registry.select_model(slot, None).unwrap());
        assert!(registry.active_translate_cascade_translate().is_none());
        assert!(registry.active_speak_translate().is_some());
    }

    #[test]
    fn quickstart_repairs_unavailable_slots_without_replacing_a_ready_relay() {
        let mut registry = ModelRegistry::default();
        let relay = registry.add_provider(ProviderPreset::DeepSeek).unwrap();
        registry.provider_mut(&relay).unwrap().api_key = "relay-key".into();
        let reference = make_model_ref(&relay, "deepseek-flash");
        registry
            .select_model(ModelSlot::SpeakTranslate, Some(&reference))
            .unwrap();
        registry
            .select_model(ModelSlot::TranslateLive, None)
            .unwrap();
        registry.bailian_mut().unwrap().enabled = false;
        let before = registry.clone();
        assert_eq!(
            registry.enable_bailian_quickstart(" "),
            Err(ModelEditError::EmptyApiKey)
        );
        assert_eq!(registry, before);
        registry.enable_bailian_quickstart(" key ").unwrap();
        assert_eq!(registry.bailian().unwrap().api_key, "key");
        assert_eq!(
            registry.speak_translate_ref.as_deref(),
            Some(reference.as_str())
        );
        for slot in ModelSlot::ALL {
            assert!(registry.resolve_slot(slot).unwrap().is_ready);
        }
    }
}
