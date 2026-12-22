//! The quick reduction of an opaque 8-bit photo, for a file dropped on the canvas: the same
//! Bilinear weights as [`super::resize_surface`], in fixed point over whole rows, without the
//! conversion to premultiplied floats and back (five times faster on a 12 MP photo).

use photocraft_color::PixelFormat;
use photocraft_geom::Rect;
use photocraft_raster::Surface;

use super::{Kernel, Taps, scaled_rect, taps};

/// Fixed-point bits of a weight; a set of weights sums to `1 << BITS`.
const BITS: u32 = 14;
/// Output rows per unit of work.
const BAND: usize = 32;

/// One output sample's weights in fixed point, from source sample `start`.
struct Fixed {
    start: usize,
    /// 16-bit, so each product is a 16 × 16 → 32 bit one, which every x86-64 has in vector form.
    weights: Vec<u16>,
}

fn fixed(t: &Taps) -> Option<Fixed> {
    let one = 1u32 << BITS;
    let mut weights: Vec<u32> = t.weights.iter().map(|w| (f64::from(*w).max(0.0) * f64::from(one)).round() as u32).collect();
    // The rounding error goes to the largest weight, so a flat colour stays exactly itself.
    let sum: u32 = weights.iter().sum();
    let largest = weights.iter_mut().max()?;
    *largest = (*largest + one).checked_sub(sum)?;
    let weights = weights.into_iter().map(|w| u16::try_from(w).ok()).collect::<Option<_>>()?;
    Some(Fixed { start: usize::try_from(t.start).ok()?, weights })
}

