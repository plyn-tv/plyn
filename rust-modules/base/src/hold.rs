//! The active viewport hold band of a paged store, and the one cut it applies to what a screen asks
//! (Home's hub rows and a Library section's Recommended page).
//!
//! A screen tells its store which rows are in view (`ui::cards::HoldBand` decides when to say
//! so). Fetched row metadata is retained in memory across scroll moves and refreshes so scrolling
//! past [`HOLD_ROWS`] and back up is instant with zero reload requests, while the clamped hold band
//! ([`clamp_hold`], at most [`HOLD_ROWS`] rows) remains the active viewport window used for
//! view-state re-reads (`held_keys`), quiet-refresh publish gating, and prioritizing any descriptor
//! reload.
//!
//! It is defined here, in `base`, and not in `data` or `ui`: the store (`data`) applies the cut and
//! the band (`ui`) must apply the same one to know what is held, and neither may name the other
//! (the same reason as [`tile`](crate::tile)). Both call this function, so there is one cut.

/// Active viewport hold band of Home (and of a Library section's Recommended page): the rows in
/// view plus a margin, bounded to at most 16 rows for view-state re-reads (`held_keys`),
/// quiet-publish gating, and descriptor reload priority.
///
/// Already-loaded row metadata is retained in memory across hold moves and refreshes (each row's
/// horizontal window stays bounded to `MAX_SHELF_ITEMS`, and GPU textures stay bounded by
/// `TexCache` residency and viewport culling), so every row stays immediately populated without
/// evicting or serially re-fetching rows outside this band.
///
/// **The rule a screen's band has to keep:** the rows in view plus `2 * (HOLD_MARGIN + HOLD_SLACK)`
/// (`ui::cards`) fit in `HOLD_ROWS`, or the active band covers less than the view needs.
/// `ui::cards` states it as a compile-time assertion against this constant.
pub const HOLD_ROWS: usize = 16;

/// The held range as the store keeps it: at most [`HOLD_ROWS`] rows, centred on what the screen
/// asked for when it asked for more.
pub fn clamp_hold((lo, hi): (usize, usize)) -> (usize, usize) {
    let hi = hi.max(lo);
    if hi - lo < HOLD_ROWS { return (lo, hi); }
    let lo = ((lo + hi) / 2).saturating_sub(HOLD_ROWS / 2);
    (lo, lo + HOLD_ROWS - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_band_that_fits_is_kept_whole_and_a_taller_one_is_cut_to_the_rows_around_its_middle() {
        assert_eq!(clamp_hold((3, 3)), (3, 3));
        assert_eq!(clamp_hold((4, 4 + HOLD_ROWS - 1)), (4, 4 + HOLD_ROWS - 1), "exactly the bound fits");
        assert_eq!(clamp_hold((0, 27)), (5, 20), "the review's BACK: rows 0..27 asked, 5..20 kept");
        let (lo, hi) = clamp_hold((0, 100));
        assert_eq!(hi - lo + 1, HOLD_ROWS);
        assert_eq!(clamp_hold((9, 2)), (9, 9), "an inverted ask is its first row");
    }

    #[test]
    fn the_cut_is_idempotent() {
        for (lo, hi) in [(0, 27), (3, 90), (40, 41), (0, 15), (0, 16)] {
            let once = clamp_hold((lo, hi));
            assert_eq!(clamp_hold(once), once, "{lo}..{hi}");
        }
    }
}
