//! OpenVR 2.x C-ABI (`FnTable`) layouts, dynamic loading, session lifetime, and safe wrappers.

#![allow(non_camel_case_types, non_snake_case)]

use std::ffi::{c_char, c_void, CString};
use std::mem::size_of;
use std::path::{Path, PathBuf};

use libloading::Library;

#[cfg(windows)]
use super::d3d11::D3d11Uploader;

const VR_APPLICATION_OVERLAY: i32 = 2;
/// OpenVR `ETrackingUniverseOrigin::TrackingUniverseStanding` (`1`).
pub const TRACKING_UNIVERSE_STANDING: i32 = 1;
/// OpenVR `k_unTrackedDeviceIndex_Hmd` (`0`).
pub const TRACKED_DEVICE_INDEX_HMD: u32 = 0;
/// OpenVR `VROverlayFlags_IsPremultiplied` (`1 << 21 = 2097152`): tells the compositor that
/// submitted RGBA textures already have RGB premultiplied by alpha.
pub const VR_OVERLAY_FLAG_IS_PREMULTIPLIED: i32 = 1 << 21;
const VR_EVENT_QUIT: u32 = 700;
#[cfg(windows)]
const TEXTURE_TYPE_DIRECTX: i32 = 0;
#[cfg(windows)]
const COLOR_SPACE_AUTO: i32 = 0;

const FNTABLE_IVRSYSTEM: &[u8] = b"FnTable:IVRSystem_026\0";
const FNTABLE_IVRAPPLICATIONS: &[u8] = b"FnTable:IVRApplications_008\0";
const FNTABLE_IVROVERLAY: &[u8] = b"FnTable:IVROverlay_028\0";
/// `IVRInput_010` has a frozen 32-slot FnTable layout supported across SteamVR 1.x and 2.x.
const FNTABLE_IVRINPUT: &[u8] = b"FnTable:IVRInput_010\0";

/// Bitmask flag for `IVRInput::GetOriginLocalizedName` requesting hand label (`VRInputString_Hand`).
pub const VR_INPUT_STRING_HAND: i32 = 1 << 0;
/// Bitmask flag for `IVRInput::GetOriginLocalizedName` requesting input source label (`VRInputString_InputSource`).
pub const VR_INPUT_STRING_INPUT_SOURCE: i32 = 1 << 2;

/// Opaque OpenVR overlay handle (`VROverlayHandle_t`).
pub type VROverlayHandle_t = u64;
/// Opaque OpenVR action set handle (`VRActionSetHandle_t`).
pub type VRActionSetHandle_t = u64;
/// Opaque OpenVR action handle (`VRActionHandle_t`).
pub type VRActionHandle_t = u64;
/// Opaque OpenVR input source/origin handle (`VRInputValueHandle_t`).
pub type VRInputValueHandle_t = u64;

