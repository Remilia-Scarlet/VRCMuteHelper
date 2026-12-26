//! Asynchronous discovery runs against a temporary connection, never the persisted catalog.
use super::{Context, drafts::capture_connection_draft};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use vrc_render::{ModelRc, SettingsWindow, SharedString, VecModel};
use vrc_speech::{ProviderProbeResult, probe_provider};

/// Maximum fetched model rows materialized into Slint at once (search runs over the full list).
const MAX_VISIBLE_FETCHED_MODELS: usize = 100;
/// Shared background probe receiver and full fetched-model cache for live search filtering.
#[derive(Default)]
pub(in crate::settings_desktop) struct ModelProbeState {
    rx: RefCell<Option<mpsc::Receiver<(String, ProviderProbeResult)>>>,
    fetched_all: RefCell<Vec<String>>,
}

pub(in crate::settings_desktop) type ProbeSlot = Rc<ModelProbeState>;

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
pub(super) fn reset_probe_state(ui: &SettingsWindow, slot: &ProbeSlot) {
    *slot.rx.borrow_mut() = None;
    slot.fetched_all.borrow_mut().clear();
    ui.set_mgr_probe_busy(false);
    ui.set_mgr_fetched_filter("".into());
    ui.set_mgr_fetched_viewport_y(0.0);
    ui.set_mgr_fetched_total_count(0);
    ui.set_mgr_fetched_models(ModelRc::from(Rc::new(VecModel::<SharedString>::default())));
}
#[cfg(test)]
pub(in crate::settings_desktop) fn inject_probe_result_for_test(
    slot: &ProbeSlot,
    provider_id: &str,
    result: ProviderProbeResult,
) {
    let (tx, rx) = mpsc::channel();
    let _ = tx.send((provider_id.to_string(), result));
    *slot.rx.borrow_mut() = Some(rx);
}

/// Poll any completed background provider connectivity probe and update the modal UI.
pub(in crate::settings_desktop) fn poll_probe(ui: &SettingsWindow, slot: &ProbeSlot) {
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

pub(super) fn bind(ui: &SettingsWindow, ctx: &Context) {
    ui.on_mgr_probe_provider_clicked(ctx.on(|ctx, ui| {
        let pid = ui.get_mgr_selected_provider_id().to_string();
        let Some(mut snapshot) = ctx.save.config().models.provider(&pid).cloned() else {
            return;
        };
        capture_connection_draft(ui).apply_to(&mut snapshot);
        ui.set_mgr_probe_busy(true);
        ui.set_mgr_probe_status("正在测试连接并拉取模型列表...".into());
        ui.set_mgr_probe_status_level(0);

        let (tx, rx) = mpsc::channel();
        *ctx.probe.rx.borrow_mut() = Some(rx);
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
    }));
    ui.on_mgr_fetched_filter_changed(ctx.on_arg(|ctx, ui, query: SharedString| {
        apply_fetched_filter(ui, &ctx.probe.fetched_all.borrow(), query.as_str());
    }));
}
