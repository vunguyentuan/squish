#ifndef SQUISH_FFI_H
#define SQUISH_FFI_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

// ---- Byte buffer owned by C, freed via squish_ffi_free ----
typedef struct {
    uint8_t *ptr;
    size_t len;
    int32_t status; // 0 = ok, <0 = error
} SquishBuf;

void squish_ffi_free(uint8_t *ptr);
void squish_ffi_c_free(void *ptr);

// ---- ImageIO (macOS HEIC/AVIF/TIFF decode + AVIF encode) ----
// Decodes into tightly packed RGBA8 (or RGB8 if has_alpha==0) with EXIF orientation baked in.
// Writes width, height, has_alpha (0/1), and optional ICC profile bytes (caller frees icc_ptr).
int32_t squish_imageio_decode(
    const uint8_t *data, size_t len,
    uint8_t **out_pixels, size_t *out_pixels_len,
    uint32_t *out_width, uint32_t *out_height, uint32_t *out_has_alpha,
    uint8_t **out_icc, size_t *out_icc_len
);

int32_t squish_imageio_encode_avif(
    const uint8_t *pixels, size_t pixels_len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    const uint8_t *icc, size_t icc_len,
    uint8_t quality,
    uint8_t **out_data, size_t *out_len
);

// ---- libwebp ----
int32_t squish_webp_encode_rgb(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    uint32_t lossless, float quality, int32_t method, int32_t pass,
    uint8_t **out_data, size_t *out_len
);

int32_t squish_webp_encode_yuv420(
    const uint8_t *y, size_t y_stride,
    const uint8_t *u, size_t u_stride,
    const uint8_t *v, size_t v_stride,
    const uint8_t *a, size_t a_stride, // NULL if opaque
    uint32_t width, uint32_t height,
    float quality, int32_t method, int32_t pass,
    uint8_t **out_data, size_t *out_len
);

// ---- libwebp animation encoder ----
typedef struct SquishWebpAnim SquishWebpAnim;

SquishWebpAnim *squish_webp_anim_new(
    uint32_t width, uint32_t height,
    uint32_t lossless, float quality, int32_t method, uint32_t minimize_size
);
int32_t squish_webp_anim_add(
    SquishWebpAnim *anim,
    const uint8_t *rgba, size_t rgba_len,
    int32_t timestamp_ms
);
int32_t squish_webp_anim_finish(
    SquishWebpAnim *anim, int32_t end_ms,
    uint8_t **out_data, size_t *out_len
);
void squish_webp_anim_free(SquishWebpAnim *anim);

// ---- mozjpeg ----
// Opaque handle holding quantized DCT coefficients (from either existing JPEG or RGB/gray encode).
typedef struct SquishJpegCoefs SquishJpegCoefs;

// Decode an existing JPEG to RGB8 (components=3) or Gray8 (components=1).
// Also optionally captures APPn/COM markers into a flat length-prefixed buffer:
//   repeated [u8 marker, u32_le len, len bytes]
// Returns 0 on success, -2 if CMYK/YCCK unsupported, -3 on decode error.
int32_t squish_jpeg_decode_pixels(
    const uint8_t *data, size_t len,
    uint8_t **out_pixels, size_t *out_pixels_len,
    uint32_t *out_width, uint32_t *out_height, uint32_t *out_components,
    uint8_t **out_markers, size_t *out_markers_len
);

// Read DCT coefficients from an existing JPEG (lossless transcode).
// Optionally captures APPn/COM markers in the same flat format.
SquishJpegCoefs *squish_jpeg_read_coefs(
    const uint8_t *data, size_t len, uint32_t save_markers,
    uint8_t **out_markers, size_t *out_markers_len
);

// Run mozjpeg's encoder (color conversion, DCT, GCD-parallel trellis quantization)
// and stop right before entropy coding so candidate progressive scans can be searched in parallel.
SquishJpegCoefs *squish_jpeg_quantize(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality, uint32_t full_chroma
);

// Metadata on a SquishJpegCoefs handle.
uint32_t squish_jpeg_coefs_components(const SquishJpegCoefs *coefs);
uint32_t squish_jpeg_coefs_is_ycbcr(const SquishJpegCoefs *coefs);
void squish_jpeg_coefs_free(SquishJpegCoefs *coefs);

// Encode a single progressive scan (unchecked script) for parallel scan search.
// `comp_indices` has length `comps_in_scan` (1..3).
// `markers` is flat [u8 marker, u32_le len, bytes...] or NULL with markers_len=0.
int32_t squish_jpeg_encode_scan(
    const SquishJpegCoefs *coefs,
    int32_t comps_in_scan, int32_t c0, int32_t c1, int32_t c2,
    int32_t ss, int32_t se, int32_t ah, int32_t al,
    const uint8_t *markers, size_t markers_len,
    uint8_t **out_data, size_t *out_len
);

