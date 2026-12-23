//! Windows TSF UILess + IMM32 virtual/physical IME bridge for VR Mode.
//!
//! All Win32/COM/TSF/IMM32 FFI calls are delegated to `vrc-platform::win32::vr_ime`.

#![cfg(windows)]

use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{debug, info, warn};
use vrc_platform::win32::vk;
use vrc_platform::win32::vr_ime::{CjkToggleOutcome, ComApartment, ImeHostWindow, TsfRuntime};

mod candidates;

pub use candidates::CandidateBarState;
use candidates::CandidatePager;

use crate::desktop_overlay::OverlayTextEvent;

const IME_BADGE_POLL_INTERVAL: Duration = Duration::from_millis(250);
const IME_BADGE_FAST_POLL_INTERVAL: Duration = Duration::from_millis(40);
const IME_BADGE_FAST_POLL_WINDOW: Duration = Duration::from_millis(400);

/// Per-frame output from [`VrImeBridge::tick`].
#[derive(Debug, Default)]
pub struct VrImeTickResult {
    pub text_events: Vec<OverlayTextEvent>,
    pub candidates_changed: bool,
    pub ime_badge_changed: bool,
}

/// Hosts the hidden Win32 IME window and TSF UILess sink for VR Mode.
pub struct VrImeBridge {
    // Fields drop in declaration order: disconnect TSF, destroy the host, then release COM.
    tsf: Option<TsfRuntime>,
    window: ImeHostWindow,
    _com: Option<ComApartment>,
    active: bool,
    pager: CandidatePager,
    cached_badge: String,
    cached_native_mode: bool,
    last_badge_poll: Instant,
    fast_poll_until: Option<Instant>,
}

impl VrImeBridge {
    pub fn create() -> Result<Self> {
        let com = ComApartment::initialize();
        let window = ImeHostWindow::create()?;
        let capture = window.tsf_capture();
        let tsf = match TsfRuntime::create(&capture) {
            Ok(rt) => {
                info!("Initialized Windows TSF UILess candidate bridge for VR keyboard");
                Some(rt)
            }
            Err(err) => {
                warn!(%err, "TSF UILess unavailable; falling back to IMM32 candidate queries");
                None
            }
        };
        let (badge, native_mode) = window.query_ime_badge(tsf.as_ref());
        Ok(Self {
            tsf,
            window,
            _com: com,
            active: false,
            pager: CandidatePager::default(),
            cached_badge: badge,
            cached_native_mode: native_mode,
            last_badge_poll: Instant::now(),
            fast_poll_until: None,
        })
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_ime_composing(&self) -> bool {
        self.window.is_ime_composing()
    }

    pub fn candidates(&self) -> &CandidateBarState {
        self.pager.visible()
    }

    pub fn ime_badge(&self) -> (&str, bool) {
        (&self.cached_badge, self.cached_native_mode)
    }

    /// Activate or deactivate Win32 foreground focus borrowing for VR typing.
    pub fn set_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        self.active = active;
        self.window.set_capture_active(active);
        if active {
            self.window.capture_prev_foreground();
            self.window.acquire_focus();
        } else {
            self.fast_poll_until = None;
            self.cancel_composition();
            self.window.hide_and_restore();
        }
    }

    /// Ensure our off-screen IME host holds Win32 foreground focus before injecting a VR key.
    pub fn ensure_focus(&mut self) -> bool {
        if !self.active {
            self.set_active(true);
        }
        if !self.window.is_foreground() {
            self.window.capture_prev_foreground();
            self.window.acquire_focus();
        }
        self.window.is_foreground()
    }

    pub fn cancel_composition(&mut self) {
        self.window.cancel_composition();
        self.window.set_ime_composing(false);
        self.clear_candidates();
    }

    fn clear_candidates(&mut self) {
        self.pager.clear();
        self.window.clear_capture_and_imm();
    }

    fn complete_composition_before_direct_event(&mut self) {
        if self.window.is_ime_composing() {
            // Complete any active IME composition and drain queued Win32 messages first so
            // `ImeCommit` + `ImeEnd` arrive strictly ahead of the appended direct event.
            self.window.complete_composition();
            self.window.pump_window_messages();
            self.window.set_ime_composing(false);
            self.clear_candidates();
        }
    }

    /// Inject a virtual key press + release via `SendInput` (hardware scancode).
    pub fn send_virtual_key(&mut self, vk_code: u16, shift: bool) {
        if vk_code != vk::PRIOR {
            self.pager.pending_last_sub_page = false;
        }
        if !self.ensure_focus() {
            warn!(
                vk = vk_code,
                "Skipped VR virtual key SendInput because IME host could not acquire foreground focus"
            );
            return;
        }
        self.window.send_virtual_key_input(vk_code, shift);
    }

    /// Toggle between CJK native mode (e.g. 中文 / あ / 한) and alphanumeric mode (英 / A).
    /// If the current layout is pure English, cycles to the next installed layout instead.
    pub fn toggle_ime_native_mode(&mut self) {
        self.ensure_focus();
        self.window.pump_window_messages();
        self.complete_composition_before_direct_event();
        match self.window.toggle_cjk_native_mode(self.tsf.as_ref()) {
            CjkToggleOutcome::NotCjkLayout => {
                self.cycle_input_language();
                return;
            }
            CjkToggleOutcome::Applied | CjkToggleOutcome::Unchanged => {}
            CjkToggleOutcome::DispatchedHotkeyFallback => {
                // `SendInput` toggle keys are processed asynchronously by the IME host;
                // poll the badge faster for a short window so the UI updates promptly.
                self.fast_poll_until = Some(Instant::now() + IME_BADGE_FAST_POLL_WINDOW);
            }
        }
        self.window.mark_lang_changed();
    }

