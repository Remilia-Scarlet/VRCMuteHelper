//! Shared HUD identifiers, 3D pose descriptors, and cross-module application events.

use serde::{Deserialize, Serialize};

/// Identifies which VR HUD overlay an event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HudKind {
    Speak,
    Translate,
    Settings,
}

/// Relative HMD pose and physical dimensions for a VR HUD overlay.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowPose {
    pub offset_x: f32,
    pub offset_y: f32,
    pub offset_z: f32,
    pub pitch_deg: f32,
    pub yaw_deg: f32,
    pub width_meters: f32,
    pub aspect_ratio: f32,
}

/// Core application-wide events passed between OpenVR, UI, audio, speech, and OSC modules.
#[derive(Debug, Clone)]
pub enum AppEvent {
    ToggleHud(HudKind),
    SetHudVisible { hud: HudKind, visible: bool },
    TransformCommitted { hud: HudKind, pose: WindowPose },
    ResetWindowPose(HudKind),
    SendChatboxText(String),
    ClearSpeakPreview,
    SetTypingIndicator(bool),
    SteamVrQuit,
}
