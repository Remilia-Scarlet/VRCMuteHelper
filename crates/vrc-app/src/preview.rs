//! Interactive 3D desktop preview host (`--preview` / `--desktop`) for headset-free development.
//!
//! Shares the real Speak/Translate sessions, `InteractionController`, virtual keyboard/IME bridge,
//! and Settings window while rendering perspective-projected HUD quads onto a Win32 window:
//! - `compositor`: Pure-CPU bilinear perspective compositor producing BGRA frames.
//! - `win32_host`: Native Win32 preview window and message pump.
//! - `input` / `pointer`: Ordered pointer queue and mouse-to-VR-ray interaction mapping.

mod compositor;
#[cfg(any(windows, test))]
mod input;
#[cfg(windows)]
mod pointer;
#[cfg(windows)]
mod win32_host;

use compositor::DesktopCompositor;
#[cfg(windows)]
use pointer::{CursorShape, PreviewHuds, PreviewPointer};

use std::thread;
use std::time::Duration;

#[cfg(windows)]
use crate::settings_desktop::SettingsAction;
use anyhow::Result;
use tracing::info;
use vrc_core::{AppConfig, HudKind, WindowAnchorMode, WindowPose};
use vrc_render::{ChatboxPreviewHost, Color, SubtitleItem};

use crate::hud_layout::{
    apply_pose_to_cfg, maybe_resize_speak_surface_for_layout, maybe_resize_surface_for_pose,
    speak_display_layout, speak_pose_from_cfg, translate_pose_from_cfg,
};
#[cfg(windows)]
use crate::{UiSession, speak_input::SpeakInput, vr_keyboard::VrKeyboard};
#[cfg(windows)]
use vrc_openvr::IntersectionHit;

/// Sample subtitles cycled when pressing `Space` in preview mode.
fn extra_sample_subtitles() -> Vec<SubtitleItem> {
    vec![
        SubtitleItem {
            speaker_id: "S3".into(),
            speaker_color: Color::from_rgb_u8(167, 139, 250),
            source_lang: "en".into(),
            original_text: "That sounds awesome! Let's head over to the balcony where the lighting is really nice.".into(),
            translated_text: "听起来太棒了！我们去阳台那边吧，那里的光线特别好看。".into(),
            is_final: true,
        },
        SubtitleItem {
            speaker_id: "S1".into(),
            speaker_color: Color::from_rgb_u8(56, 189, 248),
            source_lang: "ja".into(),
            original_text: "あ、ちょっと待って！アバターの衣装を変えてから行くね。".into(),
            translated_text: "啊，稍微等一下！我换套模型衣服再过去哦。".into(),
            is_final: true,
        },
        SubtitleItem {
            speaker_id: "S4".into(),
            speaker_color: Color::from_rgb_u8(52, 211, 153),
            source_lang: "ko".into(),
            original_text: "오늘 다들 만나서 반가워요! 같이 게임할래요?".into(),
            translated_text: "今天很高兴见到大家！要一起玩游戏吗？".into(),
            is_final: false,
        },
        SubtitleItem {
            speaker_id: "S2".into(),
            speaker_color: Color::from_rgb_u8(251, 146, 60),
            source_lang: "yue".into(),
            original_text: "好呀，呢個世界入面仲有好多隱藏彩蛋可以搵。".into(),
            translated_text: "好啊，这个世界里面还有很多隐藏彩蛋可以找。".into(),
            is_final: true,
        },
    ]
}

/// Drive the headset-free preview with real speech controllers and simulated VR input.
#[cfg(windows)]
pub(crate) fn run(
    session: UiSession<'_>,
    speak_pose: WindowPose,
    translate_pose: WindowPose,
) -> Result<()> {
    PreviewLoop::new(session, speak_pose, translate_pose)?.run();
    Ok(())
}

#[cfg(windows)]
struct PreviewLoop<'a> {
    pointer: PreviewPointer,
    keyboard: VrKeyboard,
    input: SpeakInput,
    chatbox_preview: ChatboxPreviewHost,
    compositor: DesktopCompositor,
    window: win32_host::PreviewWindow,
    session: UiSession<'a>,
    speak_pose: WindowPose,
    translate_pose: WindowPose,
    vr_keyboard_open: bool,
    applied_speak_vis: bool,
    scene_dirty: bool,
    extra_samples: Vec<SubtitleItem>,
    next_sample_idx: usize,
}

