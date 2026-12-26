//! Settings Models tab & Model Manager dialog: multi-provider CRUD, quickstart, and live connection probes.

use std::cell::RefCell;
use std::collections::HashMap;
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

/// Unsaved provider connection form inputs staged in memory while switching between providers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderConnectionDraft {
    name: String,
    enabled: bool,
    base_url: String,
    api_key: String,
}

/// Unsaved inline model editor state staged in memory while switching between providers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelEditorDraft {
    is_new: bool,
    model_id: String,
    capability: i32,
    protocol_id: String,
    protocol_hint: String,
    model_name: String,
    display_name: String,
    endpoint_override: String,
    disable_thinking: bool,
    show_advanced: bool,
    error: String,
}

/// Per-provider staged drafts kept for the lifetime of an open Model Manager dialog session.
#[derive(Default)]
struct ManagerDrafts {
    connection: HashMap<String, ProviderConnectionDraft>,
    editor: HashMap<String, ModelEditorDraft>,
}

impl ManagerDrafts {
    fn clear(&mut self) {
        self.connection.clear();
        self.editor.clear();
    }

    fn remove_provider(&mut self, provider_id: &str) {
        self.connection.remove(provider_id);
        self.editor.remove(provider_id);
    }

    fn has_staged_changes(&self, provider: &ProviderConfig) -> bool {
        self.editor.contains_key(&provider.id)
            || self
                .connection
                .get(&provider.id)
                .is_some_and(|d| connection_draft_has_unsaved_changes(d, provider))
    }
}

type ManagerDraftStore = Rc<RefCell<ManagerDrafts>>;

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
/// provider/model edits. Since main-page selections auto-save immediately, `populate_models_ui`
/// is always the single source of truth.
fn refresh_models_page(ui: &SettingsWindow, cfg: &AppConfig) {
    populate_models_ui(ui, cfg);
}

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
            } else {
                "待填 Key"
            };
            ProviderListItem {
                id: p.id.as_str().into(),
                name: display_name.into(),
                is_bailian: p.is_bailian(),
                ready,
                enabled: p.enabled,
                model_count: p.models.len() as i32,
                status_hint: status_hint.into(),
            }
        })
        .collect()
}

/// Applies a staged [`ModelEditorDraft`] back into the Slint inline editor properties.
fn apply_editor_draft_to_ui(ui: &SettingsWindow, draft: &ModelEditorDraft) {
    ui.set_mgr_editor_open(true);
    ui.set_mgr_editor_is_new(draft.is_new);
    ui.set_mgr_editor_model_id(draft.model_id.as_str().into());
    ui.set_mgr_editor_capability(draft.capability);
    ui.set_mgr_editor_protocol_id(draft.protocol_id.as_str().into());
    ui.set_mgr_editor_protocol_hint(draft.protocol_hint.as_str().into());
    ui.set_mgr_editor_model_name(draft.model_name.as_str().into());
    ui.set_mgr_editor_display_name(draft.display_name.as_str().into());
    ui.set_mgr_editor_endpoint_override(draft.endpoint_override.as_str().into());
    ui.set_mgr_editor_disable_thinking(draft.disable_thinking);
    ui.set_mgr_editor_show_advanced(draft.show_advanced);
    ui.set_mgr_editor_error(draft.error.as_str().into());
}

