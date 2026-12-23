#include "squish_ffi.h"

#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <CoreFoundation/CoreFoundation.h>
#include <CoreGraphics/CoreGraphics.h>
#include <ImageIO/ImageIO.h>
#include <objc/runtime.h>
#include <dispatch/dispatch.h>

#include <jpeglib.h>
#include <webp/encode.h>
#include <webp/mux.h>

extern void *objc_autoreleasePoolPush(void);
extern void objc_autoreleasePoolPop(void *pool);

// Squish patches in vendored mozjpeg (core/vendor/mozjpeg-sys/vendor/).
extern jvirt_barray_ptr *jpeg_squish_quantize(j_compress_ptr cinfo);
extern void jpeg_squish_copy_compress_parameters(const j_compress_ptr srcinfo, j_compress_ptr dstinfo);
extern void jpeg_squish_unchecked_script(j_compress_ptr cinfo);

void squish_ffi_free(uint8_t *ptr) {
    if (ptr) free(ptr);
}

void squish_ffi_c_free(void *ptr) {
    if (ptr) free(ptr);
}

void squish_ffi_memcpy(uint8_t *dst, const uint8_t *src, size_t n) {
    if (n > 0 && dst && src) memcpy(dst, src, n);
}

uint32_t squish_cpu_count(void) {
    long n = sysconf(_SC_NPROCESSORS_ONLN);
    return n > 0 ? (uint32_t)n : 4;
}

// ============================================================================
// ImageIO (HEIC / AVIF / TIFF decode + AVIF encode)
// ============================================================================

static double avif_quality_curve(uint8_t quality) {
    static const double qpts[7] = { 0.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0 };
    static const double vpts[7] = { 0.0, 0.42, 0.48, 0.57, 0.66, 0.85, 0.99 };
    double q = (double)(quality < 1 ? 1 : (quality > 100 ? 100 : quality));
    for (int i = 0; i < 6; i++) {
        if (q <= qpts[i + 1]) {
            return vpts[i] + (q - qpts[i]) * (vpts[i + 1] - vpts[i]) / (qpts[i + 1] - qpts[i]);
        }
    }
    return 0.99;
}

static void unpremultiply_row(uint8_t *row, size_t width) {
    for (size_t x = 0; x < width; x++) {
        uint8_t *p = row + x * 4;
        uint32_t a = p[3];
        if (a != 0 && a != 255) {
            for (int c = 0; c < 3; c++) {
                uint32_t v = ((uint32_t)p[c] * 255u + a / 2u) / a;
                p[c] = (uint8_t)(v > 255u ? 255u : v);
            }
        }
    }
}

typedef struct {
    uint8_t *rgba;
    uint8_t *rgb;
    size_t width;
} ConvertCtx;

static void unpremultiply_apply(void *ctx, size_t y) {
    ConvertCtx *c = (ConvertCtx *)ctx;
    unpremultiply_row(c->rgba + y * c->width * 4, c->width);
}

static void strip_alpha_apply(void *ctx, size_t y) {
    ConvertCtx *c = (ConvertCtx *)ctx;
    const uint8_t *src = c->rgba + y * c->width * 4;
    uint8_t *dst = c->rgb + y * c->width * 3;
    for (size_t x = 0; x < c->width; x++) {
        dst[x * 3 + 0] = src[x * 4 + 0];
        dst[x * 3 + 1] = src[x * 4 + 1];
        dst[x * 3 + 2] = src[x * 4 + 2];
    }
}

int32_t squish_imageio_decode(
    const uint8_t *data, size_t len,
    uint8_t **out_pixels, size_t *out_pixels_len,
    uint32_t *out_width, uint32_t *out_height, uint32_t *out_has_alpha,
    uint8_t **out_icc, size_t *out_icc_len
) {
    *out_pixels = NULL; *out_pixels_len = 0;
    *out_width = 0; *out_height = 0; *out_has_alpha = 0;
    *out_icc = NULL; *out_icc_len = 0;
    if (!data || len == 0) return -3;

    void *pool = objc_autoreleasePoolPush();
    int32_t rc = -3;
    CFDataRef cf_data = NULL, icc_data = NULL;
    CGImageSourceRef source = NULL;
    CFDictionaryRef options = NULL;
    CGImageRef image = NULL;
    CGColorSpaceRef created_space = NULL;
    CGContextRef ctx = NULL;
    uint8_t *rgba = NULL;
    uint8_t *rgb = NULL;

    cf_data = CFDataCreate(kCFAllocatorDefault, data, (CFIndex)len);
    if (!cf_data) goto done;
    source = CGImageSourceCreateWithData(cf_data, NULL);
    if (!source) goto done;

    const void *keys[3] = {
        kCGImageSourceCreateThumbnailFromImageAlways,
        kCGImageSourceCreateThumbnailWithTransform,
        kCGImageSourceShouldCacheImmediately,
    };
    const void *vals[3] = { kCFBooleanTrue, kCFBooleanTrue, kCFBooleanTrue };
    options = CFDictionaryCreate(
        kCFAllocatorDefault, keys, vals, 3,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    if (!options) goto done;
    image = CGImageSourceCreateThumbnailAtIndex(source, 0, options);
    if (!image) goto done;

    size_t width = CGImageGetWidth(image);
    size_t height = CGImageGetHeight(image);
    if (width == 0 || height == 0) goto done;

    CGImageAlphaInfo ai = CGImageGetAlphaInfo(image);
    int has_alpha = !(ai == kCGImageAlphaNone || ai == kCGImageAlphaNoneSkipLast || ai == kCGImageAlphaNoneSkipFirst);

    CGColorSpaceRef own = CGImageGetColorSpace(image);
    CGColorSpaceRef space_ref = NULL;
    if (own && CGColorSpaceGetModel(own) == kCGColorSpaceModelRGB) {
        space_ref = own;
    } else {
        created_space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!created_space) goto done;
        space_ref = created_space;
    }

    icc_data = CGColorSpaceCopyICCData(space_ref);
    if (icc_data) {
        CFIndex icc_sz = CFDataGetLength(icc_data);
        if (icc_sz > 0) {
            uint8_t *icc_buf = (uint8_t *)malloc((size_t)icc_sz);
            if (icc_buf) {
                memcpy(icc_buf, CFDataGetBytePtr(icc_data), (size_t)icc_sz);
                *out_icc = icc_buf;
                *out_icc_len = (size_t)icc_sz;
            }
        }
    }

    size_t rgba_len = width * height * 4;
    rgba = (uint8_t *)calloc(rgba_len, 1);
    if (!rgba) goto done;

    uint32_t info = has_alpha ? kCGImageAlphaPremultipliedLast : kCGImageAlphaNoneSkipLast;
    ctx = CGBitmapContextCreate(rgba, width, height, 8, width * 4, space_ref, info);
    if (!ctx) goto done;
    CGContextSetBlendMode(ctx, kCGBlendModeCopy);
    CGContextDrawImage(ctx, CGRectMake(0.0, 0.0, (double)width, (double)height), image);
    CFRelease(ctx); ctx = NULL;

    ConvertCtx cctx = { .rgba = rgba, .rgb = NULL, .width = width };
    if (has_alpha) {
        dispatch_apply_f(height, DISPATCH_APPLY_AUTO, &cctx, unpremultiply_apply);
        *out_pixels = rgba;
        *out_pixels_len = rgba_len;
        rgba = NULL;
    } else {
        size_t rgb_len = width * height * 3;
        rgb = (uint8_t *)malloc(rgb_len);
        if (!rgb) goto done;
        cctx.rgb = rgb;
        dispatch_apply_f(height, DISPATCH_APPLY_AUTO, &cctx, strip_alpha_apply);
        *out_pixels = rgb;
        *out_pixels_len = rgb_len;
        rgb = NULL;
    }
    *out_width = (uint32_t)width;
    *out_height = (uint32_t)height;
    *out_has_alpha = has_alpha ? 1 : 0;
    rc = 0;

done:
    if (rc != 0 && *out_icc) { free(*out_icc); *out_icc = NULL; *out_icc_len = 0; }
    if (rgba) free(rgba);
    if (rgb) free(rgb);
    if (ctx) CFRelease(ctx);
    if (created_space) CFRelease(created_space);
    if (icc_data) CFRelease(icc_data);
    if (image) CFRelease(image);
    if (options) CFRelease(options);
    if (source) CFRelease(source);
    if (cf_data) CFRelease(cf_data);
    objc_autoreleasePoolPop(pool);
    return rc;
}

