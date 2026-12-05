use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use anyhow::Result;
use tracing::{info, warn};
use vrc_audio::{list_input_devices, list_output_devices};
use vrc_core::{
    format_cny, format_tokens_compact, AppConfig, AudioConfig, HudKind, SpeakProviderConfig,
    TranslateCaptureMode, TranslateMode, TranslateProviderConfig, UsageSnapshot, UsageStats,
    WindowPose,
};
use vrc_openvr::math::clamp_pose;
use vrc_render::{
    ComponentHandle, Key, ModelRc, SettingsWindow, SettingsWindowHost, SharedString, VecModel,
};

use crate::{apply_pose_to_cfg, speak_pose_from_cfg, translate_pose_from_cfg};

const DEFAULT_SETTINGS_W: u32 = 780;
const DEFAULT_SETTINGS_H: u32 = 720;
const BAILIAN_API_KEY_URL: &str = "https://bailian.console.aliyun.com/cn-beijing/?tab=app#/api-key";

/// Actions emitted by the desktop settings window for the main VR / preview loop to apply live.
#[derive(Debug, Clone)]
pub enum SettingsAction {
    PoseUpdated {
        hud: HudKind,
        pose: WindowPose,
        opacity: f32,
    },
    ResetPose(HudKind),
    ResetAllPoses,
    ToggleVisible(HudKind),
    ToggleLocked(HudKind),
    ModelsSaved {
        speak: SpeakProviderConfig,
        translate: TranslateProviderConfig,
    },
    AudioSaved {
        audio: AudioConfig,
    },
    ResetUsage,
    SaveConfigNow,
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
        VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_RETURN,
        VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClientRect, GetWindowLongPtrW, LoadCursorW, PeekMessageW, RegisterClassExW,
        SetWindowLongPtrW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT,
        GWLP_USERDATA, IDC_ARROW, MSG, PM_REMOVE, SW_SHOW, WINDOW_EX_STYLE, WM_CHAR, WM_CLOSE,
        WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETFOCUS, WM_SIZE, WNDCLASSEXW,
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
        KeyDown { vk: u16, ctrl_down: bool },
        KeyUp { vk: u16, ctrl_down: bool },
        CharInput { ch: char, ctrl_down: bool },
        FocusChanged(bool),
    }

    pub struct NativeState {
        pub closed: bool,
        pub needs_repaint: bool,
        pub events: Vec<InputEvent>,
        pub last_mouse: (f32, f32),
        tracking_leave: bool,
    }

    impl NativeState {
        fn new() -> Self {
            Self {
                closed: false,
                needs_repaint: true,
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

    fn is_ctrl_down() -> bool {
        unsafe { (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 }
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
                });
                LRESULT(0)
            }
            WM_KEYUP => {
                let vk = wparam.0 as u16;
                state.events.push(InputEvent::KeyUp {
                    vk,
                    ctrl_down: is_ctrl_down(),
                });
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

                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance,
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
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }

        pub fn is_closed(&self) -> bool {
            self.state.closed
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

fn populate_pose_ui(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    hud: HudKind,
    speak_visible: bool,
    translate_visible: bool,
) {
    let (pose, opacity, locked, visible) = match hud {
        HudKind::Speak => (
            speak_pose_from_cfg(cfg),
            cfg.windows.speak.opacity,
            cfg.windows.speak.locked,
            speak_visible,
        ),
        HudKind::Translate => (
            translate_pose_from_cfg(cfg),
            cfg.windows.translate.opacity,
            cfg.windows.translate.locked,
            translate_visible,
        ),
    };

    ui.set_selected_hud_visible(visible);
    ui.set_selected_hud_locked(locked);
    ui.set_pose_x(pose.offset_x);
    ui.set_pose_y(pose.offset_y);
    ui.set_pose_z(pose.offset_z);
    ui.set_pose_pitch(pose.pitch_deg);
    ui.set_pose_yaw(pose.yaw_deg);
    ui.set_pose_width(pose.width_meters);
    ui.set_pose_aspect(pose.aspect_ratio);
    ui.set_pose_opacity(opacity);

    ui.set_pose_x_text(format!("{:+.2} m", pose.offset_x).into());
    ui.set_pose_y_text(format!("{:+.2} m", pose.offset_y).into());
    ui.set_pose_z_text(format!("{:.2} m", pose.offset_z).into());
    ui.set_pose_pitch_text(format!("{:+.1}°", pose.pitch_deg).into());
    ui.set_pose_yaw_text(format!("{:+.1}°", pose.yaw_deg).into());
    ui.set_pose_width_text(format!("{:.2} m", pose.width_meters).into());
    ui.set_pose_aspect_text(format!("{:.2}", pose.aspect_ratio).into());
    ui.set_pose_opacity_text(format!("{}%", (opacity * 100.0).round() as i32).into());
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
        _ => "qwen-mt-flash",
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

fn populate_usage_ui(
    ui: &SettingsWindow,
    session_tokens: u64,
    session_cost_cny: f64,
    stats: &UsageStats,
) {
    ui.set_usage_session_text(
        format!(
            "{} ({})",
            format_tokens_compact(session_tokens),
            format_cny(session_cost_cny)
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
}

/// Non-VR desktop control window hosting `SettingsWindow` on the same Slint software renderer.
#[cfg(windows)]
pub struct DesktopSettingsHost {
    window: win32_settings::NativeSettingsWindow,
    host: SettingsWindowHost,
    actions: Rc<RefCell<Vec<SettingsAction>>>,
}

#[cfg(windows)]
impl DesktopSettingsHost {
    pub fn open(
        config: Rc<RefCell<AppConfig>>,
        config_path: &Path,
        speak_visible: Rc<RefCell<bool>>,
        translate_visible: Rc<RefCell<bool>>,
    ) -> Result<Self> {
        let window = win32_settings::NativeSettingsWindow::create(
            DEFAULT_SETTINGS_W,
            DEFAULT_SETTINGS_H,
            "VRCMuteHelper 控制台",
        )?;
        let (init_w, init_h) = window.client_size();
        let host = SettingsWindowHost::new(init_w, init_h)?;
        let actions: Rc<RefCell<Vec<SettingsAction>>> = Rc::new(RefCell::new(Vec::new()));
        let mic_device_values: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let output_device_values: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        host.ui
            .set_config_path(config_path.display().to_string().into());
        {
            let initial_usage = UsageStats::load_or_default(&UsageStats::path_beside_config(config_path));
            populate_usage_ui(&host.ui, 0, 0.0, &initial_usage);
        }
        {
            let cfg = config.borrow();
            populate_models_ui(&host.ui, &cfg);
            populate_audio_ui(&host.ui, &cfg, &mic_device_values, &output_device_values);
            populate_pose_ui(
                &host.ui,
                &cfg,
                HudKind::Speak,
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
                    let unified_key = ui.get_bailian_api_key().trim().to_string();
                    cfg.speak_provider.api_key = unified_key;
                    cfg.speak_provider.model = ui.get_speak_model().trim().to_string();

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

        // Callback: Switch Speak / Translate in pose tab
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let sv = Rc::clone(&speak_visible);
            let tv = Rc::clone(&translate_visible);
            host.ui.on_select_hud_changed(move |idx| {
                if let Some(ui) = ui_weak.upgrade() {
                    let hud = hud_from_index(idx);
                    populate_pose_ui(&ui, &cfg_rc.borrow(), hud, *sv.borrow(), *tv.borrow());
                }
            });
        }

        // Callback: Toggle visibility of selected VR window
        {
            let ui_weak = host.ui.as_weak();
            let acts = Rc::clone(&actions);
            host.ui.on_toggle_selected_hud_visible(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let hud = hud_from_index(ui.get_selected_hud());
                    acts.borrow_mut().push(SettingsAction::ToggleVisible(hud));
                }
            });
        }

        // Callback: Toggle lock of selected VR window
        {
            let ui_weak = host.ui.as_weak();
            let acts = Rc::clone(&actions);
            host.ui.on_toggle_selected_hud_locked(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let hud = hud_from_index(ui.get_selected_hud());
                    acts.borrow_mut().push(SettingsAction::ToggleLocked(hud));
                }
            });
        }

        // Callback: Live pose slider / stepper change
        {
            let ui_weak = host.ui.as_weak();
            let cfg_rc = Rc::clone(&config);
            let sv = Rc::clone(&speak_visible);
            let tv = Rc::clone(&translate_visible);
            let acts = Rc::clone(&actions);
            host.ui.on_pose_field_changed(move |field, value| {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let hud = hud_from_index(ui.get_selected_hud());
                let (clamped_pose, opacity) = {
                    let mut cfg = cfg_rc.borrow_mut();
                    let mut pose = match hud {
                        HudKind::Speak => speak_pose_from_cfg(&cfg),
                        HudKind::Translate => translate_pose_from_cfg(&cfg),
                    };
                    let mut opacity = match hud {
                        HudKind::Speak => cfg.windows.speak.opacity,
                        HudKind::Translate => cfg.windows.translate.opacity,
                    };
                    match field.as_str() {
                        "x" => pose.offset_x = value,
                        "y" => pose.offset_y = value,
                        "z" => pose.offset_z = value,
                        "pitch" => pose.pitch_deg = value,
                        "yaw" => pose.yaw_deg = value,
                        "width" => pose.width_meters = value,
                        "aspect" => pose.aspect_ratio = value,
                        "opacity" => opacity = value.clamp(0.30, 1.0),
                        _ => {}
                    }
                    let clamped = clamp_pose(pose);
                    apply_pose_to_cfg(&mut cfg, hud, clamped);
                    match hud {
                        HudKind::Speak => cfg.windows.speak.opacity = opacity,
                        HudKind::Translate => cfg.windows.translate.opacity = opacity,
                    }
                    populate_pose_ui(&ui, &cfg, hud, *sv.borrow(), *tv.borrow());
                    (clamped, opacity)
                };
                acts.borrow_mut().push(SettingsAction::PoseUpdated {
                    hud,
                    pose: clamped_pose,
                    opacity,
                });
            });
        }

        // Callback: Reset selected window pose
        {
            let ui_weak = host.ui.as_weak();
            let acts = Rc::clone(&actions);
            host.ui.on_reset_selected_pose(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let hud = hud_from_index(ui.get_selected_hud());
                    acts.borrow_mut().push(SettingsAction::ResetPose(hud));
                }
            });
        }

        // Callback: Reset both window poses
        {
            let acts = Rc::clone(&actions);
            host.ui.on_reset_all_poses(move || {
                acts.borrow_mut().push(SettingsAction::ResetAllPoses);
            });
        }

        // Callback: Explicit save button
        {
            let acts = Rc::clone(&actions);
            host.ui.on_save_config_clicked(move || {
                acts.borrow_mut().push(SettingsAction::SaveConfigNow);
            });
        }

        // Initial render and present immediately so the desktop window appears crisp on startup.
        let mut me = Self {
            window,
            host,
            actions,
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

    pub fn update_usage(&self, snap: &UsageSnapshot) {
        populate_usage_ui(
            &self.host.ui,
            snap.session_tokens,
            snap.session_cost_cny,
            &snap.stats,
        );
    }

    /// Refresh pose sliders / visibility / lock buttons when changed externally (e.g. VR ray drag).
    pub fn sync_pose_view(
        &self,
        cfg: &AppConfig,
        speak_visible: bool,
        translate_visible: bool,
    ) {
        let hud = hud_from_index(self.host.ui.get_selected_hud());
        populate_pose_ui(&self.host.ui, cfg, hud, speak_visible, translate_visible);
    }

    /// Pump Win32 messages (optional when another window on the same thread already pumped),
    /// inject desktop mouse/keyboard events into Slint, redraw if dirty, and drain pending actions.
    pub fn tick(&mut self, pump_os_messages: bool) -> Vec<SettingsAction> {
        if self.window.is_closed() {
            return Vec::new();
        }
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
                win32_settings::InputEvent::KeyDown { vk, ctrl_down } => {
                    if let Some(key) = win32_settings::map_vk_to_slint_key(vk, ctrl_down) {
                        self.host.surface.inject_key_pressed(key);
                    }
                }
                win32_settings::InputEvent::KeyUp { vk, ctrl_down } => {
                    if let Some(key) = win32_settings::map_vk_to_slint_key(vk, ctrl_down) {
                        self.host.surface.inject_key_released(key);
                    }
                }
                win32_settings::InputEvent::CharInput { ch, ctrl_down } => {
                    if !ctrl_down && !ch.is_control() {
                        let s = SharedString::from(ch.to_string());
                        self.host.surface.inject_key_pressed(s.clone());
                        self.host.surface.inject_key_released(s);
                    }
                }
                win32_settings::InputEvent::FocusChanged(active) => {
                    self.host.surface.inject_window_active(active);
                    if !active {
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

        let needs_repaint = self.window.take_needs_repaint();
        let (w, h) = (self.host.surface.width(), self.host.surface.height());
        if let Some(rgba) = self.host.surface.render_if_needed() {
            self.window.present_rgba(w, h, rgba);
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
