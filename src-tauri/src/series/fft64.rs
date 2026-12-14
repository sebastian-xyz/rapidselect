//! Self-contained, zero-dependency Pure-Rust 2D Radix-2 FFT for fixed 64×64 thumbnails
//! and regularized phase correlation.

use std::f32::consts::PI;
use std::ops::{Add, Mul, Sub};
use std::sync::OnceLock;

pub const THUMB_DIM: usize = 64;
pub const THUMB_PIXELS: usize = THUMB_DIM * THUMB_DIM;

#[derive(Debug, Clone, Copy, Default)]
pub struct C32 {
    pub re: f32,
    pub im: f32,
}

impl C32 {
    #[inline]
    pub const fn new(re: f32, im: f32) -> Self {
        Self { re, im }
    }

    #[inline]
    pub fn conj(self) -> Self {
        Self::new(self.re, -self.im)
    }

    #[inline]
    pub fn norm(self) -> f32 {
        self.re.hypot(self.im)
    }

    #[inline]
    pub fn scale(self, s: f32) -> Self {
        Self::new(self.re * s, self.im * s)
    }
}

impl Add for C32 {
    type Output = Self;
    #[inline]
    fn add(self, o: Self) -> Self {
        Self::new(self.re + o.re, self.im + o.im)
    }
}

impl Sub for C32 {
    type Output = Self;
    #[inline]
    fn sub(self, o: Self) -> Self {
        Self::new(self.re - o.re, self.im - o.im)
    }
}

impl Mul for C32 {
    type Output = Self;
    #[inline]
    fn mul(self, o: Self) -> Self {
        Self::new(
            self.re * o.re - self.im * o.im,
            self.re * o.im + self.im * o.re,
        )
    }
}

struct FftTables {
    bit_rev: [usize; THUMB_DIM],
    twiddle_fwd: [[C32; THUMB_DIM / 2]; 6],
    twiddle_inv: [[C32; THUMB_DIM / 2]; 6],
    hann: [f32; THUMB_DIM],
}

static TABLES: OnceLock<FftTables> = OnceLock::new();

fn tables() -> &'static FftTables {
    TABLES.get_or_init(|| {
        let mut bit_rev = [0usize; THUMB_DIM];
        for (i, slot) in bit_rev.iter_mut().enumerate() {
            let mut x = i;
            let mut r = 0usize;
            for _ in 0..6 {
                r = (r << 1) | (x & 1);
                x >>= 1;
            }
            *slot = r;
        }

        let mut twiddle_fwd = [[C32::default(); THUMB_DIM / 2]; 6];
        let mut twiddle_inv = [[C32::default(); THUMB_DIM / 2]; 6];
        for stage in 0..6 {
            let len = 1usize << (stage + 1);
            let half = len >> 1;
            let angle_step = 2.0 * PI / (len as f32);
            for k in 0..half {
                let a = angle_step * (k as f32);
                let (sin_a, cos_a) = a.sin_cos();
                twiddle_fwd[stage][k] = C32::new(cos_a, -sin_a);
                twiddle_inv[stage][k] = C32::new(cos_a, sin_a);
            }
        }

        let mut hann = [0f32; THUMB_DIM];
        for (i, slot) in hann.iter_mut().enumerate() {
            *slot = 0.5 - 0.5 * (2.0 * PI * (i as f32) / ((THUMB_DIM - 1) as f32)).cos();
        }

        FftTables {
            bit_rev,
            twiddle_fwd,
            twiddle_inv,
            hann,
        }
    })
}

/// In-place iterative Cooley-Tukey Radix-2 1D FFT of length 64 (zero heap allocations).
pub fn fft_1d_64(buf: &mut [C32; THUMB_DIM], inverse: bool) {
    let tbl = tables();
    for i in 0..THUMB_DIM {
        let j = tbl.bit_rev[i];
        if i < j {
            buf.swap(i, j);
        }
    }

    let twiddles = if inverse {
        &tbl.twiddle_inv
    } else {
        &tbl.twiddle_fwd
    };

    for (stage, stage_tw) in twiddles.iter().enumerate() {
        let len = 1usize << (stage + 1);
        let half = len >> 1;
        let mut base = 0;
        while base < THUMB_DIM {
            for k in 0..half {
                let u = buf[base + k];
                let v = buf[base + k + half].mul(stage_tw[k]);
                buf[base + k] = u.add(v);
                buf[base + k + half] = u.sub(v);
            }
            base += len;
        }
    }
}

