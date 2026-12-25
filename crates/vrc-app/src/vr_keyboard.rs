//! The preview and OpenVR hosts use the same drawer, focus and TSF lifecycle.
use std::cell::RefCell;
use std::rc::Rc;

use tracing::warn;
use vrc_render::{ModelRc, SharedString, SpeakHudHost, VecModel};

use crate::speak_input::SpeakInput;
use crate::vr_ime_bridge::VrImeBridge;

enum Action {
    ToggleDrawer,
    DraftAreaPressed,
    Key { vk: u16, shift: bool },
    DirectText(String),
    Newline,
    SelectCandidate(usize),
    PageCandidates(bool),
    ToggleImeMode,
    CycleLang,
}

pub(crate) struct VrKeyboard {
    actions: Rc<RefCell<Vec<Action>>>,
    ime: Option<VrImeBridge>,
    candidates: Rc<VecModel<SharedString>>,
}

fn focus(hud: &SpeakHudHost) {
    hud.surface.inject_window_active(true);
    if !hud.ui.invoke_draft_has_focus() {
        hud.ui.invoke_focus_draft();
    }
    hud.ui.set_editor_focused(true);
}

impl VrKeyboard {
    pub fn new(hud: &SpeakHudHost) -> Self {
        let ui = &hud.ui;
        ui.set_vr_mode(true);
        let actions = Rc::new(RefCell::new(Vec::new()));
        let q = actions.clone();
        ui.on_toggle_vr_keyboard(move || q.borrow_mut().push(Action::ToggleDrawer));
        let q = actions.clone();
        ui.on_draft_area_pressed(move || q.borrow_mut().push(Action::DraftAreaPressed));
        let q = actions.clone();
        ui.on_vr_kb_key_clicked(move |vk, shift| {
            q.borrow_mut().push(Action::Key {
                vk: vk as u16,
                shift,
            });
        });
        let q = actions.clone();
        ui.on_vr_kb_text_clicked(move |text| {
            q.borrow_mut().push(Action::DirectText(text.to_string()))
        });
        let q = actions.clone();
        ui.on_vr_kb_newline_clicked(move || q.borrow_mut().push(Action::Newline));
        let q = actions.clone();
        ui.on_vr_kb_select_candidate(move |idx| {
            if let Ok(slot) = usize::try_from(idx) {
                q.borrow_mut().push(Action::SelectCandidate(slot));
            }
        });
        let q = actions.clone();
        ui.on_vr_kb_page_candidates(move |next| q.borrow_mut().push(Action::PageCandidates(next)));
        let q = actions.clone();
        ui.on_vr_kb_toggle_ime_mode(move || q.borrow_mut().push(Action::ToggleImeMode));
        let q = actions.clone();
        ui.on_vr_kb_cycle_lang(move || q.borrow_mut().push(Action::CycleLang));
        let candidates = Rc::new(VecModel::default());
        ui.set_vr_candidates(ModelRc::from(candidates.clone()));
        let ime = match VrImeBridge::create() {
            Ok(ime) => {
                let (badge, native) = ime.ime_badge();
                ui.set_vr_ime_badge(badge.into());
                ui.set_vr_ime_native(native);
                Some(ime)
            }
            Err(err) => {
                warn!(%err, "Failed to initialize VR Windows TSF IME bridge");
                None
            }
        };
        Self {
            actions,
            ime,
            candidates,
        }
    }

    fn clear_candidates(&self, hud: &SpeakHudHost) {
        self.candidates.set_vec(Vec::new());
        hud.ui.set_vr_candidate_selected(-1);
        hud.ui.set_vr_cand_has_prev(false);
        hud.ui.set_vr_cand_has_next(false);
        hud.ui.set_vr_ime_reading("".into());
    }

    pub fn hide(&mut self, hud: &SpeakHudHost, input: &mut SpeakInput) {
        input.blur(hud);
        self.actions.borrow_mut().clear();
        if let Some(ime) = &mut self.ime {
            ime.set_active(false);
        }
        self.clear_candidates(hud);
    }

    pub fn poll_speech(
        &mut self,
        hud: &SpeakHudHost,
        input: &mut SpeakInput,
        ctrl: &mut crate::speak_session::SpeakController,
        visible: bool,
        open: bool,
    ) -> bool {
        let changed = input.mode_change(hud);
        match changed {
            Some(true) => {
                if let Some(ime) = &mut self.ime {
                    ime.cancel_composition();
                }
            }
            Some(false) if visible && open => focus(hud),
            _ => {}
        }
        let dirty = input.poll(ctrl, hud, visible);
        if input.speech_active(hud)
            && (hud.ui.get_editor_focused()
                || hud.ui.invoke_draft_has_focus()
                || self.ime.as_ref().is_some_and(VrImeBridge::is_ime_composing))
        {
            input.blur(hud);
            if let Some(ime) = &mut self.ime {
                ime.cancel_composition();
            }
            return true;
        }
        dirty || changed.is_some()
    }

