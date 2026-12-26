//! Desktop global and contextual keyboard shortcut parsing, validation, and UI formatting.
//!
//! Global hotkeys require at least one modifier for regular keys (to avoid hijacking VRChat
//! typing or movement), while function keys (`F1`–`F12`) and navigation keys may be bound bare.
//! Contextual hotkeys (active only when editing Speak drafts in manual desktop mode) additionally
//! allow bare `Enter`, `Backspace`, and `Delete`.

use std::fmt;

/// Parsed keyboard shortcut usable with Win32 `RegisterHotKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Windows virtual-key code (e.g. `0x31` for `'1'`, `0x41` for `'A'`, `0x70` for `F1`).
    pub vk: u32,
}

impl HotkeySpec {
    /// Parse a canonical or human-typed global hotkey string such as `"Alt+1"`, `"Ctrl+Shift+S"`, `"F8"`.
    ///
    /// Returns `Ok(None)` when the input is empty or `"未设置"` / `"None"` / `"无"` (disabled).
    pub fn parse(raw: &str) -> Result<Option<Self>, String> {
        Self::parse_with_mode(raw, false)
    }

    /// Parse a contextual desktop hotkey (e.g. Send / Clear in VRChat manual mode) which also
    /// allows bare `Enter`, `Backspace`, and `Delete` in addition to all global hotkey forms.
    pub fn parse_contextual(raw: &str) -> Result<Option<Self>, String> {
        Self::parse_with_mode(raw, true)
    }

    fn parse_with_mode(raw: &str, allow_contextual_bare: bool) -> Result<Option<Self>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed == "无"
            || trimmed == "未设置"
        {
            return Ok(None);
        }

        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut win = false;
        let mut vk: Option<u32> = None;

        for part in trimmed.split('+').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let lower = part.to_ascii_lowercase();
            match lower.as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "menu" => alt = true,
                "shift" => shift = true,
                "win" | "super" | "meta" => win = true,
                _ => {
                    if vk.is_some() {
                        return Err(format!("快捷键包含多个主键: {raw}"));
                    }
                    vk = Some(parse_vk_token(part).ok_or_else(|| {
                        format!("无法识别的按键名称: {part}")
                    })?);
                }
            }
        }

        let vk = vk.ok_or_else(|| format!("快捷键缺少主键: {raw}"))?;
        let spec = Self {
            ctrl,
            alt,
            shift,
            win,
            vk,
        };
        let valid = if allow_contextual_bare {
            spec.is_valid_contextual_hotkey()
        } else {
            spec.is_valid_global_hotkey()
        };
        if !valid {
            return Err(if allow_contextual_bare {
                "普通按键必须搭配 Ctrl / Alt / Shift（或单独使用 Enter / Backspace / Delete / F1~F12）"
                    .to_string()
            } else {
                "普通按键必须搭配 Ctrl / Alt / Shift（或单独使用 F1~F12）".to_string()
            });
        }
        Ok(Some(spec))
    }

    /// Construct a `HotkeySpec` from live keyboard capture `(ctrl, alt, shift, win, vk)`.
    /// Returns `None` if `vk` is a standalone modifier or not a supported global hotkey.
    pub fn from_capture(ctrl: bool, alt: bool, shift: bool, win: bool, vk: u32) -> Option<Self> {
        Self::from_capture_with_mode(ctrl, alt, shift, win, vk, false)
    }

    /// Construct a contextual `HotkeySpec` (allowing bare `Enter`, `Backspace`, and `Delete`).
    pub fn from_capture_contextual(
        ctrl: bool,
        alt: bool,
        shift: bool,
        win: bool,
        vk: u32,
    ) -> Option<Self> {
        Self::from_capture_with_mode(ctrl, alt, shift, win, vk, true)
    }

    fn from_capture_with_mode(
        ctrl: bool,
        alt: bool,
        shift: bool,
        win: bool,
        vk: u32,
        allow_contextual_bare: bool,
    ) -> Option<Self> {
        if is_modifier_vk(vk) || vk_to_label(vk).is_none() {
            return None;
        }
        let spec = Self {
            ctrl,
            alt,
            shift,
            win,
            vk,
        };
        let valid = if allow_contextual_bare {
            spec.is_valid_contextual_hotkey()
        } else {
            spec.is_valid_global_hotkey()
        };
        if valid {
            Some(spec)
        } else {
            None
        }
    }

    /// Require at least one modifier for regular keys so global hotkeys never hijack normal typing
    /// or WASD movement in VRChat; function keys `F1..=F12` and `Pause`/`Insert`/`Home`/`End`
    /// may be bound bare.
    pub fn is_valid_global_hotkey(&self) -> bool {
        let has_mod = self.ctrl || self.alt || self.shift || self.win;
        let is_function_key = (0x70..=0x7B).contains(&self.vk); // VK_F1..=VK_F12
        let is_special_bare = matches!(self.vk, 0x13 | 0x2D | 0x24 | 0x23 | 0x21 | 0x22); // Pause, Ins, Home, End, PgUp, PgDn
        has_mod || is_function_key || is_special_bare
    }

    /// Contextual hotkeys (active only in VRChat manual mode when draft text exists) additionally
    /// allow bare `Enter`, `Backspace`, and `Delete`.
    pub fn is_valid_contextual_hotkey(&self) -> bool {
        self.is_valid_global_hotkey() || matches!(self.vk, 0x08 | 0x0D | 0x2E)
    }

    /// Format compactly for `config.json`, e.g. `"Alt+1"` or `"Ctrl+Shift+F9"`.
    pub fn to_config_string(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.win {
            parts.push("Win".to_string());
        }
        if let Some(label) = vk_to_label(self.vk) {
            parts.push(label);
        }
        parts.join("+")
    }

    /// Human-friendly spaced display label for UI badges, e.g. `"Alt + 1"`.
    pub fn to_display_string(&self) -> String {
        self.to_config_string().replace('+', " + ")
    }
}