/// In-place separable 2D FFT on a 64×64 complex grid (stack-only scratch column).
pub fn fft_2d_64(grid: &mut [C32; THUMB_PIXELS], inverse: bool) {
    for row_idx in 0..THUMB_DIM {
        let start = row_idx * THUMB_DIM;
        let row: &mut [C32; THUMB_DIM] = (&mut grid[start..start + THUMB_DIM])
            .try_into()
            .expect("64-element row");
        fft_1d_64(row, inverse);
    }

    let mut col = [C32::default(); THUMB_DIM];
    for x in 0..THUMB_DIM {
        for (y, slot) in col.iter_mut().enumerate() {
            *slot = grid[y * THUMB_DIM + x];
        }
        fft_1d_64(&mut col, inverse);
        for (y, &val) in col.iter().enumerate() {
            grid[y * THUMB_DIM + x] = val;
        }
    }
}

/// Applies zero-mean centering + 2D Hann window and computes the forward 2D FFT spectrum.
/// The result can be cached per image to eliminate 2 of 3 FFTs per pair comparison.
pub fn windowed_spectrum_64(pixels: &[f32; THUMB_PIXELS]) -> Box<[C32; THUMB_PIXELS]> {
    let tbl = tables();
    let mean = pixels.iter().sum::<f32>() / (THUMB_PIXELS as f32);
    let mut grid = Box::new([C32::default(); THUMB_PIXELS]);
    for y in 0..THUMB_DIM {
        let hy = tbl.hann[y];
        let row_off = y * THUMB_DIM;
        for x in 0..THUMB_DIM {
            let val = (pixels[row_off + x] - mean) * tbl.hann[x] * hy;
            grid[row_off + x] = C32::new(val, 0.0);
        }
    }
    fft_2d_64(&mut grid, false);
    grid
}

/// Computes the inverse regularized cross-power surface on a 64×64 grid.
fn cross_power_surface(
    fa: &[C32; THUMB_PIXELS],
    fb: &[C32; THUMB_PIXELS],
) -> Option<Box<[C32; THUMB_PIXELS]>> {
    let mut cross = Box::new([C32::default(); THUMB_PIXELS]);
    let mut max_norm = 0.0f32;

    for i in 0..THUMB_PIXELS {
        let c = fb[i].mul(fa[i].conj());
        let n = c.norm();
        if n > max_norm {
            max_norm = n;
        }
        cross[i] = c;
    }

    if max_norm <= 1e-9 {
        return None;
    }

    let floor = (max_norm * 0.015).max(1e-9);
    for c in cross.iter_mut() {
        let denom = c.norm() + floor;
        *c = c.scale(1.0 / denom);
    }

    fft_2d_64(&mut cross, true);
    Some(cross)
}

#[inline]
fn wrap_coord(v: usize) -> i32 {
    if v > THUMB_DIM / 2 {
        v as i32 - THUMB_DIM as i32
    } else {
        v as i32
    }
}

/// Finds translation `(dx, dy)` such that `b(x, y) ≈ a(x - dx, y - dy)` via regularized
/// phase correlation on precomputed 64×64 spectra.
///
/// The light adaptive floor (`0.015 * max_norm`) prevents noise amplification on flat,
/// dark, or heavily blurred bokeh frames while preserving pixel-exact edge registration.
pub fn phase_shift_from_spectra(fa: &[C32; THUMB_PIXELS], fb: &[C32; THUMB_PIXELS]) -> (i32, i32) {
    let Some(cross) = cross_power_surface(fa, fb) else {
        return (0, 0);
    };

    let mut best_idx = 0usize;
    let mut best_val = f32::NEG_INFINITY;
    for (i, c) in cross.iter().enumerate() {
        if c.re > best_val {
            best_val = c.re;
            best_idx = i;
        }
    }

    (
        wrap_coord(best_idx % THUMB_DIM),
        wrap_coord(best_idx / THUMB_DIM),
    )
}

