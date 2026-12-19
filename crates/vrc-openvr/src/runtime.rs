use std::ffi::{c_char, c_void, CStr};
use std::mem::size_of;
use std::path::{Path, PathBuf};

use glam::{Mat4, Vec3};
use tracing::{debug, info, warn};
use vrc_core::{HudKind, WindowAnchorMode, WindowPose};

use crate::cursor::{generate_cursor_rgba, CURSOR_SIZE_PX, CURSOR_WIDTH_METERS};
#[cfg(windows)]
use crate::d3d11::D3d11Uploader;
use crate::ffi::{
    self, InputAnalogActionData_t, InputBindingInfo_t, InputDigitalActionData_t,
    InputPoseActionData_t, OpenVrApi, Texture_t, TrackedDevicePose_t, VRActionHandle_t,
    VRActionSetHandle_t, VRActiveActionSet_t, VREvent_t, VRInputValueHandle_t, VROverlayHandle_t,
    COLOR_SPACE_AUTO, TEXTURE_TYPE_DIRECTX, TRACKED_DEVICE_INDEX_HMD, TRACKING_UNIVERSE_STANDING,
    VR_EVENT_QUIT, VR_INPUT_STRING_HAND, VR_INPUT_STRING_INPUT_SOURCE,
};
use crate::math::{cursor_matrix34, intersect_hud_quad, matrix34_to_mat4, Matrix34};
use crate::{
    Hand, HandInputState, InputFrame, IntersectionHit, OpenVrBackend, OpenVrError,
    SteamVrBindingSnapshot, ACTION_POINTER_POSE, ACTION_SET_MAIN, ACTION_TOGGLE_SPEAK,
    ACTION_TOGGLE_TRANSLATE, ACTION_UI_CLICK, ACTION_UI_DRAG, ACTION_UI_SCROLL,
    INPUT_SOURCE_LEFT_HAND, INPUT_SOURCE_RIGHT_HAND, OVERLAY_APP_KEY, OVERLAY_KEY_CURSOR,
    OVERLAY_KEY_SETTINGS, OVERLAY_KEY_SPEAK, OVERLAY_KEY_TRANSLATE, SORT_ORDER_CURSOR,
    SORT_ORDER_HUD, SORT_ORDER_SETTINGS,
};

/// Live SteamVR overlay & input runtime backed by `openvr_api.dll`.
pub struct SteamVrRuntime {
    api: OpenVrApi,
    #[cfg(windows)]
    d3d11: Option<D3d11Uploader>,
    speak_overlay: VROverlayHandle_t,
    translate_overlay: VROverlayHandle_t,
    settings_overlay: VROverlayHandle_t,
    cursor_overlay: VROverlayHandle_t,
    action_set_main: VRActionSetHandle_t,
    action_toggle_speak: VRActionHandle_t,
    action_toggle_translate: VRActionHandle_t,
    action_ui_click: VRActionHandle_t,
    action_ui_drag: VRActionHandle_t,
    action_ui_scroll: VRActionHandle_t,
    action_pointer_pose: VRActionHandle_t,
    left_hand_source: VRInputValueHandle_t,
    right_hand_source: VRInputValueHandle_t,
    speak_tex_size: (u32, u32),
    translate_tex_size: (u32, u32),
    settings_tex_size: (u32, u32),
    cursor_visible: bool,
}