    pub fn wants_focus(&self) -> bool {
        self.ime.as_ref().is_some_and(VrImeBridge::is_active)
    }

    /// Returns whether the host must resize the projected surface this frame.
    pub fn tick(
        &mut self,
        hud: &SpeakHudHost,
        input: &mut SpeakInput,
        visible: bool,
        open: &mut bool,
    ) -> bool {
        if !visible {
            if self.wants_focus() {
                self.hide(hud, input);
            }
            return false;
        }
        let occupied = input.speech_active(hud);
        let actions = std::mem::take(&mut *self.actions.borrow_mut());
        for action in actions {
            match action {
                Action::ToggleDrawer => *open = !*open,
                _ if occupied => continue,
                Action::ToggleImeMode if *open => {
                    if let Some(ime) = &mut self.ime {
                        ime.toggle_ime_native_mode();
                    }
                }
                Action::CycleLang if *open => {
                    if let Some(ime) = &mut self.ime {
                        ime.cycle_input_language();
                    }
                }
                Action::ToggleImeMode | Action::CycleLang => {}
                Action::PageCandidates(next) => {
                    if let Some(ime) = &mut self.ime {
                        ime.page_candidates(next);
                    }
                }
                Action::DraftAreaPressed => {
                    input.detach_voice();
                    focus(hud);
                }
                Action::Key { vk, shift } => {
                    focus(hud);
                    if let Some(ime) = &mut self.ime {
                        ime.send_virtual_key(vk, shift);
                    }
                }
                Action::DirectText(text) => {
                    focus(hud);
                    if let Some(ime) = &mut self.ime {
                        ime.send_direct_text(&text);
                    }
                }
                Action::Newline => {
                    focus(hud);
                    if let Some(ime) = &mut self.ime {
                        ime.send_newline();
                    } else {
                        input.insert_text(hud, "\n".into());
                    }
                }
                Action::SelectCandidate(slot) => {
                    focus(hud);
                    if let Some(ime) = &mut self.ime {
                        ime.select_candidate(slot);
                    }
                }
            }
        }
        let active = *open && !occupied;
        if active && !hud.ui.get_vr_keyboard_open() {
            focus(hud);
        }
        let mut events = Vec::new();
        if let Some(ime) = &mut self.ime {
            if ime.is_active() != active {
                ime.set_active(active);
                if active {
                    focus(hud);
                }
            }
            let result = ime.tick();
            if result.ime_badge_changed {
                let (badge, native) = ime.ime_badge();
                hud.ui.set_vr_ime_badge(badge.into());
                hud.ui.set_vr_ime_native(native);
            }
            if result.candidates_changed {
                if active {
                    let c = ime.candidates();
                    self.candidates.set_vec(
                        c.candidates
                            .iter()
                            .map(|s| SharedString::from(s.as_str()))
                            .collect::<Vec<_>>(),
                    );
                    hud.ui.set_vr_candidate_selected(c.selected_in_page);
                    hud.ui.set_vr_cand_has_prev(c.has_prev_page);
                    hud.ui.set_vr_cand_has_next(c.has_next_page);
                    hud.ui.set_vr_ime_reading(c.reading.clone().into());
                } else {
                    // `CandidatePager::clear()` only emits `candidates_changed` once; make
                    // sure deactivating the IME (e.g. voice occupation) still clears the UI.
                    self.clear_candidates(hud);
                }
            }
            if active {
                events = result.text_events;
            }
        }
        let result = input.process(hud, events);
        if result.escape {
            *open = false;
        }
        if result.consumed_draft {
            if let Some(ime) = &mut self.ime {
                ime.cancel_composition();
            }
            if *open && !occupied {
                focus(hud);
            }
        }
        if *open == hud.ui.get_vr_keyboard_open() {
            return false;
        }
        hud.ui.set_vr_keyboard_open(*open);
        if !*open {
            input.cancel_preedit(hud);
            input.stop_draft_typing();
            if let Some(ime) = &mut self.ime {
                ime.set_active(false);
            }
            self.clear_candidates(hud);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vrc_render::VrcSlintPlatform;

    #[test]
    fn drawer_resizes_once_and_closing_clears_candidate_ui() {
        let _ = VrcSlintPlatform::install();
        let mut hud = SpeakHudHost::new(840, 350).unwrap();
        hud.ui.set_vr_mode(true);
        hud.ui.set_auto_send(false);
        let mut input = SpeakInput::for_test(&hud);
        let _ = hud.surface.render_if_needed();
        let mut keyboard = VrKeyboard {
            actions: Rc::default(),
            ime: None,
            candidates: Rc::default(),
        };
        let mut open = false;
        keyboard.actions.borrow_mut().push(Action::ToggleDrawer);
        assert!(keyboard.tick(&hud, &mut input, true, &mut open));
        assert!(open && hud.ui.get_vr_keyboard_open());
        assert!(!keyboard.tick(&hud, &mut input, true, &mut open));
        hud.ui.set_vr_ime_reading("pin".into());
        hud.ui.set_vr_candidate_selected(2);
        hud.ui.set_vr_cand_has_next(true);
        open = false; // Settings can also change the drawer without a button press.
        assert!(keyboard.tick(&hud, &mut input, true, &mut open));
        assert!(hud.ui.get_vr_ime_reading().is_empty());
        assert_eq!(hud.ui.get_vr_candidate_selected(), -1);
        assert!(!hud.ui.get_vr_cand_has_next());
    }

    #[test]
    fn speech_occupation_clears_stale_candidate_ui_when_ime_deactivates() {
        use vrc_render::Model;

        let _ = VrcSlintPlatform::install();
        let mut hud = SpeakHudHost::new(840, 350).unwrap();
        hud.ui.set_vr_mode(true);
        hud.ui.set_auto_send(true);
        let mut input = SpeakInput::for_test(&hud);
        let _ = hud.surface.render_if_needed();

        let candidates = Rc::new(VecModel::from(vec![
            SharedString::from("1.你好"),
            SharedString::from("2.拟好"),
        ]));
        hud.ui.set_vr_candidates(ModelRc::from(candidates.clone()));
        hud.ui.set_vr_ime_reading("nihao".into());
        hud.ui.set_vr_candidate_selected(0);
        hud.ui.set_vr_keyboard_open(true);

        let mut ime = VrImeBridge::create().expect("create hidden IME bridge");
        ime.seed_candidates_for_test("nihao", vec!["你好".into(), "拟好".into()]);
        // Simulate auto_send speech arriving while the VR keyboard drawer is open:
        // poll_speech cancels composition, then tick runs with occupied=true (active=false).
        hud.ui.set_preview_text("语音内容".into());
        ime.cancel_composition();

        let mut keyboard = VrKeyboard {
            actions: Rc::default(),
            ime: Some(ime),
            candidates: candidates.clone(),
        };
        let mut open = true;
        let _ = keyboard.tick(&hud, &mut input, true, &mut open);

        assert_eq!(
            candidates.row_count(),
            0,
            "stale VR IME candidates remained visible after speech occupied the editor"
        );
        assert!(
            hud.ui.get_vr_ime_reading().is_empty(),
            "stale VR IME reading remained visible after speech occupied the editor"
        );
        assert_eq!(hud.ui.get_vr_candidate_selected(), -1);
    }

    #[test]
    fn clicking_ime_badge_button_enqueues_toggle_and_updates_ui() {
        let _ = VrcSlintPlatform::install();
        // 350px base SpeakHud + 10px layout spacing + 332px VR keyboard drawer = 692px.
        let mut hud = SpeakHudHost::new(840, 692).unwrap();
        hud.ui.set_auto_send(false);
        let mut input = SpeakInput::for_test(&hud);
        let mut keyboard = VrKeyboard::new(&hud);
        hud.ui.set_vr_keyboard_open(true);
        let _ = hud.surface.render_if_needed();

        let mut open = true;
        let _ = keyboard.tick(&hud, &mut input, true, &mut open);
        let before_native = hud.ui.get_vr_ime_native();
        let before_badge = hud.ui.get_vr_ime_badge();

        // Row 0 badge button ("中"/"英"): x = 16 + 10 + 48 + 6 + 25 = 105,
        // y = (692 - 16 - 332) + 10 + 21 = 375.
        hud.surface.inject_pointer_moved(105.0, 375.0);
        hud.surface.inject_pointer_pressed(105.0, 375.0);
        hud.surface.inject_pointer_released(105.0, 375.0);

        assert!(
            keyboard
                .actions
                .borrow()
                .iter()
                .any(|a| matches!(a, Action::ToggleImeMode)),
            "clicking the VR IME badge button must enqueue Action::ToggleImeMode"
        );

        let _ = keyboard.tick(&hud, &mut input, true, &mut open);
        if before_badge.as_str() != "EN" {
            assert_ne!(
                hud.ui.get_vr_ime_native(),
                before_native,
                "clicking the VR IME badge button should flip native/alphanumeric state"
            );
            assert_ne!(
                hud.ui.get_vr_ime_badge(),
                before_badge,
                "clicking the VR IME badge button should update the badge text"
            );
        }
    }
}
