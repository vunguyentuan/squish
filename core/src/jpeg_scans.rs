//! mozjpeg's progressive scan search, run on every core, with the same output byte for byte.
//!
//! With `optimize_scans`, mozjpeg encodes 64 candidate scans one after another (each with its
//! own optimal Huffman tables), keeps the cheapest combination and concatenates those scans'
//! bytes. That was half of a JPEG encode, on one thread. A scan is entropy-coded from the DCT
//! coefficients alone, so here every candidate is encoded by its own libjpeg transcode, all in
//! parallel. There are two rounds per channel: the frequency-split candidates need the
//! successive-approximation level the first round picks. The choice follows mozjpeg's own
//! rules (`select_scans` in jcmaster.c) and the winning scans are spliced together.
//!
//! The coefficients come from a JPEG (`Coefficients::read`), or from mozjpeg's encoder stopped
//! right after trellis quantization (`quantize`).

use std::ffi::c_ulong;
use std::marker::PhantomData;
use std::mem;
use std::os::raw::{c_int, c_uint};
use std::ptr;

use mozjpeg_sys as ffi;
use rayon::prelude::*;

use crate::engine::EngineError;
use crate::jpeg::{guarded, silence_message, unwind_error_exit};

unsafe extern "C-unwind" {
    // Squish additions to the vendored mozjpeg (vendor/mozjpeg-sys/SQUISH.md).
    fn jpeg_squish_quantize(cinfo: &mut ffi::jpeg_compress_struct) -> *mut *mut ffi::jvirt_barray_control;
    fn jpeg_squish_copy_compress_parameters(src: &ffi::jpeg_compress_struct, dst: &mut ffi::jpeg_compress_struct);
    fn jpeg_squish_unchecked_script(cinfo: &mut ffi::jpeg_compress_struct);
}

/// Where the coefficients come from.
enum Source {
    /// An existing JPEG, read with `jpeg_read_coefficients`.
    Decoded(Box<ffi::jpeg_decompress_struct>),
    /// mozjpeg's encoder, stopped once trellis quantization is done.
    Quantized {
        cinfo: Box<ffi::jpeg_compress_struct>,
        _script: Vec<ffi::jpeg_scan_info>,
        out_buf: Box<*mut u8>,
        out_len: Box<c_ulong>,
    },
}

/// The DCT coefficients of an image, made once and read concurrently by every candidate encode.
pub struct Coefficients<'a> {
    err: Box<ffi::jpeg_error_mgr>,
    source: Source,
    arrays: *mut *mut ffi::jvirt_barray_control,
    created: bool,
    _data: PhantomData<&'a [u8]>,
}

// The coefficient arrays live in memory (jmemnobs) and are complete, so `access_virt_barray`
// with `writable = FALSE` reads them without changing any state: concurrent transcodes can
// share them. The source struct is only read too.
unsafe impl Sync for Coefficients<'_> {}

impl Drop for Coefficients<'_> {
    fn drop(&mut self) {
        unsafe {
            match &mut self.source {
                Source::Decoded(src) => {
                    if self.created {
                        ffi::jpeg_destroy_decompress(&mut **src);
                    }
                }
                Source::Quantized { cinfo, out_buf, .. } => {
                    if self.created {
                        ffi::jpeg_destroy_compress(&mut **cinfo);
                    }
                    // Only the file header was written, so the buffer was never reallocated.
                    if !out_buf.is_null() {
                        libc::free((**out_buf).cast());
                    }
                }
            }
        }
    }
}

fn error_mgr() -> Box<ffi::jpeg_error_mgr> {
    unsafe {
        let mut err: Box<ffi::jpeg_error_mgr> = Box::new(mem::zeroed());
        ffi::jpeg_std_error(&mut err);
        err.error_exit = Some(unwind_error_exit);
        err.emit_message = Some(silence_message);
        err
    }
}

