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
    /// Date key corresponding to `cached_entries` so filter/pagination never re-read disk.
    cached_date: String,
    cached_entries: Vec<HistoryEntry>,
    filter_kind: i32, // 0=all, 1=speak, 2=translate
    visible_limit: usize,
    last_revision: u64,
    loaded_once: bool,
}

struct HistoryViewSnapshot<'a> {
    selected_date: String,
    can_prev: bool,
    can_next: bool,
    summary: String,
    visible_entries: Vec<&'a HistoryEntry>,
    remaining: usize,
}

impl HistoryUiState {
    fn new(store: SharedHistoryStore) -> Self {
        Self {
            store,
            dates: Vec::new(),
            selected_date_idx: 0,
            cached_date: String::new(),
            cached_entries: Vec::new(),
            filter_kind: 0,
            visible_limit: PAGE_SIZE,
            last_revision: u64::MAX,
            loaded_once: false,
        }
    }

    fn selected_date(&self) -> Option<&str> {
        self.dates.get(self.selected_date_idx).map(String::as_str)
    }

    fn needs_reload(&self) -> bool {
        !self.loaded_once || self.store.revision() != self.last_revision
    }

    /// Synchronize date list and current-day entries from disk into memory.
    ///
    /// Skips re-reading the daily JSONL file if the store revision and selected date are both unchanged.
    fn sync_from_store(&mut self, reset_date_to_latest: bool) {
        let rev = self.store.revision();
        let revision_changed = !self.loaded_once || rev != self.last_revision;
        let prev_date = self.selected_date().map(str::to_string);

        if revision_changed {
            self.dates = self.store.list_dates();
            self.last_revision = rev;
            self.loaded_once = true;
        }

        if self.dates.is_empty() || reset_date_to_latest {
            self.selected_date_idx = 0;
        } else if revision_changed {
            if let Some(prev) = prev_date {
                self.selected_date_idx = self.dates.iter().position(|d| d == &prev).unwrap_or(0);
            } else if self.selected_date_idx >= self.dates.len() {
                self.selected_date_idx = 0;
            }
        } else if self.selected_date_idx >= self.dates.len() {
            self.selected_date_idx = 0;
        }

        let target_date = self.selected_date().unwrap_or("").to_string();
        if target_date.is_empty() {
            self.cached_date.clear();
            self.cached_entries.clear();
        } else if revision_changed || self.cached_date != target_date {
            self.cached_entries = self.store.read_date(&target_date);
            self.cached_date = target_date;
        }
    }

    /// Build the filtered and paginated view strictly from cached in-memory entries.
    fn build_view(&self) -> HistoryViewSnapshot<'_> {
        let selected_date = self.selected_date().unwrap_or("").to_string();

        // Filter by channel and present newest entries first so recent speech is immediately visible.
        let filtered: Vec<&HistoryEntry> = self
            .cached_entries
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
        let visible_entries = filtered.into_iter().take(shown).collect();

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

        HistoryViewSnapshot {
            selected_date,
            can_prev,
            can_next,
            summary,
            visible_entries,
            remaining,
        }
    }

    fn apply_view(&self, ui: &SettingsWindow) {
        let view = self.build_view();
        let rows: Vec<HistoryRow> = view
            .visible_entries
            .into_iter()
            .map(entry_to_history_row)
            .collect();

        if view.selected_date.is_empty()
            || ui.get_history_selected_date().as_str() != view.selected_date
        {
            ui.set_history_confirm_clear_mode(0);
        }
        ui.set_history_filter_kind(self.filter_kind);
        ui.set_history_selected_date(view.selected_date.into());
        ui.set_history_can_prev_date(view.can_prev);
        ui.set_history_can_next_date(view.can_next);
        ui.set_history_summary_text(view.summary.into());
        ui.set_history_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
        ui.set_history_has_more(view.remaining > 0);
        ui.set_history_remaining_count(view.remaining as i32);
    }

    fn refresh(&mut self, ui: &SettingsWindow, reset_date_to_latest: bool) {
        self.sync_from_store(reset_date_to_latest);
        self.apply_view(ui);
    }
}