impl SteamVrRuntime {
    /// Connect to SteamVR, register `.vrmanifest` + `actions.json`, and create the 3 overlays.
    pub fn connect(assets_openvr_dir: &Path) -> Result<Self, OpenVrError> {
        let api = OpenVrApi::init()?;

        // 1. Resolve actions.json first so the dynamic .vrmanifest can reference its exact path.
        let actions_path = assets_openvr_dir.join("actions.json");
        let abs_actions = std::fs::canonicalize(&actions_path).map_err(|e| {
            OpenVrError::Input(format!(
                "missing actions manifest at {}: {e}",
                actions_path.display()
            ))
        })?;
        let clean_actions = strip_verbatim_prefix(&abs_actions);

        // 2. Write & register a dynamic .vrmanifest pointing to the actual running VRCMuteHelper.exe
        // with `is_dashboard_overlay: true` so it appears in SteamVR's Startup Overlay Apps list.
        let manifest_to_register = write_runtime_vrmanifest(&clean_actions)
            .unwrap_or_else(|| assets_openvr_dir.join("vrcmutehelper.vrmanifest"));
        if let Ok(abs) = std::fs::canonicalize(&manifest_to_register) {
            let clean_manifest = strip_verbatim_prefix(&abs);
            let c_path = ffi::to_cstring(&clean_manifest)?;
            let rc = unsafe { ((*api.applications).AddApplicationManifest)(c_path.as_ptr(), false) };
            if rc != 0 {
                warn!(rc, path = %clean_manifest, "AddApplicationManifest returned non-zero");
            } else {
                info!(path = %clean_manifest, "Registered SteamVR .vrmanifest");
            }
        }
        {
            let pid = std::process::id();
            let c_app_key = ffi::to_cstring(OVERLAY_APP_KEY)?;
            let rc = unsafe { ((*api.applications).IdentifyApplication)(pid, c_app_key.as_ptr()) };
            if rc != 0 {
                warn!(rc, pid, app_key = OVERLAY_APP_KEY, "IdentifyApplication returned non-zero");
            } else {
                info!(pid, app_key = OVERLAY_APP_KEY, "Identified process to SteamVR");
            }
        }

        // 3. Load actions.json manifest
        let c_actions = ffi::to_cstring(&clean_actions)?;
        let rc = unsafe { ((*api.input).SetActionManifestPath)(c_actions.as_ptr()) };
        if rc != 0 {
            return Err(OpenVrError::Input(format!(
                "SetActionManifestPath failed with EVRInputError({rc})"
            )));
        }

        // 3. Resolve action set, action handles, and left/right hand source handles
        let action_set_main = get_action_set_handle(&api, ACTION_SET_MAIN)?;
        let action_toggle_speak = get_action_handle(&api, ACTION_TOGGLE_SPEAK)?;
        let action_toggle_translate = get_action_handle(&api, ACTION_TOGGLE_TRANSLATE)?;
        let action_ui_click = get_action_handle(&api, ACTION_UI_CLICK)?;
        let action_ui_drag = get_action_handle(&api, ACTION_UI_DRAG)?;
        let action_ui_scroll = get_action_handle(&api, ACTION_UI_SCROLL).unwrap_or(0);
        let action_pointer_pose = get_action_handle(&api, ACTION_POINTER_POSE)?;
        let left_hand_source = get_input_source_handle(&api, INPUT_SOURCE_LEFT_HAND)?;
        let right_hand_source = get_input_source_handle(&api, INPUT_SOURCE_RIGHT_HAND)?;

        debug!(
            actions_path = %abs_actions.display(),
            action_set_main,
            action_toggle_speak,
            action_toggle_translate,
            action_ui_click,
            action_ui_drag,
            action_ui_scroll,
            action_pointer_pose,
            left_hand_source,
            right_hand_source,
            "Resolved SteamVR Input handles"
        );

        // 4. Create Speak, Translate, Settings, and shared 32x32 Cursor overlays (all initially hidden)
        let speak_overlay = create_overlay(&api, OVERLAY_KEY_SPEAK, "VRCMuteHelper Speak", SORT_ORDER_HUD)?;
        let translate_overlay = create_overlay(
            &api,
            OVERLAY_KEY_TRANSLATE,
            "VRCMuteHelper Translate",
            SORT_ORDER_HUD,
        )?;
        let settings_overlay = create_overlay(
            &api,
            OVERLAY_KEY_SETTINGS,
            "VRCMuteHelper Settings",
            SORT_ORDER_SETTINGS,
        )?;
        let cursor_overlay = create_overlay(
            &api,
            OVERLAY_KEY_CURSOR,
            "VRCMuteHelper Cursor",
            SORT_ORDER_CURSOR,
        )?;

        // Upload the 32x32 cursor sprite once at startup; never re-uploaded per frame.
        let cursor_rgba = generate_cursor_rgba();
        unsafe {
            let ovr = &*api.overlay;
            let _ = (ovr.SetOverlayWidthInMeters)(cursor_overlay, CURSOR_WIDTH_METERS);
            let _ = (ovr.SetOverlayRaw)(
                cursor_overlay,
                cursor_rgba.as_ptr().cast::<c_void>(),
                CURSOR_SIZE_PX,
                CURSOR_SIZE_PX,
                4,
            );
        }

        #[cfg(windows)]
        let d3d11 = match D3d11Uploader::new() {
            Ok(uploader) => {
                info!("Initialized D3D11 texture uploader (SetOverlayTexture path)");
                Some(uploader)
            }
            Err(err) => {
                warn!(%err, "D3D11 uploader unavailable; falling back to SetOverlayRaw");
                None
            }
        };

        info!("Connected to SteamVR and initialized 4 overlays (speak, translate, settings, cursor)");

        Ok(Self {
            api,
            #[cfg(windows)]
            d3d11,
            speak_overlay,
            translate_overlay,
            settings_overlay,
            cursor_overlay,
            action_set_main,
            action_toggle_speak,
            action_toggle_translate,
            action_ui_click,
            action_ui_drag,
            action_ui_scroll,
            action_pointer_pose,
            left_hand_source,
            right_hand_source,
            speak_tex_size: (0, 0),
            translate_tex_size: (0, 0),
            settings_tex_size: (0, 0),
            cursor_visible: false,
        })
    }

