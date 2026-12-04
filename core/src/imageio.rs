//! Apple ImageIO through its C API: HEIC/AVIF decoding and AVIF encoding.
//!
//! ImageIO's AVIF encoder matches rav1e (speed 6) on quality per byte while running 5–15× faster
//! and using a fifth of the CPU, so it is the AVIF encoder on macOS. HEIC and AVIF sources are
//! decoded straight into memory instead of round-tripping through a temporary PNG.

use std::ffi::c_void;
use std::ptr;

use image::{DynamicImage, RgbImage, RgbaImage};
use rayon::prelude::*;

use crate::decode::Raster;
use crate::engine::EngineError;

type CFTypeRef = *const c_void;
type CFIndex = isize;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorDefault: CFTypeRef;
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFRelease(cf: CFTypeRef);
    fn CFDataCreate(alloc: CFTypeRef, bytes: *const u8, len: CFIndex) -> CFTypeRef;
    fn CFDataCreateMutable(alloc: CFTypeRef, capacity: CFIndex) -> CFTypeRef;
    fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
    fn CFDataGetLength(data: CFTypeRef) -> CFIndex;
    fn CFDictionaryCreate(
        alloc: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: CFIndex,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFNumberCreate(alloc: CFTypeRef, the_type: CFIndex, value: *const c_void) -> CFTypeRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGColorSpaceSRGB: CFTypeRef;
    fn CGColorSpaceCreateWithName(name: CFTypeRef) -> CFTypeRef;
    fn CGColorSpaceCreateWithICCData(data: CFTypeRef) -> CFTypeRef;
    fn CGColorSpaceCopyICCData(space: CFTypeRef) -> CFTypeRef;
    fn CGColorSpaceGetModel(space: CFTypeRef) -> i32;
    fn CGImageGetWidth(image: CFTypeRef) -> usize;
    fn CGImageGetHeight(image: CFTypeRef) -> usize;
    fn CGImageGetColorSpace(image: CFTypeRef) -> CFTypeRef;
    fn CGImageGetAlphaInfo(image: CFTypeRef) -> u32;
    fn CGImageCreate(
        width: usize,
        height: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: CFTypeRef,
        bitmap_info: u32,
        provider: CFTypeRef,
        decode: *const f64,
        should_interpolate: bool,
        intent: i32,
    ) -> CFTypeRef;
    fn CGDataProviderCreateWithData(
        info: *mut c_void,
        data: *const c_void,
        size: usize,
        release: Option<unsafe extern "C" fn(info: *mut c_void, data: *const c_void, size: usize)>,
    ) -> CFTypeRef;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CFTypeRef,
        bitmap_info: u32,
    ) -> CFTypeRef;
    fn CGContextSetBlendMode(ctx: CFTypeRef, mode: i32);
    fn CGContextDrawImage(ctx: CFTypeRef, rect: CGRect, image: CFTypeRef);
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    static kCGImageSourceCreateThumbnailFromImageAlways: CFTypeRef;
    static kCGImageSourceCreateThumbnailWithTransform: CFTypeRef;
    static kCGImageSourceShouldCacheImmediately: CFTypeRef;
    static kCGImageDestinationLossyCompressionQuality: CFTypeRef;
    fn CGImageSourceCreateWithData(data: CFTypeRef, options: CFTypeRef) -> CFTypeRef;
    fn CGImageSourceCreateThumbnailAtIndex(source: CFTypeRef, index: usize, options: CFTypeRef) -> CFTypeRef;
    fn CGImageDestinationCreateWithData(data: CFTypeRef, uti: CFTypeRef, count: usize, options: CFTypeRef) -> CFTypeRef;
    fn CGImageDestinationAddImage(dest: CFTypeRef, image: CFTypeRef, properties: CFTypeRef);
    fn CGImageDestinationFinalize(dest: CFTypeRef) -> bool;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

const K_CF_NUMBER_DOUBLE: CFIndex = 13;
const K_CG_COLOR_SPACE_MODEL_RGB: i32 = 1;
const K_CG_IMAGE_ALPHA_NONE: u32 = 0;
const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
const K_CG_IMAGE_ALPHA_LAST: u32 = 3;
const K_CG_IMAGE_ALPHA_NONE_SKIP_LAST: u32 = 5;
const K_CG_IMAGE_ALPHA_NONE_SKIP_FIRST: u32 = 6;
const K_CG_BLEND_MODE_COPY: i32 = 17;
const K_CG_RENDERING_INTENT_DEFAULT: i32 = 0;

/// Releases a Core Foundation object when dropped.
struct Owned(CFTypeRef);

