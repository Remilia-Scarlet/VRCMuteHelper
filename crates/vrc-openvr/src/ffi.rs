//! Minimal, strictly isolated OpenVR 2.x C-ABI (`FnTable`) dynamic bindings.
//!
//! All `unsafe` FFI calls are confined to this module. Function pointer table
//! layouts match Valve's `openvr_capi.h` (`IVRSystem_026`, `IVRApplications_008`,
//! `IVROverlay_028`, `IVRInput_011`).

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_void, CString};
use std::path::{Path, PathBuf};

use libloading::{Library, Symbol};

use crate::math::Matrix34;
use crate::OpenVrError;

pub const VR_APPLICATION_OVERLAY: i32 = 2;
pub const TRACKING_UNIVERSE_STANDING: i32 = 1;
pub const TRACKED_DEVICE_INDEX_HMD: u32 = 0;
pub const VR_EVENT_QUIT: u32 = 700;
pub const TEXTURE_TYPE_DIRECTX: i32 = 0;
pub const COLOR_SPACE_AUTO: i32 = 0;
/// `k_nActionSetOverlayGlobalPriorityMin` from `openvr_capi.h` — required for an Overlay
/// app to receive button/trigger input while a Scene app (VRChat) is running in foreground.
pub const OVERLAY_GLOBAL_PRIORITY: i32 = 16_777_216;

pub const FNTABLE_IVRSYSTEM: &[u8] = b"FnTable:IVRSystem_026\0";
pub const FNTABLE_IVRAPPLICATIONS: &[u8] = b"FnTable:IVRApplications_008\0";
pub const FNTABLE_IVROVERLAY: &[u8] = b"FnTable:IVROverlay_028\0";
/// `IVRInput_010` has a frozen 32-slot FnTable layout supported across SteamVR 1.x and 2.x.
pub const FNTABLE_IVRINPUT: &[u8] = b"FnTable:IVRInput_010\0";

pub const VR_INPUT_STRING_HAND: i32 = 1 << 0;
pub const VR_INPUT_STRING_INPUT_SOURCE: i32 = 1 << 2;

