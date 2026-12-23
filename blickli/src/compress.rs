//! Single-image and recursive batch compression under a target file size cap.
//!
//! Prioritizes spatial downscaling at high quality before dropping quality,
//! preserves metadata and RGB ICC profiles, skips animations, and replaces files
//! via Trash for undo.

use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use blickli_core::history::Edit;
use blickli_core::Orientation;
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFMutableData, CFNumber, CFRetained, CFString, CFType, CFURL,
};
use objc2_core_graphics::{
    CGColorSpace, CGColorSpaceModel, CGImage, CGImageAlphaInfo, CGInterpolationQuality,
};
use objc2_image_io::{
    kCGImagePropertyIsIndexed, kCGImagePropertyOrientation, CGImageDestination, CGImageSource,
};

use crate::bitmap::{self, Bitmap};
use crate::edit;

const SUPPORTED_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff",
];

/// Scale ladder (~15% area drop per step).
const SCALE_STEPS: [f64; 9] = [1.0, 0.92, 0.85, 0.78, 0.71, 0.65, 0.59, 0.54, 0.50];

const JPEG_TARGET_Q: f64 = 0.85;
const JPEG_FLOOR_Q: f64 = 0.78;
const HEIC_TARGET_Q: f64 = 0.85;
const HEIC_FLOOR_Q: f64 = 0.75;
const AVIF_TARGET_Q: f64 = 0.85;
const AVIF_FLOOR_Q: f64 = 0.75;
const WEBP_TARGET_Q: f64 = 85.0;
const WEBP_FLOOR_Q: f64 = 75.0;

const PHOTO_COLOR_THRESHOLD: usize = 4096;
const PHOTO_SAMPLE_TARGET: usize = 16_384;
const PNG_PALETTE_COLORS: [usize; 3] = [256, 192, 128];

/// Base-10 KB size cap presets (matching Finder).
pub const TARGET_KB_PRESETS: [(&str, isize); 6] = [
    ("0.5 MB", 500),
    ("1 MB", 1000),
    ("2 MB", 2000),
    ("3 MB", 3000),
    ("5 MB", 5000),
    ("10 MB", 10000),
];

pub const DEFAULT_TARGET_KB: isize = 2000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaxDimensions {
    Original,
    #[default]
    Uhd4k,
    Qhd,
    FullHd,
}

impl MaxDimensions {
    pub const fn tag(self) -> isize {
        match self {
            MaxDimensions::Original => 0,
            MaxDimensions::Uhd4k => 1,
            MaxDimensions::Qhd => 2,
            MaxDimensions::FullHd => 3,
        }
    }

    pub const fn from_tag(tag: isize) -> Self {
        match tag {
            0 => MaxDimensions::Original,
            2 => MaxDimensions::Qhd,
            3 => MaxDimensions::FullHd,
            _ => MaxDimensions::Uhd4k,
        }
    }

    pub const fn bounds(self) -> Option<(usize, usize)> {
        match self {
            MaxDimensions::Original => None,
            MaxDimensions::Uhd4k => Some((3840, 2160)),
            MaxDimensions::Qhd => Some((2560, 1440)),
            MaxDimensions::FullHd => Some((1920, 1080)),
        }
    }
}

pub const MAX_DIMS_PRESETS: [(&str, isize); 4] = [
    ("4K (3840 × 2160)", MaxDimensions::Uhd4k.tag()),
    ("QHD (2560 × 1440)", MaxDimensions::Qhd.tag()),
    ("Full HD (1920 × 1080)", MaxDimensions::FullHd.tag()),
    ("Original size", MaxDimensions::Original.tag()),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FallbackFormat {
    #[default]
    Keep,
    Heic,
    Webp,
}

impl FallbackFormat {
    pub const fn tag(self) -> isize {
        match self {
            FallbackFormat::Keep => 0,
            FallbackFormat::Heic => 1,
            FallbackFormat::Webp => 2,
        }
    }

    pub const fn from_tag(tag: isize) -> Self {
        match tag {
            1 => FallbackFormat::Heic,
            2 => FallbackFormat::Webp,
            _ => FallbackFormat::Keep,
        }
    }
}

pub const FALLBACK_PRESETS: [(&str, isize); 3] = [
    ("Keep original format", FallbackFormat::Keep.tag()),
    ("Convert to HEIC if needed", FallbackFormat::Heic.tag()),
    ("Convert to WebP if needed", FallbackFormat::Webp.tag()),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressOptions {
    /// Target size cap in base-10 KB (`2000` = `2 MB`).
    pub target_kb: isize,
    pub max_dims: MaxDimensions,
    pub fallback: FallbackFormat,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            target_kb: DEFAULT_TARGET_KB,
            max_dims: MaxDimensions::Uhd4k,
            fallback: FallbackFormat::Keep,
        }
    }
}

impl CompressOptions {
    pub fn max_bytes(self) -> u64 {
        (self.target_kb.max(100) as u64) * 1000
    }
}

pub fn normalize_target_kb(kb: isize) -> isize {
    if TARGET_KB_PRESETS.iter().any(|&(_, preset)| preset == kb) {
        kb
    } else {
        DEFAULT_TARGET_KB
    }
}

pub(crate) fn is_supported_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        SUPPORTED_EXTS
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
    })
}

/// Inspect explicit image paths, returning `(path, byte_size)` for supported files.
pub fn inspect_paths(paths: &[PathBuf]) -> Vec<(PathBuf, u64)> {
    paths
        .iter()
        .filter(|path| is_supported_path(path))
        .filter_map(|path| {
            let meta = std::fs::symlink_metadata(path).ok()?;
            meta.is_file().then(|| (path.clone(), meta.len()))
        })
        .collect()
}

