//! Pure view-model formatting and Slint row/card projection for the Local Models panel.
//!
//! All disk checks are supplied via [`super::DiskStatusCache`] inside [`LocalModelSlotState`]; nothing
//! in this module performs filesystem I/O so download progress ticks stay cheap on the UI thread.

use std::path::Path;

use vrc_core::{builtin_local_models, find_local_model_spec, AppConfig, LocalRuntimeCheck};
use vrc_render::{Model, SettingsWindow};
use vrc_speech::{LocalDownloadProgress, LocalDownloadStage, LocalRuntimeStatus};

use super::{LocalEngine, LocalModelSlotState};

/// Display projection for a single local inference engine card (`llama-server` or `sherpa-onnx`).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RuntimeCardView {
    pub status_text: String,
    pub running: bool,
    pub installed: bool,
    pub invalid: bool,
    pub downloading: bool,
    pub progress: f32,
    pub hint_text: String,
}

impl RuntimeCardView {
    /// Build a card view purely from cached disk status, active runtime statuses, and optional
    /// in-flight download progress.
    pub(super) fn build(
        engine: LocalEngine,
        rt_dir: &Path,
        rt_statuses: &[LocalRuntimeStatus],
        rt_check: &LocalRuntimeCheck,
        active_progress: Option<&LocalDownloadProgress>,
    ) -> Self {
        let engine_label = engine.label();
        let short_name = engine.short_name();
        let exe_name = engine.exe_name();
        let asset_name = engine.pinned_asset_name();

        if let Some(progress) = active_progress {
            let dl_text = format_download_status(progress);
            return Self {
                status_text: format!("{engine_label}：{dl_text}"),
                running: false,
                installed: false,
                invalid: false,
                downloading: true,
                progress: progress.fraction(),
                hint_text: format!(
                    "若自动下载失败，可点「手动下载」获取 {asset_name}，解压并将 {exe_name} 与 .dll 放入 {} 后点「刷新」。",
                    rt_dir.display()
                ),
            };
        }

        let active_statuses: Vec<&LocalRuntimeStatus> = rt_statuses
            .iter()
            .filter(|s| !matches!(s, LocalRuntimeStatus::Stopped))
            .collect();

        if active_statuses.is_empty() {
            return match rt_check {
                LocalRuntimeCheck::Ready => Self {
                    status_text: format!("{engine_label}：已就绪（待命，不占用内存与显存）"),
                    running: false,
                    installed: true,
                    invalid: false,
                    downloading: false,
                    progress: 0.0,
                    hint_text: String::new(),
                },
                LocalRuntimeCheck::Missing => Self {
                    status_text: format!("{engine_label}：未安装（{short_name}）"),
                    running: false,
                    installed: false,
                    invalid: false,
                    downloading: false,
                    progress: 0.0,
                    hint_text: format!(
                        "可点「自动下载」，若失败请点「手动下载」获取 {asset_name}，解压并将 {exe_name} 与 .dll 放入 {} 后点「刷新」。",
                        rt_dir.display()
                    ),
                },
                LocalRuntimeCheck::Invalid(reason) => Self {
                    status_text: format!("{engine_label}：校验失败（{reason}）"),
                    running: false,
                    installed: false,
                    invalid: true,
                    downloading: false,
                    progress: 0.0,
                    hint_text: format!(
                        "检测到非法或损坏的 {exe_name}，请点「自动下载」或手动解压替换到 {} 后点「刷新」。",
                        rt_dir.display()
                    ),
                },
            };
        }

        if active_statuses.len() == 1 {
            let status_text = match active_statuses[0] {
                LocalRuntimeStatus::Running { model_id, port } => {
                    let name = model_display_name(model_id);
                    format!("{engine_label}：运行中（{name} · 127.0.0.1:{port}）")
                }
                LocalRuntimeStatus::Starting { model_id } => {
                    let name = model_display_name(model_id);
                    format!("{engine_label}：正在加载 {name}...")
                }
                LocalRuntimeStatus::Stopped => unreachable!("filtered out above"),
            };
            return Self {
                status_text,
                running: true,
                installed: true,
                invalid: false,
                downloading: false,
                progress: 0.0,
                hint_text: String::new(),
            };
        }

        let count = active_statuses.len();
        let any_starting = active_statuses
            .iter()
            .any(|s| matches!(s, LocalRuntimeStatus::Starting { .. }));
        let names: Vec<&str> = active_statuses
            .iter()
            .filter_map(|s| match s {
                LocalRuntimeStatus::Running { model_id, .. }
                | LocalRuntimeStatus::Starting { model_id } => {
                    Some(model_display_name(model_id))
                }
                LocalRuntimeStatus::Stopped => None,
            })
            .collect();
        let joined = names.join(" + ");
        let status_text = if any_starting {
            format!("{engine_label}：正在加载 {joined}...（{count} 个实例）")
        } else {
            format!("{engine_label}：运行中（{joined} · {count} 个实例）")
        };

        Self {
            status_text,
            running: true,
            installed: true,
            invalid: false,
            downloading: false,
            progress: 0.0,
            hint_text: String::new(),
        }
    }
/// Convert this card view into its Slint struct representation.
    pub(super) fn to_slint(&self) -> vrc_render::LocalRuntimeCardData {
        vrc_render::LocalRuntimeCardData {
            status_text: self.status_text.as_str().into(),
            running: self.running,
            installed: self.installed,
            invalid: self.invalid,
            downloading: self.downloading,
            progress: self.progress,
            hint_text: self.hint_text.as_str().into(),
        }
    }
}

