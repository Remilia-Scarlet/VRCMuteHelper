//! Coordinator tying Speak / Translate HUD visibility to local inference runtime preloading,
//! top-of-window "本地模型加载中" indicators, keep-alive pinning, and the post-close idle
//! unload countdown (using `LocalModelsConfig::effective_idle_unload_secs()`, default 50s).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use vrc_core::{AppConfig, LocalHardwareProfile, TranslateMode, LOCAL_PROVIDER_ID};
use vrc_render::{SpeakHudHost, TranslateHudHost};
use vrc_speech::{LocalGateway, LocalRuntimeStatus};

/// Local model requirements currently active for a single HUD window.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WindowLocalReqs {
    pub(crate) open: bool,
    pub(crate) asr_model_id: Option<String>,
    pub(crate) mt_model_id: Option<String>,
}

impl WindowLocalReqs {
    /// Resolve the local ASR / MT models needed by the Speak HUD under `cfg`.
    pub(crate) fn for_speak(cfg: &AppConfig, open: bool) -> Self {
        if !open {
            return Self::default();
        }
        let asr_model_id = cfg
            .models
            .active_speak_asr()
            .filter(|m| m.provider_id == LOCAL_PROVIDER_ID)
            .map(|m| m.model_id);
        let translate_enabled = cfg.speak_provider.translate_en
            || cfg.speak_provider.translate_ja
            || cfg.speak_provider.translate_ko;
        let mt_model_id = if translate_enabled {
            cfg.models
                .active_speak_translate()
                .filter(|m| m.provider_id == LOCAL_PROVIDER_ID)
                .map(|m| m.model_id)
        } else {
            None
        };
        Self {
            open: true,
            asr_model_id,
            mt_model_id,
        }
    }

    /// Resolve the local ASR / MT models needed by the Translate HUD under `cfg`.
    pub(crate) fn for_translate(cfg: &AppConfig, open: bool) -> Self {
        if !open {
            return Self::default();
        }
        let (asr_model_id, mt_model_id) = match cfg.translate_provider.mode {
            TranslateMode::CascadeAsrMt => (
                cfg.models
                    .active_translate_cascade_asr()
                    .filter(|m| m.provider_id == LOCAL_PROVIDER_ID)
                    .map(|m| m.model_id),
                cfg.models
                    .active_translate_cascade_translate()
                    .filter(|m| m.provider_id == LOCAL_PROVIDER_ID)
                    .map(|m| m.model_id),
            ),
            TranslateMode::LiveTranslate => (None, None),
        };
        Self {
            open: true,
            asr_model_id,
            mt_model_id,
        }
    }
}

struct InFlightPreload {
    model_id: String,
    hardware_profile: LocalHardwareProfile,
    cancel_tx: watch::Sender<bool>,
    active: Arc<AtomicBool>,
}

impl InFlightPreload {
    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }
}

/// Main-thread coordinator synchronizing HUD visibility with [`LocalGateway`] preloading and
/// keep-alive pinning across VR, Desktop, and Preview loops.
pub(crate) struct LocalHudLifecycle {
    gateway: LocalGateway,
    tokio_handle: TokioHandle,
    last_any_open: bool,
    last_pinned_asr: HashSet<String>,
    last_speak_reqs: WindowLocalReqs,
    last_translate_reqs: WindowLocalReqs,
    last_hardware_profile: Option<LocalHardwareProfile>,
    asr_preloads: HashMap<String, InFlightPreload>,
    mt_preload: Option<InFlightPreload>,
    applied_speak_loading: bool,
    applied_translate_loading: bool,
}

impl LocalHudLifecycle {
    /// Create a new coordinator bound to the shared [`LocalGateway`] and Tokio runtime.
    pub(crate) fn new(gateway: LocalGateway, tokio_handle: TokioHandle) -> Self {
        Self {
            gateway,
            tokio_handle,
            last_any_open: false,
            last_pinned_asr: HashSet::new(),
            last_speak_reqs: WindowLocalReqs::default(),
            last_translate_reqs: WindowLocalReqs::default(),
            last_hardware_profile: None,
            asr_preloads: HashMap::new(),
            mt_preload: None,
            applied_speak_loading: false,
            applied_translate_loading: false,
        }
    }

