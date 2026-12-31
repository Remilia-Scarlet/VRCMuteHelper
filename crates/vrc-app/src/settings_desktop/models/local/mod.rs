//! Local offline model management panel bindings: multi-mirror downloads, storage path,
//! hardware offload profile, manual refresh, and managed engine lifecycle controls.
//!
//! Submodule organization:
//! - `downloads`: Panic-safe background download tracker, engine-card runtime progress mirroring,
//!   and deterministic multi-completion status aggregation.
//! - `cards`: Pure Slint view-model formatting and row/card projection.
//!
//! Disk inspection results are cached in [`DiskStatusCache`] and refreshed only on open,
//! manual refresh, runtime-ready transitions, download completion, or deletion. Background
//! progress updates bump a revision counter inside [`DownloadTracker`] so `poll_local_models`
//! never touches the filesystem on steady-state UI ticks.

mod cards;
mod downloads;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use tokio::runtime::Handle as TokioHandle;
use tracing::{info, warn};
use vrc_core::{
    builtin_local_models, find_local_model_spec, LocalDownloadSource, LocalHardwareProfile,
    LocalModelsConfig, LocalRuntimeCheck, LocalRuntimeKind, LLAMA_CPP_PINNED_ASSET_NAME,
    LLAMA_CPP_PINNED_TAG, LLAMA_CPP_RELEASES_PAGE_URL, SHERPA_ONNX_PINNED_ASSET_NAME,
    SHERPA_ONNX_PINNED_TAG, SHERPA_ONNX_RELEASES_PAGE_URL,
};
use vrc_render::{LocalModelRow, ModelRc, SettingsWindow, SharedString, VecModel};
use vrc_speech::{
    delete_local_model, download_local_model, ensure_llama_runtime, ensure_sherpa_runtime,
    LocalDownloadProgress, LocalDownloadStage, LocalGateway, LocalRuntimeStatus,
};

use self::downloads::{summarize_completions, DownloadTracker};
use super::context::Context;
use super::manager;
use super::overview::populate_models_ui;
use crate::settings_actions::ActiveModels;
use crate::settings_desktop::SettingsAction;

const LLAMA_DOWNLOAD_KEY: &str = "__llama_runtime__";
const SHERPA_DOWNLOAD_KEY: &str = "__sherpa_runtime__";

/// Supported managed local inference engines sharing one control/UI template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalEngine {
    Llama,
    Sherpa,
}

impl LocalEngine {
    /// Stable engine identifier passed across Slint callbacks (`"llama"` | `"sherpa"`).
    #[cfg(test)]
    pub(super) fn ui_id(self) -> &'static str {
        match self {
            Self::Llama => "llama",
            Self::Sherpa => "sherpa",
        }
    }

    /// Resolve a Slint callback engine identifier back to [`LocalEngine`].
    fn from_ui_id(id: &str) -> Option<Self> {
        match id {
            "llama" => Some(Self::Llama),
            "sherpa" => Some(Self::Sherpa),
            _ => None,
        }
    }

    /// Internal task map key used to track runtime downloads alongside model downloads.
    pub(super) fn download_key(self) -> &'static str {
        match self {
            Self::Llama => LLAMA_DOWNLOAD_KEY,
            Self::Sherpa => SHERPA_DOWNLOAD_KEY,
        }
    }

    /// Map a download map key back to its engine, or `None` for model weight downloads.
    pub(super) fn from_download_key(key: &str) -> Option<Self> {
        match key {
            LLAMA_DOWNLOAD_KEY => Some(Self::Llama),
            SHERPA_DOWNLOAD_KEY => Some(Self::Sherpa),
            _ => None,
        }
    }

    /// Corresponding [`LocalRuntimeKind`] used by [`vrc_core::LocalModelSpec::runtime`].
    pub(super) fn runtime_kind(self) -> LocalRuntimeKind {
        match self {
            Self::Llama => LocalRuntimeKind::LlamaServer,
            Self::Sherpa => LocalRuntimeKind::SherpaOnnxAsr,
        }
    }

    /// Chinese display label used in status cards and banners.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Llama => "翻译引擎",
            Self::Sherpa => "语音引擎",
        }
    }

    /// Short upstream engine identifier for UI hints.
    pub(super) fn short_name(self) -> &'static str {
        match self {
            Self::Llama => "llama-server",
            Self::Sherpa => "sherpa-onnx",
        }
    }

    /// Expected executable filename inside the engine runtime directory.
    pub(super) fn exe_name(self) -> &'static str {
        match self {
            Self::Llama => "llama-server.exe",
            Self::Sherpa => "sherpa-onnx-offline-websocket-server.exe",
        }
    }

    fn pinned_tag(self) -> &'static str {
        match self {
            Self::Llama => LLAMA_CPP_PINNED_TAG,
            Self::Sherpa => SHERPA_ONNX_PINNED_TAG,
        }
    }

    /// Pinned archive filename documented in manual-download fallback hints.
    pub(super) fn pinned_asset_name(self) -> &'static str {
        match self {
            Self::Llama => LLAMA_CPP_PINNED_ASSET_NAME,
            Self::Sherpa => SHERPA_ONNX_PINNED_ASSET_NAME,
        }
    }

    fn releases_page_url(self) -> &'static str {
        match self {
            Self::Llama => LLAMA_CPP_RELEASES_PAGE_URL,
            Self::Sherpa => SHERPA_ONNX_RELEASES_PAGE_URL,
        }
    }

    fn runtime_dir(self, cfg: &LocalModelsConfig) -> PathBuf {
        match self {
            Self::Llama => cfg.llama_runtime_dir(),
            Self::Sherpa => cfg.sherpa_runtime_dir(),
        }
    }

    fn inspect(self, cfg: &LocalModelsConfig) -> LocalRuntimeCheck {
        match self {
            Self::Llama => cfg.inspect_llama_runtime(),
            Self::Sherpa => cfg.inspect_sherpa_runtime(),
        }
    }

    fn statuses(self, gateway: &LocalGateway) -> Vec<LocalRuntimeStatus> {
        match self {
            Self::Llama => vec![gateway.status_snapshot()],
            Self::Sherpa => gateway.sherpa_statuses_snapshot(),
        }
    }

    async fn unload(self, gateway: &LocalGateway) {
        match self {
            Self::Llama => gateway.unload_llama_now().await,
            Self::Sherpa => gateway.unload_sherpa_now().await,
        }
    }
}

