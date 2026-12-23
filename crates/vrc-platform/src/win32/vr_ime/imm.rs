//! Sound IMM32 candidate list reader without flexible-array pointer provenance UB.

use std::mem::{offset_of, size_of};

use windows::Win32::UI::Input::Ime::{ImmGetCandidateListW, CANDIDATELIST, HIMC};

use super::RawImePage;

/// Read the active IMM32 candidate page from a valid `HIMC`.
///
/// SAFETY: Caller must supply a valid, non-released `HIMC` obtained on the current thread.
pub(super) unsafe fn read_imm_candidate_list(himc: HIMC) -> Option<RawImePage> {
    // SAFETY: Querying required byte length with `None` destination buffer.
    let byte_len = unsafe { ImmGetCandidateListW(himc, 0, None, 0) };
    if byte_len < size_of::<CANDIDATELIST>() as u32 {
        return None;
    }

    let word_len = (byte_len as usize).div_ceil(size_of::<u32>());
    let mut aligned_buf = vec![0u32; word_len];
    let buf_bytes_cap = aligned_buf.len() * size_of::<u32>();
    // SAFETY: `aligned_buf` is 4-byte aligned (matching `CANDIDATELIST`) and holds `buf_bytes_cap` bytes.
    let copied = unsafe {
        ImmGetCandidateListW(
            himc,
            0,
            Some(aligned_buf.as_mut_ptr().cast::<CANDIDATELIST>()),
            buf_bytes_cap as u32,
        )
    } as usize;
    if copied < size_of::<CANDIDATELIST>() || copied > buf_bytes_cap {
        return None;
    }

    // SAFETY: `aligned_buf` is 4-byte aligned and contains at least `size_of::<CANDIDATELIST>()` initialized bytes.
    let header = unsafe { *aligned_buf.as_ptr().cast::<CANDIDATELIST>() };
    let total = header.dwCount;
    if total == 0 {
        return None;
    }

    let page_size = header.dwPageSize.clamp(1, 9);
    let start = header.dwPageStart.min(total);
    let end = start.saturating_add(page_size).min(total);

    // Index `dwOffset` via safe slice over `aligned_buf` (avoids Stacked Borrows UB
    // from pointer arithmetic past the 1-element `[u32; 1]` field).
    let offsets_byte_off = offset_of!(CANDIDATELIST, dwOffset);
    debug_assert_eq!(offsets_byte_off % size_of::<u32>(), 0);
    let offsets_word_start = offsets_byte_off / size_of::<u32>();
    let valid_words = copied / size_of::<u32>();
    let offsets_slice = aligned_buf
        .get(offsets_word_start..valid_words)
        .unwrap_or(&[]);

    // SAFETY: `aligned_buf` is valid for `copied` bytes (`copied <= buf_bytes_cap`) and `u8` has alignment 1.
    let raw_bytes = unsafe { std::slice::from_raw_parts(aligned_buf.as_ptr().cast::<u8>(), copied) };

    let mut items = Vec::with_capacity((end - start) as usize);
    for idx in start..end {
        let Some(&off_u32) = offsets_slice.get(idx as usize) else {
            break;
        };
        let off = off_u32 as usize;
        if off % 2 == 0 && off + 2 <= copied {
            let tail = &raw_bytes[off..copied];
            let mut units = Vec::new();
            for chunk in tail.chunks_exact(2) {
                let u = u16::from_ne_bytes([chunk[0], chunk[1]]);
                if u == 0 {
                    break;
                }
                units.push(u);
            }
            items.push(String::from_utf16_lossy(&units));
        }
    }

    let sel = header.dwSelection;
    let selected_in_ime_page = if sel >= start && sel < end {
        (sel - start) as i32
    } else {
        -1
    };
    let page_index = start / page_size;
    let page_count = total.div_ceil(page_size).max(1);

    Some(RawImePage {
        items,
        selected_in_ime_page,
        ime_page_index: page_index,
        ime_page_count: page_count,
        reading: String::new(),
    })
}
