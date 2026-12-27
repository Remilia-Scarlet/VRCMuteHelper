//! Keep raw, possibly incomplete input across provider switches. Only submission normalizes it.
use std::collections::HashMap;
use vrc_core::{AppConfig, ModelRegistry, ProviderConfig, ProviderEdit};
use vrc_render::SettingsWindow;

/// Unsaved inline model editor state staged in memory while switching between providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelEditorDraft {
    pub(super) is_new: bool,
    pub(super) model_id: String,
    pub(super) capability: i32,
    pub(super) protocol_id: String,
    pub(super) protocol_hint: String,
    pub(super) model_name: String,
    pub(super) display_name: String,
    pub(super) description: String,
    pub(super) endpoint_override: String,
    pub(super) disable_thinking: bool,
    pub(super) show_advanced: bool,
    pub(super) error: String,
}

/// Per-provider staged drafts kept for the lifetime of an open Model Manager dialog session.
#[derive(Default)]
pub(super) struct ManagerDrafts {
    pub(super) connection: HashMap<String, ProviderEdit>,
    pub(super) editor: HashMap<String, ModelEditorDraft>,
}

impl ManagerDrafts {
    pub(super) fn clear(&mut self) {
        self.connection.clear();
        self.editor.clear();
    }

    pub(super) fn remove_provider(&mut self, provider_id: &str) {
        self.connection.remove(provider_id);
        self.editor.remove(provider_id);
    }

    /// Snapshot effective edits for auto-save. Providers removed outside the dialog
    /// must not block dismissal or prevent the remaining connections from being saved.
    pub(super) fn pending_connections(
        &self,
        models: &ModelRegistry,
    ) -> Vec<(String, ProviderEdit)> {
        self.connection
            .iter()
            .filter_map(|(id, draft)| {
                let provider = models.provider(id)?;
                draft.changes(provider).then(|| (id.clone(), draft.clone()))
            })
            .collect()
    }

    pub(super) fn has_staged_changes(&self, provider: &ProviderConfig) -> bool {
        self.editor.contains_key(&provider.id)
            || self
                .connection
                .get(&provider.id)
                .is_some_and(|d| d.changes(provider))
    }
}

/// Applies a staged [`ModelEditorDraft`] back into the Slint inline editor properties.
pub(super) fn apply_editor_draft_to_ui(ui: &SettingsWindow, draft: &ModelEditorDraft) {
    ui.set_mgr_editor_open(true);
    ui.set_mgr_editor_is_new(draft.is_new);
    ui.set_mgr_editor_model_id(draft.model_id.as_str().into());
    ui.set_mgr_editor_capability(draft.capability);
    ui.set_mgr_editor_protocol_id(draft.protocol_id.as_str().into());
    ui.set_mgr_editor_protocol_hint(draft.protocol_hint.as_str().into());
    ui.set_mgr_editor_model_name(draft.model_name.as_str().into());
    ui.set_mgr_editor_display_name(draft.display_name.as_str().into());
    ui.set_mgr_editor_description(draft.description.as_str().into());
    ui.set_mgr_editor_endpoint_override(draft.endpoint_override.as_str().into());
    ui.set_mgr_editor_disable_thinking(draft.disable_thinking);
    ui.set_mgr_editor_show_advanced(draft.show_advanced);
    ui.set_mgr_editor_error(draft.error.as_str().into());
}

/// Captures the current modal provider connection form inputs as a [`ProviderEdit`].
pub(super) fn capture_connection_draft(ui: &SettingsWindow) -> ProviderEdit {
    ProviderEdit {
        name: ui.get_mgr_provider_name().to_string(),
        enabled: ui.get_mgr_provider_enabled(),
        base_url: ui.get_mgr_provider_base_url().to_string(),
        api_key: ui.get_mgr_provider_api_key().to_string(),
    }
}

/// Returns `true` if the raw draft differs from `provider` in any way worth staging across tab switches.
fn connection_draft_differs_raw(draft: &ProviderEdit, provider: &ProviderConfig) -> bool {
    if draft.enabled != provider.enabled || draft.api_key != provider.api_key {
        return true;
    }
    if !provider.is_bailian()
        && (draft.name != provider.name || draft.base_url != provider.base_url)
    {
        return true;
    }
    false
}

/// Stashes the currently selected provider's connection and inline model editor drafts so switching
/// to another provider (e.g. to copy a URL, key, or model name) preserves in-progress edits.
pub(super) fn stash_current_provider_drafts(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    drafts: &mut ManagerDrafts,
) {
    let pid = ui.get_mgr_selected_provider_id().to_string();
    let Some(provider) = cfg.models.provider(&pid) else {
        return;
    };
    if provider.is_local() {
        drafts.remove_provider(&pid);
        return;
    }

    let conn_draft = capture_connection_draft(ui);
    if connection_draft_differs_raw(&conn_draft, provider) {
        drafts.connection.insert(pid.clone(), conn_draft);
    } else {
        drafts.connection.remove(&pid);
    }

    if ui.get_mgr_editor_open() {
        drafts.editor.insert(
            pid,
            ModelEditorDraft {
                is_new: ui.get_mgr_editor_is_new(),
                model_id: ui.get_mgr_editor_model_id().to_string(),
                capability: ui.get_mgr_editor_capability(),
                protocol_id: ui.get_mgr_editor_protocol_id().to_string(),
                protocol_hint: ui.get_mgr_editor_protocol_hint().to_string(),
                model_name: ui.get_mgr_editor_model_name().to_string(),
                display_name: ui.get_mgr_editor_display_name().to_string(),
                description: ui.get_mgr_editor_description().to_string(),
                endpoint_override: ui.get_mgr_editor_endpoint_override().to_string(),
                disable_thinking: ui.get_mgr_editor_disable_thinking(),
                show_advanced: ui.get_mgr_editor_show_advanced(),
                error: ui.get_mgr_editor_error().to_string(),
            },
        );
    } else {
        drafts.editor.remove(&pid);
    }
}
