//! Slice each native IME page into VR rows while preserving the IME's digit shortcuts.

use vrc_platform::win32::vk;
use vrc_platform::win32::vr_ime::RawImePage;

const MAX_VISIBLE_CANDIDATES: usize = 5;

/// Structured 5-item candidate bar slice rendered inside the VR Speak keyboard drawer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateBarState {
    /// Pre-numbered labels matching the IME's 1..9 shortcut digits (e.g. `"1.你好"`, `"6.拟好"`).
    pub candidates: Vec<String>,
    /// Corresponding 0-based digit slot within the active IME page (`0..9` -> keys `'1'..'9'`).
    pub ime_digit_slots: Vec<u8>,
    pub selected_in_page: i32,
    pub reading: String,
    pub has_prev_page: bool,
    pub has_next_page: bool,
}

impl CandidateBarState {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty() && self.reading.is_empty()
    }
}

fn slice_raw_page_for_vr(raw: &RawImePage, sub_page: usize) -> (CandidateBarState, usize) {
    if raw.items.is_empty() {
        return (
            CandidateBarState {
                reading: raw.reading.clone(),
                ..Default::default()
            },
            0,
        );
    }
    let total_sub_pages = raw.items.len().div_ceil(MAX_VISIBLE_CANDIDATES).max(1);
    let clamped_sub = sub_page.min(total_sub_pages - 1);
    let start = clamped_sub * MAX_VISIBLE_CANDIDATES;
    let end = (start + MAX_VISIBLE_CANDIDATES).min(raw.items.len());

    let mut labels = Vec::with_capacity(end - start);
    let mut digit_slots = Vec::with_capacity(end - start);
    for (offset, text) in raw.items[start..end].iter().enumerate() {
        let ime_slot = start + offset;
        labels.push(format!("{}.{}", ime_slot + 1, text));
        digit_slots.push(ime_slot as u8);
    }

    let sel = if raw.selected_in_ime_page >= start as i32 && raw.selected_in_ime_page < end as i32 {
        raw.selected_in_ime_page - start as i32
    } else {
        -1
    };

    let has_prev = clamped_sub > 0 || raw.ime_page_index > 0;
    let has_next =
        (clamped_sub + 1 < total_sub_pages) || (raw.ime_page_index + 1 < raw.ime_page_count);

    (
        CandidateBarState {
            candidates: labels,
            ime_digit_slots: digit_slots,
            selected_in_page: sel,
            reading: raw.reading.clone(),
            has_prev_page: has_prev,
            has_next_page: has_next,
        },
        clamped_sub,
    )
}

#[derive(Default)]
pub(super) struct CandidatePager {
    raw_page: RawImePage,
    vr_sub_page: usize,
    pub(super) pending_last_sub_page: bool,
    local_sub_page_dirty: bool,
    cached_candidates: CandidateBarState,
}

impl CandidatePager {
    pub(super) fn visible(&self) -> &CandidateBarState {
        &self.cached_candidates
    }

    pub(super) fn clear(&mut self) {
        self.raw_page = RawImePage::default();
        self.vr_sub_page = 0;
        self.pending_last_sub_page = false;
        // Mark local slice dirty WITHOUT prematurely wiping `cached_candidates`, so the next
        // `tick()` detects the transition back to empty and emits `candidates_changed = true`
        // to clear the Slint candidate bar cleanly.
        self.local_sub_page_dirty = true;
    }

    /// A local flip only changes the slice. Return a virtual key for a native page boundary.
    pub(super) fn turn_page(&mut self, next: bool) -> Option<u16> {
        let total_sub_pages = self
            .raw_page
            .items
            .len()
            .div_ceil(MAX_VISIBLE_CANDIDATES)
            .max(1);
        if next {
            if self.vr_sub_page + 1 < total_sub_pages {
                self.vr_sub_page += 1;
                self.local_sub_page_dirty = true;
                return None;
            }
            if self.raw_page.ime_page_index + 1 < self.raw_page.ime_page_count {
                self.vr_sub_page = 0;
                self.pending_last_sub_page = false;
                return Some(vk::NEXT);
            }
        } else {
            if self.vr_sub_page > 0 {
                self.vr_sub_page -= 1;
                self.local_sub_page_dirty = true;
                return None;
            }
            if self.raw_page.ime_page_index > 0 {
                self.pending_last_sub_page = true;
                return Some(vk::PRIOR);
            }
        }
        None
    }

