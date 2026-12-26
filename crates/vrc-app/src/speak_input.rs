//! One UI-thread editor for desktop, OpenVR and preview. Only committed text
//! crosses the channel; IME preedit and selection stay local to the HUD.
use std::cell::Cell;
use std::rc::Rc;

use tokio::sync::mpsc::UnboundedSender;
use vrc_render::{ComponentHandle, SharedString, SpeakHudHost};

use crate::config_save::ConfigSave;
use crate::desktop_overlay::{OverlayTextEvent, is_nav_or_edit_vk, map_vk_to_slint_key};
use crate::speak_editor::{DraftSyncHint, SpeakDraftEditor};
use crate::speak_session::{SpeakCommand, SpeakController};

#[derive(Default)]
struct Requests {
    edited: Cell<bool>,
    send: Cell<bool>,
    clear: Cell<bool>,
}

#[derive(Default)]
pub(crate) struct InputResult {
    pub escape: bool,
    pub consumed_draft: bool,
}

pub(crate) struct SpeakInput {
    editor: SpeakDraftEditor,
    requests: Rc<Requests>,
    tx: UnboundedSender<SpeakCommand>,
    save: ConfigSave,
    max_chars: usize,
    auto_send: bool,
    pending_clear_retries: usize,
    /// Last draft box text observed after programmatic updates or user edits, used to detect
    /// user-driven text changes for VRChat `/chatbox/typing`.
    last_draft_text: SharedString,
}

