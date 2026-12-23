//! Virtual-key mapping helpers for desktop overlay text editing.

pub use vrc_platform::win32::layered_window::OverlayTextEvent;
use vrc_platform::win32::vk;

pub fn map_vk_to_slint_key(vk_code: u16, ctrl_down: bool) -> Option<vrc_render::SharedString> {
    use vrc_render::{Key, SharedString};

    let special = match vk_code {
        vk::CONTROL => Some(Key::Control),
        vk::SHIFT => Some(Key::Shift),
        vk::BACK => Some(Key::Backspace),
        vk::DELETE => Some(Key::Delete),
        vk::RETURN => Some(Key::Return),
        vk::ESCAPE => Some(Key::Escape),
        vk::TAB => Some(Key::Tab),
        vk::LEFT => Some(Key::LeftArrow),
        vk::RIGHT => Some(Key::RightArrow),
        vk::UP => Some(Key::UpArrow),
        vk::DOWN => Some(Key::DownArrow),
        vk::HOME => Some(Key::Home),
        vk::END => Some(Key::End),
        _ => None,
    };
    if let Some(k) = special {
        return Some(SharedString::from(k));
    }
    if ctrl_down && (0x41..=0x5A).contains(&vk_code) {
        let lower = (vk_code as u8 + 32) as char;
        return Some(SharedString::from(lower.to_string()));
    }
    None
}

pub fn is_nav_or_edit_vk(vk_code: u16, ctrl_down: bool) -> bool {
    matches!(
        vk_code,
        vk::BACK
            | vk::DELETE
            | vk::LEFT
            | vk::RIGHT
            | vk::UP
            | vk::DOWN
            | vk::HOME
            | vk::END
    ) || (ctrl_down && matches!(vk_code, 0x41 | 0x43 | 0x56 | 0x58 | 0x5A | 0x59))
}
