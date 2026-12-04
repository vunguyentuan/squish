//! WebP via libwebp: method 6, sharp YUV and exact-free alpha for the best ratio.
//!
//! libwebp converts RGB to YUV with sharp YUV on one thread, which is more than half of a lossy
//! encode. Squish runs that conversion itself (a faster, bit-exact port, see `sharpyuv`) in
//! overlapping horizontal bands across all cores, and hands libwebp ready YUV planes.

use std::borrow::Cow;
use std::ffi::c_int;

use image::DynamicImage;
use libwebp_sys as ffi;
use rayon::prelude::*;
use webp::{Encoder, WebPConfig};

use crate::decode;
use crate::engine::{EngineError, Settings};
use crate::format;
use crate::sharpyuv;

/// Re-encodes an existing WebP. Lossless sources stay lossless.
pub fn reencode(data: &[u8], settings: &Settings) -> Result<Vec<u8>, EngineError> {
    if format::is_animated_webp(data) {
        return Err(EngineError::Unsupported("Animated WebP is not supported yet".into()));
    }
    let source_lossless = format::is_lossless_webp(data);
    if settings.lossless && !source_lossless {
        // Nothing to gain losslessly from an already-lossy bitstream.
        return Ok(data.to_vec());
    }
    let raster = decode::decode(data)?;
    encode(&raster.image, settings.lossless || source_lossless, settings)
}

pub fn encode(image: &DynamicImage, lossless: bool, settings: &Settings) -> Result<Vec<u8>, EngineError> {
    let config = config(lossless, settings)?;
    let has_alpha = image.color().has_alpha();
    // Borrow 8-bit buffers as they are; convert (copy) only other layouts.
    let (pixels, step): (Cow<[u8]>, usize) = match image {
        DynamicImage::ImageRgb8(rgb) => (Cow::Borrowed(rgb.as_raw()), 3),
        DynamicImage::ImageRgba8(rgba) => (Cow::Borrowed(rgba.as_raw()), 4),
        _ if has_alpha => (Cow::Owned(image.to_rgba8().into_raw()), 4),
        _ => (Cow::Owned(image.to_rgb8().into_raw()), 3),
    };
    let (width, height) = (image.width(), image.height());
    if !lossless && width >= MIN_BANDED_SIDE && height >= MIN_BANDED_SIDE {
        return encode_banded_sharp_yuv(&pixels, step, width, height, &config);
    }
    let encoder = if has_alpha {
        Encoder::from_rgba(&pixels, width, height)
    } else {
        Encoder::from_rgb(&pixels, width, height)
    };
    encoder
        .encode_advanced(&config)
        .map(|m| m.to_vec())
        .map_err(|e| EngineError::Encode(format!("libwebp: {e:?}")))
}

fn config(lossless: bool, settings: &Settings) -> Result<WebPConfig, EngineError> {
    let mut config = WebPConfig::new().map_err(|_| EngineError::Encode("libwebp: bad config".into()))?;
    config.method = match settings.effort {
        0 => 4,
        1 => 5,
        _ => 6,
    };
    config.thread_level = 1;
    if lossless {
        config.lossless = 1;
        // For lossless, "quality" is compression effort.
        config.quality = match settings.effort {
            0 => 50.0,
            1 => 80.0,
            _ => 100.0,
        };
        config.exact = 0;
    } else {
        config.lossless = 0;
        config.quality = settings.quality.clamp(1, 100) as f32;
        config.use_sharp_yuv = 1;
        config.alpha_quality = 100;
        config.pass = if settings.effort >= 2 { 6 } else { 1 };
    }
    Ok(config)
}

/// Below this, banding isn't worth it (and libwebp's own path is used, bit for bit).
const MIN_BANDED_SIDE: u32 = 256;
/// Rows each band converts beyond its own edges. Sharp YUV's 4 iterations each reach one chroma
/// row (two luma rows) further, so 16 rows hide the band edges completely.
const BAND_OVERLAP: usize = 16;

/// Frees a libwebp picture (and the memory writer's buffer) on every exit path.
struct Picture {
    pic: ffi::WebPPicture,
    writer: ffi::WebPMemoryWriter,
}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe {
            ffi::WebPPictureFree(&mut self.pic);
            ffi::WebPMemoryWriterClear(&mut self.writer);
        }
    }
}