pub type VROverlayHandle_t = u64;
pub type VRActionSetHandle_t = u64;
pub type VRActionHandle_t = u64;
pub type VRInputValueHandle_t = u64;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HmdVector3_t {
    pub v: [f32; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HmdVector2_t {
    pub v: [f32; 2],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TrackedDevicePose_t {
    pub mDeviceToAbsoluteTracking: Matrix34,
    pub vVelocity: HmdVector3_t,
    pub vAngularVelocity: HmdVector3_t,
    pub eTrackingResult: i32,
    pub bPoseIsValid: bool,
    pub bDeviceIsConnected: bool,
}

impl Default for TrackedDevicePose_t {
    fn default() -> Self {
        Self {
            mDeviceToAbsoluteTracking: Matrix34 {
                m: [[0.0; 4]; 3],
            },
            vVelocity: HmdVector3_t::default(),
            vAngularVelocity: HmdVector3_t::default(),
            eTrackingResult: 0,
            bPoseIsValid: false,
            bDeviceIsConnected: false,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VROverlayIntersectionParams_t {
    pub vSource: HmdVector3_t,
    pub vDirection: HmdVector3_t,
    pub eOrigin: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Texture_t {
    pub handle: *mut c_void,
    pub eType: i32,
    pub eColorSpace: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VROverlayIntersectionResults_t {
    pub vPoint: HmdVector3_t,
    pub vNormal: HmdVector3_t,
    pub vUVs: HmdVector2_t,
    pub fDistance: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VRActiveActionSet_t {
    pub ulActionSet: VRActionSetHandle_t,
    pub ulRestrictedToDevice: VRInputValueHandle_t,
    pub ulSecondaryActionSet: VRActionSetHandle_t,
    pub unPadding: u32,
    pub nPriority: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct InputDigitalActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub bState: bool,
    pub bChanged: bool,
    pub fUpdateTime: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct InputAnalogActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub deltaX: f32,
    pub deltaY: f32,
    pub deltaZ: f32,
    pub fUpdateTime: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct InputPoseActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub pose: TrackedDevicePose_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InputBindingInfo_t {
    pub rchDevicePathName: [c_char; 128],
    pub rchInputPathName: [c_char; 128],
    pub rchModeName: [c_char; 128],
    pub rchSlotName: [c_char; 128],
    pub rchInputSourceType: [c_char; 32],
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
pub struct VREvent_t {
    pub eventType: u32,
    pub trackedDeviceIndex: u32,
    pub eventAgeSeconds: f32,
    pub data: [u64; 8],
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
pub struct VR_IVRSystem_FnTable {
    _pad0: [*const c_void; 12],
    pub GetDeviceToAbsoluteTrackingPose:
        extern "system" fn(i32, f32, *mut TrackedDevicePose_t, u32),
    _pad1: [*const c_void; 17],
    pub PollNextEvent: extern "system" fn(*mut VREvent_t, u32) -> bool,
    _pad2: [*const c_void; 16],
    pub AcknowledgeQuit_Exiting: extern "system" fn(),
}

#[repr(C)]
pub struct VR_IVRApplications_FnTable {
    pub AddApplicationManifest: extern "system" fn(*const c_char, bool) -> i32,
    // Slots 1..=10: RemoveApplicationManifest, IsApplicationInstalled, GetApplicationCount,
    // GetApplicationKeyByIndex, GetApplicationKeyByProcessId, LaunchApplication,
    // LaunchTemplateApplication, LaunchApplicationFromMimeType, LaunchDashboardOverlay,
    // CancelApplicationLaunch
    _pad_1_to_10: [*const c_void; 10],
    pub IdentifyApplication: extern "system" fn(u32, *const c_char) -> i32,
    // Slots 12..=16: GetApplicationProcessId, GetApplicationsErrorNameFromEnum,
    // GetApplicationPropertyString, GetApplicationPropertyBool, GetApplicationPropertyUint64
    _pad_12_to_16: [*const c_void; 5],
    pub SetApplicationAutoLaunch: extern "system" fn(*const c_char, bool) -> i32,
    pub GetApplicationAutoLaunch: extern "system" fn(*const c_char) -> bool,
}

#[repr(C)]
pub struct VR_IVROverlay_FnTable {
    _slot0_find_overlay: *const c_void,
    pub CreateOverlay:
        extern "system" fn(*const c_char, *const c_char, *mut VROverlayHandle_t) -> i32,
    _slot2_create_subview: *const c_void,
    pub DestroyOverlay: extern "system" fn(VROverlayHandle_t) -> i32,
    _pad_4_to_15: [*const c_void; 12],
    pub SetOverlayAlpha: extern "system" fn(VROverlayHandle_t, f32) -> i32,
    _pad_17_to_19: [*const c_void; 3],
    pub SetOverlaySortOrder: extern "system" fn(VROverlayHandle_t, u32) -> i32,
    _slot21_get_sort_order: *const c_void,
    pub SetOverlayWidthInMeters: extern "system" fn(VROverlayHandle_t, f32) -> i32,
    _pad_23_to_32: [*const c_void; 10],
    pub SetOverlayTransformAbsolute:
        extern "system" fn(VROverlayHandle_t, i32, *const Matrix34) -> i32,
    _slot34_get_abs: *const c_void,
    pub SetOverlayTransformTrackedDeviceRelative:
        extern "system" fn(VROverlayHandle_t, u32, *const Matrix34) -> i32,
    _pad_36_to_42: [*const c_void; 7],
    pub ShowOverlay: extern "system" fn(VROverlayHandle_t) -> i32,
    pub HideOverlay: extern "system" fn(VROverlayHandle_t) -> i32,
    pub IsOverlayVisible: extern "system" fn(VROverlayHandle_t) -> bool,
    _pad_46_to_52: [*const c_void; 7],
    pub ComputeOverlayIntersection: extern "system" fn(
        VROverlayHandle_t,
        *const VROverlayIntersectionParams_t,
        *mut VROverlayIntersectionResults_t,
    ) -> bool,
    _pad_54_to_59: [*const c_void; 6],
    pub SetOverlayTexture: extern "system" fn(VROverlayHandle_t, *const Texture_t) -> i32,
    pub ClearOverlayTexture: extern "system" fn(VROverlayHandle_t) -> i32,
    pub SetOverlayRaw:
        extern "system" fn(VROverlayHandle_t, *const c_void, u32, u32, u32) -> i32,
}

#[repr(C)]
pub struct VR_IVRInput_FnTable {
    pub SetActionManifestPath: extern "system" fn(*const c_char) -> i32,
    pub GetActionSetHandle: extern "system" fn(*const c_char, *mut VRActionSetHandle_t) -> i32,
    pub GetActionHandle: extern "system" fn(*const c_char, *mut VRActionHandle_t) -> i32,
    pub GetInputSourceHandle: extern "system" fn(*const c_char, *mut VRInputValueHandle_t) -> i32,
    pub UpdateActionState: extern "system" fn(*mut VRActiveActionSet_t, u32, u32) -> i32,
    pub GetDigitalActionData: extern "system" fn(
        VRActionHandle_t,
        *mut InputDigitalActionData_t,
        u32,
        VRInputValueHandle_t,
    ) -> i32,
    pub GetAnalogActionData: extern "system" fn(
        VRActionHandle_t,
        *mut InputAnalogActionData_t,
        u32,
        VRInputValueHandle_t,
    ) -> i32,
    _slot7_pose_rel: *const c_void,
    pub GetPoseActionDataForNextFrame: extern "system" fn(
        VRActionHandle_t,
        i32,
        *mut InputPoseActionData_t,
        u32,
        VRInputValueHandle_t,
    ) -> i32,
    // Slots 9..=21: GetSkeletalActionData, GetDominantHand, SetDominantHand, GetBoneCount,
    // GetBoneHierarchy, GetBoneName, GetSkeletalReferenceTransforms, GetSkeletalTrackingLevel,
    // GetSkeletalBoneData, GetSkeletalSummaryData, GetSkeletalBoneDataCompressed,
    // DecompressSkeletalBoneData, TriggerHapticVibrationAction
    _pad_9_to_21: [*const c_void; 13],
    pub GetActionOrigins: extern "system" fn(
        VRActionSetHandle_t,
        VRActionHandle_t,
        *mut VRInputValueHandle_t,
        u32,
    ) -> i32,
    pub GetOriginLocalizedName:
        extern "system" fn(VRInputValueHandle_t, *mut c_char, u32, i32) -> i32,
    _slot24_origin_device_info: *const c_void,
    pub GetActionBindingInfo: extern "system" fn(
        VRActionHandle_t,
        *mut InputBindingInfo_t,
        u32,
        u32,
        *mut u32,
    ) -> i32,
    // Slots 26..=29: ShowActionOrigins, ShowBindingsForActionSet, GetComponentStateForBinding, IsUsingLegacyInput
    _pad_26_to_29: [*const c_void; 4],
    pub OpenBindingUI:
        extern "system" fn(*const c_char, VRActionSetHandle_t, VRInputValueHandle_t, bool) -> i32,
    _slot31_get_binding_variant: *const c_void,
}

type VrInitInternalFn = unsafe extern "C" fn(*mut i32, i32) -> u32;
type VrShutdownInternalFn = unsafe extern "C" fn();
type VrGetGenericInterfaceFn = unsafe extern "C" fn(*const c_char, *mut i32) -> *mut c_void;

pub struct OpenVrApi {
    _lib: Library,
    shutdown_fn: VrShutdownInternalFn,
    pub system: *const VR_IVRSystem_FnTable,
    pub applications: *const VR_IVRApplications_FnTable,
    pub overlay: *const VR_IVROverlay_FnTable,
    pub input: *const VR_IVRInput_FnTable,
}

impl OpenVrApi {
    /// Dynamically load `openvr_api.dll` and initialize an `VRApplication_Overlay` session.
    ///
    /// Pre-checks whether SteamVR (`vrserver.exe`) is already running so calling this in
    /// VRChat Desktop Mode never causes `VR_InitInternal(VRApplication_Overlay)` to spawn SteamVR.
    pub fn init() -> Result<Self, OpenVrError> {
        if !is_steamvr_running() {
            return Err(OpenVrError::NotRunning);
        }

        let lib = load_openvr_dll()?;

        unsafe {
            let init_fn: Symbol<VrInitInternalFn> = lib
                .get(b"VR_InitInternal\0")
                .map_err(|e| OpenVrError::InitFailed(format!("missing VR_InitInternal: {e}")))?;
            let shutdown_fn: VrShutdownInternalFn = *lib
                .get::<VrShutdownInternalFn>(b"VR_ShutdownInternal\0")
                .map_err(|e| {
                    OpenVrError::InitFailed(format!("missing VR_ShutdownInternal: {e}"))
                })?;
            let get_iface: Symbol<VrGetGenericInterfaceFn> = lib
                .get(b"VR_GetGenericInterface\0")
                .map_err(|e| {
                    OpenVrError::InitFailed(format!("missing VR_GetGenericInterface: {e}"))
                })?;

            let mut err: i32 = 0;
            init_fn(&mut err, VR_APPLICATION_OVERLAY);
            if err != 0 {
                return Err(if err == 108 || err == 110 || err == 126 {
                    OpenVrError::NotRunning
                } else {
                    OpenVrError::InitFailed(format!("VR_InitInternal returned EVRInitError({err})"))
                });
            }

            let system = query_fntable::<VR_IVRSystem_FnTable>(&get_iface, FNTABLE_IVRSYSTEM)?;
            let applications =
                query_fntable::<VR_IVRApplications_FnTable>(&get_iface, FNTABLE_IVRAPPLICATIONS)?;
            let overlay = query_fntable::<VR_IVROverlay_FnTable>(&get_iface, FNTABLE_IVROVERLAY)?;
            let input = query_fntable::<VR_IVRInput_FnTable>(&get_iface, FNTABLE_IVRINPUT)?;

            Ok(Self {
                _lib: lib,
                shutdown_fn,
                system,
                applications,
                overlay,
                input,
            })
        }
    }
}

impl Drop for OpenVrApi {
    fn drop(&mut self) {
        unsafe {
            (self.shutdown_fn)();
        }
    }
}

unsafe fn query_fntable<T>(
    get_iface: &Symbol<VrGetGenericInterfaceFn>,
    name: &[u8],
) -> Result<*const T, OpenVrError> {
    let mut err: i32 = 0;
    let ptr = get_iface(name.as_ptr().cast::<c_char>(), &mut err);
    if err != 0 || ptr.is_null() {
        let label = String::from_utf8_lossy(name);
        return Err(OpenVrError::InitFailed(format!(
            "VR_GetGenericInterface({label}) failed with EVRInitError({err})"
        )));
    }
    Ok(ptr.cast::<T>())
}

/// Candidate paths for `openvr_api.dll` on Windows.
fn candidate_dll_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("openvr_api.dll"));
            paths.push(dir.join("assets").join("openvr").join("openvr_api.dll"));
        }
    }

    paths.push(PathBuf::from("assets/openvr/openvr_api.dll"));

    // Read SteamVR runtime path from %LOCALAPPDATA%\openvr\openvrpaths.vrpath if present.
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let vrpath = Path::new(&local_app_data)
            .join("openvr")
            .join("openvrpaths.vrpath");
        if let Ok(raw) = std::fs::read_to_string(&vrpath) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(runtimes) = json.get("runtime").and_then(|v| v.as_array()) {
                    for rt in runtimes.iter().filter_map(|v| v.as_str()) {
                        paths.push(Path::new(rt).join("bin").join("win64").join("openvr_api.dll"));
                    }
                }
            }
        }
    }

    paths.push(PathBuf::from("openvr_api.dll"));
    paths
}

fn load_openvr_dll() -> Result<Library, OpenVrError> {
    let mut last_err = String::new();
    for path in candidate_dll_paths() {
        match unsafe { Library::new(&path) } {
            Ok(lib) => return Ok(lib),
            Err(err) => {
                last_err = format!("{}: {err}", path.display());
            }
        }
    }
    Err(OpenVrError::InitFailed(format!(
        "could not load openvr_api.dll (place Valve's win64 openvr_api.dll next to vrc-app.exe or in assets/openvr/): {last_err}"
    )))
}

pub fn to_cstring(s: &str) -> Result<CString, OpenVrError> {
    CString::new(s).map_err(|e| OpenVrError::InitFailed(format!("invalid C string '{s}': {e}")))
}

/// Returns `true` if SteamVR's core server process (`vrserver.exe`) is currently running.
///
/// Checking this before invoking `VR_InitInternal(..., VRApplication_Overlay)` prevents OpenVR
/// from automatically launching SteamVR when the user only wants VRChat Desktop Mode.
pub fn is_steamvr_running() -> bool {
    is_process_running("vrserver.exe")
}

#[cfg(windows)]
fn is_process_running(target_exe: &str) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case(target_exe) {
                    found = true;
                    break;
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

#[cfg(not(windows))]
fn is_process_running(_target_exe: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_precheck_detects_running_and_missing_processes() {
        assert!(!is_process_running("__vrcmutehelper_nonexistent_vrserver__.exe"));
        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
                    assert!(
                        is_process_running(name),
                        "expected process snapshot to find running test binary {name}"
                    );
                }
            }
        }
    }

    #[test]
    fn openvr_analog_struct_matches_c_abi_size() {
        assert_eq!(std::mem::size_of::<InputAnalogActionData_t>(), 48);
    }
}