/// Cached on-disk availability of both local engines and all built-in local models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiskStatusCache {
    pub(super) llama_check: LocalRuntimeCheck,
    pub(super) sherpa_check: LocalRuntimeCheck,
    pub(super) installed_models: HashSet<&'static str>,
}

impl Default for DiskStatusCache {
    fn default() -> Self {
        Self {
            llama_check: LocalRuntimeCheck::Missing,
            sherpa_check: LocalRuntimeCheck::Missing,
            installed_models: HashSet::new(),
        }
    }
}

impl DiskStatusCache {
    /// Scan both runtime executables and every built-in local model directory under `cfg`.
    pub(super) fn scan(cfg: &LocalModelsConfig) -> Self {
        let installed_models = builtin_local_models()
            .iter()
            .filter(|spec| cfg.is_model_installed(spec))
            .map(|spec| spec.id)
            .collect();
        Self {
            llama_check: LocalEngine::Llama.inspect(cfg),
            sherpa_check: LocalEngine::Sherpa.inspect(cfg),
            installed_models,
        }
    }

    pub(super) fn check_for(&self, engine: LocalEngine) -> &LocalRuntimeCheck {
        match engine {
            LocalEngine::Llama => &self.llama_check,
            LocalEngine::Sherpa => &self.sherpa_check,
        }
    }

    pub(super) fn is_installed(&self, model_id: &str) -> bool {
        self.installed_models.contains(model_id)
    }
}

/// Shared main-thread state driving the Local Models panel and polling background downloads.
pub(crate) struct LocalModelSlotState {
    gateway: LocalGateway,
    tokio_handle: TokioHandle,
    rows_model: Rc<VecModel<LocalModelRow>>,
    downloads: DownloadTracker,
    last_progress_rev: u64,
    last_model_past_runtime: [bool; 2],
    last_engine_downloading: [bool; 2],
    disk_cache: DiskStatusCache,
    last_runtime_status: Option<LocalRuntimeStatus>,
    last_sherpa_statuses: Option<Vec<LocalRuntimeStatus>>,
    last_cap_filter: i32,
}

pub(crate) type LocalModelSlot = Rc<RefCell<LocalModelSlotState>>;

impl LocalModelSlotState {
    /// Allocate a new idle local model UI state slot bound to `gateway` and `tokio_handle`.
    pub(crate) fn new(gateway: LocalGateway, tokio_handle: TokioHandle) -> LocalModelSlot {
        let downloads = DownloadTracker::new(tokio_handle.clone());
        Rc::new(RefCell::new(Self {
            gateway,
            tokio_handle,
            rows_model: Rc::new(VecModel::default()),
            downloads,
            last_progress_rev: 0,
            last_model_past_runtime: [false, false],
            last_engine_downloading: [false, false],
            disk_cache: DiskStatusCache::default(),
            last_runtime_status: None,
            last_sherpa_statuses: None,
            last_cap_filter: -1,
        }))
    }

    fn refresh_disk_cache(&mut self, cfg: &LocalModelsConfig) {
        self.disk_cache = DiskStatusCache::scan(cfg);
    }

    fn progress_rev(&self) -> u64 {
        self.downloads.progress_rev()
    }

    fn current_model_past_runtime(&self) -> [bool; 2] {
        [
            self.downloads
                .has_model_past_runtime_stage(LocalEngine::Llama),
            self.downloads
                .has_model_past_runtime_stage(LocalEngine::Sherpa),
        ]
    }

    fn current_engine_downloading(&self) -> [bool; 2] {
        [
            self.downloads
                .active_engine_download(
                    LocalEngine::Llama,
                    *self.disk_cache.check_for(LocalEngine::Llama) == LocalRuntimeCheck::Ready,
                )
                .is_some(),
            self.downloads
                .active_engine_download(
                    LocalEngine::Sherpa,
                    *self.disk_cache.check_for(LocalEngine::Sherpa) == LocalRuntimeCheck::Ready,
                )
                .is_some(),
        ]
    }

    /// Edge-triggered disk rescan when an engine's runtime installation phase finishes while
    /// the cached status is not yet `Ready` — either because a model advanced past runtime setup
    /// (`!last_past && cur_past`) or because a runtime download phase ended (`last_dl && !cur_dl`).
    fn refresh_disk_if_runtime_newly_ready(&mut self, cfg: &LocalModelsConfig) {
        let cur_past = self.current_model_past_runtime();
        let cur_dl = self.current_engine_downloading();
        let newly_ready = [(LocalEngine::Llama, 0usize), (LocalEngine::Sherpa, 1usize)]
            .into_iter()
            .any(|(engine, idx)| {
                *self.disk_cache.check_for(engine) != LocalRuntimeCheck::Ready
                    && ((cur_past[idx] && !self.last_model_past_runtime[idx])
                        || (self.last_engine_downloading[idx] && !cur_dl[idx]))
            });
        if newly_ready {
            self.refresh_disk_cache(cfg);
        }
    }

    fn record_ui_snapshot(
        &mut self,
        runtime_status: LocalRuntimeStatus,
        sherpa_statuses: Vec<LocalRuntimeStatus>,
        cap_filter: i32,
        progress_rev: u64,
    ) {
        self.last_runtime_status = Some(runtime_status);
        self.last_sherpa_statuses = Some(sherpa_statuses);
        self.last_cap_filter = cap_filter;
        self.last_progress_rev = progress_rev;
        self.last_model_past_runtime = self.current_model_past_runtime();
        self.last_engine_downloading = self.current_engine_downloading();
    }
}

/// Bind all callbacks for the Local Models panel and populate its initial state.
pub(super) fn bind(ui: &SettingsWindow, ctx: &Context, slot: &LocalModelSlot) {
    {
        let cfg = ctx.save.config();
        let mut state = slot.borrow_mut();
        state.refresh_disk_cache(&cfg.local_models);
        ui.set_local_models(ModelRc::from(Rc::clone(&state.rows_model)));
        ui.set_local_storage_dir(
            cfg.local_models
                .resolve_storage_dir()
                .display()
                .to_string()
                .into(),
        );
        ui.set_local_idle_unload_secs(cfg.local_models.effective_idle_unload_secs() as i32);
        cards::populate_local_panel(ui, &cfg, &state);
        let runtime_status = state.gateway.status_snapshot();
        let sherpa_statuses = state.gateway.sherpa_statuses_snapshot();
        let rev = state.progress_rev();
        state.record_ui_snapshot(runtime_status, sherpa_statuses, ui.get_mgr_cap_filter(), rev);
    }

    bind_preferences(ui, ctx, slot);
    bind_engine_actions(ui, ctx, slot);
    bind_model_actions(ui, ctx, slot);
}

