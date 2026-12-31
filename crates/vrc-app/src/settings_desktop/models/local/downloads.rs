//! Decoupled background download tracker and completion status aggregator for the Local Models
//! settings panel.
//!
//! Keeps Tokio task lifecycle, panic safety, engine-card runtime progress projection, and
//! deterministic multi-completion status summarization isolated from Slint widget bindings.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::watch;
use vrc_core::{builtin_local_models, find_local_model_spec};
use vrc_speech::{LocalDownloadProgress, LocalDownloadStage};

use super::LocalEngine;

const PANICKED_TASK_ERR: &str = "下载任务异常中断";

fn is_waiting_on_runtime(stage: &LocalDownloadStage, engine_installed: bool) -> bool {
    matches!(
        stage,
        LocalDownloadStage::DownloadingRuntime | LocalDownloadStage::ExtractingRuntime
    ) || (!engine_installed && *stage == LocalDownloadStage::Preparing)
}

struct ActiveDownload {
    cancel_tx: watch::Sender<bool>,
    latest: Arc<StdMutex<LocalDownloadProgress>>,
    finished: Arc<StdMutex<Option<Result<(), String>>>>,
}

impl ActiveDownload {
    fn latest_snapshot(&self) -> Option<LocalDownloadProgress> {
        self.latest.lock().map(|g| g.clone()).ok()
    }
}

/// RAII guard inside each spawned background download task that guarantees `finished` is
/// populated (and `progress_rev` bumped) even if the task panics before returning.
struct TaskCompletionGuard {
    finished: Arc<StdMutex<Option<Result<(), String>>>>,
    progress_rev: Arc<AtomicU64>,
    completed: bool,
}

impl TaskCompletionGuard {
    fn finish(&mut self, res: Result<(), String>) {
        self.completed = true;
        if let Ok(mut g) = self.finished.lock() {
            *g = Some(res);
        }
        self.progress_rev.fetch_add(1, Ordering::Release);
    }
}

impl Drop for TaskCompletionGuard {
    fn drop(&mut self) {
        if !self.completed {
            if let Ok(mut g) = self.finished.lock() {
                if g.is_none() {
                    *g = Some(Err(PANICKED_TASK_ERR.to_string()));
                }
            }
            self.progress_rev.fetch_add(1, Ordering::Release);
        }
    }
}

/// Tracks active local engine/model background download tasks and exposes revision-gated
/// progress snapshots without touching the filesystem or Slint UI widgets.
pub(super) struct DownloadTracker {
    tokio_handle: TokioHandle,
    active: HashMap<String, ActiveDownload>,
    progress_rev: Arc<AtomicU64>,
}