impl<'a> Coefficients<'a> {
    /// Reads the coefficients (and, with `save_markers`, the APPn/COM markers) of `data`.
    pub fn read(data: &'a [u8], save_markers: bool) -> Result<Self, EngineError> {
        guarded(|| unsafe {
            let mut c = Coefficients {
                err: error_mgr(),
                source: Source::Decoded(Box::new(mem::zeroed())),
                arrays: ptr::null_mut(),
                created: false,
                _data: PhantomData,
            };
            let Source::Decoded(src) = &mut c.source else { unreachable!() };
            src.common.err = &mut *c.err;
            ffi::jpeg_create_decompress(&mut **src);
            c.created = true;
            ffi::jpeg_mem_src(src, data.as_ptr(), data.len() as c_ulong);
            if save_markers {
                for n in 1..16 {
                    ffi::jpeg_save_markers(src, 0xE0 + n, 0xFFFF);
                }
                ffi::jpeg_save_markers(src, 0xFE, 0xFFFF);
            }
            ffi::jpeg_read_header(src, 1);
            c.arrays = ffi::jpeg_read_coefficients(src);
            if c.arrays.is_null() {
                return Err(EngineError::Decode("libjpeg: no coefficients".into()));
            }
            Ok(c)
        })
    }

    /// The saved APPn/COM markers, in file order.
    pub fn markers(&self) -> Vec<(u8, &[u8])> {
        let mut saved = Vec::new();
        if let Source::Decoded(src) = &self.source {
            let mut node = src.marker_list;
            while !node.is_null() {
                let m = unsafe { &*node };
                saved.push((m.marker, unsafe { std::slice::from_raw_parts(m.data, m.data_length as usize) }));
                node = m.next;
            }
        }
        saved
    }

    fn components(&self) -> usize {
        match &self.source {
            Source::Decoded(src) => src.num_components as usize,
            Source::Quantized { cinfo, .. } => cinfo.num_components as usize,
        }
    }

    fn is_ycbcr(&self) -> bool {
        let space = match &self.source {
            Source::Decoded(src) => src.jpeg_color_space,
            Source::Quantized { cinfo, .. } => cinfo.jpeg_color_space,
        };
        space == ffi::J_COLOR_SPACE::JCS_YCbCr
    }
}

/// Runs mozjpeg's encoder (colour conversion, DCT, trellis quantization) as `compress` in
/// jpeg.rs configures it, and stops where it would start writing scans. The scan script
/// doesn't reach the quantizer, so these are the coefficients mozjpeg's own scan search encodes.
pub fn quantize(
    pixels: &[u8],
    width: usize,
    height: usize,
    color_space: ffi::J_COLOR_SPACE,
    quality: u8,
    full_chroma: bool,
) -> Result<Coefficients<'static>, EngineError> {
    let components = if color_space == ffi::J_COLOR_SPACE::JCS_GRAYSCALE { 1 } else { 3 };
    if width == 0 || height == 0 || pixels.len() != width * height * components {
        return Err(EngineError::Encode("mozjpeg: bad image size".into()));
    }
    guarded(|| unsafe {
        let mut q = Coefficients {
            err: error_mgr(),
            source: Source::Quantized {
                cinfo: Box::new(mem::zeroed()),
                _script: if components == 3 {
                    vec![scan(&[0, 1, 2], 0, 0, 0, 0), scan(&[0], 1, 63, 0, 0), scan(&[1], 1, 63, 0, 0), scan(&[2], 1, 63, 0, 0)]
                } else {
                    vec![scan(&[0], 0, 0, 0, 0), scan(&[0], 1, 63, 0, 0)]
                },
                out_buf: Box::new(ptr::null_mut()),
                out_len: Box::new(0),
            },
            arrays: ptr::null_mut(),
            created: false,
            _data: PhantomData,
        };
        let Source::Quantized { cinfo: c, _script: script, out_buf, out_len } = &mut q.source else { unreachable!() };
        c.common.err = &mut *q.err;
        ffi::jpeg_create_compress(&mut **c);
        q.created = true;
        c.in_color_space = color_space;
        c.input_components = components as c_int;
        c.image_width = width as ffi::JDIMENSION;
        c.image_height = height as ffi::JDIMENSION;
        ffi::jpeg_set_defaults(c);
        ffi::jpeg_c_set_int_param(c, ffi::J_INT_PARAM::JINT_DC_SCAN_OPT_MODE, 0);
        ffi::jpeg_set_defaults(c);
        ffi::jpeg_set_quality(c, c_int::from(quality.clamp(1, 100)), 0);
        ffi::jpeg_c_set_bool_param(c, ffi::J_BOOLEAN_PARAM::JBOOLEAN_OPTIMIZE_SCANS, 0);
        c.optimize_coding = 1;
        if components == 3 {
            let sub = if full_chroma { 1 } else { 2 };
            let comps = std::slice::from_raw_parts_mut(c.comp_info, 3);
            comps[0].h_samp_factor = sub;
            comps[0].v_samp_factor = sub;
            for comp in &mut comps[1..] {
                comp.h_samp_factor = 1;
                comp.v_samp_factor = 1;
            }
        }
        c.scan_info = script.as_ptr();
        c.num_scans = script.len() as c_int;
        ffi::jpeg_mem_dest(c, &mut **out_buf, &mut **out_len);
        ffi::jpeg_start_compress(c, 1);
        let stride = width * components;
        let rows: Vec<*const u8> = pixels.chunks_exact(stride).map(<[u8]>::as_ptr).collect();
        let mut done = 0;
        while done < rows.len() {
            let n = ffi::jpeg_write_scanlines(c, rows[done..].as_ptr(), (rows.len() - done) as ffi::JDIMENSION);
            if n == 0 {
                return Err(EngineError::Encode("mozjpeg: short write".into()));
            }
            done += n as usize;
        }
        q.arrays = jpeg_squish_quantize(c);
        if q.arrays.is_null() {
            return Err(EngineError::Encode("mozjpeg: no coefficients".into()));
        }
        Ok(q)
    })
}

