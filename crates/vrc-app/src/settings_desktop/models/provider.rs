//! Provider form callbacks. Commit connections independently of the inline model editor.

use vrc_core::{BAILIAN_PROVIDER_ID, ProviderPreset};
use vrc_render::{SettingsWindow, SharedString};

use super::{
    Context,
    context::show_manager_error,
    drafts::{capture_connection_draft, stash_current_provider_drafts},
    manager, overview,
};

fn add(ctx: &Context, ui: &SettingsWindow, preset: SharedString) {
    let preset = ProviderPreset::from_id(preset.as_str());
    let new_id = match ctx.commit(None, |models| models.add_provider(preset)) {
        Ok((id, _)) => id,
        Err(err) => return show_manager_error(ui, &err),
    };
    stash_current_provider_drafts(ui, &ctx.save.config(), &mut ctx.drafts.borrow_mut());
    overview::populate_models_ui(ui, &ctx.save.config());
    manager::switch_to(ctx, ui, Some(&new_id), -1);
    ui.set_mgr_probe_status("已添加新服务商，请填写 Base URL 和 API Key 后保存".into());
}

fn save(ctx: &Context, ui: &SettingsWindow) {
    let id = ui.get_mgr_selected_provider_id();
    let draft = capture_connection_draft(ui);
    let changed = match ctx.commit(None, |models| models.update_provider(id.as_str(), &draft)) {
        Ok((_, changed)) => changed,
        Err(err) => return show_manager_error(ui, &err),
    };
    ctx.drafts.borrow_mut().connection.remove(id.as_str());
    let cfg = ctx.save.config();
    if changed {
        overview::populate_models_ui(ui, &cfg);
        ui.set_mgr_probe_status("服务商配置已保存并热生效".into());
        ui.set_mgr_probe_status_level(1);
    }
    manager::populate_manager_ui(
        ui,
        &cfg,
        Some(id.as_str()),
        ui.get_mgr_cap_filter(),
        &ctx.drafts.borrow(),
        false,
    );
}

fn delete(ctx: &Context, ui: &SettingsWindow) {
    let id = ui.get_mgr_selected_provider_id();
    if let Err(err) = ctx.commit(None, |models| models.remove_provider(id.as_str())) {
        return show_manager_error(ui, &err);
    }
    ctx.drafts.borrow_mut().remove_provider(id.as_str());
    overview::populate_models_ui(ui, &ctx.save.config());
    manager::switch_to(ctx, ui, Some(BAILIAN_PROVIDER_ID), -1);
    ui.set_mgr_probe_status("已删除该服务商并清理关联模型引用".into());
}

pub(super) fn bind(ui: &SettingsWindow, ctx: &Context) {
    ui.on_mgr_add_provider_preset(ctx.on_arg(add));
    ui.on_mgr_save_provider_clicked(ctx.on(save));
    ui.on_mgr_delete_provider_clicked(ctx.on(delete));
}
