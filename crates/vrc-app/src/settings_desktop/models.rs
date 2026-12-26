//! Slint model settings bindings. The overview and manager share one commit path;
//! raw per-provider drafts and probe results live only for the editing session.
//! Registry validation, ID allocation and reference maintenance belong to `vrc_core`.

mod context;
mod drafts;
mod editor;
mod manager;
mod overview;
mod probe;
mod provider;
mod quickstart;

use super::{ActionQueue, ConfigSave, SettingsAction, SettingsChange};
use context::Context;
#[cfg(test)]
pub(super) use probe::inject_probe_result_for_test;
pub(super) use probe::{ProbeSlot, poll_probe};
use std::rc::Rc;
use vrc_core::BAILIAN_PROVIDER_ID;
use vrc_render::SettingsWindow;

/// Populate both surfaces and retain only a weak UI handle in the registered callbacks.
pub(super) fn bind(ui: &SettingsWindow, save: &ConfigSave, actions: &ActionQueue) -> ProbeSlot {
    let ctx = Context::new(ui, save, actions);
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
    Rc::clone(&ctx.probe)
}