fn encode_banded_sharp_yuv(pixels: &[u8], step: usize, width: u32, height: u32, config: &WebPConfig) -> Result<Vec<u8>, EngineError> {
    let fail = |what: &str| EngineError::Encode(format!("libwebp: {what}"));
    let (w, h) = (width as usize, height as usize);
    let stride = w * step;
    let has_alpha = step == 4 && pixels.chunks_exact(4).any(|p| p[3] != 255);

    let mut p = Box::new(Picture { pic: unsafe { std::mem::zeroed() }, writer: unsafe { std::mem::zeroed() } });
    unsafe {
        if !ffi::WebPPictureInit(&mut p.pic) {
            return Err(fail("bad picture"));
        }
        ffi::WebPMemoryWriterInit(&mut p.writer);
    }
    p.pic.use_argb = 0;
    p.pic.width = width as c_int;
    p.pic.height = height as c_int;
    p.pic.colorspace = if has_alpha { ffi::WebPEncCSP::WEBP_YUV420A } else { ffi::WebPEncCSP::WEBP_YUV420 };
    if unsafe { ffi::WebPPictureAlloc(&mut p.pic) } == 0 {
        return Err(fail("out of memory"));
    }

    let uv_w = w.div_ceil(2);
    let (y_stride, uv_stride) = (p.pic.y_stride as usize, p.pic.uv_stride as usize);
    let (y_plane, u_plane, v_plane) = unsafe {
        (
            std::slice::from_raw_parts_mut(p.pic.y, y_stride * h),
            std::slice::from_raw_parts_mut(p.pic.u, uv_stride * h.div_ceil(2)),
            std::slice::from_raw_parts_mut(p.pic.v, uv_stride * h.div_ceil(2)),
        )
    };

    // Even-height bands, one or two per core, never thinner than a few overlaps.
    let threads = rayon::current_num_threads().max(1);
    let band = (h.div_ceil(threads * 2).max(BAND_OVERLAP * 8) + 1) & !1;
    y_plane
        .par_chunks_mut(band * y_stride)
        .zip(u_plane.par_chunks_mut(band / 2 * uv_stride))
        .zip(v_plane.par_chunks_mut(band / 2 * uv_stride))
        .enumerate()
        .for_each(|(i, ((y_out, u_out), v_out))| {
            let start = i * band;
            let end = (start + band).min(h);
            let src_start = start.saturating_sub(BAND_OVERLAP);
            let src_end = (end + BAND_OVERLAP).min(h);
            let rows = src_end - src_start;
            let mut y = vec![0u8; w * rows];
            let mut u = vec![0u8; uv_w * rows.div_ceil(2)];
            let mut v = vec![0u8; uv_w * rows.div_ceil(2)];
            sharpyuv::convert(&pixels[src_start * stride..src_end * stride], step, stride, w, rows, &mut y, w, &mut u, &mut v, uv_w);
            let skip = start - src_start;
            for (r, out) in y_out.chunks_mut(y_stride).enumerate() {
                out[..w].copy_from_slice(&y[(skip + r) * w..][..w]);
            }
            for (r, (u_row, v_row)) in u_out.chunks_mut(uv_stride).zip(v_out.chunks_mut(uv_stride)).enumerate() {
                let at = (skip / 2 + r) * uv_w;
                u_row[..uv_w].copy_from_slice(&u[at..at + uv_w]);
                v_row[..uv_w].copy_from_slice(&v[at..at + uv_w]);
            }
        });
    if has_alpha {
        let a_stride = p.pic.a_stride as usize;
        let a_plane = unsafe { std::slice::from_raw_parts_mut(p.pic.a, a_stride * h) };
        for (out, row) in a_plane.chunks_mut(a_stride).zip(pixels.chunks_exact(stride)) {
            for (dst, px) in out[..w].iter_mut().zip(row.chunks_exact(4)) {
                *dst = px[3];
            }
        }
    }

    p.pic.writer = Some(ffi::WebPMemoryWrite);
    p.pic.custom_ptr = (&mut p.writer as *mut ffi::WebPMemoryWriter).cast();
    if unsafe { ffi::WebPEncode(config, &mut p.pic) } == 0 {
        return Err(fail(&format!("{:?}", p.pic.error_code)));
    }
    Ok(unsafe { std::slice::from_raw_parts(p.writer.mem, p.writer.size) }.to_vec())
}