/// `src`'s pixels in `(0, 0)..size` reduced by `scale` (below 1) and moved by `(dx, dy)`, edges
/// repeated so they stay opaque. `None` when it isn't an opaque RGBA8 picture filling that
/// rectangle: use [`super::resize_surface`].
pub fn reduce_opaque_rgba8(src: &Surface, size: (u32, u32), scale: f64, (dx, dy): (i32, i32)) -> Option<Surface> {
    let r = Rect::new(0, 0, i32::try_from(size.0).ok()?, i32::try_from(size.1).ok()?);
    if src.format() != PixelFormat::RGBA8 || !(scale > 0.0 && scale < 1.0) || r.is_empty() || src.content_bounds() != r {
        return None;
    }
    let dst = scaled_rect(r, scale, scale);
    let axis = |n: i32, len: i32| -> Option<Vec<Fixed>> { taps(0, n, scale, Kernel::Bilinear, Some((0, len - 1)), (0, len - 1)).iter().map(fixed).collect() };
    let (columns, rows) = (axis(dst.x1, r.x1)?, axis(dst.y1, r.y1)?);
    let (sw, dw) = (r.width() as usize, dst.width() as usize);
    let mut out = vec![0u8; dw.checked_mul(dst.height() as usize)?.checked_mul(4)?];
    let band = |i: usize, out: &mut [u8]| -> bool {
        let Some(rows) = rows.get(i * BAND..(i * BAND + out.len() / (dw * 4)).min(rows.len())) else { return false };
        let first = rows.iter().map(|t| t.start).min().unwrap_or(0);
        let last = rows.iter().map(|t| t.start + t.weights.len()).max().unwrap_or(first);
        let px = src.to_interleaved(Rect::new(0, first as i32, r.x1, last as i32));
        if px.as_chunks::<4>().0.iter().fold(255, |a, p| a & p[3]) != 255 {
            return false;
        }
        let (mut sums, mut line) = (vec![0u32; sw * 4], vec![0u16; sw * 4]);
        for (t, out) in rows.iter().zip(out.chunks_exact_mut(dw * 4)) {
            sums.fill(0);
            for (k, w) in t.weights.iter().enumerate() {
                let at = (t.start - first + k) * sw * 4;
                let Some(row) = px.get(at..at + sw * 4) else { return false };
                for (s, v) in sums.iter_mut().zip(row) {
                    *s += u32::from(u16::from(*v)) * u32::from(*w);
                }
            }
            // 8 bits kept below the level: those, times a 14-bit weight, stay within 32.
            for (l, s) in line.iter_mut().zip(&sums) {
                *l = (s >> (BITS - 8)) as u16;
            }
            let texels = line.as_chunks::<4>().0;
            for (t, d) in columns.iter().zip(out.as_chunks_mut::<4>().0) {
                let Some(taps) = texels.get(t.start..t.start + t.weights.len()) else { return false };
                let mut acc = [1u32 << (BITS + 7); 4];
                if let ([p, q], [a, b]) = (taps, t.weights.as_slice()) {
                    // Two taps: every pixel of a reduction to half size or more.
                    for (c, v) in acc.iter_mut().enumerate() {
                        *v += u32::from(p[c]) * u32::from(*a) + u32::from(q[c]) * u32::from(*b);
                    }
                } else {
                    for (p, w) in taps.iter().zip(&t.weights) {
                        for (v, l) in acc.iter_mut().zip(p) {
                            *v += u32::from(*l) * u32::from(*w);
                        }
                    }
                }
                // Weights that sum to one can't pass 255; the alpha's say so exactly.
                *d = [(acc[0] >> (BITS + 8)) as u8, (acc[1] >> (BITS + 8)) as u8, (acc[2] >> (BITS + 8)) as u8, 255];
            }
        }
        true
    };
    #[cfg(not(target_arch = "wasm32"))]
    let done = {
        use rayon::prelude::*;
        out.par_chunks_mut(dw * 4 * BAND).enumerate().all(|(i, o)| band(i, o))
    };
    #[cfg(target_arch = "wasm32")]
    let done = out.chunks_mut(dw * 4 * BAND).enumerate().all(|(i, o)| band(i, o));
    if !done {
        return None;
    }
    let at = Rect::new(dst.x0.checked_add(dx)?, dst.y0.checked_add(dy)?, dst.x1.checked_add(dx)?, dst.y1.checked_add(dy)?);
    let mut s = Surface::new(PixelFormat::RGBA8);
    s.try_write_interleaved(at, &out).ok()?;
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::super::{Resample, resize_surface};
    use super::*;

    fn picture(w: usize, h: usize, alpha: impl Fn(usize) -> u8) -> Surface {
        let px: Vec<u8> = (0..w * h).flat_map(|i| [(i * 7 % 256) as u8, (i / w * 5 % 256) as u8, (i * 31 % 251) as u8, alpha(i)]).collect();
        Surface::from_interleaved(PixelFormat::RGBA8, Rect::new(0, 0, w as i32, h as i32), &px)
    }

    #[test]
    fn it_matches_the_float_resize_inside_and_stays_opaque_to_the_edge() {
        let src = picture(431, 307, |_| 255);
        for scale in [0.87, 0.5, 0.31] {
            let fast = reduce_opaque_rgba8(&src, (431, 307), scale, (0, 0)).expect("an opaque photo");
            let full = resize_surface(&src, scale, scale, Resample::Bilinear);
            let b = fast.content_bounds();
            assert_eq!(b, scaled_rect(Rect::new(0, 0, 431, 307), scale, scale));
            let inner = Rect::new(b.x0 + 2, b.y0 + 2, b.x1 - 2, b.y1 - 2);
            let (a, c) = (fast.to_interleaved(inner), full.to_interleaved(inner));
            let worst = a.iter().zip(&c).map(|(x, y)| x.abs_diff(*y)).max().unwrap();
            assert!(worst <= 2, "{scale}: {worst} levels apart");
            assert!(fast.to_interleaved(b).as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            // Moved: the same pixels somewhere else.
            let moved = reduce_opaque_rgba8(&src, (431, 307), scale, (33, -7)).unwrap();
            assert_eq!(moved.to_interleaved(Rect::new(b.x0 + 33, b.y0 - 7, b.x1 + 33, b.y1 - 7)), fast.to_interleaved(b));
        }
    }

    #[test]
    fn transparency_and_a_partial_picture_are_left_to_the_full_resize() {
        assert!(reduce_opaque_rgba8(&picture(64, 64, |i| if i == 900 { 254 } else { 255 }), (64, 64), 0.5, (0, 0)).is_none());
        assert!(reduce_opaque_rgba8(&picture(64, 64, |_| 255), (80, 64), 0.5, (0, 0)).is_none());
        assert!(reduce_opaque_rgba8(&picture(64, 64, |_| 255), (64, 64), 1.5, (0, 0)).is_none());
    }
}
