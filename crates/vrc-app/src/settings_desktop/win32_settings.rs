//! Win32 virtual-key to Slint [`vrc_render::Key`] translation for the native Settings control window.

use vrc_platform::win32::vk;
pub use vrc_platform::win32::settings_window::{
    NativeSettingsWindow, SettingsInputEvent as InputEvent,
};

pub fn map_vk_to_slint_key(vk_code: u16, ctrl_down: bool) -> Option<vrc_render::SharedString> {
    use vrc_render::{Key, SharedString};

    let special = match vk_code {
        vk::CONTROL => Some(Key::Control),
        vk::SHIFT => Some(Key::Shift),
        vk::BACK => Some(Key::Backspace),
        vk::DELETE => Some(Key::Delete),
        vk::LEFT => Some(Key::LeftArrow),
        vk::RIGHT => Some(Key::RightArrow),
        vk::UP => Some(Key::UpArrow),
        vk::DOWN => Some(Key::DownArrow),
        vk::HOME => Some(Key::Home),
        vk::END => Some(Key::End),
        vk::RETURN => Some(Key::Return),
        vk::TAB => Some(Key::Tab),
        vk::ESCAPE => Some(Key::Escape),
        _ => None,
    };
    if let Some(k) = special {
        return Some(SharedString::from(k));
    }

    // When Ctrl is held, Windows WM_CHAR delivers ASCII control codes (0x01..0x1A) instead
    // of letters. Map Ctrl+A/C/V/X/Z/Y here so Slint TextInput shortcuts work natively.
    if ctrl_down && (b'A' as u16..=b'Z' as u16).contains(&vk_code) {
        let lower = ((vk_code as u8) + 32) as char;
        return Some(SharedString::from(lower.to_string()));
    }

    None
}