fn bind_preferences(ui: &SettingsWindow, ctx: &Context, slot: &LocalModelSlot) {
    {
        let slot = Rc::clone(slot);
        ui.on_local_download_source_changed(ctx.on_arg(move |ctx, ui, idx| {
            let source = LocalDownloadSource::from_ui_index(idx);
            ctx.save.edit(|cfg| cfg.local_models.download_source = source);
            let cfg = ctx.save.config();
            slot.borrow().gateway.update_config(cfg.local_models.clone());
            ui.set_local_download_source(source.as_ui_index());
            ui.set_local_status_text(format!("下载源已切换为：{}", source.display_label()).into());
            ui.set_local_status_level(1);
        }));
    }

    {
        let slot = Rc::clone(slot);
        ui.on_local_hardware_profile_changed(ctx.on_arg(move |ctx, ui, idx| {
            let profile = LocalHardwareProfile::from_ui_index(idx);
            ctx.save.edit(|cfg| cfg.local_models.hardware_profile = profile);
            let cfg = ctx.save.config();
            slot.borrow().gateway.update_config(cfg.local_models.clone());
            ui.set_local_hardware_profile(profile.as_ui_index());
            ui.set_local_status_text(
                format!("硬件档位已切换为：{}（下次翻译时生效）", profile.display_label()).into(),
            );
            ui.set_local_status_level(1);
        }));
    }

    {
        let slot = Rc::clone(slot);
        ui.on_local_asr_pseudo_streaming_changed(ctx.on_arg(move |ctx, ui, enabled| {
            if ctx.save.config().local_models.asr_pseudo_streaming == enabled {
                return;
            }
            let before = ActiveModels::capture(&ctx.save.config());
            ctx.save
                .edit(|cfg| cfg.local_models.asr_pseudo_streaming = enabled);
            let cfg = ctx.save.config();
            slot.borrow().gateway.update_config(cfg.local_models.clone());
            ui.set_local_asr_pseudo_streaming(enabled);
            ui.set_local_status_text(
                if enabled {
                    "本地语音识别已开启实时预览（伪流式）"
                } else {
                    "本地语音识别已切换为仅整句识别（省 CPU）"
                }
                .into(),
            );
            ui.set_local_status_level(1);
            let change = before.saved(&cfg, None);
            ctx.push_action(SettingsAction::Change(change));
        }));
    }

    ui.on_local_open_storage_dir_clicked(ctx.on(move |ctx, ui| {
        let dir = ctx.save.config().local_models.resolve_storage_dir();
        if let Err(err) = std::fs::create_dir_all(&dir) {
            ui.set_local_status_text(format!("创建存储目录失败：{err}").into());
            ui.set_local_status_level(3);
            return;
        }
        match open_directory_in_explorer(&dir) {
            Ok(()) => {
                ui.set_local_status_text("已在资源管理器中打开本地模型目录".into());
                ui.set_local_status_level(1);
            }
            Err(err) => {
                ui.set_local_status_text(format!("打开目录失败：{err}").into());
                ui.set_local_status_level(3);
            }
        }
    }));

    {
        let slot = Rc::clone(slot);
        ui.on_local_refresh_clicked(ctx.on(move |ctx, ui| {
            sync_disk_and_publish(ctx, ui, &slot, None);
            ui.set_local_status_text("已重新扫描本地模型目录".into());
            ui.set_local_status_level(1);
        }));
    }
}

fn bind_engine_actions(ui: &SettingsWindow, ctx: &Context, slot: &LocalModelSlot) {
    {
        let slot = Rc::clone(slot);
        ui.on_local_download_engine_clicked(ctx.on_arg(move |ctx, ui, raw: SharedString| {
            let Some(engine) = LocalEngine::from_ui_id(raw.as_str()) else {
                return;
            };
            toggle_engine_download(engine, ctx, ui, &slot);
        }));
    }

    ui.on_local_open_engine_releases_clicked(ctx.on_arg(move |_ctx, ui, raw: SharedString| {
        let Some(engine) = LocalEngine::from_ui_id(raw.as_str()) else {
            return;
        };
        open_engine_releases(engine, ui);
    }));

    ui.on_local_open_engine_dir_clicked(ctx.on_arg(move |ctx, ui, raw: SharedString| {
        let Some(engine) = LocalEngine::from_ui_id(raw.as_str()) else {
            return;
        };
        open_engine_dir(engine, ctx, ui);
    }));

    {
        let slot = Rc::clone(slot);
        ui.on_local_unload_engine_clicked(ctx.on_arg(move |_ctx, ui, raw: SharedString| {
            let Some(engine) = LocalEngine::from_ui_id(raw.as_str()) else {
                return;
            };
            unload_engine(engine, ui, &slot);
        }));
    }
}

fn toggle_engine_download(
    engine: LocalEngine,
    ctx: &Context,
    ui: &SettingsWindow,
    slot: &LocalModelSlot,
) {
    let key = engine.download_key();
    let cancelled = {
        let s = slot.borrow();
        let engine_installed = *s.disk_cache.check_for(engine) == LocalRuntimeCheck::Ready;
        s.downloads
            .cancel_engine_or_waiting_models(engine, engine_installed)
    };
    if cancelled {
        ui.set_local_status_text(format!("正在取消{}下载...", engine.label()).into());
        ui.set_local_status_level(0);
        return;
    }

    let local_cfg = ctx.save.config().local_models.clone();
    let initial = LocalDownloadProgress {
        model_id: key.to_string(),
        stage: LocalDownloadStage::DownloadingRuntime,
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bps: 0,
        mirror_label: format!("GitHub ({})", engine.pinned_tag()),
    };

    slot.borrow_mut().downloads.start_task(
        key.to_string(),
        initial,
        move |mut cancel_rx, latest_bg, rev_bg| async move {
            let mut cb = |prog: LocalDownloadProgress| {
                if let Ok(mut g) = latest_bg.lock() {
                    *g = prog;
                }
                rev_bg.fetch_add(1, Ordering::Release);
            };
            match engine {
                LocalEngine::Llama => {
                    ensure_llama_runtime(&local_cfg, key, &mut cancel_rx, &mut cb)
                        .await
                        .map(|_| ())
                }
                LocalEngine::Sherpa => {
                    ensure_sherpa_runtime(&local_cfg, key, &mut cancel_rx, &mut cb)
                        .await
                        .map(|_| ())
                }
            }
        },
    );

    ui.set_local_status_text(
        format!("正在自动下载{} {}...", engine.label(), engine.short_name()).into(),
    );
    ui.set_local_status_level(0);
    refresh_panel_and_record(ui, &ctx.save.config(), slot);
}