impl DownloadTracker {
    /// Create an idle tracker bound to `tokio_handle`.
    pub(super) fn new(tokio_handle: TokioHandle) -> Self {
        Self {
            tokio_handle,
            active: HashMap::new(),
            progress_rev: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Monotonic revision counter bumped on every task start, progress update, or completion.
    pub(super) fn progress_rev(&self) -> u64 {
        self.progress_rev.load(Ordering::Acquire)
    }

    /// Returns `true` if a task keyed by `key` (model ID or engine download key) is in flight.
    pub(super) fn contains(&self, key: &str) -> bool {
        self.active.contains_key(key)
    }

    /// Latest progress snapshot for an active download keyed by `key`.
    pub(super) fn progress_snapshot(&self, key: &str) -> Option<LocalDownloadProgress> {
        self.active.get(key)?.latest_snapshot()
    }

    /// Return the effective in-flight progress for `engine`'s runtime card.
    ///
    /// Checks a direct engine download first (`__llama_runtime__` / `__sherpa_runtime__`), then
    /// any active model download in `DownloadingRuntime` / `ExtractingRuntime`, and finally (when
    /// `engine_installed` is `false`) a model still in `Preparing` so the engine card's label and
    /// click behavior stay in lockstep with [`Self::cancel_engine_or_waiting_models`].
    pub(super) fn active_engine_download(
        &self,
        engine: LocalEngine,
        engine_installed: bool,
    ) -> Option<LocalDownloadProgress> {
        if let Some(direct) = self.progress_snapshot(engine.download_key()) {
            return Some(direct);
        }
        let target_runtime = engine.runtime_kind();
        let mut preparing_fallback: Option<LocalDownloadProgress> = None;
        for spec in builtin_local_models() {
            if spec.runtime != target_runtime {
                continue;
            }
            if let Some(snap) = self.progress_snapshot(spec.id) {
                if matches!(
                    snap.stage,
                    LocalDownloadStage::DownloadingRuntime | LocalDownloadStage::ExtractingRuntime
                ) {
                    return Some(snap);
                }
                if preparing_fallback.is_none()
                    && is_waiting_on_runtime(&snap.stage, engine_installed)
                {
                    preparing_fallback = Some(snap);
                }
            }
        }
        preparing_fallback
    }

    /// Returns `true` if any active model download requiring `engine` has already moved past the
    /// runtime installation phase into model download/extraction/completion.
    pub(super) fn has_model_past_runtime_stage(&self, engine: LocalEngine) -> bool {
        let target_runtime = engine.runtime_kind();
        for spec in builtin_local_models() {
            if spec.runtime != target_runtime {
                continue;
            }
            if let Some(snap) = self.progress_snapshot(spec.id) {
                if matches!(
                    snap.stage,
                    LocalDownloadStage::DownloadingModel
                        | LocalDownloadStage::ExtractingModel
                        | LocalDownloadStage::Verifying
                        | LocalDownloadStage::Done
                ) {
                    return true;
                }
            }
        }
        false
    }

    /// Spawn a panic-safe background download task keyed by `key`.
    pub(super) fn start_task<F, Fut>(
        &mut self,
        key: String,
        initial: LocalDownloadProgress,
        build_future: F,
    ) where
        F: FnOnce(
            watch::Receiver<bool>,
            Arc<StdMutex<LocalDownloadProgress>>,
            Arc<AtomicU64>,
        ) -> Fut,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let latest = Arc::new(StdMutex::new(initial));
        let finished: Arc<StdMutex<Option<Result<(), String>>>> = Arc::new(StdMutex::new(None));

        let fut = build_future(cancel_rx, Arc::clone(&latest), Arc::clone(&self.progress_rev));
        let finished_bg = Arc::clone(&finished);
        let rev_bg = Arc::clone(&self.progress_rev);
        self.tokio_handle.spawn(async move {
            let mut guard = TaskCompletionGuard {
                finished: finished_bg,
                progress_rev: rev_bg,
                completed: false,
            };
            let res = fut.await;
            guard.finish(res);
        });

        self.active.insert(
            key,
            ActiveDownload {
                cancel_tx,
                latest,
                finished,
            },
        );
        self.progress_rev.fetch_add(1, Ordering::Release);
    }

    /// Signal cancellation for a single download task keyed by `key`.
    pub(super) fn cancel(&self, key: &str) -> bool {
        if let Some(active) = self.active.get(key) {
            let _ = active.cancel_tx.send(true);
            true
        } else {
            false
        }
    }

    /// Cancel an active direct engine download and any model download tasks currently waiting on
    /// `engine`'s runtime installation.
    ///
    /// Cancels both the direct engine task (if present) and any waiting model tasks so a shared
    /// single-flight runtime download actually stops on the first click instead of staying alive
    /// through a remaining model waiter. When `engine_installed` is `false`, models still in
    /// [`LocalDownloadStage::Preparing`] are also treated as waiting on `engine`.
    ///
    /// Returns `true` if at least one active task was cancelled (so the caller should not start a
    /// new engine download).
    pub(super) fn cancel_engine_or_waiting_models(
        &self,
        engine: LocalEngine,
        engine_installed: bool,
    ) -> bool {
        let mut cancelled_any = self.cancel(engine.download_key());
        let target_runtime = engine.runtime_kind();
        for spec in builtin_local_models() {
            if spec.runtime != target_runtime {
                continue;
            }
            if let Some(active) = self.active.get(spec.id) {
                let waiting_on_runtime = active
                    .latest_snapshot()
                    .is_some_and(|p| is_waiting_on_runtime(&p.stage, engine_installed));
                if waiting_on_runtime {
                    let _ = active.cancel_tx.send(true);
                    cancelled_any = true;
                }
            }
        }
        cancelled_any
    }

    /// Drain all finished downloads in deterministic key order and remove them from active tracking.
    pub(super) fn drain_completed(&mut self) -> Vec<(String, Result<(), String>)> {
        let mut done = Vec::new();
        for (id, dl) in &self.active {
            if let Ok(mut g) = dl.finished.lock() {
                if let Some(res) = g.take() {
                    done.push((id.clone(), res));
                }
            }
        }
        done.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, _) in &done {
            self.active.remove(id);
        }
        done
    }

