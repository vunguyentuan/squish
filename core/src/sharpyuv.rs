//! Sharp RGB → YUV 4:2:0, a bit-exact port of libwebp's libsharpyuv for its one case Squish uses:
//! 8-bit RGB, the WebP (BT.601 limited) matrix and the sRGB transfer function.
//!
//! libsharpyuv calls out of line, through generic interpolation code, for every gamma lookup
//! (about forty calls per pixel). Here the 8-bit input makes gamma → linear a plain 1024-entry
//! table and linear → gamma a two-load interpolation, all inlined: the same output, ~4× faster.

use std::sync::OnceLock;

/// Bits of extra precision libsharpyuv adds to 8-bit input (`GetPrecisionShift`).
const SFIX: u32 = 2;
const BIT_DEPTH: u32 = 8 + SFIX;
const MAX_Y: i32 = (1 << BIT_DEPTH) - 1;
const ITERATIONS: usize = 4;
const YUV_FIX: u32 = 16;
const YUV_HALF: i64 = 1 << (YUV_FIX - 1);

const GAMMA_TO_LINEAR_TAB_SIZE: usize = 1 << 10;
const LINEAR_TO_GAMMA_TAB_BITS: u32 = 9;
const LINEAR_TO_GAMMA_TAB_SIZE: usize = 1 << LINEAR_TO_GAMMA_TAB_BITS;
const GAMMA_TO_LINEAR_BITS: u32 = 16;

struct Tables {
    /// Gamma (10-bit) → linear (16-bit): `kGammaToLinearTabS`, exact for every 10-bit input.
    to_linear: [u32; GAMMA_TO_LINEAR_TAB_SIZE + 2],
    /// `kLinearToGammaTabS`, pre-shifted to 10-bit output precision.
    to_gamma: [u32; LINEAR_TO_GAMMA_TAB_SIZE + 2],
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Box<Tables>> = OnceLock::new();
    TABLES.get_or_init(|| {
        // SharpYuvInitGammaTables, operation for operation.
        let a = 0.09929682680944_f64;
        let thresh = 0.018053968510807_f64;
        let gamma = 1.0 / 0.45;
        let final_scale = f64::from(1u32 << GAMMA_TO_LINEAR_BITS);
        let mut t = Box::new(Tables { to_linear: [0; GAMMA_TO_LINEAR_TAB_SIZE + 2], to_gamma: [0; LINEAR_TO_GAMMA_TAB_SIZE + 2] });
        let norm = 1.0 / GAMMA_TO_LINEAR_TAB_SIZE as f64;
        let a_rec = 1.0 / (1.0 + a);
        for v in 0..=GAMMA_TO_LINEAR_TAB_SIZE {
            let g = norm * v as f64;
            let value = if g <= thresh * 4.5 { g / 4.5 } else { (a_rec * (g + a)).powf(gamma) };
            t.to_linear[v] = (value * final_scale + 0.5) as u32;
        }
        t.to_linear[GAMMA_TO_LINEAR_TAB_SIZE + 1] = t.to_linear[GAMMA_TO_LINEAR_TAB_SIZE];
        let scale = 1.0 / LINEAR_TO_GAMMA_TAB_SIZE as f64;
        for v in 0..=LINEAR_TO_GAMMA_TAB_SIZE {
            let g = scale * v as f64;
            let value = if g <= thresh { 4.5 * g } else { (1.0 + a) * g.powf(1.0 / gamma) - a };
            t.to_gamma[v] = (final_scale * value + 0.5) as u32;
        }
        t.to_gamma[LINEAR_TO_GAMMA_TAB_SIZE + 1] = t.to_gamma[LINEAR_TO_GAMMA_TAB_SIZE];
        // FromLinearSrgb shifts every entry down to the 10-bit working precision.
        for e in t.to_gamma.iter_mut() {
            *e >>= GAMMA_TO_LINEAR_BITS - BIT_DEPTH;
        }
        t
    })
}