/// Owns one candidate encode's libjpeg state.
struct Encoder {
    err: Box<ffi::jpeg_error_mgr>,
    dst: Box<ffi::jpeg_compress_struct>,
    out_buf: *mut u8,
    out_len: c_ulong,
    created: bool,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if self.created {
                ffi::jpeg_destroy_compress(&mut *self.dst);
            }
            if !self.out_buf.is_null() {
                libc::free(self.out_buf.cast());
            }
        }
    }
}

/// One scan: components, spectral band and successive-approximation bits.
fn scan(components: &[c_int], ss: c_int, se: c_int, ah: c_int, al: c_int) -> ffi::jpeg_scan_info {
    let mut s = ffi::jpeg_scan_info::default();
    s.comps_in_scan = components.len() as c_int;
    s.component_index[..components.len()].copy_from_slice(components);
    s.Ss = ss;
    s.Se = se;
    s.Ah = ah;
    s.Al = al;
    s
}

/// Encodes `scans` as a progressive JPEG with per-scan optimal Huffman tables. The script isn't
/// checked: a scan can come without the scans it builds on, which makes an undecodable file
/// but the same bytes for that scan.
fn encode(coefs: &Coefficients, scans: &[ffi::jpeg_scan_info], markers: &[(u8, &[u8])]) -> Result<Vec<u8>, EngineError> {
    guarded(|| unsafe {
        let mut e = Encoder {
            err: error_mgr(),
            dst: Box::new(mem::zeroed()),
            out_buf: ptr::null_mut(),
            out_len: 0,
            created: false,
        };
        e.dst.common.err = &mut *e.err;
        ffi::jpeg_create_compress(&mut *e.dst);
        e.created = true;
        jpeg_squish_unchecked_script(&mut e.dst);
        match &coefs.source {
            Source::Decoded(src) => ffi::jpeg_copy_critical_parameters(src, &mut e.dst),
            Source::Quantized { cinfo, .. } => jpeg_squish_copy_compress_parameters(cinfo, &mut e.dst),
        }
        e.dst.optimize_coding = 1;
        ffi::jpeg_c_set_bool_param(&mut *e.dst, ffi::J_BOOLEAN_PARAM::JBOOLEAN_OPTIMIZE_SCANS, 0);
        e.dst.scan_info = scans.as_ptr();
        e.dst.num_scans = scans.len() as c_int;
        ffi::jpeg_mem_dest(&mut *e.dst, &mut e.out_buf, &mut e.out_len);
        ffi::jpeg_write_coefficients(&mut *e.dst, coefs.arrays);
        for (marker, payload) in markers {
            ffi::jpeg_write_marker(&mut *e.dst, c_int::from(*marker), payload.as_ptr(), payload.len() as c_uint);
        }
        ffi::jpeg_finish_compress(&mut *e.dst);
        if e.out_buf.is_null() {
            return Err(EngineError::Encode("mozjpeg produced no output".into()));
        }
        Ok(std::slice::from_raw_parts(e.out_buf, e.out_len as usize).to_vec())
    })
}