    /// Reconcile current HUD visibility and model configuration with local runtime keep-alive,
    /// per-model ASR pinning, background preloading, and the top-of-window "本地模型加载中" indicator.
    ///
    /// Returns `true` if either HUD's `local_model_loading` property changed.
    pub(crate) fn sync(
        &mut self,
        cfg: &AppConfig,
        speak_visible: bool,
        translate_visible: bool,
        speak_hud: &SpeakHudHost,
        translate_hud: &TranslateHudHost,
    ) -> bool {
        let speak_reqs = WindowLocalReqs::for_speak(cfg, speak_visible);
        let translate_reqs = WindowLocalReqs::for_translate(cfg, translate_visible);
        let any_open = speak_visible || translate_visible;
        let hw = cfg.local_models.hardware_profile;

        // 1. Keep `llama-server` pinned while either HUD is open; start idle unload countdown
        //    only once both Speak and Translate HUDs are closed.
        if any_open != self.last_any_open {
            self.last_any_open = any_open;
            self.gateway.set_llama_keep_alive(any_open);
            if any_open {
                info!("HUD opened; pinning local llama-server against idle unload");
            } else {
                info!(
                    idle_unload_secs = cfg.local_models.effective_idle_unload_secs(),
                    "Both Speak and Translate HUDs closed; starting local runtime idle unload countdown"
                );
                for (_, p) in self.asr_preloads.drain() {
                    p.cancel();
                }
                if let Some(p) = self.mt_preload.take() {
                    p.cancel();
                }
            }
        }

        // 2. Pin each open HUD's local ASR model independently so closing one HUD only starts
        //    the idle unload timer for that HUD's model.
        let mut pinned_asr = HashSet::new();
        if let Some(id) = speak_reqs.asr_model_id.as_ref() {
            pinned_asr.insert(id.clone());
        }
        if let Some(id) = translate_reqs.asr_model_id.as_ref() {
            pinned_asr.insert(id.clone());
        }
        if pinned_asr != self.last_pinned_asr {
            for (id, preload) in self.asr_preloads.iter() {
                if !pinned_asr.contains(id) {
                    preload.cancel();
                }
            }
            self.asr_preloads.retain(|id, _| pinned_asr.contains(id));
            self.gateway.set_pinned_sherpa_models(pinned_asr.clone());
            self.last_pinned_asr = pinned_asr;
        }

        // Clear finished preload trackers.
        self.asr_preloads.retain(|_, p| p.is_active());
        if self.mt_preload.as_ref().is_some_and(|p| !p.is_active()) {
            self.mt_preload = None;
        }

        // 3. Diff ASR, MT, and hardware profile independently so unrelated changes on one HUD
        //    never trigger preloading or restart for the other HUD's models.
        let running_mt = match self.gateway.status_snapshot() {
            LocalRuntimeStatus::Running { model_id, .. }
            | LocalRuntimeStatus::Starting { model_id } => Some(model_id),
            LocalRuntimeStatus::Stopped => None,
        };
        let plan = plan_preload_actions(
            &self.last_speak_reqs,
            &speak_reqs,
            &self.last_translate_reqs,
            &translate_reqs,
            self.last_hardware_profile,
            hw,
            running_mt.as_deref(),
        );

        for asr_id in plan.asr_models {
            self.ensure_asr_preloaded(&asr_id, hw);
        }
        if let Some(target) = plan.mt_target {
            self.ensure_mt_preloaded(&target.model_id, hw, target.force_restart);
        }

        self.last_speak_reqs = speak_reqs.clone();
        self.last_translate_reqs = translate_reqs.clone();
        self.last_hardware_profile = next_recorded_hardware_profile(
            self.last_hardware_profile,
            hw,
            any_open,
            speak_reqs.mt_model_id.is_some() || translate_reqs.mt_model_id.is_some(),
            running_mt.is_some(),
        );

        // 4. Reflect live loading status on each open HUD strictly for its own models.
        let llama_status = self.gateway.status_snapshot();
        let speak_loading = self.is_window_loading(&speak_reqs, &llama_status);
        let translate_loading = self.is_window_loading(&translate_reqs, &llama_status);

        let mut changed = false;
        if speak_loading != self.applied_speak_loading {
            self.applied_speak_loading = speak_loading;
            speak_hud.ui.set_local_model_loading(speak_loading);
            changed = true;
        }
        if translate_loading != self.applied_translate_loading {
            self.applied_translate_loading = translate_loading;
            translate_hud.ui.set_local_model_loading(translate_loading);
            changed = true;
        }
        changed
    }