enum FileOutcome {
    Compressed {
        orig_path: PathBuf,
        edit: Edit,
        orig_bytes: u64,
        final_bytes: u64,
        over_limit: bool,
    },
    Skipped,
    Failed(String),
}

/// Summary of a parallel batch compression run.
#[derive(Debug, Default)]
pub struct BatchResult {
    pub edits: Vec<Edit>,
    pub orig_paths: Vec<PathBuf>,
    pub orig_bytes: u64,
    pub final_bytes: u64,
    pub over_limit: usize,
    pub failed: Vec<String>,
    pub cancelled: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct BatchProgress {
    pub done: usize,
    pub total: usize,
    pub saved_bytes: u64,
}

/// Compress `paths` in parallel across a bounded worker pool, committing each
/// improvement via Trash-backed replacement for undo.
pub fn compress_batch(
    paths: &[PathBuf],
    options: CompressOptions,
    cancel: &AtomicBool,
    on_progress: impl Fn(BatchProgress) + Send + Sync,
) -> BatchResult {
    let total = paths.len();
    if total == 0 {
        return BatchResult::default();
    }

    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let saved_bytes = AtomicU64::new(0);
    let commit_lock = Mutex::new(());
    let results = Mutex::new(BatchResult::default());
    let threads = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .clamp(1, 6)
        .min(total);

    on_progress(BatchProgress {
        done: 0,
        total,
        saved_bytes: 0,
    });

    std::thread::scope(|scope| {
        for _ in 0..threads {
            let next = &next;
            let done = &done;
            let saved_bytes = &saved_bytes;
            let commit_lock = &commit_lock;
            let results = &results;
            let on_progress = &on_progress;
            scope.spawn(move || loop {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let idx = next.fetch_add(1, Ordering::AcqRel);
                if idx >= paths.len() {
                    return;
                }
                let path = &paths[idx];
                let outcome = objc2::rc::autoreleasepool(|_| {
                    compress_one_locked(path, options, cancel, commit_lock)
                });
                if cancel.load(Ordering::Acquire) && matches!(outcome, FileOutcome::Skipped) {
                    return;
                }
                {
                    let mut guard = results.lock().unwrap();
                    match outcome {
                        FileOutcome::Compressed {
                            orig_path,
                            edit,
                            orig_bytes,
                            final_bytes,
                            over_limit,
                        } => {
                            let delta = orig_bytes.saturating_sub(final_bytes);
                            saved_bytes.fetch_add(delta, Ordering::AcqRel);
                            guard.orig_paths.push(orig_path);
                            guard.edits.push(edit);
                            guard.orig_bytes += orig_bytes;
                            guard.final_bytes += final_bytes;
                            if over_limit {
                                guard.over_limit += 1;
                            }
                        }
                        FileOutcome::Skipped => {}
                        FileOutcome::Failed(why) => {
                            guard.failed.push(why);
                        }
                    }
                }
                let finished = done.fetch_add(1, Ordering::AcqRel) + 1;
                on_progress(BatchProgress {
                    done: finished,
                    total,
                    saved_bytes: saved_bytes.load(Ordering::Acquire),
                });
            });
        }
    });

    let mut summary = results.into_inner().unwrap();
    summary.cancelled = cancel.load(Ordering::Acquire);
    summary
}

fn compress_one_locked(
    path: &Path,
    options: CompressOptions,
    cancel: &AtomicBool,
    commit_lock: &Mutex<()>,
) -> FileOutcome {
    let orig_size = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => return FileOutcome::Skipped,
    };
    let limit = options.max_bytes();
    if orig_size <= limit {
        return FileOutcome::Skipped;
    }

    let prepared = match prepare_compressed(path, orig_size, options, cancel) {
        Ok(Some(encoded)) => encoded,
        Ok(None) => return FileOutcome::Skipped,
        Err(why) => return FileOutcome::Failed(why),
    };
    if cancel.load(Ordering::Acquire) {
        return FileOutcome::Skipped;
    }

    let orig_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let target_path = if prepared.ext.eq_ignore_ascii_case(&orig_ext) {
        path.to_path_buf()
    } else {
        path.with_extension(prepared.ext)
    };
    let final_bytes = prepared.bytes.len() as u64;
    let commit = {
        let _guard = commit_lock.lock().unwrap();
        edit::commit_bytes(path, &target_path, &prepared.bytes)
    };
    match commit {
        Ok(edit) => FileOutcome::Compressed {
            orig_path: path.to_path_buf(),
            edit,
            orig_bytes: orig_size,
            final_bytes,
            over_limit: prepared.over_limit,
        },
        Err(why) => FileOutcome::Failed(why),
    }
}

struct EncodedCandidate {
    /// Empty when the search was cancelled.
    bytes: Vec<u8>,
    ext: &'static str,
    over_limit: bool,
}

