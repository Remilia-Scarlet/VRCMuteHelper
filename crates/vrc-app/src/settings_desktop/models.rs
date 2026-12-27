//! Slint model settings bindings. The overview and manager share one commit path;
//! raw per-provider drafts and probe results live only for the editing session.
//! Registry validation, ID allocation and reference maintenance belong to `vrc_core`.

mod context;
mod drafts;
mod editor;
mod local;
mod manager;
mod overview;
mod probe;
mod provider;
mod quickstart;

use super::{ActionQueue, ConfigSave, SettingsAction};
use context::Context;
pub(super) use local::{LocalModelSlot, LocalModelSlotState};
#[cfg(test)]
pub(super) use probe::{inject_probe_result_for_test, poll_probe};
pub(super) use probe::ProbeSlot;
use vrc_core::BAILIAN_PROVIDER_ID;
use vrc_render::SettingsWindow;

/// Owner handle driving per-tick polling for both cloud provider probes and local model downloads.
pub(super) struct ModelsHandle {
    ctx: Context,
}

impl ModelsHandle {
    /// Poll pending cloud discovery probes and local model download/runtime state.
    pub(super) fn poll(&self, ui: &SettingsWindow) {
        probe::poll_probe(ui, &self.ctx.probe);
        if let Some(slot) = self.ctx.local_slot.as_ref() {
            local::poll_local_models(ui, &self.ctx, slot);
        }
    }

    #[cfg(test)]
    pub(super) fn probe_slot(&self) -> &ProbeSlot {
        &self.ctx.probe
    }
}

/// Populate both surfaces (and optional local model controls) under one shared `Context` so
/// cloud drafts, capability filter clicks, and local refreshes stay coherent.
pub(super) fn bind(
    ui: &SettingsWindow,
    save: &ConfigSave,
    actions: &ActionQueue,
    local_slot: Option<&LocalModelSlot>,
) -> ModelsHandle {
    let ctx = Context::new(ui, save, actions, local_slot.cloned());
    {
        let cfg = save.config();
        overview::populate_models_ui(ui, &cfg);
        manager::populate_manager_ui(
            ui,
            &cfg,
            Some(BAILIAN_PROVIDER_ID),
            -1,
            &ctx.drafts.borrow(),
            false,
        );
    }
    overview::bind(ui, &ctx);
    quickstart::bind(ui, &ctx);
    manager::bind(ui, &ctx);
    provider::bind(ui, &ctx);
    editor::bind(ui, &ctx);
    probe::bind(ui, &ctx);
    if let Some(slot) = ctx.local_slot.as_ref() {
        local::bind(ui, &ctx, slot);
    }
    ModelsHandle { ctx }
}