impl fmt::Display for HotkeySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_config_string())
    }
}

/// Convert a saved config hotkey string to a pretty UI badge string (`"未设置"` when empty).
pub fn format_hotkey_display(raw: &str) -> String {
    match HotkeySpec::parse_contextual(raw) {
        Ok(Some(spec)) => spec.to_display_string(),
        Ok(None) => "未设置".to_string(),
        Err(_) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "未设置".to_string()
            } else {
                trimmed.to_string()
            }
        }
    }
}

/// Compact hint appended to Speak HUD action buttons (e.g. `Enter`, `Backspace`, `Alt+S`).
/// Returns an empty string when the hotkey is unset or invalid.
pub fn format_hotkey_button_badge(raw: &str) -> String {
    match HotkeySpec::parse_contextual(raw) {
        Ok(Some(spec)) => spec.to_config_string(),
        _ => String::new(),
    }
}

/// Returns `true` if `vk` is a Windows modifier virtual-key code (`Shift`, `Ctrl`, `Alt`, or `Win`).
pub fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5
    )
}

fn parse_vk_token(token: &str) -> Option<u32> {
    let upper = token.trim().to_ascii_uppercase();
    if upper.len() == 1 {
        let b = upper.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(b as u32);
        }
    }
    if let Some(rest) = upper.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=12).contains(&n) {
                return Some(0x6F + n); // VK_F1 = 0x70
            }
        }
    }
    if let Some(rest) = upper.strip_prefix("NUM") {
        if let Ok(n) = rest.parse::<u32>() {
            if n <= 9 {
                return Some(0x60 + n); // VK_NUMPAD0 = 0x60
            }
        }
    }
    match upper.as_str() {
        "ENTER" | "RETURN" => Some(0x0D),
        "BACKSPACE" | "BACK" | "BS" => Some(0x08),
        "SPACE" => Some(0x20),
        "TAB" => Some(0x09),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PAGEUP" | "PGUP" => Some(0x21),
        "PAGEDOWN" | "PGDN" => Some(0x22),
        "PAUSE" => Some(0x13),
        "UP" => Some(0x26),
        "DOWN" => Some(0x28),
        "LEFT" => Some(0x25),
        "RIGHT" => Some(0x27),
        "OEM3" | "`" | "~" | "GRAVE" => Some(0xC0), // VK_OEM_3
        "-" | "MINUS" => Some(0xBD),                // VK_OEM_MINUS
        "=" | "EQUAL" => Some(0xBB),                // VK_OEM_PLUS
        "[" | "LBRACKET" => Some(0xDB),
        "]" | "RBRACKET" => Some(0xDD),
        "\\" | "BACKSLASH" => Some(0xDC),
        ";" | "SEMICOLON" => Some(0xBA),
        "'" | "QUOTE" => Some(0xDE),
        "," | "COMMA" => Some(0xBC),
        "." | "PERIOD" => Some(0xBE),
        "/" | "SLASH" => Some(0xBF),
        _ => None,
    }
}

