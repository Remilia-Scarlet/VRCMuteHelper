//! SteamVR Input handle resolution and per-frame left/right controller polling.

use glam::Vec3;
use tracing::debug;
use vrc_platform::openvr::{
    InputAnalogActionData, OpenVrApi, VRActionHandle_t, VRActionSetHandle_t, VRInputValueHandle_t,
    TRACKING_UNIVERSE_STANDING,
};

use crate::{
    HandInputState, InputFrame, OpenVrError, ACTION_POINTER_POSE, ACTION_SET_MAIN,
    ACTION_TOGGLE_SPEAK, ACTION_TOGGLE_TRANSLATE, ACTION_UI_CLICK, ACTION_UI_SCROLL,
    INPUT_SOURCE_LEFT_HAND, INPUT_SOURCE_RIGHT_HAND,
};

pub(super) struct InputHandles {
    pub(super) action_set_main: VRActionSetHandle_t,
    pub(super) action_toggle_speak: VRActionHandle_t,
    pub(super) action_toggle_translate: VRActionHandle_t,
    pub(super) action_ui_click: VRActionHandle_t,
    pub(super) action_ui_scroll: VRActionHandle_t,
    action_pointer_pose: VRActionHandle_t,
    left_hand_source: VRInputValueHandle_t,
    right_hand_source: VRInputValueHandle_t,
}

impl InputHandles {
    pub(super) fn resolve(api: &OpenVrApi) -> Result<Self, OpenVrError> {
        let action_set_main = api
            .get_action_set_handle(ACTION_SET_MAIN)
            .map_err(OpenVrError::Input)?;
        let action_toggle_speak = api
            .get_action_handle(ACTION_TOGGLE_SPEAK)
            .map_err(OpenVrError::Input)?;
        let action_toggle_translate = api
            .get_action_handle(ACTION_TOGGLE_TRANSLATE)
            .map_err(OpenVrError::Input)?;
        let action_ui_click = api
            .get_action_handle(ACTION_UI_CLICK)
            .map_err(OpenVrError::Input)?;
        let action_ui_scroll = api.get_action_handle(ACTION_UI_SCROLL).unwrap_or(0);
        let action_pointer_pose = api
            .get_action_handle(ACTION_POINTER_POSE)
            .map_err(OpenVrError::Input)?;
        let left_hand_source = api
            .get_input_source_handle(INPUT_SOURCE_LEFT_HAND)
            .map_err(OpenVrError::Input)?;
        let right_hand_source = api
            .get_input_source_handle(INPUT_SOURCE_RIGHT_HAND)
            .map_err(OpenVrError::Input)?;

        debug!(
            action_set_main,
            action_toggle_speak,
            action_toggle_translate,
            action_ui_click,
            action_ui_scroll,
            action_pointer_pose,
            left_hand_source,
            right_hand_source,
            "Resolved SteamVR Input handles"
        );
        Ok(Self {
            action_set_main,
            action_toggle_speak,
            action_toggle_translate,
            action_ui_click,
            action_ui_scroll,
            action_pointer_pose,
            left_hand_source,
            right_hand_source,
        })
    }

    pub(super) fn poll(&self, api: &OpenVrApi) -> Result<InputFrame, OpenVrError> {
        let rc = api.update_action_state(self.action_set_main);
        if rc != 0 {
            return Err(OpenVrError::Input(format!(
                "UpdateActionState failed with EVRInputError({rc})"
            )));
        }

        let speak_btn = api.get_digital_action_data(self.action_toggle_speak, 0);
        let translate_btn = api.get_digital_action_data(self.action_toggle_translate, 0);

        Ok(InputFrame {
            toggle_speak_rising: speak_btn.active && speak_btn.changed && speak_btn.state,
            toggle_translate_rising: translate_btn.active
                && translate_btn.changed
                && translate_btn.state,
            left: self.read_hand_state(api, self.left_hand_source),
            right: self.read_hand_state(api, self.right_hand_source),
        })
    }

    fn read_hand_state(&self, api: &OpenVrApi, restrict: VRInputValueHandle_t) -> HandInputState {
        let click = api.get_digital_action_data(self.action_ui_click, restrict);
        let scroll = if self.action_ui_scroll != 0 {
            api.get_analog_action_data(self.action_ui_scroll, restrict)
        } else {
            InputAnalogActionData::default()
        };
        let pose = api.get_pose_action_data_for_next_frame(
            self.action_pointer_pose,
            TRACKING_UNIVERSE_STANDING,
            restrict,
        );

        let (pose_valid, origin, forward) = if pose.active && pose.pose_valid {
            let m = pose.matrix;
            let origin = Vec3::new(m[0][3], m[1][3], m[2][3]);
            // OpenVR forward axis is -Z (third column negated).
            let forward = Vec3::new(-m[0][2], -m[1][2], -m[2][2]).normalize_or_zero();
            (true, origin, forward)
        } else {
            (false, Vec3::ZERO, Vec3::NEG_Z)
        };

        HandInputState {
            ui_click_active: click.active,
            ui_click: click.active && click.state,
            ui_click_changed: click.active && click.changed,
            ui_scroll_active: scroll.active,
            ui_scroll_x: if scroll.active { scroll.x } else { 0.0 },
            ui_scroll_y: if scroll.active { scroll.y } else { 0.0 },
            pose_valid,
            origin,
            forward,
        }
    }
}
