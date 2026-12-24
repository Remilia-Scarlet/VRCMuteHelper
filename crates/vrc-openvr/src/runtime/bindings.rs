use super::SteamVrRuntime;
use crate::{OpenVrError, OVERLAY_APP_KEY};
use vrc_platform::openvr::{
    InputBindingInfo, VRActionHandle_t, VRInputValueHandle_t, VR_INPUT_STRING_HAND,
    VR_INPUT_STRING_INPUT_SOURCE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingState {
    Bound,
    Unbound,
    Unknown,
}

struct ActionBinding {
    state: BindingState,
    label: String,
}

/// The public strings are display labels, not evidence of binding status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamVrBindingSnapshot {
    pub toggle_speak: String,
    pub toggle_translate: String,
    pub ui_click: String,
    pub ui_scroll: String,
}

impl SteamVrBindingSnapshot {
    pub fn disconnected() -> Self {
        let msg = "未连接 SteamVR".to_string();
        Self {
            toggle_speak: msg.clone(),
            toggle_translate: msg.clone(),
            ui_click: msg.clone(),
            ui_scroll: msg,
        }
    }

    /// Legacy display-label helper. Use `query_bindings_with_startup_decision`
    /// for startup policy, which must not depend on a localized name.
    pub fn is_speak_unbound(&self) -> bool {
        self.toggle_speak.trim() == "未绑定"
    }

    pub fn is_translate_unbound(&self) -> bool {
        self.toggle_translate.trim() == "未绑定"
    }
}

fn startup_decision(speak: BindingState, translate: BindingState) -> Option<bool> {
    use BindingState::*;
    match (speak, translate) {
        (Unbound, _) | (_, Unbound) => Some(true),
        (Bound, Bound) => Some(false),
        _ => None,
    }
}

impl SteamVrRuntime {
    /// Query human-readable SteamVR controller bindings for all main actions.
    pub fn query_bindings(&self) -> SteamVrBindingSnapshot {
        self.query_bindings_with_startup_decision().0
    }

    /// Return display labels and an independent decision from the same poll.
    /// Open both HUDs if either toggle is confirmed unbound. `None` means retry.
    pub fn query_bindings_with_startup_decision(&self) -> (SteamVrBindingSnapshot, Option<bool>) {
        let speak = self.describe_action_bindings(self.actions.action_toggle_speak);
        let translate = self.describe_action_bindings(self.actions.action_toggle_translate);
        let decision = startup_decision(speak.state, translate.state);
        let snapshot = SteamVrBindingSnapshot {
            toggle_speak: speak.label,
            toggle_translate: translate.label,
            ui_click: self
                .describe_action_bindings(self.actions.action_ui_click)
                .label,
            ui_scroll: self
                .describe_action_bindings(self.actions.action_ui_scroll)
                .label,
        };
        (snapshot, decision)
    }

    /// Ask SteamVR to open the controller binding UI inside the VR Dashboard (headset)
    /// for VRCMuteHelper (`bShowOnDesktop = false`).
    pub fn open_binding_ui(&self) -> Result<(), OpenVrError> {
        let rc = self
            .api
            .open_binding_ui(Some(OVERLAY_APP_KEY), self.actions.action_set_main, 0, false)
            .map_err(OpenVrError::Input)?;
        // 0 = VRInputError_None; 9 = VRInputError_InvalidDevice (SteamVR may still open the
        // dashboard binding UI when controllers are currently asleep/disconnected).
        if rc == 0 || rc == 9 {
            return Ok(());
        }
        // Fallback: pass NULL app key so SteamVR targets the calling process's active app key.
        let rc2 = self
            .api
            .open_binding_ui(None, self.actions.action_set_main, 0, false)
            .map_err(OpenVrError::Input)?;
        if rc2 == 0 || rc2 == 9 {
            return Ok(());
        }
        Err(OpenVrError::Input(format!(
            "OpenBindingUI failed with EVRInputError({rc}, fallback={rc2})"
        )))
    }

    fn describe_action_bindings(&self, action: VRActionHandle_t) -> ActionBinding {
        if action == 0 {
            return ActionBinding {
                state: BindingState::Unknown,
                label: "动作不可用".into(),
            };
        }
        let infos = self.api.get_action_binding_info(action);
        resolve_binding(
            infos.as_deref(),
            || {
                self.api
                    .get_action_origins(self.actions.action_set_main, action)
            },
            |origin| {
                self.api.get_origin_localized_name(
                    origin,
                    VR_INPUT_STRING_HAND | VR_INPUT_STRING_INPUT_SOURCE,
                )
            },
        )
    }
}