fn open_engine_releases(engine: LocalEngine, ui: &SettingsWindow) {
    match open_url_in_browser(engine.releases_page_url()) {
        Ok(()) => {
            ui.set_local_status_text(
                format!(
                    "已打开 {} {} 下载页：请下载 {} 并解压放入{}目录",
                    engine.short_name(),
                    engine.pinned_tag(),
                    engine.pinned_asset_name(),
                    engine.label()
                )
                .into(),
            );
            ui.set_local_status_level(1);
        }
        Err(err) => {
            ui.set_local_status_text(format!("打开浏览器失败：{err}").into());
            ui.set_local_status_level(3);
        }
    }
}

fn open_engine_dir(engine: LocalEngine, ctx: &Context, ui: &SettingsWindow) {
    let dir = engine.runtime_dir(&ctx.save.config().local_models);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        ui.set_local_status_text(format!("创建{}目录失败：{err}", engine.label()).into());
        ui.set_local_status_level(3);
        return;
    }
    match open_directory_in_explorer(&dir) {
        Ok(()) => {
            ui.set_local_status_text(
                format!(
                    "已打开{}目录（{}），放入 {} 与 .dll 后点「刷新」",
                    engine.label(),
                    dir.display(),
                    engine.exe_name()
                )
                .into(),
            );
            ui.set_local_status_level(1);
        }
        Err(err) => {
            ui.set_local_status_text(format!("打开{}目录失败：{err}", engine.label()).into());
            ui.set_local_status_level(3);
        }
    }
}

fn unload_engine(engine: LocalEngine, ui: &SettingsWindow, slot: &LocalModelSlot) {
    let (handle, gateway) = {
        let s = slot.borrow();
        (s.tokio_handle.clone(), s.gateway.clone())
    };
    handle.spawn(async move {
        engine.unload(&gateway).await;
    });
    let msg = match engine {
        LocalEngine::Llama => "正在释放翻译引擎内存/显存...",
        LocalEngine::Sherpa => "正在释放语音引擎内存...",
    };
    ui.set_local_status_text(msg.into());
    ui.set_local_status_level(1);
}

fn bind_model_actions(ui: &SettingsWindow, ctx: &Context, slot: &LocalModelSlot) {
    {
        let slot = Rc::clone(slot);
        ui.on_local_download_model_clicked(ctx.on_arg(move |ctx, ui, raw_id: SharedString| {
            let id = raw_id.to_string();
            let Some(spec) = find_local_model_spec(&id) else {
                ui.set_local_status_text(format!("未知的本地模型 ID：{id}").into());
                ui.set_local_status_level(3);
                return;
            };
            if slot.borrow().downloads.contains(&id) {
                return;
            }

            let local_cfg = ctx.save.config().local_models.clone();
            let initial = LocalDownloadProgress {
                model_id: id.clone(),
                stage: LocalDownloadStage::Preparing,
                downloaded_bytes: 0,
                total_bytes: None,
                speed_bps: 0,
                mirror_label: String::new(),
            };
            let id_bg = id.clone();

            slot.borrow_mut().downloads.start_task(
                id,
                initial,
                move |mut cancel_rx, latest_bg, rev_bg| async move {
                    let mut cb = |prog: LocalDownloadProgress| {
                        if let Ok(mut g) = latest_bg.lock() {
                            *g = prog;
                        }
                        rev_bg.fetch_add(1, Ordering::Release);
                    };
                    match download_local_model(&local_cfg, spec, &mut cancel_rx, &mut cb).await {
                        Ok(_) => {
                            info!(model = %id_bg, "Local model download completed");
                            Ok(())
                        }
                        Err(err) => {
                            warn!(model = %id_bg, %err, "Local model download ended with error");
                            Err(err)
                        }
                    }
                },
            );

            ui.set_local_status_text(format!("开始下载「{}」...", spec.display_name).into());
            ui.set_local_status_level(0);
            refresh_panel_and_record(ui, &ctx.save.config(), &slot);
        }));
    }

    {
        let slot = Rc::clone(slot);
        ui.on_local_cancel_download_clicked(ctx.on_arg(move |ctx, ui, raw_id: SharedString| {
            let id = raw_id.to_string();
            slot.borrow().downloads.cancel(&id);
            ui.set_local_status_text("正在取消下载（已保留续传缓存）...".into());
            ui.set_local_status_level(0);
            refresh_panel_and_record(ui, &ctx.save.config(), &slot);
        }));
    }

    {
        let slot = Rc::clone(slot);
        ui.on_local_delete_model_clicked(ctx.on_arg(move |ctx, ui, raw_id: SharedString| {
            let id = raw_id.to_string();
            let Some(spec) = find_local_model_spec(&id) else {
                return;
            };
            // Unload only the runtime instance matching this deleted model so deleting an ASR
            // model never kills the translation engine or another running ASR model.
            let is_matching_status = |st: &LocalRuntimeStatus| {
                matches!(
                    st,
                    LocalRuntimeStatus::Running { model_id, .. }
                        | LocalRuntimeStatus::Starting { model_id }
                        if model_id == spec.id
                )
            };
            let (handle, gateway) = {
                let s = slot.borrow();
                (s.tokio_handle.clone(), s.gateway.clone())
            };
            match spec.runtime {
                LocalRuntimeKind::LlamaServer => {
                    if is_matching_status(&gateway.status_snapshot()) {
                        handle.block_on(gateway.unload_llama_now());
                    }
                }
                LocalRuntimeKind::SherpaOnnxAsr => {
                    if gateway.sherpa_model_status_snapshot(spec.id)
                        != LocalRuntimeStatus::Stopped
                    {
                        handle.block_on(gateway.unload_sherpa_model_now(spec.id));
                    }
                }
            }

            let local_cfg = ctx.save.config().local_models.clone();
            match delete_local_model(&local_cfg, spec) {
                Ok(()) => {
                    sync_disk_and_publish(ctx, ui, &slot, Some("已删除本地模型"));
                    ui.set_local_status_text(format!("已删除「{}」", spec.display_name).into());
                    ui.set_local_status_level(1);
                }
                Err(err) => {
                    ui.set_local_status_text(err.into());
                    ui.set_local_status_level(3);
                }
            }
        }));
    }
}

