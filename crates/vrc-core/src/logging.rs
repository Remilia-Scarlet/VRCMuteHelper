//! Application logging setup for console and persistent log files.
//!
//! By default every run mirrors `stdout` logs (`INFO` / `WARN` / `ERROR`, or the `RUST_LOG`
//! override) into a daily log file under the config-adjacent `logs/` directory so users can
//! inspect runtime warnings and errors even in release builds without a console window.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{Local, NaiveDate};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter, Layer};

/// Filename prefix for daily application log files.
const DAILY_LOG_PREFIX: &str = "vrc-mute-helper-";
/// Filename suffix for daily application log files.
const DAILY_LOG_SUFFIX: &str = ".log";

/// Maximum number of daily application log files retained on startup.
pub const DEFAULT_MAX_DAILY_LOG_FILES: usize = 7;

/// Maximum existing size (in bytes) of today's daily log file before startup truncates it
/// to avoid unbounded growth after a tight error loop (10 MiB).
pub const DEFAULT_MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Paths of log files activated during [`init_logging`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoggingPaths {
    /// Daily `INFO+` (or `RUST_LOG`) application log file, enabled by default when writable.
    pub app_log: Option<PathBuf>,
    /// Per-run verbose `DEBUG` log file (`debug.log`), enabled only when `--debug` is active.
    pub debug_log: Option<PathBuf>,
}

/// Resolve the `logs` directory right beside `config.json`
/// (e.g. `%AppData%\VRCMuteHelper\logs` in standard mode, or `<exe_dir>\logs` in portable mode).
///
/// Falls back to `./logs` if `config_path` has no non-empty parent directory.
pub fn log_dir_beside_config(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("logs")
}

/// Initialize the global `tracing` subscriber with:
/// - **Terminal (`stdout`)**: prints `INFO` / `WARN` / `ERROR` messages (or `RUST_LOG` override).
/// - **Daily app log (`<log_dir>/vrc-mute-helper-YYYY-MM-DD.log`)**: always enabled when writable,
///   mirroring the same level as `stdout` without ANSI escape codes, appended across restarts on
///   the same day, and automatically pruned to keep the latest [`DEFAULT_MAX_DAILY_LOG_FILES`]
///   daily files.
/// - **Debug file (`<log_dir>/debug.log`)**: only created when `debug_file_enabled` is `true`
///   (e.g. `--debug`), capturing full `DEBUG` diagnostics for workspace crates without ANSI codes.
///
/// Returns the paths of the log files that were successfully opened.
pub fn init_logging(log_dir: &Path, debug_file_enabled: bool) -> LoggingPaths {
    let console_filter = default_app_filter();
    let console_layer = fmt::layer()
        .with_target(false)
        .with_filter(console_filter);

    let today = Local::now().date_naive();
    let mut paths = LoggingPaths::default();

    let app_file_layer = match open_app_log_file(
        log_dir,
        today,
        DEFAULT_MAX_LOG_FILE_BYTES,
        DEFAULT_MAX_DAILY_LOG_FILES,
    ) {
        Ok((app_log_path, file)) => {
            paths.app_log = Some(app_log_path);
            Some(
                fmt::layer()
                    .with_ansi(false)
                    .with_target(true)
                    .with_writer(Mutex::new(file))
                    .with_filter(default_app_filter()),
            )
        }
        Err(_) => None,
    };

    let debug_file_layer = if debug_file_enabled {
        let _ = fs::create_dir_all(log_dir);
        let debug_log_path = log_dir.join("debug.log");
        match File::create(&debug_log_path) {
            Ok(file) => {
                paths.debug_log = Some(debug_log_path);
                let file_filter = EnvFilter::new(
                    "info,vrc_app=debug,vrc_core=debug,vrc_openvr=debug,vrc_render=debug,vrc_audio=debug,vrc_speech=debug",
                );
                Some(
                    fmt::layer()
                        .with_ansi(false)
                        .with_target(true)
                        .with_writer(Mutex::new(file))
                        .with_filter(file_filter),
                )
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let _ = tracing_subscriber::registry()
        .with(console_layer)
        .with(app_file_layer)
        .with(debug_file_layer)
        .try_init();

    paths
}

fn default_app_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}

fn daily_log_filename(date: NaiveDate) -> String {
    format!(
        "{DAILY_LOG_PREFIX}{}{DAILY_LOG_SUFFIX}",
        date.format("%Y-%m-%d")
    )
}

fn is_daily_log_filename(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix(DAILY_LOG_PREFIX)
        .and_then(|s| s.strip_suffix(DAILY_LOG_SUFFIX))
    else {
        return false;
    };
    middle.len() == 10 && NaiveDate::parse_from_str(middle, "%Y-%m-%d").is_ok()
}

/// Open today's daily log file in append mode (truncating only if it already exceeds `max_bytes`),
/// then prune older daily log files beyond `keep_files`.
fn open_app_log_file(
    log_dir: &Path,
    date: NaiveDate,
    max_bytes: u64,
    keep_files: usize,
) -> io::Result<(PathBuf, File)> {
    fs::create_dir_all(log_dir)?;
    let log_path = log_dir.join(daily_log_filename(date));

    // Guard against unbounded growth if a prior session spammed errors into today's file.
    let should_truncate = fs::metadata(&log_path)
        .map(|meta| meta.len() > max_bytes)
        .unwrap_or(false);

    let file = if should_truncate {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)?
    } else {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?
    };

    prune_old_daily_logs(log_dir, keep_files);
    Ok((log_path, file))
}

/// Remove the oldest `vrc-mute-helper-YYYY-MM-DD.log` files in `log_dir` so at most `keep_files`
/// remain. Non-matching files (such as `debug.log`) are never touched.
fn prune_old_daily_logs(log_dir: &Path, keep_files: usize) {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return;
    };

    let mut daily_files: Vec<(String, PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if is_daily_log_filename(&name) {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();

    if daily_files.len() <= keep_files {
        return;
    }

    // ISO-8601 YYYY-MM-DD names sort chronologically in ascending order.
    daily_files.sort_by(|a, b| a.0.cmp(&b.0));
    let remove_count = daily_files.len() - keep_files;
    for (_, path) in daily_files.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;
    use std::io::Write;

    #[test]
    fn log_dir_beside_config_handles_nested_and_bare_paths() {
        assert_eq!(
            log_dir_beside_config(Path::new("C:/Users/demo/AppData/Roaming/VRCMuteHelper/config.json")),
            PathBuf::from("C:/Users/demo/AppData/Roaming/VRCMuteHelper/logs")
        );
        assert_eq!(
            log_dir_beside_config(Path::new("config.json")),
            PathBuf::from("./logs")
        );
    }

    #[test]
    fn daily_log_filename_validation_accepts_only_valid_dates() {
        let date = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let name = daily_log_filename(date);
        assert_eq!(name, "vrc-mute-helper-2026-12-25.log");
        assert!(is_daily_log_filename(&name));

        assert!(!is_daily_log_filename("debug.log"));
        assert!(!is_daily_log_filename("vrc-mute-helper-2026-13-01.log"));
        assert!(!is_daily_log_filename("vrc-mute-helper-2026-2-5.log"));
        assert!(!is_daily_log_filename("vrc-mute-helper-2026-12-25.txt"));
        assert!(!is_daily_log_filename("other-2026-12-25.log"));
    }

    #[test]
    fn open_app_log_file_appends_within_limit_and_truncates_when_oversized() {
        let dir = TestDir::new();
        let log_dir = dir.join("logs");
        let date = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();

        let (path, mut file) = open_app_log_file(&log_dir, date, 64, 7).unwrap();
        writeln!(file, "first line").unwrap();
        drop(file);

        // Under limit: second open appends and preserves first line.
        let (path2, mut file2) = open_app_log_file(&log_dir, date, 64, 7).unwrap();
        assert_eq!(path, path2);
        writeln!(file2, "second line").unwrap();
        drop(file2);

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("first line"));
        assert!(content.contains("second line"));

        // Over limit: next open truncates existing oversized file.
        let (_, mut file3) = open_app_log_file(&log_dir, date, 8, 7).unwrap();
        writeln!(file3, "fresh").unwrap();
        drop(file3);

        let truncated = fs::read_to_string(&path).unwrap();
        assert_eq!(truncated.trim(), "fresh");
    }

    #[test]
    fn prune_old_daily_logs_keeps_latest_n_and_preserves_other_files() {
        let dir = TestDir::new();
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();

        for day in 1..=10 {
            let date = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
            fs::write(log_dir.join(daily_log_filename(date)), "log").unwrap();
        }
        fs::write(log_dir.join("debug.log"), "debug").unwrap();
        fs::write(log_dir.join("notes.txt"), "keep me").unwrap();

        prune_old_daily_logs(&log_dir, 3);

        for day in 1..=7 {
            let date = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
            assert!(!log_dir.join(daily_log_filename(date)).exists());
        }
        for day in 8..=10 {
            let date = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
            assert!(log_dir.join(daily_log_filename(date)).exists());
        }
        assert!(log_dir.join("debug.log").exists());
        assert!(log_dir.join("notes.txt").exists());
    }

    #[test]
    fn prune_old_daily_logs_handles_missing_dir_and_zero_keep() {
        let dir = TestDir::new();
        // Missing directory should be a no-op.
        prune_old_daily_logs(&dir.join("nonexistent"), 7);

        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        fs::write(log_dir.join(daily_log_filename(date)), "log").unwrap();

        prune_old_daily_logs(&log_dir, 0);
        assert!(!log_dir.join(daily_log_filename(date)).exists());
    }
}

