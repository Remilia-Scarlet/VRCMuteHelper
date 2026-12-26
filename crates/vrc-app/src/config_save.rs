//! Shared debounced `config.json` persistence coordinator with retry-on-failure and exit flush.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use tracing::warn;
use vrc_core::{AppConfig, ConfigError, ModelEditError, ModelRegistry};

const DEBOUNCE: Duration = Duration::from_millis(500);
const RETRY: Duration = Duration::from_secs(5);

/// All modes and Slint callbacks share one deadline. A failed save stays pending.
#[derive(Clone)]
pub(crate) struct ConfigSave {
    config: Rc<RefCell<AppConfig>>,
    path: Rc<Path>,
    deadline: Rc<Cell<Option<Instant>>>,
}

impl ConfigSave {
    /// Create a debounced saver wrapping the shared in-memory `config` and target `path`.
    pub fn new(config: Rc<RefCell<AppConfig>>, path: PathBuf) -> Self {
        Self {
            config,
            path: path.into(),
            deadline: Rc::default(),
        }
    }

    /// Destination filesystem path of `config.json`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrow the current in-memory [`AppConfig`] immutably.
    pub fn config(&self) -> std::cell::Ref<'_, AppConfig> {
        self.config.borrow()
    }

    /// Schedule the write in the callback, even if the loop exits before draining its actions.
    pub fn edit<T>(&self, change: impl FnOnce(&mut AppConfig) -> T) -> T {
        let value = change(&mut self.config.borrow_mut());
        self.mark_dirty();
        value
    }

    /// Schedule a write only when the entire catalog transaction succeeds and changes data.
    /// A rejected edit or a no-op leaves any existing save/retry deadline intact.
    pub fn edit_models<T>(
        &self,
        edit: impl FnOnce(&mut ModelRegistry) -> Result<T, ModelEditError>,
    ) -> Result<(T, bool), ModelEditError> {
        let result = self.config.borrow_mut().edit_models(edit)?;
        if result.1 {
            self.mark_dirty();
        }
        Ok(result)
    }

    /// Mark configuration dirty and push the save deadline forward by the debounce window (`500 ms`).
    pub fn mark_dirty(&self) {
        self.deadline.set(Some(Instant::now() + DEBOUNCE));
    }

    /// Poll the pending deadline from the UI loop and flush to disk once expired.
    pub fn tick(&self) {
        if self.deadline.get().is_some_and(|at| Instant::now() >= at) {
            if let Err(err) = self.save_now() {
                warn!(%err, "Config save failed; will retry");
            }
        }
    }

    /// Immediately write pending dirty changes if a save is scheduled.
    pub fn flush(&self) -> Result<(), ConfigError> {
        if self.deadline.get().is_some() {
            self.save_now()?;
        }
        Ok(())
    }

    /// Unconditionally serialize and atomically save `config.json`, scheduling retry (`5 s`) on error.
    pub fn save_now(&self) -> Result<(), ConfigError> {
        let result = self.config.borrow().save(self.path());
        self.deadline
            .set(result.is_err().then(|| Instant::now() + RETRY));
        result
    }

    /// Return an RAII guard that calls [`Self::flush`] when dropped at UI loop exit.
    pub fn flush_on_exit(&self) -> FlushOnExit<'_> {
        FlushOnExit(self)
    }
}

/// One guard for the entire UI lifetime, including early returns from the VR loop.
#[must_use]
pub(crate) struct FlushOnExit<'a>(&'a ConfigSave);

impl Drop for FlushOnExit<'_> {
    fn drop(&mut self) {
        if let Err(err) = self.0.flush() {
            warn!(%err, "Failed to flush config.json on shutdown");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_edits_only_schedule_effective_commits_and_keep_existing_deadlines() {
        let save = ConfigSave::new(Rc::default(), Default::default());
        let unchanged = save.edit_models(|_| Ok(())).unwrap();
        assert!(!unchanged.1);
        assert!(save.deadline.get().is_none());
        save.edit_models(|models| models.enable_bailian_quickstart("key"))
            .unwrap();
        let deadline = save.deadline.get().unwrap();
        let failed = save.edit_models(|models| {
            models.enable_bailian_quickstart("another key")?;
            models.remove_provider("missing")
        });
        assert_eq!(failed, Err(ModelEditError::ProviderNotFound));
        assert_eq!(save.config().speak_provider.api_key, "key");
        assert_eq!(save.config().models.bailian().unwrap().api_key, "key");
        let repeated = save
            .edit_models(|models| models.enable_bailian_quickstart(" key "))
            .unwrap();
        assert!(!repeated.1);
        assert_eq!(save.deadline.get(), Some(deadline));
    }

    #[test]
    fn exit_flushes_callback_edits_before_the_debounce_expires() {
        let path = std::env::temp_dir().join(format!("vrc-exit-{}.json", std::process::id()));
        let save = ConfigSave::new(Rc::default(), path.clone());
        let callback = save.clone();
        {
            let _flush = save.flush_on_exit();
            callback.edit(|cfg| cfg.osc.auto_send = !cfg.osc.auto_send);
            assert!(save.deadline.get().is_some());
        }
        assert_eq!(callback.deadline.get(), None);
        assert_eq!(AppConfig::load(&path).unwrap(), *callback.config());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_write_is_retried_and_success_clears_shared_deadline() {
        let dir = std::env::temp_dir().join(format!("vrc-save-{}", std::process::id()));
        let path = dir.join("config.json");
        std::fs::write(&dir, "not a directory").unwrap();
        let save = ConfigSave::new(Rc::default(), path.clone());
        let callback = save.clone();
        // Even an explicit save with no preceding edits must create a pending retry.
        assert!(callback.save_now().is_err());
        assert!(save.deadline.get().unwrap() > Instant::now());
        assert!(save.flush().is_err());
        assert!(callback.deadline.get().unwrap() > Instant::now());
        std::fs::remove_file(&dir).unwrap();
        callback.deadline.set(Some(Instant::now()));
        save.tick();
        assert_eq!(callback.deadline.get(), None);
        assert_eq!(AppConfig::load(&path).unwrap(), AppConfig::default());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