#[cfg(windows)]
impl<'a> PreviewLoop<'a> {
    fn new(
        mut session: UiSession<'a>,
        speak_pose: WindowPose,
        translate_pose: WindowPose,
    ) -> Result<Self> {
        let save = session.save;
        let speak_hud = &mut session.speak_hud;
        let translate_hud = &mut session.translate_hud;
        session
            .desktop_settings
            .set_banner("桌面 3D 预览已联动：调整坐标或保存 Key 将实时生效", 0);
        let title = "VRCMuteHelper 桌面预览 | 左键统一交互（点按钮/拖空白/拉边缩放） · 滚轮远近 · [1]Speak [2]Translate [Space]+字幕 [O]原文 [R]重置";
        let window = win32_host::PreviewWindow::create(1280, 720, title)?;
        let (init_w, init_h) = window.client_size();
        let compositor = DesktopCompositor::new(init_w, init_h);

        let input = SpeakInput::new(speak_hud, session.speak_ctrl.command_sender(), save);
        let keyboard = VrKeyboard::new(speak_hud);
        let vr_keyboard_open = save.config().windows.vr_keyboard_default_open;
        let applied_speak_vis = *session.signals.speak_visible.borrow();
        speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
        let _ = maybe_resize_speak_surface_for_layout(
            &mut speak_hud.surface,
            &speak_pose,
            vr_keyboard_open,
            1,
        );

        // Ensure both HUD surfaces and the bottom-right VRChat Chatbox simulator render their initial frame.
        let mut chatbox_preview = ChatboxPreviewHost::new(420, 220)?;
        chatbox_preview
            .ui
            .set_max_chars(save.config().osc.max_chars_per_message as i32);
        let _ = chatbox_preview.surface.render_if_needed();
        let _ = speak_hud.surface.render_if_needed();
        let _ = translate_hud.surface.render_if_needed();

        Ok(Self {
            pointer: PreviewPointer::new(),
            keyboard,
            input,
            chatbox_preview,
            compositor,
            window,
            session,
            speak_pose,
            translate_pose,
            vr_keyboard_open,
            applied_speak_vis,
            scene_dirty: true,
            extra_samples: extra_sample_subtitles(),
            next_sample_idx: 0,
        })
    }

    fn run(&mut self) {
        info!(
            "Desktop preview mode active (Unified left-click = click/move/resize, Wheel = depth, 1/2/Space/O/R/Esc)"
        );

        loop {
            // Preview owns the shared Win32 message pump; Settings consumes its queue only.
            self.window.pump_events();
            if self.session.desktop_settings.is_closed()
                || self.process_settings()
                || self.window.events().quit
            {
                break;
            }
            self.process_window_events();
            let visible = self.visibility();
            self.poll_sessions(visible);
            let cursor_hit = self.dispatch_pointer();
            self.tick_keyboard();
            self.render(visible, cursor_hit);
            self.session.save.tick();
            thread::sleep(Duration::from_millis(16));
        }
    }

    fn visibility(&self) -> (bool, bool) {
        (
            *self.session.signals.speak_visible.borrow(),
            *self.session.signals.translate_visible.borrow(),
        )
    }

    fn sync_pose_view(&self) {
        let (speak, translate) = self.visibility();
        self.session
            .desktop_settings
            .sync_pose_view(&self.session.save.config(), speak, translate);
    }