    fn is_window_loading(&self, reqs: &WindowLocalReqs, llama_status: &LocalRuntimeStatus) -> bool {
        if !reqs.open {
            return false;
        }
        let asr_loading = reqs.asr_model_id.as_deref().is_some_and(|id| {
            let st = self.gateway.sherpa_model_status_snapshot(id);
            is_model_loading(Some(id), &st, self.asr_preloads.get(id))
        });
        asr_loading
            || is_model_loading(
                reqs.mt_model_id.as_deref(),
                llama_status,
                self.mt_preload.as_ref(),
            )
    }

    fn ensure_asr_preloaded(&mut self, model_id: &str, hardware_profile: LocalHardwareProfile) {
        if matches!(
            self.gateway.sherpa_model_status_snapshot(model_id),
            LocalRuntimeStatus::Running { model_id: ref running_id, .. }
                if running_id == model_id
        ) {
            return;
        }
        if self
            .asr_preloads
            .get(model_id)
            .is_some_and(|p| p.is_active())
        {
            return;
        }
        let preload = self.spawn_preload(model_id, hardware_profile);
        self.asr_preloads.insert(model_id.to_string(), preload);
    }

    fn ensure_mt_preloaded(
        &mut self,
        model_id: &str,
        hardware_profile: LocalHardwareProfile,
        force_restart: bool,
    ) {
        if !force_restart {
            if matches!(
                self.gateway.status_snapshot(),
                LocalRuntimeStatus::Running { model_id: ref running_id, .. }
                    if running_id == model_id
            ) {
                return;
            }
            if self.mt_preload.as_ref().is_some_and(|p| {
                p.is_active()
                    && p.model_id == model_id
                    && p.hardware_profile == hardware_profile
            }) {
                return;
            }
        }
        if let Some(old) = self.mt_preload.take() {
            old.cancel();
        }
        self.mt_preload = Some(self.spawn_preload(model_id, hardware_profile));
    }

    fn spawn_preload(
        &self,
        model_id: &str,
        hardware_profile: LocalHardwareProfile,
    ) -> InFlightPreload {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let active = Arc::new(AtomicBool::new(true));
        let active_bg = Arc::clone(&active);
        let gateway = self.gateway.clone();
        let model_owned = model_id.to_string();
        info!(model = %model_owned, "Preloading local model for opened HUD");
        self.tokio_handle.spawn(async move {
            match gateway.preload_model(&model_owned, cancel_rx).await {
                Ok(()) => debug!(model = %model_owned, "Local model preload ready"),
                Err(err) => warn!(model = %model_owned, %err, "Local model preload failed"),
            }
            active_bg.store(false, Ordering::Release);
        });
        InFlightPreload {
            model_id: model_id.to_string(),
            hardware_profile,
            cancel_tx,
            active,
        }
    }
}