    fn hud_handle(&self, hud: HudKind) -> VROverlayHandle_t {
        match hud {
            HudKind::Speak => self.speak_overlay,
            HudKind::Translate => self.translate_overlay,
            HudKind::Settings => self.settings_overlay,
        }
    }

    /// Query the current HMD world-space transform (`Mat4`) in Standing tracking space.
    pub fn get_hmd_world_pose(&self) -> Option<glam::Mat4> {
        let mut hmd_pose = TrackedDevicePose_t::default();
        unsafe {
            ((*self.api.system).GetDeviceToAbsoluteTrackingPose)(
                TRACKING_UNIVERSE_STANDING,
                0.0,
                &mut hmd_pose,
                1,
            );
        }
        if hmd_pose.bPoseIsValid {
            Some(matrix34_to_mat4(&hmd_pose.mDeviceToAbsoluteTracking))
        } else {
            None
        }
    }

    /// Poll OpenVR system events and return `true` if SteamVR requested quit (`VREvent_Quit`).
    pub fn poll_quit_event(&self) -> bool {
        let mut event = VREvent_t::default();
        let size = size_of::<VREvent_t>() as u32;
        let mut quit = false;
        unsafe {
            let sys = &*self.api.system;
            while (sys.PollNextEvent)(&mut event, size) {
                if event.eventType == VR_EVENT_QUIT {
                    debug!("Received SteamVR VREvent_Quit");
                    (sys.AcknowledgeQuit_Exiting)();
                    quit = true;
                }
            }
        }
        quit
    }