/// Poll active downloads and managed local engine statuses once per UI tick.
///
/// Only re-scans disk on completion events or when a model download advances past the runtime
/// installation phase; steady-state progress updates are gated by `progress_rev`.
pub(super) fn poll_local_models(ui: &SettingsWindow, ctx: &Context, slot: &LocalModelSlot) {
    let completed = slot.borrow_mut().downloads.drain_completed();

    if let Some(summary) = summarize_completions(&completed) {
        ui.set_local_status_text(summary.status_text.into());
        ui.set_local_status_level(summary.status_level);

        if summary.need_sync_registry {
            sync_disk_and_publish(
                ctx,
                ui,
                slot,
                Some("本地模型已就绪，可在模型下拉列表中选用"),
            );
            return;
        }

        let cfg = ctx.save.config();
        let mut s = slot.borrow_mut();
        s.refresh_disk_cache(&cfg.local_models);
        let runtime_status = s.gateway.status_snapshot();
        let sherpa_statuses = s.gateway.sherpa_statuses_snapshot();
        let cap_filter = ui.get_mgr_cap_filter();
        let rev = s.progress_rev();
        s.record_ui_snapshot(runtime_status, sherpa_statuses, cap_filter, rev);
        cards::populate_local_panel(ui, &cfg, &s);
        return;
    }

    let (runtime_status, sherpa_statuses, cur_progress_rev, needs_refresh) = {
        let s = slot.borrow();
        let runtime_status = s.gateway.status_snapshot();
        let sherpa_statuses = s.gateway.sherpa_statuses_snapshot();
        let cur_cap_filter = ui.get_mgr_cap_filter();
        let cur_progress_rev = s.progress_rev();
        let filter_changed = s.last_cap_filter != cur_cap_filter;
        let runtime_changed = s.last_runtime_status.as_ref() != Some(&runtime_status)
            || s.last_sherpa_statuses.as_ref() != Some(&sherpa_statuses);
        let progress_changed = cur_progress_rev != s.last_progress_rev;
        (
            runtime_status,
            sherpa_statuses,
            cur_progress_rev,
            runtime_changed || filter_changed || progress_changed,
        )
    };

    if needs_refresh {
        let cfg = ctx.save.config();
        let mut s = slot.borrow_mut();
        if cur_progress_rev != s.last_progress_rev {
            s.refresh_disk_if_runtime_newly_ready(&cfg.local_models);
        }
        s.record_ui_snapshot(
            runtime_status,
            sherpa_statuses,
            ui.get_mgr_cap_filter(),
            cur_progress_rev,
        );
        cards::populate_local_panel(ui, &cfg, &s);
    }
}

fn refresh_panel_and_record(ui: &SettingsWindow, cfg: &vrc_core::AppConfig, slot: &LocalModelSlot) {
    let mut s = slot.borrow_mut();
    let rev = s.progress_rev();
    if rev != s.last_progress_rev {
        s.refresh_disk_if_runtime_newly_ready(&cfg.local_models);
    }
    let runtime_status = s.gateway.status_snapshot();
    let sherpa_statuses = s.gateway.sherpa_statuses_snapshot();
    s.record_ui_snapshot(runtime_status, sherpa_statuses, ui.get_mgr_cap_filter(), rev);
    cards::populate_local_panel(ui, cfg, &s);
}

/// Rescan disk, synchronize the pinned `"local"` provider registry entry, refresh all model UI
/// views (preserving staged cloud drafts), and publish a reload action when needed.
fn sync_disk_and_publish(
    ctx: &Context,
    ui: &SettingsWindow,
    slot: &LocalModelSlot,
    banner: Option<&'static str>,
) {
    let before = ActiveModels::capture(&ctx.save.config());
    let models_changed = ctx.save.edit(|cfg| {
        let prev_models = cfg.models.clone();
        let local_cfg = cfg.local_models.clone();
        cfg.models.sync_local_models(&local_cfg);
        cfg.models != prev_models
    });
    let cfg = ctx.save.config();
    {
        let mut s = slot.borrow_mut();
        s.refresh_disk_cache(&cfg.local_models);
    }
    populate_models_ui(ui, &cfg);
    let cur_pid = ui.get_mgr_selected_provider_id().to_string();
    manager::refresh_models(
        ui,
        &cfg,
        &cur_pid,
        ui.get_mgr_cap_filter(),
        &ctx.drafts.borrow(),
    );
    refresh_panel_and_record(ui, &cfg, slot);
    if models_changed || banner.is_some() {
        let change = before.saved(&cfg, banner);
        ctx.push_action(SettingsAction::Change(change));
    }
}

/// Synchronously refresh only the local model rows for `cap_filter` using cached disk state.
pub(super) fn refresh_models_for_filter(cap_filter: i32, slot: &LocalModelSlot) {
    let mut state = slot.borrow_mut();
    state.last_cap_filter = cap_filter;
    cards::populate_local_models_list(&state, cap_filter);
}

fn open_directory_in_explorer(dir: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(dir)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        Err("仅支持 Windows 资源管理器".to_string())
    }
}

