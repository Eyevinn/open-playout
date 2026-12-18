//! Luma barcode of tests/e2e/make_m3_clip.py: 21 blocks of 16 px (at 1280 wide) top-left; blocks 0..15 = counter (LSB first), 16..19 = clip id, 20 = white marker.
//! Scaled to the monitor size (640 wide -> 8 px blocks). Sampling the block centres keeps it robust to scaling blur and H.264 noise.

pub fn decode(luma: &[u8], stride: usize, width: usize, height: usize) -> Option<(u16, u8)> {
    let bs = width as f64 * 16.0 / 1280.0;
    if bs < 3.0 || (height as f64) < bs {
        return None;
    }
    let mut bits = [false; 21];
    for (k, bit) in bits.iter_mut().enumerate() {
        let (x0, x1) = (
            ((k as f64 + 0.25) * bs) as usize,
            ((k as f64 + 0.75) * bs) as usize,
        );
        let (y0, y1) = ((0.25 * bs) as usize, (0.75 * bs) as usize + 1);
        let (mut sum, mut n) = (0u32, 0u32);
        for y in y0..y1.min(height) {
            for x in x0..=x1.max(x0) {
                if x < width {
                    sum += luma[y * stride + x] as u32;
                    n += 1;
                }
            }
        }
        *bit = n > 0 && sum / n > 125; // video-range black ~16, white ~235
    }
    if !bits[20] {
        return None; // marker missing: not a barcode frame (black/fill/slate)
    }
    let counter = (0..16).fold(0u16, |a, k| a | ((bits[k] as u16) << k));
    let id = (0..4).fold(0u8, |a, k| a | ((bits[16 + k] as u8) << k));
    Some((counter, id))
}

/// Draw the barcode into an I420 luma plane (used by the mock server): same layout as above.
pub fn draw(luma: &mut [u8], stride: usize, width: usize, counter: u16, id: u8) {
    let bs = (width as f64 * 16.0 / 1280.0) as usize;
    for k in 0..21 {
        let white = match k {
            0..=15 => counter & (1 << k) != 0,
            16..=19 => id & (1 << (k - 16)) != 0,
            _ => true,
        };
        let v = if white { 235 } else { 16 };
        for y in 0..bs {
            for x in 0..bs {
                luma[y * stride + k * bs + x] = v;
            }
        }
    }
}