impl Owned {
    fn new(cf: CFTypeRef) -> Option<Self> {
        (!cf.is_null()).then_some(Self(cf))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

/// ImageIO is Objective-C inside; worker threads have no autorelease pool of their own.
fn with_pool<T>(f: impl FnOnce() -> T) -> T {
    struct Pool(*mut c_void);
    impl Drop for Pool {
        fn drop(&mut self) {
            unsafe { objc_autoreleasePoolPop(self.0) }
        }
    }
    let _pool = Pool(unsafe { objc_autoreleasePoolPush() });
    f()
}

unsafe fn dictionary(pairs: &[(CFTypeRef, CFTypeRef)]) -> Option<Owned> {
    let keys: Vec<CFTypeRef> = pairs.iter().map(|p| p.0).collect();
    let values: Vec<CFTypeRef> = pairs.iter().map(|p| p.1).collect();
    unsafe {
        Owned::new(CFDictionaryCreate(
            kCFAllocatorDefault,
            keys.as_ptr(),
            values.as_ptr(),
            pairs.len() as CFIndex,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        ))
    }
}

fn icc_of(space: CFTypeRef) -> Option<Vec<u8>> {
    unsafe {
        let data = Owned::new(CGColorSpaceCopyICCData(space))?;
        let len = CFDataGetLength(data.0) as usize;
        Some(std::slice::from_raw_parts(CFDataGetBytePtr(data.0), len).to_vec())
    }
}

/// Decodes anything ImageIO reads (HEIC, AVIF, …) into upright 8-bit pixels plus its ICC profile.
pub fn decode(data: &[u8]) -> Result<Raster, EngineError> {
    let fail = || EngineError::Decode("macOS couldn't decode this image".into());
    with_pool(|| unsafe {
        // Copied: CoreGraphics may keep the source alive longer than this borrow.
        let cf_data = Owned::new(CFDataCreate(kCFAllocatorDefault, data.as_ptr(), data.len() as CFIndex)).ok_or_else(fail)?;
        let source = Owned::new(CGImageSourceCreateWithData(cf_data.0, ptr::null())).ok_or_else(fail)?;
        // A "thumbnail" with no size limit is the full image with its EXIF orientation applied.
        let options = dictionary(&[
            (kCGImageSourceCreateThumbnailFromImageAlways, kCFBooleanTrue),
            (kCGImageSourceCreateThumbnailWithTransform, kCFBooleanTrue),
            (kCGImageSourceShouldCacheImmediately, kCFBooleanTrue),
        ])
        .ok_or_else(fail)?;
        let image = Owned::new(CGImageSourceCreateThumbnailAtIndex(source.0, 0, options.0)).ok_or_else(fail)?;

        let (width, height) = (CGImageGetWidth(image.0), CGImageGetHeight(image.0));
        if width == 0 || height == 0 {
            return Err(fail());
        }
        let has_alpha = !matches!(
            CGImageGetAlphaInfo(image.0),
            K_CG_IMAGE_ALPHA_NONE | K_CG_IMAGE_ALPHA_NONE_SKIP_LAST | K_CG_IMAGE_ALPHA_NONE_SKIP_FIRST
        );
        // Render in the image's own RGB space so no colour conversion happens; keep its profile.
        // (`own` is borrowed from the image; only a space we create needs releasing.)
        let own = CGImageGetColorSpace(image.0);
        let created;
        let space_ref = if !own.is_null() && CGColorSpaceGetModel(own) == K_CG_COLOR_SPACE_MODEL_RGB {
            own
        } else {
            created = Owned::new(CGColorSpaceCreateWithName(kCGColorSpaceSRGB)).ok_or_else(fail)?;
            created.0
        };
        let icc = icc_of(space_ref);

        let mut pixels = vec![0u8; width * height * 4];
        let info = if has_alpha { K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST } else { K_CG_IMAGE_ALPHA_NONE_SKIP_LAST };
        let ctx = Owned::new(CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            space_ref,
            info,
        ))
        .ok_or_else(fail)?;
        CGContextSetBlendMode(ctx.0, K_CG_BLEND_MODE_COPY);
        CGContextDrawImage(ctx.0, CGRect { x: 0.0, y: 0.0, width: width as f64, height: height as f64 }, image.0);
        drop(ctx);

        let (w, h) = (width as u32, height as u32);
        let image = if has_alpha {
            pixels.par_chunks_mut(width * 4).for_each(unpremultiply);
            DynamicImage::ImageRgba8(RgbaImage::from_raw(w, h, pixels).ok_or_else(fail)?)
        } else {
            let mut rgb = vec![0u8; width * height * 3];
            rgb.par_chunks_mut(width * 3).zip(pixels.par_chunks(width * 4)).for_each(|(dst, src)| {
                for (d, p) in dst.as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    *d = [p[0], p[1], p[2]];
                }
            });
            DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, rgb).ok_or_else(fail)?)
        };
        Ok(Raster { image, icc })
    })
}