static void release_copied_pixels(void *info, const void *data, size_t size) {
    (void)data; (void)size;
    if (info) free(info);
}

int32_t squish_imageio_encode_avif(
    const uint8_t *pixels, size_t pixels_len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    const uint8_t *icc, size_t icc_len,
    uint8_t quality,
    uint8_t **out_data, size_t *out_len
) {
    *out_data = NULL; *out_len = 0;
    if (!pixels || width == 0 || height == 0) return -4;
    size_t components = has_alpha ? 4 : 3;
    size_t expected = (size_t)width * (size_t)height * components;
    if (pixels_len < expected) return -4;

    void *pool = objc_autoreleasePoolPush();
    int32_t rc = -4;
    CFDataRef icc_cf = NULL;
    CGColorSpaceRef space = NULL;
    CGDataProviderRef provider = NULL;
    CGImageRef cg_image = NULL;
    CFMutableDataRef out = NULL;
    CFStringRef uti = NULL;
    CGImageDestinationRef dest = NULL;
    CFNumberRef number = NULL;
    CFDictionaryRef props = NULL;

    if (icc && icc_len > 0) {
        icc_cf = CFDataCreate(kCFAllocatorDefault, icc, (CFIndex)icc_len);
        if (icc_cf) {
            CGColorSpaceRef s = CGColorSpaceCreateWithICCData(icc_cf);
            if (s && CGColorSpaceGetModel(s) == kCGColorSpaceModelRGB) {
                space = s;
            } else if (s) {
                CFRelease(s);
            }
        }
    }
    if (!space) space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (!space) goto done;

    uint8_t *copy = (uint8_t *)malloc(expected);
    if (!copy) goto done;
    memcpy(copy, pixels, expected);
    provider = CGDataProviderCreateWithData(copy, copy, expected, release_copied_pixels);
    if (!provider) { free(copy); goto done; }

    uint32_t alpha_info = has_alpha ? kCGImageAlphaLast : kCGImageAlphaNone;
    cg_image = CGImageCreate(
        width, height, 8, 8 * components, width * components,
        space, alpha_info, provider, NULL, false, kCGRenderingIntentDefault
    );
    if (!cg_image) goto done;

    out = CFDataCreateMutable(kCFAllocatorDefault, 0);
    if (!out) goto done;
    const char *avif_uti = "public.avif";
    uti = CFStringCreateWithBytes(kCFAllocatorDefault, (const UInt8 *)avif_uti, 11, kCFStringEncodingUTF8, false);
    if (!uti) goto done;
    dest = CGImageDestinationCreateWithData(out, uti, 1, NULL);
    if (!dest) goto done;

    double q = avif_quality_curve(quality);
    number = CFNumberCreate(kCFAllocatorDefault, kCFNumberDoubleType, &q);
    if (!number) goto done;
    const void *keys[1] = { kCGImageDestinationLossyCompressionQuality };
    const void *vals[1] = { number };
    props = CFDictionaryCreate(
        kCFAllocatorDefault, keys, vals, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    if (!props) goto done;

    CGImageDestinationAddImage(dest, cg_image, props);
    if (!CGImageDestinationFinalize(dest)) goto done;
    CFRelease(dest); dest = NULL;

    CFIndex out_sz = CFDataGetLength(out);
    if (out_sz <= 0) goto done;
    uint8_t *buf = (uint8_t *)malloc((size_t)out_sz);
    if (!buf) goto done;
    memcpy(buf, CFDataGetBytePtr(out), (size_t)out_sz);
    *out_data = buf;
    *out_len = (size_t)out_sz;
    rc = 0;

done:
    if (props) CFRelease(props);
    if (number) CFRelease(number);
    if (dest) CFRelease(dest);
    if (uti) CFRelease(uti);
    if (out) CFRelease(out);
    if (cg_image) CFRelease(cg_image);
    if (provider) CFRelease(provider);
    if (space) CFRelease(space);
    if (icc_cf) CFRelease(icc_cf);
    objc_autoreleasePoolPop(pool);
    return rc;
}

// ============================================================================
// libwebp
// ============================================================================

int32_t squish_webp_encode_rgb(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    uint32_t lossless, float quality, int32_t method, int32_t pass,
    uint8_t **out_data, size_t *out_len
) {
    *out_data = NULL; *out_len = 0;
    if (!pixels || width == 0 || height == 0) return -4;
    size_t step = has_alpha ? 4 : 3;
    if (len < (size_t)width * (size_t)height * step) return -4;

    WebPConfig config;
    if (!WebPConfigInit(&config)) return -4;
    config.method = method;
    config.thread_level = 1;
    if (lossless) {
        config.lossless = 1;
        config.quality = quality;
        config.exact = 0;
    } else {
        config.lossless = 0;
        config.quality = quality;
        config.use_sharp_yuv = 1;
        config.alpha_quality = 100;
        config.pass = pass;
    }
    if (!WebPValidateConfig(&config)) return -4;

    WebPPicture pic;
    if (!WebPPictureInit(&pic)) return -4;
    pic.width = (int)width;
    pic.height = (int)height;
    pic.use_argb = lossless ? 1 : 0;

    int imported = has_alpha
        ? WebPPictureImportRGBA(&pic, pixels, (int)(width * 4))
        : WebPPictureImportRGB(&pic, pixels, (int)(width * 3));
    if (!imported) { WebPPictureFree(&pic); return -4; }

    WebPMemoryWriter writer;
    WebPMemoryWriterInit(&writer);
    pic.writer = WebPMemoryWrite;
    pic.custom_ptr = &writer;

    int ok = WebPEncode(&config, &pic);
    WebPPictureFree(&pic);
    if (!ok) {
        WebPMemoryWriterClear(&writer);
        return -4;
    }
    *out_data = writer.mem;
    *out_len = writer.size;
    return 0;
}

int32_t squish_webp_encode_yuv420(
    const uint8_t *y, size_t y_stride,
    const uint8_t *u, size_t u_stride,
    const uint8_t *v, size_t v_stride,
    const uint8_t *a, size_t a_stride,
    uint32_t width, uint32_t height,
    float quality, int32_t method, int32_t pass,
    uint8_t **out_data, size_t *out_len
) {
    *out_data = NULL; *out_len = 0;
    if (!y || !u || !v || width == 0 || height == 0) return -4;

    WebPConfig config;
    if (!WebPConfigInit(&config)) return -4;
    config.method = method;
    config.thread_level = 1;
    config.lossless = 0;
    config.quality = quality;
    config.use_sharp_yuv = 1;
    config.alpha_quality = 100;
    config.pass = pass;
    if (!WebPValidateConfig(&config)) return -4;

    WebPPicture pic;
    if (!WebPPictureInit(&pic)) return -4;
    pic.use_argb = 0;
    pic.width = (int)width;
    pic.height = (int)height;
    pic.colorspace = a ? WEBP_YUV420A : WEBP_YUV420;
    if (!WebPPictureAlloc(&pic)) return -4;

    size_t w = width, h = height;
    size_t uv_w = (w + 1) / 2, uv_h = (h + 1) / 2;
    for (size_t r = 0; r < h; r++) {
        memcpy(pic.y + r * (size_t)pic.y_stride, y + r * y_stride, w);
    }
    for (size_t r = 0; r < uv_h; r++) {
        memcpy(pic.u + r * (size_t)pic.uv_stride, u + r * u_stride, uv_w);
        memcpy(pic.v + r * (size_t)pic.uv_stride, v + r * v_stride, uv_w);
    }
    if (a) {
        for (size_t r = 0; r < h; r++) {
            memcpy(pic.a + r * (size_t)pic.a_stride, a + r * a_stride, w);
        }
    }

    WebPMemoryWriter writer;
    WebPMemoryWriterInit(&writer);
    pic.writer = WebPMemoryWrite;
    pic.custom_ptr = &writer;

    int ok = WebPEncode(&config, &pic);
    WebPPictureFree(&pic);
    if (!ok) {
        WebPMemoryWriterClear(&writer);
        return -4;
    }
    *out_data = writer.mem;
    *out_len = writer.size;
    return 0;
}

// ============================================================================
// libwebp animation encoder
// ============================================================================

struct SquishWebpAnim {
    WebPAnimEncoder *raw;
    WebPConfig config;
    uint32_t width;
    uint32_t height;
};

SquishWebpAnim *squish_webp_anim_new(
    uint32_t width, uint32_t height,
    uint32_t lossless, float quality, int32_t method, uint32_t minimize_size
) {
    WebPAnimEncoderOptions options;
    if (!WebPAnimEncoderOptionsInit(&options)) return NULL;
    WebPConfig config;
    if (!WebPConfigInitInternal(&config, WEBP_PRESET_DEFAULT, quality, WEBP_ENCODER_ABI_VERSION)) return NULL;

    options.anim_params.loop_count = 0;
    options.allow_mixed = lossless ? 0 : 1;
    options.minimize_size = minimize_size ? 1 : 0;
    config.lossless = lossless ? 1 : 0;
    config.method = method;
    if (lossless) config.quality = 75.0f;
    config.thread_level = 1;

    WebPAnimEncoder *raw = WebPAnimEncoderNew((int)width, (int)height, &options);
    if (!raw) return NULL;

    SquishWebpAnim *a = (SquishWebpAnim *)malloc(sizeof(SquishWebpAnim));
    if (!a) { WebPAnimEncoderDelete(raw); return NULL; }
    a->raw = raw;
    a->config = config;
    a->width = width;
    a->height = height;
    return a;
}

int32_t squish_webp_anim_add(
    SquishWebpAnim *anim,
    const uint8_t *rgba, size_t rgba_len,
    int32_t timestamp_ms
) {
    if (!anim || !rgba || rgba_len < (size_t)anim->width * (size_t)anim->height * 4) return -4;
    WebPPicture pic;
    if (!WebPPictureInit(&pic)) return -4;
    pic.use_argb = 1;
    pic.width = (int)anim->width;
    pic.height = (int)anim->height;
    int ok = WebPPictureImportRGBA(&pic, rgba, (int)(anim->width * 4))
        && WebPAnimEncoderAdd(anim->raw, &pic, timestamp_ms, &anim->config);
    WebPPictureFree(&pic);
    return ok ? 0 : -4;
}

int32_t squish_webp_anim_finish(
    SquishWebpAnim *anim, int32_t end_ms,
    uint8_t **out_data, size_t *out_len
) {
    *out_data = NULL; *out_len = 0;
    if (!anim) return -4;
    WebPData data;
    WebPDataInit(&data);
    if (!WebPAnimEncoderAdd(anim->raw, NULL, end_ms, NULL)
        || !WebPAnimEncoderAssemble(anim->raw, &data)) {
        WebPDataClear(&data);
        return -4;
    }
    uint8_t *buf = (uint8_t *)malloc(data.size);
    if (!buf && data.size > 0) {
        WebPDataClear(&data);
        return -4;
    }
    if (data.size > 0) memcpy(buf, data.bytes, data.size);
    *out_data = buf;
    *out_len = data.size;
    WebPDataClear(&data);
    return 0;
}

void squish_webp_anim_free(SquishWebpAnim *anim) {
    if (!anim) return;
    if (anim->raw) WebPAnimEncoderDelete(anim->raw);
    free(anim);
}

// ============================================================================
// mozjpeg (with setjmp/longjmp error handling + parallel scan search hooks)
// ============================================================================

typedef struct {
    struct jpeg_error_mgr pub;
    jmp_buf env;
} JpegErrMgr;

static void jpeg_longjmp_exit(j_common_ptr cinfo) {
    JpegErrMgr *err = (JpegErrMgr *)cinfo->err;
    longjmp(err->env, 1);
}

static void jpeg_silent_emit(j_common_ptr cinfo, int msg_level) {
    (void)cinfo; (void)msg_level;
}

static void init_err(JpegErrMgr *err) {
    jpeg_std_error(&err->pub);
    err->pub.error_exit = jpeg_longjmp_exit;
    err->pub.emit_message = jpeg_silent_emit;
}

static uint8_t *serialize_markers(jpeg_saved_marker_ptr node, size_t *out_len) {
    size_t total = 0;
    for (jpeg_saved_marker_ptr m = node; m; m = m->next) {
        total += 5 + (size_t)m->data_length;
    }
    if (total == 0) { *out_len = 0; return NULL; }
    uint8_t *buf = (uint8_t *)malloc(total);
    if (!buf) { *out_len = 0; return NULL; }
    size_t off = 0;
    for (jpeg_saved_marker_ptr m = node; m; m = m->next) {
        buf[off++] = (uint8_t)m->marker;
        uint32_t dlen = m->data_length;
        buf[off++] = (uint8_t)(dlen & 0xFF);
        buf[off++] = (uint8_t)((dlen >> 8) & 0xFF);
        buf[off++] = (uint8_t)((dlen >> 16) & 0xFF);
        buf[off++] = (uint8_t)((dlen >> 24) & 0xFF);
        if (dlen > 0) {
            memcpy(buf + off, m->data, dlen);
            off += dlen;
        }
    }
    *out_len = off;
    return buf;
}

static void write_serialized_markers(j_compress_ptr dst, const uint8_t *markers, size_t len) {
    size_t off = 0;
    while (off + 5 <= len) {
        uint8_t marker = markers[off++];
        uint32_t dlen = (uint32_t)markers[off]
            | ((uint32_t)markers[off + 1] << 8)
            | ((uint32_t)markers[off + 2] << 16)
            | ((uint32_t)markers[off + 3] << 24);
        off += 4;
        if (off + dlen > len) break;
        jpeg_write_marker(dst, (int)marker, markers + off, dlen);
        off += dlen;
    }
}

static int keeps_marker(uint8_t marker, const uint8_t *data, size_t dlen, uint32_t keep_meta, uint32_t keep_icc) {
    if (marker == 0xE0 || marker == 0xEE) return 0; // JFIF / Adobe
    if (marker == 0xE2 && dlen >= 12 && memcmp(data, "ICC_PROFILE\0", 12) == 0) {
        return keep_icc != 0;
    }
    return keep_meta != 0;
}

int32_t squish_jpeg_decode_pixels(
    const uint8_t *data, size_t len,
    uint8_t **out_pixels, size_t *out_pixels_len,
    uint32_t *out_width, uint32_t *out_height, uint32_t *out_components,
    uint8_t **out_markers, size_t *out_markers_len
) {
    *out_pixels = NULL; *out_pixels_len = 0;
    *out_width = 0; *out_height = 0; *out_components = 0;
    *out_markers = NULL; *out_markers_len = 0;
    if (!data || len == 0) return -3;

    JpegErrMgr err;
    init_err(&err);
    struct jpeg_decompress_struct src;
    memset(&src, 0, sizeof(src));
    src.err = &err.pub;
    uint8_t *pixels = NULL;
    uint8_t *markers = NULL;
    volatile int32_t rc = -3;

    if (setjmp(err.env)) {
        jpeg_destroy_decompress(&src);
        if (pixels) free(pixels);
        if (markers) free(markers);
        return rc;
    }

    jpeg_create_decompress(&src);
    jpeg_mem_src(&src, (const unsigned char *)data, (unsigned long)len);
    for (int n = 1; n < 16; n++) jpeg_save_markers(&src, 0xE0 + n, 0xFFFF);
    jpeg_save_markers(&src, 0xFE, 0xFFFF);
    jpeg_read_header(&src, TRUE);

    if (src.jpeg_color_space == JCS_CMYK || src.jpeg_color_space == JCS_YCCK) {
        rc = -2; // CMYK JPEG is kept lossless
        jpeg_destroy_decompress(&src);
        return -2;
    }

    size_t mlen = 0;
    markers = serialize_markers(src.marker_list, &mlen);

    if (src.jpeg_color_space == JCS_GRAYSCALE) {
        src.out_color_space = JCS_GRAYSCALE;
    } else {
        src.out_color_space = JCS_RGB;
    }
    jpeg_start_decompress(&src);

    size_t w = src.output_width;
    size_t h = src.output_height;
    size_t comps = (size_t)src.output_components;
    size_t stride = w * comps;
    size_t total = stride * h;
    pixels = (uint8_t *)malloc(total);
    if (!pixels) {
        jpeg_destroy_decompress(&src);
        if (markers) free(markers);
        return -4;
    }
    while (src.output_scanline < src.output_height) {
        JSAMPROW row = pixels + (size_t)src.output_scanline * stride;
        jpeg_read_scanlines(&src, &row, 1);
    }
    jpeg_finish_decompress(&src);
    jpeg_destroy_decompress(&src);

    *out_pixels = pixels;
    *out_pixels_len = total;
    *out_width = (uint32_t)w;
    *out_height = (uint32_t)h;
    *out_components = (uint32_t)comps;
    *out_markers = markers;
    *out_markers_len = mlen;
    return 0;
}

struct SquishJpegCoefs {
    JpegErrMgr err;
    int is_quantized; // 0 = decoded, 1 = quantized
    struct jpeg_decompress_struct dec;
    struct jpeg_compress_struct enc;
    jpeg_scan_info script[4];
    unsigned char *out_buf;
    unsigned long out_len;
    jvirt_barray_ptr *arrays;
};

static void fill_scan(jpeg_scan_info *s, int comps, int c0, int c1, int c2, int ss, int se, int ah, int al) {
    memset(s, 0, sizeof(*s));
    s->comps_in_scan = comps;
    s->component_index[0] = c0;
    if (comps > 1) s->component_index[1] = c1;
    if (comps > 2) s->component_index[2] = c2;
    s->Ss = ss; s->Se = se; s->Ah = ah; s->Al = al;
}

SquishJpegCoefs *squish_jpeg_read_coefs(
    const uint8_t *data, size_t len, uint32_t save_markers,
    uint8_t **out_markers, size_t *out_markers_len
) {
    if (out_markers) *out_markers = NULL;
    if (out_markers_len) *out_markers_len = 0;
    if (!data || len == 0) return NULL;

    SquishJpegCoefs *c = (SquishJpegCoefs *)calloc(1, sizeof(SquishJpegCoefs));
    if (!c) return NULL;
    init_err(&c->err);
    c->is_quantized = 0;
    c->dec.err = &c->err.pub;

    if (setjmp(c->err.env)) {
        jpeg_destroy_decompress(&c->dec);
        free(c);
        return NULL;
    }

    jpeg_create_decompress(&c->dec);
    jpeg_mem_src(&c->dec, (const unsigned char *)data, (unsigned long)len);
    if (save_markers) {
        for (int n = 1; n < 16; n++) jpeg_save_markers(&c->dec, 0xE0 + n, 0xFFFF);
        jpeg_save_markers(&c->dec, 0xFE, 0xFFFF);
    }
    jpeg_read_header(&c->dec, TRUE);
    c->arrays = jpeg_read_coefficients(&c->dec);
    if (!c->arrays) {
        jpeg_destroy_decompress(&c->dec);
        free(c);
        return NULL;
    }
    if (save_markers && out_markers && out_markers_len) {
        *out_markers = serialize_markers(c->dec.marker_list, out_markers_len);
    }
    return c;
}

SquishJpegCoefs *squish_jpeg_quantize(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality, uint32_t full_chroma
) {
    if (!pixels || width == 0 || height == 0 || (components != 1 && components != 3)) return NULL;
    size_t stride = (size_t)width * (size_t)components;
    if (len < stride * (size_t)height) return NULL;

    SquishJpegCoefs *c = (SquishJpegCoefs *)calloc(1, sizeof(SquishJpegCoefs));
    if (!c) return NULL;
    init_err(&c->err);
    c->is_quantized = 1;
    c->enc.err = &c->err.pub;

    if (setjmp(c->err.env)) {
        jpeg_destroy_compress(&c->enc);
        if (c->out_buf) free(c->out_buf);
        free(c);
        return NULL;
    }

    jpeg_create_compress(&c->enc);
    c->enc.in_color_space = (components == 1) ? JCS_GRAYSCALE : JCS_RGB;
    c->enc.input_components = (int)components;
    c->enc.image_width = (JDIMENSION)width;
    c->enc.image_height = (JDIMENSION)height;
    jpeg_set_defaults(&c->enc);
    jpeg_c_set_int_param(&c->enc, JINT_DC_SCAN_OPT_MODE, 0);
    jpeg_set_defaults(&c->enc);
    int q = quality < 1 ? 1 : (quality > 100 ? 100 : quality);
    jpeg_set_quality(&c->enc, q, FALSE);
    jpeg_c_set_bool_param(&c->enc, JBOOLEAN_OPTIMIZE_SCANS, FALSE);
    c->enc.optimize_coding = TRUE;

    int num_scans;
    if (components == 3) {
        int sub = full_chroma ? 1 : 2;
        c->enc.comp_info[0].h_samp_factor = sub;
        c->enc.comp_info[0].v_samp_factor = sub;
        c->enc.comp_info[1].h_samp_factor = 1;
        c->enc.comp_info[1].v_samp_factor = 1;
        c->enc.comp_info[2].h_samp_factor = 1;
        c->enc.comp_info[2].v_samp_factor = 1;
        fill_scan(&c->script[0], 3, 0, 1, 2, 0, 0, 0, 0);
        fill_scan(&c->script[1], 1, 0, 0, 0, 1, 63, 0, 0);
        fill_scan(&c->script[2], 1, 1, 0, 0, 1, 63, 0, 0);
        fill_scan(&c->script[3], 1, 2, 0, 0, 1, 63, 0, 0);
        num_scans = 4;
    } else {
        fill_scan(&c->script[0], 1, 0, 0, 0, 0, 0, 0, 0);
        fill_scan(&c->script[1], 1, 0, 0, 0, 1, 63, 0, 0);
        num_scans = 2;
    }
    c->enc.scan_info = c->script;
    c->enc.num_scans = num_scans;

    jpeg_mem_dest(&c->enc, &c->out_buf, &c->out_len);
    jpeg_start_compress(&c->enc, TRUE);

    JSAMPROW *rows = (JSAMPROW *)malloc(sizeof(JSAMPROW) * height);
    if (!rows) {
        jpeg_destroy_compress(&c->enc);
        if (c->out_buf) free(c->out_buf);
        free(c);
        return NULL;
    }
    for (uint32_t y = 0; y < height; y++) {
        rows[y] = (JSAMPROW)(pixels + (size_t)y * stride);
    }
    JDIMENSION done = 0;
    while (done < height) {
        JDIMENSION n = jpeg_write_scanlines(&c->enc, rows + done, height - done);
        if (n == 0) { free(rows); longjmp(c->err.env, 1); }
        done += n;
    }
    free(rows);

    c->arrays = jpeg_squish_quantize(&c->enc);
    if (!c->arrays) {
        jpeg_destroy_compress(&c->enc);
        if (c->out_buf) free(c->out_buf);
        free(c);
        return NULL;
    }
    return c;
}

uint32_t squish_jpeg_coefs_components(const SquishJpegCoefs *c) {
    if (!c) return 0;
    return c->is_quantized ? (uint32_t)c->enc.num_components : (uint32_t)c->dec.num_components;
}

uint32_t squish_jpeg_coefs_is_ycbcr(const SquishJpegCoefs *c) {
    if (!c) return 0;
    J_COLOR_SPACE cs = c->is_quantized ? c->enc.jpeg_color_space : c->dec.jpeg_color_space;
    return cs == JCS_YCbCr ? 1 : 0;
}

void squish_jpeg_coefs_free(SquishJpegCoefs *c) {
    if (!c) return;
    if (c->is_quantized) {
        jpeg_destroy_compress(&c->enc);
        if (c->out_buf) free(c->out_buf);
    } else {
        jpeg_destroy_decompress(&c->dec);
    }
    free(c);
}

int32_t squish_jpeg_encode_scan(
    const SquishJpegCoefs *coefs,
    int32_t comps_in_scan, int32_t c0, int32_t c1, int32_t c2,
    int32_t ss, int32_t se, int32_t ah, int32_t al,
    const uint8_t *markers, size_t markers_len,
    uint8_t **out_data, size_t *out_len
) {
    *out_data = NULL; *out_len = 0;
    if (!coefs) return -4;

    JpegErrMgr err;
    init_err(&err);
    struct jpeg_compress_struct dst;
    memset(&dst, 0, sizeof(dst));
    dst.err = &err.pub;
    unsigned char *out_buf = NULL;
    unsigned long out_sz = 0;

    if (setjmp(err.env)) {
        jpeg_destroy_compress(&dst);
        if (out_buf) free(out_buf);
        return -4;
    }

    jpeg_scan_info scan;
    fill_scan(&scan, comps_in_scan, c0, c1, c2, ss, se, ah, al);

    jpeg_create_compress(&dst);
    jpeg_squish_unchecked_script(&dst);
    if (coefs->is_quantized) {
        jpeg_squish_copy_compress_parameters((const j_compress_ptr)&coefs->enc, &dst);
    } else {
        jpeg_copy_critical_parameters((j_decompress_ptr)&coefs->dec, &dst);
    }
    dst.optimize_coding = TRUE;
    jpeg_c_set_bool_param(&dst, JBOOLEAN_OPTIMIZE_SCANS, FALSE);
    dst.scan_info = &scan;
    dst.num_scans = 1;
    jpeg_mem_dest(&dst, &out_buf, &out_sz);
    jpeg_write_coefficients(&dst, coefs->arrays);
    if (markers && markers_len > 0) write_serialized_markers(&dst, markers, markers_len);
    jpeg_finish_compress(&dst);
    jpeg_destroy_compress(&dst);

    if (!out_buf || out_sz == 0) return -4;
    *out_data = out_buf;
    *out_len = (size_t)out_sz;
    return 0;
}

int32_t squish_jpeg_transcode_fallback(
    const uint8_t *data, size_t len,
    uint32_t keep_metadata, uint32_t keep_icc,
    const uint8_t *orientation_app1, size_t orientation_len,
    uint8_t **out_data, size_t *out_len
) {
    *out_data = NULL; *out_len = 0;
    if (!data || len == 0) return -3;

    JpegErrMgr err;
    init_err(&err);
    struct jpeg_decompress_struct src;
    struct jpeg_compress_struct dst;
    memset(&src, 0, sizeof(src));
    memset(&dst, 0, sizeof(dst));
    src.err = &err.pub;
    dst.err = &err.pub;
    unsigned char *out_buf = NULL;
    unsigned long out_sz = 0;

    if (setjmp(err.env)) {
        jpeg_destroy_compress(&dst);
        jpeg_destroy_decompress(&src);
        if (out_buf) free(out_buf);
        return -4;
    }

    jpeg_create_decompress(&src);
    jpeg_mem_src(&src, (const unsigned char *)data, (unsigned long)len);
    for (int n = 1; n < 16; n++) jpeg_save_markers(&src, 0xE0 + n, 0xFFFF);
    jpeg_save_markers(&src, 0xFE, 0xFFFF);
    jpeg_read_header(&src, TRUE);
    jvirt_barray_ptr *coefs = jpeg_read_coefficients(&src);

    jpeg_create_compress(&dst);
    jpeg_copy_critical_parameters(&src, &dst);
    dst.optimize_coding = TRUE;
    jpeg_c_set_bool_param(&dst, JBOOLEAN_OPTIMIZE_SCANS, TRUE);
    jpeg_simple_progression(&dst);
    jpeg_mem_dest(&dst, &out_buf, &out_sz);
    jpeg_write_coefficients(&dst, coefs);

    for (jpeg_saved_marker_ptr m = src.marker_list; m; m = m->next) {
        if (keeps_marker((uint8_t)m->marker, m->data, m->data_length, keep_metadata, keep_icc)) {
            jpeg_write_marker(&dst, m->marker, m->data, m->data_length);
        }
    }
    if (orientation_app1 && orientation_len > 0) {
        jpeg_write_marker(&dst, 0xE1, orientation_app1, (unsigned int)orientation_len);
    }

    jpeg_finish_compress(&dst);
    jpeg_finish_decompress(&src);
    jpeg_destroy_compress(&dst);
    jpeg_destroy_decompress(&src);

    if (!out_buf || out_sz == 0) return -4;
    *out_data = out_buf;
    *out_len = (size_t)out_sz;
    return 0;
}

int32_t squish_jpeg_compress_fallback(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality,
    const uint8_t *markers, size_t markers_len,
    uint8_t **out_data, size_t *out_len
) {
    *out_data = NULL; *out_len = 0;
    if (!pixels || width == 0 || height == 0 || (components != 1 && components != 3)) return -4;
    size_t stride = (size_t)width * (size_t)components;
    if (len < stride * (size_t)height) return -4;

    JpegErrMgr err;
    init_err(&err);
    struct jpeg_compress_struct dst;
    memset(&dst, 0, sizeof(dst));
    dst.err = &err.pub;
    unsigned char *out_buf = NULL;
    unsigned long out_sz = 0;

    if (setjmp(err.env)) {
        jpeg_destroy_compress(&dst);
        if (out_buf) free(out_buf);
        return -4;
    }

    jpeg_create_compress(&dst);
    dst.image_width = width;
    dst.image_height = height;
    dst.input_components = (int)components;
    dst.in_color_space = (components == 1) ? JCS_GRAYSCALE : JCS_RGB;
    jpeg_set_defaults(&dst);
    jpeg_c_set_int_param(&dst, JINT_DC_SCAN_OPT_MODE, 0);
    jpeg_set_defaults(&dst);
    int q = quality < 1 ? 1 : (quality > 100 ? 100 : quality);
    jpeg_set_quality(&dst, q, FALSE);
    jpeg_c_set_bool_param(&dst, JBOOLEAN_OPTIMIZE_SCANS, TRUE);
    jpeg_simple_progression(&dst);
    dst.optimize_coding = TRUE;
    if (components == 3) {
        int sub = (q >= 90) ? 1 : 2;
        dst.comp_info[0].h_samp_factor = sub;
        dst.comp_info[0].v_samp_factor = sub;
        dst.comp_info[1].h_samp_factor = 1;
        dst.comp_info[1].v_samp_factor = 1;
        dst.comp_info[2].h_samp_factor = 1;
        dst.comp_info[2].v_samp_factor = 1;
    }
    jpeg_mem_dest(&dst, &out_buf, &out_sz);
    jpeg_start_compress(&dst, TRUE);
    if (markers && markers_len > 0) write_serialized_markers(&dst, markers, markers_len);
    for (uint32_t y = 0; y < height; y++) {
        JSAMPROW row = (JSAMPROW)(pixels + (size_t)y * stride);
        jpeg_write_scanlines(&dst, &row, 1);
    }
    jpeg_finish_compress(&dst);
    jpeg_destroy_compress(&dst);

    if (!out_buf || out_sz == 0) return -4;
    *out_data = out_buf;
    *out_len = (size_t)out_sz;
    return 0;
}

// ============================================================================
// Token-based wrappers for safe (zero-Unsafe) Blood FFI
// ============================================================================

size_t squish_tok_copy(uint64_t token, uint8_t *dst, size_t dst_len) {
    if (!token || !dst || dst_len == 0) return 0;
    memcpy(dst, (const void *)(uintptr_t)token, dst_len);
    return dst_len;
}

void squish_tok_free(uint64_t token) {
    if (token) free((void *)(uintptr_t)token);
}

int32_t squish_b_imageio_decode(
    const uint8_t *data, size_t len,
    uint64_t *out_px_tok, uint64_t *out_px_len,
    uint32_t *out_w, uint32_t *out_h, uint32_t *out_has_alpha,
    uint64_t *out_icc_tok, uint64_t *out_icc_len
) {
    uint8_t *px = NULL, *icc = NULL;
    size_t px_len = 0, icc_len = 0;
    int32_t rc = squish_imageio_decode(data, len, &px, &px_len, out_w, out_h, out_has_alpha, &icc, &icc_len);
    *out_px_tok = (uint64_t)(uintptr_t)px;
    *out_px_len = (uint64_t)px_len;
    *out_icc_tok = (uint64_t)(uintptr_t)icc;
    *out_icc_len = (uint64_t)icc_len;
    return rc;
}

int32_t squish_b_imageio_encode_avif(
    const uint8_t *pixels, size_t pixels_len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    const uint8_t *icc, size_t icc_len,
    uint8_t quality,
    uint64_t *out_tok, uint64_t *out_len
) {
    uint8_t *buf = NULL;
    size_t blen = 0;
    int32_t rc = squish_imageio_encode_avif(
        pixels, pixels_len, width, height, has_alpha,
        icc_len > 0 ? icc : NULL, icc_len, quality, &buf, &blen
    );
    *out_tok = (uint64_t)(uintptr_t)buf;
    *out_len = (uint64_t)blen;
    return rc;
}

int32_t squish_b_webp_encode_rgb(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    uint32_t lossless, float quality, int32_t method, int32_t pass,
    uint64_t *out_tok, uint64_t *out_len
) {
    uint8_t *buf = NULL;
    size_t blen = 0;
    int32_t rc = squish_webp_encode_rgb(pixels, len, width, height, has_alpha, lossless, quality, method, pass, &buf, &blen);
    *out_tok = (uint64_t)(uintptr_t)buf;
    *out_len = (uint64_t)blen;
    return rc;
}

int32_t squish_b_webp_encode_yuv420(
    const uint8_t *y, size_t y_len, size_t y_stride,
    const uint8_t *u, size_t u_len, size_t u_stride,
    const uint8_t *v, size_t v_len, size_t v_stride,
    const uint8_t *a, size_t a_len, size_t a_stride,
    uint32_t width, uint32_t height,
    float quality, int32_t method, int32_t pass,
    uint64_t *out_tok, uint64_t *out_len
) {
    (void)y_len; (void)u_len; (void)v_len;
    uint8_t *buf = NULL;
    size_t blen = 0;
    int32_t rc = squish_webp_encode_yuv420(
        y, y_stride, u, u_stride, v, v_stride,
        a_len > 0 ? a : NULL, a_stride,
        width, height, quality, method, pass, &buf, &blen
    );
    *out_tok = (uint64_t)(uintptr_t)buf;
    *out_len = (uint64_t)blen;
    return rc;
}

uint64_t squish_b_webp_anim_new(
    uint32_t width, uint32_t height,
    uint32_t lossless, float quality, int32_t method, uint32_t minimize_size
) {
    return (uint64_t)(uintptr_t)squish_webp_anim_new(width, height, lossless, quality, method, minimize_size);
}

int32_t squish_b_webp_anim_add(
    uint64_t anim_tok, const uint8_t *rgba, size_t rgba_len, int32_t timestamp_ms
) {
    return squish_webp_anim_add((SquishWebpAnim *)(uintptr_t)anim_tok, rgba, rgba_len, timestamp_ms);
}

int32_t squish_b_webp_anim_finish(
    uint64_t anim_tok, int32_t end_ms,
    uint64_t *out_tok, uint64_t *out_len
) {
    uint8_t *buf = NULL;
    size_t blen = 0;
    int32_t rc = squish_webp_anim_finish((SquishWebpAnim *)(uintptr_t)anim_tok, end_ms, &buf, &blen);
    *out_tok = (uint64_t)(uintptr_t)buf;
    *out_len = (uint64_t)blen;
    return rc;
}

void squish_b_webp_anim_free(uint64_t anim_tok) {
    squish_webp_anim_free((SquishWebpAnim *)(uintptr_t)anim_tok);
}

int32_t squish_b_jpeg_decode_pixels(
    const uint8_t *data, size_t len,
    uint64_t *out_px_tok, uint64_t *out_px_len,
    uint32_t *out_w, uint32_t *out_h, uint32_t *out_comps,
    uint64_t *out_m_tok, uint64_t *out_m_len
) {
    uint8_t *px = NULL, *m = NULL;
    size_t px_len = 0, m_len = 0;
    int32_t rc = squish_jpeg_decode_pixels(data, len, &px, &px_len, out_w, out_h, out_comps, &m, &m_len);
    *out_px_tok = (uint64_t)(uintptr_t)px;
    *out_px_len = (uint64_t)px_len;
    *out_m_tok = (uint64_t)(uintptr_t)m;
    *out_m_len = (uint64_t)m_len;
    return rc;
}

uint64_t squish_b_jpeg_read_coefs(
    const uint8_t *data, size_t len, uint32_t save_markers,
    uint64_t *out_m_tok, uint64_t *out_m_len
) {
    uint8_t *m = NULL;
    size_t m_len = 0;
    SquishJpegCoefs *c = squish_jpeg_read_coefs(data, len, save_markers, &m, &m_len);
    *out_m_tok = (uint64_t)(uintptr_t)m;
    *out_m_len = (uint64_t)m_len;
    return (uint64_t)(uintptr_t)c;
}

uint64_t squish_b_jpeg_quantize(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality, uint32_t full_chroma
) {
    return (uint64_t)(uintptr_t)squish_jpeg_quantize(pixels, len, width, height, components, quality, full_chroma);
}

uint32_t squish_b_jpeg_coefs_components(uint64_t tok) {
    return squish_jpeg_coefs_components((const SquishJpegCoefs *)(uintptr_t)tok);
}

uint32_t squish_b_jpeg_coefs_is_ycbcr(uint64_t tok) {
    return squish_jpeg_coefs_is_ycbcr((const SquishJpegCoefs *)(uintptr_t)tok);
}

void squish_b_jpeg_coefs_free(uint64_t tok) {
    squish_jpeg_coefs_free((SquishJpegCoefs *)(uintptr_t)tok);
}

int32_t squish_b_jpeg_encode_scan(
    uint64_t coefs_tok,
    int32_t comps_in_scan, int32_t c0, int32_t c1, int32_t c2,
    int32_t ss, int32_t se, int32_t ah, int32_t al,
    const uint8_t *markers, size_t markers_len,
    uint64_t *out_tok, uint64_t *out_len
) {
    uint8_t *buf = NULL;
    size_t blen = 0;
    int32_t rc = squish_jpeg_encode_scan(
        (const SquishJpegCoefs *)(uintptr_t)coefs_tok,
        comps_in_scan, c0, c1, c2, ss, se, ah, al,
        markers_len > 0 ? markers : NULL, markers_len, &buf, &blen
    );
    *out_tok = (uint64_t)(uintptr_t)buf;
    *out_len = (uint64_t)blen;
    return rc;
}

int32_t squish_b_jpeg_transcode_fallback(
    const uint8_t *data, size_t len,
    uint32_t keep_metadata, uint32_t keep_icc,
    const uint8_t *orientation_app1, size_t orientation_len,
    uint64_t *out_tok, uint64_t *out_len
) {
    uint8_t *buf = NULL;
    size_t blen = 0;
    int32_t rc = squish_jpeg_transcode_fallback(
        data, len, keep_metadata, keep_icc,
        orientation_len > 0 ? orientation_app1 : NULL, orientation_len, &buf, &blen
    );
    *out_tok = (uint64_t)(uintptr_t)buf;
    *out_len = (uint64_t)blen;
    return rc;
}

int32_t squish_b_jpeg_compress_fallback(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality,
    const uint8_t *markers, size_t markers_len,
    uint64_t *out_tok, uint64_t *out_len
) {
    uint8_t *buf = NULL;
    size_t blen = 0;
    int32_t rc = squish_jpeg_compress_fallback(
        pixels, len, width, height, components, quality,
        markers_len > 0 ? markers : NULL, markers_len, &buf, &blen
    );
    *out_tok = (uint64_t)(uintptr_t)buf;
    *out_len = (uint64_t)blen;
    return rc;
}

// ============================================================================
// C-string ownership helpers for SquishResult.message + CLI trampoline
// ============================================================================

uint64_t squish_b_cstr_dup(const uint8_t *bytes, size_t len) {
    if (len == 0 || !bytes) return 0;
    char *s = (char *)malloc(len + 1);
    if (!s) return 0;
    for (size_t i = 0; i < len; i++) {
        s[i] = bytes[i] == 0 ? ' ' : (char)bytes[i];
    }
    s[len] = '\0';
    return (uint64_t)(uintptr_t)s;
}

void squish_b_cstr_free(uint64_t ptr) {
    if (ptr) free((void *)(uintptr_t)ptr);
}
