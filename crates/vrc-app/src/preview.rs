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
use crate::{speak_input::SpeakInput, vr_keyboard::VrKeyboard, HudSignals};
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

#[cfg(windows)]
pub(crate) fn run(
    mut session: crate::UiSession<'_>,
    mut speak_pose: WindowPose,
    mut translate_pose: WindowPose,
) -> Result<()> {
    let crate::UiSession {
        save,
        ref mut speak_hud,
        ref mut translate_hud,
        signals,
        speak_ctrl,
        translate_ctrl,
        ref mut desktop_settings,
    } = session;
    let cur_speak_pose = &mut speak_pose;
    let cur_translate_pose = &mut translate_pose;
    desktop_settings.set_banner("桌面 3D 预览已联动：调整坐标或保存 Key 将实时生效", 0);
    let HudSignals {
        speak_visible,
        translate_visible,
        settings_btn_clicked,
        speak_drag_pressed,
        translate_drag_pressed,
        ..
    } = signals;
    let title = "VRCMuteHelper 桌面预览 | 左键统一交互（点按钮/拖空白/拉边缩放） · 滚轮远近 · [1]Speak [2]Translate [Space]+字幕 [O]原文 [R]重置";
    let mut window = win32_host::PreviewWindow::create(1280, 720, title)?;
    let (init_w, init_h) = window.client_size();
    let mut compositor = DesktopCompositor::new(init_w, init_h);

    let mut input = SpeakInput::new(speak_hud, speak_ctrl.command_sender(), save);
    let mut keyboard = VrKeyboard::new(speak_hud);
    let mut vr_keyboard_open = save.config().windows.vr_keyboard_default_open;
    let mut applied_speak_vis = *speak_visible.borrow();
    speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
    let _ = maybe_resize_speak_surface_for_layout(
        &mut speak_hud.surface,
        cur_speak_pose,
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

    let mut pointer = PreviewPointer::new();
    let mut scene_dirty = true;

    let extra_samples = extra_sample_subtitles();
    let mut next_sample_idx = 0usize;

    info!("Desktop preview mode active (Unified left-click = click/move/resize, Wheel = depth, 1/2/Space/O/R/Esc)");

    loop {
        window.pump_events();
        if desktop_settings.is_closed() {
            break;
        }
        let mut quit_for_update = false;
        let settings_actions = desktop_settings.tick(false);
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
                    desktop_settings.set_banner(msg, 1);
                    scene_dirty = true;
                }
                SettingsAction::RecenterWorldAnchor => {
                    desktop_settings.set_banner("桌面预览视角已居中", 1);
                    scene_dirty = true;
                }
                SettingsAction::ResetPose(hud) => {
                    pointer.cancel_hud(hud);
                    desktop_settings.reset_vr_pose(hud);
                    {
                        let cfg = save.config();
                        match hud {
                            HudKind::Speak => {
                                *cur_speak_pose = speak_pose_from_cfg(&cfg);
                                maybe_resize_speak_surface_for_layout(
                                    &mut speak_hud.surface,
                                    cur_speak_pose,
                                    vr_keyboard_open,
                                    1,
                                );
                            }
                            HudKind::Translate => {
                                *cur_translate_pose = translate_pose_from_cfg(&cfg);
                                maybe_resize_surface_for_pose(
                                    &mut translate_hud.surface,
                                    cur_translate_pose,
                                    1,
                                );
                            }
                            HudKind::Settings => {}
                        }
                    }
                    desktop_settings.sync_pose_view(
                        &save.config(),
                        *speak_visible.borrow(),
                        *translate_visible.borrow(),
                    );
                    desktop_settings.persist_and_report("已重置所选 VR 窗口坐标并生效");
                    scene_dirty = true;
                }
                SettingsAction::OpenSteamVrBindings => {
                    desktop_settings.set_banner(
                        "桌面预览模式未连接 SteamVR，请启动 SteamVR 后打开绑定页面",
                        0,
                    );
                }
                SettingsAction::ToggleSteamVrAutoLaunch => {
                    desktop_settings.set_banner(
                        "桌面预览模式未连接 SteamVR，请启动 SteamVR 后设置自动启动",
                        0,
                    );
                }
                SettingsAction::Change(change) => {
                    change.apply(speak_ctrl, translate_ctrl, translate_hud, desktop_settings);
                    scene_dirty = true;
                }
                SettingsAction::ToggleDesktopHud(hud) => {
                    match hud {
                        HudKind::Speak => {
                            let mut v = speak_visible.borrow_mut();
                            *v = !*v;
                        }
                        HudKind::Translate => {
                            let mut v = translate_visible.borrow_mut();
                            *v = !*v;
                        }
                        HudKind::Settings => {
                            desktop_settings.bring_to_front();
                        }
                    }
                    scene_dirty = true;
                    desktop_settings.sync_pose_view(
                        &save.config(),
                        *speak_visible.borrow(),
                        *translate_visible.borrow(),
                    );
                }
                SettingsAction::DesktopHotkeyRecordingChanged(_)
                | SettingsAction::DesktopHotkeysChanged
                | SettingsAction::DesktopOpacityChanged(_)
                | SettingsAction::DesktopAlwaysOnTopChanged(_) => {}

                SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                    crate::settings_actions::apply_edit_mode(mode, speak_ctrl, desktop_settings)
                }
                SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                    if *speak_visible.borrow() {
                        vr_keyboard_open = enabled;
                        scene_dirty = true;
                    }
                    desktop_settings.set_banner(
                        if enabled {
                            "已开启：打开 Speak 窗口时默认展开 VR 虚拟键盘"
                        } else {
                            "已关闭：打开 Speak 窗口时默认收起 VR 虚拟键盘"
                        },
                        1,
                    );
                }
                SettingsAction::ResetDesktopWindow(hud) => {
                    desktop_settings.reset_inactive_desktop_window(hud);
                }
                SettingsAction::CloseVrOverlay => {}
                SettingsAction::QuitForUpdate => {
                    info!("Exiting preview mode to apply downloaded update");
                    quit_for_update = true;
                    break;
                }
            }
        }
        if quit_for_update {
            break;
        }

        if *settings_btn_clicked.borrow() {
            *settings_btn_clicked.borrow_mut() = false;
            desktop_settings.bring_to_front();
        }

        let ev = window.events();
        if ev.quit {
            break;
        }

        if let Some((w, h)) = ev.resized.take() {
            compositor.resize(w, h);
            scene_dirty = true;
        }

        if ev.toggle_speak {
            ev.toggle_speak = false;
            let visible = !*speak_visible.borrow();
            *speak_visible.borrow_mut() = visible;
            if !visible {
                pointer.cancel_hud(HudKind::Speak);
            }
            scene_dirty = true;
            info!(visible, "Preview toggled Speak HUD");
            desktop_settings.sync_pose_view(&save.config(), visible, *translate_visible.borrow());
        }
        if ev.toggle_translate {
            ev.toggle_translate = false;
            let visible = !*translate_visible.borrow();
            *translate_visible.borrow_mut() = visible;
            if !visible {
                pointer.cancel_hud(HudKind::Translate);
            }
            scene_dirty = true;
            info!(visible, "Preview toggled Translate HUD");
            desktop_settings.sync_pose_view(&save.config(), *speak_visible.borrow(), visible);
        }
        if ev.push_subtitle {
            ev.push_subtitle = false;
            let item = extra_samples[next_sample_idx % extra_samples.len()].clone();
            next_sample_idx += 1;
            let max_items = save.config().windows.translate.max_visible_lines.max(2);
            translate_ctrl.push_preview_sample(item, max_items);
            scene_dirty = true;
            info!("Preview appended sample subtitle");
        }
        if ev.toggle_original {
            ev.toggle_original = false;
            let next = !translate_hud.ui.get_show_original();
            translate_hud.ui.set_show_original(next);
            save.edit(|cfg| cfg.translate_provider.show_original_text = next);
            scene_dirty = true;
            info!(
                show_original = next,
                "Preview toggled original text visibility"
            );
        }

        if ev.reset_poses {
            ev.reset_poses = false;
            pointer.cancel_all();
            let def = AppConfig::default();
            *cur_speak_pose = speak_pose_from_cfg(&def);
            *cur_translate_pose = translate_pose_from_cfg(&def);
            save.edit(|cfg| {
                apply_pose_to_cfg(cfg, HudKind::Speak, *cur_speak_pose);
                apply_pose_to_cfg(cfg, HudKind::Translate, *cur_translate_pose);
            });
            maybe_resize_speak_surface_for_layout(
                &mut speak_hud.surface,
                cur_speak_pose,
                vr_keyboard_open,
                1,
            );
            maybe_resize_surface_for_pose(&mut translate_hud.surface, cur_translate_pose, 1);
            *speak_visible.borrow_mut() = true;
            *translate_visible.borrow_mut() = true;

            desktop_settings.sync_pose_view(
                &save.config(),
                *speak_visible.borrow(),
                *translate_visible.borrow(),
            );
            scene_dirty = true;
            info!("Preview reset Speak & Translate HUD poses to defaults");
        }

        let pointer_samples = ev.pointer.take_frame();
        if ev.needs_repaint {
            ev.needs_repaint = false;
            scene_dirty = true;
        }
        let cur_speak = *speak_visible.borrow();
        let cur_translate = *translate_visible.borrow();

        if cur_speak != applied_speak_vis {
            applied_speak_vis = cur_speak;
            if cur_speak {
                vr_keyboard_open = save.config().windows.vr_keyboard_default_open;
                speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
                input.reset(speak_hud);
                speak_hud.surface.inject_window_active(true);
                let _ = maybe_resize_speak_surface_for_layout(
                    &mut speak_hud.surface,
                    cur_speak_pose,
                    vr_keyboard_open,
                    1,
                );
            } else {
                pointer.cancel_hud(HudKind::Speak);
                keyboard.hide(speak_hud, &mut input);
            }
            scene_dirty = true;
        }
        scene_dirty |= keyboard.poll_speech(
            speak_hud,
            &mut input,
            speak_ctrl,
            cur_speak,
            vr_keyboard_open,
        );
        if let Some(sent_text) = speak_ctrl.take_chatbox_sent() {
            let count = sent_text.chars().count() as i32;
            chatbox_preview.ui.set_message_text(sent_text.into());
            chatbox_preview.ui.set_char_count(count);
            chatbox_preview.ui.set_typing(false);
            scene_dirty = true;
        }
        if let Some(typing) = speak_ctrl.take_chatbox_typing() {
            chatbox_preview.ui.set_typing(typing);
            scene_dirty = true;
        }
        if let Some(snap) = speak_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }

        translate_ctrl.set_listening(cur_translate);
        if translate_ctrl.poll_ui(translate_hud) {
            scene_dirty = true;
        }
        if let Some(snap) = translate_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }

        let mut cursor = CursorShape::Arrow;
        let mut cursor_hit = None;
        let mut huds = PreviewHuds {
            editor: &mut input,
            keyboard_open: vr_keyboard_open,
            speak: speak_hud,
            translate: translate_hud,
            speak_pose: cur_speak_pose,
            translate_pose: cur_translate_pose,
            speak_visible: &speak_visible,
            translate_visible: &translate_visible,
            speak_drag_pressed: &speak_drag_pressed,
            translate_drag_pressed: &translate_drag_pressed,
        };
        for sample in pointer_samples {
            let result = pointer.dispatch(sample, &compositor, &mut huds);
            if let Some((hud, pose)) = result.committed_pose {
                save.edit(|cfg| apply_pose_to_cfg(cfg, hud, pose));
                desktop_settings.sync_pose_view(
                    &save.config(),
                    *speak_visible.borrow(),
                    *translate_visible.borrow(),
                );
            }
            scene_dirty |= result.dirty;
            cursor = result.cursor;
            cursor_hit = result.cursor_hit;
        }
        window.set_cursor_shape(cursor);

        if keyboard.tick(
            speak_hud,
            &mut input,
            *speak_visible.borrow(),
            &mut vr_keyboard_open,
        ) {
            maybe_resize_speak_surface_for_layout(
                &mut speak_hud.surface,
                cur_speak_pose,
                vr_keyboard_open,
                1,
            );
            scene_dirty = true;
        }
        window.events().ime_focus_passthrough = keyboard.wants_focus();
        // Re-render Slint surfaces if dirty
        if speak_hud.surface.render_if_needed().is_some() {
            scene_dirty = true;
        }
        if translate_hud.surface.render_if_needed().is_some() {
            scene_dirty = true;
        }
        if chatbox_preview.surface.render_if_needed().is_some() {
            scene_dirty = true;
        }

        // Visibility may have just changed inside a Slint close-button callback
        let speak_now = *speak_visible.borrow();
        let translate_now = *translate_visible.borrow();
        if speak_now != cur_speak || translate_now != cur_translate {
            speak_ctrl.set_listening(speak_now, speak_hud);
            translate_ctrl.set_listening(translate_now);
            desktop_settings.sync_pose_view(&save.config(), speak_now, translate_now);
            scene_dirty = true;
        }

        if scene_dirty {
            scene_dirty = false;
            let (speak_opacity, translate_opacity) = {
                let cfg = save.config();
                (cfg.windows.speak.opacity, cfg.windows.translate.opacity)
            };

            let (_, speak_display_pose) = speak_display_layout(cur_speak_pose, vr_keyboard_open);
            compositor.render_scene(
                speak_now.then_some((&speak_display_pose, &speak_hud.surface, speak_opacity)),
                translate_now.then_some((
                    &*cur_translate_pose,
                    &translate_hud.surface,
                    translate_opacity,
                )),
                cursor_hit.as_ref(),
            );
            let cb_x = compositor.width() as i32 - chatbox_preview.surface.width() as i32 - 20;
            let cb_y = compositor.height() as i32 - chatbox_preview.surface.height() as i32 - 20;
            compositor.blit_screen_overlay(&chatbox_preview.surface, cb_x, cb_y);
            window.present_bgra(
                compositor.width(),
                compositor.height(),
                compositor.frame_bgra(),
            );
        }

        save.tick();
        thread::sleep(Duration::from_millis(16));
    }

    Ok(())
}
