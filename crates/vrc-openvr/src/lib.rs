//! Safe SteamVR / OpenVR runtime, 3D pose math, ray intersection, and HUD interaction state machine.
//!
//! Built exclusively on top of [`vrc_platform::openvr`] without any `unsafe` code:
//! - [`runtime`]: Live [`SteamVrRuntime`] managing `.vrmanifest` registration, 4 overlays
//!   (`Speak`, `Translate`, `Settings`, `Cursor`), SteamVR Input polling, and binding queries.
//! - [`interaction`]: Three-state pointer interaction controller (`Idle`, `Moving`, `Resizing`).
//! - [`math`]: HMD/world matrix conversion, roll-free world anchoring, and ray-quad intersection.
//! - [`cursor`]: Procedural 32x32 anti-aliased RGBA8 cursor texture for the independent cursor overlay.

pub mod cursor;
pub mod interaction;
pub mod math;
pub mod runtime;

pub use interaction::{classify_hit_zone, EdgeMask, HitZone, InteractionController, InteractionOutput};
pub use runtime::{SteamVrBindingSnapshot, SteamVrRuntime};

use thiserror::Error;
use vrc_core::{HudKind, WindowAnchorMode};

/// Registered SteamVR application key (`vrcmutehelper.vrmanifest`).
pub const OVERLAY_APP_KEY: &str = "vrcmutehelper.overlay";
/// OpenVR overlay key for the Speak HUD.
pub const OVERLAY_KEY_SPEAK: &str = "vrcmutehelper.speak";
/// OpenVR overlay key for the Translate HUD.
pub const OVERLAY_KEY_TRANSLATE: &str = "vrcmutehelper.translate";
/// OpenVR overlay key for the in-VR Settings overlay panel.
pub const OVERLAY_KEY_SETTINGS: &str = "vrcmutehelper.settings";
/// OpenVR overlay key for the shared independent laser cursor dot.
pub const OVERLAY_KEY_CURSOR: &str = "vrcmutehelper.cursor";

/// Compositing sort order for Speak and Translate HUDs.
pub const SORT_ORDER_HUD: u32 = 100;
/// Compositing sort order for the in-VR Settings panel (rendered above HUDs).
pub const SORT_ORDER_SETTINGS: u32 = 105;
/// Compositing sort order for the laser cursor overlay (always rendered on top).
pub const SORT_ORDER_CURSOR: u32 = 110;

/// Primary SteamVR Input action set path registered in `actions.json`.
pub const ACTION_SET_MAIN: &str = "/actions/main";
/// Boolean action toggling Speak HUD visibility on rising edge.
pub const ACTION_TOGGLE_SPEAK: &str = "/actions/main/in/ToggleSpeakWindow";
/// Boolean action toggling Translate HUD visibility on rising edge.
pub const ACTION_TOGGLE_TRANSLATE: &str = "/actions/main/in/ToggleTranslateWindow";
/// Boolean action for unified HUD click, drag, and border resize.
pub const ACTION_UI_CLICK: &str = "/actions/main/in/UiClick";
/// Vector2 analog action for scrolling HUD/Settings panels with controller thumbsticks.
pub const ACTION_UI_SCROLL: &str = "/actions/main/in/UiScroll";
/// Pose action providing controller laser ray origin and forward direction.
pub const ACTION_POINTER_POSE: &str = "/actions/main/in/PointerPose";

/// SteamVR input source path for the left controller.
pub const INPUT_SOURCE_LEFT_HAND: &str = "/user/hand/left";
/// SteamVR input source path for the right controller.
pub const INPUT_SOURCE_RIGHT_HAND: &str = "/user/hand/right";

/// Errors returned by SteamVR connection, overlay management, and input operations.
#[derive(Debug, Error)]
pub enum OpenVrError {
    /// SteamVR (`vrserver.exe`) is not running; callers should fall back to Desktop Mode.
    #[error("SteamVR / OpenVR runtime is not running")]
    NotRunning,
    /// OpenVR library load, overlay init, or manifest registration failed.
    #[error("OpenVR initialization failed: {0}")]
    InitFailed(String),
    /// Creating, positioning, or uploading textures to an overlay failed.
    #[error("OpenVR overlay error: {0}")]
    Overlay(String),
    /// Resolving or polling SteamVR Input actions failed.
    #[error("OpenVR input error: {0}")]
    Input(String),
}

/// Identifies the left or right VR controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hand {
    /// Left hand controller (`/user/hand/left`).
    Left,
    /// Right hand controller (`/user/hand/right`).
    Right,
}

/// Per-frame polled input state and 3D ray pose for a single controller hand.
#[derive(Debug, Clone, Copy, Default)]
pub struct HandInputState {
    pub ui_click_active: bool,
    pub ui_click: bool,
    pub ui_click_changed: bool,
    pub ui_scroll_active: bool,
    pub ui_scroll_x: f32,
    pub ui_scroll_y: f32,
    pub pose_valid: bool,
    pub origin: glam::Vec3,
    pub forward: glam::Vec3,
}

/// Aggregated SteamVR input snapshot polled once per VR loop iteration.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputFrame {
    pub toggle_speak_rising: bool,
    pub toggle_translate_rising: bool,
    pub left: HandInputState,
    pub right: HandInputState,
}

/// Result of intersecting a controller ray with a visible HUD quad in Standing world space.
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

/// Safe OpenVR overlay/input interface implemented by the real FFI backend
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
