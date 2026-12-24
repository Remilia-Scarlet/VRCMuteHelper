//! Global and contextual desktop hotkey state machine backed by `vrc-platform::win32::hotkeys`.

use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{debug, info, warn};
use vrc_core::{DesktopModeConfig, HotkeySpec};
use vrc_platform::win32::hotkeys::{
    foreground_hwnd_raw, is_hwnd_process, HotkeyModifiers, HotkeyWindow,
};

const HOTKEY_ID_SPEAK: i32 = 0x4101;
const HOTKEY_ID_TRANSLATE: i32 = 0x4102;
const HOTKEY_ID_CLICK_THROUGH: i32 = 0x4103;
const HOTKEY_ID_SEND_CHATBOX: i32 = 0x4104;
const HOTKEY_ID_CLEAR_DRAFT: i32 = 0x4105;
const DRAFT_RETRY_DELAY: Duration = Duration::from_secs(1);
const DRAFT_SLOTS: [(i32, &str); 2] = [
    (HOTKEY_ID_SEND_CHATBOX, "发送到 Chatbox"),
    (HOTKEY_ID_CLEAR_DRAFT, "清空"),
];

/// Global and contextual hotkey triggers emitted by `GlobalHotkeyHost`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopHotkeyEvent {
    ToggleSpeak,
    ToggleTranslate,
    ToggleClickThrough,
    SendChatbox,
    ClearDraft,
}

fn spec_to_mods(spec: HotkeySpec) -> HotkeyModifiers {
    HotkeyModifiers {
        alt: spec.alt,
        ctrl: spec.ctrl,
        shift: spec.shift,
        win: spec.win,
    }
}