fn model_display_name(model_id: &str) -> &str {
    find_local_model_spec(model_id)
        .map(|m| m.display_name)
        .unwrap_or(model_id)
}

/// Write a [`RuntimeCardView`] to the Slint struct property corresponding to `engine`.
fn apply_runtime_card(ui: &SettingsWindow, engine: LocalEngine, card: &RuntimeCardView) {
    match engine {
        LocalEngine::Llama => ui.set_local_llama_card(card.to_slint()),
        LocalEngine::Sherpa => ui.set_local_sherpa_card(card.to_slint()),
    }
}

/// Project cached disk state, live engine statuses, and download progress onto the Local Models
/// panel without performing any filesystem checks.
pub(super) fn populate_local_panel(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    state: &LocalModelSlotState,
) {
    let local_cfg = &cfg.local_models;
    ui.set_local_download_source(local_cfg.download_source.as_ui_index());
    ui.set_local_hardware_profile(local_cfg.hardware_profile.as_ui_index());
    ui.set_local_asr_pseudo_streaming(local_cfg.asr_pseudo_streaming);

    for engine in [LocalEngine::Llama, LocalEngine::Sherpa] {
        let statuses = engine.statuses(&state.gateway);
        let rt_dir = engine.runtime_dir(local_cfg);
        let check = state.disk_cache.check_for(engine);
        let engine_installed = *check == LocalRuntimeCheck::Ready;
        let progress = state
            .downloads
            .active_engine_download(engine, engine_installed);
        let card = RuntimeCardView::build(engine, &rt_dir, &statuses, check, progress.as_ref());
        apply_runtime_card(ui, engine, &card);
    }

    populate_local_models_list(state, ui.get_mgr_cap_filter());
}

/// Refresh only the visible local model rows for `cap_filter` using cached installation state.
pub(super) fn populate_local_models_list(state: &LocalModelSlotState, cap_filter: i32) {
    let rows: Vec<vrc_render::LocalModelRow> = builtin_local_models()
        .iter()
        .filter(|spec| cap_filter == -1 || spec.capability.as_ui_index() == cap_filter)
        .map(|spec| {
            let installed = state.disk_cache.is_installed(spec.id);
            let (downloading, progress, status_text) = if state.downloads.contains(spec.id) {
                match state.downloads.progress_snapshot(spec.id) {
                    Some(p) => (true, p.fraction(), format_download_status(&p)),
                    None => (true, 0.0, "准备下载...".to_string()),
                }
            } else {
                (false, 0.0, String::new())
            };

            vrc_render::LocalModelRow {
                id: spec.id.into(),
                display_name: spec.display_name.into(),
                capability: spec.capability.as_ui_index(),
                capability_label: spec.capability.display_label().into(),
                size_text: format_size_mb(spec.approx_size_mb).into(),
                hardware_hint: spec.recommended_hardware.into(),
                description: spec.description.into(),
                installed,
                downloading,
                progress,
                status_text: status_text.into(),
            }
        })
        .collect();

    // Update the persistent VecModel in-place when row count matches so Slint keeps existing
    // TouchArea instances alive across progress ticks (preventing dropped "Cancel" clicks).
    let model = &state.rows_model;
    if model.row_count() == rows.len() {
        for (idx, row) in rows.into_iter().enumerate() {
            let changed = model.row_data(idx).as_ref() != Some(&row);
            if changed {
                model.set_row_data(idx, row);
            }
        }
    } else {
        model.set_vec(rows);
    }
}

