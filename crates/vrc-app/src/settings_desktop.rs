use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use anyhow::Result;
use tracing::{info, warn};
use vrc_audio::{list_input_devices, list_output_devices};
use vrc_core::{
    format_cny, format_hotkey_display, format_model_price_rate, format_tokens_compact,
    is_modifier_vk, model_price_tooltip, AppConfig, AudioConfig, DesktopEditTranslateMode,
    DesktopModeConfig, HotkeySpec, HudKind, SpeakProviderConfig, TranslateCaptureMode,
    TranslateMode, TranslateProviderConfig, UsageSnapshot, UsageStats, WindowAnchorMode,
};
use vrc_openvr::SteamVrBindingSnapshot;
use vrc_render::{
    ComponentHandle, Key, ModelRc, ModelUsageRow, OffscreenSurface, SettingsWindow,
    SettingsWindowHost, SharedString, VecModel,
};

use crate::updater::{UpdateController, UpdateSnapshot, UpdateStage, CURRENT_VERSION};

const DEFAULT_SETTINGS_W: u32 = 840;
const DEFAULT_SETTINGS_H: u32 = 720;
const BAILIAN_API_KEY_URL: &str = "https://bailian.console.aliyun.com/cn-beijing/?tab=app#/api-key";

/// Actions emitted by the desktop settings window for the main VR / desktop / preview loop to apply live.
#[derive(Debug, Clone)]
pub enum SettingsAction {
    AnchorModeChanged(WindowAnchorMode),
    RecenterWorldAnchor,
    ResetPose(HudKind),
    OpenSteamVrBindings,
    ToggleSteamVrAutoLaunch,
    VrKeyboardDefaultOpenChanged(bool),
    ModelsSaved {
        speak: SpeakProviderConfig,
        translate: TranslateProviderConfig,
    },
    AudioSaved {
        audio: AudioConfig,
    },
    ResetUsage,
    SaveConfigNow,
    ToggleDesktopHud(HudKind),
    ToggleDesktopClickThrough,
    DesktopHotkeyRecordingChanged(bool),
    DesktopHotkeysChanged,
    DesktopOpacityChanged(f32),
    DesktopAlwaysOnTopChanged(bool),
    DesktopEditTranslateModeChanged(DesktopEditTranslateMode),
    ResetDesktopWindow(HudKind),
    CloseVrOverlay,
    QuitForUpdate,
}

#[cfg(windows)]
mod win32_settings {
    use std::ffi::c_void;

    use anyhow::{anyhow, Result};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, EndPaint, GetDC, ReleaseDC, SetDIBitsToDevice, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, DIB_RGB_COLORS, PAINTSTRUCT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
        VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F4, VK_HOME, VK_LEFT,
        VK_LWIN, VK_MENU, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_TAB, VK_UP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClientRect, GetSystemMetrics, GetWindowLongPtrW, IsIconic, LoadCursorW, LoadImageW,
        PeekMessageW, RegisterClassExW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow,
        TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, HICON, IDC_ARROW,
        IMAGE_ICON, LR_SHARED, MSG, PM_REMOVE, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
        SW_RESTORE, SW_SHOW, WINDOW_EX_STYLE, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
        WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
        WM_MOUSEWHEEL, WM_PAINT, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSEXW,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    const WM_MOUSELEAVE: u32 = 0x02A3;

    #[derive(Debug, Clone)]
    pub enum InputEvent {
        Resized(u32, u32),
        MouseMoved(f32, f32),
        MouseLeftDown(f32, f32),
        MouseLeftUp(f32, f32),
        MouseLeave,
        MouseWheel(f32, f32, i32),
        KeyDown {
            vk: u16,
            ctrl_down: bool,
            alt_down: bool,
            shift_down: bool,
            win_down: bool,
        },
        KeyUp { vk: u16, ctrl_down: bool },
        CharInput { ch: char, ctrl_down: bool },
        FocusChanged(bool),
    }

    pub struct NativeState {
        pub closed: bool,
        pub needs_repaint: bool,
        pub recording_hotkey: bool,
        pub events: Vec<InputEvent>,
        pub last_mouse: (f32, f32),
        tracking_leave: bool,
    }

    impl NativeState {
        fn new() -> Self {
            Self {
                closed: false,
                needs_repaint: true,
                recording_hotkey: false,
                events: Vec::with_capacity(32),
                last_mouse: (0.0, 0.0),
                tracking_leave: false,
            }
        }
    }

    pub struct NativeSettingsWindow {
        hwnd: HWND,
        state: Box<NativeState>,
        bgra_buf: Vec<u8>,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn is_vk_down(vk: i32) -> bool {
        unsafe { (GetKeyState(vk) as u16 & 0x8000) != 0 }
    }

    fn is_ctrl_down() -> bool {
        is_vk_down(VK_CONTROL.0 as i32)
    }

    fn is_alt_down() -> bool {
        is_vk_down(VK_MENU.0 as i32)
    }

    fn is_shift_down() -> bool {
        is_vk_down(VK_SHIFT.0 as i32)
    }

