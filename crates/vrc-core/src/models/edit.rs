//! Validated catalog edits. IDs, built-in flags, descriptions and scenario references
//! are maintained by the registry rather than supplied by model editors.

use std::collections::HashSet;

use super::*;

/// Rejected model or provider operation. Errors contain no credentials.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModelEditError {
    /// The provider no longer exists.
    #[error("provider not found")]
    ProviderNotFound,
    /// The model no longer exists under this provider.
    #[error("model not found")]
    ModelNotFound,
    /// The pinned provider cannot be removed or created a second time.
    #[error("protected built-in provider")]
    BuiltinProviderProtected,
    /// Recommended catalog entries are read-only.
    #[error("protected built-in model")]
    BuiltinModelProtected,
    /// The wire name is blank after trimming.
    #[error("empty model name")]
    EmptyModelName,
    /// Quickstart requires a nonblank credential.
    #[error("empty API key")]
    EmptyApiKey,
    /// Another entry already uses this wire name and capability in the same provider.
    #[error("duplicate {capability:?} model: {model_name}")]
    DuplicateModel {
        /// Capability derived from the protocol.
        capability: ModelCapability,
        /// Requested wire name after trimming.
        model_name: String,
    },
    /// The selected model cannot serve this scenario.
    #[error("expected {expected:?}, got {actual:?}")]
    CapabilityMismatch {
        /// Required by the scenario.
        expected: ModelCapability,
        /// Provided by the model.
        actual: ModelCapability,
    },
    /// Malformed or unresolvable composite reference.
    #[error("invalid model reference")]
    InvalidModelRef,
}

/// User-editable model fields. The protocol determines capability, even on rename.
pub struct ModelEdit {
    /// Nonblank wire model name.
    pub model_name: String,
    /// Optional display label (blank uses the wire name).
    pub display_name: String,
    /// Optional short description shown beneath the model name in lists (blank hides/falls back).
    pub description: String,
    /// Transport and capability to use for this model.
    pub protocol: ModelProtocol,
    /// Optional explicit endpoint (blank inherits provider defaults).
    pub endpoint_override: String,
    /// Request low-latency operation on supported chat protocols.
    pub disable_thinking: bool,
}

/// Connection fields only; switching or testing credentials never replaces the model list.
#[derive(Clone)]
pub struct ProviderEdit {
    /// A blank name retains the previous label.
    pub name: String,
    /// Disabled providers retain all scenario bindings.
    pub enabled: bool,
    /// Ignored for the pinned provider.
    pub base_url: String,
    /// May be blank during setup.
    pub api_key: String,
}

impl ProviderEdit {
    fn name_and_url<'a>(&'a self, provider: &'a ProviderConfig) -> (&'a str, &'a str) {
        if provider.is_bailian() {
            let url = if provider.base_url.trim().is_empty() {
                BAILIAN_COMPAT_BASE_URL
            } else {
                &provider.base_url
            };
            (&provider.name, url)
        } else if provider.is_local() {
            let url = if provider.base_url.trim().is_empty() {
                crate::local_models::DEFAULT_LOCAL_BASE_URL
            } else {
                &provider.base_url
            };
            (&provider.name, url)
        } else {
            let name = if self.name.trim().is_empty() {
                &provider.name
            } else {
                self.name.trim()
            };
            (name, self.base_url.trim())
        }
    }

    /// Apply the same normalization to a temporary probe snapshot and a saved provider.
    /// Pinned names and existing Bailian endpoints (including migrated URLs) are preserved.
    pub fn apply_to(&self, provider: &mut ProviderConfig) {
        let (name, url) = self.name_and_url(provider);
        (provider.name, provider.base_url) = (name.to_owned(), url.to_owned());
        provider.enabled = self.enabled;
        provider.api_key = self.api_key.trim().into();
    }

    /// Whether saving this draft would change the connection after normalization.
    pub fn changes(&self, provider: &ProviderConfig) -> bool {
        let (name, url) = self.name_and_url(provider);
        self.enabled != provider.enabled
            || name != provider.name
            || url != provider.base_url
            || self.api_key.trim() != provider.api_key
    }
}

/// There are more candidates than occupied IDs, even when all historic fallback IDs exist.
pub(super) fn unique_id(base: &str, first: usize, ids: &HashSet<&str>) -> String {
    (first..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| !ids.contains(id.as_str()))
        .expect("a finite catalog has a free suffix")
}

impl ModelEdit {
    fn validate(
        &self,
        provider: &ProviderConfig,
        exclude: Option<&str>,
    ) -> Result<(), ModelEditError> {
        let name = self.model_name.trim();
        if name.is_empty() {
            return Err(ModelEditError::EmptyModelName);
        }
        let capability = self.protocol.capability();
        if provider.models.iter().any(|m| {
            Some(m.id.as_str()) != exclude
                && m.capability == capability
                && m.model_name.trim().eq_ignore_ascii_case(name)
        }) {
            return Err(ModelEditError::DuplicateModel {
                capability,
                model_name: name.into(),
            });
        }
        Ok(())
    }