impl EncodedCandidate {
    fn png(bytes: Vec<u8>, over_limit: bool) -> Self {
        EncodedCandidate {
            bytes,
            ext: "png",
            over_limit,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Jpeg,
    Heic,
    Avif,
    Webp,
    Png,
    Uncompressed,
}

struct SourceMeta {
    uti: String,
    properties: CFRetained<CFDictionary<CFString, CFType>>,
    is_indexed: bool,
}

/// Search JPEG, HEIC or AVIF encodings of `capped` for the best one within `limit`.
fn search_lossy_format(
    capped: &CFRetained<CGImage>,
    properties: &CFDictionary<CFString, CFType>,
    uti: &str,
    ext: &'static str,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<EncodedCandidate, String> {
    let (target_q, floor_q) = match uti {
        "public.heic" => (HEIC_TARGET_Q, HEIC_FLOOR_Q),
        "public.avif" => (AVIF_TARGET_Q, AVIF_FLOOR_Q),
        _ => (JPEG_TARGET_Q, JPEG_FLOOR_Q),
    };
    let progressive = uti == "public.jpeg";
    let (bytes, over_limit) = search_lossy_generic(
        target_q,
        floor_q,
        limit,
        cancel,
        |_, scale| rescale_cg(capped, scale),
        |image, q| encode_cg_to_memory(image, properties, uti, q, progressive),
    )?;
    Ok(EncodedCandidate {
        bytes,
        ext,
        over_limit,
    })
}

fn classify_source(uti: &str, ext: &str) -> Option<SourceKind> {
    match uti {
        "public.jpeg" => Some(SourceKind::Jpeg),
        "public.heic" | "public.heif" => Some(SourceKind::Heic),
        "public.avif" => Some(SourceKind::Avif),
        "org.webmproject.webp" => Some(SourceKind::Webp),
        "public.png" => Some(SourceKind::Png),
        "com.microsoft.bmp" | "public.tiff" => Some(SourceKind::Uncompressed),
        _ => match ext {
            "jpg" | "jpeg" => Some(SourceKind::Jpeg),
            "heic" | "heif" => Some(SourceKind::Heic),
            "avif" => Some(SourceKind::Avif),
            "webp" => Some(SourceKind::Webp),
            "png" => Some(SourceKind::Png),
            "bmp" | "tif" | "tiff" => Some(SourceKind::Uncompressed),
            _ => None,
        },
    }
}

/// Decode, cap dimensions, and search for the highest-quality encoding under `options.max_bytes()`.
/// Returns `Ok(None)` when the file should be skipped (animated, unsupported, or no size improvement).
fn prepare_compressed(
    path: &Path,
    orig_size: u64,
    options: CompressOptions,
    cancel: &AtomicBool,
) -> Result<Option<EncodedCandidate>, String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !SUPPORTED_EXTS.contains(&ext.as_str()) {
        return Ok(None);
    }

    let Some((capped, source)) = open_upright_capped(path, options.max_dims)? else {
        return Ok(None);
    };
    let Some(kind) = classify_source(&source.uti, &ext) else {
        return Ok(None);
    };
    let limit = options.max_bytes() as usize;

    let lossy = |uti, ext| search_lossy_format(&capped, &source.properties, uti, ext, limit, cancel);
    let candidate = match kind {
        SourceKind::Jpeg => lossy("public.jpeg", if ext == "jpeg" { "jpeg" } else { "jpg" })?,
        SourceKind::Heic => lossy("public.heic", if ext == "heif" { "heif" } else { "heic" })?,
        SourceKind::Avif => lossy("public.avif", "avif")?,
        SourceKind::Webp => search_lossy_webp(&capped, None, limit, cancel)?,
        SourceKind::Png => encode_png_target(&capped, &source, limit, options.fallback, cancel)?,
        SourceKind::Uncompressed => match options.fallback {
            FallbackFormat::Keep => lossy("public.jpeg", "jpg")?,
            FallbackFormat::Heic => lossy("public.heic", "heic")?,
            FallbackFormat::Webp => search_lossy_webp(&capped, None, limit, cancel)?,
        },
    };

    if cancel.load(Ordering::Acquire) || candidate.bytes.is_empty() {
        return Ok(None);
    }
    if candidate.bytes.len() as u64 >= orig_size {
        return Ok(None);
    }
    Ok(Some(candidate))
}

// --- Image I/O decode, dimension capping, and encoding ---

/// Decode `path`, orient upright, and apply `max_dims` in a single render pass.
fn open_upright_capped(
    path: &Path,
    max_dims: MaxDimensions,
) -> Result<Option<(CFRetained<CGImage>, SourceMeta)>, String> {
    let url = CFURL::from_file_path(path).ok_or("Cannot read file")?;
    unsafe {
        let Some(image_source) = CGImageSource::with_url(&url, None) else {
            return Err("Cannot read image".to_owned());
        };
        if image_source.count() > 1 {
            return Ok(None);
        }
        let uti = image_source
            .r#type()
            .map(|t| t.to_string())
            .unwrap_or_default();
        let primary = image_source.primary_image_index();
        let Some(props_raw) = image_source.properties_at_index(primary, None) else {
            return Err("Cannot read image metadata".to_owned());
        };
        let properties: CFRetained<CFDictionary<CFString, CFType>> =
            CFRetained::cast_unchecked(props_raw);
        let orientation = properties
            .get(kCGImagePropertyOrientation)
            .and_then(|v| v.downcast::<CFNumber>().ok())
            .and_then(|n| n.as_i64())
            .map_or(Orientation::UP, Orientation::from_exif);
        let is_indexed = properties
            .get(kCGImagePropertyIsIndexed)
            .and_then(|v| v.downcast::<CFBoolean>().ok())
            .is_some_and(|b| b.value());
        let Some(raw_img) = image_source.image_at_index(primary, None) else {
            return Err("Cannot decode image".to_owned());
        };
        let (stored_w, stored_h) = bitmap::size(&raw_img);
        let (shown_w, shown_h) = if orientation.swaps_sides() {
            (stored_h, stored_w)
        } else {
            (stored_w, stored_h)
        };
        let (nw, nh) = capped_dimensions(shown_w, shown_h, max_dims);
        let needs_resize = nw != shown_w || nh != shown_h;
        let capped = if orientation == Orientation::UP && !needs_resize {
            raw_img
        } else {
            edit::draw_oriented_scaled(&raw_img, orientation, needs_resize.then_some((nw, nh)), None)?
        };

        Ok(Some((
            capped,
            SourceMeta {
                uti,
                properties,
                is_indexed,
            },
        )))
    }
}

/// Orientation-aware dimension cap: landscape caps to `(long, short)` and portrait to `(short, long)`.
fn capped_dimensions(width: usize, height: usize, max_dims: MaxDimensions) -> (usize, usize) {
    let Some((long_cap, short_cap)) = max_dims.bounds() else {
        return (width, height);
    };
    if width == 0 || height == 0 {
        return (width, height);
    }
    let (max_w, max_h) = if width >= height {
        (long_cap, short_cap)
    } else {
        (short_cap, long_cap)
    };
    let scale = (max_w as f64 / width as f64)
        .min(max_h as f64 / height as f64)
        .min(1.0);
    if scale >= 1.0 {
        (width, height)
    } else {
        (
            ((width as f64 * scale).round() as usize).max(1),
            ((height as f64 * scale).round() as usize).max(1),
        )
    }
}

fn rescale_cg(image: &CFRetained<CGImage>, scale: f64) -> Result<CFRetained<CGImage>, String> {
    if scale >= 1.0 {
        return Ok(image.clone());
    }
    let (w, h) = bitmap::size(image);
    let nw = ((w as f64 * scale).round() as usize).max(1);
    let nh = ((h as f64 * scale).round() as usize).max(1);
    edit::resize_cg(image, nw, nh)
}

fn flatten_on_white(image: &CGImage) -> Result<CFRetained<CGImage>, String> {
    let (w, h) = bitmap::size(image);
    let space = bitmap::output_rgb_space(image);
    let mut bitmap =
        Bitmap::new(w, h, space, CGImageAlphaInfo::NoneSkipLast).ok_or("Not enough memory")?;
    bitmap.rows_mut().for_each(|row| row.fill(255));
    bitmap.draw(image, CGInterpolationQuality::None);
    bitmap.image().ok_or_else(|| "Cannot flatten image".to_owned())
}

/// Encode `image` to memory via Image I/O (`public.jpeg`, `public.heic`, `public.avif`),
/// preserving EXIF/TIFF/IPTC/GPS metadata and ICC color space.
fn encode_cg_to_memory(
    image: &CGImage,
    source_props: &CFDictionary<CFString, CFType>,
    uti: &str,
    quality: f64,
    progressive_jpeg: bool,
) -> Result<Vec<u8>, String> {
    let flattened;
    let src_img = if uti == "public.jpeg" && bitmap::has_alpha_channel(image) {
        flattened = flatten_on_white(image)?;
        &*flattened
    } else {
        image
    };

    let data = CFMutableData::new(None, 0).ok_or("Not enough memory")?;
    unsafe {
        let Some(destination) =
            CGImageDestination::with_data(&data, &CFString::from_str(uti), 1, None)
        else {
            return Err(format!("Format {uti} cannot be written"));
        };
        let props =
            edit::cleaned_encode_properties(source_props, src_img, Some(quality), false, progressive_jpeg);
        destination.add_image(src_img, Some(props.as_opaque()));
        if !destination.finalize() {
            return Err(format!("Failed to encode {uti}"));
        }
    }
    Ok(data.to_vec())
}

// --- Binary-search lossy & lossless scale optimization ---

/// Binary-search `SCALE_STEPS` at `target_q`, falling back to `floor_q` only if the
/// smallest scale at `target_q` still exceeds `limit`. Memoizes resized bitmaps across
/// both passes and avoids copying `Vec<u8>` on fitting probes.
fn search_lossy_generic<T, R, E>(
    target_q: f64,
    floor_q: f64,
    limit: usize,
    cancel: &AtomicBool,
    mut make_scaled: R,
    mut encode: E,
) -> Result<(Vec<u8>, bool), String>
where
    R: FnMut(usize, f64) -> Result<T, String>,
    E: FnMut(&T, f64) -> Result<Vec<u8>, String>,
{
    let n = SCALE_STEPS.len();
    let mut scaled_cache: Vec<Option<T>> = (0..n).map(|_| None).collect();
    let mut smallest: Option<Vec<u8>> = None;

    let mut track_over = |data: Vec<u8>| {
        if smallest.as_ref().is_none_or(|best| data.len() < best.len()) {
            smallest = Some(data);
        }
    };

    let mut eval = |idx: usize, q: f64| -> Result<Vec<u8>, String> {
        if scaled_cache[idx].is_none() {
            scaled_cache[idx] = Some(make_scaled(idx, SCALE_STEPS[idx])?);
        }
        encode(scaled_cache[idx].as_ref().unwrap(), q)
    };

    for (pass, q) in [target_q, floor_q].into_iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return Ok((Vec::new(), true));
        }
        let mut lo = if pass == 0 {
            let full = eval(0, q)?;
            if full.len() <= limit {
                return Ok((full, false));
            }
            track_over(full);
            1usize
        } else {
            // Target quality already failed at 0.50; probe 0.50 first before searching [0..n-1].
            0usize
        };