/// Format an approximate model size expressed in MiB.
pub(super) fn format_size_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.2} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

/// Format a byte count or transfer rate payload size in human-readable MB / GB units.
pub(super) fn format_bytes_human(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes as f64 >= GB {
        format!("{:.2} GB", bytes as f64 / GB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

/// Format a [`LocalDownloadProgress`] snapshot into a concise Chinese status line.
pub(super) fn format_download_status(p: &LocalDownloadProgress) -> String {
    let speed = if p.speed_bps > 0 {
        format!(" · {}/s", format_bytes_human(p.speed_bps))
    } else {
        String::new()
    };
    let progress = match p.total_bytes {
        Some(total) if total > 0 => format!(
            "{} / {} ({:.0}%)",
            format_bytes_human(p.downloaded_bytes),
            format_bytes_human(total),
            p.fraction() * 100.0
        ),
        _ if p.downloaded_bytes > 0 => format_bytes_human(p.downloaded_bytes),
        _ => String::new(),
    };
    match &p.stage {
        LocalDownloadStage::Preparing => "正在准备下载...".to_string(),
        LocalDownloadStage::DownloadingRuntime => {
            format!("下载推理引擎 [{}] {}{}", p.mirror_label, progress, speed)
        }
        LocalDownloadStage::ExtractingRuntime => "正在解压推理引擎...".to_string(),
        LocalDownloadStage::ExtractingModel => "正在解压模型文件...".to_string(),
        LocalDownloadStage::DownloadingModel => {
            format!("下载模型 [{}] {}{}", p.mirror_label, progress, speed)
        }
        LocalDownloadStage::Verifying => "正在校验文件完整性...".to_string(),
        LocalDownloadStage::Done => "下载完成".to_string(),
        LocalDownloadStage::Cancelled => "已取消下载".to_string(),
        LocalDownloadStage::Failed(e) => format!("失败：{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_card_covers_missing_invalid_ready_and_downloading() {
        let dir = Path::new("D:\\local-models\\runtimes\\llama-server");

        let missing = RuntimeCardView::build(
            LocalEngine::Llama,
            dir,
            &[],
            &LocalRuntimeCheck::Missing,
            None,
        );
        assert!(!missing.installed);
        assert!(!missing.invalid);
        assert!(!missing.running);
        assert!(!missing.downloading);
        assert!(missing.status_text.contains("未安装"));
        assert!(missing.hint_text.contains(LocalEngine::Llama.pinned_asset_name()));

        let invalid = RuntimeCardView::build(
            LocalEngine::Sherpa,
            dir,
            &[],
            &LocalRuntimeCheck::Invalid("PE 头无效".into()),
            None,
        );
        assert!(!invalid.installed);
        assert!(invalid.invalid);
        assert!(invalid.status_text.contains("PE 头无效"));
        assert!(invalid.hint_text.contains(LocalEngine::Sherpa.exe_name()));

        let ready = RuntimeCardView::build(
            LocalEngine::Llama,
            dir,
            &[],
            &LocalRuntimeCheck::Ready,
            None,
        );
        assert!(ready.installed);
        assert!(!ready.running);
        assert!(ready.hint_text.is_empty());
        assert!(ready.status_text.contains("已就绪"));

        let prog = LocalDownloadProgress {
            model_id: LocalEngine::Llama.download_key().into(),
            stage: LocalDownloadStage::DownloadingRuntime,
            downloaded_bytes: 50 * 1024 * 1024,
            total_bytes: Some(100 * 1024 * 1024),
            speed_bps: 10 * 1024 * 1024,
            mirror_label: "GitHub".into(),
        };
        let dl = RuntimeCardView::build(
            LocalEngine::Llama,
            dir,
            &[],
            &LocalRuntimeCheck::Missing,
            Some(&prog),
        );
        assert!(dl.downloading);
        assert!(!dl.installed);
        assert!((dl.progress - 0.5).abs() < 1e-4);
        assert!(dl.status_text.contains("50%"));
        assert!(dl.status_text.contains("10.0 MB/s"));
    }

    #[test]
    fn runtime_card_formats_single_and_multi_instance_states() {
        let dir = Path::new("D:\\local-models\\runtimes\\sherpa-onnx");

        let single_starting = RuntimeCardView::build(
            LocalEngine::Llama,
            dir,
            &[LocalRuntimeStatus::Starting {
                model_id: "qwen3-1.7b-q4".into(),
            }],
            &LocalRuntimeCheck::Ready,
            None,
        );
        assert!(single_starting.running);
        assert!(single_starting.installed);
        assert!(single_starting.status_text.contains("正在加载"));
        assert!(single_starting.status_text.contains("Qwen3 1.7B"));

        let single_running = RuntimeCardView::build(
            LocalEngine::Sherpa,
            dir,
            &[
                LocalRuntimeStatus::Stopped,
                LocalRuntimeStatus::Running {
                    model_id: "unknown-model".into(),
                    port: 19999,
                },
            ],
            &LocalRuntimeCheck::Ready,
            None,
        );
        assert!(single_running.running);
        assert!(single_running.status_text.contains("unknown-model"));
        assert!(single_running.status_text.contains("127.0.0.1:19999"));

        let multi = RuntimeCardView::build(
            LocalEngine::Sherpa,
            dir,
            &[
                LocalRuntimeStatus::Running {
                    model_id: "sherpa-sensevoice-small-int8".into(),
                    port: 10001,
                },
                LocalRuntimeStatus::Starting {
                    model_id: "sherpa-funasr-nano-int8".into(),
                },
            ],
            &LocalRuntimeCheck::Ready,
            None,
        );
        assert!(multi.running);
        assert!(multi.status_text.contains("正在加载"));
        assert!(multi.status_text.contains("2 个实例"));
        assert!(multi.status_text.contains(" + "));
    }

    #[test]
    fn size_and_download_status_formatting_handles_all_stages() {
        assert_eq!(format_size_mb(512), "512 MB");
        assert_eq!(format_size_mb(1024), "1.00 GB");
        assert_eq!(format_size_mb(2293), "2.24 GB");

        assert_eq!(format_bytes_human(0), "0.0 MB");
        assert_eq!(format_bytes_human(15 * 1024 * 1024), "15.0 MB");
        assert_eq!(format_bytes_human(2 * 1024 * 1024 * 1024), "2.00 GB");

        let mk = |stage, downloaded, total, speed, mirror: &str| LocalDownloadProgress {
            model_id: "m".into(),
            stage,
            downloaded_bytes: downloaded,
            total_bytes: total,
            speed_bps: speed,
            mirror_label: mirror.into(),
        };

        assert_eq!(
            format_download_status(&mk(LocalDownloadStage::Preparing, 0, None, 0, "")),
            "正在准备下载..."
        );
        assert_eq!(
            format_download_status(&mk(LocalDownloadStage::ExtractingRuntime, 0, None, 0, "")),
            "正在解压推理引擎..."
        );
        assert_eq!(
            format_download_status(&mk(LocalDownloadStage::ExtractingModel, 0, None, 0, "魔搭社区")),
            "正在解压模型文件..."
        );
        assert!(
            format_download_status(&mk(
                LocalDownloadStage::DownloadingModel,
                5 * 1024 * 1024,
                None,
                0,
                "魔搭社区"
            ))
            .contains("5.0 MB")
        );
        assert_eq!(
            format_download_status(&mk(LocalDownloadStage::Verifying, 0, None, 0, "")),
            "正在校验文件完整性..."
        );
        assert_eq!(
            format_download_status(&mk(LocalDownloadStage::Done, 1, Some(1), 0, "")),
            "下载完成"
        );
        assert_eq!(
            format_download_status(&mk(LocalDownloadStage::Cancelled, 0, None, 0, "")),
            "已取消下载"
        );
        assert_eq!(
            format_download_status(&mk(
                LocalDownloadStage::Failed("超时".into()),
                0,
                None,
                0,
                ""
            )),
            "失败：超时"
        );
    }
}