fn id_to_event(id: i32) -> Option<DesktopHotkeyEvent> {
    match id {
        HOTKEY_ID_SPEAK => Some(DesktopHotkeyEvent::ToggleSpeak),
        HOTKEY_ID_TRANSLATE => Some(DesktopHotkeyEvent::ToggleTranslate),
        HOTKEY_ID_CLICK_THROUGH => Some(DesktopHotkeyEvent::ToggleClickThrough),
        HOTKEY_ID_SEND_CHATBOX => Some(DesktopHotkeyEvent::SendChatbox),
        HOTKEY_ID_CLEAR_DRAFT => Some(DesktopHotkeyEvent::ClearDraft),
        _ => None,
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
enum DraftStatus {
    #[default]
    Inactive,
    RetryAt(Instant),
    Ready,
}

#[derive(Default)]
struct DraftHotkeys {
    specs: [Option<HotkeySpec>; 2],
    registered_ids: Vec<i32>,
    status: DraftStatus,
}

impl DraftHotkeys {
    /// Only retry missing registrations. A persistent conflict should neither
    /// interrupt working bindings nor trigger a new settings banner every frame.
    fn register_missing(
        &mut self,
        now: Instant,
        mut register: impl FnMut(i32, HotkeySpec) -> Result<(), String>,
    ) -> Vec<String> {
        match self.status {
            DraftStatus::Ready => return Vec::new(),
            DraftStatus::RetryAt(deadline) if now < deadline => return Vec::new(),
            _ => {}
        }
        let first_attempt = self.status == DraftStatus::Inactive;
        let mut warnings = Vec::new();
        let mut status = DraftStatus::Ready;
        for ((id, label), spec) in DRAFT_SLOTS.into_iter().zip(self.specs) {
            let Some(spec) = spec else { continue };
            if self.registered_ids.contains(&id) {
                continue;
            }
            match register(id, spec) {
                Ok(()) => {
                    self.registered_ids.push(id);
                    debug!(action = label, hotkey = %spec, "Activated contextual desktop hotkey");
                }
                Err(err) => {
                    status = DraftStatus::RetryAt(now + DRAFT_RETRY_DELAY);
                    if first_attempt {
                        warn!(action = label, hotkey = %spec, %err, "Failed to activate contextual hotkey");
                        warnings.push(format!(
                            "{label} ({spec}) 注册失败，可能与其他快捷键或软件冲突"
                        ));
                    }
                }
            }
        }
        self.status = status;
        warnings
    }

    fn deactivate(&mut self) -> impl Iterator<Item = i32> + '_ {
        self.status = DraftStatus::Inactive;
        self.registered_ids.drain(..)
    }
}

/// Message-only Win32 window owning global and contextual desktop hotkeys.
pub struct GlobalHotkeyHost {
    window: HotkeyWindow,
    registered_ids: Vec<i32>,
    draft: DraftHotkeys,
    suspended: bool,
    last_specs: [Option<HotkeySpec>; 3],
    last_fg_hwnd: isize,
    last_fg_is_vrchat: bool,
}

impl GlobalHotkeyHost {
    pub fn create() -> Result<Self> {
        let window = HotkeyWindow::create()?;
        Ok(Self {
            window,
            registered_ids: Vec::new(),
            draft: DraftHotkeys::default(),
            suspended: false,
            last_specs: [None, None, None],
            last_fg_hwnd: 0,
            last_fg_is_vrchat: false,
        })
    }

    /// Returns `true` when `VRChat.exe` or `extra_hwnd` (e.g. Speak HUD) currently owns the
    /// foreground window (process lookup cached per HWND).
    pub fn is_vrchat_or_hwnd_foreground(&mut self, extra_hwnd: isize) -> bool {
        let raw = foreground_hwnd_raw();
        if raw != 0 && raw == extra_hwnd {
            return true;
        }
        if raw != self.last_fg_hwnd {
            self.last_fg_hwnd = raw;
            self.last_fg_is_vrchat = is_hwnd_process(raw, "VRChat.exe");
        }
        self.last_fg_is_vrchat
    }

    /// Register Send / Clear only while the caller's draft context is active.
    /// Return conflicts once per activation; subsequent ticks retry silently.
    pub fn sync_draft_hotkeys(&mut self, should_be_active: bool) -> Vec<String> {
        if !should_be_active || self.suspended {
            self.unregister_draft();
            return Vec::new();
        }
        let window = &self.window;
        self.draft.register_missing(Instant::now(), |id, spec| {
            window.register(id, spec_to_mods(spec), spec.vk)
        })
    }

    /// Apply hotkey strings from `DesktopModeConfig`. Returns warning descriptions for any
    /// hotkeys that could not be parsed or were already claimed by another application.
    pub fn apply_config(&mut self, cfg: &DesktopModeConfig) -> Vec<String> {
        let mut warnings = Vec::new();
        let entries = [
            ("开关 Speak 窗口", &cfg.hotkey_toggle_speak),
            ("开关 Translate 窗口", &cfg.hotkey_toggle_translate),
            ("切换鼠标穿透", &cfg.hotkey_toggle_click_through),
        ];

        let mut parsed = [None, None, None];
        for (i, (label, raw)) in entries.iter().enumerate() {
            match HotkeySpec::parse(raw) {
                Ok(spec) => parsed[i] = spec,
                Err(err) => warnings.push(format!("{label}: {err}")),
            }
        }
        self.last_specs = parsed;

        let draft_entries = [&cfg.hotkey_send_chatbox, &cfg.hotkey_clear_draft];
        for (i, raw) in draft_entries.into_iter().enumerate() {
            let (_, label) = DRAFT_SLOTS[i];
            self.draft.specs[i] = match HotkeySpec::parse_contextual(raw) {
                Ok(spec) => spec,
                Err(err) => {
                    warnings.push(format!("{label}: {err}"));
                    None
                }
            };
        }

        if self.suspended {
            return warnings;
        }
        // Release old draft bindings before globals, so the two can swap keys.
        let draft_requested = self.draft.status != DraftStatus::Inactive;
        self.unregister_draft();
        warnings.extend(self.reregister_all());
        if draft_requested {
            warnings.extend(self.sync_draft_hotkeys(true));
        }
        warnings
    }

    /// Temporarily unregister all global & contextual hotkeys while recording a new binding in the Settings UI.
    pub fn set_suspended(&mut self, suspended: bool) -> Vec<String> {
        if self.suspended == suspended {
            return Vec::new();
        }
        self.suspended = suspended;
        if suspended {
            self.unregister_all();
            self.unregister_draft();
            self.window.clear_fired_ids();
            Vec::new()
        } else {
            self.reregister_all()
        }
    }

    pub fn drain_events(&mut self) -> Vec<DesktopHotkeyEvent> {
        if self.suspended {
            self.window.clear_fired_ids();
            return Vec::new();
        }
        self.window
            .drain_fired_ids()
            .into_iter()
            .filter_map(id_to_event)
            .collect()
    }

    fn unregister_all(&mut self) {
        for id in self.registered_ids.drain(..) {
            self.window.unregister(id);
        }
    }

    fn unregister_draft(&mut self) {
        for id in self.draft.deactivate() {
            self.window.unregister(id);
        }
    }

    fn reregister_all(&mut self) -> Vec<String> {
        self.unregister_all();
        let mut warnings = Vec::new();
        let slots = [
            (HOTKEY_ID_SPEAK, "开关 Speak 窗口", self.last_specs[0]),
            (HOTKEY_ID_TRANSLATE, "开关 Translate 窗口", self.last_specs[1]),
            (HOTKEY_ID_CLICK_THROUGH, "切换鼠标穿透", self.last_specs[2]),
        ];
        for (id, label, spec_opt) in slots {
            let Some(spec) = spec_opt else {
                continue;
            };
            match self.window.register(id, spec_to_mods(spec), spec.vk) {
                Ok(()) => {
                    self.registered_ids.push(id);
                    info!(action = label, hotkey = %spec, "Registered global desktop hotkey");
                }
                Err(err) => {
                    warn!(action = label, hotkey = %spec, %err, "Failed to register global hotkey");
                    warnings.push(format!("{} ({}) 注册失败，可能与其他软件冲突", label, spec));
                }
            }
        }
        warnings
    }
}

impl Drop for GlobalHotkeyHost {
    fn drop(&mut self) {
        self.unregister_draft();
        self.unregister_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft_bindings() -> DraftHotkeys {
        DraftHotkeys {
            specs: ["Enter", "Backspace"].map(|raw| HotkeySpec::parse_contextual(raw).unwrap()),
            ..Default::default()
        }
    }

    #[test]
    fn partial_conflict_warns_once_and_only_retries_failed_binding() {
        let mut draft = draft_bindings();
        let now = Instant::now();
        let warnings = draft.register_missing(now, |id, _| {
            if id == HOTKEY_ID_SEND_CHATBOX {
                Ok(())
            } else {
                Err("conflict".into())
            }
        });
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("清空 (Backspace)") && warnings[0].contains("冲突"));
        assert_eq!(draft.registered_ids, [HOTKEY_ID_SEND_CHATBOX]);
        assert_eq!(draft.status, DraftStatus::RetryAt(now + DRAFT_RETRY_DELAY));
        assert!(draft
            .register_missing(now, |_, _| panic!("early retry"))
            .is_empty());

        let retry = now + DRAFT_RETRY_DELAY;
        assert!(draft
            .register_missing(retry, |id, _| {
                assert_eq!(id, HOTKEY_ID_CLEAR_DRAFT);
                Err("conflict".into())
            })
            .is_empty());
        assert_eq!(
            draft.status,
            DraftStatus::RetryAt(retry + DRAFT_RETRY_DELAY)
        );
        assert!(draft
            .register_missing(retry + DRAFT_RETRY_DELAY, |id, _| {
                assert_eq!(id, HOTKEY_ID_CLEAR_DRAFT);
                Ok(())
            })
            .is_empty());
        assert_eq!(draft.status, DraftStatus::Ready);
        assert!(draft
            .register_missing(retry + DRAFT_RETRY_DELAY, |_, _| panic!(
                "duplicate registration"
            ))
            .is_empty());
        assert_eq!(
            draft.deactivate().collect::<Vec<_>>(),
            [HOTKEY_ID_SEND_CHATBOX, HOTKEY_ID_CLEAR_DRAFT]
        );
    }

    #[test]
    fn all_conflicts_remain_pending_and_deactivation_resets_retry() {
        let mut draft = draft_bindings();
        let now = Instant::now();
        let warnings = draft.register_missing(now, |_, _| Err("conflict".into()));
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("发送到 Chatbox (Enter)"));
        assert!(matches!(draft.status, DraftStatus::RetryAt(_)));
        assert_eq!(draft.deactivate().count(), 0);
        assert_eq!(draft.status, DraftStatus::Inactive);

        draft.specs[1] = None;
        assert!(draft.register_missing(now, |_, _| Ok(())).is_empty());
        assert_eq!(draft.registered_ids, [HOTKEY_ID_SEND_CHATBOX]);
        assert_eq!(draft.status, DraftStatus::Ready);
    }
}
