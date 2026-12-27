//! Modal lifecycle, provider switching and list refreshes that preserve in-progress input.
use super::{
    Context,
    drafts::{ManagerDrafts, apply_editor_draft_to_ui, stash_current_provider_drafts},
    overview,
    probe::reset_probe_state,
};
use std::rc::Rc;
use vrc_core::{AppConfig, BAILIAN_PROVIDER_ID, ProviderConfig};
use vrc_render::{
    ManagedModelRow, ModelRc, ProviderListItem, SettingsWindow, SharedString, VecModel,
};

fn build_provider_list_items(cfg: &AppConfig, drafts: &ManagerDrafts) -> Vec<ProviderListItem> {
    cfg.models
        .providers
        .iter()
        .map(|p| {
            let ready = p.is_ready();
            let has_staged = drafts.has_staged_changes(p);
            let display_name = if !p.is_bailian() {
                drafts
                    .connection
                    .get(&p.id)
                    .map(|d| d.name.trim())
                    .filter(|name| !name.is_empty())
                    .unwrap_or(p.name.as_str())
            } else {
                p.name.as_str()
            };
            let status_hint = if has_staged {
                "已暂存"
            } else if !p.enabled {
                "已禁用"
            } else if ready {
                "已就绪"
            } else if p.is_local() {
                "未下载"
            } else {
                "待填 Key"
            };
            ProviderListItem {
                id: p.id.as_str().into(),
                name: display_name.into(),
                is_bailian: p.is_bailian(),
                is_local: p.is_local(),
                ready,
                enabled: p.enabled,
                model_count: p.models.len() as i32,
                status_hint: status_hint.into(),
            }
        })
        .collect()
}

pub(super) fn populate_manager_ui(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    preferred_provider_id: Option<&str>,
    cap_filter: i32,
    drafts: &ManagerDrafts,
    sync_editor_from_draft: bool,
) -> (bool, bool) {
    ui.set_mgr_providers(ModelRc::from(Rc::new(VecModel::from(
        build_provider_list_items(cfg, drafts),
    ))));

    let target_id = preferred_provider_id
        .filter(|id| cfg.models.provider(id).is_some())
        .or_else(|| {
            let cur = ui.get_mgr_selected_provider_id();
            cfg.models.provider(cur.as_str()).map(|p| p.id.as_str())
        })
        .unwrap_or(BAILIAN_PROVIDER_ID);

    ui.set_mgr_selected_provider_id(target_id.into());
    ui.set_mgr_cap_filter(cap_filter);

    let mut restored_connection = false;
    let mut restored_editor = false;

    if let Some(p) = cfg.models.provider(target_id) {
        ui.set_mgr_provider_is_bailian(p.is_bailian());
        ui.set_mgr_provider_is_local(p.is_local());
        ui.set_mgr_provider_ready(p.is_ready());
        if let Some(draft) = drafts.connection.get(target_id) {
            // Restore exact unsaved connection inputs so switching tabs to copy URLs/models
            // never discards in-progress edits.
            if p.is_bailian() {
                ui.set_mgr_provider_name(p.name.as_str().into());
                ui.set_mgr_provider_base_url(p.base_url.as_str().into());
            } else {
                ui.set_mgr_provider_name(draft.name.as_str().into());
                ui.set_mgr_provider_base_url(draft.base_url.as_str().into());
            }
            ui.set_mgr_provider_enabled(draft.enabled);
            ui.set_mgr_provider_api_key(draft.api_key.as_str().into());
            restored_connection = draft.changes(p);
        } else {
            ui.set_mgr_provider_name(p.name.as_str().into());
            ui.set_mgr_provider_enabled(p.enabled);
            ui.set_mgr_provider_base_url(p.base_url.as_str().into());
            ui.set_mgr_provider_api_key(p.api_key.as_str().into());
        }
        populate_manager_models_list(ui, p, cap_filter);

        if sync_editor_from_draft {
            let valid_editor = drafts
                .editor
                .get(target_id)
                .filter(|d| d.is_new || p.models.iter().any(|m| m.id == d.model_id && !m.builtin));
            if let Some(editor_draft) = valid_editor {
                apply_editor_draft_to_ui(ui, editor_draft);
                restored_editor = true;
            } else {
                ui.set_mgr_editor_open(false);
                ui.set_mgr_editor_error("".into());
            }
        }
    }

    (restored_connection, restored_editor)
}

/// Refresh sidebar provider counts and the current provider's model list without overwriting
/// unsaved edits in the provider connection form (name / base URL / API key / enabled toggle).
pub(super) fn refresh_models(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    provider_id: &str,
    cap_filter: i32,
    drafts: &ManagerDrafts,
) {
    ui.set_mgr_providers(ModelRc::from(Rc::new(VecModel::from(
        build_provider_list_items(cfg, drafts),
    ))));
    if let Some(p) = cfg.models.provider(provider_id) {
        populate_manager_models_list(ui, p, cap_filter);
    }
}