    /// Compute the closest ray intersection between active hands and visible HUDs
    /// using exact analytical ray-quad intersection against each HUD's anchor-relative pose
    /// and current texture aspect ratio.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_closest_intersection(
        &self,
        input: &InputFrame,
        speak_anchor: Option<Mat4>,
        translate_anchor: Option<Mat4>,
        settings_anchor: Option<Mat4>,
        speak_visible: bool,
        translate_visible: bool,
        settings_visible: bool,
        speak_pose: &WindowPose,
        translate_pose: &WindowPose,
        settings_pose: &WindowPose,
    ) -> Option<IntersectionHit> {
        let mut best: Option<IntersectionHit> = None;
        let hands = [(Hand::Right, input.right), (Hand::Left, input.left)];
        let huds = [
            (
                HudKind::Settings,
                settings_visible,
                settings_anchor,
                settings_pose,
                self.settings_tex_size,
            ),
            (
                HudKind::Speak,
                speak_visible,
                speak_anchor,
                speak_pose,
                self.speak_tex_size,
            ),
            (
                HudKind::Translate,
                translate_visible,
                translate_anchor,
                translate_pose,
                self.translate_tex_size,
            ),
        ];

        for (hand, state) in hands {
            if !state.pose_valid {
                continue;
            }
            for (hud, visible, anchor, pose, tex_size) in huds {
                if !visible {
                    continue;
                }
                let Some(anchor_mat) = anchor else {
                    continue;
                };
                if let Some(hit) = intersect_hud_quad(
                    hud,
                    hand,
                    state.origin,
                    state.forward,
                    anchor_mat,
                    pose,
                    tex_size,
                ) {
                    if best.map_or(true, |b| hit.distance < b.distance) {
                        best = Some(hit);
                    }
                }
            }
        }
        best
    }

    /// Query whether SteamVR is configured to auto-launch VRCMuteHelper on startup.
    pub fn get_auto_launch(&self) -> bool {
        let Ok(c_app_key) = ffi::to_cstring(OVERLAY_APP_KEY) else {
            return false;
        };
        unsafe { ((*self.api.applications).GetApplicationAutoLaunch)(c_app_key.as_ptr()) }
    }

    /// Enable or disable SteamVR auto-launch for VRCMuteHelper.
    pub fn set_auto_launch(&self, enabled: bool) -> Result<(), OpenVrError> {
        let c_app_key = ffi::to_cstring(OVERLAY_APP_KEY)?;
        let rc = unsafe {
            ((*self.api.applications).SetApplicationAutoLaunch)(c_app_key.as_ptr(), enabled)
        };
        if rc != 0 {
            return Err(OpenVrError::Overlay(format!(
                "SetApplicationAutoLaunch({enabled}) failed with EVRApplicationError({rc})"
            )));
        }
        Ok(())
    }

    /// Query human-readable SteamVR controller bindings for all main actions.
    pub fn query_bindings(&self) -> SteamVrBindingSnapshot {
        SteamVrBindingSnapshot {
            toggle_speak: self.describe_action_bindings(self.action_toggle_speak),
            toggle_translate: self.describe_action_bindings(self.action_toggle_translate),
            ui_click: self.describe_action_bindings(self.action_ui_click),
            ui_drag: self.describe_action_bindings(self.action_ui_drag),
            ui_scroll: if self.action_ui_scroll != 0 {
                self.describe_action_bindings(self.action_ui_scroll)
            } else {
                "未绑定".to_string()
            },
        }
    }

    /// Ask SteamVR to open the controller binding UI inside the VR Dashboard (headset)
    /// for VRCMuteHelper (`bShowOnDesktop = false`).
    pub fn open_binding_ui(&self) -> Result<(), OpenVrError> {
        let c_app_key = ffi::to_cstring(OVERLAY_APP_KEY)?;
        let rc = unsafe {
            ((*self.api.input).OpenBindingUI)(
                c_app_key.as_ptr(),
                self.action_set_main,
                0,     // k_ulInvalidInputValueHandle: default to current controller type (both hands)
                false, // bShowOnDesktop = false -> open inside VR Dashboard in headset
            )
        };
        // 0 = VRInputError_None; 9 = VRInputError_InvalidDevice (SteamVR may still open the
        // dashboard binding UI when controllers are currently asleep/disconnected).
        if rc == 0 || rc == 9 {
            return Ok(());
        }
        // Fallback: pass NULL app key so SteamVR targets the calling process's active app key.
        let rc2 = unsafe {
            ((*self.api.input).OpenBindingUI)(
                std::ptr::null(),
                self.action_set_main,
                0,
                false,
            )
        };
        if rc2 == 0 || rc2 == 9 {
            return Ok(());
        }
        Err(OpenVrError::Input(format!(
            "OpenBindingUI failed with EVRInputError({rc}, fallback={rc2})"
        )))
    }

    fn describe_action_bindings(&self, action: VRActionHandle_t) -> String {
        let mut labels: Vec<String> = Vec::new();

        // 1. Prefer GetActionBindingInfo: works even when controllers are idle/asleep and includes slot mode (click/double/long).
        let mut infos = [InputBindingInfo_t::default(); 8];
        let mut returned: u32 = 0;
        let rc = unsafe {
            ((*self.api.input).GetActionBindingInfo)(
                action,
                infos.as_mut_ptr(),
                size_of::<InputBindingInfo_t>() as u32,
                infos.len() as u32,
                &mut returned,
            )
        };
        if rc == 0 && returned > 0 {
            for info in infos.iter().take((returned as usize).min(infos.len())) {
                let device = c_buf_to_str(&info.rchDevicePathName);
                let input = c_buf_to_str(&info.rchInputPathName);
                let slot = c_buf_to_str(&info.rchSlotName);
                if let Some(desc) = format_binding_info(device, input, slot) {
                    if !labels.contains(&desc) {
                        labels.push(desc);
                    }
                }
            }
        }

        // 2. Fallback to GetActionOrigins + GetOriginLocalizedName if GetActionBindingInfo returned nothing.
        if labels.is_empty() {
            let mut origins = [0u64; 8];
            let rc_orig = unsafe {
                ((*self.api.input).GetActionOrigins)(
                    self.action_set_main,
                    action,
                    origins.as_mut_ptr(),
                    origins.len() as u32,
                )
            };
            if rc_orig == 0 {
                let mut name_buf = [0 as c_char; 128];
                for &origin in &origins {
                    if origin == 0 {
                        break;
                    }
                    name_buf[0] = 0;
                    let rc_name = unsafe {
                        ((*self.api.input).GetOriginLocalizedName)(
                            origin,
                            name_buf.as_mut_ptr(),
                            name_buf.len() as u32,
                            VR_INPUT_STRING_HAND | VR_INPUT_STRING_INPUT_SOURCE,
                        )
                    };
                    if rc_name == 0 {
                        let s = c_buf_to_str(&name_buf).trim().to_string();
                        if !s.is_empty() && !labels.contains(&s) {
                            labels.push(s);
                        }
                    }
                }
            }
        }

        if labels.is_empty() {
            "未绑定".to_string()
        } else {
            labels.join(" / ")
        }
    }

    fn read_hand_state(&self, restrict: VRInputValueHandle_t) -> HandInputState {
        let click = read_digital(&self.api, self.action_ui_click, restrict);
        let drag = read_digital(&self.api, self.action_ui_drag, restrict);
        let scroll = if self.action_ui_scroll != 0 {
            read_analog(&self.api, self.action_ui_scroll, restrict)
        } else {
            InputAnalogActionData_t::default()
        };
        let pose = read_pose(&self.api, self.action_pointer_pose, restrict);

        let (pose_valid, origin, forward) = if pose.bActive && pose.pose.bPoseIsValid {
            let m = pose.pose.mDeviceToAbsoluteTracking.m;
            let origin = Vec3::new(m[0][3], m[1][3], m[2][3]);
            // OpenVR forward axis is -Z (third column negated).
            let forward = Vec3::new(-m[0][2], -m[1][2], -m[2][2]).normalize_or_zero();
            (true, origin, forward)
        } else {
            (false, Vec3::ZERO, Vec3::NEG_Z)
        };

        HandInputState {
            ui_click_active: click.bActive,
            ui_click: click.bActive && click.bState,
            ui_click_changed: click.bActive && click.bChanged,
            ui_drag_active: drag.bActive,
            ui_drag: drag.bActive && drag.bState,
            ui_drag_changed: drag.bActive && drag.bChanged,
            ui_scroll_active: scroll.bActive,
            ui_scroll_x: if scroll.bActive { scroll.x } else { 0.0 },
            ui_scroll_y: if scroll.bActive { scroll.y } else { 0.0 },
            pose_valid,
            origin,
            forward,
        }
    }
}