        let mut best_fit = eval(n - 1, q)?;
        if best_fit.len() > limit {
            track_over(best_fit);
            continue;
        }
        let mut hi = n - 1;
        while lo < hi {
            if cancel.load(Ordering::Acquire) {
                return Ok((Vec::new(), true));
            }
            let mid = lo + (hi - lo) / 2;
            let data = eval(mid, q)?;
            if data.len() <= limit {
                best_fit = data;
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        return Ok((best_fit, false));
    }

    Ok((smallest.unwrap_or_default(), true))
}

// --- Straight RGB/RGBA pixel extraction for PNG & WebP ---

enum PixelBuf {
    /// Tightly packed RGB bytes (`width * height * 3`) when all pixels are opaque.
    Rgb(Vec<u8>),
    /// Straight RGBA bytes (`width * height * 4`) when at least one pixel has alpha < 255.
    Rgba(Vec<u8>),
}

struct StraightPixels {
    width: usize,
    height: usize,
    data: PixelBuf,
    /// ICC profile of the actual RGB `CGBitmapContext` these pixels were extracted from.
    icc_profile: Option<Vec<u8>>,
}

impl PixelBuf {
    /// The bytes, and how many make up a pixel.
    fn bytes(&self) -> (&[u8], usize) {
        match self {
            PixelBuf::Rgb(rgb) => (rgb, 3),
            PixelBuf::Rgba(rgba) => (rgba, 4),
        }
    }
}

impl StraightPixels {
    fn has_transparency(&self) -> bool {
        matches!(self.data, PixelBuf::Rgba(_))
    }
}

fn extract_straight_pixels(image: &CGImage) -> Result<StraightPixels, String> {
    let (width, height) = bitmap::size(image);
    let bitmap = Bitmap::from_image(image).ok_or("Cannot access pixels")?;
    let pixels = || bitmap.rows().flat_map(|row| row.chunks_exact(4));
    let has_transparency = bitmap::has_alpha_channel(image) && pixels().any(|px| px[3] < 255);

    let data = if has_transparency {
        let mut rgba = Vec::with_capacity(width * height * 4);
        pixels().for_each(|px| rgba.extend_from_slice(&bitmap::unpremultiply(px)));
        PixelBuf::Rgba(rgba)
    } else {
        let mut rgb = Vec::with_capacity(width * height * 3);
        pixels().for_each(|px| rgb.extend_from_slice(&px[..3]));
        PixelBuf::Rgb(rgb)
    };

    // Match the ICC profile to the exact RGB context that produced these pixels.
    let icc_profile = CGImage::color_space(Some(image))
        .filter(|space| CGColorSpace::model(Some(space)) == CGColorSpaceModel::RGB)
        .and(bitmap.space.as_ref())
        .and_then(|space| CGColorSpace::icc_data(Some(space)))
        .map(|data| data.to_vec())
        .filter(|bytes| !bytes.is_empty());

    Ok(StraightPixels {
        width,
        height,
        data,
        icc_profile,
    })
}

// --- WebP encoding (lossy + ICC chunk preservation) ---

fn encode_webp(pixels: &StraightPixels, quality: f32) -> Result<Vec<u8>, String> {
    let mut config =
        webp::WebPConfig::new().map_err(|_| "Cannot initialize WebP encoder".to_owned())?;
    config.lossless = 0;
    config.quality = quality;
    config.method = 6;
    config.alpha_compression = 1;

    let raw = match &pixels.data {
        PixelBuf::Rgba(rgba) => {
            let enc = webp::Encoder::from_rgba(rgba, pixels.width as u32, pixels.height as u32);
            enc.encode_advanced(&config)
                .map_err(|e| format!("WebP encode failed: {e:?}"))?
                .to_vec()
        }
        PixelBuf::Rgb(rgb) => {
            let enc = webp::Encoder::from_rgb(rgb, pixels.width as u32, pixels.height as u32);
            enc.encode_advanced(&config)
                .map_err(|e| format!("WebP encode failed: {e:?}"))?
                .to_vec()
        }
    };

    Ok(match pixels.icc_profile.as_deref() {
        Some(profile) if !profile.is_empty() => mux_webp_with_icc(
            &raw,
            profile,
            pixels.width as u32,
            pixels.height as u32,
            pixels.has_transparency(),
        ),
        _ => raw,
    })
}

/// Attach an `ICCP` chunk to a RIFF WebP container via `VP8X` so Display P3 and
/// custom RGB color profiles survive WebP re-encoding.
fn mux_webp_with_icc(
    raw: &[u8],
    icc: &[u8],
    width: u32,
    height: u32,
    has_alpha: bool,
) -> Vec<u8> {
    if raw.len() < 20 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WEBP" {
        return raw.to_vec();
    }
    let icc_pad = icc.len() & 1;
    let mut out = Vec::with_capacity(raw.len() + 32 + icc.len() + icc_pad);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(b"WEBP");