/// Convert a supported Windows virtual-key code (`vk`) into its canonical config/UI key label.
///
/// Returns `None` for unsupported or modifier-only virtual keys.
pub fn vk_to_label(vk: u32) -> Option<String> {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => Some((vk as u8 as char).to_string()),
        0x70..=0x7B => Some(format!("F{}", vk - 0x6F)),
        0x60..=0x69 => Some(format!("Num{}", vk - 0x60)),
        0x0D => Some("Enter".to_string()),
        0x08 => Some("Backspace".to_string()),
        0x20 => Some("Space".to_string()),
        0x09 => Some("Tab".to_string()),
        0x2D => Some("Insert".to_string()),
        0x2E => Some("Delete".to_string()),
        0x24 => Some("Home".to_string()),
        0x23 => Some("End".to_string()),
        0x21 => Some("PageUp".to_string()),
        0x22 => Some("PageDown".to_string()),
        0x13 => Some("Pause".to_string()),
        0x26 => Some("Up".to_string()),
        0x28 => Some("Down".to_string()),
        0x25 => Some("Left".to_string()),
        0x27 => Some("Right".to_string()),
        0xC0 => Some("`".to_string()),
        0xBD => Some("-".to_string()),
        0xBB => Some("=".to_string()),
        0xDB => Some("[".to_string()),
        0xDD => Some("]".to_string()),
        0xDC => Some("\\".to_string()),
        0xBA => Some(";".to_string()),
        0xDE => Some("'".to_string()),
        0xBC => Some(",".to_string()),
        0xBE => Some(".".to_string()),
        0xBF => Some("/".to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_common_hotkeys() {
        let s1 = HotkeySpec::parse("Alt+1").unwrap().unwrap();
        assert!(s1.alt && !s1.ctrl && !s1.shift && s1.vk == b'1' as u32);
        assert_eq!(s1.to_config_string(), "Alt+1");
        assert_eq!(s1.to_display_string(), "Alt + 1");

        let s2 = HotkeySpec::parse("ctrl + shift + f9").unwrap().unwrap();
        assert!(s2.ctrl && s2.shift && !s2.alt && s2.vk == 0x78);
        assert_eq!(s2.to_config_string(), "Ctrl+Shift+F9");

        let s3 = HotkeySpec::parse("F8").unwrap().unwrap();
        assert!(!s3.ctrl && !s3.alt && !s3.shift && s3.vk == 0x77);
        assert_eq!(s3.to_config_string(), "F8");
    }

    #[test]
    fn bare_letter_or_digit_is_rejected_for_global_hotkey() {
        assert!(HotkeySpec::parse("W").is_err());
        assert!(HotkeySpec::parse("1").is_err());
        assert!(HotkeySpec::from_capture(false, false, false, false, b'A' as u32).is_none());
        assert!(HotkeySpec::from_capture(false, true, false, false, b'A' as u32).is_some());
    }

    #[test]
    fn empty_string_disables_hotkey() {
        assert_eq!(HotkeySpec::parse("").unwrap(), None);
        assert_eq!(HotkeySpec::parse("未设置").unwrap(), None);
        assert_eq!(format_hotkey_display(""), "未设置");
        assert_eq!(format_hotkey_display("Alt+2"), "Alt + 2");
    }

    #[test]
    fn contextual_hotkeys_allow_bare_enter_and_backspace_and_format_badges() {
        assert!(HotkeySpec::parse("Enter").is_err());
        assert!(HotkeySpec::parse("Backspace").is_err());

        let enter = HotkeySpec::parse_contextual("Enter").unwrap().unwrap();
        assert_eq!(enter.vk, 0x0D);
        assert_eq!(enter.to_config_string(), "Enter");
        assert_eq!(format_hotkey_display("Enter"), "Enter");
        assert_eq!(format_hotkey_button_badge("Enter"), "Enter");

        let bs = HotkeySpec::parse_contextual("Backspace").unwrap().unwrap();
        assert_eq!(bs.vk, 0x08);
        assert_eq!(bs.to_config_string(), "Backspace");
        assert_eq!(format_hotkey_display("Backspace"), "Backspace");
        assert_eq!(format_hotkey_button_badge("Backspace"), "Backspace");

        assert_eq!(format_hotkey_button_badge("Alt+Enter"), "Alt+Enter");
        assert_eq!(format_hotkey_button_badge("F9"), "F9");
        assert_eq!(format_hotkey_button_badge(""), "");
        assert!(HotkeySpec::parse_contextual("W").is_err());
    }
}