/// `None` means the corresponding query failed, not that it returned zero bindings.
fn resolve_binding(
    infos: Option<&[InputBindingInfo]>,
    query_origins: impl FnOnce() -> Option<[VRInputValueHandle_t; 8]>,
    origin_name: impl Fn(VRInputValueHandle_t) -> Option<String>,
) -> ActionBinding {
    let mut labels = Vec::new();
    let mut state = BindingState::Unknown;
    if let Some(infos) = infos {
        state = if infos.is_empty() {
            BindingState::Unbound
        } else {
            BindingState::Bound
        };
        for info in infos {
            if let Some(label) =
                format_binding_info(&info.device_path, &info.input_path, &info.slot_name)
            {
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
        }
    }
    if labels.is_empty() {
        if let Some(origins) = query_origins() {
            if state == BindingState::Unknown {
                state = BindingState::Unbound;
            }
            for origin in origins.into_iter().filter(|&origin| origin != 0) {
                state = BindingState::Bound;
                if let Some(name) = origin_name(origin) {
                    if !name.is_empty() && !labels.contains(&name) {
                        labels.push(name);
                    }
                }
            }
        }
    }
    let label = match state {
        BindingState::Unknown => "查询失败".into(),
        BindingState::Unbound => "未绑定".into(),
        BindingState::Bound if labels.is_empty() => "已绑定（名称不可用）".into(),
        BindingState::Bound => labels.join(" / "),
    };
    ActionBinding { state, label }
}

fn format_binding_info(device: &str, input: &str, slot: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }

    let hand = match device.trim() {
        "/user/hand/left" => "左手",
        "/user/hand/right" => "右手",
        "/user/head" => "头显",
        other if !other.is_empty() => other.rsplit('/').next().unwrap_or(other),
        _ => "",
    };

    let raw_input = input.strip_prefix("/input/").unwrap_or(input);
    let input_name = match raw_input {
        "trigger" => "扳机",
        "grip" => "握持键",
        "a" => "A 键",
        "b" => "B 键",
        "x" => "X 键",
        "y" => "Y 键",
        "thumbstick" | "joystick" => "摇杆",
        "trackpad" => "触控板",
        "system" => "系统键",
        "application_menu" | "menu" => "菜单键",
        other => other,
    };

    let slot_label = match slot.trim() {
        "" | "click" => "",
        "double" => "双击",
        "long" => "长按",
        "held" => "按住",
        "touch" => "轻触",
        "pull" => "扣动",
        "force" => "用力按",
        "north" => "上",
        "south" => "下",
        "east" => "右",
        "west" => "左",
        other => other,
    };

    let base = if hand.is_empty() {
        input_name.to_string()
    } else {
        format!("{hand} {input_name}")
    };

    if slot_label.is_empty() {
        Some(base)
    } else {
        Some(format!("{base} ({slot_label})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_queries_are_not_successful_empty_results() {
        let failed = resolve_binding(None, || None, |_| unreachable!());
        assert_eq!(failed.state, BindingState::Unknown);
        assert_eq!(failed.label, "查询失败");

        let empty = resolve_binding(Some(&[]), || Some([0; 8]), |_| unreachable!());
        assert_eq!(empty.state, BindingState::Unbound);
        assert_eq!(empty.label, "未绑定");
        let fallback = resolve_binding(None, || Some([0; 8]), |_| unreachable!());
        assert_eq!(fallback.state, BindingState::Unbound);
    }

    #[test]
    fn binding_entries_and_origins_count_even_without_readable_names() {
        let unnamed = [InputBindingInfo::default()];
        for origins in [None, Some([0; 8])] {
            let binding = resolve_binding(Some(&unnamed), || origins, |_| unreachable!());
            assert_eq!(binding.state, BindingState::Bound);
            assert_eq!(binding.label, "已绑定（名称不可用）");
        }
        for infos in [None, Some([].as_slice())] {
            let binding = resolve_binding(
                infos,
                || Some([1, 2, 0, 0, 0, 0, 0, 0]),
                |origin| (origin == 2).then(String::new),
            );
            assert_eq!(binding.state, BindingState::Bound);
            assert_eq!(binding.label, "已绑定（名称不可用）");
        }
    }

    #[test]
    fn prefer_binding_info_and_deduplicate_fallback_names() {
        let info = InputBindingInfo {
            input_path: "x".into(),
            ..Default::default()
        };
        let direct = resolve_binding(
            Some(&[info.clone(), info]),
            || unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(direct.label, "X 键");
        let fallback = resolve_binding(
            None,
            || Some([1, 2, 0, 0, 0, 0, 0, 0]),
            |_| Some("扳机".into()),
        );
        assert_eq!(fallback.label, "扳机");
    }

    #[test]
    fn startup_decision_uses_only_confirmed_toggle_states() {
        use BindingState::*;
        let named = resolve_binding(None, || Some([1; 8]), |_| Some("未绑定".into()));
        assert_eq!(named.label, "未绑定");
        assert_eq!(startup_decision(named.state, Bound), Some(false));
        for (speak, translate, expected) in [
            (Unknown, Unknown, None),
            (Unknown, Bound, None),
            (Bound, Unknown, None),
            (Bound, Bound, Some(false)),
            (Unbound, Unknown, Some(true)),
            (Unknown, Unbound, Some(true)),
            (Unbound, Bound, Some(true)),
            (Bound, Unbound, Some(true)),
            (Unbound, Unbound, Some(true)),
        ] {
            assert_eq!(startup_decision(speak, translate), expected);
        }
    }

    #[test]
    fn format_binding_info_produces_readable_labels() {
        assert_eq!(
            format_binding_info("/user/hand/right", "/input/trigger", "click").as_deref(),
            Some("右手 扳机")
        );
        assert_eq!(
            format_binding_info("/user/hand/left", "/input/x", "double").as_deref(),
            Some("左手 X 键 (双击)")
        );
        assert_eq!(
            format_binding_info("/user/hand/left", "/input/grip", "long").as_deref(),
            Some("左手 握持键 (长按)")
        );
        assert_eq!(format_binding_info("/user/hand/right", "", "click"), None);
    }

    #[test]
    fn default_bindings_map_ui_click_as_trigger_button() {
        let openvr_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("openvr");
        let actions_raw = std::fs::read_to_string(openvr_dir.join("actions.json"))
            .expect("read assets/openvr/actions.json");
        let actions_json: serde_json::Value =
            serde_json::from_str(&actions_raw).expect("parse actions.json");

        let default_bindings = actions_json["default_bindings"]
            .as_array()
            .expect("default_bindings array");
        assert!(!default_bindings.is_empty());

        for entry in default_bindings {
            let binding_url = entry["binding_url"]
                .as_str()
                .expect("binding_url string");
            let raw = std::fs::read_to_string(openvr_dir.join(binding_url))
                .unwrap_or_else(|e| panic!("read {binding_url}: {e}"));
            let json: serde_json::Value =
                serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {binding_url}: {e}"));

            let sources = json["bindings"]["/actions/main"]["sources"]
                .as_array()
                .unwrap_or_else(|| panic!("{binding_url} missing /actions/main sources"));

            for hand_path in [
                "/user/hand/left/input/trigger",
                "/user/hand/right/input/trigger",
            ] {
                let src = sources
                    .iter()
                    .find(|s| s["path"].as_str() == Some(hand_path))
                    .unwrap_or_else(|| panic!("{binding_url} missing trigger source {hand_path}"));

                assert_eq!(
                    src["mode"].as_str(),
                    Some("button"),
                    "{binding_url} {hand_path} should use button mode instead of trigger physical click"
                );
                assert_eq!(
                    src["inputs"]["click"]["output"].as_str(),
                    Some(crate::ACTION_UI_CLICK),
                    "{binding_url} {hand_path} should bind click to UiClick"
                );
                assert!(
                    src.get("parameters").is_none(),
                    "{binding_url} {hand_path} should defer to SteamVR default button thresholds"
                );
            }

            let controller_type = entry["controller_type"]
                .as_str()
                .expect("controller_type string");
            let stick_path = match controller_type {
                "knuckles" => "/user/hand/right/input/thumbstick",
                "oculus_touch" => "/user/hand/right/input/joystick",
                other => panic!("unexpected controller_type {other}"),
            };
            let stick_btn = sources
                .iter()
                .find(|s| {
                    s["path"].as_str() == Some(stick_path) && s["mode"].as_str() == Some("button")
                })
                .unwrap_or_else(|| {
                    panic!("{binding_url} missing right stick button source {stick_path}")
                });
            assert_eq!(
                stick_btn["inputs"]["click"]["output"].as_str(),
                Some(crate::ACTION_TOGGLE_SPEAK),
                "{binding_url} {stick_path} click should toggle Speak HUD"
            );
            assert_eq!(
                stick_btn["inputs"]["double"]["output"].as_str(),
                Some(crate::ACTION_TOGGLE_TRANSLATE),
                "{binding_url} {stick_path} double should toggle Translate HUD"
            );
        }
    }
}