    fn apply(self, model: &mut ModelConfig) {
        model.model_name = self.model_name.trim().into();
        model.display_name = self.display_name.trim().into();
        model.description = self.description.trim().into();
        model.protocol = self.protocol;
        model.capability = self.protocol.capability();
        model.endpoint_override = self.endpoint_override.trim().into();
        model.disable_thinking = self.disable_thinking;
    }
}

impl ModelRegistry {
    fn editable_provider(&mut self, id: &str) -> Result<&mut ProviderConfig, ModelEditError> {
        self.provider_mut(id)
            .ok_or(ModelEditError::ProviderNotFound)
    }

    /// Append a provider seeded from its preset, returning its unique ID. Bailian is a singleton.
    pub fn add_provider(&mut self, preset: ProviderPreset) -> Result<String, ModelEditError> {
        if matches!(preset, ProviderPreset::Bailian | ProviderPreset::Local) {
            return Err(ModelEditError::BuiltinProviderProtected);
        }
        let id = self.next_provider_id(preset.as_id());
        self.providers
            .push(ProviderConfig::new_from_preset(id.clone(), preset, None));
        Ok(id)
    }

    /// Update an existing provider's connection without replacing its models or bindings.
    pub fn update_provider(&mut self, id: &str, edit: &ProviderEdit) -> Result<(), ModelEditError> {
        edit.apply_to(self.editable_provider(id)?);
        Ok(())
    }

    /// Delete a third-party provider and clear invalid bindings. Reject unknown or pinned IDs.
    pub fn remove_provider(&mut self, id: &str) -> Result<(), ModelEditError> {
        let index = self
            .providers
            .iter()
            .position(|p| p.id == id)
            .ok_or(ModelEditError::ProviderNotFound)?;
        if self.providers[index].is_bailian() || self.providers[index].is_local() {
            return Err(ModelEditError::BuiltinProviderProtected);
        }
        self.providers.remove(index);
        self.prune_dangling_refs();
        Ok(())
    }

    /// Create a custom model with a stable local ID. Reject missing providers, blank names
    /// and ASCII-case-insensitive duplicates within the same capability and provider.
    pub fn add_model(
        &mut self,
        provider_id: &str,
        edit: ModelEdit,
    ) -> Result<String, ModelEditError> {
        let provider = self.editable_provider(provider_id)?;
        edit.validate(provider, None)?;
        let base = edit.model_name.trim();
        let ids = provider
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<HashSet<_>>();
        let id = if ids.contains(base) {
            unique_id(base, 2, &ids)
        } else {
            base.to_owned()
        };
        let mut model = ModelConfig {
            id: id.clone(),
            ..Default::default()
        };
        edit.apply(&mut model);
        provider.models.push(model);
        Ok(id)
    }

    /// Edit an existing custom model without changing its ID. Check duplicates excluding
    /// the model itself, and detach incompatible consumers if its capability changes.
    pub fn update_model(
        &mut self,
        provider_id: &str,
        id: &str,
        edit: ModelEdit,
    ) -> Result<(), ModelEditError> {
        let provider = self.editable_provider(provider_id)?;
        let index = provider.custom_model_index(id)?;
        edit.validate(provider, Some(id))?;
        let model = &mut provider.models[index];
        let previous = model.capability;
        edit.apply(model);
        if previous != model.capability {
            self.prune_dangling_refs();
        }
        Ok(())
    }

    /// Delete a custom entry and detach its consumers. Unknown or built-in entries are rejected.
    pub fn remove_model(&mut self, provider_id: &str, id: &str) -> Result<(), ModelEditError> {
        let provider = self.editable_provider(provider_id)?;
        let index = provider.custom_model_index(id)?;
        provider.models.remove(index);
        self.prune_dangling_refs();
        Ok(())
    }
}