/// Target local translation model to preload or restart via `llama-server`.
#[derive(Debug, PartialEq, Eq)]
struct MtPreloadTarget {
    model_id: String,
    force_restart: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PreloadPlan {
    asr_models: Vec<String>,
    mt_target: Option<MtPreloadTarget>,
}

/// Independently diff Speak/Translate ASR slots, MT slots, and hardware profile so unrelated
/// changes on one HUD never trigger preloads or restarts for the other HUD's models.
fn plan_preload_actions(
    prev_speak: &WindowLocalReqs,
    curr_speak: &WindowLocalReqs,
    prev_translate: &WindowLocalReqs,
    curr_translate: &WindowLocalReqs,
    prev_hw: Option<LocalHardwareProfile>,
    curr_hw: LocalHardwareProfile,
    running_mt: Option<&str>,
) -> PreloadPlan {
    let mut asr_models = Vec::new();
    for (prev, curr) in [
        (&prev_speak.asr_model_id, &curr_speak.asr_model_id),
        (&prev_translate.asr_model_id, &curr_translate.asr_model_id),
    ] {
        if curr != prev {
            if let Some(id) = curr.as_ref() {
                if !asr_models.contains(id) {
                    asr_models.push(id.clone());
                }
            }
        }
    }

    let any_open = curr_speak.open || curr_translate.open;
    let hw_changed = any_open && prev_hw.is_some_and(|prev| prev != curr_hw);
    let mt_target = desired_mt_model(
        prev_speak.mt_model_id.as_deref(),
        curr_speak.mt_model_id.as_deref(),
        prev_translate.mt_model_id.as_deref(),
        curr_translate.mt_model_id.as_deref(),
        hw_changed,
        running_mt,
    );

    PreloadPlan {
        asr_models,
        mt_target,
    }
}

/// Compute the next `last_hardware_profile` snapshot after a `sync` tick.
///
/// Preserves the previous profile when:
/// - Both HUDs are closed (so profile edits during the idle grace window still restart on reopen).
/// - A HUD is open without any local MT requirement while `llama-server` is still active under the
///   older profile (pinned by `any_open`), so re-enabling local MT still triggers an eager restart.
fn next_recorded_hardware_profile(
    prev_hw: Option<LocalHardwareProfile>,
    curr_hw: LocalHardwareProfile,
    any_open: bool,
    any_mt_wanted: bool,
    llama_active: bool,
) -> Option<LocalHardwareProfile> {
    if any_open && (any_mt_wanted || !llama_active) {
        Some(curr_hw)
    } else {
        prev_hw
    }
}

/// Decide whether the shared single-instance `llama-server` needs a preload or forced restart.
///
/// Priority:
/// 1. A window that just enabled or switched to a concrete local MT model (Speak before
///    Translate). If `hw_changed` is also true, force a restart under the new profile.
/// 2. Otherwise, only when `hw_changed` is true, force-restart the currently running MT model if
///    still required by either HUD; if not, fall back to Speak -> Translate.
fn desired_mt_model(
    prev_speak_mt: Option<&str>,
    curr_speak_mt: Option<&str>,
    prev_translate_mt: Option<&str>,
    curr_translate_mt: Option<&str>,
    hw_changed: bool,
    running_mt: Option<&str>,
) -> Option<MtPreloadTarget> {
    let newly_selected = if curr_speak_mt != prev_speak_mt && curr_speak_mt.is_some() {
        curr_speak_mt
    } else if curr_translate_mt != prev_translate_mt && curr_translate_mt.is_some() {
        curr_translate_mt
    } else {
        None
    };
    if let Some(model_id) = newly_selected {
        return Some(MtPreloadTarget {
            model_id: model_id.to_string(),
            force_restart: hw_changed,
        });
    }

    if !hw_changed {
        return None;
    }

    let active_running =
        running_mt.filter(|id| curr_speak_mt == Some(*id) || curr_translate_mt == Some(*id));
    let model_id = active_running.or(curr_speak_mt).or(curr_translate_mt)?;
    Some(MtPreloadTarget {
        model_id: model_id.to_string(),
        force_restart: true,
    })
}

fn is_model_loading(
    wanted_model_id: Option<&str>,
    status: &LocalRuntimeStatus,
    preload: Option<&InFlightPreload>,
) -> bool {
    let Some(id) = wanted_model_id else {
        return false;
    };
    if matches!(status, LocalRuntimeStatus::Starting { model_id } if model_id == id) {
        return true;
    }
    preload.is_some_and(|p| p.model_id == id && p.is_active())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vrc_core::{builtin_local_models, make_model_ref, BAILIAN_PROVIDER_ID};

    fn config_with_local_models() -> AppConfig {
        let mut cfg = AppConfig::default();
        if let Some(local) = cfg.models.provider_mut(LOCAL_PROVIDER_ID) {
            local.models = builtin_local_models()
                .iter()
                .map(|spec| spec.to_model_config())
                .collect();
        }
        cfg
    }

    #[test]
    fn speak_reqs_collect_local_asr_and_only_include_mt_when_target_enabled() {
        let mut cfg = config_with_local_models();
        cfg.models.speak_asr_ref = Some(make_model_ref(
            LOCAL_PROVIDER_ID,
            "sherpa-funasr-nano-int8",
        ));
        cfg.models.speak_translate_ref = Some(make_model_ref(LOCAL_PROVIDER_ID, "qwen3-1.7b-q4"));
        cfg.speak_provider.translate_en = false;
        cfg.speak_provider.translate_ja = false;
        cfg.speak_provider.translate_ko = false;

        // Closed HUD requires nothing.
        let closed = WindowLocalReqs::for_speak(&cfg, false);
        assert!(!closed.open);
        assert!(closed.asr_model_id.is_none());
        assert!(closed.mt_model_id.is_none());

        // Open HUD with translation checkboxes off preloads ASR only.
        let open_asr_only = WindowLocalReqs::for_speak(&cfg, true);
        assert_eq!(
            open_asr_only.asr_model_id.as_deref(),
            Some("sherpa-funasr-nano-int8")
        );
        assert!(open_asr_only.mt_model_id.is_none());

        // Enabling a translation target adds local MT to requirements.
        cfg.speak_provider.translate_en = true;
        let open_both = WindowLocalReqs::for_speak(&cfg, true);
        assert_eq!(
            open_both.asr_model_id.as_deref(),
            Some("sherpa-funasr-nano-int8")
        );
        assert_eq!(open_both.mt_model_id.as_deref(), Some("qwen3-1.7b-q4"));
    }

    #[test]
    fn translate_reqs_respect_mode_and_ignore_cloud_models() {
        let mut cfg = config_with_local_models();
        cfg.translate_provider.mode = TranslateMode::CascadeAsrMt;
        cfg.models.translate_cascade_asr_ref = Some(make_model_ref(
            LOCAL_PROVIDER_ID,
            "sherpa-qwen3-asr-1.7b-int8",
        ));
        cfg.models.translate_cascade_translate_ref =
            Some(make_model_ref(BAILIAN_PROVIDER_ID, "deepseek-v4.1-flash"));

        let cascade = WindowLocalReqs::for_translate(&cfg, true);
        assert_eq!(
            cascade.asr_model_id.as_deref(),
            Some("sherpa-qwen3-asr-1.7b-int8")
        );
        assert!(cascade.mt_model_id.is_none());

        cfg.translate_provider.mode = TranslateMode::LiveTranslate;
        let live = WindowLocalReqs::for_translate(&cfg, true);
        assert!(live.asr_model_id.is_none());
        assert!(live.mt_model_id.is_none());
    }

    #[test]
    fn dual_hud_independent_diff_does_not_reload_other_window_asr_or_mt() {
        let prev_speak = WindowLocalReqs {
            open: true,
            asr_model_id: Some("sherpa-funasr-nano-int8".to_string()),
            mt_model_id: None,
        };
        let prev_translate = WindowLocalReqs {
            open: true,
            asr_model_id: Some("sherpa-sensevoice-small-int8".to_string()),
            mt_model_id: None,
        };

        // 1) Toggling Speak translation on must preload MT only, never touching either ASR.
        let speak_with_mt = WindowLocalReqs {
            mt_model_id: Some("qwen3-1.7b-q4".to_string()),
            ..prev_speak.clone()
        };
        let plan = plan_preload_actions(
            &prev_speak,
            &speak_with_mt,
            &prev_translate,
            &prev_translate,
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::CpuSafe,
            None,
        );
        assert!(plan.asr_models.is_empty());
        assert_eq!(
            plan.mt_target,
            Some(MtPreloadTarget {
                model_id: "qwen3-1.7b-q4".to_string(),
                force_restart: false,
            })
        );

        // 2) Changing hardware profile restarts only MT, never ASR.
        let hw_plan = plan_preload_actions(
            &speak_with_mt,
            &speak_with_mt,
            &prev_translate,
            &prev_translate,
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::GpuVulkan,
            Some("qwen3-1.7b-q4"),
        );
        assert!(hw_plan.asr_models.is_empty());
        assert_eq!(
            hw_plan.mt_target,
            Some(MtPreloadTarget {
                model_id: "qwen3-1.7b-q4".to_string(),
                force_restart: true,
            })
        );

        // 3) Opening both HUDs with different local ASR models preloads both independently.
        let closed = WindowLocalReqs::default();
        let both_open = plan_preload_actions(
            &closed,
            &prev_speak,
            &closed,
            &prev_translate,
            None,
            LocalHardwareProfile::CpuSafe,
            None,
        );
        assert_eq!(
            both_open.asr_models,
            vec![
                "sherpa-funasr-nano-int8".to_string(),
                "sherpa-sensevoice-small-int8".to_string(),
            ]
        );
        assert!(both_open.mt_target.is_none());
    }

    #[test]
    fn first_open_with_gpu_profile_does_not_trigger_fake_hw_restart() {
        let closed = WindowLocalReqs::default();
        let speak_open = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: Some("qwen3-1.7b-q4".to_string()),
        };
        let plan = plan_preload_actions(
            &closed,
            &speak_open,
            &closed,
            &closed,
            None,
            LocalHardwareProfile::GpuVulkan,
            None,
        );
        assert_eq!(
            plan.mt_target,
            Some(MtPreloadTarget {
                model_id: "qwen3-1.7b-q4".to_string(),
                force_restart: false,
            })
        );
    }