impl Tables {
    #[inline(always)]
    fn linear(&self, v: u16) -> u32 {
        // Inputs are 10-bit by construction; the mask only spares the bounds check.
        self.to_linear[usize::from(v) & (GAMMA_TO_LINEAR_TAB_SIZE - 1)]
    }

    /// FromLinearSrgb for a 16-bit linear value (0..=65536).
    #[inline(always)]
    fn gamma(&self, v: u32) -> u16 {
        const SHIFT: u32 = GAMMA_TO_LINEAR_BITS - LINEAR_TO_GAMMA_TAB_BITS;
        let pos = (v >> SHIFT) as usize;
        let x = v - ((pos as u32) << SHIFT);
        let v0 = self.to_gamma[pos.min(LINEAR_TO_GAMMA_TAB_SIZE)];
        let v1 = self.to_gamma[(pos + 1).min(LINEAR_TO_GAMMA_TAB_SIZE + 1)];
        (v0 + (((v1 - v0) * x + (1 << (SHIFT - 1))) >> SHIFT)) as u16
    }
}

#[inline(always)]
fn rgb_to_gray(r: i64, g: i64, b: i64) -> i64 {
    (13933 * r + 46871 * g + 4732 * b + YUV_HALF) >> YUV_FIX
}

#[inline(always)]
fn clip_y(v: i32) -> u16 {
    v.clamp(0, MAX_Y) as u16
}

/// One RGB row into three planes of `w` (even) values, the odd last pixel replicated.
fn import_row(rgb: &[u8], step: usize, width: usize, w: usize, dst: &mut [u16]) {
    let (r, rest) = dst.split_at_mut(w);
    let (g, b) = rest.split_at_mut(w);
    for (i, px) in rgb.chunks_exact(step).take(width).enumerate() {
        r[i] = u16::from(px[0]) << SFIX;
        g[i] = u16::from(px[1]) << SFIX;
        b[i] = u16::from(px[2]) << SFIX;
    }
    if width & 1 == 1 {
        r[width] = r[width - 1];
        g[width] = g[width - 1];
        b[width] = b[width - 1];
    }
}

fn store_gray(src: &[u16], y: &mut [u16], w: usize) {
    let (r, rest) = src.split_at(w);
    let (g, b) = rest.split_at(w);
    for i in 0..w {
        y[i] = rgb_to_gray(i64::from(r[i]), i64::from(g[i]), i64::from(b[i])) as u16;
    }
}

fn update_w(t: &Tables, src: &[u16], dst: &mut [u16], w: usize) {
    let (r, rest) = src.split_at(w);
    let (g, b) = rest.split_at(w);
    for (i, d) in dst[..w].iter_mut().enumerate() {
        let y = rgb_to_gray(i64::from(t.linear(r[i])), i64::from(t.linear(g[i])), i64::from(t.linear(b[i])));
        *d = t.gamma(y as u32);
    }
}

#[inline(always)]
fn scale_down(t: &Tables, a: u16, b: u16, c: u16, d: u16) -> i32 {
    i32::from(t.gamma((t.linear(a) + t.linear(b) + t.linear(c) + t.linear(d) + 2) >> 2))
}

fn update_chroma(t: &Tables, src1: &[u16], src2: &[u16], dst: &mut [i16], uv_w: usize) {
    let w = 2 * uv_w;
    let (dr, rest) = dst.split_at_mut(uv_w);
    let (dg, db) = rest.split_at_mut(uv_w);
    for i in 0..uv_w {
        let k = 2 * i;
        let r = scale_down(t, src1[k], src1[k + 1], src2[k], src2[k + 1]);
        let g = scale_down(t, src1[w + k], src1[w + k + 1], src2[w + k], src2[w + k + 1]);
        let b = scale_down(t, src1[2 * w + k], src1[2 * w + k + 1], src2[2 * w + k], src2[2 * w + k + 1]);
        let gray = rgb_to_gray(i64::from(r), i64::from(g), i64::from(b)) as i32;
        dr[i] = (r - gray) as i16;
        dg[i] = (g - gray) as i16;
        db[i] = (b - gray) as i16;
    }
}