/// Failure reasons returned when connecting to SteamVR via [`OpenVrApi::init`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenVrInitError {
    /// `vrserver.exe` was not detected running, so `openvr_api.dll` was not initialized.
    NotRunning,
    /// Loading `openvr_api.dll`, initializing the overlay session, or querying FnTables failed.
    InitFailed(String),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct Matrix34Raw {
    m: [[f32; 4]; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct HmdVector3_t {
    v: [f32; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct HmdVector2_t {
    v: [f32; 2],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct TrackedDevicePose_t {
    mDeviceToAbsoluteTracking: Matrix34Raw,
    vVelocity: HmdVector3_t,
    vAngularVelocity: HmdVector3_t,
    eTrackingResult: i32,
    bPoseIsValid: u8,
    bDeviceIsConnected: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VROverlayIntersectionParams_t {
    vSource: HmdVector3_t,
    vDirection: HmdVector3_t,
    eOrigin: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Texture_t {
    handle: *mut c_void,
    eType: i32,
    eColorSpace: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct VROverlayIntersectionResults_t {
    vPoint: HmdVector3_t,
    vNormal: HmdVector3_t,
    vUVs: HmdVector2_t,
    fDistance: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct VRActiveActionSet_t {
    ulActionSet: VRActionSetHandle_t,
    ulRestrictedToDevice: VRInputValueHandle_t,
    ulSecondaryActionSet: VRActionSetHandle_t,
    unPadding: u32,
    nPriority: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct InputDigitalActionData_t {
    bActive: u8,
    activeOrigin: VRInputValueHandle_t,
    bState: u8,
    bChanged: u8,
    fUpdateTime: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct InputAnalogActionData_t {
    bActive: u8,
    activeOrigin: VRInputValueHandle_t,
    x: f32,
    y: f32,
    z: f32,
    deltaX: f32,
    deltaY: f32,
    deltaZ: f32,
    fUpdateTime: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct InputPoseActionData_t {
    bActive: u8,
    activeOrigin: VRInputValueHandle_t,
    pose: TrackedDevicePose_t,
}

/// Safe public view of digital action state.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputDigitalActionData {
    pub active: bool,
    pub state: bool,
    pub changed: bool,
}

/// Safe public view of analog action state.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputAnalogActionData {
    pub active: bool,
    pub x: f32,
    pub y: f32,
}

/// Safe public view of pose action state.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputPoseActionData {
    pub active: bool,
    pub pose_valid: bool,
    pub matrix: [[f32; 4]; 3],
}

/// Safe public view of one OpenVR action binding entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputBindingInfo {
    pub device_path: String,
    pub input_path: String,
    pub slot_name: String,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputBindingInfo_t {
    rchDevicePathName: [u8; 128],
    rchInputPathName: [u8; 128],
    rchModeName: [u8; 128],
    rchSlotName: [u8; 128],
    rchInputSourceType: [u8; 32],
}

impl Default for InputBindingInfo_t {
    fn default() -> Self {
        Self {
            rchDevicePathName: [0; 128],
            rchInputPathName: [0; 128],
            rchModeName: [0; 128],
            rchSlotName: [0; 128],
            rchInputSourceType: [0; 32],
        }
    }
}

/// Oversized POD buffer for `VREvent_t` (OpenVR checks `uncbVREvent` and writes `eventType` first).
#[repr(C)]
#[derive(Clone, Copy)]
struct VREvent_t {
    eventType: u32,
    trackedDeviceIndex: u32,
    eventAgeSeconds: f32,
    data: [u64; 8],
}

impl Default for VREvent_t {
    fn default() -> Self {
        Self {
            eventType: 0,
            trackedDeviceIndex: 0,
            eventAgeSeconds: 0.0,
            data: [0; 8],
        }
    }
}

#[repr(C)]
struct VR_IVRSystem_FnTable {
    _pad0: [*const c_void; 12],
    GetDeviceToAbsoluteTrackingPose:
        unsafe extern "system" fn(i32, f32, *mut TrackedDevicePose_t, u32),
    _pad1: [*const c_void; 17],
    PollNextEvent: unsafe extern "system" fn(*mut VREvent_t, u32) -> u8,
    _pad2: [*const c_void; 16],
    AcknowledgeQuit_Exiting: unsafe extern "system" fn(),
}

#[repr(C)]
struct VR_IVRApplications_FnTable {
    AddApplicationManifest: unsafe extern "system" fn(*const c_char, bool) -> i32,
    _pad_1_to_10: [*const c_void; 10],
    IdentifyApplication: unsafe extern "system" fn(u32, *const c_char) -> i32,
    _pad_12_to_16: [*const c_void; 5],
    SetApplicationAutoLaunch: unsafe extern "system" fn(*const c_char, bool) -> i32,
    GetApplicationAutoLaunch: unsafe extern "system" fn(*const c_char) -> u8,
}

#[repr(C)]
struct VR_IVROverlay_FnTable {
    _slot0_find_overlay: *const c_void,
    CreateOverlay:
        unsafe extern "system" fn(*const c_char, *const c_char, *mut VROverlayHandle_t) -> i32,
    _slot2_create_subview: *const c_void,
    DestroyOverlay: unsafe extern "system" fn(VROverlayHandle_t) -> i32,
    _pad_4_to_10: [*const c_void; 7],
    SetOverlayFlag: unsafe extern "system" fn(VROverlayHandle_t, i32, bool) -> i32,
    _pad_12_to_15: [*const c_void; 4],
    SetOverlayAlpha: unsafe extern "system" fn(VROverlayHandle_t, f32) -> i32,
    _pad_17_to_19: [*const c_void; 3],
    SetOverlaySortOrder: unsafe extern "system" fn(VROverlayHandle_t, u32) -> i32,
    _slot21_get_sort_order: *const c_void,
    SetOverlayWidthInMeters: unsafe extern "system" fn(VROverlayHandle_t, f32) -> i32,
    _pad_23_to_32: [*const c_void; 10],
    SetOverlayTransformAbsolute:
        unsafe extern "system" fn(VROverlayHandle_t, i32, *const Matrix34Raw) -> i32,
    _slot34_get_abs: *const c_void,
    SetOverlayTransformTrackedDeviceRelative:
        unsafe extern "system" fn(VROverlayHandle_t, u32, *const Matrix34Raw) -> i32,
    _pad_36_to_42: [*const c_void; 7],
    ShowOverlay: unsafe extern "system" fn(VROverlayHandle_t) -> i32,
    HideOverlay: unsafe extern "system" fn(VROverlayHandle_t) -> i32,
    _IsOverlayVisible: unsafe extern "system" fn(VROverlayHandle_t) -> u8,
    _pad_46_to_52: [*const c_void; 7],
    _ComputeOverlayIntersection: unsafe extern "system" fn(
        VROverlayHandle_t,
        *const VROverlayIntersectionParams_t,
        *mut VROverlayIntersectionResults_t,
    ) -> u8,
    _pad_54_to_59: [*const c_void; 6],
    SetOverlayTexture: unsafe extern "system" fn(VROverlayHandle_t, *const Texture_t) -> i32,
    ClearOverlayTexture: unsafe extern "system" fn(VROverlayHandle_t) -> i32,
    SetOverlayRaw:
        unsafe extern "system" fn(VROverlayHandle_t, *const c_void, u32, u32, u32) -> i32,
}

#[repr(C)]
struct VR_IVRInput_FnTable {
    SetActionManifestPath: unsafe extern "system" fn(*const c_char) -> i32,
    GetActionSetHandle: unsafe extern "system" fn(*const c_char, *mut VRActionSetHandle_t) -> i32,
    GetActionHandle: unsafe extern "system" fn(*const c_char, *mut VRActionHandle_t) -> i32,
    GetInputSourceHandle:
        unsafe extern "system" fn(*const c_char, *mut VRInputValueHandle_t) -> i32,
    UpdateActionState: unsafe extern "system" fn(*mut VRActiveActionSet_t, u32, u32) -> i32,
    GetDigitalActionData: unsafe extern "system" fn(
        VRActionHandle_t,
        *mut InputDigitalActionData_t,
        u32,
        VRInputValueHandle_t,
    ) -> i32,
    GetAnalogActionData: unsafe extern "system" fn(
        VRActionHandle_t,
        *mut InputAnalogActionData_t,
        u32,
        VRInputValueHandle_t,
    ) -> i32,
    _slot7_pose_rel: *const c_void,
    GetPoseActionDataForNextFrame: unsafe extern "system" fn(
        VRActionHandle_t,
        i32,
        *mut InputPoseActionData_t,
        u32,
        VRInputValueHandle_t,
    ) -> i32,
    _pad_9_to_21: [*const c_void; 13],
    GetActionOrigins: unsafe extern "system" fn(
        VRActionSetHandle_t,
        VRActionHandle_t,
        *mut VRInputValueHandle_t,
        u32,
    ) -> i32,
    GetOriginLocalizedName:
        unsafe extern "system" fn(VRInputValueHandle_t, *mut c_char, u32, i32) -> i32,
    _slot24_origin_device_info: *const c_void,
    GetActionBindingInfo: unsafe extern "system" fn(
        VRActionHandle_t,
        *mut InputBindingInfo_t,
        u32,
        u32,
        *mut u32,
    ) -> i32,
    _pad_26_to_29: [*const c_void; 4],
    OpenBindingUI:
        unsafe extern "system" fn(*const c_char, VRActionSetHandle_t, VRInputValueHandle_t, bool) -> i32,
    _slot31_get_binding_variant: *const c_void,
}

type VrInitInternalFn = unsafe extern "C" fn(*mut i32, i32) -> u32;
type VrShutdownInternalFn = unsafe extern "C" fn();
type VrGetGenericInterfaceFn = unsafe extern "C" fn(*const c_char, *mut i32) -> *mut c_void;

/// Owns the DLL so the shutdown symbol remains valid through `drop`, including
/// when interface lookup fails before an `OpenVrApi` can be constructed.
struct OpenVrSession {
    _lib: Library,
    shutdown_fn: VrShutdownInternalFn,
}

impl Drop for OpenVrSession {
    fn drop(&mut self) {
        // SAFETY: Created exactly once after successful `VR_InitInternal`, and `_lib`
        // is dropped only after `OpenVrSession::drop` finishes.
        unsafe { (self.shutdown_fn)() };
    }
}

/// Safe handle to an active OpenVR Overlay session.
pub struct OpenVrApi {
    _session: OpenVrSession,
    system: *const VR_IVRSystem_FnTable,
    applications: *const VR_IVRApplications_FnTable,
    overlay: *const VR_IVROverlay_FnTable,
    input: *const VR_IVRInput_FnTable,
}

impl OpenVrApi {
    /// Dynamically load `openvr_api.dll` and initialize a `VRApplication_Overlay` session.
    ///
    /// Pre-checks whether SteamVR (`vrserver.exe`) is already running so calling this in
    /// VRChat Desktop Mode never causes `VR_InitInternal(VRApplication_Overlay)` to spawn SteamVR.
    pub fn init() -> Result<Self, OpenVrInitError> {
        if !is_steamvr_running() {
            return Err(OpenVrInitError::NotRunning);
        }

        let lib = load_openvr_dll()?;

        // SAFETY: Looking up documented OpenVR C entry points from `openvr_api.dll`;
        // `lib` is moved into `OpenVrSession` so function pointers outlive every use.
        unsafe {
            let init_fn = *lib.get::<VrInitInternalFn>(b"VR_InitInternal\0").map_err(|e| {
                OpenVrInitError::InitFailed(format!("missing VR_InitInternal: {e}"))
            })?;
            let shutdown_fn: VrShutdownInternalFn = *lib
                .get::<VrShutdownInternalFn>(b"VR_ShutdownInternal\0")
                .map_err(|e| {
                    OpenVrInitError::InitFailed(format!("missing VR_ShutdownInternal: {e}"))
                })?;
            let get_iface = *lib
                .get::<VrGetGenericInterfaceFn>(b"VR_GetGenericInterface\0")
                .map_err(|e| {
                    OpenVrInitError::InitFailed(format!("missing VR_GetGenericInterface: {e}"))
                })?;

            Self::from_symbols(lib, init_fn, shutdown_fn, get_iface)
        }
    }

    /// SAFETY: The three symbols must follow OpenVR's ABI and remain valid while `lib` is loaded.
    unsafe fn from_symbols(
        lib: Library,
        init_fn: VrInitInternalFn,
        shutdown_fn: VrShutdownInternalFn,
        get_iface: VrGetGenericInterfaceFn,
    ) -> Result<Self, OpenVrInitError> {
        let mut err = 0;
        // SAFETY: Caller guarantees `init_fn` follows OpenVR's `VR_InitInternal` ABI.
        unsafe { init_fn(&mut err, VR_APPLICATION_OVERLAY) };
        if err != 0 {
            return Err(if matches!(err, 108 | 110 | 126) {
                OpenVrInitError::NotRunning
            } else {
                OpenVrInitError::InitFailed(format!("VR_InitInternal returned EVRInitError({err})"))
            });
        }

        let session = OpenVrSession {
            _lib: lib,
            shutdown_fn,
        };
        // SAFETY: OpenVR session is initialized and `session` stays alive if any query fails.
        let (system, applications, overlay, input) = unsafe {
            (
                query_fntable(get_iface, FNTABLE_IVRSYSTEM)?,
                query_fntable(get_iface, FNTABLE_IVRAPPLICATIONS)?,
                query_fntable(get_iface, FNTABLE_IVROVERLAY)?,
                query_fntable(get_iface, FNTABLE_IVRINPUT)?,
            )
        };
        Ok(Self {
            _session: session,
            system,
            applications,
            overlay,
            input,
        })
    }

    /// Register an OpenVR `.vrmanifest` file with SteamVR (`IVRApplications::AddApplicationManifest`).
    pub fn add_application_manifest(&self, path: &str, temporary: bool) -> Result<i32, String> {
        let c_path = to_cstring(path)?;
        // SAFETY: Session keeps `self.applications` alive; `c_path` is NUL-terminated.
        Ok(unsafe { ((*self.applications).AddApplicationManifest)(c_path.as_ptr(), temporary) })
    }

    /// Associate `pid` with the registered application key `app_key` (`IVRApplications::IdentifyApplication`).
    pub fn identify_application(&self, pid: u32, app_key: &str) -> Result<i32, String> {
        let c_app_key = to_cstring(app_key)?;
        // SAFETY: Session keeps `self.applications` alive; `c_app_key` is NUL-terminated.
        Ok(unsafe { ((*self.applications).IdentifyApplication)(pid, c_app_key.as_ptr()) })
    }

    /// Register the SteamVR Input action manifest JSON path (`IVRInput::SetActionManifestPath`).
    pub fn set_action_manifest_path(&self, path: &str) -> Result<i32, String> {
        let c_path = to_cstring(path)?;
        // SAFETY: Session keeps `self.input` alive; `c_path` is NUL-terminated.
        Ok(unsafe { ((*self.input).SetActionManifestPath)(c_path.as_ptr()) })
    }

    /// Query whether SteamVR auto-launches `app_key` on startup (`IVRApplications::GetApplicationAutoLaunch`).
    pub fn get_application_auto_launch(&self, app_key: &str) -> bool {
        let Ok(c_app_key) = to_cstring(app_key) else {
            return false;
        };
        // SAFETY: Session keeps `self.applications` alive; `c_app_key` is NUL-terminated.
        unsafe { ((*self.applications).GetApplicationAutoLaunch)(c_app_key.as_ptr()) != 0 }
    }

    /// Enable or disable SteamVR auto-launch for `app_key` (`IVRApplications::SetApplicationAutoLaunch`).
    pub fn set_application_auto_launch(&self, app_key: &str, enabled: bool) -> Result<i32, String> {
        let c_app_key = to_cstring(app_key)?;
        // SAFETY: Session keeps `self.applications` alive; `c_app_key` is NUL-terminated.
        Ok(unsafe {
            ((*self.applications).SetApplicationAutoLaunch)(c_app_key.as_ptr(), enabled)
        })
    }

    /// Look up the handle for an action set path such as `"/actions/main"`.
    pub fn get_action_set_handle(&self, path: &str) -> Result<VRActionSetHandle_t, String> {
        let c = to_cstring(path)?;
        let mut handle = 0;
        // SAFETY: Session keeps `self.input` alive; `handle` is writable.
        let rc = unsafe { ((*self.input).GetActionSetHandle)(c.as_ptr(), &mut handle) };
        if rc != 0 {
            return Err(format!("GetActionSetHandle({path}) failed ({rc})"));
        }
        Ok(handle)
    }

    /// Look up the handle for an individual action path such as `"/actions/main/in/UiClick"`.
    pub fn get_action_handle(&self, path: &str) -> Result<VRActionHandle_t, String> {
        let c = to_cstring(path)?;
        let mut handle = 0;
        // SAFETY: Session keeps `self.input` alive; `handle` is writable.
        let rc = unsafe { ((*self.input).GetActionHandle)(c.as_ptr(), &mut handle) };
        if rc != 0 {
            return Err(format!("GetActionHandle({path}) failed ({rc})"));
        }
        Ok(handle)
    }

    /// Look up the handle for an input source path such as `"/user/hand/right"`.
    pub fn get_input_source_handle(&self, path: &str) -> Result<VRInputValueHandle_t, String> {
        let c = to_cstring(path)?;
        let mut handle = 0;
        // SAFETY: Session keeps `self.input` alive; `handle` is writable.
        let rc = unsafe { ((*self.input).GetInputSourceHandle)(c.as_ptr(), &mut handle) };
        if rc != 0 {
            return Err(format!("GetInputSourceHandle({path}) failed ({rc})"));
        }
        Ok(handle)
    }

    /// Poll SteamVR Input state for `action_set` (`IVRInput::UpdateActionState`); returns `EVRInputError` (`0` = ok).
    pub fn update_action_state(&self, action_set: VRActionSetHandle_t) -> i32 {
        let mut active_set = VRActiveActionSet_t {
            ulActionSet: action_set,
            ulRestrictedToDevice: 0,
            ulSecondaryActionSet: 0,
            unPadding: 0,
            nPriority: 0,
        };
        // SAFETY: Session keeps `self.input` alive; `active_set` matches supplied size & count 1.
        unsafe {
            ((*self.input).UpdateActionState)(
                &mut active_set,
                size_of::<VRActiveActionSet_t>() as u32,
                1,
            )
        }
    }

    /// Read boolean action state for `action`, optionally restricted to a single input source (`restrict = 0` for any).
    pub fn get_digital_action_data(
        &self,
        action: VRActionHandle_t,
        restrict: VRInputValueHandle_t,
    ) -> InputDigitalActionData {
        let mut data = InputDigitalActionData_t::default();
        // SAFETY: Session keeps `self.input` alive; `data` matches supplied byte size.
        unsafe {
            let _ = ((*self.input).GetDigitalActionData)(
                action,
                &mut data,
                size_of::<InputDigitalActionData_t>() as u32,
                restrict,
            );
        }
        InputDigitalActionData {
            active: data.bActive != 0,
            state: data.bState != 0,
            changed: data.bChanged != 0,
        }
    }

    /// Read 2D analog action state (e.g. thumbstick scroll) for `action`, optionally restricted to `restrict`.
    pub fn get_analog_action_data(
        &self,
        action: VRActionHandle_t,
        restrict: VRInputValueHandle_t,
    ) -> InputAnalogActionData {
        let mut data = InputAnalogActionData_t::default();
        // SAFETY: Session keeps `self.input` alive; `data` matches supplied byte size.
        unsafe {
            let _ = ((*self.input).GetAnalogActionData)(
                action,
                &mut data,
                size_of::<InputAnalogActionData_t>() as u32,
                restrict,
            );
        }
        InputAnalogActionData {
            active: data.bActive != 0,
            x: data.x,
            y: data.y,
        }
    }

    /// Read predicted next-frame 6DoF pose for `action` in tracking universe `origin`.
    pub fn get_pose_action_data_for_next_frame(
        &self,
        action: VRActionHandle_t,
        origin: i32,
        restrict: VRInputValueHandle_t,
    ) -> InputPoseActionData {
        let mut data = InputPoseActionData_t::default();
        // SAFETY: Session keeps `self.input` alive; `data` matches supplied byte size.
        unsafe {
            let _ = ((*self.input).GetPoseActionDataForNextFrame)(
                action,
                origin,
                &mut data,
                size_of::<InputPoseActionData_t>() as u32,
                restrict,
            );
        }
        InputPoseActionData {
            active: data.bActive != 0,
            pose_valid: data.pose.bPoseIsValid != 0,
            matrix: data.pose.mDeviceToAbsoluteTracking.m,
        }
    }

    /// Open SteamVR's controller binding UI in the VR dashboard (or on desktop when `show_on_desktop` is `true`).
    pub fn open_binding_ui(
        &self,
        app_key: Option<&str>,
        action_set: VRActionSetHandle_t,
        device: VRInputValueHandle_t,
        show_on_desktop: bool,
    ) -> Result<i32, String> {
        let c_app_key = match app_key {
            Some(k) => Some(to_cstring(k)?),
            None => None,
        };
        let ptr = c_app_key
            .as_ref()
            .map_or(std::ptr::null(), |c| c.as_ptr());
        // SAFETY: Session keeps `self.input` alive; `ptr` is either null or NUL-terminated.
        Ok(unsafe { ((*self.input).OpenBindingUI)(ptr, action_set, device, show_on_desktop) })
    }

    /// Query up to 8 structured controller binding entries for `action` (`IVRInput::GetActionBindingInfo`).
    pub fn get_action_binding_info(&self, action: VRActionHandle_t) -> Option<Vec<InputBindingInfo>> {
        let mut infos = [InputBindingInfo_t::default(); 8];
        let mut returned: u32 = 0;
        // SAFETY: Session keeps `self.input` alive; `infos` and `returned` are writable for supplied sizes.
        let rc = unsafe {
            ((*self.input).GetActionBindingInfo)(
                action,
                infos.as_mut_ptr(),
                size_of::<InputBindingInfo_t>() as u32,
                infos.len() as u32,
                &mut returned,
            )
        };
        if rc != 0 {
            return None;
        }
        let count = (returned as usize).min(infos.len());
        Some(
            infos[..count]
                .iter()
                .map(|info| InputBindingInfo {
                    device_path: bytes_cstr_to_string(&info.rchDevicePathName),
                    input_path: bytes_cstr_to_string(&info.rchInputPathName),
                    slot_name: bytes_cstr_to_string(&info.rchSlotName),
                })
                .collect(),
        )
    }

    /// Query up to 8 raw input origin handles bound to `action` in `action_set` (`IVRInput::GetActionOrigins`).
    pub fn get_action_origins(
        &self,
        action_set: VRActionSetHandle_t,
        action: VRActionHandle_t,
    ) -> Option<[VRInputValueHandle_t; 8]> {
        let mut origins = [0; 8];
        // SAFETY: Session keeps `self.input` alive; `origins` holds 8 writable elements.
        let rc = unsafe {
            ((*self.input).GetActionOrigins)(
                action_set,
                action,
                origins.as_mut_ptr(),
                origins.len() as u32,
            )
        };
        (rc == 0).then_some(origins)
    }

    /// Fetch the localized SteamVR display name for `origin` filtered by `bitmask`.
    pub fn get_origin_localized_name(
        &self,
        origin: VRInputValueHandle_t,
        bitmask: i32,
    ) -> Option<String> {
        let mut buf = [0u8; 128];
        // SAFETY: Session keeps `self.input` alive; `buf` provides 128 writable bytes.
        let rc = unsafe {
            ((*self.input).GetOriginLocalizedName)(
                origin,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len() as u32,
                bitmask,
            )
        };
        (rc == 0).then(|| bytes_cstr_to_string(&buf).trim().to_owned())
    }

    /// Query the current HMD 3x4 tracking matrix in universe `origin`, returning `None` if pose is invalid.
    pub fn get_hmd_pose(&self, origin: i32) -> Option<[[f32; 4]; 3]> {
        let mut hmd_pose = TrackedDevicePose_t::default();
        // SAFETY: Session keeps `self.system` alive; `hmd_pose` is writable for count 1.
        unsafe {
            ((*self.system).GetDeviceToAbsoluteTrackingPose)(origin, 0.0, &mut hmd_pose, 1);
        }
        (hmd_pose.bPoseIsValid != 0).then_some(hmd_pose.mDeviceToAbsoluteTracking.m)
    }

    /// Drain pending OpenVR system events and return `true` (acknowledging exit) if `VREvent_Quit` arrived.
    pub fn poll_quit_event(&self) -> bool {
        let mut event = VREvent_t::default();
        let size = size_of::<VREvent_t>() as u32;
        let mut quit = false;
        // SAFETY: Session keeps `self.system` alive; `event` matches `size`.
        unsafe {
            let sys = &*self.system;
            while (sys.PollNextEvent)(&mut event, size) != 0 {
                if event.eventType == VR_EVENT_QUIT {
                    (sys.AcknowledgeQuit_Exiting)();
                    quit = true;
                }
            }
        }
        quit
    }

    /// Create a hidden OpenVR overlay with unique `key`, display `name`, and compositing `sort_order`.
    pub fn create_overlay(
        &self,
        key: &str,
        name: &str,
        sort_order: u32,
    ) -> Result<VROverlayHandle_t, String> {
        let c_key = to_cstring(key)?;
        let c_name = to_cstring(name)?;
        let mut handle: VROverlayHandle_t = 0;
        // SAFETY: Session keeps `self.overlay` alive; C strings and `handle` out-param are valid.
        let rc = unsafe {
            ((*self.overlay).CreateOverlay)(c_key.as_ptr(), c_name.as_ptr(), &mut handle)
        };
        if rc != 0 {
            return Err(format!(
                "CreateOverlay({key}) failed with EVROverlayError({rc})"
            ));
        }
        // SAFETY: `handle` was just created by `CreateOverlay`.
        unsafe {
            let _ = ((*self.overlay).SetOverlaySortOrder)(handle, sort_order);
            let _ = ((*self.overlay).HideOverlay)(handle);
        }
        Ok(handle)
    }

    /// Show an overlay (`IVROverlay::ShowOverlay`), returning raw `EVROverlayError` (`0` = ok).
    pub fn show_overlay(&self, handle: VROverlayHandle_t) -> i32 {
        // SAFETY: Session keeps `self.overlay` alive.
        unsafe { ((*self.overlay).ShowOverlay)(handle) }
    }

    /// Hide an overlay (`IVROverlay::HideOverlay`), returning raw `EVROverlayError` (`0` = ok).
    pub fn hide_overlay(&self, handle: VROverlayHandle_t) -> i32 {
        // SAFETY: Session keeps `self.overlay` alive.
        unsafe { ((*self.overlay).HideOverlay)(handle) }
    }

    /// Position `handle` relative to tracked device `device_index` (e.g. HMD `0`).
    pub fn set_overlay_transform_tracked_device_relative(
        &self,
        handle: VROverlayHandle_t,
        device_index: u32,
        matrix: &[[f32; 4]; 3],
    ) -> i32 {
        let raw = Matrix34Raw { m: *matrix };
        // SAFETY: Session keeps `self.overlay` alive; `raw` is a valid `#[repr(C)]` 3x4 matrix.
        unsafe {
            ((*self.overlay).SetOverlayTransformTrackedDeviceRelative)(handle, device_index, &raw)
        }
    }

    /// Position `handle` in absolute world tracking space `origin`.
    pub fn set_overlay_transform_absolute(
        &self,
        handle: VROverlayHandle_t,
        origin: i32,
        matrix: &[[f32; 4]; 3],
    ) -> i32 {
        let raw = Matrix34Raw { m: *matrix };
        // SAFETY: Session keeps `self.overlay` alive; `raw` is a valid `#[repr(C)]` 3x4 matrix.
        unsafe { ((*self.overlay).SetOverlayTransformAbsolute)(handle, origin, &raw) }
    }

    /// Set the physical width of `handle` in meters (height derives from texture aspect ratio).
    pub fn set_overlay_width_in_meters(&self, handle: VROverlayHandle_t, width_meters: f32) -> i32 {
        // SAFETY: Session keeps `self.overlay` alive.
        unsafe { ((*self.overlay).SetOverlayWidthInMeters)(handle, width_meters) }
    }

    /// Enable or disable an OpenVR overlay flag (such as `VR_OVERLAY_FLAG_IS_PREMULTIPLIED`).
    ///
    /// Returns the raw `EVROverlayError` code (`0` means success).
    pub fn set_overlay_flag(
        &self,
        handle: VROverlayHandle_t,
        flag: i32,
        enabled: bool,
    ) -> i32 {
        // SAFETY: Active `OpenVrSession` keeps `self.overlay` valid for `&self`, and
        // `SetOverlayFlag` takes only plain value arguments matching `IVROverlay_028`.
        unsafe { ((*self.overlay).SetOverlayFlag)(handle, flag, enabled) }
    }

    /// Set overall overlay alpha multiplier (`0.0..=1.0`).
    pub fn set_overlay_alpha(&self, handle: VROverlayHandle_t, alpha: f32) -> i32 {
        // SAFETY: Session keeps `self.overlay` alive.
        unsafe { ((*self.overlay).SetOverlayAlpha)(handle, alpha) }
    }

    /// Detach any previously submitted texture from `handle`.
    pub fn clear_overlay_texture(&self, handle: VROverlayHandle_t) -> i32 {
        // SAFETY: Session keeps `self.overlay` alive.
        unsafe { ((*self.overlay).ClearOverlayTexture)(handle) }
    }

    /// Destroy an overlay handle (`IVROverlay::DestroyOverlay`).
    pub fn destroy_overlay(&self, handle: VROverlayHandle_t) -> i32 {
        // SAFETY: Session keeps `self.overlay` alive.
        unsafe { ((*self.overlay).DestroyOverlay)(handle) }
    }

    /// Submit a one-shot CPU RGBA8 buffer via `IVROverlay::SetOverlayRaw` (used for static cursor dot).
    pub fn set_overlay_raw(
        &self,
        handle: VROverlayHandle_t,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<i32, String> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| format!("RGBA size overflow for {width}x{height}"))?;
        if width == 0 || height == 0 || rgba.len() < expected {
            return Err(format!(
                "RGBA buffer size mismatch: got {}, expected {expected}",
                rgba.len()
            ));
        }
        // SAFETY: `rgba` is verified to contain at least `width * height * 4` bytes.
        Ok(unsafe {
            ((*self.overlay).SetOverlayRaw)(
                handle,
                rgba.as_ptr().cast::<c_void>(),
                width,
                height,
                4,
            )
        })
    }

    /// Copy premultiplied RGBA8 pixels into D3D11 slot `slot_index` and submit via `SetOverlayTexture`.
    #[cfg(windows)]
    pub fn upload_overlay_texture_d3d11(
        &self,
        uploader: &mut D3d11Uploader,
        slot_index: usize,
        handle: VROverlayHandle_t,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), String> {
        let overlay_fn = self.overlay;
        uploader.upload_and_submit(slot_index, width, height, rgba, |raw_tex_ptr| {
            let tex = Texture_t {
                handle: raw_tex_ptr,
                eType: TEXTURE_TYPE_DIRECTX,
                eColorSpace: COLOR_SPACE_AUTO,
            };
            // SAFETY: Session keeps `overlay_fn` alive and `D3d11Uploader` guarantees
            // `raw_tex_ptr` points to a live `ID3D11Texture2D` during this call.
            let rc = unsafe { ((*overlay_fn).SetOverlayTexture)(handle, &tex) };
            if rc != 0 {
                return Err(format!(
                    "SetOverlayTexture failed with EVROverlayError({rc})"
                ));
            }
            Ok(())
        })
    }
}

fn bytes_cstr_to_string(buf: &[u8]) -> String {
    let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..nul_pos]).into_owned()
}

/// SAFETY: `get_iface` must be valid for an initialized OpenVR session and `name` must be NUL-terminated.
unsafe fn query_fntable<T>(
    get_iface: VrGetGenericInterfaceFn,
    name: &[u8],
) -> Result<*const T, OpenVrInitError> {
    let mut err: i32 = 0;
    // SAFETY: Caller ensures OpenVR session is active and `name` ends with `\0`.
    let ptr = unsafe { get_iface(name.as_ptr().cast::<c_char>(), &mut err) };
    if err != 0 || ptr.is_null() {
        let label = String::from_utf8_lossy(name);
        return Err(OpenVrInitError::InitFailed(format!(
            "VR_GetGenericInterface({label}) failed with EVRInitError({err})"
        )));
    }
    Ok(ptr.cast::<T>())
}

fn candidate_dll_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("openvr_api.dll"));
            paths.push(dir.join("assets").join("openvr").join("openvr_api.dll"));
        }
    }

    paths.push(PathBuf::from("assets/openvr/openvr_api.dll"));

    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let vrpath = Path::new(&local_app_data)
            .join("openvr")
            .join("openvrpaths.vrpath");
        if let Ok(raw) = std::fs::read_to_string(&vrpath) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(runtimes) = json.get("runtime").and_then(|v| v.as_array()) {
                    for rt in runtimes.iter().filter_map(|v| v.as_str()) {
                        paths.push(
                            Path::new(rt)
                                .join("bin")
                                .join("win64")
                                .join("openvr_api.dll"),
                        );
                    }
                }
            }
        }
    }

    paths.push(PathBuf::from("openvr_api.dll"));
    paths
}

