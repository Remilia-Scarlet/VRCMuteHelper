//! History tab state synchronization, pagination, clipboard copy, and retention controls.

use std::cell::RefCell;
use std::fs;
use std::path::Path;
use std::rc::Rc;

use tracing::{info, warn};
use vrc_core::{HistoryEntry, HistoryKind, SharedHistoryStore};
use vrc_render::{Color, ComponentHandle, HistoryRow, ModelRc, SettingsWindow, VecModel};

use crate::config_save::ConfigSave;
use crate::translate_session::speaker_color_rgb;

const PAGE_SIZE: usize = 50;

/// Tab index of the History page inside `SettingsWindow`.
pub(super) const HISTORY_TAB_INDEX: i32 = 5;

struct HistoryUiState {
    store: SharedHistoryStore,
    dates: Vec<String>,
    selected_date_idx: usize,
    filter_kind: i32, // 0=all, 1=speak, 2=translate
    visible_limit: usize,
    last_revision: u64,
    loaded_once: bool,
}

impl HistoryUiState {
    fn selected_date(&self) -> Option<&str> {
        self.dates.get(self.selected_date_idx).map(String::as_str)
    }

    fn refresh(&mut self, ui: &SettingsWindow, reset_date_to_latest: bool) {
        let prev_date = self.selected_date().map(str::to_string);
        self.dates = self.store.list_dates();
        self.last_revision = self.store.revision();
        self.loaded_once = true;

        if self.dates.is_empty() {
            self.selected_date_idx = 0;
        } else if reset_date_to_latest {
            self.selected_date_idx = 0;
        } else if let Some(prev) = prev_date {
            self.selected_date_idx = self.dates.iter().position(|d| d == &prev).unwrap_or(0);
        } else if self.selected_date_idx >= self.dates.len() {
            self.selected_date_idx = 0;
        }

        let selected_date = self.selected_date().unwrap_or("").to_string();
        let all_entries = if selected_date.is_empty() {
            Vec::new()
        } else {
            self.store.read_date(&selected_date)
        };

        // Filter by channel and present newest entries first so recent speech is immediately visible.
        let filtered: Vec<&HistoryEntry> = all_entries
            .iter()
            .rev()
            .filter(|entry| match self.filter_kind {
                1 => entry.kind == HistoryKind::Speak,
                2 => entry.kind == HistoryKind::Translate,
                _ => true,
            })
            .collect();

        let total = filtered.len();
        let shown = total.min(self.visible_limit);
        let remaining = total.saturating_sub(shown);
        let rows: Vec<HistoryRow> = filtered
            .into_iter()
            .take(shown)
            .map(entry_to_history_row)
            .collect();

        // `dates` is sorted descending (index 0 = newest).
        // Previous (older) moves to index + 1; Next (newer) moves to index - 1.
        let can_prev = self.selected_date_idx + 1 < self.dates.len();
        let can_next = self.selected_date_idx > 0;

        let summary = if selected_date.is_empty() {
            "共 0 条".to_string()
        } else if remaining > 0 {
            format!("{} · 共 {} 条（已显示 {} 条）", selected_date, total, shown)
        } else {
            format!("{} · 共 {} 条", selected_date, total)
        };

        ui.set_history_filter_kind(self.filter_kind);
        ui.set_history_selected_date(selected_date.into());
        ui.set_history_can_prev_date(can_prev);
        ui.set_history_can_next_date(can_next);
        ui.set_history_summary_text(summary.into());
        ui.set_history_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
        ui.set_history_has_more(remaining > 0);
        ui.set_history_remaining_count(remaining as i32);
    }
}

fn entry_to_history_row(entry: &HistoryEntry) -> HistoryRow {
    let (is_speak, badge_text, badge_color, lang_text) = match entry.kind {
        HistoryKind::Speak => {
            let badge = if entry.translation_only {
                "我 · 仅译文".to_string()
            } else {
                "我".to_string()
            };
            (true, badge, Color::from_rgb_u8(56, 189, 248), String::new())
        }
        HistoryKind::Translate => {
            let speaker = if entry.speaker_id.is_empty() {
                "S1".to_string()
            } else {
                entry.speaker_id.clone()
            };
            let (r, g, b) = speaker_color_rgb(&speaker);
            let lang = entry.source_lang.trim().to_uppercase();
            (false, speaker, Color::from_rgb_u8(r, g, b), lang)
        }
    };

    HistoryRow {
        time_text: entry.display_time().into(),
        is_speak,
        badge_text: badge_text.into(),
        badge_color,
        lang_text: lang_text.into(),
        primary_text: entry.primary_text().into(),
        secondary_text: entry.secondary_text().into(),
        copy_text: entry.copy_text().into(),
    }
}