impl SpeakInput {
    pub fn new(hud: &SpeakHudHost, tx: UnboundedSender<SpeakCommand>, save: &ConfigSave) -> Self {
        let suppress = Rc::new(Cell::new(false));
        let requests = Rc::new(Requests::default());
        // Defer the command until mode_change can read the same editor snapshot as Send.
        let weak = hud.ui.as_weak();
        hud.ui.on_toggle_auto_send(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_auto_send(!ui.get_auto_send());
            }
        });
        let r = Rc::clone(&requests);
        hud.ui.on_send_clicked(move || r.send.set(true));
        let r = Rc::clone(&requests);
        hud.ui.on_clear_clicked(move || r.clear.set(true));
        let r = Rc::clone(&requests);
        let editor = SpeakDraftEditor::new(Rc::clone(&suppress));
        hud.ui.on_draft_edited(move |_| {
            if !suppress.get() {
                r.edited.set(true);
            }
        });
        hud.ui.set_editable_mode(true);
        let cfg = save.config();
        let _ = tx.send(SpeakCommand::SetManualEditMode {
            enabled: true,
            translate_mode: cfg.desktop.edit_translate_mode,
        });
        Self {
            editor,
            requests,
            tx,
            save: save.clone(),
            max_chars: cfg.osc.max_chars_per_message.max(1),
            auto_send: hud.ui.get_auto_send(),
            pending_clear_retries: 0,
            last_draft_text: hud.ui.get_draft_text(),
        }
    }

    #[cfg(test)]
    pub fn for_test(hud: &SpeakHudHost) -> Self {
        Self::new(
            hud,
            tokio::sync::mpsc::unbounded_channel().0,
            &ConfigSave::new(Rc::default(), Default::default()),
        )
    }

    fn sync(&self, hint: DraftSyncHint) {
        if let Some(reached) = hint.limit_reached_changed {
            let _ = self.tx.send(SpeakCommand::SetManualLimitReached(reached));
        }
        if let Some(text) = hint.draft_text {
            let _ = self.tx.send(SpeakCommand::SyncManualDraft {
                text,
                translate_now: hint.translate_now,
                translate_debounced: hint.translate_debounced,
            });
        }
    }

    fn notify_draft_typing(&self, active: bool) {
        let _ = self.tx.send(SpeakCommand::SetDraftTyping(active));
    }

    /// Explicitly clear the manual/VR draft typing indicator (e.g. when closing the VR keyboard).
    pub fn stop_draft_typing(&mut self) {
        self.notify_draft_typing(false);
    }

    pub fn has_draft(&self, hud: &SpeakHudHost) -> bool {
        !self.editor.clean_draft_text(hud).trim().is_empty()
    }

    pub fn reset(&mut self, hud: &SpeakHudHost) {
        self.requests.send.set(false);
        self.requests.clear.set(false);
        self.requests.edited.set(false);
        self.editor.clear_all(hud);
        self.last_draft_text = hud.ui.get_draft_text();
    }

    pub fn blur(&mut self, hud: &SpeakHudHost) {
        let hint = self.editor.cancel_ime_preedit(hud, self.max_chars);
        if !self.auto_send {
            self.sync(hint);
        }
        self.last_draft_text = hud.ui.get_draft_text();
        self.notify_draft_typing(false);
        hud.ui.invoke_clear_draft_focus();
        hud.ui.set_editor_focused(false);
        self.requests.edited.set(false);
    }

    pub fn pointer_down(&mut self, hud: &SpeakHudHost, x: f32, y: f32) {
        let ui = &hud.ui;
        let (dx, dy) = (x - ui.get_edit_area_x(), y - ui.get_edit_area_y());
        let (w, h) = (ui.get_edit_area_width(), ui.get_edit_area_height());
        if !self.speech_active(hud)
            && w > 0.
            && h > 0.
            && (0.0..=w).contains(&dx)
            && (0.0..=h).contains(&dy)
        {
            self.detach_voice();
            hud.surface.inject_window_active(true);
            ui.set_editor_focused(true);
        }
    }

    pub fn detach_voice(&mut self) {
        self.editor.detach_voice_anchor();
    }

    pub fn cancel_preedit(&mut self, hud: &SpeakHudHost) {
        let hint = self.editor.cancel_ime_preedit(hud, self.max_chars);
        if !self.auto_send {
            self.sync(hint);
        }
        self.last_draft_text = hud.ui.get_draft_text();
    }

    pub fn speech_active(&self, hud: &SpeakHudHost) -> bool {
        self.auto_send && !hud.ui.get_preview_text().is_empty()
    }

    /// Confirm the committed editor snapshot when enabling auto-send. Only an explicit
    /// toggle back reseeds the editor; typing must preserve the first key and IME composition.
    pub fn mode_change(&mut self, hud: &SpeakHudHost) -> Option<bool> {
        let auto = hud.ui.get_auto_send();
        if auto == self.auto_send {
            return None;
        }
        let command = if auto {
            SpeakCommand::EnableAutoSend(self.editor.clean_draft_text(hud))
        } else {
            SpeakCommand::DisableAutoSend
        };
        if self.tx.send(command).is_err() {
            hud.ui.set_auto_send(self.auto_send);
            return None;
        }
        self.save.edit(|cfg| cfg.osc.auto_send = auto);
        self.auto_send = auto;
        if auto {
            self.blur(hud);
            self.reset(hud);
        } else {
            self.editor.seed_from_preview(hud);
            self.last_draft_text = hud.ui.get_draft_text();
            let text = self.editor.clean_draft_text(hud);
            if !text.trim().is_empty() {
                self.sync(DraftSyncHint {
                    draft_text: Some(text),
                    translate_now: true,
                    ..Default::default()
                });
            }
        }
        Some(auto)
    }

    pub fn poll(&mut self, ctrl: &mut SpeakController, hud: &SpeakHudHost, visible: bool) -> bool {
        let clears = std::mem::take(&mut self.pending_clear_retries);
        if clears > 0 {
            ctrl.note_local_clear(clears);
        }
        ctrl.set_listening(visible, hud);
        let mut dirty = ctrl.poll_ui(hud);
        if let Some(text) = ctrl.take_manual_translation_text() {
            self.editor.set_cached_translation(text);
            if !self.auto_send {
                self.editor.sync_hud_counters(hud);
            }
            dirty = true;
        }
        let ui = &hud.ui;
        let only = ui.get_send_translation_only()
            && (ui.get_translate_en() || ui.get_translate_ja() || ui.get_translate_ko());
        if let Some(retry_text) = ctrl.take_retry_draft() {
            if visible && !self.auto_send {
                let hint = self
                    .editor
                    .restore_retry_draft(hud, &retry_text, self.max_chars, only);
                self.sync(hint);
                self.last_draft_text = hud.ui.get_draft_text();
                dirty = true;
            }
        }
        let chunks = ctrl.take_speech_chunks();
        if visible && !self.auto_send && !chunks.is_empty() {
            for (sid, text, is_final) in chunks {
                let hint =
                    self.editor
                        .on_speech_chunk(hud, sid, &text, is_final, self.max_chars, only);
                self.sync(hint);
            }
            self.last_draft_text = hud.ui.get_draft_text();
            dirty = true;
        }
        dirty
    }

    fn begin_typing(&mut self, hud: &SpeakHudHost) {
        if self.auto_send {
            self.auto_send = false;
            hud.ui.set_auto_send(false);
            self.save.edit(|cfg| cfg.osc.auto_send = false);
            let _ = self.tx.send(SpeakCommand::DisableAutoSend);
        }
    }

    pub fn insert_text(&mut self, hud: &SpeakHudHost, text: SharedString) {
        self.detach_voice();
        hud.surface.inject_key_pressed(text.clone());
        hud.surface.inject_key_released(text);
        if !hud.ui.get_draft_text().is_empty() {
            self.begin_typing(hud);
        }
    }

    pub fn submit(&mut self, hud: &SpeakHudHost) -> bool {
        let cmd = if self.auto_send {
            let text = hud.ui.get_preview_text().to_string();
            if text.trim().is_empty() {
                return false;
            }
            SpeakCommand::SendText(text)
        } else {
            let text = self.editor.clean_draft_text(hud);
            if text.trim().is_empty() {
                return false;
            }
            SpeakCommand::SendManualDraft(text)
        };
        if self.tx.send(cmd).is_err() {
            return false;
        }
        self.reset(hud);
        true
    }

    pub fn clear(&mut self, hud: &SpeakHudHost) {
        if self.tx.send(SpeakCommand::Clear).is_ok() {
            // Suppress queued/in-flight `RetryManualDraft` updates until the backend
            // echoes `ClearManualRetries`, so clearing never pops an older failed draft back.
            self.pending_clear_retries = self.pending_clear_retries.saturating_add(1);
        }
        self.reset(hud);
    }

    pub fn process(&mut self, hud: &SpeakHudHost, events: Vec<OverlayTextEvent>) -> InputResult {
        let mut result = InputResult::default();
        let mut submit = self.requests.send.replace(false);
        let clear = self.requests.clear.replace(false);
        let occupied = self.speech_active(hud);
        let mut had_ime_commit = false;
        for event in events {
            use OverlayTextEvent::*;
            match event {
                EscapeRequested => result.escape = true,
                FocusChanged(false) => {
                    self.cancel_preedit(hud);
                    if !hud.ui.get_vr_mode() {
                        hud.ui.set_editor_focused(false);
                        hud.ui.invoke_clear_draft_focus();
                        had_ime_commit = false;
                        self.notify_draft_typing(false);
                    }
                }
                _ if occupied => continue,
                FocusChanged(true) => {
                    if hud.ui.get_vr_mode() {
                        hud.surface.inject_window_active(true);
                    }
                    hud.ui.invoke_focus_draft();
                    hud.ui.set_editor_focused(true);
                }
                EditorPointerDown => {
                    self.detach_voice();
                    hud.ui.invoke_focus_draft();
                }
                KeyDown { vk, ctrl_down } => {
                    if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                        hud.surface.inject_key_pressed(key);
                        if is_nav_or_edit_vk(vk, ctrl_down) {
                            self.detach_voice();
                        }
                    }
                }
                KeyUp { vk, ctrl_down } => {
                    if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                        hud.surface.inject_key_released(key);
                    }
                }
                NewlineRequested => self.insert_text(hud, "\n".into()),
                CharInput(ch) => self.insert_text(hud, ch.to_string().into()),
                ImeStart => {
                    self.begin_typing(hud);
                    self.editor.on_ime_start();
                }
                ImePreedit(text) => {
                    if !text.is_empty() {
                        self.begin_typing(hud);
                    }
                    self.editor.on_ime_preedit(hud, &text);
                }
                ImeCommit(text) => {
                    if !text.is_empty() {
                        self.begin_typing(hud);
                        had_ime_commit = true;
                    }
                    let hint = self.editor.on_ime_commit(hud, &text, self.max_chars);
                    self.sync(hint);
                }
                ImeEnd => {
                    let had_preedit = self.editor.is_ime_composing();
                    let hint = self.editor.on_ime_end(hud, self.max_chars);
                    self.sync(hint);
                    if had_preedit {
                        self.last_draft_text = hud.ui.get_draft_text();
                        if self.last_draft_text.is_empty() {
                            self.notify_draft_typing(false);
                        }
                    }
                }
                SubmitRequested => submit |= !self.auto_send && !self.editor.is_ime_composing(),
            }
        }
        if self.requests.edited.replace(false) && !occupied {
            if !hud.ui.get_draft_text().is_empty() {
                self.begin_typing(hud);
            }
            if !self.auto_send {
                let hint = self.editor.on_user_edited(hud, self.max_chars);
                self.sync(hint);
            }
        }
        if clear {
            self.clear(hud);
            result.consumed_draft = true;
        } else if submit {
            result.consumed_draft = self.submit(hud);
        } else if !occupied {
            // Whenever the draft box text changes (PC keyboard, PC IME, VR virtual keyboard, or
            // VR TSF IME), turn on / refresh VRChat's typing indicator; if cleared to empty, stop.
            let current_draft = hud.ui.get_draft_text();
            if current_draft != self.last_draft_text || had_ime_commit {
                self.last_draft_text = current_draft.clone();
                self.notify_draft_typing(!current_draft.is_empty());
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use OverlayTextEvent::*;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use vrc_render::VrcSlintPlatform;

    fn setup(auto: bool) -> (SpeakHudHost, SpeakInput, UnboundedReceiver<SpeakCommand>) {
        let _ = VrcSlintPlatform::install();
        let mut hud = SpeakHudHost::new(840, 350).unwrap();
        hud.ui.set_auto_send(auto);
        let (tx, mut rx) = unbounded_channel();
        let save = ConfigSave::new(Rc::default(), Default::default());
        save.edit(|cfg| cfg.osc.auto_send = auto);
        let input = SpeakInput::new(&hud, tx, &save);
        let _ = hud.surface.render_if_needed();
        hud.surface.inject_window_active(true);
        hud.ui.invoke_focus_draft();
        assert!(matches!(
            rx.try_recv(),
            Ok(SpeakCommand::SetManualEditMode { enabled: true, .. })
        ));
        (hud, input, rx)
    }

    #[test]
    fn enabling_auto_commits_only_visible_confirmed_text_once() {
        let (hud, mut input, mut rx) = setup(false);
        hud.ui.set_draft_text("手动草稿".into());
        hud.ui.invoke_set_draft_selection(12, 12);
        input.process(&hud, vec![ImeStart, ImePreedit("ma".into())]);
        while rx.try_recv().is_ok() {}
        hud.ui.invoke_toggle_auto_send();
        assert_eq!(input.mode_change(&hud), Some(true));
        assert!(matches!(rx.try_recv(),Ok(SpeakCommand::EnableAutoSend(text)) if text=="手动草稿"));
        assert!(input.save.config().osc.auto_send && hud.ui.get_draft_text().is_empty());
        assert_eq!(input.mode_change(&hud), None);
        while let Ok(command) = rx.try_recv() {
            assert!(matches!(command, SpeakCommand::SetDraftTyping(false)));
        }
    }

    #[test]
    fn failed_auto_toggle_preserves_manual_draft_and_preference() {
        let (hud, mut input, rx) = setup(false);
        drop(rx);
        hud.ui.set_draft_text("保留".into());
        hud.ui.invoke_toggle_auto_send();
        assert_eq!(input.mode_change(&hud), None);
        assert_eq!(hud.ui.get_draft_text().as_str(), "保留");
        assert!(!hud.ui.get_auto_send() && !input.save.config().osc.auto_send);
    }

    #[test]
    fn manual_confirmation_excludes_preedit_and_later_edits() {
        let (hud, mut input, mut rx) = setup(false);
        hud.ui.set_draft_text("确认".into());
        input.last_draft_text = hud.ui.get_draft_text();
        hud.ui.invoke_set_draft_selection(6, 6);
        let result = input.process(
            &hud,
            vec![ImeStart, ImePreedit("ma".into()), SubmitRequested],
        );
        assert!(!result.consumed_draft);
        assert!(matches!(
            rx.try_recv(),
            Ok(SpeakCommand::SetDraftTyping(true))
        ));
        assert!(rx.try_recv().is_err());
        hud.ui.invoke_send_clicked();
        assert!(input.process(&hud, vec![]).consumed_draft);
        hud.ui.set_draft_text("下一句".into());
        assert!(matches!(rx.try_recv(), Ok(SpeakCommand::SendManualDraft(text)) if text == "确认"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn typing_in_armed_box_disables_auto_without_reseeding_ime() {
        let (hud, mut input, mut rx) = setup(true);
        input.process(&hud, vec![ImeStart, ImePreedit("ni".into())]);
        assert!(!hud.ui.get_auto_send() && !input.save.config().osc.auto_send);
        assert!(matches!(rx.try_recv(), Ok(SpeakCommand::DisableAutoSend)));
        assert!(matches!(
            rx.try_recv(),
            Ok(SpeakCommand::SetDraftTyping(true))
        ));
        assert_eq!(input.mode_change(&hud), None);
        input.process(&hud, vec![ImeCommit("你".into())]);
        assert!(
            matches!(rx.try_recv(), Ok(SpeakCommand::SyncManualDraft {text, ..}) if text == "你")
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(SpeakCommand::SetDraftTyping(true))
        ));
        assert_eq!(hud.ui.get_draft_text().as_str(), "你");
    }

    #[test]
    fn draft_text_changes_drive_typing_indicator_for_pc_and_vr() {
        let (hud, mut input, mut rx) = setup(false);
        // No-op navigation does not trigger typing.
        input.process(
            &hud,
            vec![KeyDown {
                vk: vrc_platform::win32::vk::LEFT,
                ctrl_down: false,
            }],
        );
        assert!(rx.try_recv().is_err());

        // Typing a character turns typing indicator on.
        input.process(&hud, vec![CharInput('a')]);
        let mut saw_typing_on = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, SpeakCommand::SetDraftTyping(true)) {
                saw_typing_on = true;
            }
        }
        assert!(
            saw_typing_on,
            "CharInput changing draft_text must emit SetDraftTyping(true)"
        );

        // Deleting the only character back to empty turns typing indicator off.
        input.process(
            &hud,
            vec![KeyDown {
                vk: vrc_platform::win32::vk::BACK,
                ctrl_down: false,
            }],
        );
        let mut saw_typing_off = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, SpeakCommand::SetDraftTyping(false)) {
                saw_typing_off = true;
            }
        }
        assert!(
            saw_typing_off,
            "Emptying draft_text must emit SetDraftTyping(false)"
        );

        // Cancelling preedit on focus loss in PC mode must not falsely emit SetDraftTyping(true).
        input.process(&hud, vec![ImeStart, ImePreedit("ni".into())]);
        while rx.try_recv().is_ok() {}
        input.process(&hud, vec![FocusChanged(false)]);
        let mut saw_true = false;
        let mut saw_false = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                SpeakCommand::SetDraftTyping(true) => saw_true = true,
                SpeakCommand::SetDraftTyping(false) => saw_false = true,
                _ => {}
            }
        }
        assert!(
            !saw_true,
            "FocusChanged(false) must not trigger SetDraftTyping(true)"
        );
        assert!(
            saw_false,
            "FocusChanged(false) in PC mode must emit SetDraftTyping(false)"
        );

        // Cancelling preedit via ImeEnd when older text remains must not falsely emit SetDraftTyping(true).
        hud.ui.set_draft_text("你好".into());
        input.last_draft_text = hud.ui.get_draft_text();
        hud.ui.invoke_set_draft_selection(6, 6);
        input.process(&hud, vec![ImeStart, ImePreedit("ma".into())]);
        while rx.try_recv().is_ok() {}
        input.process(&hud, vec![ImeEnd]);
        let mut saw_true_on_cancel = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, SpeakCommand::SetDraftTyping(true)) {
                saw_true_on_cancel = true;
            }
        }
        assert!(
            !saw_true_on_cancel,
            "ImeEnd cancelling preedit must not falsely emit SetDraftTyping(true)"
        );

        // Cancelling preedit via ImeEnd when the box becomes empty must emit SetDraftTyping(false).
        input.reset(&hud);
        input.process(&hud, vec![ImeStart, ImePreedit("ni".into())]);
        while rx.try_recv().is_ok() {}
        input.process(&hud, vec![ImeEnd]);
        let mut saw_false_on_empty_cancel = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, SpeakCommand::SetDraftTyping(false)) {
                saw_false_on_empty_cancel = true;
            }
        }
        assert!(
            saw_false_on_empty_cancel,
            "ImeEnd emptying draft_text must emit SetDraftTyping(false)"
        );

        // Same-frame ImeCommit followed by PC FocusChanged(false) must end with typing off,
        // without re-emitting SetDraftTyping(true) after blur.
        input.reset(&hud);
        while rx.try_recv().is_ok() {}
        input.process(
            &hud,
            vec![ImeStart, ImeCommit("你".into()), FocusChanged(false)],
        );
        let mut typing_events = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let SpeakCommand::SetDraftTyping(v) = cmd {
                typing_events.push(v);
            }
        }
        assert_eq!(
            typing_events,
            vec![false],
            "same-frame ImeCommit + PC FocusChanged(false) must not emit SetDraftTyping(true) after blur"
        );
    }

    #[test]
    fn active_auto_speech_blocks_ime_and_uses_preview_on_send() {
        let (hud, mut input, mut rx) = setup(true);
        hud.ui.set_preview_text("语音".into());
        input.process(
            &hud,
            vec![ImeStart, ImeCommit("别的内容".into()), SubmitRequested],
        );
        assert!(hud.ui.get_auto_send() && rx.try_recv().is_err());
        hud.ui.invoke_send_clicked();
        assert!(input.process(&hud, vec![]).consumed_draft);
        assert!(matches!(rx.try_recv(), Ok(SpeakCommand::SendText(text)) if text == "语音"));
    }

    #[test]
    fn unavailable_session_does_not_erase_draft() {
        let (hud, mut input, rx) = setup(false);
        drop(rx);
        hud.ui.set_draft_text("待发".into());
        assert!(!input.submit(&hud));
        assert!(input.has_draft(&hud));
    }
}
