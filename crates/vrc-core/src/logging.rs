use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::Mutex;

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter, Layer};

/// Initialize `tracing` subscriber:
/// - **Terminal (`stdout`)**: always prints only important `INFO` / `WARN` / `ERROR` messages
///   (unless overridden via `RUST_LOG`).
/// - **Debug file (`logs/debug.log`)**: only created when `debug_file_enabled` is `true`
///   (e.g. `--debug`), capturing full `DEBUG` diagnostics without ANSI escape codes.
///
/// Returns the path to `logs/debug.log` if file logging was activated.
pub fn init_logging(debug_file_enabled: bool) -> Option<PathBuf> {
    let console_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let console_layer = fmt::layer()
        .with_target(false)
        .with_filter(console_filter);

    if debug_file_enabled {
        let log_dir = PathBuf::from("logs");
        let _ = fs::create_dir_all(&log_dir);
        let log_path = log_dir.join("debug.log");

        if let Ok(file) = File::create(&log_path) {
            let file_filter = EnvFilter::new(
                "info,vrc_app=debug,vrc_core=debug,vrc_openvr=debug,vrc_render=debug,vrc_audio=debug,vrc_speech=debug",
            );
            let file_layer = fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .with_writer(Mutex::new(file))
                .with_filter(file_filter);

            let _ = tracing_subscriber::registry()
                .with(console_layer)
                .with(file_layer)
                .try_init();
            return Some(log_path);
        }
    }

    let _ = tracing_subscriber::registry()
        .with(console_layer)
        .try_init();
    None
}