impl OpenVrBackend for SteamVrRuntime {
    fn set_hud_visible(&mut self, hud: HudKind, visible: bool) -> Result<(), OpenVrError> {
        let handle = self.hud_handle(hud);
        let rc = unsafe {
            let ovr = &*self.api.overlay;
            if visible {
                (ovr.ShowOverlay)(handle)
            } else {
                (ovr.HideOverlay)(handle)
            }
        };
        if rc != 0 {
            return Err(OpenVrError::Overlay(format!(
                "Show/HideOverlay failed with EVROverlayError({rc})"
            )));
        }
        Ok(())
    }

    fn set_hud_transform(
        &mut self,
        hud: HudKind,
        anchor_mode: WindowAnchorMode,
        matrix: &Matrix34,
        width_meters: f32,
        opacity: f32,
    ) -> Result<(), OpenVrError> {
        let handle = self.hud_handle(hud);
        unsafe {
            let ovr = &*self.api.overlay;
            let rc1 = match anchor_mode {
                WindowAnchorMode::Hmd => (ovr.SetOverlayTransformTrackedDeviceRelative)(
                    handle,
                    TRACKED_DEVICE_INDEX_HMD,
                    matrix,
                ),
                WindowAnchorMode::World => (ovr.SetOverlayTransformAbsolute)(
                    handle,
                    TRACKING_UNIVERSE_STANDING,
                    matrix,
                ),
            };
            let rc2 = (ovr.SetOverlayWidthInMeters)(handle, width_meters);
            let rc3 = (ovr.SetOverlayAlpha)(handle, opacity.clamp(0.0, 1.0));
            if rc1 != 0 || rc2 != 0 || rc3 != 0 {
                return Err(OpenVrError::Overlay(format!(
                    "set_hud_transform failed ({rc1}, {rc2}, {rc3})"
                )));
            }
        }
        Ok(())
    }