    fn is_win_down() -> bool {
        is_vk_down(VK_LWIN.0 as i32) || is_vk_down(VK_RWIN.0 as i32)
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut NativeState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = &mut *ptr;

        match msg {
            WM_CLOSE => {
                state.closed = true;
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                state.closed = true;
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                state.needs_repaint = true;
                LRESULT(0)
            }
            WM_SIZE => {
                let w = (lparam.0 & 0xFFFF) as u32;
                let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                if w > 0 && h > 0 {
                    state.events.push(InputEvent::Resized(w, h));
                    state.needs_repaint = true;
                }
                LRESULT(0)
            }
            WM_SETFOCUS => {
                state.events.push(InputEvent::FocusChanged(true));
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                state.events.push(InputEvent::FocusChanged(false));
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.last_mouse = (x, y);
                state.events.push(InputEvent::MouseMoved(x, y));
                if !state.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if TrackMouseEvent(&mut tme).is_ok() {
                        state.tracking_leave = true;
                    }
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                state.tracking_leave = false;
                state.events.push(InputEvent::MouseLeave);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.last_mouse = (x, y);
                let _ = SetCapture(hwnd);
                state.events.push(InputEvent::MouseLeftDown(x, y));
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.last_mouse = (x, y);
                let _ = ReleaseCapture();
                state.events.push(InputEvent::MouseLeftUp(x, y));
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                let steps = (delta / 120) as i32;
                if steps != 0 {
                    let (mx, my) = state.last_mouse;
                    state.events.push(InputEvent::MouseWheel(mx, my, steps));
                }
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                state.events.push(InputEvent::KeyDown {
                    vk,
                    ctrl_down: is_ctrl_down(),
                    alt_down: is_alt_down(),
                    shift_down: is_shift_down(),
                    win_down: is_win_down(),
                });
                LRESULT(0)
            }
            WM_SYSKEYDOWN => {
                let vk = wparam.0 as u16;
                let alt_down = is_alt_down() || ((lparam.0 & (1 << 29)) != 0);
                // Always allow Alt+F4 to close the settings window normally.
                if vk == VK_F4.0 && alt_down {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                }
                if state.recording_hotkey {
                    state.events.push(InputEvent::KeyDown {
                        vk,
                        ctrl_down: is_ctrl_down(),
                        alt_down,
                        shift_down: is_shift_down(),
                        win_down: is_win_down(),
                    });
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KEYUP | WM_SYSKEYUP => {
                let vk = wparam.0 as u16;
                state.events.push(InputEvent::KeyUp {
                    vk,
                    ctrl_down: is_ctrl_down(),
                });
                if msg == WM_SYSKEYUP && state.recording_hotkey {
                    return LRESULT(0);
                }
                if msg == WM_SYSKEYUP {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                }
                LRESULT(0)
            }
            WM_CHAR => {
                let code = wparam.0 as u32;
                if let Some(ch) = char::from_u32(code) {
                    state.events.push(InputEvent::CharInput {
                        ch,
                        ctrl_down: is_ctrl_down(),
                    });
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    impl NativeSettingsWindow {
        pub fn create(width: u32, height: u32, title: &str) -> Result<Self> {
            unsafe {
                let hmodule = GetModuleHandleW(None)?;
                let hinstance: HINSTANCE = hmodule.into();
                let class_name = to_wide("VRCMuteHelperDesktopSettingsClass");
                let title_w = to_wide(title);

                let icon_res = PCWSTR(1usize as *const u16);
                let hicon_big = LoadImageW(
                    Some(hinstance),
                    icon_res,
                    IMAGE_ICON,
                    GetSystemMetrics(SM_CXICON),
                    GetSystemMetrics(SM_CYICON),
                    LR_SHARED,
                )
                .map(|h| HICON(h.0))
                .unwrap_or_default();
                let hicon_small = LoadImageW(
                    Some(hinstance),
                    icon_res,
                    IMAGE_ICON,
                    GetSystemMetrics(SM_CXSMICON),
                    GetSystemMetrics(SM_CYSMICON),
                    LR_SHARED,
                )
                .map(|h| HICON(h.0))
                .unwrap_or(hicon_big);

                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance,
                    hIcon: hicon_big,
                    hIconSm: hicon_small,
                    hCursor: LoadCursorW(None, IDC_ARROW)?,
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassExW(&wc);

                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                };
                let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
                let _ = AdjustWindowRectEx(&mut rect, style, false, WINDOW_EX_STYLE(0));
                let win_w = rect.right - rect.left;
                let win_h = rect.bottom - rect.top;

                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    style,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    win_w,
                    win_h,
                    None,
                    None,
                    Some(hinstance),
                    None,
                )?;
                if hwnd.0.is_null() {
                    return Err(anyhow!("CreateWindowExW returned null HWND for settings window"));
                }

                let mut state = Box::new(NativeState::new());
                let state_ptr = (&mut *state) as *mut NativeState;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                let _ = ShowWindow(hwnd, SW_SHOW);

                Ok(Self {
                    hwnd,
                    state,
                    bgra_buf: Vec::new(),
                })
            }
        }

        pub fn client_size(&self) -> (u32, u32) {
            unsafe {
                let mut rc = RECT::default();
                let _ = GetClientRect(self.hwnd, &mut rc);
                (
                    (rc.right - rc.left).max(1) as u32,
                    (rc.bottom - rc.top).max(1) as u32,
                )
            }
        }

        pub fn pump_events(&mut self) {
            unsafe {
                let mut msg = MSG::default();
                for _ in 0..256 {
                    if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }

        pub fn is_closed(&self) -> bool {
            self.state.closed
        }

        pub fn set_recording_hotkey(&mut self, recording: bool) {
            self.state.recording_hotkey = recording;
        }

        pub fn bring_to_front(&self) {
            if self.state.closed {
                return;
            }
            unsafe {
                if IsIconic(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                } else {
                    let _ = ShowWindow(self.hwnd, SW_SHOW);
                }
                let _ = SetForegroundWindow(self.hwnd);
            }
        }

        pub fn take_needs_repaint(&mut self) -> bool {
            let v = self.state.needs_repaint;
            self.state.needs_repaint = false;
            v
        }

        pub fn drain_events(&mut self) -> Vec<InputEvent> {
            std::mem::take(&mut self.state.events)
        }

        pub fn present_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
            let expected = (width as usize) * (height as usize) * 4;
            if width == 0 || height == 0 || rgba.len() < expected || self.state.closed {
                return;
            }
            if self.bgra_buf.len() != expected {
                self.bgra_buf.resize(expected, 255);
            }
            // Convert premultiplied RGBA8 to opaque BGRA8 for GDI SetDIBitsToDevice.
            for (src, dst) in rgba[..expected]
                .chunks_exact(4)
                .zip(self.bgra_buf.chunks_exact_mut(4))
            {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }

            unsafe {
                let hdc = GetDC(Some(self.hwnd));
                if hdc.0.is_null() {
                    return;
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width as i32,
                        biHeight: -(height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let _ = SetDIBitsToDevice(
                    hdc,
                    0,
                    0,
                    width,
                    height,
                    0,
                    0,
                    0,
                    height,
                    self.bgra_buf.as_ptr() as *const c_void,
                    &bmi,
                    DIB_RGB_COLORS,
                );
                let _ = ReleaseDC(Some(self.hwnd), hdc);
            }
        }
    }

    impl Drop for NativeSettingsWindow {
        fn drop(&mut self) {
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                if !self.state.closed {
                    let _ = DestroyWindow(self.hwnd);
                }
            }
        }
    }

    pub fn map_vk_to_slint_key(vk: u16, ctrl_down: bool) -> Option<vrc_render::SharedString> {
        use vrc_render::{Key, SharedString};

        let special = match vk {
            x if x == VK_CONTROL.0 => Some(Key::Control),
            x if x == VK_SHIFT.0 => Some(Key::Shift),
            x if x == VK_BACK.0 => Some(Key::Backspace),
            x if x == VK_DELETE.0 => Some(Key::Delete),
            x if x == VK_LEFT.0 => Some(Key::LeftArrow),
            x if x == VK_RIGHT.0 => Some(Key::RightArrow),
            x if x == VK_UP.0 => Some(Key::UpArrow),
            x if x == VK_DOWN.0 => Some(Key::DownArrow),
            x if x == VK_HOME.0 => Some(Key::Home),
            x if x == VK_END.0 => Some(Key::End),
            x if x == VK_RETURN.0 => Some(Key::Return),
            x if x == VK_TAB.0 => Some(Key::Tab),
            x if x == VK_ESCAPE.0 => Some(Key::Escape),
            _ => None,
        };
        if let Some(k) = special {
            return Some(SharedString::from(k));
        }

        // When Ctrl is held, Windows WM_CHAR delivers ASCII control codes (0x01..0x1A) instead
        // of letters. Map Ctrl+A/C/V/X/Z/Y here so Slint TextInput shortcuts work natively.
        if ctrl_down && (b'A' as u16..=b'Z' as u16).contains(&vk) {
            let lower = ((vk as u8) + 32) as char;
            return Some(SharedString::from(lower.to_string()));
        }

        None
    }
}

fn hud_from_index(idx: i32) -> HudKind {
    if idx == 1 {
        HudKind::Translate
    } else {
        HudKind::Speak
    }
}

fn anchor_mode_from_index(idx: i32) -> WindowAnchorMode {
    if idx == 0 {
        WindowAnchorMode::World
    } else {
        WindowAnchorMode::Hmd
    }
}

fn anchor_mode_to_index(mode: WindowAnchorMode) -> i32 {
    match mode {
        WindowAnchorMode::World => 0,
        WindowAnchorMode::Hmd => 1,
    }
}

fn populate_general_ui(ui: &SettingsWindow, cfg: &AppConfig) {
    ui.set_anchor_mode(anchor_mode_to_index(cfg.windows.anchor_mode));
    ui.set_vr_keyboard_default_open(cfg.windows.vr_keyboard_default_open);
}

fn populate_desktop_ui(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    speak_visible: bool,
    translate_visible: bool,
) {
    ui.set_desktop_speak_visible(speak_visible);
    ui.set_desktop_translate_visible(translate_visible);

    let s_lock = cfg.desktop.speak.locked;
    let t_lock = cfg.desktop.translate.locked;
    let any_locked = s_lock || t_lock;
    ui.set_desktop_click_through_locked(any_locked);
    let lock_text = match (s_lock, t_lock) {
        (true, true) => "全部已锁定（鼠标完全穿透，不影响 VRChat 视角）",
        (true, false) => "仅语音转文字窗口已锁定穿透 · 翻译窗口可拖拽",
        (false, true) => "仅翻译窗口已锁定穿透 · 语音转文字窗口可拖拽",
        (false, false) => "未锁定（可拖动标题栏/右键移动、拖边缘缩放及点击按钮）",
    };
    ui.set_desktop_lock_status_text(lock_text.into());

    ui.set_desktop_hotkey_speak(format_hotkey_display(&cfg.desktop.hotkey_toggle_speak).into());
    ui.set_desktop_hotkey_translate(
        format_hotkey_display(&cfg.desktop.hotkey_toggle_translate).into(),
    );
    ui.set_desktop_hotkey_click_through(
        format_hotkey_display(&cfg.desktop.hotkey_toggle_click_through).into(),
    );
    ui.set_desktop_hotkey_send_chatbox(
        format_hotkey_display(&cfg.desktop.hotkey_send_chatbox).into(),
    );
    ui.set_desktop_hotkey_clear_draft(
        format_hotkey_display(&cfg.desktop.hotkey_clear_draft).into(),
    );

    let opacity = cfg.desktop.opacity.clamp(0.30, 1.0);
    ui.set_desktop_opacity(opacity);
    ui.set_desktop_opacity_text(format!("{}%", (opacity * 100.0).round() as i32).into());
    ui.set_desktop_always_on_top(cfg.desktop.always_on_top);
    ui.set_desktop_edit_translate_mode(match cfg.desktop.edit_translate_mode {
        DesktopEditTranslateMode::AutoDebounce => 0,
        DesktopEditTranslateMode::OnSendOnly => 1,
    });
}

fn hotkey_slot_label(slot: i32) -> &'static str {
    match slot {
        0 => "开关语音转文字窗口",
        1 => "开关翻译窗口",
        2 => "切换鼠标穿透",
        3 => "发送到 Chatbox",
        4 => "清空",
        _ => "快捷键",
    }
}

fn is_contextual_hotkey_slot(slot: i32) -> bool {
    matches!(slot, 3 | 4)
}

fn set_desktop_hotkey_slot(cfg: &mut DesktopModeConfig, slot: i32, value: String) -> Option<&'static str> {
    // Clear duplicate binding on any other slot so two actions never fight over the same hotkey.
    let mut cleared_other = None;
    if !value.is_empty() {
        if slot != 0 && cfg.hotkey_toggle_speak.eq_ignore_ascii_case(&value) {
            cfg.hotkey_toggle_speak.clear();
            cleared_other = Some(hotkey_slot_label(0));
        }
        if slot != 1 && cfg.hotkey_toggle_translate.eq_ignore_ascii_case(&value) {
            cfg.hotkey_toggle_translate.clear();
            cleared_other = Some(hotkey_slot_label(1));
        }
        if slot != 2 && cfg.hotkey_toggle_click_through.eq_ignore_ascii_case(&value) {
            cfg.hotkey_toggle_click_through.clear();
            cleared_other = Some(hotkey_slot_label(2));
        }
        if slot != 3 && cfg.hotkey_send_chatbox.eq_ignore_ascii_case(&value) {
            cfg.hotkey_send_chatbox.clear();
            cleared_other = Some(hotkey_slot_label(3));
        }
        if slot != 4 && cfg.hotkey_clear_draft.eq_ignore_ascii_case(&value) {
            cfg.hotkey_clear_draft.clear();
            cleared_other = Some(hotkey_slot_label(4));
        }
    }
    match slot {
        0 => cfg.hotkey_toggle_speak = value,
        1 => cfg.hotkey_toggle_translate = value,
        2 => cfg.hotkey_toggle_click_through = value,
        3 => cfg.hotkey_send_chatbox = value,
        4 => cfg.hotkey_clear_draft = value,
        _ => {}
    }
    cleared_other
}

fn populate_models_ui(ui: &SettingsWindow, cfg: &AppConfig) {
    let unified_key = if !cfg.speak_provider.api_key.trim().is_empty() {
        cfg.speak_provider.api_key.trim()
    } else {
        cfg.translate_provider.api_key.trim()
    };
    ui.set_bailian_api_key(unified_key.into());

    ui.set_speak_backend(0);
    let model = match cfg.speak_provider.model.trim() {
        "qwen-audio-3.1-asr-flash-streaming" | "qwen-audio-3.1-asr-flash-message" => {
            cfg.speak_provider.model.trim()
        }
        _ => "qwen-audio-3.1-asr-flash-streaming",
    };
    ui.set_speak_model(model.into());

    let speak_mt_model = match cfg.speak_provider.translate_model.trim() {
        "qwen-mt-flash" | "qwen-mt-lite" | "deepseek-v4.1-flash" | "qwen3.8-flash" => {
            cfg.speak_provider.translate_model.trim()
        }
        _ => "deepseek-v4.1-flash",
    };
    ui.set_speak_translate_model(speak_mt_model.into());

    let tr_mode_idx = match cfg.translate_provider.mode {
        TranslateMode::LiveTranslate => 0,
        TranslateMode::CascadeAsrMt => 1,
    };
    ui.set_translate_mode(tr_mode_idx);
    ui.set_translate_model("qwen3.8-livetranslate-flash-realtime".into());

    let mt_model = match cfg.translate_provider.cascade_translate_model.trim() {
        "qwen-mt-flash" | "qwen-mt-lite" | "deepseek-v4.1-flash" | "qwen3.8-flash" => {
            cfg.translate_provider.cascade_translate_model.trim()
        }
        _ => "deepseek-v4.1-flash",
    };
    ui.set_translate_cascade_mt_model(mt_model.into());
}

fn populate_audio_ui(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    mic_device_values: &Rc<RefCell<Vec<String>>>,
    output_device_values: &Rc<RefCell<Vec<String>>>,
) {
    let mut labels: Vec<SharedString> = vec!["系统默认麦克风 (default)".into()];
    let mut values: Vec<String> = vec!["default".to_string()];
    for dev in list_input_devices() {
        labels.push(dev.clone().into());
        values.push(dev);
    }

    let cur = cfg.audio.microphone_device.trim();
    let selected_idx = if cur.is_empty() || cur.eq_ignore_ascii_case("default") {
        0
    } else {
        let lower = cur.to_lowercase();
        values
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, name)| name.to_lowercase().contains(&lower))
            .map(|(i, _)| i)
            .unwrap_or(0)
    };

    *mic_device_values.borrow_mut() = values;
    ui.set_mic_devices(ModelRc::from(Rc::new(VecModel::from(labels))));
    ui.set_selected_mic_index(selected_idx as i32);

    populate_output_devices_ui(ui, cfg, output_device_values);
    ui.set_translate_capture_mode(match cfg.audio.translate_capture_mode {
        TranslateCaptureMode::ProcessLoopback => 0,
        TranslateCaptureMode::PlaybackDevice => 1,
    });
    ui.set_target_process_name(cfg.audio.target_process_name.clone().into());

    sync_vad_sliders_ui(ui, &cfg.audio);
}

fn populate_output_devices_ui(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    output_device_values: &Rc<RefCell<Vec<String>>>,
) {
    let mut labels: Vec<SharedString> = vec!["系统默认播放设备 (default)".into()];
    let mut values: Vec<String> = vec!["default".to_string()];
    for dev in list_output_devices() {
        labels.push(dev.clone().into());
        values.push(dev);
    }

    let cur = cfg.audio.fallback_playback_device.trim();
    let selected_idx = if cur.is_empty() || cur.eq_ignore_ascii_case("default") {
        0
    } else {
        let lower = cur.to_lowercase();
        values
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, name)| name.to_lowercase().contains(&lower))
            .map(|(i, _)| i)
            .unwrap_or(0)
    };

