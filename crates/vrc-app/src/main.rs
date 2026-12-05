mod preview;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{debug, info, warn};
use vrc_core::{logging, AppConfig, HudKind, OscClient, WindowPose};
use vrc_openvr::math::{clamp_pose, pose_to_hmd_matrix34};
use vrc_openvr::{
    classify_hit_zone, Hand, InteractionController, OpenVrBackend, OpenVrError, SteamVrRuntime,
};
use vrc_render::{
    ComponentHandle, ModelRc, OffscreenSurface, SpeakHudHost, SubtitleItem, TranslateHudHost,
    VecModel, VrcSlintPlatform,
};

const HUD_PIXELS_PER_METER: f32 = 2000.0;
const MIN_HUD_WIDTH_PX: f32 = 440.0;
const MIN_HUD_HEIGHT_PX: f32 = 240.0;
const MAX_HUD_WIDTH_PX: f32 = 1024.0;
const MAX_HUD_PIXELS: f32 = 520_000.0; // ~2.08 MB RGBA8, safely within SteamVR SetOverlayRaw IPC limits
pub(crate) const LIVE_RESIZE_INTERVAL: Duration = Duration::from_millis(80);
pub(crate) const LIVE_RESIZE_MIN_DELTA_PX: u32 = 16;
pub(crate) const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Default)]
struct HudUploadState {
    next_retry_at: Option<Instant>,
    consecutive_failures: u32,
}

fn resolve_openvr_assets_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("assets").join("openvr");
            if beside.exists() {
                return beside;
            }
        }
    }
    PathBuf::from("assets/openvr")
}

/// Compute offscreen HUD pixel dimensions using a roughly constant physical pixel density
/// (`HUD_PIXELS_PER_METER`) while respecting readable minimums and a total pixel cap (~2 MB).
fn hud_pixel_size_for_pose(pose: &WindowPose) -> (u32, u32) {
    let aspect = pose.aspect_ratio.clamp(1.0, 3.5);
    let mut w = pose.width_meters.max(0.15) * HUD_PIXELS_PER_METER;
    let mut h = w / aspect;

    if w < MIN_HUD_WIDTH_PX {
        w = MIN_HUD_WIDTH_PX;
        h = w / aspect;
    }
    if h < MIN_HUD_HEIGHT_PX {
        h = MIN_HUD_HEIGHT_PX;
        w = h * aspect;
    }

    if w > MAX_HUD_WIDTH_PX {
        w = MAX_HUD_WIDTH_PX;
        h = w / aspect;
    }
    let pixels = w * h;
    if pixels > MAX_HUD_PIXELS {
        let scale = (MAX_HUD_PIXELS / pixels).sqrt();
        w *= scale;
        h *= scale;
    }

    let w_px = ((w / 2.0).round() as u32 * 2).max(2);
    let h_px = ((h / 2.0).round() as u32 * 2).max(2).min(w_px);
    (w_px, h_px)
}

pub(crate) fn speak_pose_from_cfg(cfg: &AppConfig) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.speak.offset_x,
        offset_y: cfg.windows.speak.offset_y,
        offset_z: cfg.windows.speak.offset_z,
        pitch_deg: cfg.windows.speak.pitch_deg,
        yaw_deg: cfg.windows.speak.yaw_deg,
        width_meters: cfg.windows.speak.width_meters,
        aspect_ratio: cfg.windows.speak.aspect_ratio,
    })
}

pub(crate) fn translate_pose_from_cfg(cfg: &AppConfig) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.translate.offset_x,
        offset_y: cfg.windows.translate.offset_y,
        offset_z: cfg.windows.translate.offset_z,
        pitch_deg: cfg.windows.translate.pitch_deg,
        yaw_deg: cfg.windows.translate.yaw_deg,
        width_meters: cfg.windows.translate.width_meters,
        aspect_ratio: cfg.windows.translate.aspect_ratio,
    })
}