impl ProviderConfig {
    fn custom_model_index(&self, id: &str) -> Result<usize, ModelEditError> {
        let index = self
            .models
            .iter()
            .position(|m| m.id == id)
            .ok_or(ModelEditError::ModelNotFound)?;
        if self.models[index].builtin {
            return Err(ModelEditError::BuiltinModelProtected);
        }
        Ok(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(name: &str, protocol: ModelProtocol) -> ModelEdit {
        ModelEdit {
            model_name: name.into(),
            display_name: " 示例 ".into(),
            description: " 自定义介绍 ".into(),
            protocol,
            endpoint_override: " https://example.com/v1 ".into(),
            disable_thinking: true,
        }
    }

    #[test]
    fn invalid_edits_and_builtin_protection_are_non_destructive() {
        let mut registry = ModelRegistry::default();
        let before = registry.clone();
        let id = before.active_speak_asr().unwrap().model_id;
        let provider = BAILIAN_PROVIDER_ID;
        assert_eq!(
            registry.add_provider(ProviderPreset::Bailian),
            Err(ModelEditError::BuiltinProviderProtected)
        );
        assert_eq!(
            registry.remove_provider(provider),
            Err(ModelEditError::BuiltinProviderProtected)
        );
        assert_eq!(
            registry.remove_model(provider, &id),
            Err(ModelEditError::BuiltinModelProtected)
        );
        let custom = || edit("other", ModelProtocol::OpenAiChat);
        assert_eq!(
            registry.update_model(provider, &id, custom()),
            Err(ModelEditError::BuiltinModelProtected)
        );
        assert_eq!(
            registry.update_model(provider, "missing", custom()),
            Err(ModelEditError::ModelNotFound)
        );
        assert_eq!(
            registry.add_model("missing", custom()),
            Err(ModelEditError::ProviderNotFound)
        );
        assert_eq!(
            registry.add_model(provider, edit("  \n", ModelProtocol::OpenAiChat)),
            Err(ModelEditError::EmptyModelName)
        );
        assert_eq!(registry, before);
    }

    #[test]
    fn names_are_unique_per_capability_and_provider_but_ids_survive_renames() {
        let mut registry = ModelRegistry::default();
        let p = registry.add_provider(ProviderPreset::Custom).unwrap();
        let other = registry.add_provider(ProviderPreset::Custom).unwrap();
        let chat = |name| edit(name, ModelProtocol::OpenAiChat);
        let asr = |name| edit(name, ModelProtocol::OpenAiAudioHttp);
        let id = registry.add_model(&p, chat(" 名称-X ")).unwrap();
        assert_eq!(id, "名称-X");
        let model = &registry.provider(&p).unwrap().models[0];
        assert_eq!(model.display_name, "示例");
        assert_eq!(model.endpoint_override, "https://example.com/v1");
        assert!(matches!(
            registry.add_model(&p, chat(" 名称-x")),
            Err(ModelEditError::DuplicateModel { .. })
        ));
        assert_eq!(registry.add_model(&other, chat(&id)).unwrap(), id);
        let asr_id = registry.add_model(&p, asr(&id)).unwrap();
        assert_ne!(id, asr_id);
        let reference = make_model_ref(&p, &id);
        let slot = ModelSlot::SpeakTranslate;
        registry.select_model(slot, Some(&reference)).unwrap();
        registry.update_model(&p, &id, chat("名称-X")).unwrap();
        assert!(matches!(
            registry.update_model(&p, &id, asr(&id)),
            Err(ModelEditError::DuplicateModel { .. })
        ));
        assert_eq!(registry.resolve_slot(slot).unwrap().model_name, id);
        registry.update_model(&p, &id, chat("renamed")).unwrap();
        assert_eq!(registry.resolve_slot(slot).unwrap().model_name, "renamed");
        assert_eq!(registry.selected_ref(slot), Some(reference.as_str()));
        registry.update_model(&p, &id, asr("renamed")).unwrap();
        assert_eq!(registry.selected_ref(slot), None);
        registry
            .select_model(ModelSlot::SpeakAsr, Some(&reference))
            .unwrap();
        registry.remove_model(&p, &id).unwrap();
        assert!(registry.speak_asr_ref.is_none());
        assert!(registry.active_translate_cascade_asr().is_some());
    }

    #[test]
    fn id_generation_does_not_collide_with_the_old_fallback() {
        let mut registry = ModelRegistry::default();
        let id = registry.add_provider(ProviderPreset::Custom).unwrap();
        let models = &mut registry.provider_mut(&id).unwrap().models;
        for name in ["x".to_owned(), "x-custom".to_owned()]
            .into_iter()
            .chain((2..1000).map(|i| format!("x-{i}")))
        {
            models.push(ModelConfig {
                id: name.clone(),
                model_name: name,
                ..Default::default()
            });
        }
        let next = registry
            .add_model(&id, edit("x", ModelProtocol::DeepgramAsrWs))
            .unwrap();
        assert_eq!(next, "x-1000");
    }

    #[test]
    fn normalized_connections_preserve_pinned_fields_and_disabled_bindings() {
        let mut registry = ModelRegistry::default();
        let id = registry.add_provider(ProviderPreset::Groq).unwrap();
        let reference = make_model_ref(&id, "whisper-large-v3-turbo");
        registry
            .select_model(ModelSlot::SpeakAsr, Some(&reference))
            .unwrap();
        let draft = ProviderEdit {
            name: " ".into(),
            base_url: " https://relay.example ".into(),
            api_key: "  key ".into(),
            enabled: false,
        };
        registry.update_provider(&id, &draft).unwrap();
        let provider = registry.provider(&id).unwrap();
        assert_eq!(provider.name, "Groq");
        assert_eq!(provider.base_url, "https://relay.example");
        assert_eq!(provider.api_key, "key");
        assert!(!draft.changes(provider));
        assert!(!registry.active_speak_asr().unwrap().provider_enabled);
        let pinned = registry.bailian_mut().unwrap();
        pinned.base_url = "https://migrated.example".into();
        let pinned_name = pinned.name.clone();
        ProviderEdit {
            name: "replace".into(),
            ..draft
        }
        .apply_to(pinned);
        assert_eq!(pinned.name, pinned_name);
        assert_eq!(pinned.base_url, "https://migrated.example");
        registry.remove_provider(&id).unwrap();
        assert!(registry.speak_asr_ref.is_none());
    }
}