    fn upload_hud_rgba(
        &mut self,
        hud: HudKind,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), OpenVrError> {
        let expected = (width as usize) * (height as usize) * 4;
        if rgba.len() != expected {
            return Err(OpenVrError::Overlay(format!(
                "RGBA buffer size mismatch: got {}, expected {expected}",
                rgba.len()
            )));
        }
        let handle = self.hud_handle(hud);

        #[cfg(windows)]
        if let Some(uploader) = self.d3d11.as_mut() {
            let overlay_fn = self.api.overlay;
            uploader
                .upload_and_submit(hud, width, height, rgba, |raw_tex_ptr| {
                    let tex = Texture_t {
                        handle: raw_tex_ptr,
                        eType: TEXTURE_TYPE_DIRECTX,
                        eColorSpace: COLOR_SPACE_AUTO,
                    };
                    let rc = unsafe { ((*overlay_fn).SetOverlayTexture)(handle, &tex) };
                    if rc != 0 {
                        return Err(format!(
                            "SetOverlayTexture failed with EVROverlayError({rc})"
                        ));
                    }
                    Ok(())
                })
                .map_err(OpenVrError::Overlay)?;

            match hud {
                HudKind::Speak => self.speak_tex_size = (width, height),
                HudKind::Translate => self.translate_tex_size = (width, height),
                HudKind::Settings => self.settings_tex_size = (width, height),
            }
            return Ok(());
        }

        let prev_size = match hud {
            HudKind::Speak => self.speak_tex_size,
            HudKind::Translate => self.translate_tex_size,
            HudKind::Settings => self.settings_tex_size,
        };
        let mut rc = unsafe {
            let ovr = &*self.api.overlay;
            if prev_size != (0, 0) && prev_size != (width, height) {
                let _ = (ovr.ClearOverlayTexture)(handle);
            }
            (ovr.SetOverlayRaw)(handle, rgba.as_ptr().cast::<c_void>(), width, height, 4)
        };
        if rc == 23 {
            rc = unsafe {
                let ovr = &*self.api.overlay;
                let _ = (ovr.ClearOverlayTexture)(handle);
                (ovr.SetOverlayRaw)(handle, rgba.as_ptr().cast::<c_void>(), width, height, 4)
            };
        }
        if rc != 0 {
            return Err(OpenVrError::Overlay(format!(
                "SetOverlayRaw failed with EVROverlayError({rc})"
            )));
        }
        match hud {
            HudKind::Speak => self.speak_tex_size = (width, height),
            HudKind::Translate => self.translate_tex_size = (width, height),
            HudKind::Settings => self.settings_tex_size = (width, height),
        }
        Ok(())
    }

    fn update_cursor(&mut self, hit: Option<&IntersectionHit>) -> Result<(), OpenVrError> {
        unsafe {
            let ovr = &*self.api.overlay;
            match hit {
                Some(h) => {
                    let mat = cursor_matrix34(h.world_point, h.world_normal);
                    let _ = (ovr.SetOverlayTransformAbsolute)(
                        self.cursor_overlay,
                        TRACKING_UNIVERSE_STANDING,
                        &mat,
                    );
                    if !self.cursor_visible {
                        let _ = (ovr.ShowOverlay)(self.cursor_overlay);
                        self.cursor_visible = true;
                    }
                }
                None => {
                    if self.cursor_visible {
                        let _ = (ovr.HideOverlay)(self.cursor_overlay);
                        self.cursor_visible = false;
                    }
                }
            }
        }
        Ok(())
    }

    fn poll_input(&mut self) -> Result<InputFrame, OpenVrError> {
        let mut active_set = VRActiveActionSet_t {
            ulActionSet: self.action_set_main,
            ulRestrictedToDevice: 0,
            ulSecondaryActionSet: 0,
            unPadding: 0,
            nPriority: 0,
        };
        let rc = unsafe {
            ((*self.api.input).UpdateActionState)(
                &mut active_set,
                size_of::<VRActiveActionSet_t>() as u32,
                1,
            )
        };
        if rc != 0 {
            return Err(OpenVrError::Input(format!(
                "UpdateActionState failed with EVRInputError({rc})"
            )));
        }

        let speak_btn = read_digital(&self.api, self.action_toggle_speak, 0);
        let translate_btn = read_digital(&self.api, self.action_toggle_translate, 0);

        Ok(InputFrame {
            toggle_speak_rising: speak_btn.bActive && speak_btn.bChanged && speak_btn.bState,
            toggle_translate_rising: translate_btn.bActive
                && translate_btn.bChanged
                && translate_btn.bState,
            left: self.read_hand_state(self.left_hand_source),
            right: self.read_hand_state(self.right_hand_source),
        })
    }
}

