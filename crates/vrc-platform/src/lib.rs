//! Centralized platform FFI boundary for VRCMuteHelper.
//!
//! All `unsafe` OS, COM, D3D11, WASAPI, Win32, TSF/IMM32, and OpenVR C-ABI calls live
//! exclusively inside this crate so every other crate in the workspace can enforce
//! `#![forbid(unsafe_code)]`.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "clipboard")]
pub mod clipboard;
#[cfg(feature = "openvr")]
pub mod openvr;
#[cfg(feature = "process")]
pub mod process;
#[cfg(feature = "proxy")]
pub mod proxy;
#[cfg(all(windows, feature = "wasapi"))]
pub mod wasapi;
#[cfg(all(windows, feature = "win32-ui"))]
pub mod win32;