    pub(super) fn refresh(&mut self, next_raw: Option<RawImePage>) -> bool {
        if let Some(raw) = next_raw {
            let page_changed = raw.ime_page_index != self.raw_page.ime_page_index
                || raw.items != self.raw_page.items;
            let selection_changed = raw.selected_in_ime_page != self.raw_page.selected_in_ime_page;
            if page_changed && self.pending_last_sub_page && !raw.items.is_empty() {
                self.pending_last_sub_page = false;
                self.vr_sub_page = (raw.items.len() - 1) / MAX_VISIBLE_CANDIDATES;
            } else if raw.selected_in_ime_page >= 0 && (page_changed || selection_changed) {
                // Follow physical arrow-key selection across sub-pages or reset on a new page,
                // without snapping back when the IME re-emits the same page with unchanged selection.
                self.vr_sub_page = (raw.selected_in_ime_page as usize) / MAX_VISIBLE_CANDIDATES;
            } else if page_changed {
                self.vr_sub_page = 0;
            }
            self.raw_page = raw;
            self.local_sub_page_dirty = true;
        }
        if self.local_sub_page_dirty {
            self.local_sub_page_dirty = false;
            let (cand, clamped_sub) = slice_raw_page_for_vr(&self.raw_page, self.vr_sub_page);
            self.vr_sub_page = clamped_sub;
            if cand != self.cached_candidates {
                self.cached_candidates = cand;
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_bar_state_default_is_empty() {
        let state = CandidateBarState::default();
        assert!(state.is_empty());
        assert!(!state.has_prev_page);
        assert!(!state.has_next_page);
    }

    #[test]
    fn pager_crosses_native_boundaries_and_reports_clear_once() {
        let mut pager = CandidatePager::default();
        let page = |ime_page_index| RawImePage {
            items: (1..=9).map(|i| i.to_string()).collect(),
            ime_page_index,
            ime_page_count: 2,
            ..Default::default()
        };
        assert!(pager.refresh(Some(page(0))));
        assert_eq!(pager.turn_page(true), None);
        assert!(pager.refresh(None));
        assert_eq!(pager.visible().ime_digit_slots, [5, 6, 7, 8]);
        assert_eq!(pager.turn_page(true), Some(vk::NEXT));
        assert!(pager.refresh(Some(page(1))));
        assert_eq!(pager.visible().ime_digit_slots, [0, 1, 2, 3, 4]);
        assert_eq!(pager.turn_page(false), Some(vk::PRIOR));
        assert!(pager.refresh(Some(page(0))));
        assert_eq!(pager.visible().ime_digit_slots, [5, 6, 7, 8]);
        pager.clear();
        assert!(pager.refresh(None));
        assert!(pager.visible().is_empty());
        assert!(!pager.refresh(None));
    }

    #[test]
    fn nine_item_ime_page_slices_cleanly_into_five_and_four_with_exact_digit_slots() {
        let raw = RawImePage {
            items: (1..=9).map(|i| format!("词{i}")).collect(),
            selected_in_ime_page: 0,
            ime_page_index: 0,
            ime_page_count: 2,
            reading: String::new(),
        };

        let (p0, s0) = slice_raw_page_for_vr(&raw, 0);
        assert_eq!(s0, 0);
        assert_eq!(
            p0.candidates,
            vec!["1.词1", "2.词2", "3.词3", "4.词4", "5.词5"]
        );
        assert_eq!(p0.ime_digit_slots, vec![0, 1, 2, 3, 4]);
        assert_eq!(p0.selected_in_page, 0);
        assert!(!p0.has_prev_page);
        assert!(p0.has_next_page);

        let (p1, s1) = slice_raw_page_for_vr(&raw, 1);
        assert_eq!(s1, 1);
        assert_eq!(p1.candidates, vec!["6.词6", "7.词7", "8.词8", "9.词9"]);
        assert_eq!(p1.ime_digit_slots, vec![5, 6, 7, 8]);
        assert_eq!(p1.selected_in_page, -1);
        assert!(p1.has_prev_page);
        assert!(p1.has_next_page);
    }

    /// Bug #7: After flipping locally to VR sub-page 2 (items 6..9), a redundant TSF/IMM
    /// refresh of the same native page with unchanged `selected_in_ime_page == 0` must not
    /// snap `vr_sub_page` back to sub-page 1 (items 1..5).
    #[test]
    fn local_sub_page_survives_redundant_ime_refresh_with_unchanged_selection() {
        let mut pager = CandidatePager::default();
        let make_page = || RawImePage {
            items: (1..=9).map(|i| format!("词{i}")).collect(),
            selected_in_ime_page: 0,
            ime_page_index: 0,
            ime_page_count: 2,
            reading: "ci".into(),
        };

        assert!(pager.refresh(Some(make_page())));
        assert_eq!(pager.visible().ime_digit_slots, [0, 1, 2, 3, 4]);

        // User flips locally to items 6..9.
        assert_eq!(pager.turn_page(true), None);
        assert!(pager.refresh(None));
        assert_eq!(pager.visible().ime_digit_slots, [5, 6, 7, 8]);

        // IME re-emits the same page snapshot with selection still at 0.
        let _ = pager.refresh(Some(make_page()));
        assert_eq!(
            pager.visible().ime_digit_slots,
            [5, 6, 7, 8],
            "redundant IME refresh with unchanged selection must keep VR sub-page 2 visible"
        );
    }
}
