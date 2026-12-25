use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use tracing::{info, warn};
use vrc_core::{
    AppConfig, ModelCapability, ModelConfig, ModelProtocol, ProviderConfig, ProviderPreset,
    ResolvedModel, TranslateMode, BAILIAN_COMPAT_BASE_URL, BAILIAN_PROVIDER_ID,
};
use vrc_render::{
    ComponentHandle, ManagedModelRow, ModelOptionRow, ModelRc, ProviderListItem, SettingsWindow,
    SharedString, VecModel,
};
use vrc_speech::{probe_provider, ProviderProbeResult};

use super::{ActionQueue, ConfigSave, SettingsAction, SettingsChange};

const BAILIAN_API_KEY_URL: &str = "https://bailian.console.aliyun.com/cn-beijing/?tab=app#/api-key";
/// Maximum fetched model rows materialized into Slint at once (search runs over the full list).
const MAX_VISIBLE_FETCHED_MODELS: usize = 100;

/// Shared background probe receiver and full fetched-model cache for live search filtering.
#[derive(Default)]
pub(super) struct ModelProbeState {
    rx: RefCell<Option<mpsc::Receiver<(String, ProviderProbeResult)>>>,
    fetched_all: RefCell<Vec<String>>,
}

pub(super) type ProbeSlot = Rc<ModelProbeState>;

fn apply_fetched_filter(ui: &SettingsWindow, all_models: &[String], query: &str) {
    let q = query.trim().to_lowercase();
    let filtered: Vec<SharedString> = all_models
        .iter()
        .filter(|m| q.is_empty() || m.to_lowercase().contains(&q))
        .take(MAX_VISIBLE_FETCHED_MODELS)
        .map(|m| SharedString::from(m.as_str()))
        .collect();
    ui.set_mgr_fetched_viewport_y(0.0);
    ui.set_mgr_fetched_total_count(all_models.len() as i32);
    ui.set_mgr_fetched_models(ModelRc::from(Rc::new(VecModel::from(filtered))));
}

/// Discard any in-flight probe receiver and reset probe/search UI state when switching context.
fn reset_probe_state(ui: &SettingsWindow, slot: &ProbeSlot) {
    *slot.rx.borrow_mut() = None;
    slot.fetched_all.borrow_mut().clear();
    ui.set_mgr_probe_busy(false);
    ui.set_mgr_fetched_filter("".into());
    ui.set_mgr_fetched_viewport_y(0.0);
    ui.set_mgr_fetched_total_count(0);
    ui.set_mgr_fetched_models(ModelRc::from(Rc::new(VecModel::<SharedString>::default())));
}

fn protocol_short_badge(protocol: ModelProtocol) -> &'static str {
    match protocol {
        ModelProtocol::DashScopeAsrWs | ModelProtocol::DeepgramAsrWs => "流式",
        ModelProtocol::OpenAiAudioHttp => "分句",
        ModelProtocol::OpenAiChat => "Chat",
        ModelProtocol::DashScopeMt => "专译",
        ModelProtocol::DashScopeLiveTranslate => "同传",
    }
}

fn build_option_rows(cfg: &AppConfig, cap: ModelCapability) -> Vec<ModelOptionRow> {
    let mut rows = Vec::new();
    for provider in &cfg.models.providers {
        if !provider.enabled {
            continue;
        }
        let ready = provider.is_ready();
        for model in &provider.models {
            if model.capability != cap || model.model_name.trim().is_empty() {
                continue;
            }
            let ref_id = vrc_core::make_model_ref(&provider.id, &model.id);
            let desc = if !model.description.trim().is_empty() {
                model.description.clone()
            } else if !model.display_name.trim().is_empty()
                && model.display_name.trim() != model.model_name.trim()
            {
                model.model_name.clone()
            } else {
                model.protocol.display_label().to_string()
            };
            rows.push(ModelOptionRow {
                ref_id: ref_id.into(),
                label: model.effective_label().into(),
                provider_name: provider.name.as_str().into(),
                badge: protocol_short_badge(model.protocol).into(),
                description: desc.into(),
                ready,
            });
        }
    }
    rows
}

fn describe_slot(
    cfg: &AppConfig,
    ref_id: Option<&str>,
    cap: ModelCapability,
) -> (String, String, String, bool) {
    let Some(resolved) = cfg.models.resolve_for(ref_id, cap) else {
        return (String::new(), String::new(), String::new(), false);
    };
    let provider_badge = if resolved.is_ready {
        resolved.provider_name
    } else if !resolved.provider_enabled {
        format!("{} · 已禁用", resolved.provider_name)
    } else {
        format!("{} · 待配Key", resolved.provider_name)
    };
    (
        resolved.ref_id,
        resolved.display_name,
        provider_badge,
        resolved.is_ready,
    )
}

fn apply_slot_to_ui(
    cfg: &AppConfig,
    ref_id: Option<&str>,
    cap: ModelCapability,
    set_ref: impl FnOnce(SharedString),
    set_label: impl FnOnce(SharedString),
    set_provider: impl FnOnce(SharedString),
    set_ready: impl FnOnce(bool),
) {
    let (r, l, p, ready) = describe_slot(cfg, ref_id, cap);
    set_ref(r.into());
    set_label(l.into());
    set_provider(p.into());
    set_ready(ready);
}