#[inline(always)]
fn filter2(a: i16, b: i16, w0: u16) -> u16 {
    clip_y(((i32::from(a) * 3 + i32::from(b) + 2) >> 2) + i32::from(w0))
}

/// SharpYuvFilterRow: bilinear chroma upsampling of one row, added to luma.
fn filter_row(a: &[i16], b: &[i16], len: usize, best_y: &[u16], out: &mut [u16]) {
    for i in 0..len {
        let (a0, a1, b0, b1) = (i32::from(a[i]), i32::from(a[i + 1]), i32::from(b[i]), i32::from(b[i + 1]));
        let v0 = (a0 * 9 + a1 * 3 + b0 * 3 + b1 + 8) >> 4;
        let v1 = (a1 * 9 + a0 * 3 + b1 * 3 + b0 + 8) >> 4;
        out[2 * i] = clip_y(i32::from(best_y[2 * i]) + v0);
        out[2 * i + 1] = clip_y(i32::from(best_y[2 * i + 1]) + v1);
    }
}

#[allow(clippy::too_many_arguments)]
fn interpolate_two_rows(best_y: &[u16], prev: &[i16], cur: &[i16], next: &[i16], w: usize, out1: &mut [u16], out2: &mut [u16]) {
    let uv_w = w / 2;
    let len = (w - 1) / 2;
    for k in 0..3 {
        let (p, c, n) = (&prev[k * uv_w..][..uv_w], &cur[k * uv_w..][..uv_w], &next[k * uv_w..][..uv_w]);
        let (o1, o2) = (&mut out1[k * w..][..w], &mut out2[k * w..][..w]);
        o1[0] = filter2(c[0], p[0], best_y[0]);
        o2[0] = filter2(c[0], n[0], best_y[w]);
        filter_row(c, p, len, &best_y[1..], &mut o1[1..]);
        filter_row(c, n, len, &best_y[w + 1..], &mut o2[1..]);
        // `w` is always even here.
        o1[w - 1] = filter2(c[uv_w - 1], p[uv_w - 1], best_y[w - 1]);
        o2[w - 1] = filter2(c[uv_w - 1], n[uv_w - 1], best_y[2 * w - 1]);
    }
}

fn update_y(target: &[u16], src: &[u16], dst: &mut [u16]) -> u64 {
    let mut diff = 0u64;
    for ((d, &t), &s) in dst.iter_mut().zip(target).zip(src) {
        let delta = i32::from(t) - i32::from(s);
        *d = clip_y(i32::from(*d) + delta);
        diff += u64::from(delta.unsigned_abs());
    }
    diff
}

fn update_rgb(target: &[i16], src: &[i16], dst: &mut [i16]) {
    for ((d, &t), &s) in dst.iter_mut().zip(target).zip(src) {
        *d = (i32::from(*d) + i32::from(t) - i32::from(s)) as i16;
    }
}

/// The WebP matrix (`kSharpYuvMatrixWebp`) with its offsets in the 10-bit working precision.
const TO_Y: [i32; 4] = [16839, 33059, 6420, (16 << 16) << SFIX];
const TO_U: [i32; 4] = [-9719, -19081, 28800, (128 << 16) << SFIX];
const TO_V: [i32; 4] = [28800, -24116, -4684, (128 << 16) << SFIX];

#[inline(always)]
fn to_yuv(r: i32, g: i32, b: i32, c: &[i32; 4]) -> u8 {
    let v = ((c[0] * r + c[1] * g + c[2] * b + c[3] + (1 << (YUV_FIX + SFIX - 1))) >> (YUV_FIX + SFIX)) as i16;
    v.clamp(0, 255) as u8
}