/// Splits a one-scan file. `head` runs from SOI to the end of the frame header (SOF), and
/// `scan` is the rest up to EOI: the scan's Huffman tables, its header and its data, which is
/// what mozjpeg buffers for a candidate scan.
fn split_scan(jpeg: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut i = 2;
    let mut frame_end = None;
    while i + 4 <= jpeg.len() && jpeg[i] == 0xFF {
        let marker = jpeg[i + 1];
        i += 2 + usize::from(u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]));
        if (0xC0..=0xC2).contains(&marker) {
            frame_end = Some(i);
        }
        if marker == 0xDA {
            // Entropy-coded data ends at the first marker that isn't a stuffed 0xFF or a restart.
            while i + 1 < jpeg.len() && !(jpeg[i] == 0xFF && jpeg[i + 1] != 0 && !(0xD0..=0xD7).contains(&jpeg[i + 1])) {
                i += 1;
            }
            let frame_end = frame_end?;
            return (jpeg.get(i..i + 2) == Some(&[0xFF, 0xD9][..])).then(|| (&jpeg[..frame_end], &jpeg[frame_end..i]));
        }
    }
    None
}

/// Encodes every candidate scan on its own, in parallel, and returns each one's bytes.
fn encode_each(coefs: &Coefficients, candidates: &[(usize, ffi::jpeg_scan_info)]) -> Result<Vec<(usize, Vec<u8>)>, EngineError> {
    candidates
        .par_iter()
        .with_max_len(1)
        .map(|&(id, scan)| {
            let file = encode(coefs, &[scan], &[])?;
            let (_, bytes) = split_scan(&file).ok_or_else(|| EngineError::Encode("mozjpeg: unexpected scan layout".into()))?;
            Ok((id, bytes.to_vec()))
        })
        .collect()
}

const FREQUENCY_SPLITS: [c_int; 5] = [2, 8, 5, 12, 18];
const LUMA_AL_MAX: usize = 3;
const CHROMA_AL_MAX: usize = 2;
/// Candidate numbering follows `jpeg_search_progression` (jcparam.c) for YCbCr.
const LUMA_SPLIT_START: usize = 1 + 3 * LUMA_AL_MAX + 2; // 12
const LUMA_SCANS: usize = LUMA_SPLIT_START + 2 * FREQUENCY_SPLITS.len() + 1; // 23
const CHROMA_AL_START: usize = LUMA_SCANS + 3; // 26
const CHROMA_SPLIT_START: usize = CHROMA_AL_START + 6 * CHROMA_AL_MAX + 4; // 42
const ALL_SCANS: usize = CHROMA_SPLIT_START + 2 + 4 * FREQUENCY_SPLITS.len(); // 64

/// mozjpeg's choice among frequency splits, including where it stops searching.
fn pick_split(first: usize, cost_at: impl Fn(usize) -> usize) -> usize {
    let (mut best, mut best_cost) = (0, first);
    for idx in 1..=FREQUENCY_SPLITS.len() {
        let cost = cost_at(idx);
        if cost < best_cost {
            best_cost = cost;
            best = idx;
        }
        if (idx == 2 && best == 0) || (idx == 3 && best != 2) || (idx == 4 && best != 4) {
            break;
        }
    }
    best
}