fn populate_models_overview_and_options(ui: &SettingsWindow, cfg: &AppConfig) {
    let readiness = cfg.models.readiness();
    ui.set_has_ready_asr(readiness.asr_ready > 0);
    ui.set_asr_ready_text(
        if readiness.asr_ready > 0 {
            format!("{} 可用", readiness.asr_ready)
        } else {
            "待配置".to_string()
        }
        .into(),
    );
    ui.set_translate_has_ready(readiness.translate_ready > 0);
    ui.set_translate_ready_text(
        if readiness.translate_ready > 0 {
            format!("{} 可用", readiness.translate_ready)
        } else {
            "未配置".to_string()
        }
        .into(),
    );
    ui.set_live_has_ready(readiness.live_ready > 0);
    ui.set_live_ready_text(
        if readiness.live_ready > 0 {
            format!("{} 可用", readiness.live_ready)
        } else {
            "未配置".to_string()
        }
        .into(),
    );

    if let Some(bailian) = cfg.models.bailian() {
        ui.set_quickstart_bailian_key(bailian.api_key.trim().into());
    }

    ui.set_asr_model_options(ModelRc::from(Rc::new(VecModel::from(build_option_rows(
        cfg,
        ModelCapability::Asr,
    )))));
    ui.set_translate_model_options(ModelRc::from(Rc::new(VecModel::from(build_option_rows(
        cfg,
        ModelCapability::Translate,
    )))));
    ui.set_live_model_options(ModelRc::from(Rc::new(VecModel::from(build_option_rows(
        cfg,
        ModelCapability::LiveTranslate,
    )))));
}

fn populate_models_ui(ui: &SettingsWindow, cfg: &AppConfig) {
    populate_models_overview_and_options(ui, cfg);

    apply_slot_to_ui(
        cfg,
        cfg.models.speak_asr_ref.as_deref(),
        ModelCapability::Asr,
        |v| ui.set_speak_asr_ref(v),
        |v| ui.set_speak_asr_label(v),
        |v| ui.set_speak_asr_provider(v),
        |v| ui.set_speak_asr_ready(v),
    );
    apply_slot_to_ui(
        cfg,
        cfg.models.speak_translate_ref.as_deref(),
        ModelCapability::Translate,
        |v| ui.set_speak_translate_ref(v),
        |v| ui.set_speak_translate_label(v),
        |v| ui.set_speak_translate_provider(v),
        |v| ui.set_speak_translate_ready(v),
    );

    let tr_mode_idx = match cfg.translate_provider.mode {
        TranslateMode::LiveTranslate => 0,
        TranslateMode::CascadeAsrMt => 1,
    };
    ui.set_translate_mode(tr_mode_idx);

    apply_slot_to_ui(
        cfg,
        cfg.models.translate_live_ref.as_deref(),
        ModelCapability::LiveTranslate,
        |v| ui.set_translate_live_ref(v),
        |v| ui.set_translate_live_label(v),
        |v| ui.set_translate_live_provider(v),
        |v| ui.set_translate_live_ready(v),
    );
    apply_slot_to_ui(
        cfg,
        cfg.models.translate_cascade_asr_ref.as_deref(),
        ModelCapability::Asr,
        |v| ui.set_translate_cascade_asr_ref(v),
        |v| ui.set_translate_cascade_asr_label(v),
        |v| ui.set_translate_cascade_asr_provider(v),
        |v| ui.set_translate_cascade_asr_ready(v),
    );
    apply_slot_to_ui(
        cfg,
        cfg.models.translate_cascade_translate_ref.as_deref(),
        ModelCapability::Translate,
        |v| ui.set_translate_cascade_mt_ref(v),
        |v| ui.set_translate_cascade_mt_label(v),
        |v| ui.set_translate_cascade_mt_provider(v),
        |v| ui.set_translate_cascade_mt_ready(v),
    );
}