fn populate_manager_ui(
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
            restored_connection = connection_draft_has_unsaved_changes(draft, p);
        } else {
            ui.set_mgr_provider_name(p.name.as_str().into());
            ui.set_mgr_provider_enabled(p.enabled);
            ui.set_mgr_provider_base_url(p.base_url.as_str().into());
            ui.set_mgr_provider_api_key(p.api_key.as_str().into());
        }
        populate_manager_models_list(ui, p, cap_filter);

        if sync_editor_from_draft {
            let valid_editor = drafts.editor.get(target_id).filter(|d| {
                d.is_new
                    || p.models
                        .iter()
                        .any(|m| m.id == d.model_id && !m.builtin)
            });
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
fn refresh_manager_models_preserving_provider_draft(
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
    ui.set_mgr_editor_error("".into());
}

fn normalize_opt_ref(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Applies a [`ProviderConnectionDraft`] to a persisted [`ProviderConfig`], respecting Bailian's
/// immutable built-in endpoint and ignoring blank provider names.
fn apply_connection_draft(provider: &mut ProviderConfig, draft: &ProviderConnectionDraft) {
    if provider.is_bailian() {
        // Official Bailian uses built-in DashScope endpoints; never overwrite with user input.
        if provider.base_url.trim().is_empty() {
            provider.base_url = BAILIAN_COMPAT_BASE_URL.to_string();
        }
    } else {
        let trimmed_name = draft.name.trim();
        if !trimmed_name.is_empty() {
            provider.name = trimmed_name.to_string();
        }
        provider.base_url = draft.base_url.trim().to_string();
    }
    provider.enabled = draft.enabled;
    provider.api_key = draft.api_key.trim().to_string();
}

/// Captures the current modal provider connection form inputs as a [`ProviderConnectionDraft`].
fn capture_connection_draft(ui: &SettingsWindow) -> ProviderConnectionDraft {
    ProviderConnectionDraft {
        name: ui.get_mgr_provider_name().to_string(),
        enabled: ui.get_mgr_provider_enabled(),
        base_url: ui.get_mgr_provider_base_url().to_string(),
        api_key: ui.get_mgr_provider_api_key().to_string(),
    }
}

/// Returns `true` if the raw draft differs from `provider` in any way worth staging across tab switches.
fn connection_draft_differs_raw(
    draft: &ProviderConnectionDraft,
    provider: &ProviderConfig,
) -> bool {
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

/// Returns `true` if `draft` has effective unsaved changes compared to persisted `provider`.
fn connection_draft_has_unsaved_changes(
    draft: &ProviderConnectionDraft,
    provider: &ProviderConfig,
) -> bool {
    if draft.enabled != provider.enabled || draft.api_key.trim() != provider.api_key.trim() {
        return true;
    }
    if !provider.is_bailian() {
        let draft_name = draft.name.trim();
        if !draft_name.is_empty() && draft_name != provider.name.trim() {
            return true;
        }
        if draft.base_url.trim() != provider.base_url.trim() {
            return true;
        }
    }
    false
}

/// Stashes the currently selected provider's connection and inline model editor drafts so switching
/// to another provider (e.g. to copy a URL, key, or model name) preserves in-progress edits.
fn stash_current_provider_drafts(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    drafts: &mut ManagerDrafts,
) {
    let pid = ui.get_mgr_selected_provider_id().to_string();
    let Some(provider) = cfg.models.provider(&pid) else {
        return;
    };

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

/// Persists the modal provider connection draft (name / enabled / base_url / api_key),
/// refreshes both the main models page and modal state, and emits [`SettingsChange::ModelsSaved`].
fn save_provider_draft(
    ui: &SettingsWindow,
    save: &ConfigSave,
    actions: &ActionQueue,
    drafts: &ManagerDraftStore,
    banner_message: Option<&'static str>,
) {
    let pid = ui.get_mgr_selected_provider_id().to_string();
    let draft = capture_connection_draft(ui);

    save.edit(|cfg| {
        if let Some(p) = cfg.models.provider_mut(&pid) {
            apply_connection_draft(p, &draft);
        }
        cfg.models.ensure_invariants();
        cfg.models
            .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
    });
    drafts.borrow_mut().connection.remove(&pid);
    let cfg = save.config();
    let cap_filter = ui.get_mgr_cap_filter();
    refresh_models_page(ui, &cfg);
    populate_manager_ui(ui, &cfg, Some(&pid), cap_filter, &drafts.borrow(), false);
    emit_models_saved(save, actions, banner_message);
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
    connection_draft_has_unsaved_changes(&capture_connection_draft(ui), provider)
}

/// Persists a main-page scenario model dropdown change immediately and triggers hot-reload.
fn apply_slot_selection(
    ui: &SettingsWindow,
    save: &ConfigSave,
    actions: &ActionQueue,
    ref_id: &str,
    cap: ModelCapability,
    role: &str,
    slot_mut: impl FnOnce(&mut vrc_core::ModelRegistry) -> &mut Option<String>,
) {
    let opt = normalize_opt_ref(ref_id);
    let changed = save.edit(|cfg| {
        let slot = slot_mut(&mut cfg.models);
        if *slot == opt {
            return false;
        }
        *slot = opt.clone();
        cfg.models.prune_dangling_refs();
        cfg.models
            .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
        true
    });
    let cfg = save.config();
    populate_models_ui(ui, &cfg);
    if !changed {
        return;
    }
    let (msg, lvl) = format_selection_banner(cfg.models.resolve_for(opt.as_deref(), cap), role);
    ui.set_status_banner(msg.into());
    ui.set_status_banner_level(lvl);
    emit_models_saved(save, actions, None);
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

/// Returns `true` if `provider` already has another model with the same capability
/// and wire `model_name` (trimmed, ASCII case-insensitive).
///
/// When editing an existing model, pass `exclude_id = Some(editing_id)` so the model
/// does not conflict with itself.
fn has_duplicate_model(
    provider: &ProviderConfig,
    capability: ModelCapability,
    model_name: &str,
    exclude_id: Option<&str>,
) -> bool {
    let target = model_name.trim();
    if target.is_empty() {
        return false;
    }
    provider.models.iter().any(|m| {
        if let Some(ex) = exclude_id
            && m.id == ex
        {
            return false;
        }
        m.capability == capability && m.model_name.trim().eq_ignore_ascii_case(target)
    })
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
                "已切换{}：[{}] {}（已保存并热生效）",
                role, m.provider_name, m.display_name
            ),
            1,
        ),
        Some(m) if !m.provider_enabled => (
            format!(
                "已选择{}：[{}] {}（已保存，但该服务商已禁用，请在管理弹窗中重新启用）",
                role, m.provider_name, m.display_name
            ),
            0,
        ),
        Some(m) => (
            format!(
                "已选择{}：[{}] {}（已保存，请先在管理弹窗中配置该服务商 API Key）",
                role, m.provider_name, m.display_name
            ),
            0,
        ),
        None => (format!("已取消{}（已保存并热生效）", role), 1),
    }
}

pub(super) fn bind(ui: &SettingsWindow, save: &ConfigSave, actions: &ActionQueue) -> ProbeSlot {
    let probe_slot: ProbeSlot = Rc::new(ModelProbeState::default());
    let drafts: ManagerDraftStore = Rc::new(RefCell::new(ManagerDrafts::default()));
    {
        let cfg = save.config();
        populate_models_ui(ui, &cfg);
        populate_manager_ui(
            ui,
            &cfg,
            Some(BAILIAN_PROVIDER_ID),
            -1,
            &drafts.borrow(),
            false,
        );
    }

    // Main page: Quickstart Bailian API key apply
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let drafts = Rc::clone(&drafts);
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
            drafts.borrow_mut().remove_provider(BAILIAN_PROVIDER_ID);
            let cfg = save.config();
            populate_models_ui(&ui, &cfg);
            populate_manager_ui(
                &ui,
                &cfg,
                Some(BAILIAN_PROVIDER_ID),
                -1,
                &drafts.borrow(),
                false,
            );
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
        let drafts = Rc::clone(&drafts);
        ui.on_open_model_manager(move |cap_filter| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let cfg = save.config();
            drafts.borrow_mut().clear();
            ui.set_mgr_show_add_provider_menu(false);
            ui.set_mgr_editor_open(false);
            ui.set_mgr_detail_viewport_y(0.0);
            ui.set_mgr_probe_status("".into());
            ui.set_mgr_probe_status_level(0);
            reset_probe_state(&ui, &probe_slot_cb);
            populate_manager_ui(&ui, &cfg, None, cap_filter, &drafts.borrow(), true);
            ui.set_show_model_manager_dialog(true);
        });
    }

    // Main page: 5 scenario dropdown selection callbacks + translate mode switch (all auto-save & hot-reload)
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_select_speak_asr(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_slot_selection(
                &ui,
                &save,
                &acts,
                ref_id.as_str(),
                ModelCapability::Asr,
                "自身识别模型",
                |m| &mut m.speak_asr_ref,
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_select_speak_translate(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_slot_selection(
                &ui,
                &save,
                &acts,
                ref_id.as_str(),
                ModelCapability::Translate,
                "自身翻译模型",
                |m| &mut m.speak_translate_ref,
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_select_translate_mode(move |mode_idx| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let next_mode = if mode_idx == 1 {
                TranslateMode::CascadeAsrMt
            } else {
                TranslateMode::LiveTranslate
            };
            let changed = save.edit(|cfg| {
                if cfg.translate_provider.mode == next_mode {
                    return false;
                }
                cfg.translate_provider.mode = next_mode;
                cfg.models
                    .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
                true
            });
            ui.set_translate_mode(if next_mode == TranslateMode::CascadeAsrMt {
                1
            } else {
                0
            });
            if !changed {
                return;
            }
            let banner = match next_mode {
                TranslateMode::LiveTranslate => "已切换为「同传模式」（已保存并热生效）",
                TranslateMode::CascadeAsrMt => "已切换为「先转文字后翻译模式」（已保存并热生效）",
            };
            ui.set_status_banner(banner.into());
            ui.set_status_banner_level(1);
            emit_models_saved(&save, &acts, None);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_select_translate_live(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_slot_selection(
                &ui,
                &save,
                &acts,
                ref_id.as_str(),
                ModelCapability::LiveTranslate,
                "同传模型",
                |m| &mut m.translate_live_ref,
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_select_translate_cascade_asr(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_slot_selection(
                &ui,
                &save,
                &acts,
                ref_id.as_str(),
                ModelCapability::Asr,
                "他人语音识别模型",
                |m| &mut m.translate_cascade_asr_ref,
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_select_translate_cascade_mt(move |ref_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_slot_selection(
                &ui,
                &save,
                &acts,
                ref_id.as_str(),
                ModelCapability::Translate,
                "他人语音翻译模型",
                |m| &mut m.translate_cascade_translate_ref,
            );
        });
    }

    // Modal: Select provider in left sidebar
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let probe_slot_cb = Rc::clone(&probe_slot);
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_select_provider(move |pid| {
            let Some(ui) = ui_weak.upgrade() else { return };
            // Clicking the already-selected provider is a no-op so in-progress inputs stay intact.
            if ui.get_mgr_selected_provider_id().as_str() == pid.as_str() {
                return;
            }
            let cfg = save.config();
            stash_current_provider_drafts(&ui, &cfg, &mut drafts.borrow_mut());
            ui.set_mgr_detail_viewport_y(0.0);
            ui.set_mgr_probe_status("".into());
            ui.set_mgr_probe_status_level(0);
            reset_probe_state(&ui, &probe_slot_cb);
            let cap_filter = ui.get_mgr_cap_filter();
            let (restored_conn, restored_editor) = populate_manager_ui(
                &ui,
                &cfg,
                Some(pid.as_str()),
                cap_filter,
                &drafts.borrow(),
                true,
            );
            if restored_conn {
                ui.set_mgr_probe_status(
                    "已恢复暂存的连接配置（尚未保存，请记得点击「保存服务商设置」）".into(),
                );
                ui.set_mgr_probe_status_level(0);
            } else if restored_editor {
                ui.set_mgr_probe_status("已恢复暂存的模型编辑内容".into());
                ui.set_mgr_probe_status_level(0);
            }
        });
    }

    // Modal: Add provider from preset
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let probe_slot_cb = Rc::clone(&probe_slot);
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_add_provider_preset(move |preset_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            // Preserve any unsaved edits on the current provider before switching to the new one.
            stash_current_provider_drafts(&ui, &save.config(), &mut drafts.borrow_mut());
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
            refresh_models_page(&ui, &cfg);
            populate_manager_ui(&ui, &cfg, Some(&new_id), -1, &drafts.borrow(), true);
            emit_models_saved(&save, &acts, None);
        });
    }

    // Modal: Save provider settings (name / enabled / base_url / api_key)
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_save_provider_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            save_provider_draft(&ui, &save, &acts, &drafts, None);
            ui.set_mgr_probe_status("服务商配置已保存并热生效".into());
            ui.set_mgr_probe_status_level(1);
        });
    }

    // Modal: Close ("完成并返回" or backdrop) — auto-save unsaved provider connection edits
    // across both the currently selected provider and any staged providers.
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_close_requested(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            {
                let cfg = save.config();
                stash_current_provider_drafts(&ui, &cfg, &mut drafts.borrow_mut());
            }
            let pending_saves: Vec<(String, ProviderConnectionDraft)> = {
                let cfg = save.config();
                drafts
                    .borrow()
                    .connection
                    .iter()
                    .filter_map(|(pid, draft)| {
                        let p = cfg.models.provider(pid)?;
                        connection_draft_has_unsaved_changes(draft, p)
                            .then(|| (pid.clone(), draft.clone()))
                    })
                    .collect()
            };
            if !pending_saves.is_empty() {
                save.edit(|cfg| {
                    for (pid, draft) in &pending_saves {
                        if let Some(p) = cfg.models.provider_mut(pid) {
                            apply_connection_draft(p, draft);
                        }
                    }
                    cfg.models.ensure_invariants();
                    cfg.models
                        .sync_legacy_configs(&mut cfg.speak_provider, &mut cfg.translate_provider);
                });
                let cfg = save.config();
                refresh_models_page(&ui, &cfg);
                emit_models_saved(&save, &acts, Some("已自动保存服务商设置"));
                ui.set_mgr_probe_status("服务商配置已保存并热生效".into());
                ui.set_mgr_probe_status_level(1);
            }
            drafts.borrow_mut().clear();
            ui.set_mgr_show_add_provider_menu(false);
            ui.set_mgr_editor_open(false);
            ui.set_mgr_editor_error("".into());
            ui.set_show_model_manager_dialog(false);
        });
    }

    // Modal: Delete custom third-party provider
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let probe_slot_cb = Rc::clone(&probe_slot);
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_delete_provider_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            if pid == BAILIAN_PROVIDER_ID {
                return;
            }
            drafts.borrow_mut().remove_provider(&pid);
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
            refresh_models_page(&ui, &cfg);
            populate_manager_ui(
                &ui,
                &cfg,
                Some(BAILIAN_PROVIDER_ID),
                -1,
                &drafts.borrow(),
                true,
            );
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
            ui.set_mgr_editor_error("".into());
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
            ui.set_mgr_editor_error("".into());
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
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_save_model_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            let model_name = ui.get_mgr_editor_model_name().trim().to_string();
            if model_name.is_empty() {
                let msg = "请填写模型名称（Model ID）";
                ui.set_mgr_editor_error(msg.into());
                ui.set_mgr_probe_status(msg.into());
                ui.set_mgr_probe_status_level(3);
                return;
            }
            let cap = ModelCapability::from_ui_index(ui.get_mgr_editor_capability());
            let protocol = ModelProtocol::from_id(ui.get_mgr_editor_protocol_id().as_str())
                .filter(|p| p.capability() == cap)
                .unwrap_or_else(|| ModelProtocol::default_for(ProviderPreset::Custom, cap));
            let effective_cap = protocol.capability();
            let display_name = ui.get_mgr_editor_display_name().trim().to_string();
            let endpoint_override = ui.get_mgr_editor_endpoint_override().trim().to_string();
            let disable_thinking = ui.get_mgr_editor_disable_thinking();
            let is_new = ui.get_mgr_editor_is_new();
            let editing_id = ui.get_mgr_editor_model_id().to_string();

            // Prevent saving a duplicate model with the same capability & wire model name under this provider.
            let duplicate = save.config().models.provider(&pid).is_some_and(|provider| {
                let exclude = (!is_new).then_some(editing_id.as_str());
                has_duplicate_model(provider, effective_cap, &model_name, exclude)
            });
            if duplicate {
                let cap_label = effective_cap.display_label();
                let msg =
                    format!("该服务商下已存在{cap_label}模型「{model_name}」，请勿重复添加");
                ui.set_mgr_editor_error(msg.as_str().into());
                ui.set_mgr_probe_status(msg.into());
                ui.set_mgr_probe_status_level(3);
                return;
            }

            save.edit(|cfg| {
                if let Some(provider) = cfg.models.provider_mut(&pid) {
                    if is_new {
                        let id = next_unique_model_id(provider, &model_name);
                        provider.models.push(ModelConfig {
                            id,
                            capability: effective_cap,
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
                        existing.capability = effective_cap;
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

            drafts.borrow_mut().editor.remove(&pid);
            let cfg = save.config();
            let cap_filter = ui.get_mgr_cap_filter();
            let unsaved_provider = cfg
                .models
                .provider(&pid)
                .is_some_and(|p| has_unsaved_provider_draft(&ui, p));
            ui.set_mgr_editor_open(false);
            ui.set_mgr_editor_error("".into());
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
            refresh_models_page(&ui, &cfg);
            refresh_manager_models_preserving_provider_draft(
                &ui,
                &cfg,
                &pid,
                cap_filter,
                &drafts.borrow(),
            );
            emit_models_saved(&save, &acts, None);
        });
    }

    // Modal: Cancel inline model edit
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_cancel_model_edit(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let pid = ui.get_mgr_selected_provider_id().to_string();
                let removed = drafts.borrow_mut().editor.remove(&pid).is_some();
                ui.set_mgr_editor_open(false);
                ui.set_mgr_editor_error("".into());
                if removed {
                    ui.set_mgr_providers(ModelRc::from(Rc::new(VecModel::from(
                        build_provider_list_items(&save.config(), &drafts.borrow()),
                    ))));
                }
            }
        });
    }

    // Modal: Delete a custom model entry
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        let drafts = Rc::clone(&drafts);
        ui.on_mgr_delete_model(move |model_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pid = ui.get_mgr_selected_provider_id().to_string();
            drafts.borrow_mut().editor.remove(&pid);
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
            refresh_models_page(&ui, &cfg);
            refresh_manager_models_preserving_provider_draft(
                &ui,
                &cfg,
                &pid,
                cap_filter,
                &drafts.borrow(),
            );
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
