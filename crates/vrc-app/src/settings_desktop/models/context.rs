//! Shared callback dependencies and the single publication point for model changes.

use std::cell::RefCell;
use std::rc::Rc;
use vrc_core::{ModelEditError, ModelRegistry, TranslateMode};
use vrc_render::{ComponentHandle, SettingsWindow, Weak};

use super::{ActionQueue, ConfigSave, LocalModelSlot, ProbeSlot, SettingsAction, drafts::ManagerDrafts};
use crate::settings_actions::ActiveModels;

/// Clones refer to one window's pending drafts, probe slot, and optional local model slot,
/// without keeping the window alive.
#[derive(Clone)]
pub(super) struct Context {
    ui: Weak<SettingsWindow>,
    actions: ActionQueue,
    pub(super) save: ConfigSave,
    pub(super) drafts: Rc<RefCell<ManagerDrafts>>,
    pub(super) probe: ProbeSlot,
    pub(super) local_slot: Option<LocalModelSlot>,
}

impl Context {
    pub(super) fn new(
        ui: &SettingsWindow,
        save: &ConfigSave,
        actions: &ActionQueue,
        local_slot: Option<LocalModelSlot>,
    ) -> Self {
        Self {
            ui: ui.as_weak(),
            save: save.clone(),
            actions: Rc::clone(actions),
            drafts: Rc::default(),
            probe: Rc::default(),
            local_slot,
        }
    }

    /// Upgrade the weak component for the duration of a Slint callback only.
    pub(super) fn on<F: Fn(&Self, &SettingsWindow) + 'static>(&self, f: F) -> impl Fn() + use<F> {
        let ctx = self.clone();
        move || {
            if let Some(ui) = ctx.ui.upgrade() {
                f(&ctx, &ui);
            }
        }
    }

    /// As `on`, forwarding one Slint argument.
    pub(super) fn on_arg<T: 'static, F: Fn(&Self, &SettingsWindow, T) + 'static>(
        &self,
        f: F,
    ) -> impl Fn(T) + use<T, F> {
        let ctx = self.clone();
        move |arg| {
            if let Some(ui) = ctx.ui.upgrade() {
                f(&ctx, &ui, arg);
            }
        }
    }

    /// Publish one snapshot per effective edit, including multi-provider auto-save.
    pub(super) fn commit<T>(
        &self,
        banner: Option<&'static str>,
        edit: impl FnOnce(&mut ModelRegistry) -> Result<T, ModelEditError>,
    ) -> Result<(T, bool), ModelEditError> {
        let before = ActiveModels::capture(&self.save.config());
        let (value, changed) = self.save.edit_models(edit)?;
        if changed {
            self.publish(before, banner);
        }
        Ok((value, changed))
    }

    /// Mode is a Translate preference, not a registry binding.
    pub(super) fn set_mode(&self, mode: TranslateMode) -> bool {
        if self.save.config().translate_provider.mode == mode {
            return false;
        }
        let before = ActiveModels::capture(&self.save.config());
        self.save.edit(|cfg| cfg.set_translate_mode(mode));
        self.publish(before, None);
        true
    }

    fn publish(&self, before: ActiveModels, banner_message: Option<&'static str>) {
        let change = before.saved(&self.save.config(), banner_message);
        self.push_action(SettingsAction::Change(change));
    }

    pub(super) fn push_action(&self, action: SettingsAction) {
        self.actions.borrow_mut().push(action);
    }

    pub(super) fn show_banner_error(ui: &SettingsWindow, err: &ModelEditError) {
        ui.set_status_banner(error_message(err).into());
        ui.set_status_banner_level(3);
    }
}

pub(super) fn show_manager_error(ui: &SettingsWindow, err: &ModelEditError) {
    ui.set_mgr_probe_status(error_message(err).into());
    ui.set_mgr_probe_status_level(3);
}

pub(super) fn error_message(err: &ModelEditError) -> String {
    match err {
        ModelEditError::EmptyApiKey => "请先粘贴阿里百炼 API Key（sk-...）".into(),
        ModelEditError::EmptyModelName => "请填写模型名称（Model ID）".into(),
        ModelEditError::DuplicateModel {
            capability,
            model_name,
        } => format!(
            "该服务商下已存在{}模型「{model_name}」，请勿重复添加",
            capability.display_label()
        ),
        ModelEditError::ProviderNotFound => "服务商不存在，请重新选择".into(),
        ModelEditError::ModelNotFound | ModelEditError::InvalidModelRef => {
            "模型不存在，请重新选择".into()
        }
        ModelEditError::BuiltinModelProtected => "内置推荐模型不可修改或删除".into(),
        ModelEditError::BuiltinProviderProtected => "内置百炼服务商不可删除或重复添加".into(),
        ModelEditError::CapabilityMismatch { .. } => "模型能力不匹配，请重新选择".into(),
    }
}
