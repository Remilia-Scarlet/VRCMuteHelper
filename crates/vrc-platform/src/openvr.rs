//! Safe OpenVR 2.x dynamic FFI session and Direct3D 11 texture uploader.

#[cfg(windows)]
mod d3d11;
mod ffi;

#[cfg(windows)]
pub use d3d11::D3d11Uploader;
pub use ffi::{
    is_steamvr_running, InputAnalogActionData, InputBindingInfo, InputDigitalActionData,
    InputPoseActionData, OpenVrApi, OpenVrInitError, VRActionHandle_t, VRActionSetHandle_t,
    VRInputValueHandle_t, VROverlayHandle_t, TRACKED_DEVICE_INDEX_HMD, TRACKING_UNIVERSE_STANDING,
    VR_INPUT_STRING_HAND, VR_INPUT_STRING_INPUT_SOURCE, VR_OVERLAY_FLAG_IS_PREMULTIPLIED,
};