    if &raw[12..16] == b"VP8X" && raw.len() >= 30 {
        out.extend_from_slice(&raw[12..30]);
        out[20] |= 0x20;
        write_riff_chunk(&mut out, *b"ICCP", icc);
        out.extend_from_slice(&raw[30..]);
    } else {
        let mut vp8x = [0u8; 10];
        vp8x[0] = 0x20 | if has_alpha { 0x10 } else { 0 };
        let w = width.saturating_sub(1);
        let h = height.saturating_sub(1);
        vp8x[4] = (w & 0xff) as u8;
        vp8x[5] = ((w >> 8) & 0xff) as u8;
        vp8x[6] = ((w >> 16) & 0xff) as u8;
        vp8x[7] = (h & 0xff) as u8;
        vp8x[8] = ((h >> 8) & 0xff) as u8;
        vp8x[9] = ((h >> 16) & 0xff) as u8;
        write_riff_chunk(&mut out, *b"VP8X", &vp8x);
        write_riff_chunk(&mut out, *b"ICCP", icc);
        out.extend_from_slice(&raw[12..]);
    }

    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    out
}

fn write_riff_chunk(out: &mut Vec<u8>, tag: [u8; 4], payload: &[u8]) {
    out.extend_from_slice(&tag);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() & 1 == 1 {
        out.push(0);
    }
}