/// Handle held by `DesktopSettingsHost` to refresh the History tab on demand or on new writes.
pub(super) struct HistoryHandle {
    state: Rc<RefCell<HistoryUiState>>,
}

impl HistoryHandle {
    /// Refresh the History tab if it is currently visible and the underlying store has changed.
    pub(super) fn poll(&self, ui: &SettingsWindow) {
        if ui.get_active_tab() != HISTORY_TAB_INDEX {
            return;
        }
        let mut st = self.state.borrow_mut();
        if !st.loaded_once || st.store.revision() != st.last_revision {
            st.refresh(ui, false);
        }
    }

    /// Switch `SettingsWindow` to the History tab with the requested channel filter (`0/1/2`).
    pub(super) fn open_tab(&self, ui: &SettingsWindow, filter_kind: i32) {
        ui.set_history_confirm_clear_mode(0);
        ui.set_active_tab(HISTORY_TAB_INDEX);
        ui.invoke_reset_body_scroll();
        let mut st = self.state.borrow_mut();
        st.filter_kind = filter_kind.clamp(0, 2);
        st.visible_limit = PAGE_SIZE;
        st.refresh(ui, true);
    }
}

pub(super) fn bind(
    ui: &SettingsWindow,
    save: &ConfigSave,
    store: SharedHistoryStore,
    copy_text: impl Fn(&str) -> bool + 'static,
) -> HistoryHandle {
    let initial_cfg = save.config().history.clone();
    ui.set_history_enabled(initial_cfg.enabled);
    ui.set_history_retention_days(initial_cfg.retention_days as i32);

    let state = Rc::new(RefCell::new(HistoryUiState {
        store,
        dates: Vec::new(),
        selected_date_idx: 0,
        filter_kind: 0,
        visible_limit: PAGE_SIZE,
        last_revision: u64::MAX,
        loaded_once: false,
    }));

    // Tab switched via sidebar click
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_tab_selected(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = st.borrow_mut();
                guard.visible_limit = PAGE_SIZE;
                guard.refresh(&ui, false);
            }
        });
    }

    // Channel filter chip clicked
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_filter_changed(move |kind| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = st.borrow_mut();
                guard.filter_kind = kind.clamp(0, 2);
                guard.visible_limit = PAGE_SIZE;
                guard.refresh(&ui, false);
                ui.invoke_reset_body_scroll();
            }
        });
    }

    // Previous (older) date
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_prev_date_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = st.borrow_mut();
                if guard.selected_date_idx + 1 < guard.dates.len() {
                    guard.selected_date_idx += 1;
                    guard.visible_limit = PAGE_SIZE;
                    guard.refresh(&ui, false);
                    ui.invoke_reset_body_scroll();
                }
            }
        });
    }

    // Next (newer) date
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_next_date_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = st.borrow_mut();
                if guard.selected_date_idx > 0 {
                    guard.selected_date_idx -= 1;
                    guard.visible_limit = PAGE_SIZE;
                    guard.refresh(&ui, false);
                    ui.invoke_reset_body_scroll();
                }
            }
        });
    }

    // Load more entries for the current date
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_load_more_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = st.borrow_mut();
                guard.visible_limit = guard.visible_limit.saturating_add(PAGE_SIZE);
                guard.refresh(&ui, false);
            }
        });
    }

    // Copy single record to clipboard
    {
        let ui_weak = ui.as_weak();
        ui.on_history_copy_entry_clicked(move |text| {
            let copied = copy_text(text.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                if copied {
                    ui.set_status_banner("已复制历史记录到剪贴板".into());
                    ui.set_status_banner_level(1);
                } else {
                    ui.set_status_banner("复制到剪贴板失败".into());
                    ui.set_status_banner_level(3);
                }
            }
        });
    }

    // Toggle master recording switch
    {
        let st = Rc::clone(&state);
        let save = save.clone();
        let ui_weak = ui.as_weak();
        ui.on_history_toggle_enabled_clicked(move || {
            let (next_enabled, retention_days) = {
                let cur = &save.config().history;
                (!cur.enabled, cur.retention_days)
            };
            save.edit(|cfg| cfg.history.enabled = next_enabled);
            let flush_res = save.flush();
            let mut guard = st.borrow_mut();
            guard.store.set_policy(next_enabled, retention_days);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_history_enabled(next_enabled);
                guard.refresh(&ui, false);
                match flush_res {
                    Ok(()) => {
                        ui.set_status_banner(
                            if next_enabled {
                                "已开启历史记录保存"
                            } else {
                                "已暂停历史记录保存（已有记录不受影响）"
                            }
                            .into(),
                        );
                        ui.set_status_banner_level(1);
                    }
                    Err(err) => {
                        warn!(%err, "Failed to persist history.enabled change");
                        ui.set_status_banner(format!("配置保存失败：{err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            }
        });
    }

    // Change retention days policy
    {
        let st = Rc::clone(&state);
        let save = save.clone();
        let ui_weak = ui.as_weak();
        ui.on_history_retention_days_changed(move |days| {
            let days_u32 = days.max(0) as u32;
            let enabled = save.config().history.enabled;
            save.edit(|cfg| cfg.history.retention_days = days_u32);
            let flush_res = save.flush();
            let mut guard = st.borrow_mut();
            guard.store.set_policy(enabled, days_u32);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_history_retention_days(days_u32 as i32);
                guard.refresh(&ui, false);
                match flush_res {
                    Ok(()) => {
                        let msg = if days_u32 == 0 {
                            "已设置为永久保留历史记录".to_string()
                        } else {
                            format!("已设置历史记录保留 {days_u32} 天（过期文件已自动清理）")
                        };
                        ui.set_status_banner(msg.into());
                        ui.set_status_banner_level(1);
                    }
                    Err(err) => {
                        warn!(%err, "Failed to persist history.retention_days change");
                        ui.set_status_banner(format!("配置保存失败：{err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            }
        });
    }

    // Open history directory in Explorer
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_open_dir_clicked(move || {
            let dir = st.borrow().store.dir();
            match open_history_dir(&dir) {
                Ok(()) => {
                    info!(path = %dir.display(), "Opened history directory in Explorer");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner("已在资源管理器中打开历史记录目录".into());
                        ui.set_status_banner_level(1);
                    }
                }
                Err(msg) => {
                    warn!(path = %dir.display(), error = %msg, "Failed to open history directory");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(format!("打开历史记录目录失败：{msg}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            }
        });
    }

    // Clear selected date
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_clear_date_clicked(move || {
            let mut guard = st.borrow_mut();
            let Some(date) = guard.selected_date().map(str::to_string) else {
                return;
            };
            match guard.store.clear_date(&date) {
                Ok(_) => {
                    guard.visible_limit = PAGE_SIZE;
                    if let Some(ui) = ui_weak.upgrade() {
                        guard.refresh(&ui, false);
                        ui.invoke_reset_body_scroll();
                        ui.set_status_banner(format!("已清空 {date} 的历史记录").into());
                        ui.set_status_banner_level(1);
                    }
                }
                Err(err) => {
                    warn!(date = %date, %err, "Failed to clear date history");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(format!("清空 {date} 失败：{err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            }
        });
    }

    // Clear all dates
    {
        let st = Rc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_history_clear_all_clicked(move || {
            let mut guard = st.borrow_mut();
            match guard.store.clear_all() {
                Ok(removed) => {
                    guard.visible_limit = PAGE_SIZE;
                    if let Some(ui) = ui_weak.upgrade() {
                        guard.refresh(&ui, true);
                        ui.invoke_reset_body_scroll();
                        ui.set_status_banner(
                            format!("已清空全部历史记录（共删除 {removed} 天）").into(),
                        );
                        ui.set_status_banner_level(1);
                    }
                }
                Err(err) => {
                    warn!(%err, "Failed to clear all history");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(format!("清空全部历史失败：{err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            }
        });
    }

    HistoryHandle { state }
}

#[cfg(windows)]
fn open_history_dir(dir: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|err| format!("无法创建历史目录：{err}"))?;
    }
    let abs = std::path::absolute(dir).map_err(|err| format!("无法解析历史目录路径：{err}"))?;
    let raw = abs.to_string_lossy();
    if raw.is_empty() || raw.contains(['"', '\0', '\r', '\n']) {
        return Err("历史目录路径包含无效字符".to_string());
    }
    std::process::Command::new("explorer.exe")
        .raw_arg(format!("\"{raw}\""))
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}