/// Refresh readiness counters, dropdown option pools, and per-slot display badges after modal
/// provider/model edits without clobbering unsaved main-page `translate_mode` or still-valid
/// dropdown selections.
fn refresh_models_page_preserving_draft(ui: &SettingsWindow, cfg: &AppConfig) {
    populate_models_overview_and_options(ui, cfg);

    let speak_asr = normalize_opt_ref(ui.get_speak_asr_ref().as_str());
    apply_slot_to_ui(
        cfg,
        speak_asr.as_deref(),
        ModelCapability::Asr,
        |v| ui.set_speak_asr_ref(v),
        |v| ui.set_speak_asr_label(v),
        |v| ui.set_speak_asr_provider(v),
        |v| ui.set_speak_asr_ready(v),
    );
    let speak_mt = normalize_opt_ref(ui.get_speak_translate_ref().as_str());
    apply_slot_to_ui(
        cfg,
        speak_mt.as_deref(),
        ModelCapability::Translate,
        |v| ui.set_speak_translate_ref(v),
        |v| ui.set_speak_translate_label(v),
        |v| ui.set_speak_translate_provider(v),
        |v| ui.set_speak_translate_ready(v),
    );
    let tr_live = normalize_opt_ref(ui.get_translate_live_ref().as_str());
    apply_slot_to_ui(
        cfg,
        tr_live.as_deref(),
        ModelCapability::LiveTranslate,
        |v| ui.set_translate_live_ref(v),
        |v| ui.set_translate_live_label(v),
        |v| ui.set_translate_live_provider(v),
        |v| ui.set_translate_live_ready(v),
    );
    let tr_cas_asr = normalize_opt_ref(ui.get_translate_cascade_asr_ref().as_str());
    apply_slot_to_ui(
        cfg,
        tr_cas_asr.as_deref(),
        ModelCapability::Asr,
        |v| ui.set_translate_cascade_asr_ref(v),
        |v| ui.set_translate_cascade_asr_label(v),
        |v| ui.set_translate_cascade_asr_provider(v),
        |v| ui.set_translate_cascade_asr_ready(v),
    );
    let tr_cas_mt = normalize_opt_ref(ui.get_translate_cascade_mt_ref().as_str());
    apply_slot_to_ui(
        cfg,
        tr_cas_mt.as_deref(),
        ModelCapability::Translate,
        |v| ui.set_translate_cascade_mt_ref(v),
        |v| ui.set_translate_cascade_mt_label(v),
        |v| ui.set_translate_cascade_mt_provider(v),
        |v| ui.set_translate_cascade_mt_ready(v),
    );
}

fn build_provider_list_items(cfg: &AppConfig) -> Vec<ProviderListItem> {
    cfg.models
        .providers
        .iter()
        .map(|p| {
            let ready = p.is_ready();
            let status_hint = if !p.enabled {
                "已禁用"
            } else if ready {
                "已就绪"
            } else {
                "待填 Key"
            };
            ProviderListItem {
                id: p.id.as_str().into(),
                name: p.name.as_str().into(),
                is_bailian: p.is_bailian(),
                ready,
                enabled: p.enabled,
                model_count: p.models.len() as i32,
                status_hint: status_hint.into(),
            }
        })
        .collect()
}