fn search_lossy_webp(
    capped: &CFRetained<CGImage>,
    mut pre_extracted_full: Option<StraightPixels>,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<EncodedCandidate, String> {
    let (bytes, over_limit) = search_lossy_generic(
        WEBP_TARGET_Q,
        WEBP_FLOOR_Q,
        limit,
        cancel,
        |idx, scale| {
            if idx == 0 {
                if let Some(full) = pre_extracted_full.take() {
                    return Ok(full);
                }
            }
            let scaled = rescale_cg(capped, scale)?;
            extract_straight_pixels(&scaled)
        },
        |pixels, q| encode_webp(pixels, q as f32),
    )?;
    Ok(EncodedCandidate {
        bytes,
        ext: "webp",
        over_limit,
    })
}

// --- PNG optimization (exact palette, lossless, graphic NeuQuant, binary-search scale, fallback) ---

fn encode_png_target(
    capped: &CFRetained<CGImage>,
    source: &SourceMeta,
    limit: usize,
    fallback: FallbackFormat,
    cancel: &AtomicBool,
) -> Result<EncodedCandidate, String> {
    let cancelled = || cancel.load(Ordering::Acquire);
    let full = extract_straight_pixels(capped)?;

    // 1. Check fast exact lossless indexed palette first (aborts immediately at 257 colors).
    //    If exact palette succeeds, skip slower 24/32-bit truecolor deflate at 1.0x.
    let (mut smallest, exact_colors) = match encode_png_exact_palette(&full)? {
        Some((exact, count)) => (exact, Some(count)),
        None => (encode_png_lossless(&full)?, None),
    };
    if smallest.len() <= limit {
        return Ok(EncodedCandidate::png(smallest, false));
    }
    let mut track_over = |data: Vec<u8>| {
        if data.len() < smallest.len() {
            smallest = data;
        }
    };

    // 2. Palette quantization is restricted to graphics (never photographs) and only tests
    //    palette sizes strictly smaller than any exact palette count already encoded.
    if !is_photographic_pixels(&full, source.is_indexed) {
        let rgba = LazyCell::new(|| match &full.data {
            PixelBuf::Rgba(rgba) => Cow::Borrowed(rgba.as_slice()),
            PixelBuf::Rgb(rgb) => rgb
                .chunks_exact(3)
                .flat_map(|px| [px[0], px[1], px[2], 255])
                .collect(),
        });
        for colors in PNG_PALETTE_COLORS {
            if exact_colors.is_some_and(|n| colors >= n) {
                continue;
            }
            if cancelled() {
                return Ok(EncodedCandidate::png(Vec::new(), true));
            }
            let data = encode_png_quantized(&full, &rgba, colors)?;
            if data.len() <= limit {
                return Ok(EncodedCandidate::png(data, false));
            }
            track_over(data);
        }
    }

    // Free the full-size pixels before the downscale search unless the WebP fallback reuses them.
    let full = (fallback == FallbackFormat::Webp).then_some(full);

    // 3. Binary-search lossless PNG downscaling across SCALE_STEPS[1..].
    if cancelled() {
        return Ok(EncodedCandidate::png(Vec::new(), true));
    }
    let encode_scaled = |idx: usize| {
        let scaled = rescale_cg(capped, SCALE_STEPS[idx])?;
        encode_png_lossless(&extract_straight_pixels(&scaled)?)
    };
    let mut hi = SCALE_STEPS.len() - 1;
    let mut best_fit = encode_scaled(hi)?;
    if best_fit.len() <= limit {
        let mut lo = 1usize;
        while lo < hi {
            if cancelled() {
                return Ok(EncodedCandidate::png(Vec::new(), true));
            }
            let mid = lo + (hi - lo) / 2;
            let data = encode_scaled(mid)?;
            if data.len() <= limit {
                best_fit = data;
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        return Ok(EncodedCandidate::png(best_fit, false));
    }
    track_over(best_fit);
    if cancelled() {
        return Ok(EncodedCandidate::png(Vec::new(), true));
    }

    // 4. Optional format fallback for oversized photographic PNGs.
    let converted = match fallback {
        FallbackFormat::Keep => return Ok(EncodedCandidate::png(smallest, true)),
        FallbackFormat::Heic => {
            search_lossy_format(capped, &source.properties, "public.heic", "heic", limit, cancel)?
        }
        FallbackFormat::Webp => search_lossy_webp(capped, full, limit, cancel)?,
    };
    let png_is_smaller = converted.over_limit
        && !converted.bytes.is_empty()
        && smallest.len() <= converted.bytes.len();
    Ok(if png_is_smaller {
        EncodedCandidate::png(smallest, true)
    } else {
        converted
    })
}

/// Sample original pixels directly on a uniform stride (without interpolating new colors)
/// to distinguish graphics from photographs cleanly and without extra allocations.
fn is_photographic_pixels(px: &StraightPixels, is_indexed: bool) -> bool {
    if is_indexed {
        return false;
    }
    let (buf, stride) = px.data.bytes();
    let total_pixels = px.width * px.height;
    let step = (total_pixels / PHOTO_SAMPLE_TARGET).max(1);
    let mut seen: HashSet<u32> = HashSet::with_capacity(PHOTO_COLOR_THRESHOLD + 1);
    for idx in (0..total_pixels).step_by(step) {
        let base = idx * stride;
        let rgb = ((buf[base] as u32) << 16)
            | ((buf[base + 1] as u32) << 8)
            | (buf[base + 2] as u32);
        seen.insert(rgb);
        if seen.len() > PHOTO_COLOR_THRESHOLD {
            return true;
        }
    }
    false
}

fn encode_png_lossless(pixels: &StraightPixels) -> Result<Vec<u8>, String> {
    let mut info = png_info(pixels);
    let raw = match &pixels.data {
        PixelBuf::Rgba(rgba) => {
            info.color_type = png::ColorType::Rgba;
            rgba
        }
        PixelBuf::Rgb(rgb) => {
            info.color_type = png::ColorType::Rgb;
            rgb
        }
    };
    write_png(info, raw)
}

/// If the image has `<= 256` unique RGBA colors, encode a mathematically lossless indexed PNG.
/// Also returns the number of colors.
fn encode_png_exact_palette(pixels: &StraightPixels) -> Result<Option<(Vec<u8>, usize)>, String> {
    let (buf, channels) = pixels.data.bytes();
    let mut table: HashMap<u32, u8> = HashMap::with_capacity(256);
    let mut palette = Vec::with_capacity(256);
    // Start small so photographs (which bail after ~257 pixels) don't allocate 8+ MB upfront.
    let mut indices = Vec::with_capacity(4096.min(pixels.width * pixels.height));
    for px in buf.chunks_exact(channels) {
        let color = [px[0], px[1], px[2], px.get(3).copied().unwrap_or(255)];
        let key = u32::from_le_bytes(color);
        let index = match table.get(&key) {
            Some(&index) => index,
            None => {
                let Ok(next) = u8::try_from(palette.len()) else {
                    return Ok(None);
                };
                table.insert(key, next);
                palette.push(color);
                next
            }
        };
        indices.push(index);
    }
    let bytes = write_indexed_png(pixels, &palette, &indices)?;
    Ok(Some((bytes, palette.len())))
}

/// Reduce `rgba`, the same image as `pixels`, to a palette of `colors`.
fn encode_png_quantized(
    pixels: &StraightPixels,
    rgba: &[u8],
    colors: usize,
) -> Result<Vec<u8>, String> {
    // Scale NeuQuant sample factor with pixel count so multi-megapixel graphics stay fast.
    let samplefac = (pixels.width * pixels.height / 250_000).clamp(1, 10) as i32;
    let nq = color_quant::NeuQuant::new(samplefac, colors, rgba);
    let palette: Vec<[u8; 4]> = nq
        .color_map_rgba()
        .chunks_exact(4)
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect();
    let indices: Vec<u8> = rgba
        .chunks_exact(4)
        .map(|px| nq.index_of(px) as u8)
        .collect();
    write_indexed_png(pixels, &palette, &indices)
}

/// Encode `indices` into `palette` with the size and color profile of `pixels`.
fn write_indexed_png(
    pixels: &StraightPixels,
    palette: &[[u8; 4]],
    indices: &[u8],
) -> Result<Vec<u8>, String> {
    let mut info = png_info(pixels);
    info.color_type = png::ColorType::Indexed;
    info.palette = Some(palette.iter().flat_map(|c| [c[0], c[1], c[2]]).collect());
    if pixels.has_transparency() {
        // Trim trailing opaque entries per PNG tRNS spec.
        let keep = palette.iter().rposition(|c| c[3] < 255).map_or(0, |i| i + 1);
        if keep > 0 {
            info.trns = Some(palette[..keep].iter().map(|c| c[3]).collect());
        }
    }
    write_png(info, indices)
}

/// An 8-bit header with the size and color profile of `pixels`.
fn png_info(pixels: &StraightPixels) -> png::Info<'_> {
    let mut info = png::Info::with_size(pixels.width as u32, pixels.height as u32);
    info.bit_depth = png::BitDepth::Eight;
    info.icc_profile = pixels.icc_profile.as_deref().map(Cow::Borrowed);
    info
}

fn write_png(info: png::Info, data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let encode = || -> Result<(), png::EncodingError> {
        let mut encoder = png::Encoder::with_info(&mut out, info)?;
        encoder.set_compression(png::Compression::Best);
        encoder.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
        encoder.write_header()?.write_image_data(data)
    };
    encode().map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{opaque_image, pixels, write_image, TempDir};
    use blickli_core::dedup::RgbaImage;
    use objc2_core_foundation::CFData;

    /// Random pixels, which no format compresses well.
    fn noise(width: usize, height: usize) -> RgbaImage {
        let state = std::cell::Cell::new(0x1234_5678u32);
        pixels(width, height, |_, _| {
            state.set(state.get().wrapping_mul(1664525).wrapping_add(1013904223));
            let [r, g, b, _] = state.get().to_be_bytes();
            [r, g, b, 255]
        })
    }

    /// Compresses the file to 100 KB and checks that it became a smaller `ext` file.
    #[track_caller]
    fn assert_shrinks_to(path: &Path, fallback: FallbackFormat, ext: &str) {
        let size = std::fs::metadata(path).unwrap().len();
        let options = CompressOptions {
            target_kb: 100,
            fallback,
            ..CompressOptions::default()
        };
        let encoded = prepare_compressed(path, size, options, &AtomicBool::new(false))
            .unwrap()
            .expect("a smaller file");
        assert_eq!(encoded.ext, ext);
        assert!((encoded.bytes.len() as u64) < size);
    }

    #[test]
    fn dimension_cap_respects_orientation() {
        assert_eq!(capped_dimensions(6000, 4000, MaxDimensions::Uhd4k), (3240, 2160));
        assert_eq!(capped_dimensions(4000, 6000, MaxDimensions::Uhd4k), (2160, 3240));
        assert_eq!(capped_dimensions(2160, 3840, MaxDimensions::Uhd4k), (2160, 3840));
        assert_eq!(capped_dimensions(5000, 3000, MaxDimensions::Original), (5000, 3000));
    }

    #[test]
    fn binary_search_matches_linear_with_fewer_encodes() {
        let cancel = AtomicBool::new(false);
        let synth_size = |scale: f64, q: f64| ((scale * scale * q * 1000.0) as usize).max(1);

        for limit in [200usize, 300, 450, 600, 800, 950] {
            let mut calls = 0usize;
            let (got, over) = search_lossy_generic(
                0.85,
                0.78,
                limit,
                &cancel,
                |_, s| Ok(s),
                |&s, q| {
                    calls += 1;
                    Ok(vec![0u8; synth_size(s, q)])
                },
            )
            .unwrap();

            let mut expected = None;
            let mut smallest = None::<Vec<u8>>;
            'outer: for q in [0.85, 0.78] {
                for &s in &SCALE_STEPS {
                    let sz = synth_size(s, q);
                    if smallest.as_ref().is_none_or(|b| sz < b.len()) {
                        smallest = Some(vec![0u8; sz]);
                    }
                    if sz <= limit {
                        expected = Some((sz, false));
                        break 'outer;
                    }
                }
            }
            let (exp_len, exp_over) = expected.unwrap_or((smallest.unwrap().len(), true));
            assert_eq!(got.len(), exp_len, "limit={limit}");
            assert_eq!(over, exp_over, "limit={limit}");
            assert!(calls <= 6, "binary search used {calls} calls for limit={limit}");
        }
    }

    #[test]
    fn graphic_png_uses_exact_or_quantized_palette_and_shrinks() {
        let blocks = pixels(512, 512, |x, y| match (x / 64 + y / 64) % 4 {
            0 => [240, 60, 60, 255],
            1 => [60, 180, 90, 255],
            2 => [40, 110, 220, 255],
            _ => [250, 220, 70, 255],
        });
        let px = extract_straight_pixels(&opaque_image(&blocks)).unwrap();
        let (exact, count) = encode_png_exact_palette(&px).unwrap().unwrap();
        assert_eq!(count, 4);
        assert!(exact.len() <= encode_png_lossless(&px).unwrap().len());
        assert!(!is_photographic_pixels(&px, false));
    }

    #[test]
    fn an_exact_palette_holds_up_to_256_colors() {
        let palette_of = |colors: usize| {
            let image = pixels(colors, 2, |x, _| [(x % 256) as u8, (x / 256) as u8, 7, 255]);
            let px = extract_straight_pixels(&opaque_image(&image)).unwrap();
            encode_png_exact_palette(&px).unwrap().map(|(_, count)| count)
        };
        assert_eq!(palette_of(256), Some(256));
        assert_eq!(palette_of(257), None);
    }

    #[test]
    fn webp_with_icc_profile_roundtrips_through_macos_imageio() {
        let (w, h) = (64, 48);
        let gradient = pixels(w, h, |x, y| {
            let alpha = if x < 16 { 128 } else { 255 };
            [(x * 4) as u8, (y * 5) as u8, 160, alpha]
        });
        let icc = bitmap::srgb()
            .and_then(|s| CGColorSpace::icc_data(Some(&s)))
            .map(|d| d.to_vec())
            .unwrap();
        let px = StraightPixels {
            width: w,
            height: h,
            data: PixelBuf::Rgba(gradient.data),
            icc_profile: Some(icc),
        };

        let encoded = encode_webp(&px, 85.0).unwrap();
        let cf = CFData::from_bytes(&encoded);
        let src = unsafe { CGImageSource::with_data(&cf, None) }.unwrap();
        let decoded = unsafe { src.image_at_index(0, None) }.unwrap();
        assert_eq!(bitmap::size(&decoded), (w, h));
    }

    #[test]
    fn oversized_photos_shrink_in_their_own_or_the_fallback_format() {
        let dir = TempDir::new("compress");
        let photo = opaque_image(&noise(640, 480));
        let (jpg, png, bmp) = (dir.join("a.jpg"), dir.join("a.png"), dir.join("a.bmp"));
        for path in [&jpg, &png, &bmp] {
            write_image(&photo, path, 1.0);
        }

        assert_shrinks_to(&jpg, FallbackFormat::Keep, "jpg");
        assert_shrinks_to(&png, FallbackFormat::Webp, "webp");
        assert_shrinks_to(&bmp, FallbackFormat::Keep, "jpg");
    }

    #[test]
    #[ignore = "uses hardware VideoToolbox HEIC encoder via Image I/O"]
    fn heic_fallback_encodes_photographic_png() {
        let dir = TempDir::new("compress-heic");
        let png = dir.join("photo.png");
        write_image(&opaque_image(&noise(640, 480)), &png, 1.0);
        assert_shrinks_to(&png, FallbackFormat::Heic, "heic");
    }
}