    #[cfg(test)]
    pub(super) fn bump_progress_rev_for_test(&self) {
        self.progress_rev.fetch_add(1, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn insert_mock_for_test(
        &mut self,
        key: String,
        latest: Arc<StdMutex<LocalDownloadProgress>>,
        finished: Arc<StdMutex<Option<Result<(), String>>>>,
    ) -> watch::Receiver<bool> {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active.insert(
            key,
            ActiveDownload {
                cancel_tx,
                latest,
                finished,
            },
        );
        cancel_rx
    }
}

/// Aggregated footer status update produced from one or more download completions in a UI tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompletionSummary {
    pub(super) status_text: String,
    pub(super) status_level: i32,
    pub(super) need_sync_registry: bool,
}

/// Deterministically summarize one or more download completions from a single UI tick.
///
/// - For a single completion, preserves the detailed per-engine / per-model Chinese message.
/// - For multiple completions in the same tick, prioritizes surfacing errors (`status_level = 3`)
///   so a concurrent success never silently hides a failure.
pub(super) fn summarize_completions(
    completed: &[(String, Result<(), String>)],
) -> Option<CompletionSummary> {
    if completed.is_empty() {
        return None;
    }

    let need_sync_registry = completed
        .iter()
        .any(|(id, res)| LocalEngine::from_download_key(id).is_none() && res.is_ok());

    if completed.len() == 1 {
        let (id, res) = &completed[0];
        let (status_text, status_level) = format_single_completion(id, res);
        return Some(CompletionSummary {
            status_text,
            status_level,
            need_sync_registry,
        });
    }

    let mut errors: Vec<String> = Vec::new();
    let mut successes: Vec<String> = Vec::new();
    let mut cancels: Vec<String> = Vec::new();

    for (id, res) in completed {
        let label = completion_label(id);
        match res {
            Ok(()) => successes.push(label.to_string()),
            Err(err) if err.contains("取消") => cancels.push(label.to_string()),
            Err(err) => errors.push(format!("「{label}」{err}")),
        }
    }

    if !errors.is_empty() {
        let mut msg = errors.join("；");
        if !successes.is_empty() {
            msg.push_str(&format!("（另有 {} 项下载完成）", successes.len()));
        }
        return Some(CompletionSummary {
            status_text: msg,
            status_level: 3,
            need_sync_registry,
        });
    }

    if !successes.is_empty() {
        let joined = successes
            .iter()
            .map(|s| format!("「{s}」"))
            .collect::<Vec<_>>()
            .join("、");
        return Some(CompletionSummary {
            status_text: format!("{joined}下载完成！"),
            status_level: 1,
            need_sync_registry,
        });
    }

    let joined = cancels
        .iter()
        .map(|s| format!("「{s}」"))
        .collect::<Vec<_>>()
        .join("、");
    Some(CompletionSummary {
        status_text: format!("已取消 {joined} 下载"),
        status_level: 0,
        need_sync_registry,
    })
}

fn completion_label(id: &str) -> &str {
    if let Some(engine) = LocalEngine::from_download_key(id) {
        return engine.label();
    }
    find_local_model_spec(id)
        .map(|m| m.display_name)
        .unwrap_or(id)
}

fn format_single_completion(id: &str, res: &Result<(), String>) -> (String, i32) {
    if let Some(engine) = LocalEngine::from_download_key(id) {
        let label = engine.label();
        let short_name = engine.short_name();
        return match res {
            Ok(()) => (format!("{label} {short_name} 安装完成并校验通过！"), 1),
            Err(err) if err.contains("取消") => (format!("已取消{label}下载"), 0),
            Err(err) => (
                format!("{label}自动下载失败（{err}），可点「手动下载」后解压放入{label}目录"),
                3,
            ),
        };
    }

    let label = completion_label(id);
    match res {
        Ok(()) => (
            format!("「{label}」下载完成！已自动加入本地模型列表，可直接选用"),
            1,
        ),
        Err(err) => {
            let is_cancel = err.contains("取消");
            (format!("「{label}」{err}"), if is_cancel { 0 } else { 3 })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_progress(model_id: &str, stage: LocalDownloadStage) -> LocalDownloadProgress {
        LocalDownloadProgress {
            model_id: model_id.into(),
            stage,
            downloaded_bytes: 10 * 1024 * 1024,
            total_bytes: Some(100 * 1024 * 1024),
            speed_bps: 1024 * 1024,
            mirror_label: "GitHub".into(),
        }
    }

    #[test]
    fn active_engine_download_reflects_model_runtime_stage_and_cancels_cleanly() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut tracker = DownloadTracker::new(rt.handle().clone());

        let latest = Arc::new(StdMutex::new(mk_progress(
            "sherpa-sensevoice-small-int8",
            LocalDownloadStage::DownloadingRuntime,
        )));
        let finished = Arc::new(StdMutex::new(None));
        let cancel_rx = tracker.insert_mock_for_test(
            "sherpa-sensevoice-small-int8".into(),
            Arc::clone(&latest),
            finished,
        );

        let engine_prog = tracker
            .active_engine_download(LocalEngine::Sherpa, false)
            .expect("sherpa card should mirror model runtime download");
        assert_eq!(engine_prog.stage, LocalDownloadStage::DownloadingRuntime);
        assert!(tracker.active_engine_download(LocalEngine::Llama, false).is_none());
        assert!(!tracker.has_model_past_runtime_stage(LocalEngine::Sherpa));

        // Clicking engine card cancel should cancel the waiting model task instead of spawning another.
        assert!(tracker.cancel_engine_or_waiting_models(LocalEngine::Sherpa, false));
        assert!(*cancel_rx.borrow());

        // Once the model advances to DownloadingModel, engine card stops mirroring and reports ready transition.
        *latest.lock().unwrap() = mk_progress(
            "sherpa-sensevoice-small-int8",
            LocalDownloadStage::DownloadingModel,
        );
        assert!(tracker.active_engine_download(LocalEngine::Sherpa, false).is_none());
        assert!(tracker.has_model_past_runtime_stage(LocalEngine::Sherpa));
    }

    #[test]
    fn active_engine_download_mirrors_preparing_only_when_uninstalled_and_prefers_runtime_stage() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut tracker = DownloadTracker::new(rt.handle().clone());

        let _prep_rx = tracker.insert_mock_for_test(
            "sherpa-sensevoice-small-int8".into(),
            Arc::new(StdMutex::new(mk_progress(
                "sherpa-sensevoice-small-int8",
                LocalDownloadStage::Preparing,
            ))),
            Arc::new(StdMutex::new(None)),
        );

        // When engine is missing, Preparing is mirrored so the card button flips immediately.
        let mirrored = tracker
            .active_engine_download(LocalEngine::Sherpa, false)
            .expect("uninstalled engine should mirror Preparing model");
        assert_eq!(mirrored.stage, LocalDownloadStage::Preparing);

        // When engine is already installed, Preparing must not flicker the Ready engine card.
        assert!(tracker.active_engine_download(LocalEngine::Sherpa, true).is_none());

        // If another model is actively DownloadingRuntime, prefer its progress over Preparing.
        let _rt_rx = tracker.insert_mock_for_test(
            "sherpa-funasr-nano-int8".into(),
            Arc::new(StdMutex::new(mk_progress(
                "sherpa-funasr-nano-int8",
                LocalDownloadStage::DownloadingRuntime,
            ))),
            Arc::new(StdMutex::new(None)),
        );
        let preferred = tracker
            .active_engine_download(LocalEngine::Sherpa, false)
            .expect("runtime progress should take priority over Preparing");
        assert_eq!(preferred.stage, LocalDownloadStage::DownloadingRuntime);
    }

    #[test]
    fn cancel_engine_stops_direct_engine_task_and_all_waiting_or_preparing_models() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut tracker = DownloadTracker::new(rt.handle().clone());

        let direct_rx = tracker.insert_mock_for_test(
            LocalEngine::Sherpa.download_key().into(),
            Arc::new(StdMutex::new(mk_progress(
                LocalEngine::Sherpa.download_key(),
                LocalDownloadStage::DownloadingRuntime,
            ))),
            Arc::new(StdMutex::new(None)),
        );
        let runtime_model_rx = tracker.insert_mock_for_test(
            "sherpa-sensevoice-small-int8".into(),
            Arc::new(StdMutex::new(mk_progress(
                "sherpa-sensevoice-small-int8",
                LocalDownloadStage::DownloadingRuntime,
            ))),
            Arc::new(StdMutex::new(None)),
        );
        let preparing_model_rx = tracker.insert_mock_for_test(
            "sherpa-funasr-nano-int8".into(),
            Arc::new(StdMutex::new(mk_progress(
                "sherpa-funasr-nano-int8",
                LocalDownloadStage::Preparing,
            ))),
            Arc::new(StdMutex::new(None)),
        );
        let unrelated_llama_rx = tracker.insert_mock_for_test(
            "qwen3-1.7b-q4".into(),
            Arc::new(StdMutex::new(mk_progress(
                "qwen3-1.7b-q4",
                LocalDownloadStage::DownloadingRuntime,
            ))),
            Arc::new(StdMutex::new(None)),
        );

        assert!(tracker.cancel_engine_or_waiting_models(LocalEngine::Sherpa, false));
        assert!(*direct_rx.borrow());
        assert!(*runtime_model_rx.borrow());
        assert!(*preparing_model_rx.borrow());
        assert!(
            !*unrelated_llama_rx.borrow(),
            "cancelling Sherpa must not cancel Llama model downloads"
        );
    }