fn unpremultiply(rgba: &mut [u8]) {
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

/// Squish's 1–100 scale → ImageIO's 0–1, calibrated so file sizes match the old rav1e
/// (speed 6) output at the same setting; at equal size ImageIO scores the same or better.
/// ImageIO has no lossless AVIF and refuses 1.0: 0.99 is its best (near-lossless) quality.
fn avif_quality(quality: u8) -> f64 {
    const POINTS: [(f64, f64); 7] = [(0.0, 0.0), (50.0, 0.42), (60.0, 0.48), (70.0, 0.57), (80.0, 0.66), (90.0, 0.85), (100.0, 0.99)];
    let q = f64::from(quality.clamp(1, 100));
    POINTS
        .windows(2)
        .find(|w| q <= w[1].0)
        .map(|w| w[0].1 + (q - w[0].0) * (w[1].1 - w[0].1) / (w[1].0 - w[0].0))
        .unwrap_or(1.0)
}

/// Encodes AVIF with ImageIO. `quality` is Squish's 1–100 scale; 100 asks for the best ImageIO does.
pub fn encode_avif(image: &DynamicImage, icc: Option<&[u8]>, quality: u8) -> Result<Vec<u8>, EngineError> {
    let fail = || EngineError::Encode("macOS couldn't encode AVIF".into());
    let has_alpha = image.color().has_alpha();
    let (width, height) = (image.width() as usize, image.height() as usize);
    let (bytes, components) = if has_alpha {
        (image.to_rgba8().into_raw(), 4)
    } else {
        (image.to_rgb8().into_raw(), 3)
    };
    with_pool(|| unsafe {
        let space = icc
            .and_then(|icc| {
                // Copied: colour spaces are cached and can outlive this call.
                let data = Owned::new(CFDataCreate(kCFAllocatorDefault, icc.as_ptr(), icc.len() as CFIndex))?;
                Owned::new(CGColorSpaceCreateWithICCData(data.0))
            })
            .filter(|s| CGColorSpaceGetModel(s.0) == K_CG_COLOR_SPACE_MODEL_RGB)
            .or_else(|| Owned::new(CGColorSpaceCreateWithName(kCGColorSpaceSRGB)))
            .ok_or_else(fail)?;

        // The provider owns the pixels (no copy) and frees them when CoreGraphics is done.
        let bytes = Box::new(bytes);
        let (ptr, len) = (bytes.as_ptr(), bytes.len());
        let info = Box::into_raw(bytes);
        let provider = Owned::new(CGDataProviderCreateWithData(info.cast(), ptr.cast(), len, Some(release_pixels)))
            .ok_or_else(|| {
                drop(Box::from_raw(info));
                fail()
            })?;
        let info = if has_alpha { K_CG_IMAGE_ALPHA_LAST } else { K_CG_IMAGE_ALPHA_NONE };
        let cg_image = Owned::new(CGImageCreate(
            width,
            height,
            8,
            8 * components,
            width * components,
            space.0,
            info,
            provider.0,
            ptr::null(),
            false,
            K_CG_RENDERING_INTENT_DEFAULT,
        ))
        .ok_or_else(fail)?;

        let out = Owned::new(CFDataCreateMutable(kCFAllocatorDefault, 0)).ok_or_else(fail)?;
        let uti = Owned::new(cf_string("public.avif")).ok_or_else(fail)?;
        let dest = Owned::new(CGImageDestinationCreateWithData(out.0, uti.0, 1, ptr::null())).ok_or_else(fail)?;
        let q = avif_quality(quality);
        let number = Owned::new(CFNumberCreate(kCFAllocatorDefault, K_CF_NUMBER_DOUBLE, (&q as *const f64).cast()))
            .ok_or_else(fail)?;
        let properties = dictionary(&[(kCGImageDestinationLossyCompressionQuality, number.0)]).ok_or_else(fail)?;
        CGImageDestinationAddImage(dest.0, cg_image.0, properties.0);
        if !CGImageDestinationFinalize(dest.0) {
            return Err(fail());
        }
        drop(dest);
        let len = CFDataGetLength(out.0) as usize;
        if len == 0 {
            return Err(fail());
        }
        Ok(std::slice::from_raw_parts(CFDataGetBytePtr(out.0), len).to_vec())
    })
}

unsafe extern "C" fn release_pixels(info: *mut c_void, _data: *const c_void, _size: usize) {
    drop(unsafe { Box::from_raw(info.cast::<Vec<u8>>()) });
}

unsafe fn cf_string(s: &str) -> CFTypeRef {
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(alloc: CFTypeRef, bytes: *const u8, len: CFIndex, encoding: u32, external: bool) -> CFTypeRef;
    }
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    unsafe { CFStringCreateWithBytes(kCFAllocatorDefault, s.as_ptr(), s.len() as CFIndex, K_CF_STRING_ENCODING_UTF8, false) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_curve_is_monotonic() {
        let mut last = -1.0;
        for q in 1..=100 {
            let v = avif_quality(q);
            assert!(v > last && v < 1.0, "q{q} → {v}");
            last = v;
        }
        assert!((avif_quality(80) - 0.66).abs() < 1e-9);
    }

    #[test]
    fn avif_round_trips_through_imageio() {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_fn(64, 48, |x, y| {
            image::Rgba([(x * 4) as u8, (y * 5) as u8, 128, if x < 32 { 255 } else { 128 }])
        }));
        let avif = encode_avif(&image, None, 80).unwrap();
        assert_eq!(crate::format::detect(&avif), crate::format::Format::Avif);
        assert!(encode_avif(&image, None, 100).is_ok(), "the top of the scale must still encode");
        let back = decode(&avif).unwrap();
        assert_eq!((back.image.width(), back.image.height()), (64, 48));
        assert!(back.image.color().has_alpha());
    }
}