impl Drop for SteamVrRuntime {
    fn drop(&mut self) {
        unsafe {
            let ovr = &*self.api.overlay;
            let _ = (ovr.ClearOverlayTexture)(self.speak_overlay);
            let _ = (ovr.ClearOverlayTexture)(self.translate_overlay);
            let _ = (ovr.ClearOverlayTexture)(self.settings_overlay);
            let _ = (ovr.DestroyOverlay)(self.speak_overlay);
            let _ = (ovr.DestroyOverlay)(self.translate_overlay);
            let _ = (ovr.DestroyOverlay)(self.settings_overlay);
            let _ = (ovr.DestroyOverlay)(self.cursor_overlay);
        }
    }
}

fn create_overlay(
    api: &OpenVrApi,
    key: &str,
    name: &str,
    sort_order: u32,
) -> Result<VROverlayHandle_t, OpenVrError> {
    let c_key = ffi::to_cstring(key)?;
    let c_name = ffi::to_cstring(name)?;
    let mut handle: VROverlayHandle_t = 0;
    let rc = unsafe { ((*api.overlay).CreateOverlay)(c_key.as_ptr(), c_name.as_ptr(), &mut handle) };
    if rc != 0 {
        return Err(OpenVrError::Overlay(format!(
            "CreateOverlay({key}) failed with EVROverlayError({rc})"
        )));
    }
    unsafe {
        let _ = ((*api.overlay).SetOverlaySortOrder)(handle, sort_order);
        let _ = ((*api.overlay).HideOverlay)(handle);
    }
    Ok(handle)
}

fn get_action_set_handle(api: &OpenVrApi, path: &str) -> Result<VRActionSetHandle_t, OpenVrError> {
    let c = ffi::to_cstring(path)?;
    let mut handle = 0;
    let rc = unsafe { ((*api.input).GetActionSetHandle)(c.as_ptr(), &mut handle) };
    if rc != 0 {
        return Err(OpenVrError::Input(format!(
            "GetActionSetHandle({path}) failed ({rc})"
        )));
    }
    Ok(handle)
}

fn get_action_handle(api: &OpenVrApi, path: &str) -> Result<VRActionHandle_t, OpenVrError> {
    let c = ffi::to_cstring(path)?;
    let mut handle = 0;
    let rc = unsafe { ((*api.input).GetActionHandle)(c.as_ptr(), &mut handle) };
    if rc != 0 {
        return Err(OpenVrError::Input(format!(
            "GetActionHandle({path}) failed ({rc})"
        )));
    }
    Ok(handle)
}

fn get_input_source_handle(
    api: &OpenVrApi,
    path: &str,
) -> Result<VRInputValueHandle_t, OpenVrError> {
    let c = ffi::to_cstring(path)?;
    let mut handle = 0;
    let rc = unsafe { ((*api.input).GetInputSourceHandle)(c.as_ptr(), &mut handle) };
    if rc != 0 {
        return Err(OpenVrError::Input(format!(
            "GetInputSourceHandle({path}) failed ({rc})"
        )));
    }
    Ok(handle)
}

fn read_digital(
    api: &OpenVrApi,
    action: VRActionHandle_t,
    restrict: VRInputValueHandle_t,
) -> InputDigitalActionData_t {
    let mut data = InputDigitalActionData_t::default();
    unsafe {
        let _ = ((*api.input).GetDigitalActionData)(
            action,
            &mut data,
            size_of::<InputDigitalActionData_t>() as u32,
            restrict,
        );
    }
    data
}

fn read_analog(
    api: &OpenVrApi,
    action: VRActionHandle_t,
    restrict: VRInputValueHandle_t,
) -> InputAnalogActionData_t {
    let mut data = InputAnalogActionData_t::default();
    unsafe {
        let _ = ((*api.input).GetAnalogActionData)(
            action,
            &mut data,
            size_of::<InputAnalogActionData_t>() as u32,
            restrict,
        );
    }
    data
}

fn read_pose(
    api: &OpenVrApi,
    action: VRActionHandle_t,
    restrict: VRInputValueHandle_t,
) -> InputPoseActionData_t {
    let mut data = InputPoseActionData_t::default();
    unsafe {
        let _ = ((*api.input).GetPoseActionDataForNextFrame)(
            action,
            TRACKING_UNIVERSE_STANDING,
            &mut data,
            size_of::<InputPoseActionData_t>() as u32,
            restrict,
        );
    }
    data
}

