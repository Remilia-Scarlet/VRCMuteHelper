use std::cell::RefCell;
use std::rc::Rc;

use vrc_core::{AudioConfig, TranslateCaptureMode};
use vrc_render::{ComponentHandle, ModelRc, SettingsWindow, SharedString, VecModel};

use super::{ActionQueue, ConfigSave, SettingsAction, SettingsChange};

// Mode and process name are edited directly in Slint. Never repopulate those properties
// when refreshing a device list; read them back only when committing this window's draft.
#[derive(Default)]
struct AudioDraft {
    audio: AudioConfig,
    microphones: Vec<String>,
    outputs: Vec<String>,
}

impl AudioDraft {
    fn refresh_mics(&mut self, ui: &SettingsWindow, devices: Vec<String>) {
        self.microphones = devices;
        let (labels, index) = device_catalog(
            &mut self.microphones,
            &self.audio.microphone_device,
            "系统默认麦克风 (default)",
        );
        ui.set_mic_devices(labels);
        ui.set_selected_mic_index(index);
    }

    fn refresh_outputs(&mut self, ui: &SettingsWindow, devices: Vec<String>) {
        self.outputs = devices;
        let (labels, index) = device_catalog(
            &mut self.outputs,
            &self.audio.fallback_playback_device,
            "系统默认播放设备 (default)",
        );
        ui.set_output_devices(labels);
        ui.set_selected_output_index(index);
    }

    fn set_vad_field(&mut self, field: &str, value: f32) {
        match field {
            "sensitivity" => {
                self.audio.vad_sensitivity = ((value * 20.0).round() / 20.0).clamp(0.15, 0.85);
            }
            "hangover" => {
                self.audio.vad_silence_threshold_ms =
                    ((value / 50.0).round() * 50.0).clamp(300.0, 1500.0) as u64;
            }
            "preroll" => {
                self.audio.pre_roll_ms = ((value / 25.0).round() * 25.0).clamp(100.0, 500.0) as u64;
            }
            _ => {}
        }
    }

    fn snapshot(&self, ui: &SettingsWindow) -> AudioConfig {
        let mut audio = self.audio.clone();
        audio.translate_capture_mode = if ui.get_translate_capture_mode() == 1 {
            TranslateCaptureMode::PlaybackDevice
        } else {
            TranslateCaptureMode::ProcessLoopback
        };
        let process = ui.get_target_process_name();
        audio.target_process_name = match process.trim() {
            "" => AudioConfig::default().target_process_name,
            name => name.to_string(),
        };
        audio
    }
}

fn device_catalog(
    devices: &mut Vec<String>,
    selected: &str,
    default_label: &str,
) -> (ModelRc<SharedString>, i32) {
    devices.insert(0, "default".to_string());
    let mut labels: Vec<SharedString> = devices.iter().map(|name| name.as_str().into()).collect();
    labels[0] = default_label.into();
    let selected = selected.trim();
    let index = if selected.is_empty() || selected.eq_ignore_ascii_case("default") {
        0
    } else {
        match vrc_audio::matching_device_index(devices[1..].iter().map(String::as_str), selected) {
            Some(index) => index + 1,
            None => {
                // A temporarily unplugged device is not an explicit switch to system default.
                devices.push(selected.to_string());
                labels.push(format!("{selected}（当前不可用）").into());
                labels.len() - 1
            }
        }
    };
    (ModelRc::from(Rc::new(VecModel::from(labels))), index as i32)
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

pub(super) fn bind(
    ui: &SettingsWindow,
    save: &ConfigSave,
    actions: &ActionQueue,
    list_inputs: impl Fn() -> Vec<String> + 'static,
    list_outputs: impl Fn() -> Vec<String> + 'static,
) {
    let mut draft = AudioDraft {
        audio: save.config().audio.clone(),
        ..AudioDraft::default()
    };
    ui.set_translate_capture_mode(match draft.audio.translate_capture_mode {
        TranslateCaptureMode::ProcessLoopback => 0,
        TranslateCaptureMode::PlaybackDevice => 1,
    });
    ui.set_target_process_name(draft.audio.target_process_name.as_str().into());
    sync_vad_sliders_ui(ui, &draft.audio);
    draft.refresh_mics(ui, list_inputs());
    draft.refresh_outputs(ui, list_outputs());
    let draft = Rc::new(RefCell::new(draft));

    {
        let draft = Rc::clone(&draft);
        let weak = ui.as_weak();
        ui.on_refresh_mic_devices(move || {
            if let Some(ui) = weak.upgrade() {
                draft.borrow_mut().refresh_mics(&ui, list_inputs());
                ui.set_status_banner("已刷新本机麦克风列表".into());
                ui.set_status_banner_level(0);
            }
        });
    }
    {
        let draft = Rc::clone(&draft);
        let weak = ui.as_weak();
        ui.on_refresh_output_devices(move || {
            if let Some(ui) = weak.upgrade() {
                draft.borrow_mut().refresh_outputs(&ui, list_outputs());
                ui.set_status_banner("已刷新本机播放设备列表".into());
                ui.set_status_banner_level(0);
            }
        });
    }
    {
        let draft = Rc::clone(&draft);
        let weak = ui.as_weak();
        ui.on_select_mic_device(move |idx| {
            let mut draft = draft.borrow_mut();
            if let Some(name) = draft.microphones.get(idx as usize).cloned() {
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_banner(
                        format!("已选择麦克风: {name}（点击「保存并切换音频」立即生效）").into(),
                    );
                    ui.set_status_banner_level(0);
                }
                draft.audio.microphone_device = name;
            }
        });
    }
    {
        let draft = Rc::clone(&draft);
        let weak = ui.as_weak();
        ui.on_select_output_device(move |idx| {
            let mut draft = draft.borrow_mut();
            if let Some(name) = draft.outputs.get(idx as usize).cloned() {
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_banner(
                        format!("已选择环回播放设备: {name}（点击「保存并切换音频」生效）").into(),
                    );
                    ui.set_status_banner_level(0);
                }
                draft.audio.fallback_playback_device = name;
            }
        });
    }
    {
        let draft = Rc::clone(&draft);
        let weak = ui.as_weak();
        ui.on_toggle_local_vad(move || {
            let audio = &mut draft.borrow_mut().audio;
            audio.local_vad_enabled = !audio.local_vad_enabled;
            if let Some(ui) = weak.upgrade() {
                ui.set_local_vad_enabled(audio.local_vad_enabled);
            }
        });
    }
    {
        let draft = Rc::clone(&draft);
        let weak = ui.as_weak();
        ui.on_audio_field_changed(move |field, value| {
            let mut draft = draft.borrow_mut();
            draft.set_vad_field(field.as_str(), value);
            if let Some(ui) = weak.upgrade() {
                sync_vad_sliders_ui(&ui, &draft.audio);
            }
        });
    }

    let weak = ui.as_weak();
    let save = save.clone();
    let actions = Rc::clone(actions);
    ui.on_save_audio_clicked(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let audio = draft.borrow().snapshot(&ui);
        save.edit(|cfg| cfg.audio = audio.clone());
        actions
            .borrow_mut()
            .push(SettingsAction::Change(SettingsChange::AudioSaved { audio }));
    });
}
