//! Inline model editor: translate Slint values into typed requests, then refresh only lists.
use super::{Context, drafts::capture_connection_draft, manager, overview};
use vrc_core::{ModelCapability, ModelEdit, ModelEditError, ModelProtocol, ProviderConfig};
use vrc_render::{SettingsWindow, SharedString};

fn open_inline_editor_for_new(
    ui: &SettingsWindow,
    provider: &ProviderConfig,
    cap: ModelCapability,
    prefill_model_name: &str,
) {
    ui.set_mgr_editor_open(true);
    ui.set_mgr_editor_is_new(true);
    ui.set_mgr_editor_model_id("".into());
    ui.set_mgr_editor_capability(cap.as_ui_index());
    set_protocol(ui, provider.protocol_for(cap, None));
    ui.set_mgr_editor_model_name(prefill_model_name.into());
    ui.set_mgr_editor_display_name("".into());
    ui.set_mgr_editor_description("".into());
    ui.set_mgr_editor_endpoint_override("".into());
    ui.set_mgr_editor_disable_thinking(provider.disable_thinking_by_default());
    ui.set_mgr_editor_show_advanced(false);
    ui.set_mgr_editor_error("".into());
}

fn start_edit(ctx: &Context, ui: &SettingsWindow, model_id: SharedString) {
    let cfg = ctx.save.config();
    let pid = ui.get_mgr_selected_provider_id();
    let Some(provider) = cfg.models.provider(pid.as_str()) else {
        return;
    };
    let Some(model) = provider
        .models
        .iter()
        .find(|m| m.id == model_id.as_str() && !m.builtin)
    else {
        return;
    };
    ui.set_mgr_editor_open(true);
    ui.set_mgr_editor_is_new(false);
    ui.set_mgr_editor_model_id(model.id.as_str().into());
    ui.set_mgr_editor_capability(model.capability.as_ui_index());
    set_protocol(ui, model.protocol);
    ui.set_mgr_editor_model_name(model.model_name.as_str().into());
    ui.set_mgr_editor_display_name(model.display_name.as_str().into());
    ui.set_mgr_editor_description(model.description.as_str().into());
    ui.set_mgr_editor_endpoint_override(model.endpoint_override.as_str().into());
    ui.set_mgr_editor_disable_thinking(model.disable_thinking);
    ui.set_mgr_editor_show_advanced(!model.endpoint_override.trim().is_empty());
    ui.set_mgr_editor_error("".into());
}

fn set_protocol(ui: &SettingsWindow, protocol: ModelProtocol) {
    ui.set_mgr_editor_protocol_id(protocol.as_id().into());
    ui.set_mgr_editor_protocol_hint(protocol.description().into());
}

fn change_capability(ctx: &Context, ui: &SettingsWindow, index: i32) {
    let cap = ModelCapability::from_ui_index(index);
    ui.set_mgr_editor_capability(cap.as_ui_index());
    ui.set_mgr_editor_error("".into());
    let cfg = ctx.save.config();
    let pid = ui.get_mgr_selected_provider_id();
    if let Some(provider) = cfg.models.provider(pid.as_str()) {
        let preferred = ModelProtocol::from_id(ui.get_mgr_editor_protocol_id().as_str());
        set_protocol(ui, provider.protocol_for(cap, preferred));
    }
}

fn submit(ctx: &Context, ui: &SettingsWindow, pid: &str) -> Result<bool, ModelEditError> {
    let cap = ModelCapability::from_ui_index(ui.get_mgr_editor_capability());
    let preferred = ModelProtocol::from_id(ui.get_mgr_editor_protocol_id().as_str());
    let protocol = ctx
        .save
        .config()
        .models
        .provider(pid)
        .ok_or(ModelEditError::ProviderNotFound)?
        .protocol_for(cap, preferred);
    let edit = ModelEdit {
        model_name: ui.get_mgr_editor_model_name().to_string(),
        display_name: ui.get_mgr_editor_display_name().to_string(),
        description: ui.get_mgr_editor_description().to_string(),
        protocol,
        endpoint_override: ui.get_mgr_editor_endpoint_override().to_string(),
        disable_thinking: ui.get_mgr_editor_disable_thinking(),
    };
    let is_new = ui.get_mgr_editor_is_new();
    let id = ui.get_mgr_editor_model_id();
    let (_, changed) = ctx.commit(None, |models| {
        if is_new {
            models.add_model(pid, edit)?;
        } else {
            models.update_model(pid, id.as_str(), edit)?;
        }
        Ok(())
    })?;
    Ok(changed)
}

