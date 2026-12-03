use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;

use glam::{Mat4, Vec3};
use tracing::{debug, info, warn};
use vrc_core::{HudKind, WindowPose};

use crate::cursor::{generate_cursor_rgba, CURSOR_SIZE_PX, CURSOR_WIDTH_METERS};
#[cfg(windows)]
use crate::d3d11::D3d11Uploader;
use crate::ffi::{
    self, InputDigitalActionData_t, InputPoseActionData_t, OpenVrApi, Texture_t,
    TrackedDevicePose_t, VRActionHandle_t, VRActionSetHandle_t, VRActiveActionSet_t, VREvent_t,
    VRInputValueHandle_t, VROverlayHandle_t, COLOR_SPACE_AUTO, TEXTURE_TYPE_DIRECTX,
    TRACKED_DEVICE_INDEX_HMD, TRACKING_UNIVERSE_STANDING, VR_EVENT_QUIT,
};
use crate::math::{cursor_matrix34, intersect_hud_quad, matrix34_to_mat4, Matrix34};
use crate::{
    Hand, HandInputState, InputFrame, IntersectionHit, OpenVrBackend, OpenVrError,
    ACTION_POINTER_POSE, ACTION_SET_MAIN, ACTION_TOGGLE_SPEAK, ACTION_TOGGLE_TRANSLATE,
    ACTION_UI_CLICK, ACTION_UI_DRAG, INPUT_SOURCE_LEFT_HAND, INPUT_SOURCE_RIGHT_HAND,
    OVERLAY_KEY_CURSOR, OVERLAY_KEY_SPEAK, OVERLAY_KEY_TRANSLATE, SORT_ORDER_CURSOR,
    SORT_ORDER_HUD,
};

/// Live SteamVR overlay & input runtime backed by `openvr_api.dll`.
pub struct SteamVrRuntime {
    api: OpenVrApi,
    #[cfg(windows)]
    d3d11: Option<D3d11Uploader>,
    speak_overlay: VROverlayHandle_t,
    translate_overlay: VROverlayHandle_t,
    cursor_overlay: VROverlayHandle_t,
    action_set_main: VRActionSetHandle_t,
    action_toggle_speak: VRActionHandle_t,
    action_toggle_translate: VRActionHandle_t,
    action_ui_click: VRActionHandle_t,
    action_ui_drag: VRActionHandle_t,
    action_pointer_pose: VRActionHandle_t,
    left_hand_source: VRInputValueHandle_t,
    right_hand_source: VRInputValueHandle_t,
    speak_tex_size: (u32, u32),
    translate_tex_size: (u32, u32),
    cursor_visible: bool,
}

impl SteamVrRuntime {
    /// Connect to SteamVR, register `.vrmanifest` + `actions.json`, and create the 3 overlays.
    pub fn connect(assets_openvr_dir: &Path) -> Result<Self, OpenVrError> {
        let api = OpenVrApi::init()?;

        // 1. Register .vrmanifest (best-effort; logs warning if file not found in dev)
        let manifest_path = assets_openvr_dir.join("vrcmutehelper.vrmanifest");
        if let Ok(abs) = std::fs::canonicalize(&manifest_path) {
            let c_path = ffi::to_cstring(&abs.to_string_lossy())?;
            let rc = unsafe { ((*api.applications).AddApplicationManifest)(c_path.as_ptr(), false) };
            if rc != 0 {
                warn!(rc, path = %abs.display(), "AddApplicationManifest returned non-zero");
            } else {
                info!(path = %abs.display(), "Registered SteamVR .vrmanifest");
            }
        }

        // 2. Load actions.json manifest
        let actions_path = assets_openvr_dir.join("actions.json");
        let abs_actions = std::fs::canonicalize(&actions_path).map_err(|e| {
            OpenVrError::Input(format!(
                "missing actions manifest at {}: {e}",
                actions_path.display()
            ))
        })?;
        let c_actions = ffi::to_cstring(&abs_actions.to_string_lossy())?;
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
            action_pointer_pose,
            left_hand_source,
            right_hand_source,
            "Resolved SteamVR Input handles"
        );

        // 4. Create Speak, Translate, and shared 32x32 Cursor overlays (all initially hidden)
        let speak_overlay = create_overlay(&api, OVERLAY_KEY_SPEAK, "VRCMuteHelper Speak", SORT_ORDER_HUD)?;
        let translate_overlay = create_overlay(
            &api,
            OVERLAY_KEY_TRANSLATE,
            "VRCMuteHelper Translate",
            SORT_ORDER_HUD,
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

        info!("Connected to SteamVR and initialized 3 overlays (speak, translate, cursor)");

        Ok(Self {
            api,
            #[cfg(windows)]
            d3d11,
            speak_overlay,
            translate_overlay,
            cursor_overlay,
            action_set_main,
            action_toggle_speak,
            action_toggle_translate,
            action_ui_click,
            action_ui_drag,
            action_pointer_pose,
            left_hand_source,
            right_hand_source,
            speak_tex_size: (0, 0),
            translate_tex_size: (0, 0),
            cursor_visible: false,
        })
    }

    fn hud_handle(&self, hud: HudKind) -> VROverlayHandle_t {
        match hud {
            HudKind::Speak => self.speak_overlay,
            HudKind::Translate => self.translate_overlay,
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
    /// using exact analytical ray-quad intersection against each HUD's HMD-relative pose
    /// and current texture aspect ratio.
    pub fn compute_closest_intersection(
        &self,
        input: &InputFrame,
        hmd_world: Option<Mat4>,
        speak_visible: bool,
        translate_visible: bool,
        speak_pose: &WindowPose,
        translate_pose: &WindowPose,
    ) -> Option<IntersectionHit> {
        let hmd = hmd_world?;
        let mut best: Option<IntersectionHit> = None;
        let hands = [(Hand::Right, input.right), (Hand::Left, input.left)];
        let huds = [
            (HudKind::Speak, speak_visible, speak_pose, self.speak_tex_size),
            (
                HudKind::Translate,
                translate_visible,
                translate_pose,
                self.translate_tex_size,
            ),
        ];

        for (hand, state) in hands {
            if !state.pose_valid {
                continue;
            }
            for (hud, visible, pose, tex_size) in huds {
                if !visible {
                    continue;
                }
                if let Some(hit) = intersect_hud_quad(
                    hud,
                    hand,
                    state.origin,
                    state.forward,
                    hmd,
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

    fn read_hand_state(&self, restrict: VRInputValueHandle_t) -> HandInputState {
        let click = read_digital(&self.api, self.action_ui_click, restrict);
        let drag = read_digital(&self.api, self.action_ui_drag, restrict);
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
        matrix: &Matrix34,
        width_meters: f32,
        opacity: f32,
    ) -> Result<(), OpenVrError> {
        let handle = self.hud_handle(hud);
        unsafe {
            let ovr = &*self.api.overlay;
            let rc1 = (ovr.SetOverlayTransformTrackedDeviceRelative)(
                handle,
                TRACKED_DEVICE_INDEX_HMD,
                matrix,
            );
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
            }
            return Ok(());
        }

        let prev_size = match hud {
            HudKind::Speak => self.speak_tex_size,
            HudKind::Translate => self.translate_tex_size,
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
            let _ = (ovr.DestroyOverlay)(self.speak_overlay);
            let _ = (ovr.DestroyOverlay)(self.translate_overlay);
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