fn strip_verbatim_prefix(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Write a runtime `.vrmanifest` into `%AppData%\VRCMuteHelper\vrcmutehelper.vrmanifest`
/// referencing the exact current executable path and `is_dashboard_overlay: true`.
fn write_runtime_vrmanifest(actions_manifest_path: &str) -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok()?;
    let exe_clean = strip_verbatim_prefix(&std::fs::canonicalize(&exe_path).unwrap_or(exe_path.clone()));
    let exe_dir = exe_path.parent();
    let working_dir = if exe_dir.map_or(false, |d| d.join("assets").join("openvr").exists()) {
        exe_dir.map(strip_verbatim_prefix).unwrap_or_default()
    } else {
        std::env::current_dir()
            .ok()
            .map(|d| strip_verbatim_prefix(&d))
            .or_else(|| exe_dir.map(strip_verbatim_prefix))
            .unwrap_or_default()
    };

    let appdata = std::env::var("APPDATA").ok()?;
    let dir = PathBuf::from(appdata).join("VRCMuteHelper");
    std::fs::create_dir_all(&dir).ok()?;
    let manifest_path = dir.join("vrcmutehelper.vrmanifest");

    let manifest = serde_json::json!({
        "source": "builtin",
        "applications": [
            {
                "app_key": OVERLAY_APP_KEY,
                "launch_type": "binary",
                "binary_path_windows": exe_clean,
                "working_directory": working_dir,
                "is_dashboard_overlay": true,
                "action_manifest_path": actions_manifest_path,
                "strings": {
                    "en_us": {
                        "name": "VRCMuteHelper",
                        "description": "Lightweight VRChat speech & live translation HUD overlay"
                    },
                    "zh_cn": {
                        "name": "VRCMuteHelper",
                        "description": "轻量级 VRChat 语音输入与实时翻译 HUD"
                    }
                }
            }
        ]
    });

    let json = serde_json::to_string_pretty(&manifest).ok()?;
    std::fs::write(&manifest_path, json).ok()?;
    Some(manifest_path)
}

fn c_buf_to_str(buf: &[c_char]) -> &str {
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
    let nul_pos = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if nul_pos < bytes.len() {
        CStr::from_bytes_with_nul(&bytes[..=nul_pos])
            .ok()
            .and_then(|c| c.to_str().ok())
            .unwrap_or("")
    } else {
        std::str::from_utf8(bytes).unwrap_or("")
    }
}

fn format_binding_info(device: &str, input: &str, slot: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }

    let hand = match device.trim() {
        "/user/hand/left" => "左手",
        "/user/hand/right" => "右手",
        "/user/head" => "头显",
        other if !other.is_empty() => other.rsplit('/').next().unwrap_or(other),
        _ => "",
    };

    let raw_input = input.strip_prefix("/input/").unwrap_or(input);
    let input_name = match raw_input {
        "trigger" => "扳机",
        "grip" => "握持键",
        "a" => "A 键",
        "b" => "B 键",
        "x" => "X 键",
        "y" => "Y 键",
        "thumbstick" | "joystick" => "摇杆",
        "trackpad" => "触控板",
        "system" => "系统键",
        "application_menu" | "menu" => "菜单键",
        other => other,
    };

    let slot_label = match slot.trim() {
        "" | "click" => "",
        "double" => "双击",
        "long" => "长按",
        "held" => "按住",
        "touch" => "轻触",
        "pull" => "扣动",
        "force" => "用力按",
        "north" => "上",
        "south" => "下",
        "east" => "右",
        "west" => "左",
        other => other,
    };

    let base = if hand.is_empty() {
        input_name.to_string()
    } else {
        format!("{hand} {input_name}")
    };

    if slot_label.is_empty() {
        Some(base)
    } else {
        Some(format!("{base} ({slot_label})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_binding_info_produces_readable_labels() {
        assert_eq!(
            format_binding_info("/user/hand/right", "/input/trigger", "click").as_deref(),
            Some("右手 扳机")
        );
        assert_eq!(
            format_binding_info("/user/hand/left", "/input/x", "double").as_deref(),
            Some("左手 X 键 (双击)")
        );
        assert_eq!(
            format_binding_info("/user/hand/left", "/input/grip", "long").as_deref(),
            Some("左手 握持键 (长按)")
        );
        assert_eq!(format_binding_info("/user/hand/right", "", "click"), None);
    }
}
