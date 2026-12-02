use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};

thread_local! {
    static LAST_CREATED_WINDOW: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

/// Unified single-process Slint `Platform` backed by `MinimalSoftwareWindow`.
///
/// Hosts both offscreen VR HUD windows and (in Phase 4) the on-demand desktop
/// settings window through the same pure-CPU `SoftwareRenderer`.
pub struct VrcSlintPlatform {
    start_time: Instant,
}

impl VrcSlintPlatform {
    pub fn new() -> Self {
        Self {
            start_time: Instant::now(),
        }
    }

    /// Install the global Slint platform once per process.
    pub fn install() -> Result<(), PlatformError> {
        slint::platform::set_platform(Box::new(Self::new()))
            .map_err(|err| PlatformError::from(err.to_string()))
    }

    /// Take the most recently created `MinimalSoftwareWindow` from the current thread.
    pub fn take_last_window() -> Option<Rc<MinimalSoftwareWindow>> {
        LAST_CREATED_WINDOW.with(|slot| slot.borrow_mut().take())
    }
}

impl Default for VrcSlintPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform for VrcSlintPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        LAST_CREATED_WINDOW.with(|slot| {
            *slot.borrow_mut() = Some(window.clone());
        });
        Ok(window)
    }

    fn duration_since_start(&self) -> Duration {
        self.start_time.elapsed()
    }
}