fn load_openvr_dll() -> Result<Library, OpenVrInitError> {
    let mut last_err = String::new();
    for path in candidate_dll_paths() {
        // SAFETY: Loading Valve's `openvr_api.dll` from standard installation/app paths.
        match unsafe { Library::new(&path) } {
            Ok(lib) => return Ok(lib),
            Err(err) => {
                last_err = format!("{}: {err}", path.display());
            }
        }
    }
    Err(OpenVrInitError::InitFailed(format!(
        "could not load openvr_api.dll (place Valve's win64 openvr_api.dll next to vrc-app.exe or in assets/openvr/): {last_err}"
    )))
}

fn to_cstring(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|e| format!("invalid C string '{s}': {e}"))
}

/// Returns `true` if SteamVR's core server process (`vrserver.exe`) is currently running.
pub fn is_steamvr_running() -> bool {
    crate::process::is_process_running("vrserver.exe")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[cfg(any(windows, unix))]
    #[test]
    fn interface_failure_shuts_down_only_after_successful_init() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SHUTDOWNS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn init_ok(_: *mut i32, _: i32) -> u32 {
            1
        }
        unsafe extern "C" fn init_failed(err: *mut i32, _: i32) -> u32 {
            // SAFETY: Test harness passes a valid `&mut err`.
            unsafe { *err = 108 };
            0
        }
        unsafe extern "C" fn missing_interface(_: *const c_char, _: *mut i32) -> *mut c_void {
            std::ptr::null_mut()
        }
        unsafe extern "C" fn shutdown() {
            SHUTDOWNS.fetch_add(1, Ordering::SeqCst);
        }

        let start = |init: VrInitInternalFn| {
            #[cfg(windows)]
            let lib = libloading::os::windows::Library::this().unwrap();
            #[cfg(unix)]
            let lib = libloading::os::unix::Library::this();
            // SAFETY: Test stub symbols match the OpenVR ABI.
            unsafe { OpenVrApi::from_symbols(lib.into(), init, shutdown, missing_interface) }
        };
        assert!(matches!(start(init_failed), Err(OpenVrInitError::NotRunning)));
        assert_eq!(SHUTDOWNS.load(Ordering::SeqCst), 0);
        assert!(matches!(start(init_ok), Err(OpenVrInitError::InitFailed(_))));
        assert_eq!(SHUTDOWNS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn openvr_abi_struct_sizes_and_fntable_slots_match() {
        let ptr = size_of::<*const c_void>();
        assert_eq!(size_of::<InputAnalogActionData_t>(), 48);
        assert_eq!(offset_of!(VR_IVRSystem_FnTable, GetDeviceToAbsoluteTrackingPose), 12 * ptr);
        assert_eq!(offset_of!(VR_IVRSystem_FnTable, PollNextEvent), 30 * ptr);
        assert_eq!(offset_of!(VR_IVRSystem_FnTable, AcknowledgeQuit_Exiting), 47 * ptr);
        assert_eq!(offset_of!(VR_IVRApplications_FnTable, IdentifyApplication), 11 * ptr);
        assert_eq!(offset_of!(VR_IVRApplications_FnTable, SetApplicationAutoLaunch), 17 * ptr);
        assert_eq!(offset_of!(VR_IVROverlay_FnTable, CreateOverlay), ptr);
        assert_eq!(offset_of!(VR_IVROverlay_FnTable, DestroyOverlay), 3 * ptr);
        assert_eq!(offset_of!(VR_IVROverlay_FnTable, SetOverlayFlag), 11 * ptr);
        assert_eq!(offset_of!(VR_IVROverlay_FnTable, SetOverlayAlpha), 16 * ptr);
        assert_eq!(offset_of!(VR_IVROverlay_FnTable, SetOverlayTexture), 60 * ptr);
        assert_eq!(offset_of!(VR_IVROverlay_FnTable, SetOverlayRaw), 62 * ptr);
        assert_eq!(VR_OVERLAY_FLAG_IS_PREMULTIPLIED, 2_097_152);
        assert_eq!(offset_of!(VR_IVRInput_FnTable, GetActionOrigins), 22 * ptr);
        assert_eq!(offset_of!(VR_IVRInput_FnTable, GetActionBindingInfo), 25 * ptr);
        assert_eq!(offset_of!(VR_IVRInput_FnTable, OpenBindingUI), 30 * ptr);
    }
}