fn populate_manager_models_list(ui: &SettingsWindow, provider: &ProviderConfig, cap_filter: i32) {
    let rows: Vec<ManagedModelRow> = provider
        .models
        .iter()
        .filter(|m| cap_filter == -1 || m.capability.as_ui_index() == cap_filter)
        .map(|m| ManagedModelRow {
            model_id: m.id.as_str().into(),
            model_name: m.model_name.as_str().into(),
            display_name: m.effective_label().into(),
            capability: m.capability.as_ui_index(),
            capability_label: m.capability.display_label().into(),
            protocol_id: m.protocol.as_id().into(),
            protocol_label: m.protocol.display_label().into(),
            description: m.description.as_str().into(),
            builtin: m.builtin,
            endpoint_override: m.endpoint_override.as_str().into(),
            disable_thinking: m.disable_thinking,
        })
        .collect();
    ui.set_mgr_models(ModelRc::from(Rc::new(VecModel::from(rows))));
}

/// Switching provider contexts invalidates discovery results, including late replies.
pub(super) fn switch_to(ctx: &Context, ui: &SettingsWindow, id: Option<&str>, filter: i32) {
    ui.set_mgr_detail_viewport_y(0.0);
    ui.set_mgr_probe_status("".into());
    ui.set_mgr_probe_status_level(0);
    reset_probe_state(ui, &ctx.probe);
    let (connection, editor) = populate_manager_ui(
        ui,
        &ctx.save.config(),
        id,
        filter,
        &ctx.drafts.borrow(),
        true,
    );
    if connection {
        ui.set_mgr_probe_status(
            "已恢复暂存的连接配置（尚未保存，请记得点击「保存服务商设置」）".into(),
        );
    } else if editor {
        ui.set_mgr_probe_status("已恢复暂存的模型编辑内容".into());
    }
}

fn close(ctx: &Context, ui: &SettingsWindow) {
    // Release both RefCell borrows before the transaction and its notifications.
    let pending = {
        let cfg = ctx.save.config();
        let mut drafts = ctx.drafts.borrow_mut();
        stash_current_provider_drafts(ui, &cfg, &mut drafts);
        drafts.pending_connections(&cfg.models)
    };
    // Only connections auto-save. Keep the modal and all drafts available on failure.
    if !pending.is_empty() {
        let result = ctx.commit(Some("已自动保存服务商设置"), |models| {
            for (id, draft) in &pending {
                models.update_provider(id, draft)?;
            }
            Ok(())
        });
        match result {
            Err(err) => {
                super::context::show_manager_error(ui, &err);
                return;
            }
            Ok((_, true)) => {
                overview::populate_models_ui(ui, &ctx.save.config());
                ui.set_mgr_probe_status("服务商配置已保存并热生效".into());
                ui.set_mgr_probe_status_level(1);
            }
            Ok((_, false)) => {}
        }
    }
    ctx.drafts.borrow_mut().clear();
    ui.set_mgr_show_add_provider_menu(false);
    ui.set_mgr_editor_open(false);
    ui.set_mgr_editor_error("".into());
    ui.set_show_model_manager_dialog(false);
}

pub(super) fn bind(ui: &SettingsWindow, ctx: &Context) {
    ui.on_open_model_manager(ctx.on_arg(|ctx, ui, filter| {
        ctx.drafts.borrow_mut().clear();
        ui.set_mgr_show_add_provider_menu(false);
        switch_to(ctx, ui, None, filter);
        ui.set_show_model_manager_dialog(true);
    }));
    ui.on_mgr_select_provider(ctx.on_arg(|ctx, ui, id: SharedString| {
        if ui.get_mgr_selected_provider_id() == id {
            return;
        }
        stash_current_provider_drafts(ui, &ctx.save.config(), &mut ctx.drafts.borrow_mut());
        switch_to(ctx, ui, Some(id.as_str()), ui.get_mgr_cap_filter());
    }));
    bind_cap_filter(ui, ctx);
    ui.on_mgr_close_requested(ctx.on(close));
}

/// Bind `on_mgr_cap_filter_changed` to synchronously refresh either the selected cloud provider's
/// model list or the embedded local models list within the same UI click event.
fn bind_cap_filter(ui: &SettingsWindow, ctx: &Context) {
    ui.on_mgr_cap_filter_changed(ctx.on_arg(|ctx, ui, filter| {
        ui.set_mgr_cap_filter(filter);
        let id = ui.get_mgr_selected_provider_id();
        let cfg = ctx.save.config();
        if id.as_str() == vrc_core::LOCAL_PROVIDER_ID {
            if let Some(slot) = ctx.local_slot.as_ref() {
                super::local::refresh_models_for_filter(filter, slot);
            }
        } else if let Some(provider) = cfg.models.provider(id.as_str()) {
            populate_manager_models_list(ui, provider, filter);
        }
    }));
}