// Fallback single-threaded mozjpeg transcode (for non-YCbCr RGB/CMYK JPEGs).
int32_t squish_jpeg_transcode_fallback(
    const uint8_t *data, size_t len,
    uint32_t keep_metadata, uint32_t keep_icc,
    const uint8_t *orientation_app1, size_t orientation_len,
    uint8_t **out_data, size_t *out_len
);

// Fallback single-threaded mozjpeg encode (non-YCbCr).
int32_t squish_jpeg_compress_fallback(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality,
    const uint8_t *markers, size_t markers_len,
    uint8_t **out_data, size_t *out_len
);

// Helper: copy from a C pointer into a caller-allocated buffer.
void squish_ffi_memcpy(uint8_t *dst, const uint8_t *src, size_t n);

// Token-based buffer helpers for safe (zero-Unsafe) Blood FFI.
size_t squish_tok_copy(uint64_t token, uint8_t *dst, size_t dst_len);
void squish_tok_free(uint64_t token);

int32_t squish_b_imageio_decode(
    const uint8_t *data, size_t len,
    uint64_t *out_px_tok, uint64_t *out_px_len,
    uint32_t *out_w, uint32_t *out_h, uint32_t *out_has_alpha,
    uint64_t *out_icc_tok, uint64_t *out_icc_len
);
int32_t squish_b_imageio_encode_avif(
    const uint8_t *pixels, size_t pixels_len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    const uint8_t *icc, size_t icc_len,
    uint8_t quality,
    uint64_t *out_tok, uint64_t *out_len
);
int32_t squish_b_webp_encode_rgb(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t has_alpha,
    uint32_t lossless, float quality, int32_t method, int32_t pass,
    uint64_t *out_tok, uint64_t *out_len
);
int32_t squish_b_webp_encode_yuv420(
    const uint8_t *y, size_t y_len, size_t y_stride,
    const uint8_t *u, size_t u_len, size_t u_stride,
    const uint8_t *v, size_t v_len, size_t v_stride,
    const uint8_t *a, size_t a_len, size_t a_stride,
    uint32_t width, uint32_t height,
    float quality, int32_t method, int32_t pass,
    uint64_t *out_tok, uint64_t *out_len
);
uint64_t squish_b_webp_anim_new(
    uint32_t width, uint32_t height,
    uint32_t lossless, float quality, int32_t method, uint32_t minimize_size
);
int32_t squish_b_webp_anim_add(
    uint64_t anim_tok, const uint8_t *rgba, size_t rgba_len, int32_t timestamp_ms
);
int32_t squish_b_webp_anim_finish(
    uint64_t anim_tok, int32_t end_ms,
    uint64_t *out_tok, uint64_t *out_len
);
void squish_b_webp_anim_free(uint64_t anim_tok);
int32_t squish_b_jpeg_decode_pixels(
    const uint8_t *data, size_t len,
    uint64_t *out_px_tok, uint64_t *out_px_len,
    uint32_t *out_w, uint32_t *out_h, uint32_t *out_comps,
    uint64_t *out_m_tok, uint64_t *out_m_len
);
uint64_t squish_b_jpeg_read_coefs(
    const uint8_t *data, size_t len, uint32_t save_markers,
    uint64_t *out_m_tok, uint64_t *out_m_len
);
uint64_t squish_b_jpeg_quantize(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality, uint32_t full_chroma
);
uint32_t squish_b_jpeg_coefs_components(uint64_t tok);
uint32_t squish_b_jpeg_coefs_is_ycbcr(uint64_t tok);
void squish_b_jpeg_coefs_free(uint64_t tok);
int32_t squish_b_jpeg_encode_scan(
    uint64_t coefs_tok,
    int32_t comps_in_scan, int32_t c0, int32_t c1, int32_t c2,
    int32_t ss, int32_t se, int32_t ah, int32_t al,
    const uint8_t *markers, size_t markers_len,
    uint64_t *out_tok, uint64_t *out_len
);
int32_t squish_b_jpeg_transcode_fallback(
    const uint8_t *data, size_t len,
    uint32_t keep_metadata, uint32_t keep_icc,
    const uint8_t *orientation_app1, size_t orientation_len,
    uint64_t *out_tok, uint64_t *out_len
);
int32_t squish_b_jpeg_compress_fallback(
    const uint8_t *pixels, size_t len,
    uint32_t width, uint32_t height, uint32_t components,
    uint8_t quality,
    const uint8_t *markers, size_t markers_len,
    uint64_t *out_tok, uint64_t *out_len
);

// Helper: atomic rename / write file (not needed since Blood has std.sys.Fs, kept minimal).
uint32_t squish_cpu_count(void);

// C-string allocation helpers for SquishResult.message.
uint64_t squish_b_cstr_dup(const uint8_t *bytes, size_t len);
void squish_b_cstr_free(uint64_t ptr);

#ifdef __cplusplus
}
#endif

#endif
