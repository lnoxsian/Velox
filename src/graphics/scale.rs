//! Separable image resampling: area averaging when shrinking, bilinear when enlarging.

use super::ImageData;
use super::store::SourceRect;

const WEIGHT_BITS: u32 = 16;
const WEIGHT_ONE: u64 = 1 << WEIGHT_BITS;
const WEIGHT_HALF: u32 = 1 << (WEIGHT_BITS - 1);

/// For every destination index, the first source index and the weights of consecutive sources.
/// Weights always sum to `WEIGHT_ONE`.
struct Axis {
    spans: Vec<(u32, u32, u32)>,
    weights: Vec<u32>,
}

impl Axis {
    fn new(src: u32, dst: u32) -> Self {
        let mut axis = Self {
            spans: Vec::with_capacity(dst as usize),
            weights: Vec::new(),
        };
        let (s, d) = (u64::from(src), u64::from(dst));
        for i in 0..d {
            let start = axis.weights.len() as u32;
            let first = if dst < src {
                // Destination pixel `i` covers [i*s, (i+1)*s) in units of 1/d source pixels.
                let (lo, hi) = (i * s, (i + 1) * s);
                let first = lo / d;
                let last = (hi - 1) / d;
                // Rounding the running total keeps the sum exact without biasing any pixel.
                let mut previous = 0;
                for p in first..=last {
                    let covered = ((p + 1) * d).min(hi) - lo;
                    let total = (covered * WEIGHT_ONE + s / 2) / s;
                    axis.weights.push((total - previous) as u32);
                    previous = total;
                }
                first
            } else {
                // Sample at pixel centres: (i + 0.5) * s / d - 0.5, in units of 1/(2d).
                let pos = ((2 * i + 1) * s).saturating_sub(d);
                let first = (pos / (2 * d)).min(s - 1);
                let fraction = (pos % (2 * d)) * WEIGHT_ONE / (2 * d);
                if first + 1 < s && fraction > 0 {
                    axis.weights.push((WEIGHT_ONE - fraction) as u32);
                    axis.weights.push(fraction as u32);
                } else {
                    axis.weights.push(WEIGHT_ONE as u32);
                }
                first
            };
            axis.spans.push((first as u32, start, axis.weights.len() as u32));
        }
        axis
    }

    fn entry(&self, index: usize) -> (usize, &[u32]) {
        let (first, start, end) = self.spans[index];
        (first as usize, &self.weights[start as usize..end as usize])
    }
}

/// Scales `src` (which must lie inside `image`) to `dst_w` x `dst_h`.
///
/// Filtering premultiplied pixels keeps transparent edges free of colour fringes. Source rows are
/// resampled on demand, so scratch memory is a few rows rather than a full intermediate image.
pub fn scale_image(image: &ImageData, src: SourceRect, dst_w: u32, dst_h: u32) -> Vec<u32> {
    let width = dst_w as usize;
    let mut out = Vec::with_capacity(width * dst_h as usize);
    if src.w == 0 || src.h == 0 || width == 0 {
        return out;
    }
    let x_axis = Axis::new(src.w, dst_w);
    let y_axis = Axis::new(src.h, dst_h);

    // Neighbouring destination rows share at most two source rows.
    let mut rows = [(usize::MAX, vec![0u32; width]), (usize::MAX, vec![0u32; width])];
    let mut acc = vec![[0u32; 4]; width];

    for y in 0..dst_h as usize {
        let (first, weights) = y_axis.entry(y);
        acc.fill([WEIGHT_HALF; 4]);
        for (i, &weight) in weights.iter().enumerate() {
            let src_y = first + i;
            let slot = src_y % 2;
            if rows[slot].0 != src_y {
                let start = (src.y as usize + src_y) * image.width as usize + src.x as usize;
                let line = &image.pixels[start..start + src.w as usize];
                resample_row(line, &x_axis, &mut rows[slot].1);
                rows[slot].0 = src_y;
            }
            for (sum, &pixel) in acc.iter_mut().zip(&rows[slot].1) {
                accumulate(sum, pixel, weight);
            }
        }
        out.extend(acc.iter().map(pack));
    }
    out
}

fn resample_row(line: &[u32], axis: &Axis, out: &mut [u32]) {
    for (x, pixel) in out.iter_mut().enumerate() {
        let (first, weights) = axis.entry(x);
        let mut sum = [WEIGHT_HALF; 4];
        for (&source, &weight) in line[first..].iter().zip(weights) {
            accumulate(&mut sum, source, weight);
        }
        *pixel = pack(&sum);
    }
}

#[inline(always)]
fn accumulate(sum: &mut [u32; 4], pixel: u32, weight: u32) {
    sum[0] += (pixel >> 24) * weight;
    sum[1] += ((pixel >> 16) & 0xFF) * weight;
    sum[2] += ((pixel >> 8) & 0xFF) * weight;
    sum[3] += (pixel & 0xFF) * weight;
}

#[inline(always)]
fn pack(sum: &[u32; 4]) -> u32 {
    let [a, r, g, b] = sum.map(|c| c >> WEIGHT_BITS);
    (a << 24) | (r << 16) | (g << 8) | b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(image: &ImageData) -> SourceRect {
        SourceRect { x: 0, y: 0, w: image.width, h: image.height }
    }

    #[test]
    fn weights_always_sum_to_one() {
        for src in [1, 2, 3, 7, 100, 9999] {
            for dst in [1, 2, 3, 5, 64, 101, 4000] {
                let axis = Axis::new(src, dst);
                for i in 0..dst as usize {
                    let (first, weights) = axis.entry(i);
                    assert_eq!(weights.iter().map(|&w| u64::from(w)).sum::<u64>(), WEIGHT_ONE);
                    assert!(first + weights.len() <= src as usize);
                }
            }
        }
    }

    #[test]
    fn preserves_flat_colour_and_averages_when_shrinking() {
        let flat = ImageData::new(7, 5, vec![0xFF123456; 35]);
        for (w, h) in [(1, 1), (3, 2), (7, 5), (20, 31), (2, 40)] {
            let out = scale_image(&flat, full(&flat), w, h);
            assert_eq!(out.len(), (w * h) as usize);
            assert!(out.iter().all(|&p| p == 0xFF123456), "{w}x{h}");
        }
        let checker = ImageData::new(2, 2, vec![0xFF000000, 0xFFFFFFFF, 0xFFFFFFFF, 0xFF000000]);
        assert_eq!(scale_image(&checker, full(&checker), 1, 1), [0xFF808080]);
    }

    #[test]
    fn crops_to_the_source_rect() {
        let image = ImageData::new(3, 1, vec![0xFF000001, 0xFF000002, 0xFF000003]);
        let src = SourceRect { x: 1, y: 0, w: 1, h: 1 };
        assert_eq!(scale_image(&image, src, 2, 2), [0xFF000002; 4]);
    }

    #[test]
    fn stays_validly_premultiplied() {
        let pixels = (0..64u32).map(|i| { let a = i * 4; (a << 24) | (a << 16) | (a / 2) }).collect();
        let image = ImageData::new(8, 8, pixels);
        for (w, h) in [(3, 5), (13, 17)] {
            for p in scale_image(&image, full(&image), w, h) {
                let a = p >> 24;
                assert!((p >> 16) & 0xFF <= a && (p >> 8) & 0xFF <= a && p & 0xFF <= a);
            }
        }
    }
}