fn entry_to_history_row(entry: &HistoryEntry) -> HistoryRow {
    let (is_speak, badge_text, badge_color, lang_text) = match entry.kind {
        HistoryKind::Speak => {
            // Keep the circular avatar label compact ("我"); surface translation-only mode as a tag pill.
            let tag = if entry.translation_only {
                "仅译文".to_string()
            } else {
                String::new()
            };
            (true, "我".to_string(), Color::from_rgb_u8(56, 189, 248), tag)
        }
        HistoryKind::Translate => {
            let speaker = if entry.speaker_id.trim().is_empty() {
                "S1".to_string()
            } else {
                entry.speaker_id.trim().to_string()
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
        if st.needs_reload() {
            st.refresh(ui, false);
        }
    }

    /// Switch `SettingsWindow` to the History tab with the requested channel filter (`0/1/2`).
    pub(super) fn open_tab(&self, ui: &SettingsWindow, filter_kind: i32) {
        ui.set_history_confirm_clear_mode(0);
        ui.set_active_tab(HISTORY_TAB_INDEX);
        let mut st = self.state.borrow_mut();
        st.filter_kind = filter_kind.clamp(0, 2);
        st.visible_limit = PAGE_SIZE;
        st.refresh(ui, true);
        ui.invoke_reset_body_scroll();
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

    let state = Rc::new(RefCell::new(HistoryUiState::new(store)));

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
                        if guard.needs_reload() {
                            guard.refresh(&ui, false);
                        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_history_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vrc-settings-history-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn filter_and_pagination_reuse_cached_entries_until_revision_changes() {
        let dir = temp_history_dir("cache");
        let store = SharedHistoryStore::open(dir.clone(), true, 30);
        for i in 0..(PAGE_SIZE + 5) {
            store.record_speak(&format!("speak {i}"), &[], false);
        }
        store.record_translate("S1", "ja", "こんにちは", "你好", false);

        let mut st = HistoryUiState::new(store.clone());
        assert!(st.needs_reload());
        st.sync_from_store(false);
        assert!(!st.needs_reload());
        let date = st.selected_date().unwrap().to_string();
        assert_eq!(st.cached_entries.len(), PAGE_SIZE + 6);

        // Initial view: newest first, paginated at PAGE_SIZE.
        let v0 = st.build_view();
        assert_eq!(v0.visible_entries.len(), PAGE_SIZE);
        assert_eq!(v0.remaining, 6);
        assert_eq!(v0.visible_entries[0].kind, HistoryKind::Translate);

        // Mutate the file out-of-band without bumping store revision to prove
        // filter switches and "load more" stay purely in-memory on the cache.
        fs::remove_file(dir.join(format!("{date}.jsonl"))).unwrap();

        st.filter_kind = 1; // Speak only
        st.sync_from_store(false);
        let v_speak = st.build_view();
        assert_eq!(v_speak.visible_entries.len(), PAGE_SIZE);
        assert_eq!(v_speak.remaining, 5);
        assert!(v_speak.visible_entries.iter().all(|e| e.kind == HistoryKind::Speak));

        st.visible_limit = st.visible_limit.saturating_add(PAGE_SIZE);
        st.sync_from_store(false);
        let v_more = st.build_view();
        assert_eq!(v_more.visible_entries.len(), PAGE_SIZE + 5);
        assert_eq!(v_more.remaining, 0);

        // Bumping store revision triggers a fresh read from disk.
        store.record_speak("fresh line", &[], false);
        assert!(st.needs_reload());
        st.sync_from_store(false);
        assert_eq!(st.cached_entries.len(), 1);
        assert_eq!(st.cached_entries[0].original_text, "fresh line");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_dates_loads_new_day_and_updates_navigation_bounds() {
        let dir = temp_history_dir("dates");
        fs::create_dir_all(&dir).unwrap();
        let entry_old = HistoryEntry {
            timestamp: "2026-12-28T10:00:00+08:00".into(),
            kind: HistoryKind::Speak,
            speaker_id: String::new(),
            source_lang: String::new(),
            original_text: "old day".into(),
            translated_text: String::new(),
            translations: Vec::new(),
            translation_only: false,
            single_line_original: false,
        };
        let entry_new = HistoryEntry {
            timestamp: "2026-12-30T10:00:00+08:00".into(),
            original_text: "new day".into(),
            ..entry_old.clone()
        };
        fs::write(
            dir.join("2026-12-28.jsonl"),
            format!("{}\n", serde_json::to_string(&entry_old).unwrap()),
        )
        .unwrap();
        fs::write(
            dir.join("2026-12-30.jsonl"),
            format!("{}\n", serde_json::to_string(&entry_new).unwrap()),
        )
        .unwrap();

        let store = SharedHistoryStore::open(dir.clone(), true, 0);
        let mut st = HistoryUiState::new(store);
        st.sync_from_store(true);

        let v_new = st.build_view();
        assert_eq!(v_new.selected_date, "2026-12-30");
        assert!(v_new.can_prev);
        assert!(!v_new.can_next);
        assert_eq!(v_new.visible_entries[0].original_text, "new day");

        // Move to older date; cache must load the newly selected date even without revision change.
        st.selected_date_idx += 1;
        st.sync_from_store(false);
        let v_old = st.build_view();
        assert_eq!(v_old.selected_date, "2026-12-28");
        assert!(!v_old.can_prev);
        assert!(v_old.can_next);
        assert_eq!(v_old.visible_entries[0].original_text, "old day");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn entry_to_history_row_keeps_avatar_labels_compact_and_moves_mode_to_tag() {
        let speak_normal = HistoryEntry {
            timestamp: "2026-12-30T22:18:45+08:00".into(),
            kind: HistoryKind::Speak,
            speaker_id: String::new(),
            source_lang: String::new(),
            original_text: "你好".into(),
            translated_text: String::new(),
            translations: Vec::new(),
            translation_only: false,
            single_line_original: false,
        };
        let row_normal = entry_to_history_row(&speak_normal);
        assert!(row_normal.is_speak);
        assert_eq!(row_normal.badge_text.as_str(), "我");
        assert_eq!(row_normal.lang_text.as_str(), "");
        assert_eq!(row_normal.time_text.as_str(), "22:18:45");

        let speak_trans_only = HistoryEntry {
            translation_only: true,
            ..speak_normal.clone()
        };
        let row_trans_only = entry_to_history_row(&speak_trans_only);
        assert!(row_trans_only.is_speak);
        assert_eq!(row_trans_only.badge_text.as_str(), "我");
        assert_eq!(row_trans_only.lang_text.as_str(), "仅译文");

        let translate_blank_speaker = HistoryEntry {
            timestamp: "2026-12-30T22:18:30+08:00".into(),
            kind: HistoryKind::Translate,
            speaker_id: "   ".into(),
            source_lang: " ja ".into(),
            original_text: "こんにちは".into(),
            translated_text: "你好".into(),
            translations: Vec::new(),
            translation_only: false,
            single_line_original: false,
        };
        let row_t = entry_to_history_row(&translate_blank_speaker);
        assert!(!row_t.is_speak);
        assert_eq!(row_t.badge_text.as_str(), "S1");
        assert_eq!(row_t.lang_text.as_str(), "JA");
        assert_eq!(row_t.primary_text.as_str(), "你好");
        assert_eq!(row_t.secondary_text.as_str(), "こんにちは");
    }
}
