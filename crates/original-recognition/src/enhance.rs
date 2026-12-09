//! Software rescue for grainy IR cameras (opt-in, `ir_enhance`).
//!
//! Some IR modules deliver noisy frames with part of the face clipped to
//! pure white and ignore their UVC metering region, so detection confidence
//! sits below the enrollment gate and enrollment stalls. Detection runs on
//! a temporally averaged, locally contrast-equalised frame
//! (`0.7 * current + 0.3 * previous`, about 66 ms of motion at 15 lit fps,
//! then CLAHE); identity reads the equalised current frame with no
//! averaging, so a head turn does not blur the embedding. Thresholds,
//! attention and liveness never see these frames.

use omafaze_original_frame::Frame;

/// CLAHE clip limit, as in OpenCV's `createCLAHE(2.0, (8, 8))`.
const CLIP_LIMIT: f32 = 2.0;
const TILES: usize = 8;

/// Blend two same-sized grey planes: `0.7 * current + 0.3 * previous`.
pub fn blend(current: &[u8], previous: &[u8]) -> Vec<u8> {
    debug_assert_eq!(current.len(), previous.len());
    current
        .iter()
        .zip(previous)
        .map(|(&c, &p)| ((7 * c as u32 + 3 * p as u32 + 5) / 10) as u8)
        .collect()
}

/// Contrast-limited adaptive histogram equalisation over an 8x8 tile grid
/// with bilinear interpolation between tile mappings.
pub fn clahe(grey: &[u8], width: usize, height: usize) -> Vec<u8> {
    if width == 0 || height == 0 || grey.len() != width * height {
        return grey.to_vec();
    }
    let tiles_x = TILES.min(width);
    let tiles_y = TILES.min(height);
    let tile_w = width.div_ceil(tiles_x);
    let tile_h = height.div_ceil(tiles_y);
    // One 256-entry mapping per tile.
    let mut maps = vec![[0u8; 256]; tiles_x * tiles_y];
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let (x0, y0) = (tx * tile_w, ty * tile_h);
            let (x1, y1) = (
                (x0 + tile_w).min(width),
                (y0 + tile_h).min(height),
            );
            let pixels = ((x1 - x0) * (y1 - y0)) as f32;
            let mut hist = [0u32; 256];
            for y in y0..y1 {
                for x in x0..x1 {
                    hist[grey[y * width + x] as usize] += 1;
                }
            }
            let limit = (CLIP_LIMIT * pixels / 256.0).max(1.0);
            let mut clipped = 0f32;
            for bin in &mut hist {
                let value = *bin as f32;
                if value > limit {
                    clipped += value - limit;
                    *bin = limit as u32;
                }
            }
            let spread = (clipped / 256.0) as u32;
            let total = (hist.iter().sum::<u32>() + spread * 256).max(1) as f32;
            let mut cdf = vec![0u32; 256];
            let mut running = 0u32;
            for (i, bin) in hist.iter().enumerate() {
                running += bin;
                cdf[i] = running + spread * (i as u32 + 1);
            }
            // Normalise by the first populated CDF step; a degenerate
            // (single-valued) tile falls back to the identity mapping.
            let lo = cdf.iter().copied().filter(|&c| c > 0).min().unwrap_or(0) as f32;
            let denom = total - lo;
            let map = &mut maps[ty * tiles_x + tx];
            for (i, value) in cdf.iter().enumerate() {
                map[i] = if denom <= 0.0 {
                    i as u8
                } else {
                    (((*value as f32 - lo) * 255.0 / denom).round().clamp(0.0, 255.0)) as u8
                };
            }
        }
    }
    // Bilinear interpolation between neighbouring tile mappings, using
    // tile centres as the knots (OpenCV's interpolation scheme).
    let centre = |x: usize, tile: usize, span: usize| -> f32 {
        let pos = (x as f32 + 0.5) / tile as f32 - 0.5;
        pos.clamp(0.0, span as f32 - 1.0)
    };
    let mut out = vec![0u8; width * height];
    for y in 0..height {
        let fy = centre(y, tile_h, tiles_y);
        let ty0 = fy.floor() as usize;
        let ty1 = (ty0 + 1).min(tiles_y - 1);
        let wy = fy - ty0 as f32;
        for x in 0..width {
            let fx = centre(x, tile_w, tiles_x);
            let tx0 = fx.floor() as usize;
            let tx1 = (tx0 + 1).min(tiles_x - 1);
            let wx = fx - tx0 as f32;
            let v = grey[y * width + x] as usize;
            let top = f32::from(maps[ty0 * tiles_x + tx0][v]) * (1.0 - wx)
                + f32::from(maps[ty0 * tiles_x + tx1][v]) * wx;
            let bottom = f32::from(maps[ty1 * tiles_x + tx0][v]) * (1.0 - wx)
                + f32::from(maps[ty1 * tiles_x + tx1][v]) * wx;
            out[y * width + x] = (top * (1.0 - wy) + bottom * wy).round().min(255.0) as u8;
        }
    }
    out
}

/// Rebuild a detector/embedding frame from an enhanced grey plane. IR
/// frames arrive grey-replicated, so replicating back is lossless there.
pub fn frame_from_grey(frame: &Frame, grey: &[u8]) -> Option<Frame> {
    let (width, height) = frame.size();
    if grey.len() != width * height {
        return None;
    }
    let mut bgr = Vec::with_capacity(grey.len() * 3);
    for &value in grey {
        bgr.extend_from_slice(&[value, value, value]);
    }
    Frame::from_bgr(width, height, bgr).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_weights_current_over_previous() {
        assert_eq!(blend(&[100, 0, 255], &[0, 100, 255]), [70, 30, 255]);
    }

    #[test]
    fn clahe_keeps_a_flat_frame_flat() {
        let grey = vec![128u8; 64 * 64];
        assert!(clahe(&grey, 64, 64).iter().all(|&v| v == 128));
    }

    #[test]
    fn clahe_expands_a_narrow_gradient() {
        // Values confined to 100..=155 (a washed-out IR frame) must spread.
        let (w, h) = (64usize, 64usize);
        let grey: Vec<u8> = (0..w * h).map(|i| 100 + (i % 56) as u8).collect();
        let out = clahe(&grey, w, h);
        let (min, max) = out
            .iter()
            .fold((255u8, 0u8), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        assert!(max - min > 120, "range {min}..={max}");
    }

    #[test]
    fn clahe_passes_through_bad_shapes() {
        assert_eq!(clahe(&[1, 2, 3], 2, 2), [1, 2, 3]);
        assert!(clahe(&[], 0, 0).is_empty());
    }
}