fn populate_manager_ui(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    preferred_provider_id: Option<&str>,
    cap_filter: i32,
) {
    ui.set_mgr_providers(ModelRc::from(Rc::new(VecModel::from(
        build_provider_list_items(cfg),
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

    if let Some(p) = cfg.models.provider(target_id) {
        ui.set_mgr_provider_name(p.name.as_str().into());
        ui.set_mgr_provider_is_bailian(p.is_bailian());
        ui.set_mgr_provider_ready(p.is_ready());
        ui.set_mgr_provider_enabled(p.enabled);
        ui.set_mgr_provider_base_url(p.base_url.as_str().into());
        ui.set_mgr_provider_api_key(p.api_key.as_str().into());
        populate_manager_models_list(ui, p, cap_filter);
    }
}

/// Refresh sidebar provider counts and the current provider's model list without overwriting
/// unsaved edits in the provider connection form (name / base URL / API key / enabled toggle).
fn refresh_manager_models_preserving_provider_draft(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    provider_id: &str,
    cap_filter: i32,
) {
    ui.set_mgr_providers(ModelRc::from(Rc::new(VecModel::from(
        build_provider_list_items(cfg),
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

fn guess_capability_from_model_name(model_name: &str) -> ModelCapability {
    let lower = model_name.trim().to_lowercase();
    if lower.contains("livetranslate") {
        ModelCapability::LiveTranslate
    } else if lower.contains("whisper")
        || lower.contains("asr")
        || lower.contains("transcribe")
        || lower.contains("paraformer")
        || lower.contains("sensevoice")
        || lower.contains("stt")
        || lower.starts_with("nova-")
        || lower == "enhanced"
    {
        ModelCapability::Asr
    } else {
        ModelCapability::Translate
    }
}

fn open_inline_editor_for_new(
    ui: &SettingsWindow,
    provider: &ProviderConfig,
    cap: ModelCapability,
    prefill_model_name: &str,
) {
    let proto = ModelProtocol::default_for(provider.preset, cap);
    ui.set_mgr_editor_open(true);
    ui.set_mgr_editor_is_new(true);
    ui.set_mgr_editor_model_id("".into());
    ui.set_mgr_editor_capability(cap.as_ui_index());
    ui.set_mgr_editor_protocol_id(proto.as_id().into());
    ui.set_mgr_editor_protocol_hint(proto.description().into());
    ui.set_mgr_editor_model_name(prefill_model_name.into());
    ui.set_mgr_editor_display_name("".into());
    ui.set_mgr_editor_endpoint_override("".into());
    ui.set_mgr_editor_disable_thinking(matches!(
        provider.preset,
        ProviderPreset::Bailian | ProviderPreset::DeepSeek
    ));
    ui.set_mgr_editor_show_advanced(false);
}

fn normalize_opt_ref(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn emit_models_saved(
    save: &ConfigSave,
    actions: &ActionQueue,
    banner_message: Option<&'static str>,
) {
    let cfg = save.config();
    actions.borrow_mut().push(SettingsAction::Change(
        SettingsChange::ModelsSaved {
            models: cfg.models.clone(),
            speak: cfg.speak_provider.clone(),
            translate: cfg.translate_provider.clone(),
            banner_message,
        },
    ));
}

/// Returns `true` if the modal provider connection inputs differ from the persisted `provider`.
fn has_unsaved_provider_draft(ui: &SettingsWindow, provider: &ProviderConfig) -> bool {
    if ui.get_mgr_provider_enabled() != provider.enabled
        || ui.get_mgr_provider_api_key().trim() != provider.api_key.trim()
    {
        return true;
    }
    if !provider.is_bailian() {
        let draft_name = ui.get_mgr_provider_name().trim().to_string();
        if !draft_name.is_empty() && draft_name != provider.name.trim() {
            return true;
        }
        if ui.get_mgr_provider_base_url().trim() != provider.base_url.trim() {
            return true;
        }
    }
    false
}

fn save_models(ui: &SettingsWindow, cfg: &mut AppConfig) -> SettingsChange {
    cfg.models.speak_asr_ref = normalize_opt_ref(ui.get_speak_asr_ref().as_str());
    cfg.models.speak_translate_ref = normalize_opt_ref(ui.get_speak_translate_ref().as_str());
    cfg.models.translate_live_ref = normalize_opt_ref(ui.get_translate_live_ref().as_str());
    cfg.models.translate_cascade_asr_ref =
        normalize_opt_ref(ui.get_translate_cascade_asr_ref().as_str());
    cfg.models.translate_cascade_translate_ref =
        normalize_opt_ref(ui.get_translate_cascade_mt_ref().as_str());
    cfg.models.prune_dangling_refs();

    cfg.translate_provider.mode = if ui.get_translate_mode() == 1 {
        TranslateMode::CascadeAsrMt
    } else {
        TranslateMode::LiveTranslate
    };

    cfg.models
        .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);

    SettingsChange::ModelsSaved {
        models: cfg.models.clone(),
        speak: cfg.speak_provider.clone(),
        translate: cfg.translate_provider.clone(),
        banner_message: Some("模型与翻译配置已保存并下发"),
    }
}

#[cfg(test)]
pub(super) fn inject_probe_result_for_test(
    slot: &ProbeSlot,
    provider_id: &str,
    result: ProviderProbeResult,
) {
    let (tx, rx) = mpsc::channel();
    let _ = tx.send((provider_id.to_string(), result));
    *slot.rx.borrow_mut() = Some(rx);
}

/// Poll any completed background provider connectivity probe and update the modal UI.
pub(super) fn poll_probe(ui: &SettingsWindow, slot: &ProbeSlot) {
    let finished = {
        let mut guard = slot.rx.borrow_mut();
        match guard.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(result)) => {
                *guard = None;
                Some(result)
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                *guard = None;
                None
            }
            _ => None,
        }
    };
    let Some((probed_id, res)) = finished else {
        return;
    };
    ui.set_mgr_probe_busy(false);
    if ui.get_mgr_selected_provider_id().as_str() != probed_id {
        return;
    }
    ui.set_mgr_probe_status(res.message.into());
    ui.set_mgr_probe_status_level(if res.ok { 1 } else { 3 });
    *slot.fetched_all.borrow_mut() = res.models;
    ui.set_mgr_fetched_filter("".into());
    apply_fetched_filter(ui, &slot.fetched_all.borrow(), "");
}

fn next_unique_model_id(provider: &ProviderConfig, model_name: &str) -> String {
    let base = model_name.trim();
    if !provider.models.iter().any(|m| m.id == base) {
        return base.to_string();
    }
    for idx in 2..1000u32 {
        let candidate = format!("{base}-{idx}");
        if !provider.models.iter().any(|m| m.id == candidate) {
            return candidate;
        }
    }
    format!("{base}-custom")
}

fn format_selection_banner(resolved: Option<ResolvedModel>, role: &str) -> (String, i32) {
    match resolved {
        Some(m) if m.is_ready => (
            format!(
                "已选择{}：[{}] {}（请点「保存并热生效」应用）",
                role, m.provider_name, m.display_name
            ),
            0,
        ),
        Some(m) if !m.provider_enabled => (
            format!(
                "已选择{}：[{}] {}（该服务商已禁用，请在管理弹窗中重新启用）",
                role, m.provider_name, m.display_name
            ),
            0,
        ),
        Some(m) => (
            format!(
                "已选择{}：[{}] {}（请先配置该服务商 API Key 并保存）",
                role, m.provider_name, m.display_name
            ),
            0,
        ),
        None => (
            format!("已取消{}（请点「保存并热生效」应用）", role),
            0,
        ),
    }
}

pub(super) fn bind(ui: &SettingsWindow, save: &ConfigSave, actions: &ActionQueue) -> ProbeSlot {
    let probe_slot: ProbeSlot = Rc::new(ModelProbeState::default());
    {
        let cfg = save.config();
        populate_models_ui(ui, &cfg);
        populate_manager_ui(ui, &cfg, Some(BAILIAN_PROVIDER_ID), -1);
    }

    // Main page: Save models button
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_save_models_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let change = save.edit(|cfg| save_models(&ui, cfg));
            populate_models_ui(&ui, &save.config());
            acts.borrow_mut().push(SettingsAction::Change(change));
        });
    }

    // Main page: Quickstart Bailian API key apply
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_apply_quickstart_bailian_key(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let key = ui.get_quickstart_bailian_key().trim().to_string();
            if key.is_empty() {
                ui.set_status_banner("请先粘贴阿里百炼 API Key（sk-...）".into());
                ui.set_status_banner_level(3);
                return;
            }
            save.edit(|cfg| {
                cfg.models.ensure_invariants();
                if let Some(bailian) = cfg.models.bailian_mut() {
                    bailian.api_key = key;
                    bailian.enabled = true;
                }
                // Fill any unset or unready scenario slots with Bailian's recommended defaults so
                // "立即启用" always leaves the app immediately usable even if a previous provider
                // was deleted or left incomplete.
                let defaults = vrc_core::ModelRegistry::default();
                if !cfg.models.active_speak_asr().is_some_and(|m| m.is_ready) {
                    cfg.models.speak_asr_ref = defaults.speak_asr_ref;
                }
                if !cfg
                    .models
                    .active_speak_translate()
                    .is_some_and(|m| m.is_ready)
                {
                    cfg.models.speak_translate_ref = defaults.speak_translate_ref;
                }
                if !cfg
                    .models
                    .active_translate_live()
                    .is_some_and(|m| m.is_ready)
                {
                    cfg.models.translate_live_ref = defaults.translate_live_ref;
                }
                if !cfg
                    .models
                    .active_translate_cascade_asr()
                    .is_some_and(|m| m.is_ready)
                {
                    cfg.models.translate_cascade_asr_ref = defaults.translate_cascade_asr_ref;
                }
                if !cfg
                    .models
                    .active_translate_cascade_translate()
                    .is_some_and(|m| m.is_ready)
                {
                    cfg.models.translate_cascade_translate_ref =
                        defaults.translate_cascade_translate_ref;
                }
                cfg.models
                    .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
            });
            let cfg = save.config();
            populate_models_ui(&ui, &cfg);
            populate_manager_ui(&ui, &cfg, Some(BAILIAN_PROVIDER_ID), -1);
            emit_models_saved(&save, &acts, Some("已启用阿里百炼推荐模型并保存生效"));
            ui.set_status_banner("已启用阿里百炼推荐模型并保存生效".into());
            ui.set_status_banner_level(1);
        });
    }

    // Main page: Open Model Manager Dialog (optionally pre-filtered by capability)
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let probe_slot_cb = Rc::clone(&probe_slot);
        ui.on_open_model_manager(move |cap_filter| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let cfg = save.config();
            ui.set_mgr_show_add_provider_menu(false);
            ui.set_mgr_editor_open(false);
            ui.set_mgr_detail_viewport_y(0.0);
            ui.set_mgr_probe_status("".into());
            ui.set_mgr_probe_status_level(0);
            reset_probe_state(&ui, &probe_slot_cb);
            populate_manager_ui(&ui, &cfg, None, cap_filter);
            ui.set_show_model_manager_dialog(true);
        });
    }

    // Main page: 5 scenario dropdown selection callbacks
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_select_speak_asr(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cfg = save.config();
            let opt = normalize_opt_ref(ref_id.as_str());
            apply_slot_to_ui(
                &cfg,
                opt.as_deref(),
                ModelCapability::Asr,
                |v| ui.set_speak_asr_ref(v),
                |v| ui.set_speak_asr_label(v),
                |v| ui.set_speak_asr_provider(v),
                |v| ui.set_speak_asr_ready(v),
            );
            let (msg, lvl) = format_selection_banner(
                cfg.models.resolve_for(opt.as_deref(), ModelCapability::Asr),
                "自身识别模型",
            );
            ui.set_status_banner(msg.into());
            ui.set_status_banner_level(lvl);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_select_speak_translate(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cfg = save.config();
            let opt = normalize_opt_ref(ref_id.as_str());
            apply_slot_to_ui(
                &cfg,
                opt.as_deref(),
                ModelCapability::Translate,
                |v| ui.set_speak_translate_ref(v),
                |v| ui.set_speak_translate_label(v),
                |v| ui.set_speak_translate_provider(v),
                |v| ui.set_speak_translate_ready(v),
            );
            let (msg, lvl) = format_selection_banner(
                cfg.models
                    .resolve_for(opt.as_deref(), ModelCapability::Translate),
                "自身翻译模型",
            );
            ui.set_status_banner(msg.into());
            ui.set_status_banner_level(lvl);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_select_translate_live(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cfg = save.config();
            let opt = normalize_opt_ref(ref_id.as_str());
            apply_slot_to_ui(
                &cfg,
                opt.as_deref(),
                ModelCapability::LiveTranslate,
                |v| ui.set_translate_live_ref(v),
                |v| ui.set_translate_live_label(v),
                |v| ui.set_translate_live_provider(v),
                |v| ui.set_translate_live_ready(v),
            );
            let (msg, lvl) = format_selection_banner(
                cfg.models
                    .resolve_for(opt.as_deref(), ModelCapability::LiveTranslate),
                "同传模型",
            );
            ui.set_status_banner(msg.into());
            ui.set_status_banner_level(lvl);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_select_translate_cascade_asr(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cfg = save.config();
            let opt = normalize_opt_ref(ref_id.as_str());
            apply_slot_to_ui(
                &cfg,
                opt.as_deref(),
                ModelCapability::Asr,
                |v| ui.set_translate_cascade_asr_ref(v),
                |v| ui.set_translate_cascade_asr_label(v),
                |v| ui.set_translate_cascade_asr_provider(v),
                |v| ui.set_translate_cascade_asr_ready(v),
            );
            let (msg, lvl) = format_selection_banner(
                cfg.models.resolve_for(opt.as_deref(), ModelCapability::Asr),
                "他人语音识别模型",
            );
            ui.set_status_banner(msg.into());
            ui.set_status_banner_level(lvl);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_select_translate_cascade_mt(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cfg = save.config();
            let opt = normalize_opt_ref(ref_id.as_str());
            apply_slot_to_ui(
                &cfg,
                opt.as_deref(),
                ModelCapability::Translate,
                |v| ui.set_translate_cascade_mt_ref(v),
                |v| ui.set_translate_cascade_mt_label(v),
                |v| ui.set_translate_cascade_mt_provider(v),
                |v| ui.set_translate_cascade_mt_ready(v),
            );
            let (msg, lvl) = format_selection_banner(
                cfg.models
                    .resolve_for(opt.as_deref(), ModelCapability::Translate),
                "他人语音翻译模型",
            );
            ui.set_status_banner(msg.into());
            ui.set_status_banner_level(lvl);
        });
    }

    // Modal: Select provider in left sidebar
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let probe_slot_cb = Rc::clone(&probe_slot);
        ui.on_mgr_select_provider(move |pid| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_mgr_editor_open(false);
            ui.set_mgr_detail_viewport_y(0.0);
            ui.set_mgr_probe_status("".into());
            ui.set_mgr_probe_status_level(0);
            reset_probe_state(&ui, &probe_slot_cb);
            let cap_filter = ui.get_mgr_cap_filter();
            populate_manager_ui(&ui, &save.config(), Some(pid.as_str()), cap_filter);
        });
    }

    // Modal: Add provider from preset
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let probe_slot_cb = Rc::clone(&probe_slot);
        ui.on_mgr_add_provider_preset(move |preset_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let preset = ProviderPreset::from_id(preset_id.as_str());
            let new_id = save.edit(|cfg| {
                let id = cfg.models.next_provider_id(preset.as_id());
                let provider = ProviderConfig::new_from_preset(id.clone(), preset, None);
                cfg.models.providers.push(provider);
                cfg.models.ensure_invariants();
                id
            });
            let cfg = save.config();
            ui.set_mgr_editor_open(false);
            ui.set_mgr_detail_viewport_y(0.0);
            reset_probe_state(&ui, &probe_slot_cb);
            ui.set_mgr_probe_status("已添加新服务商，请填写 Base URL 和 API Key 后保存".into());
            ui.set_mgr_probe_status_level(0);
            refresh_models_page_preserving_draft(&ui, &cfg);
            populate_manager_ui(&ui, &cfg, Some(&new_id), -1);
            emit_models_saved(&save, &acts, None);
        });
    }

    // Modal: Save provider settings (name / enabled / base_url / api_key)
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_mgr_save_provider_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let name = ui.get_mgr_provider_name().trim().to_string();
            let enabled = ui.get_mgr_provider_enabled();
            let base_url = ui.get_mgr_provider_base_url().trim().to_string();
            let api_key = ui.get_mgr_provider_api_key().trim().to_string();

            save.edit(|cfg| {
                if let Some(p) = cfg.models.provider_mut(&pid) {
                    if p.is_bailian() {
                        // Official Bailian uses built-in DashScope endpoints; never overwrite with user input.
                        if p.base_url.trim().is_empty() {
                            p.base_url = BAILIAN_COMPAT_BASE_URL.to_string();
                        }
                    } else {
                        if !name.is_empty() {
                            p.name = name;
                        }
                        p.base_url = base_url;
                    }
                    p.enabled = enabled;
                    p.api_key = api_key;
                }
                cfg.models.ensure_invariants();
                cfg.models
                    .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
            });
            let cfg = save.config();
            let cap_filter = ui.get_mgr_cap_filter();
            refresh_models_page_preserving_draft(&ui, &cfg);
            populate_manager_ui(&ui, &cfg, Some(&pid), cap_filter);
            emit_models_saved(&save, &acts, None);
            ui.set_mgr_probe_status("服务商配置已保存并热生效".into());
            ui.set_mgr_probe_status_level(1);
        });
    }

    // Modal: Delete custom third-party provider
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let probe_slot_cb = Rc::clone(&probe_slot);
        ui.on_mgr_delete_provider_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            if pid == BAILIAN_PROVIDER_ID {
                return;
            }
            save.edit(|cfg| {
                cfg.models.providers.retain(|p| p.id != pid);
                cfg.models.ensure_invariants();
                cfg.models.prune_dangling_refs();
                cfg.models
                    .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
            });
            let cfg = save.config();
            ui.set_mgr_editor_open(false);
            ui.set_mgr_detail_viewport_y(0.0);
            reset_probe_state(&ui, &probe_slot_cb);
            ui.set_mgr_probe_status("已删除该服务商并清理关联模型引用".into());
            ui.set_mgr_probe_status_level(0);
            refresh_models_page_preserving_draft(&ui, &cfg);
            populate_manager_ui(&ui, &cfg, Some(BAILIAN_PROVIDER_ID), -1);
            emit_models_saved(&save, &acts, None);
        });
    }

    // Modal: Test connectivity & fetch /v1/models asynchronously
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let probe_slot_cb = Rc::clone(&probe_slot);
        ui.on_mgr_probe_provider_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let mut snapshot = save
                .config()
                .models
                .provider(&pid)
                .cloned()
                .unwrap_or_default();
            if snapshot.is_bailian() {
                if snapshot.base_url.trim().is_empty() {
                    snapshot.base_url = BAILIAN_COMPAT_BASE_URL.to_string();
                }
            } else {
                snapshot.base_url = ui.get_mgr_provider_base_url().trim().to_string();
            }
            snapshot.api_key = ui.get_mgr_provider_api_key().trim().to_string();

            ui.set_mgr_probe_busy(true);
            ui.set_mgr_probe_status("正在测试连接并拉取模型列表...".into());
            ui.set_mgr_probe_status_level(0);

            let (tx, rx) = mpsc::channel();
            *probe_slot_cb.rx.borrow_mut() = Some(rx);
            std::thread::spawn(move || {
                let res = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(probe_provider(&snapshot)),
                    Err(err) => ProviderProbeResult {
                        ok: false,
                        message: format!("创建异步运行时失败: {err}"),
                        models: Vec::new(),
                    },
                };
                let _ = tx.send((pid, res));
            });
        });
    }

    // Modal: Live search filter over fetched /v1/models list
    {
        let ui_weak = ui.as_weak();
        let probe_slot_cb = Rc::clone(&probe_slot);
        ui.on_mgr_fetched_filter_changed(move |query| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_fetched_filter(&ui, &probe_slot_cb.fetched_all.borrow(), query.as_str());
        });
    }

    // Modal: Capability filter changed
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_mgr_cap_filter_changed(move |cap| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            if let Some(p) = save.config().models.provider(&pid) {
                populate_manager_models_list(&ui, p, cap);
            }
        });
    }

    // Modal: Start adding a new model
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_mgr_start_add_model(move |default_cap| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let cfg = save.config();
            let Some(provider) = cfg.models.provider(&pid) else {
                return;
            };
            let cap = if default_cap >= 0 {
                ModelCapability::from_ui_index(default_cap)
            } else {
                ModelCapability::Asr
            };
            open_inline_editor_for_new(&ui, provider, cap, "");
        });
    }

    // Modal: Quick-pick a model returned by GET /models
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_mgr_pick_fetched_model(move |model_name| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let cfg = save.config();
            let Some(provider) = cfg.models.provider(&pid) else {
                return;
            };
            let cap = guess_capability_from_model_name(model_name.as_str());
            open_inline_editor_for_new(&ui, provider, cap, model_name.as_str());
        });
    }

    // Modal: Start editing an existing model
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_mgr_start_edit_model(move |model_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let cfg = save.config();
            let Some(provider) = cfg.models.provider(&pid) else {
                return;
            };
            let Some(model) = provider.models.iter().find(|m| m.id == model_id.as_str()) else {
                return;
            };
            // Built-in recommended models are pre-tuned and non-editable.
            if model.builtin {
                return;
            }
            ui.set_mgr_editor_open(true);
            ui.set_mgr_editor_is_new(false);
            ui.set_mgr_editor_model_id(model.id.as_str().into());
            ui.set_mgr_editor_capability(model.capability.as_ui_index());
            ui.set_mgr_editor_protocol_id(model.protocol.as_id().into());
            ui.set_mgr_editor_protocol_hint(model.protocol.description().into());
            ui.set_mgr_editor_model_name(model.model_name.as_str().into());
            ui.set_mgr_editor_display_name(model.display_name.as_str().into());
            ui.set_mgr_editor_endpoint_override(model.endpoint_override.as_str().into());
            ui.set_mgr_editor_disable_thinking(model.disable_thinking);
            ui.set_mgr_editor_show_advanced(!model.endpoint_override.trim().is_empty());
        });
    }

    // Modal: Editor capability changed -> constrain protocol to valid choices
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_mgr_editor_capability_changed(move |cap_idx| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cap = ModelCapability::from_ui_index(cap_idx);
            ui.set_mgr_editor_capability(cap.as_ui_index());
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let preset = save
                .config()
                .models
                .provider(&pid)
                .map(|p| p.preset)
                .unwrap_or(ProviderPreset::OpenAiCompatible);
            let current_proto = ModelProtocol::from_id(ui.get_mgr_editor_protocol_id().as_str());
            let next_proto = match current_proto {
                Some(p) if p.capability() == cap => p,
                _ => ModelProtocol::default_for(preset, cap),
            };
            ui.set_mgr_editor_protocol_id(next_proto.as_id().into());
            ui.set_mgr_editor_protocol_hint(next_proto.description().into());
        });
    }

    // Modal: Editor protocol changed
    {
        let ui_weak = ui.as_weak();
        ui.on_mgr_editor_protocol_changed(move |proto_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Some(proto) = ModelProtocol::from_id(proto_id.as_str()) {
                ui.set_mgr_editor_protocol_id(proto.as_id().into());
                ui.set_mgr_editor_protocol_hint(proto.description().into());
            }
        });
    }

    // Modal: Save new/edited model entry
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_mgr_save_model_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let model_name = ui.get_mgr_editor_model_name().trim().to_string();
            if model_name.is_empty() {
                ui.set_mgr_probe_status("请填写模型名称（Model ID）".into());
                ui.set_mgr_probe_status_level(3);
                return;
            }
            let cap = ModelCapability::from_ui_index(ui.get_mgr_editor_capability());
            let protocol = ModelProtocol::from_id(ui.get_mgr_editor_protocol_id().as_str())
                .filter(|p| p.capability() == cap)
                .unwrap_or_else(|| ModelProtocol::default_for(ProviderPreset::Custom, cap));
            let display_name = ui.get_mgr_editor_display_name().trim().to_string();
            let endpoint_override = ui.get_mgr_editor_endpoint_override().trim().to_string();
            let disable_thinking = ui.get_mgr_editor_disable_thinking();
            let is_new = ui.get_mgr_editor_is_new();
            let editing_id = ui.get_mgr_editor_model_id().to_string();

            save.edit(|cfg| {
                if let Some(provider) = cfg.models.provider_mut(&pid) {
                    if is_new {
                        let id = next_unique_model_id(provider, &model_name);
                        provider.models.push(ModelConfig {
                            id,
                            capability: protocol.capability(),
                            model_name: model_name.clone(),
                            display_name,
                            protocol,
                            endpoint_override,
                            disable_thinking,
                            description: String::new(),
                            builtin: false,
                        });
                    } else if let Some(existing) =
                        provider.models.iter_mut().find(|m| m.id == editing_id)
                    {
                        if existing.builtin {
                            return;
                        }
                        existing.capability = protocol.capability();
                        existing.model_name = model_name.clone();
                        existing.display_name = display_name;
                        existing.protocol = protocol;
                        existing.endpoint_override = endpoint_override;
                        existing.disable_thinking = disable_thinking;
                    }
                }
                cfg.models.ensure_invariants();
                cfg.models.prune_dangling_refs();
                cfg.models
                    .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
            });

            let cfg = save.config();
            let cap_filter = ui.get_mgr_cap_filter();
            let unsaved_provider = cfg
                .models
                .provider(&pid)
                .is_some_and(|p| has_unsaved_provider_draft(&ui, p));
            ui.set_mgr_editor_open(false);
            if unsaved_provider {
                ui.set_mgr_probe_status(
                    format!(
                        "已保存模型 {model_name}（上方服务商连接配置尚未保存，请记得点击「保存服务商设置」）"
                    )
                    .into(),
                );
            } else {
                ui.set_mgr_probe_status(format!("已保存模型 {model_name}").into());
            }
            ui.set_mgr_probe_status_level(1);
            refresh_models_page_preserving_draft(&ui, &cfg);
            refresh_manager_models_preserving_provider_draft(&ui, &cfg, &pid, cap_filter);
            emit_models_saved(&save, &acts, None);
        });
    }

    // Modal: Cancel inline model edit
    {
        let ui_weak = ui.as_weak();
        ui.on_mgr_cancel_model_edit(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_mgr_editor_open(false);
            }
        });
    }

    // Modal: Delete a custom model entry
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_mgr_delete_model(move |model_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            save.edit(|cfg| {
                if let Some(provider) = cfg.models.provider_mut(&pid) {
                    provider
                        .models
                        .retain(|m| m.id != model_id.as_str() || m.builtin);
                }
                cfg.models.prune_dangling_refs();
                cfg.models
                    .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
            });
            let cfg = save.config();
            let cap_filter = ui.get_mgr_cap_filter();
            let unsaved_provider = cfg
                .models
                .provider(&pid)
                .is_some_and(|p| has_unsaved_provider_draft(&ui, p));
            ui.set_mgr_editor_open(false);
            if unsaved_provider {
                ui.set_mgr_probe_status(
                    "已删除模型（上方服务商连接配置尚未保存，请记得点击「保存服务商设置」）"
                        .into(),
                );
            } else {
                ui.set_mgr_probe_status("已删除模型".into());
            }
            ui.set_mgr_probe_status_level(0);
            refresh_models_page_preserving_draft(&ui, &cfg);
            refresh_manager_models_preserving_provider_draft(&ui, &cfg, &pid, cap_filter);
            emit_models_saved(&save, &acts, None);
        });
    }

    // Callback: Open Aliyun Bailian API Key console page in system default browser
    {
        let ui_weak = ui.as_weak();
        ui.on_open_bailian_console(move || {
            match std::process::Command::new("rundll32.exe")
                .args(["url.dll,FileProtocolHandler", BAILIAN_API_KEY_URL])
                .spawn()
            {
                Ok(_) => {
                    info!(
                        url = BAILIAN_API_KEY_URL,
                        "Opened Aliyun Bailian API Key page in browser"
                    );
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner("已在默认浏览器打开阿里云百炼 API-KEY 页面".into());
                        ui.set_status_banner_level(1);
                    }
                }
                Err(err) => {
                    warn!(%err, "Failed to open Aliyun Bailian URL in browser");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(format!("打开浏览器失败: {err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            }
        });
    }

    probe_slot
}