/// mozjpeg's choice of successive-approximation level: go deeper only while it keeps paying.
fn pick_al(max: usize, cost_at: impl Fn(usize) -> usize) -> usize {
    let (mut best, mut best_cost) = (0, cost_at(0));
    for al in 1..=max {
        let cost = cost_at(al);
        if cost >= best_cost {
            break;
        }
        best_cost = cost;
        best = al;
    }
    best
}

/// Whether `encode_progressive` handles this JPEG (mozjpeg searches YCbCr and grayscale only).
pub fn supported(coefs: &Coefficients) -> bool {
    (coefs.components() == 3 && coefs.is_ycbcr()) || coefs.components() == 1
}

fn sizes(segments: &[(usize, Vec<u8>)]) -> [usize; ALL_SCANS] {
    let mut size = [0; ALL_SCANS];
    for (id, bytes) in segments {
        size[*id] = bytes.len();
    }
    size
}

/// Luma candidates: every successive-approximation level, then the frequency splits at the
/// level that won. Returns the level and every candidate's bytes.
fn search_luma(coefs: &Coefficients) -> Result<(usize, Vec<(usize, Vec<u8>)>), EngineError> {
    let y = |ss, se, ah, al| scan(&[0], ss, se, ah, al);
    let mut round1 = vec![(1, y(1, 8, 0, 0)), (2, y(9, 63, 0, 0))];
    for al in 1..=LUMA_AL_MAX {
        let (a, base) = (al as c_int, 3 * al);
        round1.extend([(base, y(1, 63, a, a - 1)), (base + 1, y(1, 8, 0, a)), (base + 2, y(9, 63, 0, a))]);
    }
    let mut segments = encode_each(coefs, &round1)?;
    let size = sizes(&segments);
    let al = pick_al(LUMA_AL_MAX, |al| size[1 + 3 * al] + size[2 + 3 * al] + (0..al).map(|i| size[3 + 3 * i]).sum::<usize>());

    let a = al as c_int;
    let mut round2 = vec![(LUMA_SPLIT_START, y(1, 63, 0, a))];
    for (i, &f) in FREQUENCY_SPLITS.iter().enumerate() {
        let n = LUMA_SPLIT_START + 1 + 2 * i;
        round2.extend([(n, y(1, f, 0, a)), (n + 1, y(f + 1, 63, 0, a))]);
    }
    segments.extend(encode_each(coefs, &round2)?);
    Ok((al, segments))
}

/// The same for chroma, both components at once.
fn search_chroma(coefs: &Coefficients) -> Result<(usize, Vec<(usize, Vec<u8>)>), EngineError> {
    let cb = |ss, se, ah, al| scan(&[1], ss, se, ah, al);
    let cr = |ss, se, ah, al| scan(&[2], ss, se, ah, al);
    let c0 = CHROMA_AL_START;
    let mut round1 = vec![(c0, cb(1, 8, 0, 0)), (c0 + 1, cb(9, 63, 0, 0)), (c0 + 2, cr(1, 8, 0, 0)), (c0 + 3, cr(9, 63, 0, 0))];
    for al in 1..=CHROMA_AL_MAX {
        let (a, base) = (al as c_int, c0 + 4 + 6 * (al - 1));
        round1.extend([
            (base, cb(1, 63, a, a - 1)),
            (base + 1, cr(1, 63, a, a - 1)),
            (base + 2, cb(1, 8, 0, a)),
            (base + 3, cb(9, 63, 0, a)),
            (base + 4, cr(1, 8, 0, a)),
            (base + 5, cr(9, 63, 0, a)),
        ]);
    }
    let mut segments = encode_each(coefs, &round1)?;
    let size = sizes(&segments);
    let al = pick_al(CHROMA_AL_MAX, |al| {
        let b = c0 + 6 * al;
        (b..b + 4).map(|i| size[i]).sum::<usize>() + (0..al).map(|i| size[c0 + 4 + 6 * i] + size[c0 + 5 + 6 * i]).sum::<usize>()
    });

    let a = al as c_int;
    let c = CHROMA_SPLIT_START;
    let mut round2 = vec![(c, cb(1, 63, 0, a)), (c + 1, cr(1, 63, 0, a))];
    for (i, &f) in FREQUENCY_SPLITS.iter().enumerate() {
        let n = c + 2 + 4 * i;
        round2.extend([(n, cb(1, f, 0, a)), (n + 1, cb(f + 1, 63, 0, a)), (n + 2, cr(1, f, 0, a)), (n + 3, cr(f + 1, 63, 0, a))]);
    }
    segments.extend(encode_each(coefs, &round2)?);
    Ok((al, segments))
}

