// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which of the stack window's words (the [`LANE_STACK`] words at the guest's sp, a trap's stack lanes) may be read: one page lookup per guest page they cover, not one per word (QEMU's `page_get_flags` is an interval-tree walk under RCU, and every guest -> host call reads the window).
//! No lookup outlives the call: the guest may munmap or mprotect its stack between two traps.

use std::ops::Range;

use atl_engine_api::LANE_STACK;

/// The granule the window is split at: the smallest page of an arm or aarch64 linux-user guest (QEMU target/arm/cpu-param.h). With larger pages both sides of a split are one page, looked up twice.
const PAGE: usize = 4096;

/// The window's words of `word` bytes at `sp` (any alignment) that lie wholly on mapped pages. Contiguous: the window is shorter than a page, so it touches at most two.
/// `mapped` answers for the page of an address and is asked once per page touched.
pub(crate) fn mapped_words(sp: u64, word: usize, mapped: impl Fn(u64) -> bool) -> Range<usize> {
    let first_page = PAGE - sp as usize % PAGE;
    let low = mapped(sp);
    if first_page >= LANE_STACK * word {
        return if low { 0..LANE_STACK } else { 0..0 };
    }
    // wrapping: a wild sp at the top of the address space ends in page 0
    let high = mapped(sp.wrapping_add(first_page as u64));
    match (low, high) {
        (true, true) => 0..LANE_STACK,
        // rounded away from the unmapped page: with an unaligned sp one word straddles the two
        (true, false) => 0..first_page / word,
        (false, true) => first_page.div_ceil(word)..LANE_STACK,
        (false, false) => 0..0,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const BASE: u64 = 0x7000_0000;
    const NEXT: u64 = BASE + 4096;

    /// The readable words at `sp` where only the pages at `pages` are mapped, and how many lookups that took.
    fn words(sp: u64, word: usize, pages: &[u64]) -> (Range<usize>, usize) {
        let asked = RefCell::new(0);
        let r = mapped_words(sp, word, |a| {
            *asked.borrow_mut() += 1;
            pages.iter().any(|p| (*p..*p + 4096).contains(&a))
        });
        (r, asked.into_inner())
    }

    #[test]
    fn inside_one_page_is_one_lookup() {
        assert_eq!(words(BASE + 0x100, 8, &[BASE]), (0..16, 1));
        assert_eq!(words(BASE + 0x100, 4, &[BASE]), (0..16, 1));
    }

    /// The last window that fits its page: 128 bytes (64 for arm) up to the page's end.
    #[test]
    fn ending_at_the_page_end_asks_for_no_second_page() {
        assert_eq!(words(NEXT - 128, 8, &[BASE]), (0..16, 1));
        assert_eq!(words(NEXT - 64, 4, &[BASE]), (0..16, 1));
    }

    #[test]
    fn crossing_into_a_mapped_page_reads_all_with_two_lookups() {
        assert_eq!(words(NEXT - 48, 8, &[BASE, NEXT]), (0..16, 2));
        assert_eq!(words(NEXT - 48, 4, &[BASE, NEXT]), (0..16, 2));
    }

    /// 48 bytes below the page end: six 8-byte words or twelve 4-byte words are left.
    #[test]
    fn crossing_into_an_unmapped_page_stops_at_the_page_end() {
        assert_eq!(words(NEXT - 48, 8, &[BASE]).0, 0..6);
        assert_eq!(words(NEXT - 48, 4, &[BASE]).0, 0..12);
    }

    #[test]
    fn starting_unmapped_reads_only_the_mapped_page() {
        assert_eq!(words(BASE + 0x100, 8, &[NEXT]).0, 0..0);
        assert_eq!(words(NEXT - 48, 8, &[]).0, 0..0);
        assert_eq!(words(NEXT - 48, 8, &[NEXT]).0, 6..16);
        assert_eq!(words(NEXT - 48, 4, &[NEXT]).0, 12..16);
    }

    /// sp 44 bytes below the page end: 8-byte word 5 has 4 bytes on each page, so it needs both.
    #[test]
    fn a_word_straddling_the_pages_needs_both() {
        assert_eq!(words(NEXT - 44, 8, &[BASE]).0, 0..5);
        assert_eq!(words(NEXT - 44, 8, &[NEXT]).0, 6..16);
        assert_eq!(words(NEXT - 44, 8, &[]).0, 0..0);
        assert_eq!(words(NEXT - 44, 8, &[BASE, NEXT]).0, 0..16);
    }

    #[test]
    fn a_window_past_the_top_of_the_address_space_wraps() {
        assert_eq!(words(u64::MAX - 15, 8, &[]), (0..0, 2));
    }
}