    /// Stop dispatch immediately when the updater asks the host to exit.
    fn process_settings(&mut self) -> bool {
        let settings_actions = self.session.desktop_settings.tick(false);
        for act in settings_actions {
            match act {
                SettingsAction::AnchorModeChanged(mode) => {
                    let msg = match mode {
                        WindowAnchorMode::World => {
                            "已切换为「相对VRC世界固定」（VR 中转头时面板将保持在世界空间固定）"
                        }
                        WindowAnchorMode::Hmd => {
                            "已切换为「相对头显画面固定」（VR 中面板将随头显视野移动）"
                        }
                    };
                    self.session.desktop_settings.set_banner(msg, 1);
                    self.scene_dirty = true;
                }
                SettingsAction::RecenterWorldAnchor => {
                    self.session
                        .desktop_settings
                        .set_banner("桌面预览视角已居中", 1);
                    self.scene_dirty = true;
                }
                SettingsAction::ResetPose(hud) => self.reset_pose(hud),
                SettingsAction::OpenSteamVrBindings => {
                    self.session.desktop_settings.set_banner(
                        "桌面预览模式未连接 SteamVR，请启动 SteamVR 后打开绑定页面",
                        0,
                    );
                }
                SettingsAction::ToggleSteamVrAutoLaunch => {
                    self.session.desktop_settings.set_banner(
                        "桌面预览模式未连接 SteamVR，请启动 SteamVR 后设置自动启动",
                        0,
                    );
                }
                SettingsAction::Change(change) => {
                    change.apply(
                        self.session.speak_ctrl,
                        self.session.translate_ctrl,
                        &self.session.translate_hud,
                        &self.session.desktop_settings,
                    );
                    self.scene_dirty = true;
                }
                SettingsAction::ToggleDesktopHud(hud) => {
                    match hud {
                        HudKind::Speak => {
                            let mut v = self.session.signals.speak_visible.borrow_mut();
                            *v = !*v;
                        }
                        HudKind::Translate => {
                            let mut v = self.session.signals.translate_visible.borrow_mut();
                            *v = !*v;
                        }
                        HudKind::Settings => {
                            self.session.desktop_settings.bring_to_front();
                        }
                    }
                    self.scene_dirty = true;
                    self.sync_pose_view();
                }
                SettingsAction::DesktopHotkeyRecordingChanged(_)
                | SettingsAction::DesktopHotkeysChanged
                | SettingsAction::DesktopOpacityChanged(_)
                | SettingsAction::DesktopAlwaysOnTopChanged(_) => {}

                SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                    crate::settings_actions::apply_edit_mode(
                        mode,
                        self.session.speak_ctrl,
                        &self.session.desktop_settings,
                    )
                }
                SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                    if *self.session.signals.speak_visible.borrow() {
                        self.vr_keyboard_open = enabled;
                        self.scene_dirty = true;
                    }
                    self.session.desktop_settings.set_banner(
                        if enabled {
                            "已开启：打开 Speak 窗口时默认展开 VR 虚拟键盘"
                        } else {
                            "已关闭：打开 Speak 窗口时默认收起 VR 虚拟键盘"
                        },
                        1,
                    );
                }
                SettingsAction::ResetDesktopWindow(hud) => {
                    self.session
                        .desktop_settings
                        .reset_inactive_desktop_window(hud);
                }
                SettingsAction::CloseVrOverlay => {}
                SettingsAction::QuitForUpdate => {
                    info!("Exiting preview mode to apply downloaded update");
                    return true;
                }
            }
        }
        if self.session.signals.settings_btn_clicked.take() {
            self.session.desktop_settings.bring_to_front();
        }
        if let Some(filter) = self.session.signals.history_btn_clicked.borrow_mut().take() {
            self.session.desktop_settings.open_history_tab(filter);
            self.session.desktop_settings.bring_to_front();
        }
        false
    }

    fn reset_pose(&mut self, hud: HudKind) {
        self.pointer.cancel_hud(hud);
        self.session.desktop_settings.reset_vr_pose(hud);
        {
            let cfg = self.session.save.config();
            match hud {
                HudKind::Speak => {
                    self.speak_pose = speak_pose_from_cfg(&cfg);
                    maybe_resize_speak_surface_for_layout(
                        &mut self.session.speak_hud.surface,
                        &self.speak_pose,
                        self.vr_keyboard_open,
                        1,
                    );
                }
                HudKind::Translate => {
                    self.translate_pose = translate_pose_from_cfg(&cfg);
                    maybe_resize_surface_for_pose(
                        &mut self.session.translate_hud.surface,
                        &self.translate_pose,
                        1,
                    );
                }
                HudKind::Settings => {}
            }
        }
        self.sync_pose_view();
        self.session
            .desktop_settings
            .persist_and_report("已重置所选 VR 窗口坐标并生效");
        self.scene_dirty = true;
    }

    fn process_window_events(&mut self) {
        let ev = self.window.events();
        if let Some((w, h)) = ev.resized.take() {
            self.compositor.resize(w, h);
            self.scene_dirty = true;
        }

        if std::mem::take(&mut ev.toggle_speak) {
            let visible = !*self.session.signals.speak_visible.borrow();
            *self.session.signals.speak_visible.borrow_mut() = visible;
            if !visible {
                self.pointer.cancel_hud(HudKind::Speak);
            }
            self.scene_dirty = true;
            info!(visible, "Preview toggled Speak HUD");
            self.session.desktop_settings.sync_pose_view(
                &self.session.save.config(),
                visible,
                *self.session.signals.translate_visible.borrow(),
            );
        }
        if std::mem::take(&mut ev.toggle_translate) {
            let visible = !*self.session.signals.translate_visible.borrow();
            *self.session.signals.translate_visible.borrow_mut() = visible;
            if !visible {
                self.pointer.cancel_hud(HudKind::Translate);
            }
            self.scene_dirty = true;
            info!(visible, "Preview toggled Translate HUD");
            self.session.desktop_settings.sync_pose_view(
                &self.session.save.config(),
                *self.session.signals.speak_visible.borrow(),
                visible,
            );
        }
        if std::mem::take(&mut ev.push_subtitle) {
            let item = self.extra_samples[self.next_sample_idx % self.extra_samples.len()].clone();
            self.next_sample_idx += 1;
            self.session.translate_ctrl.push_preview_sample(item);
            self.scene_dirty = true;
            info!("Preview appended sample subtitle");
        }
        if std::mem::take(&mut ev.toggle_original) {
            let next = !self.session.translate_hud.ui.get_show_original();
            self.session.translate_hud.ui.set_show_original(next);
            self.session
                .save
                .edit(|cfg| cfg.translate_provider.show_original_text = next);
            self.scene_dirty = true;
            info!(
                show_original = next,
                "Preview toggled original text visibility"
            );
        }

        if std::mem::take(&mut ev.reset_poses) {
            self.reset_poses();
        }
        self.scene_dirty |= std::mem::take(&mut self.window.events().needs_repaint);
    }

    fn reset_poses(&mut self) {
        self.pointer.cancel_all();
        let def = AppConfig::default();
        self.speak_pose = speak_pose_from_cfg(&def);
        self.translate_pose = translate_pose_from_cfg(&def);
        self.session.save.edit(|cfg| {
            apply_pose_to_cfg(cfg, HudKind::Speak, self.speak_pose);
            apply_pose_to_cfg(cfg, HudKind::Translate, self.translate_pose);
        });
        maybe_resize_speak_surface_for_layout(
            &mut self.session.speak_hud.surface,
            &self.speak_pose,
            self.vr_keyboard_open,
            1,
        );
        maybe_resize_surface_for_pose(
            &mut self.session.translate_hud.surface,
            &self.translate_pose,
            1,
        );
        *self.session.signals.speak_visible.borrow_mut() = true;
        *self.session.signals.translate_visible.borrow_mut() = true;

        self.sync_pose_view();
        self.scene_dirty = true;
        info!("Preview reset Speak & Translate HUD poses to defaults");
    }

    fn poll_sessions(&mut self, (cur_speak, cur_translate): (bool, bool)) {
        self.scene_dirty |= self.session.local_lifecycle.sync(
            &self.session.save.config(),
            cur_speak,
            cur_translate,
            &self.session.speak_hud,
            &self.session.translate_hud,
        );
        if cur_speak != self.applied_speak_vis {
            self.applied_speak_vis = cur_speak;
            if cur_speak {
                self.vr_keyboard_open = self.session.save.config().windows.vr_keyboard_default_open;
                self.session
                    .speak_hud
                    .ui
                    .set_vr_keyboard_open(self.vr_keyboard_open);
                self.input.reset(&self.session.speak_hud);
                self.session.speak_hud.surface.inject_window_active(true);
                let _ = maybe_resize_speak_surface_for_layout(
                    &mut self.session.speak_hud.surface,
                    &self.speak_pose,
                    self.vr_keyboard_open,
                    1,
                );
            } else {
                self.pointer.cancel_hud(HudKind::Speak);
                self.keyboard.hide(&self.session.speak_hud, &mut self.input);
            }
            self.scene_dirty = true;
        }
        self.scene_dirty |= self.keyboard.poll_speech(
            &self.session.speak_hud,
            &mut self.input,
            self.session.speak_ctrl,
            cur_speak,
            self.vr_keyboard_open,
        );
        if let Some(sent_text) = self.session.speak_ctrl.take_chatbox_sent() {
            let count = sent_text.chars().count() as i32;
            self.chatbox_preview.ui.set_message_text(sent_text.into());
            self.chatbox_preview.ui.set_char_count(count);
            self.chatbox_preview.ui.set_typing(false);
            self.scene_dirty = true;
        }
        if let Some(typing) = self.session.speak_ctrl.take_chatbox_typing() {
            self.chatbox_preview.ui.set_typing(typing);
            self.scene_dirty = true;
        }
        if let Some(snap) = self.session.speak_ctrl.take_usage_update() {
            self.session.desktop_settings.update_usage(&snap);
        }

        self.session.translate_ctrl.set_listening(cur_translate);
        self.scene_dirty |= self
            .session
            .translate_ctrl
            .poll_ui(&self.session.translate_hud);
        if let Some(snap) = self.session.translate_ctrl.take_usage_update() {
            self.session.desktop_settings.update_usage(&snap);
        }
    }

    /// Dispatch every edge in order; only the last sample supplies the cursor for this frame.
    fn dispatch_pointer(&mut self) -> Option<IntersectionHit> {
        let pointer_samples = self.window.events().pointer.take_frame();
        let mut cursor = CursorShape::Arrow;
        let mut cursor_hit = None;
        let mut huds = PreviewHuds {
            editor: &mut self.input,
            keyboard_open: self.vr_keyboard_open,
            speak: &mut self.session.speak_hud,
            translate: &mut self.session.translate_hud,
            speak_pose: &mut self.speak_pose,
            translate_pose: &mut self.translate_pose,
            speak_visible: &self.session.signals.speak_visible,
            translate_visible: &self.session.signals.translate_visible,
            speak_drag_pressed: &self.session.signals.speak_drag_pressed,
            translate_drag_pressed: &self.session.signals.translate_drag_pressed,
        };
        for sample in pointer_samples {
            let result = self.pointer.dispatch(sample, &self.compositor, &mut huds);
            if let Some((hud, pose)) = result.committed_pose {
                self.session
                    .save
                    .edit(|cfg| apply_pose_to_cfg(cfg, hud, pose));
                self.session.desktop_settings.sync_pose_view(
                    &self.session.save.config(),
                    *self.session.signals.speak_visible.borrow(),
                    *self.session.signals.translate_visible.borrow(),
                );
            }
            self.scene_dirty |= result.dirty;
            cursor = result.cursor;
            cursor_hit = result.cursor_hit;
        }
        self.window.set_cursor_shape(cursor);
        cursor_hit
    }

    fn tick_keyboard(&mut self) {
        if self.keyboard.tick(
            &self.session.speak_hud,
            &mut self.input,
            *self.session.signals.speak_visible.borrow(),
            &mut self.vr_keyboard_open,
        ) {
            maybe_resize_speak_surface_for_layout(
                &mut self.session.speak_hud.surface,
                &self.speak_pose,
                self.vr_keyboard_open,
                1,
            );
            self.scene_dirty = true;
        }
        self.window.events().ime_focus_passthrough = self.keyboard.wants_focus();
    }

    fn render(&mut self, previous: (bool, bool), cursor_hit: Option<IntersectionHit>) {
        // Always poll each surface, even if a previous one already dirtied the scene.
        for surface in [
            &mut self.session.speak_hud.surface,
            &mut self.session.translate_hud.surface,
            &mut self.chatbox_preview.surface,
        ] {
            self.scene_dirty |= surface.render_if_needed().is_some();
        }

        // Visibility may have just changed inside a Slint close-button callback
        let (speak_now, translate_now) = self.visibility();
        if (speak_now, translate_now) != previous {
            self.session
                .speak_ctrl
                .set_listening(speak_now, &self.session.speak_hud);
            self.session.translate_ctrl.set_listening(translate_now);
            self.session.desktop_settings.sync_pose_view(
                &self.session.save.config(),
                speak_now,
                translate_now,
            );
            self.scene_dirty = true;
        }

        if self.scene_dirty {
            self.scene_dirty = false;
            let (speak_opacity, translate_opacity) = {
                let cfg = self.session.save.config();
                (cfg.windows.speak.opacity, cfg.windows.translate.opacity)
            };

            let (_, speak_display_pose) =
                speak_display_layout(&self.speak_pose, self.vr_keyboard_open);
            self.compositor.render_scene(
                speak_now.then_some((
                    &speak_display_pose,
                    &self.session.speak_hud.surface,
                    speak_opacity,
                )),
                translate_now.then_some((
                    &self.translate_pose,
                    &self.session.translate_hud.surface,
                    translate_opacity,
                )),
                cursor_hit.as_ref(),
            );
            let cb_x =
                self.compositor.width() as i32 - self.chatbox_preview.surface.width() as i32 - 20;
            let cb_y =
                self.compositor.height() as i32 - self.chatbox_preview.surface.height() as i32 - 20;
            self.compositor
                .blit_screen_overlay(&self.chatbox_preview.surface, cb_x, cb_y);
            self.window.present_bgra(
                self.compositor.width(),
                self.compositor.height(),
                self.compositor.frame_bgra(),
            );
        }
    }
}
