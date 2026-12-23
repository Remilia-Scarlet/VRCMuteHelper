//! STA initialization, TSF UI-less activation, and the read-only candidate sink.

use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use windows::core::{implement, Interface, BOOL};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::TextServices::{
    CLSID_TF_ThreadMgr, ITfCandidateListUIElement, ITfReadingInformationUIElement, ITfSource,
    ITfThreadMgrEx, ITfUIElementMgr, ITfUIElementSink, ITfUIElementSink_Impl,
    TF_TMAE_UIELEMENTENABLEDONLY,
};

use super::RawImePage;

/// Balance both `S_OK` and `S_FALSE` on the initializing STA thread.
/// A pre-existing MTA returns `RPC_E_CHANGED_MODE`; it belongs to the caller, not this guard.
pub struct ComApartment(PhantomData<Rc<()>>);

impl ComApartment {
    pub fn initialize() -> Option<Self> {
        // SAFETY: Initializing STA on the current UI thread; paired with `CoUninitialize` in `Drop`.
        if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok() {
            Some(Self(PhantomData))
        } else {
            None
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: `!Send` ensures `CoUninitialize` runs on the same thread as `CoInitializeEx`.
        unsafe { CoUninitialize() };
    }
}

#[derive(Default)]
struct TsfSharedState {
    suppress_desktop_ui: bool,
    host_focused: bool,
    active_candidate_elem_id: Option<u32>,
    active_reading_elem_id: Option<u32>,
    raw_page: RawImePage,
    dirty: bool,
}

impl TsfSharedState {
    fn should_capture(&self) -> bool {
        self.suppress_desktop_ui && self.host_focused
    }
}

/// Only plain data crosses the sink/window boundary. Never call COM under this mutex.
#[derive(Default, Clone)]
pub struct TsfCapture(Arc<Mutex<TsfSharedState>>);

impl TsfCapture {
    pub fn set_active(&self, active: bool) {
        if let Ok(mut guard) = self.0.lock() {
            guard.suppress_desktop_ui = active;
            if !active {
                guard.host_focused = false;
            }
        }
    }

    pub fn set_focused(&self, focused: bool) {
        if let Ok(mut guard) = self.0.lock() {
            guard.host_focused = focused;
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.0.lock() {
            guard.active_candidate_elem_id = None;
            guard.active_reading_elem_id = None;
            guard.raw_page = RawImePage::default();
            guard.dirty = false;
        }
    }

    pub fn take_update(&self, imm_update: Option<RawImePage>) -> Option<RawImePage> {
        if let Ok(mut guard) = self.0.lock() {
            if guard.dirty {
                guard.dirty = false;
                return Some(guard.raw_page.clone());
            }
            // A stale IMM notification must not replace an active TSF candidate list.
            if guard.active_candidate_elem_id.is_some() {
                return None;
            }
        }
        imm_update
    }
}

#[implement(ITfUIElementSink)]
struct TsfUiElementSink {
    ui_mgr: ITfUIElementMgr,
    shared: Arc<Mutex<TsfSharedState>>,
}

impl TsfUiElementSink {
    fn refresh_candidate_element(&self, elem_id: u32) -> bool {
        // SAFETY: `self.ui_mgr` is a live COM interface on this STA thread.
        let elem = match unsafe { self.ui_mgr.GetUIElement(elem_id) } {
            Ok(e) => e,
            Err(_) => return false,
        };

        if let Ok(cand) = elem.cast::<ITfCandidateListUIElement>() {
            let snapshot = extract_tsf_raw_page(&cand);
            if let Ok(mut guard) = self.shared.lock() {
                guard.active_candidate_elem_id = Some(elem_id);
                let reading = guard.raw_page.reading.clone();
                guard.raw_page = snapshot;
                guard.raw_page.reading = reading;
                guard.dirty = true;
            }
            return true;
        }

        if let Ok(reading_el) = elem.cast::<ITfReadingInformationUIElement>() {
            // SAFETY: Read-only COM query on `ITfReadingInformationUIElement`.
            let reading = unsafe { reading_el.GetString() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            if let Ok(mut guard) = self.shared.lock() {
                guard.active_reading_elem_id = Some(elem_id);
                guard.raw_page.reading = reading;
                guard.dirty = true;
            }
            return true;
        }

        false
    }
}

impl ITfUIElementSink_Impl for TsfUiElementSink_Impl {
    fn BeginUIElement(&self, dwuielementid: u32, pbshow: *mut BOOL) -> windows::core::Result<()> {
        let capture = self
            .shared
            .lock()
            .map(|g| g.should_capture())
            .unwrap_or(false);
        if !capture {
            if !pbshow.is_null() {
                // SAFETY: `pbshow` is a non-null out-parameter provided by TSF.
                unsafe {
                    *pbshow = BOOL(1);
                }
            }
            return Ok(());
        }
        let handled = self.refresh_candidate_element(dwuielementid);
        if !pbshow.is_null() {
            // SAFETY: `pbshow` is a non-null out-parameter provided by TSF.
            unsafe {
                *pbshow = BOOL(i32::from(!handled));
            }
        }
        Ok(())
    }