    #[test]
    fn hw_change_while_other_window_disables_mt_still_restarts_remaining_mt() {
        let prev_speak = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: Some("model-speak".to_string()),
        };
        let curr_speak = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: None,
        };
        let translate_reqs = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: Some("model-translate".to_string()),
        };
        let plan = plan_preload_actions(
            &prev_speak,
            &curr_speak,
            &translate_reqs,
            &translate_reqs,
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::GpuVulkan,
            Some("model-translate"),
        );
        assert_eq!(
            plan.mt_target,
            Some(MtPreloadTarget {
                model_id: "model-translate".to_string(),
                force_restart: true,
            })
        );
    }

    #[test]
    fn hw_change_prefers_currently_running_mt_over_other_window() {
        let speak = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: Some("model-speak".to_string()),
        };
        let translate = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: Some("model-translate".to_string()),
        };

        // Currently running Translate model stays selected on profile change.
        let plan_running = plan_preload_actions(
            &speak,
            &speak,
            &translate,
            &translate,
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::GpuVulkan,
            Some("model-translate"),
        );
        assert_eq!(
            plan_running.mt_target,
            Some(MtPreloadTarget {
                model_id: "model-translate".to_string(),
                force_restart: true,
            })
        );

        // Stale or absent running model falls back to Speak -> Translate order.
        let plan_stale = plan_preload_actions(
            &speak,
            &speak,
            &translate,
            &translate,
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::GpuVulkan,
            Some("model-obsolete"),
        );
        assert_eq!(
            plan_stale.mt_target,
            Some(MtPreloadTarget {
                model_id: "model-speak".to_string(),
                force_restart: true,
            })
        );

        let closed = WindowLocalReqs::default();
        let plan_translate_only = plan_preload_actions(
            &closed,
            &closed,
            &translate,
            &translate,
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::GpuVulkan,
            None,
        );
        assert_eq!(
            plan_translate_only.mt_target,
            Some(MtPreloadTarget {
                model_id: "model-translate".to_string(),
                force_restart: true,
            })
        );
    }

    #[test]
    fn closing_one_window_mt_without_hw_change_does_not_touch_other_window() {
        let prev_speak = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: Some("model-speak".to_string()),
        };
        let curr_speak = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: None,
        };
        let translate = WindowLocalReqs {
            open: true,
            asr_model_id: None,
            mt_model_id: Some("model-translate".to_string()),
        };
        let plan = plan_preload_actions(
            &prev_speak,
            &curr_speak,
            &translate,
            &translate,
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::CpuSafe,
            Some("model-speak"),
        );
        assert!(plan.mt_target.is_none());
    }

    #[test]
    fn hw_change_while_mt_disabled_and_llama_still_active_restarts_on_reenable() {
        let speak_no_mt = WindowLocalReqs {
            open: true,
            asr_model_id: Some("sherpa-funasr-nano-int8".to_string()),
            mt_model_id: None,
        };
        let speak_with_mt = WindowLocalReqs {
            mt_model_id: Some("qwen3-1.7b-q4".to_string()),
            ..speak_no_mt.clone()
        };
        let closed = WindowLocalReqs::default();

        // While Speak is open without MT and llama-server is still running on CpuSafe,
        // switching hardware profile to GpuVulkan must not overwrite `last_hardware_profile`.
        let recorded = next_recorded_hardware_profile(
            Some(LocalHardwareProfile::CpuSafe),
            LocalHardwareProfile::GpuVulkan,
            true,
            false,
            true,
        );
        assert_eq!(recorded, Some(LocalHardwareProfile::CpuSafe));

        // When both HUDs are closed, profile edits must also preserve the previous profile.
        assert_eq!(
            next_recorded_hardware_profile(
                Some(LocalHardwareProfile::CpuSafe),
                LocalHardwareProfile::GpuVulkan,
                false,
                false,
                true,
            ),
            Some(LocalHardwareProfile::CpuSafe)
        );

        // When llama-server is stopped (inactive), an open HUD without MT records the new profile.
        assert_eq!(
            next_recorded_hardware_profile(
                Some(LocalHardwareProfile::CpuSafe),
                LocalHardwareProfile::GpuVulkan,
                true,
                false,
                false,
            ),
            Some(LocalHardwareProfile::GpuVulkan)
        );

        // Re-enabling Speak MT now sees the profile mismatch and forces an eager restart.
        let plan = plan_preload_actions(
            &speak_no_mt,
            &speak_with_mt,
            &closed,
            &closed,
            recorded,
            LocalHardwareProfile::GpuVulkan,
            Some("qwen3-1.7b-q4"),
        );
        assert_eq!(
            plan.mt_target,
            Some(MtPreloadTarget {
                model_id: "qwen3-1.7b-q4".to_string(),
                force_restart: true,
            })
        );
    }

    #[test]
    fn is_model_loading_tracks_starting_status_and_inflight_preload() {
        let (tx, _rx) = watch::channel(false);
        let active = Arc::new(AtomicBool::new(true));
        let preload = InFlightPreload {
            model_id: "qwen3-1.7b-q4".to_string(),
            hardware_profile: LocalHardwareProfile::CpuSafe,
            cancel_tx: tx,
            active: Arc::clone(&active),
        };

        assert!(is_model_loading(
            Some("qwen3-1.7b-q4"),
            &LocalRuntimeStatus::Stopped,
            Some(&preload)
        ));
        assert!(!is_model_loading(
            Some("other-model"),
            &LocalRuntimeStatus::Stopped,
            Some(&preload)
        ));

        active.store(false, Ordering::Release);
        assert!(!is_model_loading(
            Some("qwen3-1.7b-q4"),
            &LocalRuntimeStatus::Stopped,
            Some(&preload)
        ));
        assert!(is_model_loading(
            Some("qwen3-1.7b-q4"),
            &LocalRuntimeStatus::Starting {
                model_id: "qwen3-1.7b-q4".to_string()
            },
            None
        ));
    }
}