pub(crate) fn apply_pose_to_cfg(cfg: &mut AppConfig, hud: HudKind, pose: WindowPose) {
    match hud {
        HudKind::Speak => {
            cfg.windows.speak.offset_x = pose.offset_x;
            cfg.windows.speak.offset_y = pose.offset_y;
            cfg.windows.speak.offset_z = pose.offset_z;
            cfg.windows.speak.pitch_deg = pose.pitch_deg;
            cfg.windows.speak.yaw_deg = pose.yaw_deg;
            cfg.windows.speak.width_meters = pose.width_meters;
            cfg.windows.speak.aspect_ratio = pose.aspect_ratio;
        }
        HudKind::Translate => {
            cfg.windows.translate.offset_x = pose.offset_x;
            cfg.windows.translate.offset_y = pose.offset_y;
            cfg.windows.translate.offset_z = pose.offset_z;
            cfg.windows.translate.pitch_deg = pose.pitch_deg;
            cfg.windows.translate.yaw_deg = pose.yaw_deg;
            cfg.windows.translate.width_meters = pose.width_meters;
            cfg.windows.translate.aspect_ratio = pose.aspect_ratio;
        }
    }
}

pub(crate) fn maybe_resize_surface_for_pose(
    surface: &mut OffscreenSurface,
    pose: &WindowPose,
    min_delta_px: u32,
) -> bool {
    let (target_w, target_h) = hud_pixel_size_for_pose(pose);
    let dw = surface.width().abs_diff(target_w);
    let dh = surface.height().abs_diff(target_h);
    if dw >= min_delta_px || dh >= min_delta_px {
        debug!(
            old_w = surface.width(),
            old_h = surface.height(),
            new_w = target_w,
            new_h = target_h,
            aspect = pose.aspect_ratio,
            "Resizing HUD offscreen buffer"
        );
        surface.resize(target_w, target_h);
        true
    } else {
        false
    }
}