    fn UpdateUIElement(&self, dwuielementid: u32) -> windows::core::Result<()> {
        let capture = self
            .shared
            .lock()
            .map(|g| g.should_capture())
            .unwrap_or(false);
        if capture {
            let _ = self.refresh_candidate_element(dwuielementid);
        }
        Ok(())
    }

    fn EndUIElement(&self, dwuielementid: u32) -> windows::core::Result<()> {
        if let Ok(mut guard) = self.shared.lock() {
            let mut changed = false;
            if guard.active_candidate_elem_id == Some(dwuielementid) {
                guard.active_candidate_elem_id = None;
                let reading = guard.raw_page.reading.clone();
                guard.raw_page = RawImePage {
                    reading,
                    ..Default::default()
                };
                changed = true;
            }
            if guard.active_reading_elem_id == Some(dwuielementid) {
                guard.active_reading_elem_id = None;
                if !guard.raw_page.reading.is_empty() {
                    guard.raw_page.reading.clear();
                    changed = true;
                }
            }
            if changed {
                guard.dirty = true;
            }
        }
        Ok(())
    }
}

/// Strictly read-only extraction of the active TSF candidate page (up to 9 items per IME page).
fn extract_tsf_raw_page(cand: &ITfCandidateListUIElement) -> RawImePage {
    // SAFETY: Read-only COM queries on a valid `ITfCandidateListUIElement`.
    let total = unsafe { cand.GetCount() }.unwrap_or(0);
    if total == 0 {
        return RawImePage::default();
    }

    // SAFETY: Read-only COM queries on a valid `ITfCandidateListUIElement`.
    let selection = unsafe { cand.GetSelection() }.unwrap_or(0).min(total - 1);
    let current_page = unsafe { cand.GetCurrentPage() }.unwrap_or(0);

    let mut page_starts_stack = [0u32; 256];
    let mut page_starts_heap: Vec<u32>;
    let mut page_count: u32 = 0;
    // SAFETY: `page_starts_stack` and `page_count` are writable outputs.
    let first_ok = unsafe { cand.GetPageIndex(&mut page_starts_stack, &mut page_count) }.is_ok();
    let page_starts: &[u32] =
        if first_ok && page_count > 0 && (page_count as usize) <= page_starts_stack.len() {
            &page_starts_stack[..page_count as usize]
        } else if page_count > 0 {
            let alloc_len = (page_count as usize).min(2048);
            page_starts_heap = vec![0u32; alloc_len];
            let mut retry_count: u32 = 0;
            // SAFETY: `page_starts_heap` and `retry_count` are writable outputs.
            if unsafe { cand.GetPageIndex(&mut page_starts_heap, &mut retry_count) }.is_ok()
                && retry_count > 0
            {
                page_count = retry_count;
                let valid = (retry_count as usize).min(page_starts_heap.len());
                &page_starts_heap[..valid]
            } else {
                &[]
            }
        } else {
            &[]
        };
    let has_pages = !page_starts.is_empty();

    let (page_idx, page_cnt, start_idx, end_idx) = if has_pages {
        let valid_len = page_starts.len();
        let p = (current_page as usize).min(valid_len.saturating_sub(1));
        let start = page_starts[p].min(total);
        let next_start = if p + 1 < valid_len {
            page_starts[p + 1].min(total)
        } else {
            total
        };
        let end = next_start.max(start).min(start + 9).min(total);
        (p as u32, page_count, start, end)
    } else {
        let per_page = 9u32;
        let p_cnt = total.div_ceil(per_page).max(1);
        let p = (selection / per_page).min(p_cnt - 1);
        let start = p * per_page;
        let end = (start + per_page).min(total);
        (p, p_cnt, start, end)
    };

    let mut items = Vec::with_capacity((end_idx - start_idx) as usize);
    for idx in start_idx..end_idx {
        // SAFETY: `idx < total` is guaranteed above.
        let label = unsafe { cand.GetString(idx) }
            .map(|b| b.to_string())
            .unwrap_or_default();
        items.push(label);
    }

    let selected_in_ime_page = if selection >= start_idx && selection < end_idx {
        (selection - start_idx) as i32
    } else {
        -1
    };

    RawImePage {
        items,
        selected_in_ime_page,
        ime_page_index: page_idx,
        ime_page_count: page_cnt,
        reading: String::new(),
    }
}

/// Deactivate even if `QueryInterface` or `AdviseSink` fails after `ActivateEx`.
struct ActiveThreadMgr(ITfThreadMgrEx);

impl Drop for ActiveThreadMgr {
    fn drop(&mut self) {
        // SAFETY: Paired with `ActivateEx` on the same STA thread.
        unsafe {
            let _ = self.0.Deactivate();
        }
    }
}

pub struct TsfRuntime {
    _manager: ActiveThreadMgr,
    source: ITfSource,
    sink_cookie: u32,
}

impl Drop for TsfRuntime {
    fn drop(&mut self) {
        // Break the source -> sink -> UI manager cycle before `_manager` deactivates.
        // SAFETY: `self.sink_cookie` was registered on `self.source` via `AdviseSink`.
        unsafe {
            let _ = self.source.UnadviseSink(self.sink_cookie);
        }
    }
}

impl TsfRuntime {
    pub fn create(capture: &TsfCapture) -> Result<Self> {
        // SAFETY: Creating the in-proc TSF Thread Manager on an STA thread.
        let thread_mgr: ITfThreadMgrEx =
            unsafe { CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| anyhow!("CoCreateInstance(CLSID_TF_ThreadMgr) failed: {e}"))?;

        let mut client_id: u32 = 0;
        // SAFETY: Activating TSF in UI-less mode for the current thread.
        unsafe { thread_mgr.ActivateEx(&mut client_id, TF_TMAE_UIELEMENTENABLEDONLY) }
            .map_err(|e| anyhow!("ITfThreadMgrEx::ActivateEx(UILess) failed: {e}"))?;
        let manager = ActiveThreadMgr(thread_mgr);

        let ui_mgr: ITfUIElementMgr = manager
            .0
            .cast()
            .map_err(|e| anyhow!("QueryInterface(ITfUIElementMgr) failed: {e}"))?;
        let source: ITfSource = manager
            .0
            .cast()
            .map_err(|e| anyhow!("QueryInterface(ITfSource) failed: {e}"))?;

        let sink: ITfUIElementSink = TsfUiElementSink {
            ui_mgr,
            shared: Arc::clone(&capture.0),
        }
        .into();

        // SAFETY: `sink` implements `ITfUIElementSink` and will be unadvised in `Drop`.
        let sink_cookie = unsafe { source.AdviseSink(&ITfUIElementSink::IID, &sink) }
            .map_err(|e| anyhow!("ITfSource::AdviseSink(ITfUIElementSink) failed: {e}"))?;
        Ok(Self {
            _manager: manager,
            source,
            sink_cookie,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppression_requires_both_activation_and_window_focus() {
        let capture = TsfCapture::default();
        let enabled = || capture.0.lock().unwrap().should_capture();
        capture.set_active(true);
        assert!(!enabled());
        capture.set_focused(true);
        assert!(enabled());
        capture.set_focused(false);
        assert!(!enabled());
        capture.set_focused(true);
        capture.set_active(false);
        assert!(!enabled());
        capture.set_active(true);
        assert!(!enabled());
    }

    #[test]
    fn active_tsf_page_takes_priority_over_imm_updates() {
        let capture = TsfCapture::default();
        let tsf_page = RawImePage {
            items: vec!["候选".into()],
            ..Default::default()
        };
        let imm_clear = Some(RawImePage::default());
        {
            let mut state = capture.0.lock().unwrap();
            state.active_candidate_elem_id = Some(7);
            state.raw_page = tsf_page.clone();
            state.dirty = true;
        }
        assert_eq!(capture.take_update(imm_clear.clone()), Some(tsf_page));
        assert_eq!(capture.take_update(imm_clear.clone()), None);
        capture.clear();
        assert_eq!(capture.take_update(imm_clear.clone()), imm_clear);
    }
}