/// Converts 8-bit RGB(A) rows (`step` bytes per pixel, `stride` per row) to Y, U and V planes.
#[allow(clippy::too_many_arguments)]
pub fn convert(
    rgb: &[u8],
    step: usize,
    stride: usize,
    width: usize,
    height: usize,
    y_out: &mut [u8],
    y_stride: usize,
    u_out: &mut [u8],
    v_out: &mut [u8],
    uv_stride: usize,
) {
    assert!(width > 0 && height > 0 && step >= 3 && rgb.len() >= stride * (height - 1) + step * width);
    let t = tables();
    let w = (width + 1) & !1;
    let h = (height + 1) & !1;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let row_uv = 3 * uv_w;

    let mut src1 = vec![0u16; 3 * w];
    let mut src2 = vec![0u16; 3 * w];
    let mut best_y = vec![0u16; w * h];
    let mut target_y = vec![0u16; w * h];
    let mut best_rgb_y = vec![0u16; 2 * w];
    let mut best_uv = vec![0i16; row_uv * uv_h];
    let mut target_uv = vec![0i16; row_uv * uv_h];
    let mut best_rgb_uv = vec![0i16; row_uv];

    for r in 0..uv_h {
        let j = 2 * r;
        import_row(&rgb[j * stride..], step, width, w, &mut src1);
        if j + 1 < height {
            import_row(&rgb[(j + 1) * stride..], step, width, w, &mut src2);
        } else {
            src2.copy_from_slice(&src1);
        }
        store_gray(&src1, &mut best_y[j * w..], w);
        store_gray(&src2, &mut best_y[(j + 1) * w..], w);
        update_w(t, &src1, &mut target_y[j * w..], w);
        update_w(t, &src2, &mut target_y[(j + 1) * w..], w);
        update_chroma(t, &src1, &src2, &mut target_uv[r * row_uv..][..row_uv], uv_w);
    }
    best_uv.copy_from_slice(&target_uv);

    let threshold = (3.0 * w as f64 * h as f64) as u64;
    let mut prev_diff = u64::MAX;
    for iteration in 0..ITERATIONS {
        let mut diff = 0u64;
        for r in 0..uv_h {
            let prev = r.saturating_sub(1);
            let next = if 2 * r + 2 < h { r + 1 } else { r };
            let rows = 2 * r * w..(2 * r + 2) * w;
            interpolate_two_rows(
                &best_y[rows.clone()],
                &best_uv[prev * row_uv..][..row_uv],
                &best_uv[r * row_uv..][..row_uv],
                &best_uv[next * row_uv..][..row_uv],
                w,
                &mut src1,
                &mut src2,
            );
            update_w(t, &src1, &mut best_rgb_y[..w], w);
            update_w(t, &src2, &mut best_rgb_y[w..], w);
            update_chroma(t, &src1, &src2, &mut best_rgb_uv, uv_w);
            diff += update_y(&target_y[rows.clone()], &best_rgb_y, &mut best_y[rows]);
            update_rgb(&target_uv[r * row_uv..][..row_uv], &best_rgb_uv, &mut best_uv[r * row_uv..][..row_uv]);
        }
        if iteration > 0 && (diff < threshold || diff > prev_diff) {
            break;
        }
        prev_diff = diff;
    }

    for j in 0..height {
        let uv = &best_uv[(j / 2) * row_uv..][..row_uv];
        let (ur, rest) = uv.split_at(uv_w);
        let (ug, ub) = rest.split_at(uv_w);
        let ys = &best_y[j * w..][..w];
        for (i, out) in y_out[j * y_stride..][..width].iter_mut().enumerate() {
            let gray = i32::from(ys[i]);
            let off = i / 2;
            *out = to_yuv(i32::from(ur[off]) + gray, i32::from(ug[off]) + gray, i32::from(ub[off]) + gray, &TO_Y);
        }
    }
    for j in 0..uv_h {
        let uv = &best_uv[j * row_uv..][..row_uv];
        let (ur, rest) = uv.split_at(uv_w);
        let (ug, ub) = rest.split_at(uv_w);
        let u_row = &mut u_out[j * uv_stride..][..uv_w];
        let v_row = &mut v_out[j * uv_stride..][..uv_w];
        for i in 0..uv_w {
            let (r, g, b) = (i32::from(ur[i]), i32::from(ug[i]), i32::from(ub[i]));
            u_row[i] = to_yuv(r, g, b, &TO_U);
            v_row[i] = to_yuv(r, g, b, &TO_V);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{c_int, c_void};

    unsafe extern "C" {
        fn SharpYuvConvert(
            r_ptr: *const c_void,
            g_ptr: *const c_void,
            b_ptr: *const c_void,
            rgb_step: c_int,
            rgb_stride: c_int,
            rgb_bit_depth: c_int,
            y_ptr: *mut c_void,
            y_stride: c_int,
            u_ptr: *mut c_void,
            u_stride: c_int,
            v_ptr: *mut c_void,
            v_stride: c_int,
            yuv_bit_depth: c_int,
            width: c_int,
            height: c_int,
            yuv_matrix: *const c_void,
        ) -> c_int;
        fn SharpYuvGetConversionMatrix(matrix_type: c_int) -> *const c_void;
    }

    type Planes = (Vec<u8>, Vec<u8>, Vec<u8>);

    fn libsharpyuv(rgb: &[u8], step: usize, width: usize, height: usize) -> Planes {
        let uv = width.div_ceil(2) * height.div_ceil(2);
        let (mut y, mut u, mut v) = (vec![0u8; width * height], vec![0u8; uv], vec![0u8; uv]);
        let ok = unsafe {
            SharpYuvConvert(
                rgb.as_ptr().cast(),
                rgb.as_ptr().add(1).cast(),
                rgb.as_ptr().add(2).cast(),
                step as c_int,
                (step * width) as c_int,
                8,
                y.as_mut_ptr().cast(),
                width as c_int,
                u.as_mut_ptr().cast(),
                width.div_ceil(2) as c_int,
                v.as_mut_ptr().cast(),
                width.div_ceil(2) as c_int,
                8,
                width as c_int,
                height as c_int,
                SharpYuvGetConversionMatrix(0),
            )
        };
        assert_eq!(ok, 1);
        (y, u, v)
    }

    fn ours(rgb: &[u8], step: usize, width: usize, height: usize) -> Planes {
        let uv = width.div_ceil(2) * height.div_ceil(2);
        let (mut y, mut u, mut v) = (vec![0u8; width * height], vec![0u8; uv], vec![0u8; uv]);
        super::convert(rgb, step, step * width, width, height, &mut y, width, &mut u, &mut v, width.div_ceil(2));
        (y, u, v)
    }

    /// Deterministic pixels with smooth areas, hard saturated edges and noise.
    fn pattern(width: usize, height: usize, step: usize, seed: u32) -> Vec<u8> {
        let mut state = seed.wrapping_mul(2_654_435_761).max(1);
        let mut noise = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut out = Vec::with_capacity(width * height * step);
        for y in 0..height {
            for x in 0..width {
                let n = noise();
                let px = match (x / 7 + y / 5) % 4 {
                    0 => [(x * 255 / width) as u8, (y * 255 / height) as u8, 128],
                    1 => [255, 0, (n & 0xFF) as u8],
                    2 => [(n & 0xFF) as u8, ((n >> 8) & 0xFF) as u8, ((n >> 16) & 0xFF) as u8],
                    _ => [0, 0, 255],
                };
                out.extend_from_slice(&px);
                if step == 4 {
                    out.push((n >> 24) as u8);
                }
            }
        }
        out
    }

    #[test]
    fn matches_libsharpyuv_bit_for_bit() {
        for (width, height, step) in [(4, 4, 3), (5, 7, 3), (64, 48, 4), (97, 131, 3), (256, 257, 4), (333, 200, 3)] {
            for seed in 1..4 {
                let rgb = pattern(width, height, step, seed);
                assert!(
                    ours(&rgb, step, width, height) == libsharpyuv(&rgb, step, width, height),
                    "{width}×{height} step {step} seed {seed}"
                );
            }
        }
    }
}
