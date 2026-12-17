//! Frame-grid arithmetic (exact rational, no floating point, no accumulated drift).
//!
//! The program has a constant frame rate `num/den` (e.g. `25/1`, `30000/1001`). Frame `k` starts
//! at `k * den * 1e9 / num` ns from the timeline origin, rounded to the nearest ns. Computing every
//! boundary from the frame *index* (never by adding rounded periods) keeps the grid drift-free.

/// Frame rate as `(numerator, denominator)`.
pub type FrameRate = (u32, u32);

const NS_PER_SEC: i128 = 1_000_000_000;

/// Start time in ns of frame `k` (may be negative). A zero rate returns `0`.
pub fn frame_start_ns(k: i64, (num, den): FrameRate) -> i64 {
    if num == 0 || den == 0 {
        return 0;
    }
    let n = num as i128;
    let num_ns = k as i128 * den as i128 * NS_PER_SEC;
    // Round half away from zero.
    let r = if num_ns >= 0 {
        (num_ns + n / 2) / n
    } else {
        (num_ns - n / 2) / n
    };
    r.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Index of the frame whose start is nearest to `ns` (ties round up).
pub fn nearest_frame(ns: i64, (num, den): FrameRate) -> i64 {
    if num == 0 || den == 0 {
        return 0;
    }
    let d = den as i128 * NS_PER_SEC;
    let x = ns as i128 * num as i128;
    // floor((x + d/2) / d)
    let k = (x + d / 2).div_euclid(d);
    k.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Snap `ns` to the nearest frame boundary of the grid.
pub fn quantize_to_frame_ns(ns: i64, rate: FrameRate) -> i64 {
    frame_start_ns(nearest_frame(ns, rate), rate)
}

/// Convert ns to 90 kHz ticks, rounded to nearest. Negative values clamp to 0.
pub fn ns_to_90k(ns: i64) -> u64 {
    if ns <= 0 {
        return 0;
    }
    ((ns as i128 * 90_000 + NS_PER_SEC / 2) / NS_PER_SEC) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pal_grid_is_exact() {
        assert_eq!(frame_start_ns(1, (25, 1)), 40_000_000);
        assert_eq!(frame_start_ns(750, (25, 1)), 30_000_000_000);
        assert_eq!(
            quantize_to_frame_ns(30_019_999_999, (25, 1)),
            30_000_000_000
        );
        assert_eq!(
            quantize_to_frame_ns(30_020_000_000, (25, 1)),
            30_040_000_000
        );
        assert_eq!(quantize_to_frame_ns(-5, (25, 1)), 0);
    }

    #[test]
    fn ntsc_grid_has_no_drift() {
        let r = (30000, 1001);
        // 30000 frames last exactly 1001 s.
        assert_eq!(frame_start_ns(30_000, r), 1_001_000_000_000);
        assert_eq!(nearest_frame(1_001_000_000_000, r), 30_000);
        // Frame 1 = 33_366_666.67 ns -> 33_366_667.
        assert_eq!(frame_start_ns(1, r), 33_366_667);
    }

    #[test]
    fn ticks_round_to_nearest() {
        assert_eq!(ns_to_90k(1_000_000_000), 90_000);
        assert_eq!(ns_to_90k(20_000_000_000), 1_800_000);
        assert_eq!(ns_to_90k(40_000_000), 3_600);
        assert_eq!(ns_to_90k(-1), 0);
    }
}