fn open_url_in_browser(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd.exe")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        Err("仅支持 Windows 打开浏览器".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex as StdMutex};
    use vrc_core::{AppConfig, LOCAL_PROVIDER_ID};
    use vrc_render::{Model, SettingsWindowHost, VrcSlintPlatform};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vrc-local-panel-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn local_engine_round_trips_download_keys() {
        for engine in [LocalEngine::Llama, LocalEngine::Sherpa] {
            assert_eq!(LocalEngine::from_download_key(engine.download_key()), Some(engine));
        }
        assert_eq!(LocalEngine::from_download_key("qwen3-1.7b-q4"), None);
    }

    #[test]
    fn local_engine_round_trips_ui_ids() {
        for engine in [LocalEngine::Llama, LocalEngine::Sherpa] {
            assert_eq!(LocalEngine::from_ui_id(engine.ui_id()), Some(engine));
        }
        assert_eq!(LocalEngine::from_ui_id(""), None);
        assert_eq!(LocalEngine::from_ui_id("unknown"), None);
    }

    #[test]
    fn engine_callbacks_dispatch_by_ui_id_and_ignore_unknown() {
        let _ = VrcSlintPlatform::install();
        let host = SettingsWindowHost::new(840, 720).expect("offscreen settings");
        let ui = &host.ui;

        let cfg = AppConfig::default();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let gw = LocalGateway::start(rt.handle(), cfg.local_models.clone()).unwrap();
        let save = crate::config_save::ConfigSave::new(Rc::new(RefCell::new(cfg)), Default::default());
        let actions = crate::settings_desktop::ActionQueue::default();
        let slot = LocalModelSlotState::new(gw.clone(), rt.handle().clone());
        let ctx = Context::new(ui, &save, &actions, Some(Rc::clone(&slot)));
        bind(ui, &ctx, &slot);

        // Unknown / empty engine IDs must be ignored without mutating status text.
        ui.set_local_status_text("保持不变".into());
        ui.invoke_local_unload_engine_clicked("".into());
        ui.invoke_local_unload_engine_clicked("unknown".into());
        assert_eq!(ui.get_local_status_text().as_str(), "保持不变");

        ui.invoke_local_unload_engine_clicked("llama".into());
        assert_eq!(ui.get_local_status_text().as_str(), "正在释放翻译引擎内存/显存...");

        ui.invoke_local_unload_engine_clicked("sherpa".into());
        assert_eq!(ui.get_local_status_text().as_str(), "正在释放语音引擎内存...");

        rt.block_on(gw.shutdown());
    }

    #[test]
    fn disk_status_cache_tracks_runtimes_and_models_across_refresh() {
        let root = make_temp_dir("cache");
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let spec = find_local_model_spec("qwen3-1.7b-q4").unwrap();

        let empty = DiskStatusCache::scan(&cfg);
        assert_eq!(empty.llama_check, LocalRuntimeCheck::Missing);
        assert_eq!(empty.sherpa_check, LocalRuntimeCheck::Missing);
        assert!(!empty.is_installed(spec.id));

        // Write a valid dummy PE header for llama-server and a dummy weight file.
        std::fs::create_dir_all(cfg.llama_runtime_dir()).unwrap();
        let mut pe = vec![0u8; 128];
        pe[0] = b'M';
        pe[1] = b'Z';
        std::fs::write(cfg.llama_server_exe_path(), &pe).unwrap();

        let model_path = cfg.model_file_path(spec);
        std::fs::create_dir_all(model_path.parent().unwrap()).unwrap();
        std::fs::write(&model_path, b"GGUFdummy").unwrap();

        let updated = DiskStatusCache::scan(&cfg);
        assert_eq!(updated.llama_check, LocalRuntimeCheck::Ready);
        assert_eq!(updated.sherpa_check, LocalRuntimeCheck::Missing);
        assert!(updated.is_installed(spec.id));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn poll_local_models_gates_progress_by_revision_and_syncs_on_completion() {
        let _ = VrcSlintPlatform::install();
        let host = SettingsWindowHost::new(840, 720).expect("offscreen settings");
        let ui = &host.ui;

        let root = make_temp_dir("poll");
        let spec = find_local_model_spec("qwen3-1.7b-q4").unwrap();
        let mut cfg = AppConfig::default();
        cfg.local_models.storage_dir = root.to_string_lossy().into_owned();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let gw = LocalGateway::start(rt.handle(), cfg.local_models.clone()).unwrap();
        let save = crate::config_save::ConfigSave::new(Rc::new(RefCell::new(cfg)), Default::default());
        let actions = crate::settings_desktop::ActionQueue::default();
        let slot = LocalModelSlotState::new(gw.clone(), rt.handle().clone());
        let ctx = Context::new(ui, &save, &actions, Some(Rc::clone(&slot)));
        bind(ui, &ctx, &slot);

        let find_row = || {
            let m = ui.get_local_models();
            (0..m.row_count())
                .filter_map(|i| m.row_data(i))
                .find(|r| r.id.as_str() == spec.id)
                .expect("model row present")
        };

        // Insert a fake active download and bump progress_rev.
        let latest = Arc::new(StdMutex::new(LocalDownloadProgress {
            model_id: spec.id.into(),
            stage: LocalDownloadStage::DownloadingModel,
            downloaded_bytes: 25 * 1024 * 1024,
            total_bytes: Some(100 * 1024 * 1024),
            speed_bps: 5 * 1024 * 1024,
            mirror_label: "魔搭社区".into(),
        }));
        let finished = Arc::new(StdMutex::new(None));
        {
            let mut s = slot.borrow_mut();
            let _rx = s.downloads.insert_mock_for_test(
                spec.id.into(),
                Arc::clone(&latest),
                Arc::clone(&finished),
            );
            s.downloads.bump_progress_rev_for_test();
        }

        poll_local_models(ui, &ctx, &slot);
        let row = find_row();
        assert!(row.downloading);
        assert!((row.progress - 0.25).abs() < 1e-4);

        // Mutating progress WITHOUT bumping progress_rev must not trigger a UI repaint.
        *latest.lock().unwrap() = LocalDownloadProgress {
            model_id: spec.id.into(),
            stage: LocalDownloadStage::DownloadingModel,
            downloaded_bytes: 75 * 1024 * 1024,
            total_bytes: Some(100 * 1024 * 1024),
            speed_bps: 5 * 1024 * 1024,
            mirror_label: "魔搭社区".into(),
        };
        poll_local_models(ui, &ctx, &slot);
        assert!((find_row().progress - 0.25).abs() < 1e-4);

        // Bumping progress_rev refreshes the card immediately.
        slot.borrow().downloads.bump_progress_rev_for_test();
        poll_local_models(ui, &ctx, &slot);
        assert!((find_row().progress - 0.75).abs() < 1e-4);

        // Completing the download refreshes disk cache, updates the registry, and resets the button.
        let model_path = save.config().local_models.model_file_path(spec);
        std::fs::create_dir_all(model_path.parent().unwrap()).unwrap();
        std::fs::write(&model_path, b"GGUFdummy").unwrap();
        *finished.lock().unwrap() = Some(Ok(()));
        poll_local_models(ui, &ctx, &slot);

        let done_row = find_row();
        assert!(!done_row.downloading);
        assert!(done_row.installed);
        assert!(
            save.config()
                .models
                .provider(LOCAL_PROVIDER_ID)
                .unwrap()
                .models
                .iter()
                .any(|m| m.id == spec.id)
        );
        assert!(!actions.borrow().is_empty());

        // Cancelling a download resets downloading state and syncs snapshot fields cleanly.
        let latest2 = Arc::new(StdMutex::new(LocalDownloadProgress {
            model_id: LocalEngine::Llama.download_key().into(),
            stage: LocalDownloadStage::DownloadingRuntime,
            downloaded_bytes: 1024,
            total_bytes: Some(4096),
            speed_bps: 0,
            mirror_label: "GitHub".into(),
        }));
        let finished2 = Arc::new(StdMutex::new(Some(Err("已取消下载".into()))));
        {
            let mut s = slot.borrow_mut();
            let _rx2 = s.downloads.insert_mock_for_test(
                LocalEngine::Llama.download_key().into(),
                latest2,
                finished2,
            );
        }
        poll_local_models(ui, &ctx, &slot);
        assert!(!ui.get_local_llama_card().downloading);
        assert_eq!(ui.get_local_status_text().as_str(), "已取消翻译引擎下载");
        assert_eq!(slot.borrow().last_progress_rev, slot.borrow().progress_rev());
        assert_eq!(slot.borrow().last_cap_filter, ui.get_mgr_cap_filter());

        rt.block_on(gw.shutdown());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn engine_card_mirrors_model_runtime_download_and_refreshes_on_stage_transition() {
        let _ = VrcSlintPlatform::install();
        let host = SettingsWindowHost::new(840, 720).expect("offscreen settings");
        let ui = &host.ui;

        let root = make_temp_dir("engine-mirror");
        let mut cfg = AppConfig::default();
        cfg.local_models.storage_dir = root.to_string_lossy().into_owned();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let gw = LocalGateway::start(rt.handle(), cfg.local_models.clone()).unwrap();
        let save = crate::config_save::ConfigSave::new(Rc::new(RefCell::new(cfg)), Default::default());
        let actions = crate::settings_desktop::ActionQueue::default();
        let slot = LocalModelSlotState::new(gw.clone(), rt.handle().clone());
        let ctx = Context::new(ui, &save, &actions, Some(Rc::clone(&slot)));
        bind(ui, &ctx, &slot);

        assert!(!ui.get_local_sherpa_card().installed);
        assert!(!ui.get_local_sherpa_card().downloading);

        // Model enters DownloadingRuntime: Sherpa engine card should immediately show downloading.
        let latest = Arc::new(StdMutex::new(LocalDownloadProgress {
            model_id: "sherpa-sensevoice-small-int8".into(),
            stage: LocalDownloadStage::DownloadingRuntime,
            downloaded_bytes: 40 * 1024 * 1024,
            total_bytes: Some(100 * 1024 * 1024),
            speed_bps: 4 * 1024 * 1024,
            mirror_label: "GitHub (v1.13.8)".into(),
        }));
        let finished = Arc::new(StdMutex::new(None));
        let cancel_rx = {
            let mut s = slot.borrow_mut();
            let rx = s.downloads.insert_mock_for_test(
                "sherpa-sensevoice-small-int8".into(),
                Arc::clone(&latest),
                Arc::clone(&finished),
            );
            s.downloads.bump_progress_rev_for_test();
            rx
        };
        poll_local_models(ui, &ctx, &slot);
        assert!(ui.get_local_sherpa_card().downloading);
        assert!((ui.get_local_sherpa_card().progress - 0.4).abs() < 1e-4);

        // Clicking engine card download button while model downloads runtime must cancel it
        // rather than spawning a duplicate `__sherpa_runtime__` task.
        ui.invoke_local_download_engine_clicked("sherpa".into());
        assert!(*cancel_rx.borrow());
        assert!(!slot.borrow().downloads.contains(LocalEngine::Sherpa.download_key()));

        // Install a dummy sherpa exe on disk and advance the model to DownloadingModel:
        // poll_local_models must rescan disk immediately so the engine card flips to Ready.
        let local_cfg = save.config().local_models.clone();
        std::fs::create_dir_all(local_cfg.sherpa_runtime_dir()).unwrap();
        let mut pe = vec![0u8; 128];
        pe[0] = b'M';
        pe[1] = b'Z';
        std::fs::write(local_cfg.sherpa_server_exe_path(), &pe).unwrap();

        *latest.lock().unwrap() = LocalDownloadProgress {
            model_id: "sherpa-sensevoice-small-int8".into(),
            stage: LocalDownloadStage::DownloadingModel,
            downloaded_bytes: 5 * 1024 * 1024,
            total_bytes: Some(200 * 1024 * 1024),
            speed_bps: 2 * 1024 * 1024,
            mirror_label: "魔搭社区".into(),
        };
        slot.borrow().downloads.bump_progress_rev_for_test();
        poll_local_models(ui, &ctx, &slot);
        assert!(!ui.get_local_sherpa_card().downloading);
        assert!(ui.get_local_sherpa_card().installed);

        rt.block_on(gw.shutdown());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn poll_local_models_preserves_error_when_multiple_tasks_finish_in_same_tick() {
        let _ = VrcSlintPlatform::install();
        let host = SettingsWindowHost::new(840, 720).expect("offscreen settings");
        let ui = &host.ui;

        let root = make_temp_dir("multi-complete");
        let mut cfg = AppConfig::default();
        cfg.local_models.storage_dir = root.to_string_lossy().into_owned();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let gw = LocalGateway::start(rt.handle(), cfg.local_models.clone()).unwrap();
        let save = crate::config_save::ConfigSave::new(Rc::new(RefCell::new(cfg)), Default::default());
        let actions = crate::settings_desktop::ActionQueue::default();
        let slot = LocalModelSlotState::new(gw.clone(), rt.handle().clone());
        let ctx = Context::new(ui, &save, &actions, Some(Rc::clone(&slot)));
        bind(ui, &ctx, &slot);

        let ok_spec = find_local_model_spec("qwen3-1.7b-q4").unwrap();
        let ok_path = save.config().local_models.model_file_path(ok_spec);
        std::fs::create_dir_all(ok_path.parent().unwrap()).unwrap();
        std::fs::write(&ok_path, b"GGUFdummy").unwrap();

        {
            let mut s = slot.borrow_mut();
            let _ = s.downloads.insert_mock_for_test(
                ok_spec.id.into(),
                Arc::new(StdMutex::new(LocalDownloadProgress {
                    model_id: ok_spec.id.into(),
                    stage: LocalDownloadStage::Done,
                    downloaded_bytes: 1,
                    total_bytes: Some(1),
                    speed_bps: 0,
                    mirror_label: "魔搭社区".into(),
                })),
                Arc::new(StdMutex::new(Some(Ok(())))),
            );
            let _ = s.downloads.insert_mock_for_test(
                "sherpa-funasr-nano-int8".into(),
                Arc::new(StdMutex::new(LocalDownloadProgress {
                    model_id: "sherpa-funasr-nano-int8".into(),
                    stage: LocalDownloadStage::ExtractingModel,
                    downloaded_bytes: 1,
                    total_bytes: Some(1),
                    speed_bps: 0,
                    mirror_label: "魔搭社区".into(),
                })),
                Arc::new(StdMutex::new(Some(Err("解压失败".into())))),
            );
        }

        poll_local_models(ui, &ctx, &slot);
        assert_eq!(ui.get_local_status_level(), 3);
        assert!(ui.get_local_status_text().as_str().contains("解压失败"));
        assert!(
            save.config()
                .models
                .provider(LOCAL_PROVIDER_ID)
                .unwrap()
                .models
                .iter()
                .any(|m| m.id == ok_spec.id)
        );

        rt.block_on(gw.shutdown());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn runtime_ready_edge_is_preserved_across_button_refresh_and_sibling_model_download() {
        let _ = VrcSlintPlatform::install();
        let host = SettingsWindowHost::new(840, 720).expect("offscreen settings");
        let ui = &host.ui;

        let root = make_temp_dir("edge-preserve");
        let mut cfg = AppConfig::default();
        cfg.local_models.storage_dir = root.to_string_lossy().into_owned();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let gw = LocalGateway::start(rt.handle(), cfg.local_models.clone()).unwrap();
        let save =
            crate::config_save::ConfigSave::new(Rc::new(RefCell::new(cfg)), Default::default());
        let actions = crate::settings_desktop::ActionQueue::default();
        let slot = LocalModelSlotState::new(gw.clone(), rt.handle().clone());
        let ctx = Context::new(ui, &save, &actions, Some(Rc::clone(&slot)));
        bind(ui, &ctx, &slot);

        let local_cfg = save.config().local_models.clone();
        let write_dummy_sherpa = || {
            std::fs::create_dir_all(local_cfg.sherpa_runtime_dir()).unwrap();
            let mut pe = vec![0u8; 128];
            pe[0] = b'M';
            pe[1] = b'Z';
            std::fs::write(local_cfg.sherpa_server_exe_path(), &pe).unwrap();
        };

        // Scenario A: Model A advances from DownloadingRuntime -> DownloadingModel in the
        // background, and before poll_local_models ticks, a button click invokes
        // refresh_panel_and_record (here via Cancel on another model).
        let latest_a = Arc::new(StdMutex::new(LocalDownloadProgress {
            model_id: "sherpa-sensevoice-small-int8".into(),
            stage: LocalDownloadStage::DownloadingRuntime,
            downloaded_bytes: 10,
            total_bytes: Some(100),
            speed_bps: 10,
            mirror_label: "GitHub".into(),
        }));
        {
            let mut s = slot.borrow_mut();
            let _ = s.downloads.insert_mock_for_test(
                "sherpa-sensevoice-small-int8".into(),
                Arc::clone(&latest_a),
                Arc::new(StdMutex::new(None)),
            );
            s.downloads.bump_progress_rev_for_test();
        }
        poll_local_models(ui, &ctx, &slot);
        assert!(ui.get_local_sherpa_card().downloading);
        assert!(!ui.get_local_sherpa_card().installed);

        write_dummy_sherpa();
        *latest_a.lock().unwrap() = LocalDownloadProgress {
            model_id: "sherpa-sensevoice-small-int8".into(),
            stage: LocalDownloadStage::DownloadingModel,
            downloaded_bytes: 20,
            total_bytes: Some(200),
            speed_bps: 20,
            mirror_label: "魔搭社区".into(),
        };
        slot.borrow().downloads.bump_progress_rev_for_test();

        // Trigger refresh_panel_and_record BEFORE poll_local_models runs.
        ui.invoke_local_cancel_download_clicked("qwen3-1.7b-q4".into());
        assert!(!ui.get_local_sherpa_card().downloading);
        assert!(
            ui.get_local_sherpa_card().installed,
            "refresh_panel_and_record must not swallow the runtime-ready edge"
        );

        // Scenario B: While Model A stays in DownloadingModel (last_model_past_runtime[1] == true),
        // the runtime is removed on disk + refreshed, and Model B finishes DownloadingRuntime.
        let _ = std::fs::remove_dir_all(local_cfg.sherpa_runtime_dir());
        ui.invoke_local_refresh_clicked();
        assert!(!ui.get_local_sherpa_card().installed);

        let latest_b = Arc::new(StdMutex::new(LocalDownloadProgress {
            model_id: "sherpa-funasr-nano-int8".into(),
            stage: LocalDownloadStage::DownloadingRuntime,
            downloaded_bytes: 30,
            total_bytes: Some(100),
            speed_bps: 10,
            mirror_label: "GitHub".into(),
        }));
        {
            let mut s = slot.borrow_mut();
            let _ = s.downloads.insert_mock_for_test(
                "sherpa-funasr-nano-int8".into(),
                Arc::clone(&latest_b),
                Arc::new(StdMutex::new(None)),
            );
            s.downloads.bump_progress_rev_for_test();
        }
        poll_local_models(ui, &ctx, &slot);
        assert!(ui.get_local_sherpa_card().downloading);

        write_dummy_sherpa();
        *latest_b.lock().unwrap() = LocalDownloadProgress {
            model_id: "sherpa-funasr-nano-int8".into(),
            stage: LocalDownloadStage::DownloadingModel,
            downloaded_bytes: 10,
            total_bytes: Some(200),
            speed_bps: 10,
            mirror_label: "魔搭社区".into(),
        };
        slot.borrow().downloads.bump_progress_rev_for_test();
        poll_local_models(ui, &ctx, &slot);
        assert!(!ui.get_local_sherpa_card().downloading);
        assert!(
            ui.get_local_sherpa_card().installed,
            "ending runtime download while sibling model is already in DownloadingModel must flip card to Ready"
        );

        rt.block_on(gw.shutdown());
        let _ = std::fs::remove_dir_all(&root);
    }
}