/// The file mozjpeg writes for these coefficients with `optimize_scans` (and DC scan mode 0),
/// with `markers` written after SOI.
pub fn encode_progressive(coefs: &Coefficients, markers: &[(u8, &[u8])]) -> Result<Vec<u8>, EngineError> {
    let color = coefs.components() == 3;
    let dc = if color { scan(&[0, 1, 2], 0, 0, 0, 0) } else { scan(&[0], 0, 0, 0, 0) };

    // The file header with the DC scan (always first), and the luma and chroma searches, which
    // don't depend on each other.
    let (head, (luma, chroma)) = rayon::join(
        || -> Result<Vec<u8>, EngineError> {
            let file = encode(coefs, &[dc], markers)?;
            let (frame, scan) = split_scan(&file).ok_or_else(|| EngineError::Encode("mozjpeg: unexpected scan layout".into()))?;
            Ok([frame, scan].concat())
        },
        || rayon::join(|| search_luma(coefs), || if color { search_chroma(coefs).map(Some) } else { Ok(None) }),
    );
    let (best_al_luma, mut segments) = luma?;
    let best_al_chroma = match chroma? {
        Some((al, chroma)) => {
            segments.extend(chroma);
            al
        }
        None => 0,
    };
    let size = sizes(&segments);

    let split_luma = pick_split(size[LUMA_SPLIT_START], |idx| size[LUMA_SPLIT_START + 2 * idx - 1] + size[LUMA_SPLIT_START + 2 * idx]);
    let split_chroma = if color {
        let c = CHROMA_SPLIT_START;
        pick_split(size[c] + size[c + 1], |idx| (c + 4 * idx - 2..c + 4 * idx + 2).map(|i| size[i]).sum())
    } else {
        0
    };

    // Assemble in mozjpeg's order (`select_scans`).
    let mut order = Vec::new();
    if split_luma == 0 {
        order.push(LUMA_SPLIT_START);
    } else {
        order.extend([LUMA_SPLIT_START + 2 * split_luma - 1, LUMA_SPLIT_START + 2 * split_luma]);
    }
    let min_al = best_al_luma.min(best_al_chroma);
    for al in (min_al..best_al_luma).rev() {
        order.push(3 + 3 * al);
    }
    if color {
        let c = CHROMA_SPLIT_START;
        if split_chroma == 0 {
            order.extend([c, c + 1]);
        } else {
            order.extend(c + 4 * split_chroma - 2..c + 4 * split_chroma + 2);
        }
        for al in (min_al..best_al_chroma).rev() {
            order.extend([CHROMA_AL_START + 4 + 6 * al, CHROMA_AL_START + 5 + 6 * al]);
        }
    }
    for al in (0..min_al).rev() {
        order.push(3 + 3 * al);
        if color {
            order.extend([CHROMA_AL_START + 4 + 6 * al, CHROMA_AL_START + 5 + 6 * al]);
        }
    }

    let mut by_id: Vec<Option<Vec<u8>>> = vec![None; ALL_SCANS];
    for (id, bytes) in segments {
        by_id[id] = Some(bytes);
    }
    let mut out = head?;
    for i in order {
        out.extend_from_slice(by_id[i].as_deref().ok_or_else(|| EngineError::Encode("mozjpeg: missing scan".into()))?);
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}