    *output_device_values.borrow_mut() = values;
    ui.set_output_devices(ModelRc::from(Rc::new(VecModel::from(labels))));
    ui.set_selected_output_index(selected_idx as i32);
}

fn sync_vad_sliders_ui(ui: &SettingsWindow, audio: &AudioConfig) {
    ui.set_local_vad_enabled(audio.local_vad_enabled);
    ui.set_vad_sensitivity(audio.vad_sensitivity);
    ui.set_vad_hangover_ms(audio.vad_silence_threshold_ms as f32);
    ui.set_vad_preroll_ms(audio.pre_roll_ms as f32);

    ui.set_vad_sensitivity_text(format!("{:.2}", audio.vad_sensitivity).into());
    ui.set_vad_hangover_text(format!("{} ms", audio.vad_silence_threshold_ms).into());
    ui.set_vad_preroll_text(format!("{} ms", audio.pre_roll_ms).into());
}

fn populate_usage_details_ui(ui: &SettingsWindow, snap: &UsageSnapshot, scope: i32) {
    let map = match scope {
        0 => &snap.session_by_model,
        1 => &snap.stats.today_by_model,
        2 => &snap.stats.month_by_model,
        _ => &snap.stats.total_by_model,
    };
    let entries = UsageSnapshot::sorted_nonzero_models(map);
    let mut sum_tokens: u64 = 0;
    let mut sum_cost: f64 = 0.0;
    let rows: Vec<ModelUsageRow> = entries
        .into_iter()
        .map(|(model, entry)| {
            let total = entry.total_tokens();
            sum_tokens = sum_tokens.saturating_add(total);
            sum_cost += entry.cost_cny;
            ModelUsageRow {
                price_text: format_model_price_rate(&model).into(),
                price_tip: model_price_tooltip(&model).into(),
                model: model.into(),
                input_text: format_tokens_compact(entry.input_tokens).into(),
                output_text: format_tokens_compact(entry.output_tokens).into(),
                total_text: format_tokens_compact(total).into(),
                cost_text: format_cny(entry.cost_cny).into(),
            }
        })
        .collect();
    let count = rows.len();
    ui.set_usage_detail_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
    ui.set_usage_detail_summary(
        format!(
            "共 {} 个模型 · {} · {}",
            count,
            format_tokens_compact(sum_tokens),
            format_cny(sum_cost)
        )
        .into(),
    );
}

fn populate_usage_ui(ui: &SettingsWindow, snap: &UsageSnapshot) {
    let stats = &snap.stats;
    ui.set_usage_session_text(
        format!(
            "{} ({})",
            format_tokens_compact(snap.session_tokens),
            format_cny(snap.session_cost_cny)
        )
        .into(),
    );
    ui.set_usage_today_text(
        format!(
            "{} ({})",
            format_tokens_compact(stats.today_total_tokens()),
            format_cny(stats.today_cost_cny)
        )
        .into(),
    );
    ui.set_usage_month_text(
        format!(
            "{} ({})",
            format_tokens_compact(stats.month_total_tokens()),
            format_cny(stats.month_cost_cny)
        )
        .into(),
    );
    let scope = ui.get_usage_details_scope();
    populate_usage_details_ui(ui, snap, scope);
}

fn apply_update_snapshot_to_ui(ui: &SettingsWindow, snap: &UpdateSnapshot) {
    ui.set_update_available(snap.has_new_version());
    ui.set_update_ready(snap.stage == UpdateStage::Ready);
    ui.set_update_failed(snap.stage == UpdateStage::Failed);
    ui.set_update_current_version(snap.current_version.as_str().into());
    ui.set_update_latest_version(snap.latest_version.as_deref().unwrap_or("").into());
    ui.set_update_progress(snap.progress_ratio());
    ui.set_update_status_text(snap.progress_text().into());
    ui.set_update_release_notes(snap.release_notes.as_str().into());
    ui.set_update_badge_text("有新版本".into());
}

/// Non-VR desktop control window hosting `SettingsWindow` on the same Slint software renderer.
#[cfg(windows)]
pub struct DesktopSettingsHost {
    window: win32_settings::NativeSettingsWindow,
    host: SettingsWindowHost,
    actions: Rc<RefCell<Vec<SettingsAction>>>,
    config: Rc<RefCell<AppConfig>>,
    speak_visible: Rc<RefCell<bool>>,
    translate_visible: Rc<RefCell<bool>>,
    recording_slot: Rc<RefCell<Option<i32>>>,
    drag_surface_pressed: Rc<Cell<bool>>,
    vr_frame_dirty: bool,
    last_usage: Rc<RefCell<UsageSnapshot>>,
    updater: Rc<UpdateController>,
    last_update_ui: (UpdateStage, u64, Option<u64>),
}

#[cfg(windows)]
impl DesktopSettingsHost {
    pub fn open(
        config: Rc<RefCell<AppConfig>>,
        config_path: &Path,
        speak_visible: Rc<RefCell<bool>>,
        translate_visible: Rc<RefCell<bool>>,
    ) -> Result<Self> {
        let window_title = format!("VRCMuteHelper 控制台 v{}", CURRENT_VERSION);
        let window = win32_settings::NativeSettingsWindow::create(
            DEFAULT_SETTINGS_W,
            DEFAULT_SETTINGS_H,
            &window_title,
        )?;
        let (init_w, init_h) = window.client_size();
        let host = SettingsWindowHost::new(init_w, init_h)?;
        let actions: Rc<RefCell<Vec<SettingsAction>>> = Rc::new(RefCell::new(Vec::new()));
        let recording_slot: Rc<RefCell<Option<i32>>> = Rc::new(RefCell::new(None));
        let mic_device_values: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let output_device_values: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        host.ui
            .set_config_path(config_path.display().to_string().into());
        let last_usage = Rc::new(RefCell::new(UsageSnapshot {
            session_tokens: 0,
            session_cost_cny: 0.0,
            session_by_model: std::collections::BTreeMap::new(),
            stats: UsageStats::load_or_default(&UsageStats::path_beside_config(config_path)),
        }));
        populate_usage_ui(&host.ui, &last_usage.borrow());
        {
            let cfg = config.borrow();
            populate_models_ui(&host.ui, &cfg);
            populate_audio_ui(&host.ui, &cfg, &mic_device_values, &output_device_values);
            populate_general_ui(&host.ui, &cfg);
            populate_desktop_ui(
                &host.ui,
                &cfg,
                *speak_visible.borrow(),
                *translate_visible.borrow(),
            );
        }

        // Callback: Save model keys & provider settings (Speak + Translate Plan A/B)
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let acts = Rc::clone(&actions);
            host.ui.on_save_models_clicked(move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let (speak_cfg, translate_cfg) = {
                    let mut cfg = cfg_rc.borrow_mut();
                    if cfg.speak_provider.base_url.trim().is_empty() {
                        cfg.speak_provider.base_url =
                            SpeakProviderConfig::default().base_url;
                    }
                    if cfg.speak_provider.translate_base_url.trim().is_empty() {
                        cfg.speak_provider.translate_base_url =
                            SpeakProviderConfig::default().translate_base_url;
                    }
                    let unified_key = ui.get_bailian_api_key().trim().to_string();
                    cfg.speak_provider.api_key = unified_key;
                    cfg.speak_provider.model = ui.get_speak_model().trim().to_string();
                    cfg.speak_provider.translate_model =
                        ui.get_speak_translate_model().trim().to_string();

                    if cfg.translate_provider.base_url.trim().is_empty() {
                        cfg.translate_provider.base_url =
                            TranslateProviderConfig::default().base_url;
                    }
                    if cfg.translate_provider.cascade_asr_base_url.trim().is_empty() {
                        cfg.translate_provider.cascade_asr_base_url =
                            TranslateProviderConfig::default().cascade_asr_base_url;
                    }
                    if cfg
                        .translate_provider
                        .cascade_translate_base_url
                        .trim()
                        .is_empty()
                    {
                        cfg.translate_provider.cascade_translate_base_url =
                            TranslateProviderConfig::default().cascade_translate_base_url;
                    }
                    cfg.translate_provider.mode = if ui.get_translate_mode() == 1 {
                        TranslateMode::CascadeAsrMt
                    } else {
                        TranslateMode::LiveTranslate
                    };
                    // Unified Bailian API key lives in `speak_provider.api_key`; clear any legacy
                    // separate translate key so `resolve_api_key` always inherits the unified key.
                    cfg.translate_provider.api_key.clear();
                    cfg.translate_provider.model =
                        "qwen3.8-livetranslate-flash-realtime".to_string();
                    cfg.translate_provider.cascade_translate_model =
                        ui.get_translate_cascade_mt_model().trim().to_string();
                    cfg.translate_provider.target_language = "zh".to_string();
                    cfg.translate_provider.enable_speaker_diarization = true;
                    cfg.translate_provider.show_original_text = true;
                    cfg.translate_provider.skip_chinese_translation = true;

                    (cfg.speak_provider.clone(), cfg.translate_provider.clone())
                };
                acts.borrow_mut().push(SettingsAction::ModelsSaved {
                    speak: speak_cfg,
                    translate: translate_cfg,
                });
            });
        }