fn upload_if_dirty(
    vr: &mut SteamVrRuntime,
    hud: HudKind,
    surface: &mut OffscreenSurface,
    state: &mut HudUploadState,
) {
    if let Some(retry_at) = state.next_retry_at {
        if Instant::now() < retry_at {
            return;
        }
    }

    let (w, h) = (surface.width(), surface.height());
    let (byte_len, upload_res) = {
        let Some(rgba) = surface.render_if_needed() else {
            return;
        };
        let byte_len = rgba.len();
        debug!(
            ?hud,
            width = w,
            height = h,
            bytes = byte_len,
            "Slint dirty redraw -> upload HUD texture"
        );
        (byte_len, vr.upload_hud_rgba(hud, w, h, rgba))
    };

    match upload_res {
        Ok(()) => {
            if state.consecutive_failures > 0 {
                info!(
                    ?hud,
                    width = w,
                    height = h,
                    recovered_after = state.consecutive_failures,
                    "HUD texture upload recovered"
                );
                state.consecutive_failures = 0;
            }
            state.next_retry_at = None;
        }
        Err(err) => {
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            surface.mark_upload_failed();
            let shift = (state.consecutive_failures - 1).min(4);
            let backoff_ms = (50u64 << shift).min(500);
            state.next_retry_at = Some(Instant::now() + Duration::from_millis(backoff_ms));
            if state.consecutive_failures <= 3 || state.consecutive_failures % 20 == 0 {
                warn!(
                    ?hud,
                    width = w,
                    height = h,
                    bytes = byte_len,
                    failures = state.consecutive_failures,
                    backoff_ms,
                    %err,
                    "HUD texture upload failed; queued for retry"
                );
            }
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let debug_mode = args.iter().any(|a| a == "--debug");
    let preview_mode = args.iter().any(|a| a == "--preview" || a == "--desktop");
    let demo_mode = preview_mode || args.iter().any(|a| a == "--demo" || a == "--show");

    if let Some(log_path) = logging::init_logging(debug_mode) {
        info!(path = %log_path.display(), "Debug file logging enabled");
    }

    let config_path = AppConfig::resolve_path()?;
    let config = Rc::new(RefCell::new(AppConfig::load_or_create(&config_path)?));
    info!(path = %config_path.display(), "Loaded VRCMuteHelper config");

    let osc = Rc::new(RefCell::new(OscClient::new(config.borrow().osc.clone())?));
    info!(target = %osc.borrow().target_addr(), "Initialized VRChat OSC client");

    VrcSlintPlatform::install()?;

    let mut cur_speak_pose = speak_pose_from_cfg(&config.borrow());
    let mut cur_translate_pose = translate_pose_from_cfg(&config.borrow());
    let (initial_speak_w, initial_speak_h) = hud_pixel_size_for_pose(&cur_speak_pose);
    let (initial_translate_w, initial_translate_h) = hud_pixel_size_for_pose(&cur_translate_pose);

    let mut speak_hud = SpeakHudHost::new(initial_speak_w, initial_speak_h)?;
    speak_hud
        .ui
        .set_max_chars(config.borrow().osc.max_chars_per_message as i32);
    speak_hud.ui.set_locked(config.borrow().windows.speak.locked);

    let mut translate_hud = TranslateHudHost::new(initial_translate_w, initial_translate_h)?;
    translate_hud
        .ui
        .set_show_original(config.borrow().translate_provider.show_original_text);
    translate_hud
        .ui
        .set_locked(config.borrow().windows.translate.locked);

    // Shared UI action flags driven by Slint button callbacks
    let speak_visible = Rc::new(RefCell::new(demo_mode));
    let translate_visible = Rc::new(RefCell::new(demo_mode));
    let translate_items: Rc<VecModel<SubtitleItem>> = Rc::new(VecModel::default());
    translate_hud
        .ui
        .set_items(ModelRc::from(Rc::clone(&translate_items)));

    if demo_mode {
        let sample = "你好 VRChat！这是 Speak 预览测试，点下面按钮可直接发送到 Chatbox";
        let mode_label = if preview_mode { "桌面预览" } else { "演示模式" };
        speak_hud.ui.set_status_text(mode_label.into());
        speak_hud.ui.set_status_level(1);
        speak_hud.ui.set_preview_text(sample.into());
        speak_hud.ui.set_char_count(sample.chars().count() as i32);

        translate_hud.ui.set_status_text(mode_label.into());
        translate_hud.ui.set_status_level(1);
        translate_items.push(SubtitleItem {
            speaker_id: "S1".into(),
            speaker_color: vrc_render::Color::from_rgb_u8(56, 189, 248),
            source_lang: "ja".into(),
            original_text: "こんばんは！このワールドきれいですね。".into(),
            translated_text: "晚上好！这个世界真漂亮啊。".into(),
            is_final: true,
        });
        translate_items.push(SubtitleItem {
            speaker_id: "S2".into(),
            speaker_color: vrc_render::Color::from_rgb_u8(251, 146, 60),
            source_lang: "yue".into(),
            original_text: "係呀，不如一陣間影張相啦！".into(),
            translated_text: "是啊，不如待会儿一起拍张照吧！".into(),
            is_final: true,
        });
        info!(preview_mode, "Sample content enabled: both HUDs start visible");
    }
    let config_dirty_since: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));

    {
        let osc_ref = Rc::clone(&osc);
        let ui_weak = speak_hud.ui.as_weak();
        speak_hud.ui.on_send_clicked(move || {
            info!("Slint callback fired: SpeakHud::send_clicked");
            if let Some(ui) = ui_weak.upgrade() {
                let text = ui.get_preview_text().to_string();
                if !text.trim().is_empty() {
                    if let Err(err) = osc_ref.borrow_mut().send_chatbox_input(&text, true) {
                        warn!(%err, "Failed to send chatbox message via OSC");
                    } else {
                        info!(chars = text.chars().count(), "Sent preview text to VRChat OSC");
                        ui.set_preview_text("".into());
                        ui.set_char_count(0);
                    }
                }
            }
        });
    }
    {
        let ui_weak = speak_hud.ui.as_weak();
        speak_hud.ui.on_clear_clicked(move || {
            info!("Slint callback fired: SpeakHud::clear_clicked");
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_preview_text("".into());
                ui.set_char_count(0);
            }
        });
    }
    {
        let vis = Rc::clone(&speak_visible);
        speak_hud.ui.on_close_clicked(move || {
            info!("Slint callback fired: SpeakHud::close_clicked");
            *vis.borrow_mut() = false;
        });
    }
    {
        let ui_weak = speak_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        speak_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: SpeakHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                cfg.borrow_mut().windows.speak.locked = next;
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let vis = Rc::clone(&translate_visible);
        translate_hud.ui.on_close_clicked(move || {
            info!("Slint callback fired: TranslateHud::close_clicked");
            *vis.borrow_mut() = false;
        });
    }
    {
        let ui_weak = translate_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        translate_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: TranslateHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                cfg.borrow_mut().windows.translate.locked = next;
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }

    if preview_mode {
        #[cfg(windows)]
        {
            return preview::run_desktop_preview(
                config,
                &config_path,
                config_dirty_since,
                &mut speak_hud,
                &mut translate_hud,
                translate_items,
                speak_visible,
                translate_visible,
                &mut cur_speak_pose,
                &mut cur_translate_pose,
            );
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("--preview mode is currently supported on Windows only");
        }
    }

    let assets_dir = resolve_openvr_assets_dir();
    let mut vr = match SteamVrRuntime::connect(&assets_dir) {
        Ok(rt) => rt,
        Err(OpenVrError::NotRunning) => {
            warn!("SteamVR is not currently running; start SteamVR and relaunch vrc-app (or run with --preview for desktop preview mode)");
            return Ok(());
        }
        Err(err) => {
            warn!(%err, "Could not attach to SteamVR");
            return Ok(());
        }
    };

    let mut speak_upload_state = HudUploadState::default();
    let mut translate_upload_state = HudUploadState::default();

    // Apply initial HMD-relative transforms and upload initial frames
    vr.set_hud_transform(
        HudKind::Speak,
        &pose_to_hmd_matrix34(&cur_speak_pose),
        cur_speak_pose.width_meters,
        config.borrow().windows.speak.opacity,
    )?;
    upload_if_dirty(
        &mut vr,
        HudKind::Speak,
        &mut speak_hud.surface,
        &mut speak_upload_state,
    );

    vr.set_hud_transform(
        HudKind::Translate,
        &pose_to_hmd_matrix34(&cur_translate_pose),
        cur_translate_pose.width_meters,
        config.borrow().windows.translate.opacity,
    )?;
    upload_if_dirty(
        &mut vr,
        HudKind::Translate,
        &mut translate_hud.surface,
        &mut translate_upload_state,
    );

    let mut interaction = InteractionController::new();
    let mut applied_speak_vis = false;
    let mut applied_translate_vis = false;
    let mut hovered_hud: Option<HudKind> = None;
    let mut active_resize_highlight: Option<HudKind> = None;
    let mut last_live_resize = Instant::now() - LIVE_RESIZE_INTERVAL;
    let mut last_debug_log = Instant::now();

    info!("Entering OpenVR overlay loop (press SteamVR bindings to toggle Speak / Translate HUD)");

    loop {
        if vr.poll_quit_event() {
            info!("SteamVR quit requested, shutting down cleanly");
            break;
        }

        let input = vr.poll_input()?;

        if input.left.ui_click_changed || input.left.ui_drag_changed {
            debug!(
                hand = "Left",
                click_active = input.left.ui_click_active,
                click = input.left.ui_click,
                drag_active = input.left.ui_drag_active,
                drag = input.left.ui_drag,
                "Hand button edge detected"
            );
        }
        if input.right.ui_click_changed || input.right.ui_drag_changed {
            debug!(
                hand = "Right",
                click_active = input.right.ui_click_active,
                click = input.right.ui_click,
                drag_active = input.right.ui_drag_active,
                drag = input.right.ui_drag,
                "Hand button edge detected"
            );
        }
        if input.toggle_speak_rising {
            let mut v = speak_visible.borrow_mut();
            *v = !*v;
            info!(visible = *v, "Toggled Speak HUD");
        }
        if input.toggle_translate_rising {
            let mut v = translate_visible.borrow_mut();
            *v = !*v;
            info!(visible = *v, "Toggled Translate HUD");
        }

        let cur_speak = *speak_visible.borrow();
        let cur_translate = *translate_visible.borrow();

        if cur_speak != applied_speak_vis {
            vr.set_hud_visible(HudKind::Speak, cur_speak)?;
            applied_speak_vis = cur_speak;
        }
        if cur_translate != applied_translate_vis {
            vr.set_hud_visible(HudKind::Translate, cur_translate)?;
            applied_translate_vis = cur_translate;
        }

        let any_visible = cur_speak || cur_translate;
        if any_visible {
            let hmd_world = vr.get_hmd_world_pose();
            let hit = vr.compute_closest_intersection(
                &input,
                hmd_world,
                cur_speak,
                cur_translate,
                &cur_speak_pose,
                &cur_translate_pose,
            );

            let periodic_log = last_debug_log.elapsed() >= Duration::from_millis(250);
            if periodic_log {
                last_debug_log = Instant::now();
                if let Some(h) = hit {
                    let surface = match h.hud {
                        HudKind::Speak => &speak_hud.surface,
                        HudKind::Translate => &translate_hud.surface,
                    };
                    let sx = h.u * surface.width() as f32;
                    let sy = (1.0 - h.v) * surface.height() as f32;
                    let zone = classify_hit_zone(h.u, h.v);
                    debug!(
                        hud = ?h.hud,
                        hand = ?h.hand,
                        u = format_args!("{:.3}", h.u),
                        v = format_args!("{:.3}", h.v),
                        dist = format_args!("{:.2}m", h.distance),
                        ?zone,
                        slint_x = format_args!("{:.1}", sx),
                        slint_y = format_args!("{:.1}", sy),
                        surface_w = surface.width(),
                        surface_h = surface.height(),
                        l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                        r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                        l_drag = format_args!("{}/{}", input.left.ui_drag_active, input.left.ui_drag),
                        r_drag = format_args!("{}/{}", input.right.ui_drag_active, input.right.ui_drag),
                        "HUD ray hit"
                    );
                } else {
                    debug!(
                        l_pose = input.left.pose_valid,
                        r_pose = input.right.pose_valid,
                        l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                        r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                        l_drag = format_args!("{}/{}", input.left.ui_drag_active, input.left.ui_drag),
                        r_drag = format_args!("{}/{}", input.right.ui_drag_active, input.right.ui_drag),
                        "No HUD ray hit"
                    );
                }
            }

            let speak_locked = speak_hud.ui.get_locked();
            let translate_locked = translate_hud.ui.get_locked();

            let inter = interaction.update(
                &input,
                hit.as_ref(),
                hmd_world,
                cur_speak_pose,
                cur_translate_pose,
                speak_locked,
                translate_locked,
            );

            // Apply live drag-move / edge-resize transform immediately
            if let Some((hud, new_pose)) = inter.pose_update {
                let opacity = match hud {
                    HudKind::Speak => {
                        cur_speak_pose = new_pose;
                        config.borrow().windows.speak.opacity
                    }
                    HudKind::Translate => {
                        cur_translate_pose = new_pose;
                        config.borrow().windows.translate.opacity
                    }
                };
                if let Err(err) = vr.set_hud_transform(
                    hud,
                    &pose_to_hmd_matrix34(&new_pose),
                    new_pose.width_meters,
                    opacity,
                ) {
                    warn!(?hud, %err, "Failed to update live HUD transform");
                }
                // Throttled live offscreen resize while dragging edges so narrowing/widening
                // visibly reflows in real time rather than jumping only on release.
                if last_live_resize.elapsed() >= LIVE_RESIZE_INTERVAL {
                    let resized = match hud {
                        HudKind::Speak => maybe_resize_surface_for_pose(
                            &mut speak_hud.surface,
                            &new_pose,
                            LIVE_RESIZE_MIN_DELTA_PX,
                        ),
                        HudKind::Translate => maybe_resize_surface_for_pose(
                            &mut translate_hud.surface,
                            &new_pose,
                            LIVE_RESIZE_MIN_DELTA_PX,
                        ),
                    };
                    if resized {
                        last_live_resize = Instant::now();
                    }
                }
            }

            // Update border highlight only when state changes (avoids spurious redraws)
            if inter.resize_highlight != active_resize_highlight {
                active_resize_highlight = inter.resize_highlight;
                speak_hud
                    .ui
                    .set_resize_highlight(active_resize_highlight == Some(HudKind::Speak));
                translate_hud
                    .ui
                    .set_resize_highlight(active_resize_highlight == Some(HudKind::Translate));
            }

            // Commit final pose on drag release (snap offscreen buffer to final size + debounce save)
            if let Some((hud, committed)) = inter.committed_pose {
                apply_pose_to_cfg(&mut config.borrow_mut(), hud, committed);
                let (w, h) = match hud {
                    HudKind::Speak => {
                        cur_speak_pose = committed;
                        maybe_resize_surface_for_pose(&mut speak_hud.surface, &committed, 1);
                        (speak_hud.surface.width(), speak_hud.surface.height())
                    }
                    HudKind::Translate => {
                        cur_translate_pose = committed;
                        maybe_resize_surface_for_pose(&mut translate_hud.surface, &committed, 1);
                        (translate_hud.surface.width(), translate_hud.surface.height())
                    }
                };
                *config_dirty_since.borrow_mut() = Some(Instant::now());
                info!(
                    ?hud,
                    width = committed.width_meters,
                    aspect = committed.aspect_ratio,
                    tex_w = w,
                    tex_h = h,
                    "Committed HUD transform"
                );
            }

            // Update cursor overlay and forward pointer events only when not dragging
            if inter.forward_to_slint {
                vr.update_cursor(hit.as_ref())?;

                if let Some(h) = hit {
                    if hovered_hud != Some(h.hud) {
                        if let Some(prev) = hovered_hud {
                            match prev {
                                HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                                HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                            }
                        }
                        hovered_hud = Some(h.hud);
                    }

                    let hand_state = match h.hand {
                        Hand::Left => input.left,
                        Hand::Right => input.right,
                    };

                    let surface = match h.hud {
                        HudKind::Speak => &speak_hud.surface,
                        HudKind::Translate => &translate_hud.surface,
                    };
                    let x = h.u * surface.width() as f32;
                    let y = (1.0 - h.v) * surface.height() as f32;
                    surface.inject_pointer_moved(x, y);
                    if hand_state.ui_click_changed {
                        if hand_state.ui_click {
                            debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerPressed");
                            surface.inject_pointer_pressed(x, y);
                        } else {
                            debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerReleased");
                            surface.inject_pointer_released(x, y);
                        }
                    }
                } else if let Some(prev) = hovered_hud.take() {
                    match prev {
                        HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                        HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                    }
                }
            } else {
                vr.update_cursor(None)?;
                if let Some(prev) = hovered_hud.take() {
                    match prev {
                        HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                        HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                    }
                }
            }

            if cur_speak {
                upload_if_dirty(
                    &mut vr,
                    HudKind::Speak,
                    &mut speak_hud.surface,
                    &mut speak_upload_state,
                );
            }
            if cur_translate {
                upload_if_dirty(
                    &mut vr,
                    HudKind::Translate,
                    &mut translate_hud.surface,
                    &mut translate_upload_state,
                );
            }

            // Debounced atomic config persistence
            let should_save = config_dirty_since
                .borrow()
                .map_or(false, |t| t.elapsed() >= CONFIG_SAVE_DEBOUNCE);
            if should_save {
                *config_dirty_since.borrow_mut() = None;
                if let Err(err) = config.borrow().save(&config_path) {
                    warn!(%err, "Failed to persist config.json");
                } else {
                    info!(path = %config_path.display(), "Saved updated HUD layout to config.json");
                }
            }

            thread::sleep(Duration::from_millis(16)); // ~60Hz while HUD is visible
        } else {
            vr.update_cursor(None)?;
            thread::sleep(Duration::from_millis(50)); // ~20Hz idle polling
        }
    }

    // Flush any pending debounced config save on shutdown
    if config_dirty_since.borrow().is_some() {
        if let Err(err) = config.borrow().save(&config_path) {
            warn!(%err, "Failed to flush config.json on shutdown");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pose(width_meters: f32, aspect_ratio: f32) -> WindowPose {
        WindowPose {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: -0.9,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters,
            aspect_ratio,
        }
    }

    #[test]
    fn narrowing_keeps_pixel_height_stable_and_shrinks_width() {
        let wide = hud_pixel_size_for_pose(&make_pose(0.42, 2.4)); // 0.42m x 0.175m
        let narrow = hud_pixel_size_for_pose(&make_pose(0.25, 0.25 / 0.175)); // 0.25m x 0.175m
        assert_eq!(wide, (840, 350));
        assert_eq!(narrow, (500, 350));
    }

    #[test]
    fn large_hud_respects_pixel_budget_and_aspect_ratio() {
        let (w, h) = hud_pixel_size_for_pose(&make_pose(0.90, 1.0));
        assert!(w >= h);
        assert!((w as u64) * (h as u64) <= MAX_HUD_PIXELS as u64 + 2048);
        assert_eq!(w, h);
    }

    #[test]
    fn tiny_hud_respects_minimum_readable_dimensions() {
        let (w, h) = hud_pixel_size_for_pose(&make_pose(0.15, 1.0));
        assert!(w >= MIN_HUD_WIDTH_PX as u32);
        assert!(h >= MIN_HUD_HEIGHT_PX as u32);
        assert!(w >= h);
    }
}