    /// Cycle installed Windows input methods / keyboard languages (`Win + Space` with HKL fallback).
    pub fn cycle_input_language(&mut self) {
        self.ensure_focus();
        self.window.cycle_input_language();
        self.fast_poll_until = Some(Instant::now() + IME_BADGE_FAST_POLL_WINDOW);
        self.window.mark_lang_changed();
    }

    /// Commit direct Unicode text (e.g. from the VR keyboard's punctuation/symbol layer)
    /// without going through IME pinyin interpretation.
    pub fn send_direct_text(&mut self, text: &str) {
        self.pager.pending_last_sub_page = false;
        self.complete_composition_before_direct_event();
        for ch in text.chars() {
            self.window.push_event(OverlayTextEvent::CharInput(ch));
        }
    }

    /// Insert a newline in FIFO order after cleanly completing any active IME composition.
    pub fn send_newline(&mut self) {
        self.pager.pending_last_sub_page = false;
        self.complete_composition_before_direct_event();
        self.window.push_event(OverlayTextEvent::NewlineRequested);
    }

    /// Commit the candidate at 0-based `page_slot` in the visible 5-item VR candidate bar.
    pub fn select_candidate(&mut self, page_slot: usize) {
        self.pager.pending_last_sub_page = false;
        let Some(digit_vk) = candidate_slot_to_vk(&self.candidates().ime_digit_slots, page_slot)
        else {
            return;
        };
        debug!(
            page_slot,
            digit_vk, "Selecting VR IME candidate via digit key"
        );
        self.send_virtual_key(digit_vk, false);
    }

    /// Flip the active IME candidate list to the previous or next 5-item page.
    pub fn page_candidates(&mut self, next: bool) {
        if let Some(vk_code) = self.pager.turn_page(next) {
            self.send_virtual_key(vk_code, false);
        }
    }

    /// Pump pending Win32 messages for the IME host window and collect FIFO events + candidate updates.
    pub fn tick(&mut self) -> VrImeTickResult {
        self.window.pump_window_messages();
        let (text_events, update) = self.window.drain_tick_updates();
        let mut out = VrImeTickResult {
            text_events,
            candidates_changed: self.pager.refresh(update),
            ime_badge_changed: false,
        };

        // Refresh live IME language/mode badge at low frequency (or immediately on
        // WM_INPUTLANGCHANGE / IMN_SETCONVERSIONMODE, or faster right after a hotkey fallback)
        // to avoid hammering TSF/IMM32 COM IPC at 60Hz.
        let now = Instant::now();
        let fast_polling = self
            .fast_poll_until
            .is_some_and(|deadline| now < deadline);
        if !fast_polling {
            self.fast_poll_until = None;
        }
        let poll_interval = if fast_polling {
            IME_BADGE_FAST_POLL_INTERVAL
        } else {
            IME_BADGE_POLL_INTERVAL
        };
        let lang_changed = self.window.take_lang_changed();
        if lang_changed || (self.active && now.duration_since(self.last_badge_poll) >= poll_interval)
        {
            self.last_badge_poll = now;
            let (badge, native_mode) = self.window.query_ime_badge(self.tsf.as_ref());
            if lang_changed
                || badge != self.cached_badge
                || native_mode != self.cached_native_mode
            {
                self.window.clear_lang_changed();
                if badge != self.cached_badge || native_mode != self.cached_native_mode {
                    self.fast_poll_until = None;
                }
                self.cached_badge = badge;
                self.cached_native_mode = native_mode;
                out.ime_badge_changed = true;
            }
        }

        out
    }
}

impl Drop for VrImeBridge {
    fn drop(&mut self) {
        self.set_active(false);
    }
}

/// Map a 0-based VR candidate bar slot into the Win32 virtual-key code (`'1'..'9'`, `'0'` for 10th).
/// Returns `None` when the slot is out of range so stale/rapid clicks never type raw digits.
fn candidate_slot_to_vk(ime_digit_slots: &[u8], page_slot: usize) -> Option<u16> {
    let digit_slot = *ime_digit_slots.get(page_slot)?;
    match digit_slot {
        0..=8 => Some(0x31u16 + digit_slot as u16),
        9 => Some(0x30u16), // 10th item on 10-candidate IME pages is bound to `'0'`
        _ => None,
    }
}

#[cfg(test)]
impl VrImeBridge {
    pub(crate) fn seed_candidates_for_test(&mut self, reading: &str, items: Vec<String>) {
        let page = vrc_platform::win32::vr_ime::RawImePage {
            items,
            selected_in_ime_page: 0,
            ime_page_index: 0,
            ime_page_count: 1,
            reading: reading.to_string(),
        };
        let _ = self.pager.refresh(Some(page));
    }
}

#[cfg(test)]
mod tests {
    use super::candidate_slot_to_vk;

    #[test]
    fn candidate_slot_to_vk_handles_tenth_item_and_rejects_out_of_bounds() {
        let slots = [5, 6, 7, 8, 9];
        assert_eq!(candidate_slot_to_vk(&slots, 0), Some(0x36)); // '6'
        assert_eq!(candidate_slot_to_vk(&slots, 3), Some(0x39)); // '9'
        assert_eq!(candidate_slot_to_vk(&slots, 4), Some(0x30)); // '0' (10th item)
        // Out-of-bounds or empty candidate list must NOT fall back to typing a raw digit.
        assert_eq!(candidate_slot_to_vk(&slots, 5), None);
        assert_eq!(candidate_slot_to_vk(&[], 0), None);
        assert_eq!(candidate_slot_to_vk(&[10], 0), None);
    }
}