        // Callback: Open Aliyun Bailian API Key console page in system default browser
        {
            let ui_weak = host.ui.as_weak();
            host.ui.on_open_bailian_console(move || {
                match std::process::Command::new("rundll32.exe")
                    .args(["url.dll,FileProtocolHandler", BAILIAN_API_KEY_URL])
                    .spawn()
                {
                    Ok(_) => {
                        info!(url = BAILIAN_API_KEY_URL, "Opened Aliyun Bailian API Key page in browser");
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_status_banner("已在默认浏览器打开阿里云百炼 API-KEY 页面".into());
                            ui.set_status_banner_level(1);
                        }
                    }
                    Err(err) => {
                        warn!(%err, "Failed to open Aliyun Bailian URL in browser");
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_status_banner(format!("打开浏览器失败: {err}").into());
                            ui.set_status_banner_level(3);
                        }
                    }
                }
            });
        }

        // Callback: Reset local usage stats
        {
            let acts = Rc::clone(&actions);
            host.ui.on_reset_usage_clicked(move || {
                acts.borrow_mut().push(SettingsAction::ResetUsage);
            });
        }

        // Callback: Switch scope tab or open token usage details modal
        {
            let ui_weak = host.ui.as_weak();
            let usage_rc = Rc::clone(&last_usage);
            host.ui.on_usage_details_scope_changed(move |scope| {
                if let Some(ui) = ui_weak.upgrade() {
                    populate_usage_details_ui(&ui, &usage_rc.borrow(), scope);
                }
            });
        }

        // Callback: Refresh microphone device list
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let mic_vals = Rc::clone(&mic_device_values);
            let out_vals = Rc::clone(&output_device_values);
            host.ui.on_refresh_mic_devices(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    populate_audio_ui(&ui, &cfg_rc.borrow(), &mic_vals, &out_vals);
                    ui.set_status_banner("已刷新本机音频设备列表".into());
                    ui.set_status_banner_level(0);
                }
            });
        }

        // Callback: Refresh playback output device list
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let out_vals = Rc::clone(&output_device_values);
            host.ui.on_refresh_output_devices(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    populate_output_devices_ui(&ui, &cfg_rc.borrow(), &out_vals);
                    ui.set_status_banner("已刷新本机播放设备列表".into());
                    ui.set_status_banner_level(0);
                }
            });
        }

        // Callback: Select playback output device for loopback
        {
            let cfg_rc = Rc::clone(&config);
            let out_vals = Rc::clone(&output_device_values);
            let ui_weak = host.ui.as_weak();
            host.ui.on_select_output_device(move |idx| {
                let vals = out_vals.borrow();
                if let Some(name) = vals.get(idx as usize) {
                    cfg_rc.borrow_mut().audio.fallback_playback_device = name.clone();
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(
                            format!("已选择环回播放设备: {name}（点击「保存并切换音频」生效）")
                                .into(),
                        );
                        ui.set_status_banner_level(0);
                    }
                }
            });
        }

        // Callback: Select microphone device from list
        {
            let cfg_rc = Rc::clone(&config);
            let mic_vals = Rc::clone(&mic_device_values);
            let ui_weak = host.ui.as_weak();
            host.ui.on_select_mic_device(move |idx| {
                let vals = mic_vals.borrow();
                if let Some(name) = vals.get(idx as usize) {
                    cfg_rc.borrow_mut().audio.microphone_device = name.clone();
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(
                            format!("已选择麦克风: {name}（点击「保存并切换音频」立即生效）").into(),
                        );
                        ui.set_status_banner_level(0);
                    }
                }
            });
        }

        // Callback: Toggle local earshot VAD on/off
        {
            let cfg_rc = Rc::clone(&config);
            let ui_weak = host.ui.as_weak();
            host.ui.on_toggle_local_vad(move || {
                let next = {
                    let mut cfg = cfg_rc.borrow_mut();
                    cfg.audio.local_vad_enabled = !cfg.audio.local_vad_enabled;
                    cfg.audio.local_vad_enabled
                };
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_local_vad_enabled(next);
                }
            });
        }

        // Callback: Adjust VAD sensitivity / hangover / pre-roll sliders
        {
            let cfg_rc = Rc::clone(&config);
            let ui_weak = host.ui.as_weak();
            host.ui.on_audio_field_changed(move |field, value| {
                let audio_snap = {
                    let mut cfg = cfg_rc.borrow_mut();
                    match field.as_str() {
                        "sensitivity" => {
                            cfg.audio.vad_sensitivity = (value * 20.0).round() / 20.0;
                            cfg.audio.vad_sensitivity = cfg.audio.vad_sensitivity.clamp(0.15, 0.85);
                        }
                        "hangover" => {
                            let ms = ((value / 50.0).round() * 50.0).clamp(300.0, 1500.0) as u64;
                            cfg.audio.vad_silence_threshold_ms = ms;
                        }
                        "preroll" => {
                            let ms = ((value / 25.0).round() * 25.0).clamp(100.0, 500.0) as u64;
                            cfg.audio.pre_roll_ms = ms;
                        }
                        _ => {}
                    }
                    cfg.audio.clone()
                };
                if let Some(ui) = ui_weak.upgrade() {
                    sync_vad_sliders_ui(&ui, &audio_snap);
                }
            });
        }

        // Callback: Save audio & VAD config and hot-reload mic + loopback capture
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let acts = Rc::clone(&actions);
            host.ui.on_save_audio_clicked(move || {
                let audio = {
                    let mut cfg = cfg_rc.borrow_mut();
                    if let Some(ui) = ui_weak.upgrade() {
                        cfg.audio.translate_capture_mode = if ui.get_translate_capture_mode() == 1 {
                            TranslateCaptureMode::PlaybackDevice
                        } else {
                            TranslateCaptureMode::ProcessLoopback
                        };
                        let proc_name = ui.get_target_process_name().trim().to_string();
                        cfg.audio.target_process_name = if proc_name.is_empty() {
                            "VRChat.exe".to_string()
                        } else {
                            proc_name
                        };
                    }
                    cfg.audio.clone()
                };
                acts.borrow_mut().push(SettingsAction::AudioSaved { audio });
            });
        }

        // Callback: Switch anchor mode ("相对VRC世界固定" vs "相对头显画面固定")
        {
            let cfg_rc = Rc::clone(&config);
            let acts = Rc::clone(&actions);
            host.ui.on_anchor_mode_changed(move |idx| {
                let mode = anchor_mode_from_index(idx);
                cfg_rc.borrow_mut().windows.anchor_mode = mode;
                acts.borrow_mut()
                    .push(SettingsAction::AnchorModeChanged(mode));
            });
        }

        // Callback: Recenter world-fixed HUDs to current HMD camera pose
        {
            let acts = Rc::clone(&actions);
            host.ui.on_recenter_world_anchor(move || {
                acts.borrow_mut().push(SettingsAction::RecenterWorldAnchor);
            });
        }

        // Callback: Reset specific window pose (0=Speak, 1=Translate)
        {
            let acts = Rc::clone(&actions);
            host.ui.on_reset_hud_pose(move |idx| {
                let hud = hud_from_index(idx);
                acts.borrow_mut().push(SettingsAction::ResetPose(hud));
            });
        }

        // Callback: Open SteamVR controller binding UI
        {
            let acts = Rc::clone(&actions);
            host.ui.on_open_steamvr_bindings(move || {
                acts.borrow_mut().push(SettingsAction::OpenSteamVrBindings);
            });
        }

        // Callback: Toggle SteamVR auto-launch overlay setting
        {
            let acts = Rc::clone(&actions);
            host.ui.on_toggle_steamvr_auto_launch(move || {
                acts.borrow_mut()
                    .push(SettingsAction::ToggleSteamVrAutoLaunch);
            });
        }

        // Callback: Toggle whether VR Speak virtual keyboard drawer opens expanded by default
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let acts = Rc::clone(&actions);
            host.ui.on_toggle_vr_keyboard_default_open(move || {
                let next = {
                    let mut cfg = cfg_rc.borrow_mut();
                    cfg.windows.vr_keyboard_default_open = !cfg.windows.vr_keyboard_default_open;
                    cfg.windows.vr_keyboard_default_open
                };
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_vr_keyboard_default_open(next);
                }
                acts.borrow_mut()
                    .push(SettingsAction::VrKeyboardDefaultOpenChanged(next));
            });
        }

        // Callback: Explicit save button
        {
            let acts = Rc::clone(&actions);
            host.ui.on_save_config_clicked(move || {
                acts.borrow_mut().push(SettingsAction::SaveConfigNow);
            });
        }

        // Callback: Toggle desktop overlay HUD visibility (0=Speak, 1=Translate)
        {
            let acts = Rc::clone(&actions);
            host.ui.on_toggle_desktop_hud(move |idx| {
                acts.borrow_mut()
                    .push(SettingsAction::ToggleDesktopHud(hud_from_index(idx)));
            });
        }

        // Callback: Toggle desktop overlay click-through (lock/unlock)
        {
            let acts = Rc::clone(&actions);
            host.ui.on_toggle_desktop_click_through(move || {
                acts.borrow_mut()
                    .push(SettingsAction::ToggleDesktopClickThrough);
            });
        }

        // Callback: Start/cancel desktop hotkey recording (0=speak, 1=translate, 2=lock, 3=send, 4=clear, -1=cancel)
        {
            let ui_weak = host.ui.as_weak();
            let rec_rc = Rc::clone(&recording_slot);
            let acts = Rc::clone(&actions);
            host.ui.on_start_hotkey_record(move |slot| {
                let next = if (0..=4).contains(&slot) {
                    Some(slot)
                } else {
                    None
                };
                let prev = *rec_rc.borrow();
                *rec_rc.borrow_mut() = next;
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_desktop_recording_slot(next.unwrap_or(-1));
                    if let Some(s) = next {
                        ui.set_status_banner(
                            format!(
                                "正在录制「{}」快捷键，请按下组合键（按 Esc 取消）",
                                hotkey_slot_label(s)
                            )
                            .into(),
                        );
                        ui.set_status_banner_level(0);
                    } else if prev.is_some() {
                        ui.set_status_banner("已取消录制快捷键".into());
                        ui.set_status_banner_level(0);
                    }
                }
                if prev.is_some() != next.is_some() {
                    acts.borrow_mut()
                        .push(SettingsAction::DesktopHotkeyRecordingChanged(next.is_some()));
                }
            });
        }

        // Callback: Clear a single desktop global hotkey
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let rec_rc = Rc::clone(&recording_slot);
            let acts = Rc::clone(&actions);
            let sv = Rc::clone(&speak_visible);
            let tv = Rc::clone(&translate_visible);
            host.ui.on_clear_desktop_hotkey(move |slot| {
                let was_recording = rec_rc.borrow_mut().take().is_some();
                {
                    let mut cfg = cfg_rc.borrow_mut();
                    set_desktop_hotkey_slot(&mut cfg.desktop, slot, String::new());
                }
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_desktop_recording_slot(-1);
                    populate_desktop_ui(&ui, &cfg_rc.borrow(), *sv.borrow(), *tv.borrow());
                    ui.set_status_banner(
                        format!("已清除「{}」快捷键", hotkey_slot_label(slot)).into(),
                    );
                    ui.set_status_banner_level(0);
                }
                if was_recording {
                    acts.borrow_mut()
                        .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                }
                acts.borrow_mut().push(SettingsAction::DesktopHotkeysChanged);
            });
        }

        // Callback: Restore default desktop global hotkeys (Alt+1 / Alt+2 / Alt+3)
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let rec_rc = Rc::clone(&recording_slot);
            let acts = Rc::clone(&actions);
            let sv = Rc::clone(&speak_visible);
            let tv = Rc::clone(&translate_visible);
            host.ui.on_reset_desktop_hotkeys(move || {
                let was_recording = rec_rc.borrow_mut().take().is_some();
                let def = DesktopModeConfig::default();
                {
                    let mut cfg = cfg_rc.borrow_mut();
                    cfg.desktop.hotkey_toggle_speak = def.hotkey_toggle_speak;
                    cfg.desktop.hotkey_toggle_translate = def.hotkey_toggle_translate;
                    cfg.desktop.hotkey_toggle_click_through = def.hotkey_toggle_click_through;
                    cfg.desktop.hotkey_send_chatbox = def.hotkey_send_chatbox;
                    cfg.desktop.hotkey_clear_draft = def.hotkey_clear_draft;
                }
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_desktop_recording_slot(-1);
                    populate_desktop_ui(&ui, &cfg_rc.borrow(), *sv.borrow(), *tv.borrow());
                    ui.set_status_banner(
                        "已恢复默认桌面快捷键（Alt+1 / Alt+2 / Alt+3 / Enter / Backspace）".into(),
                    );
                    ui.set_status_banner_level(1);
                }
                if was_recording {
                    acts.borrow_mut()
                        .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                }
                acts.borrow_mut().push(SettingsAction::DesktopHotkeysChanged);
            });
        }

        // Callback: Desktop overlay opacity slider
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let acts = Rc::clone(&actions);
            host.ui.on_desktop_opacity_changed(move |val| {
                let snapped = ((val * 20.0).round() / 20.0).clamp(0.30, 1.0);
                cfg_rc.borrow_mut().desktop.opacity = snapped;
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_desktop_opacity(snapped);
                    ui.set_desktop_opacity_text(
                        format!("{}%", (snapped * 100.0).round() as i32).into(),
                    );
                }
                acts.borrow_mut()
                    .push(SettingsAction::DesktopOpacityChanged(snapped));
            });
        }

        // Callback: Toggle desktop overlay always-on-top
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let acts = Rc::clone(&actions);
            host.ui.on_toggle_desktop_always_on_top(move || {
                let next = {
                    let mut cfg = cfg_rc.borrow_mut();
                    cfg.desktop.always_on_top = !cfg.desktop.always_on_top;
                    cfg.desktop.always_on_top
                };
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_desktop_always_on_top(next);
                }
                acts.borrow_mut()
                    .push(SettingsAction::DesktopAlwaysOnTopChanged(next));
            });
        }

        // Callback: Desktop manual Speak edit translation timing mode
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let acts = Rc::clone(&actions);
            host.ui.on_desktop_edit_translate_mode_changed(move |idx| {
                let mode = if idx == 1 {
                    DesktopEditTranslateMode::OnSendOnly
                } else {
                    DesktopEditTranslateMode::AutoDebounce
                };
                cfg_rc.borrow_mut().desktop.edit_translate_mode = mode;
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_desktop_edit_translate_mode(if mode == DesktopEditTranslateMode::OnSendOnly {
                        1
                    } else {
                        0
                    });
                }
                acts.borrow_mut()
                    .push(SettingsAction::DesktopEditTranslateModeChanged(mode));
            });
        }

        // Callback: Reset desktop overlay window position & size
        {
            let acts = Rc::clone(&actions);
            host.ui.on_reset_desktop_window(move |idx| {
                acts.borrow_mut()
                    .push(SettingsAction::ResetDesktopWindow(hud_from_index(idx)));
            });
        }

        // Callback: Close (hide) the in-VR Settings overlay without exiting the app
        {
            let acts = Rc::clone(&actions);
            host.ui.on_close_vr_overlay(move || {
                acts.borrow_mut().push(SettingsAction::CloseVrOverlay);
            });
        }

        // Callback: Background empty-space press (used by VR unified click+drag interaction)
        let drag_surface_pressed = Rc::new(Cell::new(false));
        {
            let flag = Rc::clone(&drag_surface_pressed);
            host.ui.on_drag_surface_pressed(move || {
                flag.set(true);
            });
        }

        // Background GitHub Releases auto-updater
        let updater = Rc::new(UpdateController::start());
        host.ui.set_update_current_version(CURRENT_VERSION.into());

        // Callback: Header "有新版本" badge clicked -> always open info/progress dialog first
        {
            let ui_weak = host.ui.as_weak();
            let upd = Rc::clone(&updater);
            host.ui.on_update_badge_clicked(move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let snap = upd.snapshot();
                apply_update_snapshot_to_ui(&ui, &snap);
                ui.set_show_update_dialog(true);
            });
        }

        // Callback: "立即更新" button inside update dialog (explicit user confirmation)
        {
            let ui_weak = host.ui.as_weak();
            let upd = Rc::clone(&updater);
            let acts = Rc::clone(&actions);
            host.ui.on_apply_update_now(move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                match upd.apply_prepared_update() {
                    Ok(()) => {
                        ui.set_status_banner("正在覆盖当前程序并重启...".into());
                        ui.set_status_banner_level(1);
                        acts.borrow_mut().push(SettingsAction::QuitForUpdate);
                    }
                    Err(err) => {
                        warn!(%err, "Failed to apply prepared update from dialog");
                        ui.set_status_banner(format!("应用更新失败: {err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            });
        }

        // Callback: Retry download button inside update dialog
        {
            let upd = Rc::clone(&updater);
            host.ui.on_retry_update_download(move || {
                upd.retry_download();
            });
        }

        // Callback: Open GitHub Releases page in default browser
        {
            let ui_weak = host.ui.as_weak();
            let upd = Rc::clone(&updater);
            host.ui.on_open_releases_page(move || {
                let url = upd.snapshot().release_url;
                if let Err(err) = std::process::Command::new("rundll32.exe")
                    .args(["url.dll,FileProtocolHandler", &url])
                    .spawn()
                {
                    warn!(%err, url = %url, "Failed to open GitHub Releases page");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(format!("无法打开浏览器: {err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            });
        }

        // Initial render and present immediately so the desktop window appears crisp on startup.
        let mut me = Self {
            window,
            host,
            actions,
            config,
            speak_visible,
            translate_visible,
            recording_slot,
            drag_surface_pressed,
            vr_frame_dirty: true,
            last_usage,
            updater,
            last_update_ui: (UpdateStage::Idle, 0, None),
        };
        let (w, h) = (me.host.surface.width(), me.host.surface.height());
        if let Some(rgba) = me.host.surface.render_if_needed() {
            me.window.present_rgba(w, h, rgba);
        }
        info!("Opened desktop VRCMuteHelper settings window");
        Ok(me)
    }

    pub fn is_closed(&self) -> bool {
        self.window.is_closed()
    }

    pub fn set_banner(&self, text: impl Into<String>, level: i32) {
        self.host.ui.set_status_banner(text.into().into());
        self.host.ui.set_status_banner_level(level);
    }

    pub fn set_desktop_mode_active(&self, active: bool) {
        self.host.ui.set_desktop_mode_active(active);
    }

    pub fn update_usage(&self, snap: &UsageSnapshot) {
        *self.last_usage.borrow_mut() = snap.clone();
        populate_usage_ui(&self.host.ui, snap);
    }

    pub fn update_bindings(&self, bindings: &SteamVrBindingSnapshot) {
        self.host.ui.set_binding_speak(bindings.toggle_speak.as_str().into());
        self.host
            .ui
            .set_binding_translate(bindings.toggle_translate.as_str().into());
        self.host.ui.set_binding_click(bindings.ui_click.as_str().into());
        self.host.ui.set_binding_scroll(bindings.ui_scroll.as_str().into());
    }

    pub fn clear_drag_surface_flag(&self) {
        self.drag_surface_pressed.set(false);
    }

    pub fn take_drag_surface_pressed(&self) -> bool {
        self.drag_surface_pressed.replace(false)
    }

    pub fn bring_to_front(&self) {
        self.window.bring_to_front();
    }

    pub fn set_vr_overlay_visible(&mut self, visible: bool) {
        self.host.ui.set_vr_overlay_visible(visible);
        if visible {
            self.vr_frame_dirty = true;
        }
    }

    pub fn set_vr_resize_highlight(&self, highlight: bool) {
        self.host.ui.set_vr_resize_highlight(highlight);
    }

    pub fn surface(&self) -> &OffscreenSurface {
        &self.host.surface
    }

    pub fn aspect_ratio(&self) -> f32 {
        (self.host.surface.width() as f32 / self.host.surface.height().max(1) as f32)
            .clamp(0.8, 2.5)
    }

    /// Render any pending Slint dirty regions (syncing the desktop window too) and return
    /// the RGBA8 buffer when the VR Settings overlay needs a texture upload.
    pub fn render_and_take_vr_rgba(&mut self) -> Option<(u32, u32, &[u8])> {
        let (w, h) = (self.host.surface.width(), self.host.surface.height());
        if let Some(rgba) = self.host.surface.render_if_needed() {
            self.window.present_rgba(w, h, rgba);
            self.vr_frame_dirty = false;
            return Some((w, h, self.host.surface.rgba_bytes()));
        }
        if self.vr_frame_dirty {
            self.vr_frame_dirty = false;
            return Some((w, h, self.host.surface.rgba_bytes()));
        }
        None
    }

    pub fn mark_vr_upload_failed(&mut self) {
        self.vr_frame_dirty = true;
    }

    pub fn update_auto_launch(&self, connected: bool, enabled: bool) {
        self.host.ui.set_steamvr_connected(connected);
        self.host.ui.set_steamvr_auto_launch(enabled);
    }

    /// Refresh VR & desktop settings UI when config or HUD visibility changes externally.
    pub fn sync_pose_view(
        &self,
        cfg: &AppConfig,
        speak_visible: bool,
        translate_visible: bool,
    ) {
        populate_general_ui(&self.host.ui, cfg);
        populate_desktop_ui(&self.host.ui, cfg, speak_visible, translate_visible);
    }

    fn sync_update_ui(&mut self) {
        let snap = self.updater.snapshot();
        let key = (snap.stage, snap.downloaded_bytes, snap.total_bytes);
        if key != self.last_update_ui {
            self.last_update_ui = key;
            apply_update_snapshot_to_ui(&self.host.ui, &snap);
        }
    }

    /// Pump Win32 messages (optional when another window on the same thread already pumped),
    /// inject desktop mouse/keyboard events into Slint, redraw if dirty, and drain pending actions.
    pub fn tick(&mut self, pump_os_messages: bool) -> Vec<SettingsAction> {
        if self.window.is_closed() {
            return Vec::new();
        }
        self.sync_update_ui();
        self.window
            .set_recording_hotkey(self.recording_slot.borrow().is_some());
        if pump_os_messages {
            self.window.pump_events();
        }

        let events = self.window.drain_events();
        for ev in events {
            match ev {
                win32_settings::InputEvent::Resized(w, h) => {
                    self.host.surface.resize(w, h);
                }
                win32_settings::InputEvent::MouseMoved(x, y) => {
                    self.host.surface.inject_pointer_moved(x, y);
                }
                win32_settings::InputEvent::MouseLeftDown(x, y) => {
                    self.host.surface.inject_pointer_moved(x, y);
                    self.host.surface.inject_pointer_pressed(x, y);
                }
                win32_settings::InputEvent::MouseLeftUp(x, y) => {
                    self.host.surface.inject_pointer_moved(x, y);
                    self.host.surface.inject_pointer_released(x, y);
                }
                win32_settings::InputEvent::MouseLeave => {
                    self.host.surface.inject_pointer_exited();
                }
                win32_settings::InputEvent::MouseWheel(x, y, steps) => {
                    self.host
                        .surface
                        .inject_pointer_scrolled(x, y, 0.0, steps as f32 * 40.0);
                }
                win32_settings::InputEvent::KeyDown {
                    vk,
                    ctrl_down,
                    alt_down,
                    shift_down,
                    win_down,
                } => {
                    let active_slot = *self.recording_slot.borrow();
                    if let Some(slot) = active_slot {
                        // Escape cancels hotkey recording.
                        if vk == 0x1B {
                            *self.recording_slot.borrow_mut() = None;
                            self.window.set_recording_hotkey(false);
                            self.host.ui.set_desktop_recording_slot(-1);
                            self.set_banner("已取消录制快捷键", 0);
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                            continue;
                        }
                        // Ignore lone modifier key presses while user holds Ctrl/Alt/Shift.
                        if is_modifier_vk(vk as u32) {
                            continue;
                        }
                        let captured = if is_contextual_hotkey_slot(slot) {
                            HotkeySpec::from_capture_contextual(
                                ctrl_down,
                                alt_down,
                                shift_down,
                                win_down,
                                vk as u32,
                            )
                        } else {
                            HotkeySpec::from_capture(
                                ctrl_down,
                                alt_down,
                                shift_down,
                                win_down,
                                vk as u32,
                            )
                        };
                        if let Some(spec) = captured {
                            let canonical = spec.to_config_string();
                            let display = spec.to_display_string();
                            let cleared_other = {
                                let mut cfg = self.config.borrow_mut();
                                set_desktop_hotkey_slot(&mut cfg.desktop, slot, canonical)
                            };
                            *self.recording_slot.borrow_mut() = None;
                            self.window.set_recording_hotkey(false);
                            self.host.ui.set_desktop_recording_slot(-1);
                            populate_desktop_ui(
                                &self.host.ui,
                                &self.config.borrow(),
                                *self.speak_visible.borrow(),
                                *self.translate_visible.borrow(),
                            );
                            let msg = if let Some(other) = cleared_other {
                                format!(
                                    "已将「{}」设为 {}（原「{}」的重复绑定已清除）",
                                    hotkey_slot_label(slot),
                                    display,
                                    other
                                )
                            } else {
                                format!("已将「{}」设为 {}", hotkey_slot_label(slot), display)
                            };
                            self.set_banner(msg, 1);
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeysChanged);
                        } else {
                            self.set_banner(
                                if is_contextual_hotkey_slot(slot) {
                                    "普通按键请搭配 Ctrl / Alt / Shift 使用（或单独按 Enter / Backspace / Delete / F1~F12）"
                                } else {
                                    "普通按键请搭配 Ctrl / Alt / Shift 使用（或单独按 F1~F12）"
                                },
                                3,
                            );
                        }
                        continue;
                    }
                    if let Some(key) = win32_settings::map_vk_to_slint_key(vk, ctrl_down) {
                        self.host.surface.inject_key_pressed(key);
                    }
                }
                win32_settings::InputEvent::KeyUp { vk, ctrl_down } => {
                    if self.recording_slot.borrow().is_some() {
                        continue;
                    }
                    if let Some(key) = win32_settings::map_vk_to_slint_key(vk, ctrl_down) {
                        self.host.surface.inject_key_released(key);
                    }
                }
                win32_settings::InputEvent::CharInput { ch, ctrl_down } => {
                    if self.recording_slot.borrow().is_some() {
                        continue;
                    }
                    if !ctrl_down && !ch.is_control() {
                        let s = SharedString::from(ch.to_string());
                        self.host.surface.inject_key_pressed(s.clone());
                        self.host.surface.inject_key_released(s);
                    }
                }
                win32_settings::InputEvent::FocusChanged(active) => {
                    self.host.surface.inject_window_active(active);
                    if !active {
                        if self.recording_slot.borrow_mut().take().is_some() {
                            self.window.set_recording_hotkey(false);
                            self.host.ui.set_desktop_recording_slot(-1);
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                        }
                        self.host
                            .surface
                            .inject_key_released(SharedString::from(Key::Control));
                        self.host
                            .surface
                            .inject_key_released(SharedString::from(Key::Shift));
                    }
                }
            }
        }
        self.window
            .set_recording_hotkey(self.recording_slot.borrow().is_some());

        let needs_repaint = self.window.take_needs_repaint();
        let (w, h) = (self.host.surface.width(), self.host.surface.height());
        if let Some(rgba) = self.host.surface.render_if_needed() {
            self.window.present_rgba(w, h, rgba);
            self.vr_frame_dirty = true;
        } else if needs_repaint {
            let rgba = self.host.surface.rgba_bytes();
            self.window.present_rgba(w, h, rgba);
        }

        let drained = std::mem::take(&mut *self.actions.borrow_mut());
        if !drained.is_empty() {
            // Re-render promptly if a callback mutated UI state (e.g. banner or sliders).
            let (w, h) = (self.host.surface.width(), self.host.surface.height());
            if let Some(rgba) = self.host.surface.render_if_needed() {
                self.window.present_rgba(w, h, rgba);
                self.vr_frame_dirty = true;
            }
        }
        drained
    }

    /// Persist config immediately and reflect status in the bottom banner.
    pub fn persist_and_report(&self, cfg: &AppConfig, config_path: &Path, ok_msg: &str) {
        match cfg.save(config_path) {
            Ok(()) => {
                info!(path = %config_path.display(), "Saved config from desktop settings window");
                self.set_banner(ok_msg, 1);
            }
            Err(err) => {
                warn!(%err, "Failed to save config.json from desktop settings window");
                self.set_banner(format!("保存失败: {err}"), 3);
            }
        }
    }
}
