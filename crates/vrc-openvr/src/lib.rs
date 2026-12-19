pub mod cursor;
#[cfg(windows)]
mod d3d11;
mod ffi;
pub mod interaction;
pub mod math;
pub mod runtime;

pub use interaction::{classify_hit_zone, EdgeMask, HitZone, InteractionController, InteractionOutput};
pub use runtime::SteamVrRuntime;

use thiserror::Error;
use vrc_core::{HudKind, WindowAnchorMode};

pub const OVERLAY_APP_KEY: &str = "vrcmutehelper.overlay";
pub const OVERLAY_KEY_SPEAK: &str = "vrcmutehelper.speak";
pub const OVERLAY_KEY_TRANSLATE: &str = "vrcmutehelper.translate";
pub const OVERLAY_KEY_SETTINGS: &str = "vrcmutehelper.settings";
pub const OVERLAY_KEY_CURSOR: &str = "vrcmutehelper.cursor";

pub const SORT_ORDER_HUD: u32 = 100;
pub const SORT_ORDER_SETTINGS: u32 = 105;
pub const SORT_ORDER_CURSOR: u32 = 110;

pub const ACTION_SET_MAIN: &str = "/actions/main";
pub const ACTION_TOGGLE_SPEAK: &str = "/actions/main/in/ToggleSpeakWindow";
pub const ACTION_TOGGLE_TRANSLATE: &str = "/actions/main/in/ToggleTranslateWindow";
pub const ACTION_UI_CLICK: &str = "/actions/main/in/UiClick";
pub const ACTION_UI_DRAG: &str = "/actions/main/in/UiDrag";
pub const ACTION_UI_SCROLL: &str = "/actions/main/in/UiScroll";
pub const ACTION_POINTER_POSE: &str = "/actions/main/in/PointerPose";

pub const INPUT_SOURCE_LEFT_HAND: &str = "/user/hand/left";
pub const INPUT_SOURCE_RIGHT_HAND: &str = "/user/hand/right";

#[derive(Debug, Error)]
pub enum OpenVrError {
    #[error("SteamVR / OpenVR runtime is not running")]
    NotRunning,
    #[error("OpenVR initialization failed: {0}")]
    InitFailed(String),
    #[error("OpenVR overlay error: {0}")]
    Overlay(String),
    #[error("OpenVR input error: {0}")]
    Input(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hand {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HandInputState {
    pub ui_click_active: bool,
    pub ui_click: bool,
    pub ui_click_changed: bool,
    pub ui_drag_active: bool,
    pub ui_drag: bool,
    pub ui_drag_changed: bool,
    pub ui_scroll_active: bool,
    pub ui_scroll_x: f32,
    pub ui_scroll_y: f32,
    pub pose_valid: bool,
    pub origin: glam::Vec3,
    pub forward: glam::Vec3,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct InputFrame {
    pub toggle_speak_rising: bool,
    pub toggle_translate_rising: bool,
    pub left: HandInputState,
    pub right: HandInputState,
}

#[derive(Debug, Clone, Copy)]
pub struct IntersectionHit {
    pub hud: HudKind,
    pub hand: Hand,
    pub u: f32,
    pub v: f32,
    pub distance: f32,
    pub world_point: glam::Vec3,
    pub world_normal: glam::Vec3,
}

/// Human-readable snapshot of current SteamVR controller bindings for our actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamVrBindingSnapshot {
    pub toggle_speak: String,
    pub toggle_translate: String,
    pub ui_click: String,
    pub ui_drag: String,
    pub ui_scroll: String,
}

impl SteamVrBindingSnapshot {
    pub fn disconnected() -> Self {
        let msg = "未连接 SteamVR".to_string();
        Self {
            toggle_speak: msg.clone(),
            toggle_translate: msg.clone(),
            ui_click: msg.clone(),
            ui_drag: msg.clone(),
            ui_scroll: msg,
        }
    }

    pub fn is_speak_unbound(&self) -> bool {
        self.toggle_speak.trim() == "未绑定"
    }

    pub fn is_translate_unbound(&self) -> bool {
        self.toggle_translate.trim() == "未绑定"
    }
}

/// Safe OpenVR overlay/input interface implemented by the real FFI backend (next step)
/// and testable headless stubs.
pub trait OpenVrBackend {
    fn set_hud_visible(&mut self, hud: HudKind, visible: bool) -> Result<(), OpenVrError>;
    fn set_hud_transform(
        &mut self,
        hud: HudKind,
        anchor_mode: WindowAnchorMode,
        matrix: &math::Matrix34,
        width_meters: f32,
        opacity: f32,
    ) -> Result<(), OpenVrError>;
    fn upload_hud_rgba(
        &mut self,
        hud: HudKind,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), OpenVrError>;
    fn update_cursor(&mut self, hit: Option<&IntersectionHit>) -> Result<(), OpenVrError>;
    fn poll_input(&mut self) -> Result<InputFrame, OpenVrError>;
}
