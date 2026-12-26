//! Main-page readiness indicators, scenario choices and Translate mode.
use super::Context;
use std::rc::Rc;
use vrc_core::{
    AppConfig, ModelCapability, ModelProtocol, ModelSlot, ResolvedModel, TranslateMode,
};
use vrc_render::{ModelOptionRow, ModelRc, SettingsWindow, SharedString, VecModel};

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

fn describe_slot(cfg: &AppConfig, slot: ModelSlot) -> (String, String, String, bool) {
    let Some(resolved) = cfg.models.resolve_slot(slot) else {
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
    slot: ModelSlot,
    set_ref: impl FnOnce(SharedString),
    set_label: impl FnOnce(SharedString),
    set_provider: impl FnOnce(SharedString),
    set_ready: impl FnOnce(bool),
) {
    let (r, l, p, ready) = describe_slot(cfg, slot);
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

pub(super) fn populate_models_ui(ui: &SettingsWindow, cfg: &AppConfig) {
    populate_models_overview_and_options(ui, cfg);

    apply_slot_to_ui(
        cfg,
        ModelSlot::SpeakAsr,
        |v| ui.set_speak_asr_ref(v),
        |v| ui.set_speak_asr_label(v),
        |v| ui.set_speak_asr_provider(v),
        |v| ui.set_speak_asr_ready(v),
    );
    apply_slot_to_ui(
        cfg,
        ModelSlot::SpeakTranslate,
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
        ModelSlot::TranslateLive,
        |v| ui.set_translate_live_ref(v),
        |v| ui.set_translate_live_label(v),
        |v| ui.set_translate_live_provider(v),
        |v| ui.set_translate_live_ready(v),
    );
    apply_slot_to_ui(
        cfg,
        ModelSlot::TranslateCascadeAsr,
        |v| ui.set_translate_cascade_asr_ref(v),
        |v| ui.set_translate_cascade_asr_label(v),
        |v| ui.set_translate_cascade_asr_provider(v),
        |v| ui.set_translate_cascade_asr_ready(v),
    );
    apply_slot_to_ui(
        cfg,
        ModelSlot::TranslateCascadeMt,
        |v| ui.set_translate_cascade_mt_ref(v),
        |v| ui.set_translate_cascade_mt_label(v),
        |v| ui.set_translate_cascade_mt_provider(v),
        |v| ui.set_translate_cascade_mt_ready(v),
    );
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

fn selection(ctx: &Context, slot: ModelSlot, role: &'static str) -> impl Fn(SharedString) + use<> {
    ctx.on_arg(move |ctx, ui, reference: SharedString| {
        let result = ctx.commit(None, |models| {
            models.select_model(slot, Some(reference.as_str()))
        });
        // A rejected selection must restore the actual binding in the picker.
        let cfg = ctx.save.config();
        populate_models_ui(ui, &cfg);
        match result {
            Ok((_, true)) => {
                let (message, level) = format_selection_banner(cfg.models.resolve_slot(slot), role);
                ui.set_status_banner(message.into());
                ui.set_status_banner_level(level);
            }
            Ok((_, false)) => {}
            Err(err) => Context::show_banner_error(ui, &err),
        }
    })
}

pub(super) fn bind(ui: &SettingsWindow, ctx: &Context) {
    ui.on_select_speak_asr(selection(ctx, ModelSlot::SpeakAsr, "自身识别模型"));
    ui.on_select_speak_translate(selection(ctx, ModelSlot::SpeakTranslate, "自身翻译模型"));
    ui.on_select_translate_live(selection(ctx, ModelSlot::TranslateLive, "同传模型"));
    ui.on_select_translate_cascade_asr(selection(
        ctx,
        ModelSlot::TranslateCascadeAsr,
        "他人语音识别模型",
    ));
    ui.on_select_translate_cascade_mt(selection(
        ctx,
        ModelSlot::TranslateCascadeMt,
        "他人语音翻译模型",
    ));
    ui.on_select_translate_mode(ctx.on_arg(|ctx, ui, index| {
        let mode = if index == 1 {
            TranslateMode::CascadeAsrMt
        } else {
            TranslateMode::LiveTranslate
        };
        ui.set_translate_mode(i32::from(mode == TranslateMode::CascadeAsrMt));
        if ctx.set_mode(mode) {
            let message = match mode {
                TranslateMode::LiveTranslate => "已切换为「同传模式」（已保存并热生效）",
                TranslateMode::CascadeAsrMt => "已切换为「先转文字后翻译模式」（已保存并热生效）",
            };
            ui.set_status_banner(message.into());
            ui.set_status_banner_level(1);
        }
    }));
}