fn finish(ctx: &Context, ui: &SettingsWindow, pid: &str, mut message: String, level: i32) {
    ctx.drafts.borrow_mut().editor.remove(pid);
    let cfg = ctx.save.config();
    if cfg
        .models
        .provider(pid)
        .is_some_and(|provider| capture_connection_draft(ui).changes(provider))
    {
        message.push_str("（上方服务商连接配置尚未保存，请记得点击「保存服务商设置」）");
    }
    ui.set_mgr_editor_open(false);
    ui.set_mgr_editor_error("".into());
    ui.set_mgr_probe_status(message.into());
    ui.set_mgr_probe_status_level(level);
    overview::populate_models_ui(ui, &cfg);
    manager::refresh_models(ui, &cfg, pid, ui.get_mgr_cap_filter(), &ctx.drafts.borrow());
}

fn save(ctx: &Context, ui: &SettingsWindow) {
    let pid = ui.get_mgr_selected_provider_id();
    match submit(ctx, ui, pid.as_str()) {
        Err(err) => {
            let message = super::context::error_message(&err);
            ui.set_mgr_editor_error(message.as_str().into());
            ui.set_mgr_probe_status(message.into());
            ui.set_mgr_probe_status_level(3);
        }
        Ok(false) => close_editor(ctx, ui),
        Ok(true) => {
            let message = format!("已保存模型 {}", ui.get_mgr_editor_model_name().trim());
            finish(ctx, ui, pid.as_str(), message, 1);
        }
    }
}

// A cancelled or unchanged edit only consumes its draft. Keep any previous save error visible.
fn close_editor(ctx: &Context, ui: &SettingsWindow) {
    let pid = ui.get_mgr_selected_provider_id();
    let removed = ctx
        .drafts
        .borrow_mut()
        .editor
        .remove(pid.as_str())
        .is_some();
    ui.set_mgr_editor_open(false);
    ui.set_mgr_editor_error("".into());
    if removed {
        manager::refresh_models(
            ui,
            &ctx.save.config(),
            pid.as_str(),
            ui.get_mgr_cap_filter(),
            &ctx.drafts.borrow(),
        );
    }
}

fn delete(ctx: &Context, ui: &SettingsWindow, id: SharedString) {
    let pid = ui.get_mgr_selected_provider_id();
    if let Err(err) = ctx.commit(None, |models| {
        models.remove_model(pid.as_str(), id.as_str())
    }) {
        return super::context::show_manager_error(ui, &err);
    }
    finish(ctx, ui, pid.as_str(), "已删除模型".into(), 0);
}

pub(super) fn bind(ui: &SettingsWindow, ctx: &Context) {
    ui.on_mgr_start_add_model(ctx.on_arg(|ctx, ui, index| {
        let pid = ui.get_mgr_selected_provider_id();
        if let Some(provider) = ctx.save.config().models.provider(pid.as_str()) {
            open_inline_editor_for_new(ui, provider, ModelCapability::from_ui_index(index), "");
        }
    }));
    ui.on_mgr_pick_fetched_model(ctx.on_arg(|ctx, ui, name: SharedString| {
        let pid = ui.get_mgr_selected_provider_id();
        if let Some(provider) = ctx.save.config().models.provider(pid.as_str()) {
            open_inline_editor_for_new(
                ui,
                provider,
                ModelCapability::guess(name.as_str()),
                name.as_str(),
            );
        }
    }));
    ui.on_mgr_start_edit_model(ctx.on_arg(start_edit));
    ui.on_mgr_editor_capability_changed(ctx.on_arg(change_capability));
    ui.on_mgr_editor_protocol_changed(ctx.on_arg(|_, ui, id: SharedString| {
        if let Some(protocol) = ModelProtocol::from_id(id.as_str()) {
            set_protocol(ui, protocol);
        }
    }));
    ui.on_mgr_save_model_clicked(ctx.on(save));
    ui.on_mgr_delete_model(ctx.on_arg(delete));
    ui.on_mgr_cancel_model_edit(ctx.on(close_editor));
}
