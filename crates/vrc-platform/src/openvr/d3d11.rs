//! Lightweight Direct3D 11 texture uploader for OpenVR `IVROverlay::SetOverlayTexture`.
//!
//! All UI rendering remains pure-CPU via Slint `SoftwareRenderer`; this module only
//! maintains persistent `ID3D11Texture2D` surfaces and copies dirty RGBA8 buffers
//! via `UpdateSubresource` + `Flush`, avoiding SteamVR's `SetOverlayRaw` IPC leak/limit.

use std::ffi::c_void;

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

struct TextureSlot {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

/// Minimal D3D11 device/context holding persistent `ID3D11Texture2D` upload slots for OpenVR overlays.
pub struct D3d11Uploader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    slots: [Option<TextureSlot>; 3],
}

impl D3d11Uploader {
    /// Create a minimal hardware D3D11 device/context for texture upload only (no swapchain/shaders).
    pub fn new() -> Result<Self, String> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;

        // SAFETY: Output pointers and feature_levels slice are valid for the call duration.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;

        let device = device.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
        let context =
            context.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;

        Ok(Self {
            device,
            context,
            slots: [None, None, None],
        })
    }

    /// Upload CPU RGBA8 pixels into the persistent `ID3D11Texture2D` for `slot_index` (`0..3`)
    /// and invoke `submit(raw_texture_ptr)` while both old and new textures are safely alive.
    ///
    /// Self-validates dimensions, stride overflow, and slice length before any D3D11 call.
    pub(super) fn upload_and_submit<F>(
        &mut self,
        slot_index: usize,
        width: u32,
        height: u32,
        rgba: &[u8],
        submit: F,
    ) -> Result<(), String>
    where
        F: FnOnce(*mut c_void) -> Result<(), String>,
    {
        if width == 0 || height == 0 {
            return Err(format!("invalid D3D11 texture dimensions: {width}x{height}"));
        }
        let row_pitch = width
            .checked_mul(4)
            .ok_or_else(|| format!("D3D11 texture row pitch overflow for width {width}"))?;
        let expected_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| format!("D3D11 texture byte size overflow for {width}x{height}"))?;
        if rgba.len() < expected_bytes {
            return Err(format!(
                "RGBA buffer too small for {width}x{height}: got {}, expected at least {expected_bytes}",
                rgba.len()
            ));
        }

        let slot = self
            .slots
            .get_mut(slot_index)
            .ok_or_else(|| format!("invalid D3D11 texture slot index: {slot_index}"))?;

        let same_size = slot
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height);

        if same_size {
            let s = slot.as_ref().expect("checked is_some");
            // SAFETY: `rgba` has at least `row_pitch * height` bytes matching the `width x height` RGBA8 texture.
            unsafe {
                self.context.UpdateSubresource(
                    &s.texture,
                    0,
                    None,
                    rgba.as_ptr().cast::<c_void>(),
                    row_pitch,
                    0,
                );
                self.context.Flush();
            }
            submit(s.texture.as_raw())?;
            return Ok(());
        }

        // Dimensions changed (or first upload): create new texture with initial pixel data.
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: rgba.as_ptr().cast::<c_void>(),
            SysMemPitch: row_pitch,
            SysMemSlicePitch: 0,
        };

        let mut new_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `desc` and `init_data` are consistent and `rgba` contains at least `expected_bytes`.
        unsafe {
            self.device
                .CreateTexture2D(&desc, Some(&init_data), Some(&mut new_tex))
                .map_err(|e| format!("CreateTexture2D({width}x{height}) failed: {e}"))?;
            self.context.Flush();
        }
        let new_tex = new_tex.ok_or_else(|| "CreateTexture2D returned null texture".to_string())?;
        let raw_ptr = new_tex.as_raw();

        // Submit the new texture before dropping the previous slot so SteamVR never observes a released pointer.
        submit(raw_ptr)?;

        *slot = Some(TextureSlot {
            texture: new_tex,
            width,
            height,
        });
        Ok(())
    }
}