/// Returns up to `top_k` distinct translation candidates `(dx, dy)` strictly inside
/// `|dx| <= max_shift_px && |dy| <= max_shift_px`, plus `(0, 0)` always included.
///
/// Bounding the search window prevents spurious noise/aliasing peaks outside `max_shift`
/// (common on clipped HDR skies, moving clouds, or periodic foliage) from discarding a
/// valid near-zero alignment.
pub fn phase_shift_candidates(
    fa: &[C32; THUMB_PIXELS],
    fb: &[C32; THUMB_PIXELS],
    max_shift_px: i32,
    top_k: usize,
) -> Vec<(i32, i32)> {
    let limit = max_shift_px.clamp(0, (THUMB_DIM / 2) as i32);
    let Some(cross) = cross_power_surface(fa, fb) else {
        return vec![(0, 0)];
    };

    let mut scored: Vec<(f32, i32, i32)> = Vec::new();
    for y in 0..THUMB_DIM {
        let dy = wrap_coord(y);
        if dy.abs() > limit {
            continue;
        }
        let row = y * THUMB_DIM;
        for x in 0..THUMB_DIM {
            let dx = wrap_coord(x);
            if dx.abs() > limit {
                continue;
            }
            let val = cross[row + x].re;
            if val.is_finite() {
                scored.push((val, dx, dy));
            }
        }
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut out: Vec<(i32, i32)> = Vec::with_capacity(top_k + 1);
    for &(_val, dx, dy) in &scored {
        if out.len() >= top_k {
            break;
        }
        // Require at least 2 px separation between peaks so we explore genuinely distinct alignments
        let too_close = out
            .iter()
            .any(|&(ox, oy)| (ox - dx).abs() <= 1 && (oy - dy).abs() <= 1);
        if !too_close {
            out.push((dx, dy));
        }
    }

    if !out.contains(&(0, 0)) {
        out.push((0, 0));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhasePeak {
    pub dx: i32,
    pub dy: i32,
    pub peak: f32,
    pub psr: f32,
}

/// Returns up to `top_k` distinct translation peaks separated by at least 2 px, ordered by
/// descending `peak`, along with each peak's Peak-to-Sidelobe Ratio (`psr`).
///
/// Sidelobe statistics exclude a Chebyshev radius of `3` px around each candidate peak `(dx, dy)`
/// within the search window `|dx| <= max_shift_px && |dy| <= max_shift_px`.
pub fn phase_shift_candidates_with_psr(
    fa: &[C32; THUMB_PIXELS],
    fb: &[C32; THUMB_PIXELS],
    max_shift_px: i32,
    top_k: usize,
) -> Vec<PhasePeak> {
    if top_k == 0 {
        return Vec::new();
    }
    let limit = max_shift_px.clamp(0, (THUMB_DIM / 2) as i32);
    let Some(cross) = cross_power_surface(fa, fb) else {
        return Vec::new();
    };

    let mut scored: Vec<(f32, i32, i32)> = Vec::new();
    for y in 0..THUMB_DIM {
        let dy = wrap_coord(y);
        if dy.abs() > limit {
            continue;
        }
        let row = y * THUMB_DIM;
        for x in 0..THUMB_DIM {
            let dx = wrap_coord(x);
            if dx.abs() > limit {
                continue;
            }
            let val = cross[row + x].re;
            if val.is_finite() {
                scored.push((val, dx, dy));
            }
        }
    }

    if scored.is_empty() {
        return Vec::new();
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut out: Vec<PhasePeak> = Vec::with_capacity(top_k);
    for &(peak, dx, dy) in &scored {
        if out.len() >= top_k {
            break;
        }
        let too_close = out
            .iter()
            .any(|p| (p.dx - dx).abs() <= 1 && (p.dy - dy).abs() <= 1);
        if too_close {
            continue;
        }

        let mut sum = 0.0f64;
        let mut sum2 = 0.0f64;
        let mut count = 0usize;
        for &(val, sx, sy) in &scored {
            if (sx - dx).abs().max((sy - dy).abs()) <= 3 {
                continue;
            }
            let v = f64::from(val);
            sum += v;
            sum2 += v * v;
            count += 1;
        }

        let psr = if count < 16 {
            0.0
        } else {
            let inv_n = 1.0 / (count as f64);
            let mean = sum * inv_n;
            let var = (sum2 * inv_n - mean * mean).max(0.0);
            let std = var.sqrt();
            if !std.is_finite() || std <= 1e-6 {
                0.0
            } else {
                ((f64::from(peak) - mean) / std).max(0.0) as f32
            }
        };

        out.push(PhasePeak { dx, dy, peak, psr });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_2d_roundtrip_and_parseval_energy_conservation() {
        let mut original = Box::new([C32::default(); THUMB_PIXELS]);
        let mut energy_time = 0.0f64;
        for (i, slot) in original.iter_mut().enumerate() {
            let v = ((i * 37 % 251) as f32 / 251.0) - 0.5;
            *slot = C32::new(v, 0.0);
            energy_time += (v as f64) * (v as f64);
        }

        let mut buf = original.clone();
        fft_2d_64(&mut buf, false);

        let energy_freq: f64 = buf
            .iter()
            .map(|c| (c.re as f64).powi(2) + (c.im as f64).powi(2))
            .sum::<f64>()
            / (THUMB_PIXELS as f64);
        assert!(
            (energy_time - energy_freq).abs() < 1e-2,
            "Parseval failed: time={energy_time}, freq={energy_freq}"
        );

        fft_2d_64(&mut buf, true);
        let inv_scale = 1.0 / (THUMB_PIXELS as f32);
        let max_err = original
            .iter()
            .zip(buf.iter())
            .map(|(a, b)| {
                (a.re - b.re * inv_scale)
                    .abs()
                    .max((b.im * inv_scale).abs())
            })
            .fold(0.0f32, f32::max);
        assert!(max_err < 1e-4, "roundtrip max_err={max_err}");
    }

    #[test]
    fn phase_shift_candidates_with_psr_distinguishes_textured_flat_and_periodic() {
        // Textured non-periodic image shifted by (+7, -4)
        let sample = |x: f32, y: f32| -> f32 {
            let b1 = (-((x - 24.0).powi(2) + (y - 30.0).powi(2)) / 28.0).exp() * 180.0;
            let b2 = (-((x - 42.0).powi(2) + (y - 18.0).powi(2)) / 14.0).exp() * 140.0;
            let b3 = (-((x - 19.0).powi(2) + (y - 45.0).powi(2)) / 20.0).exp() * 120.0;
            let hash_noise = ((x * 12.9898 + y * 78.233).sin() * 43_758.545).fract() * 55.0;
            b1 + b2 + b3 + hash_noise
        };

        let mut img_a = [0f32; THUMB_PIXELS];
        let mut img_b = [0f32; THUMB_PIXELS];
        for y in 0..THUMB_DIM {
            for x in 0..THUMB_DIM {
                img_a[y * THUMB_DIM + x] = sample(x as f32, y as f32);
                img_b[y * THUMB_DIM + x] = sample(x as f32 - 7.0, y as f32 + 4.0);
            }
        }
        let fa = windowed_spectrum_64(&img_a);
        let fb = windowed_spectrum_64(&img_b);
        let peaks = phase_shift_candidates_with_psr(&fa, &fb, 20, 3);
        assert!(!peaks.is_empty(), "textured pair should produce peaks");
        assert_eq!(peaks[0].dx, 7);
        assert_eq!(peaks[0].dy, -4);
        assert!(
            peaks[0].psr > 5.0,
            "expected sharp textured peak PSR > 5.0, got {}",
            peaks[0].psr
        );

        // Flat / zero-variance images return empty
        let flat = [128.0f32; THUMB_PIXELS];
        let ff = windowed_spectrum_64(&flat);
        assert!(phase_shift_candidates_with_psr(&ff, &ff, 20, 3).is_empty());

        // Repetitive periodic sine image yields low PSR
        let mut sine_a = [0f32; THUMB_PIXELS];
        let mut sine_b = [0f32; THUMB_PIXELS];
        for y in 0..THUMB_DIM {
            for x in 0..THUMB_DIM {
                sine_a[y * THUMB_DIM + x] = (2.0 * PI * (x as f32) / 8.0).sin() * 100.0;
                sine_b[y * THUMB_DIM + x] = (2.0 * PI * ((x as f32) - 2.0) / 8.0).sin() * 100.0;
            }
        }
        let sa = windowed_spectrum_64(&sine_a);
        let sb = windowed_spectrum_64(&sine_b);
        let sine_peaks = phase_shift_candidates_with_psr(&sa, &sb, 20, 3);
        if let Some(best) = sine_peaks.first() {
            assert!(
                best.psr < 3.5,
                "expected periodic sine PSR < 3.5, got {}",
                best.psr
            );
        }
    }
}