    #[test]
    fn summarize_completions_preserves_errors_when_mixed_with_success() {
        let completed = vec![
            (
                "sherpa-funasr-nano-int8".to_string(),
                Err("解压失败".to_string()),
            ),
            ("sherpa-sensevoice-small-int8".to_string(), Ok(())),
        ];
        let summary = summarize_completions(&completed).unwrap();
        assert_eq!(summary.status_level, 3);
        assert!(summary.need_sync_registry);
        assert!(summary.status_text.contains("解压失败"));
        assert!(summary.status_text.contains("1 项下载完成"));
    }

    #[test]
    fn panicked_background_task_records_error_via_guard() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut tracker = DownloadTracker::new(rt.handle().clone());
        tracker.start_task(
            "qwen3-1.7b-q4".into(),
            mk_progress("qwen3-1.7b-q4", LocalDownloadStage::Preparing),
            |_cancel, _latest, _rev| async move {
                panic!("simulated download panic");
            },
        );

        let done = rt.block_on(async {
            for _ in 0..50 {
                let d = tracker.drain_completed();
                if !d.is_empty() {
                    return d;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Vec::new()
        });

        assert_eq!(done.len(), 1);
        assert_eq!(done[0].0, "qwen3-1.7b-q4");
        assert!(done[0].1.as_ref().unwrap_err().contains("异常中断"));
        assert!(!tracker.contains("qwen3-1.7b-q4"));
    }
}
