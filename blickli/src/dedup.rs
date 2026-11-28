//! macOS Image I/O & Core Graphics bridge for parallel duplicate detection.
//!
//! Coordinates exact byte hashing (via `blickli_core::dedup`), parallel single-pass
//! metadata & coarse perceptual indexing, strict multi-scale Stage 4 verification,
//! and amplified visual difference rendering for the review window.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use blickli_core::dedup::{
    build_duplicate_groups, compute_coarse_signature, find_exact_clusters,
    generate_near_candidates, parallel_for_each, verification_dimensions, verify_pair,
    CoarseSignature, IndexedImage, RgbaImage, VerifiedEdge, COARSE_DIM, VERIFY_MAX_DIM,
};
pub use blickli_core::dedup::{
    DedupMode, DuplicateGroup, DuplicateItem, FormatKind, ImageMetadata, MatchKind,
};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize, CFURL,
};
use objc2_core_graphics::{
    kCGColorSpaceSRGB, CGBitmapContextCreate, CGBitmapContextCreateImage,
    CGBitmapContextGetBytesPerRow, CGBitmapContextGetData, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGInterpolationQuality,
};
use objc2_image_io::{
    kCGImagePropertyDepth, kCGImagePropertyExifDateTimeDigitized,
    kCGImagePropertyExifDateTimeOriginal, kCGImagePropertyExifDictionary,
    kCGImagePropertyExifExposureTime, kCGImagePropertyExifFNumber, kCGImagePropertyExifFocalLength,
    kCGImagePropertyExifISOSpeedRatings, kCGImagePropertyExifLensModel,
    kCGImagePropertyGPSDictionary, kCGImagePropertyOrientation, kCGImagePropertyPixelHeight,
    kCGImagePropertyPixelWidth, kCGImagePropertyProfileName, kCGImagePropertyTIFFCompression,
    kCGImagePropertyTIFFDictionary, kCGImagePropertyTIFFMake, kCGImagePropertyTIFFModel,
    kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailWithTransform,
    kCGImageSourceShouldCache, kCGImageSourceShouldCacheImmediately,
    kCGImageSourceThumbnailMaxPixelSize, CGImageSource,
};

use crate::edit;

/// Maximum pixel count for optional full-resolution exact-pixel verification on
/// same-dimension lossless image pairs (36 MP ≈ 144 MB RGBA per image).
const MAX_FULLRES_VERIFY_PIXELS: u64 = 36_000_000;

pub const MODE_PRESETS: [(&str, isize); 2] = [
    (
        "Identical & near-identical (strict)",
        DedupMode::ExactAndNearIdentical.tag(),
    ),
    ("Identical files only", DedupMode::ExactOnly.tag()),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DedupPhase {
    Hashing,
    Indexing,
    Verifying,
}

#[derive(Clone, Copy, Debug)]
pub struct DedupProgress {
    pub phase: DedupPhase,
    pub done: usize,
    pub total: usize,
}

#[derive(Debug)]
pub struct DedupResult {
    pub groups: Vec<DuplicateGroup>,
    pub scanned: usize,
    pub mode: DedupMode,
    pub root: Option<PathBuf>,
    pub cancelled: bool,
}

impl DedupResult {
    fn empty(scanned: usize, mode: DedupMode, root: Option<PathBuf>, cancelled: bool) -> Self {
        Self {
            groups: Vec::new(),
            scanned,
            mode,
            root,
            cancelled,
        }
    }
}

/// Inspect explicit paths, keeping unique existing regular files with their byte sizes.
pub fn inspect_paths(paths: &[PathBuf]) -> Vec<(PathBuf, u64)> {
    let mut seen: HashSet<&Path> = HashSet::with_capacity(paths.len());
    paths
        .iter()
        .filter(|path| seen.insert(path.as_path()))
        .filter_map(|path| {
            let meta = std::fs::symlink_metadata(path).ok()?;
            meta.is_file().then(|| (path.clone(), meta.len()))
        })
        .collect()
}

/// Collect all Blickli-supported images under `root` (skipping hidden files, symlinks, and packages).
pub fn collect_folder_images(
    root: &Path,
    recursive: bool,
    is_package: fn(&Path) -> bool,
) -> Vec<(PathBuf, u64)> {
    blickli_core::collect_images(root, recursive, is_package)
}

/// Run the full multi-stage parallel deduplication scan on `files`.
pub fn scan_duplicates(
    files: &[(PathBuf, u64)],
    mode: DedupMode,
    root: Option<PathBuf>,
    cancel: &AtomicBool,
    on_progress: impl Fn(DedupProgress) + Send + Sync,
) -> DedupResult {
    let scanned = files.len();
    if scanned < 2 {
        return DedupResult::empty(scanned, mode, root, false);
    }

    let report_phase = |phase: DedupPhase| {
        let on_progress = &on_progress;
        move |done: usize, total: usize| {
            on_progress(DedupProgress { phase, done, total });
        }
    };

    // Stage 1: Exact byte-identical clustering (zero image decoding).
    let (exact_clusters, unique_reps) =
        find_exact_clusters(files, cancel, report_phase(DedupPhase::Hashing));

    if cancel.load(Ordering::Acquire) {
        return DedupResult::empty(scanned, mode, root, true);
    }

    if mode == DedupMode::ExactOnly {
        // Read header metadata only for files inside exact duplicate groups.
        let mut needed: Vec<usize> = exact_clusters.iter().flatten().copied().collect();
        needed.sort_unstable();
        needed.dedup();
        let meta_map = read_metadata_batch(files, &needed, cancel);
        if cancel.load(Ordering::Acquire) {
            return DedupResult::empty(scanned, mode, root, true);
        }
        let all_meta: Vec<ImageMetadata> = files
            .iter()
            .enumerate()
            .map(|(i, (p, s))| {
                meta_map
                    .get(&i)
                    .cloned()
                    .unwrap_or_else(|| ImageMetadata::fallback(p.clone(), *s))
            })
            .collect();
        let groups = build_duplicate_groups(&all_meta, &exact_clusters, &[], root.as_deref());
        return DedupResult {
            groups,
            scanned,
            mode,
            root,
            cancelled: false,
        };
    }

    // Stage 2 & 3: Parallel metadata + 32×32 coarse perceptual indexing on unique representatives.
    let indexed_out: Mutex<Vec<(usize, ImageMetadata, Option<CoarseSignature>)>> =
        Mutex::new(Vec::with_capacity(unique_reps.len()));
    parallel_for_each(
        &unique_reps,
        cancel,
        8,
        report_phase(DedupPhase::Indexing),
        |&idx| {
            let (path, size) = &files[idx];
            let (meta, sig) = objc2::rc::autoreleasepool(|_| index_one(path, *size));
            indexed_out.lock().unwrap().push((idx, meta, sig));
        },
    );

    if cancel.load(Ordering::Acquire) {
        return DedupResult::empty(scanned, mode, root, true);
    }

    let mut rep_meta_map: HashMap<usize, ImageMetadata> = HashMap::with_capacity(unique_reps.len());
    let mut indexed: Vec<IndexedImage> = Vec::with_capacity(unique_reps.len());
    for (idx, meta, sig) in indexed_out.into_inner().unwrap() {
        if let Some(sig) = sig {
            indexed.push(IndexedImage {
                id: idx,
                width: meta.width,
                height: meta.height,
                frames: meta.frames,
                sig,
            });
        }
        rep_meta_map.insert(idx, meta);
    }
    indexed.sort_by_key(|e| e.id);

    // Generate candidate pairs via 6-band pHash MIH + flat color grid + aspect/alpha/thumb16 pre-filter.
    let candidates = generate_near_candidates(&indexed);

    // Stage 4: Strict multi-scale pixel verification on candidate pairs in parallel.
    let verified_edges: Mutex<Vec<VerifiedEdge>> = Mutex::new(Vec::new());
    parallel_for_each(
        &candidates,
        cancel,
        4,
        report_phase(DedupPhase::Verifying),
        |&(ia, ib)| {
            let id_a = indexed[ia].id;
            let id_b = indexed[ib].id;
            let (Some(ma), Some(mb)) = (rep_meta_map.get(&id_a), rep_meta_map.get(&id_b)) else {
                return;
            };
            if let Some((kind, similarity)) =
                objc2::rc::autoreleasepool(|_| verify_file_pair(ma, mb))
            {
                verified_edges.lock().unwrap().push(VerifiedEdge {
                    a: id_a,
                    b: id_b,
                    kind,
                    similarity,
                });
            }
        },
    );

    if cancel.load(Ordering::Acquire) {
        return DedupResult::empty(scanned, mode, root, true);
    }

    let verified_edges = verified_edges.into_inner().unwrap();

    // Populate metadata for non-representative exact-cluster siblings by cloning their
    // representative's decoded properties and filling each sibling's own path and mtime.
    let mut all_meta: Vec<ImageMetadata> = files
        .iter()
        .enumerate()
        .map(|(i, (p, s))| {
            rep_meta_map
                .get(&i)
                .cloned()
                .unwrap_or_else(|| ImageMetadata::fallback(p.clone(), *s))
        })
        .collect();
    for cluster in &exact_clusters {
        if let Some(rep_meta) = cluster.first().and_then(|&rep| rep_meta_map.get(&rep)) {
            for &idx in &cluster[1..] {
                let (path, size) = &files[idx];
                let modified = std::fs::symlink_metadata(path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(UNIX_EPOCH);
                all_meta[idx] = ImageMetadata {
                    path: path.clone(),
                    size: *size,
                    modified,
                    ..rep_meta.clone()
                };
            }
        }
    }

    let groups =
        build_duplicate_groups(&all_meta, &exact_clusters, &verified_edges, root.as_deref());
    DedupResult {
        groups,
        scanned,
        mode,
        root,
        cancelled: false,
    }
}

/// Read metadata in parallel for a subset of file indices (used by `ExactOnly` mode).
fn read_metadata_batch(
    files: &[(PathBuf, u64)],
    indices: &[usize],
    cancel: &AtomicBool,
) -> HashMap<usize, ImageMetadata> {
    let out: Mutex<HashMap<usize, ImageMetadata>> =
        Mutex::new(HashMap::with_capacity(indices.len()));
    parallel_for_each(
        indices,
        cancel,
        16,
        |_, _| {},
        |&idx| {
            let (path, size) = &files[idx];
            let meta = objc2::rc::autoreleasepool(|_| read_header_metadata(path, *size));
            out.lock().unwrap().insert(idx, meta);
        },
    );
    out.into_inner().unwrap()
}

/// Stage 4 file-pair verification using Image I/O sRGB decoding + multi-scale checks,
/// plus a full-resolution pixel check for same-dimension lossless pairs (catching subtle
/// screenshot/UI edits such as a changed clock digit or cursor).
fn verify_file_pair(ma: &ImageMetadata, mb: &ImageMetadata) -> Option<(MatchKind, f32)> {
    let (vw, vh) = verification_dimensions(ma.width, ma.height, mb.width, mb.height)?;
    let max_px = vw.max(vh) as i32;
    let img_a = decode_srgb_rgba(&ma.path, vw, vh, max_px)?;
    let img_b = decode_srgb_rgba(&mb.path, vw, vh, max_px)?;
    let res = verify_pair(&img_a, &img_b, ma, mb);
    if !res.matched {
        return None;
    }

    let same_native_dims = ma.width == mb.width && ma.height == mb.height;
    let both_lossless = ma.format.is_lossless() && mb.format.is_lossless();
    let needs_fullres_check = same_native_dims
        && ma.width.max(ma.height) > VERIFY_MAX_DIM
        && ma.pixels() <= MAX_FULLRES_VERIFY_PIXELS
        && (both_lossless || res.metrics.max_abs_rgba_diff <= 1);

    if needs_fullres_check {
        let (fw, fh) = (ma.width as usize, ma.height as usize);
        let full_max = fw.max(fh) as i32;
        if let (Some(full_a), Some(full_b)) = (
            decode_srgb_rgba(&ma.path, fw, fh, full_max),
            decode_srgb_rgba(&mb.path, fw, fh, full_max),
        ) {
            let max_diff = max_rgba_diff(&full_a, &full_b);
            if max_diff == 0 {
                return Some((MatchKind::SamePixels, 1.0));
            }
            // Two lossless files of the exact same dimensions cannot differ by more than
            // ±2/255 ICC rounding unless their actual content differs (e.g. two screenshots
            // with a different timestamp, cursor, or single edited character).
            if both_lossless && max_diff > 2 {
                return None;
            }
        }
    }

    Some((res.kind.unwrap_or(MatchKind::NearIdentical), res.similarity))
}

fn max_rgba_diff(a: &RgbaImage, b: &RgbaImage) -> u8 {
    let mut max_d = 0u8;
    for (pa, pb) in a.data.chunks_exact(4).zip(b.data.chunks_exact(4)) {
        let da = pa[3].abs_diff(pb[3]);
        if da > max_d {
            max_d = da;
        }
        // Only compare RGB where at least one pixel is visible.
        if pa[3] > 0 || pb[3] > 0 {
            let drgb = pa[0]
                .abs_diff(pb[0])
                .max(pa[1].abs_diff(pb[1]))
                .max(pa[2].abs_diff(pb[2]));
            if drgb > max_d {
                max_d = drgb;
            }
        }
        if max_d == 255 {
            break;
        }
    }
    max_d
}

// ---------------------------------------------------------------------------
// Image I/O header metadata & canonical sRGB RGBA decoding
// ---------------------------------------------------------------------------

fn open_source_uncached(path: &Path) -> Option<CFRetained<CGImageSource>> {
    let url = CFURL::from_file_path(path)?;
    unsafe {
        let no: &CFBoolean = CFBoolean::new(false);
        let opts: CFRetained<CFDictionary<CFString, CFType>> =
            CFDictionary::from_slices(&[kCGImageSourceShouldCache], &[no.as_ref()]);
        CGImageSource::with_url(&url, Some(opts.as_ref()))
    }
}

fn read_header_metadata(path: &Path, size: u64) -> ImageMetadata {
    let Some(src) = open_source_uncached(path) else {
        return ImageMetadata::fallback(path.to_path_buf(), size);
    };
    metadata_from_source(path, size, &src)
}

/// Read header metadata and compute `CoarseSignature` in a single `CGImageSource` open.
fn index_one(path: &Path, size: u64) -> (ImageMetadata, Option<CoarseSignature>) {
    let Some(src) = open_source_uncached(path) else {
        return (ImageMetadata::fallback(path.to_path_buf(), size), None);
    };
    let mut meta = metadata_from_source(path, size, &src);
    if meta.frames != 1 || meta.width == 0 || meta.height == 0 {
        return (meta, None);
    }
    let Some(cg) = decode_oriented_thumbnail(&src, 128) else {
        return (meta, None);
    };
    let Some(img32) = rasterize_srgb_rgba(&cg, COARSE_DIM, COARSE_DIM) else {
        return (meta, None);
    };
    let sig = compute_coarse_signature(&img32);
    meta.has_transparency = sig.has_transparency;
    (meta, Some(sig))
}

fn metadata_from_source(path: &Path, size: u64, src: &CGImageSource) -> ImageMetadata {
    let modified = std::fs::symlink_metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .unwrap_or(UNIX_EPOCH);
    unsafe {
        let frames = src.count();
        let primary = src.primary_image_index();
        let uti = src.r#type().map(|t| t.to_string()).unwrap_or_default();
        let Some(props_raw) = src.properties_at_index(primary, None) else {
            return ImageMetadata {
                frames: frames.max(1),
                ..ImageMetadata::fallback(path.to_path_buf(), size)
            };
        };
        let props: CFRetained<CFDictionary<CFString, CFType>> =
            CFRetained::cast_unchecked(props_raw);
        let (width, height) = shown_dimensions(&props).unwrap_or((0, 0));
        let bit_depth = props
            .get(kCGImagePropertyDepth)
            .and_then(|v| v.downcast::<CFNumber>().ok())
            .and_then(|n| n.as_i64())
            .map_or(8, |d| d.clamp(1, 32) as u8);
        let has_exif = has_meaningful_exif(&props);
        let has_wide_gamut = props
            .get(kCGImagePropertyProfileName)
            .and_then(|v| v.downcast::<CFString>().ok())
            .is_some_and(|s| {
                let lower = s.to_string().to_ascii_lowercase();
                lower.contains("p3")
                    || lower.contains("2020")
                    || lower.contains("adobe rgb")
                    || lower.contains("prophoto")
            });
        let tiff_compression = props
            .get(kCGImagePropertyTIFFDictionary)
            .and_then(|v| v.downcast::<CFDictionary>().ok())
            .and_then(|d| {
                let d: CFRetained<CFDictionary<CFString, CFType>> = CFRetained::cast_unchecked(d);
                d.get(kCGImagePropertyTIFFCompression)
                    .and_then(|v| v.downcast::<CFNumber>().ok())
                    .and_then(|n| n.as_i64())
            });
        let (format, format_name) = classify_format(&uti, path, tiff_compression);
        ImageMetadata {
            path: path.to_path_buf(),
            size,
            modified,
            width,
            height,
            frames: frames.max(1),
            bit_depth,
            format,
            format_name,
            has_exif,
            has_wide_gamut,
            has_transparency: false,
        }
    }
}

fn has_meaningful_exif(props: &CFDictionary<CFString, CFType>) -> bool {
    unsafe {
        if props.get(kCGImagePropertyGPSDictionary).is_some() {
            return true;
        }
        if let Some(exif_raw) = props
            .get(kCGImagePropertyExifDictionary)
            .and_then(|v| v.downcast::<CFDictionary>().ok())
        {
            let exif: CFRetained<CFDictionary<CFString, CFType>> =
                CFRetained::cast_unchecked(exif_raw);
            for key in [
                kCGImagePropertyExifDateTimeOriginal,
                kCGImagePropertyExifDateTimeDigitized,
                kCGImagePropertyExifLensModel,
                kCGImagePropertyExifExposureTime,
                kCGImagePropertyExifFNumber,
                kCGImagePropertyExifISOSpeedRatings,
                kCGImagePropertyExifFocalLength,
            ] {
                if exif.get(key).is_some() {
                    return true;
                }
            }
        }
        if let Some(tiff_raw) = props
            .get(kCGImagePropertyTIFFDictionary)
            .and_then(|v| v.downcast::<CFDictionary>().ok())
        {
            let tiff: CFRetained<CFDictionary<CFString, CFType>> =
                CFRetained::cast_unchecked(tiff_raw);
            if tiff.get(kCGImagePropertyTIFFMake).is_some()
                || tiff.get(kCGImagePropertyTIFFModel).is_some()
            {
                return true;
            }
        }
    }
    false
}

fn shown_dimensions(props: &CFDictionary<CFString, CFType>) -> Option<(u32, u32)> {
    let w = props
        .get(unsafe { kCGImagePropertyPixelWidth })?
        .downcast::<CFNumber>()
        .ok()?
        .as_i64()?;
    let h = props
        .get(unsafe { kCGImagePropertyPixelHeight })?
        .downcast::<CFNumber>()
        .ok()?
        .as_i64()?;
    if w <= 0 || h <= 0 {
        return None;
    }
    let on_side = props
        .get(unsafe { kCGImagePropertyOrientation })
        .and_then(|v| v.downcast::<CFNumber>().ok())
        .and_then(|n| n.as_i64())
        .is_some_and(|o| (5..=8).contains(&o));
    Some(if on_side {
        (h as u32, w as u32)
    } else {
        (w as u32, h as u32)
    })
}

fn classify_format(uti: &str, path: &Path, tiff_compression: Option<i64>) -> (FormatKind, String) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let key = if uti.is_empty() { ext.as_str() } else { uti };
    match key {
        "public.png" | "png" => (FormatKind::LosslessHigh, "PNG".to_owned()),
        "public.tiff" | "tif" | "tiff" => {
            if matches!(tiff_compression, Some(6 | 7)) {
                (FormatKind::LossyJpeg, "TIFF (JPEG)".to_owned())
            } else {
                (FormatKind::LosslessHigh, "TIFF".to_owned())
            }
        }
        "com.microsoft.bmp" | "bmp" => (FormatKind::LosslessUncompressed, "BMP".to_owned()),
        "public.jpeg" | "jpg" | "jpeg" => (FormatKind::LossyJpeg, "JPEG".to_owned()),
        "public.heic" | "public.heif" | "heic" | "heif" => {
            (FormatKind::LossyHeic, "HEIC".to_owned())
        }
        "public.avif" | "avif" => (FormatKind::LossyAvif, "AVIF".to_owned()),
        "public.jpeg-xl" | "jxl" => (FormatKind::LossyJxl, "JXL".to_owned()),
        "org.webmproject.webp" | "webp" => {
            if is_lossless_webp(path) {
                (FormatKind::LosslessHigh, "WebP (Lossless)".to_owned())
            } else {
                (FormatKind::LossyWebp, "WebP".to_owned())
            }
        }
        "com.compuserve.gif" | "gif" => (FormatKind::Gif, "GIF".to_owned()),
        _ => (
            FormatKind::Other,
            if ext.is_empty() {
                "Image".to_owned()
            } else {
                ext.to_ascii_uppercase()
            },
        ),
    }
}

/// Sniff RIFF/WEBP chunk headers to distinguish lossless `VP8L` WebP from lossy `VP8 `,
/// skipping arbitrary-sized metadata chunks such as `ICCP`, `EXIF`, or `XMP `.
fn is_lossless_webp(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut riff = [0u8; 12];
    if file.read_exact(&mut riff).is_err() || &riff[0..4] != b"RIFF" || &riff[8..12] != b"WEBP" {
        return false;
    }
    let mut hdr = [0u8; 8];
    for _ in 0..16 {
        if file.read_exact(&mut hdr).is_err() {
            return false;
        }
        let tag = &hdr[0..4];
        if tag == b"VP8L" {
            return true;
        }
        if tag == b"VP8 " {
            return false;
        }
        let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let skip = i64::from(len) + i64::from(len & 1);
        if file.seek(SeekFrom::Current(skip)).is_err() {
            return false;
        }
    }
    false
}

fn decode_oriented_thumbnail(src: &CGImageSource, max_px: i32) -> Option<CFRetained<CGImage>> {
    unsafe {
        let idx = src.primary_image_index();
        let yes: &CFBoolean = CFBoolean::new(true);
        let size = CFNumber::new_i32(max_px);
        let opts: CFRetained<CFDictionary<CFString, CFType>> = CFDictionary::from_slices(
            &[
                kCGImageSourceCreateThumbnailFromImageAlways,
                kCGImageSourceThumbnailMaxPixelSize,
                kCGImageSourceCreateThumbnailWithTransform,
                kCGImageSourceShouldCacheImmediately,
            ],
            &[yes.as_ref(), size.as_ref(), yes.as_ref(), yes.as_ref()],
        );
        src.thumbnail_at_index(idx, Some(opts.as_ref()))
    }
}

fn decode_srgb_rgba(
    path: &Path,
    target_w: usize,
    target_h: usize,
    max_px: i32,
) -> Option<RgbaImage> {
    let src = open_source_uncached(path)?;
    let cg = decode_oriented_thumbnail(&src, max_px)?;
    rasterize_srgb_rgba(&cg, target_w, target_h)
}

/// Rasterize `image` into an exact `width × height` straight 8-bit sRGB RGBA buffer.
fn rasterize_srgb_rgba(image: &CGImage, width: usize, height: usize) -> Option<RgbaImage> {
    if width == 0 || height == 0 {
        return None;
    }
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let bpr = width.checked_mul(4)?;
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            bpr,
            Some(&*space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;
    let stride = CGBitmapContextGetBytesPerRow(Some(&ctx));
    if stride < bpr {
        return None;
    }
    CGContext::set_interpolation_quality(Some(&ctx), CGInterpolationQuality::High);
    CGContext::draw_image(
        Some(&ctx),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width as f64, height as f64),
        ),
        Some(image),
    );
    let ptr = CGBitmapContextGetData(Some(&ctx)) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let total_bytes = stride.checked_mul(height)?;
    let raw = unsafe { std::slice::from_raw_parts(ptr, total_bytes) };
    let mut data = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = &raw[y * stride..y * stride + bpr];
        for px in row.chunks_exact(4) {
            let a = px[3];
            match a {
                0 => data.extend_from_slice(&[0, 0, 0, 0]),
                255 => data.extend_from_slice(&[px[0], px[1], px[2], 255]),
                _ => data.extend_from_slice(&[
                    edit::unpremultiply_channel(px[0], a),
                    edit::unpremultiply_channel(px[1], a),
                    edit::unpremultiply_channel(px[2], a),
                    a,
                ]),
            }
        }
    }
    Some(RgbaImage::new(width, height, data))
}

/// Decode an oriented preview `CGImage` capped at `max_px` for the duplicate review UI.
pub fn decode_preview_image(path: &Path, max_px: i32) -> Option<CFRetained<CGImage>> {
    objc2::rc::autoreleasepool(|_| {
        let src = open_source_uncached(path)?;
        decode_oriented_thumbnail(&src, max_px)
    })
}

/// Render an amplified (×4) visual pixel-difference preview between `a` and `b`
/// so the user can visually confirm that near-identical matches have no semantic edits.
pub fn render_diff_preview(a: &CGImage, b: &CGImage, max_px: usize) -> Option<CFRetained<CGImage>> {
    let wa = CGImage::width(Some(a));
    let ha = CGImage::height(Some(a));
    if wa == 0 || ha == 0 {
        return None;
    }
    let long = wa.max(ha);
    let (w, h) = if long <= max_px {
        (wa, ha)
    } else {
        let scale = max_px as f64 / long as f64;
        (
            ((wa as f64 * scale).round() as usize).max(1),
            ((ha as f64 * scale).round() as usize).max(1),
        )
    };
    let ra = rasterize_srgb_rgba(a, w, h)?;
    let rb = rasterize_srgb_rgba(b, w, h)?;

    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let bpr = w.checked_mul(4)?;
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            w,
            h,
            8,
            bpr,
            Some(&*space),
            CGImageAlphaInfo::NoneSkipLast.0,
        )
    }?;
    let stride = CGBitmapContextGetBytesPerRow(Some(&ctx));
    let ptr = CGBitmapContextGetData(Some(&ctx)).cast::<u8>();
    if ptr.is_null() || stride < bpr {
        return None;
    }
    let out = unsafe { std::slice::from_raw_parts_mut(ptr, stride * h) };
    for y in 0..h {
        let dst_row = &mut out[y * stride..y * stride + bpr];
        for x in 0..w {
            let src_o = (y * w + x) * 4;
            let dst_o = x * 4;
            let dr = ra.data[src_o].abs_diff(rb.data[src_o]);
            let dg = ra.data[src_o + 1].abs_diff(rb.data[src_o + 1]);
            let db = ra.data[src_o + 2].abs_diff(rb.data[src_o + 2]);
            let da = ra.data[src_o + 3].abs_diff(rb.data[src_o + 3]);
            // Amplify ×4 and blend subtle grayscale context so unchanged areas stay dark and readable.
            let base = ((u16::from(ra.data[src_o])
                + u16::from(ra.data[src_o + 1])
                + u16::from(ra.data[src_o + 2]))
                / 18) as u8;
            dst_row[dst_o] = base.saturating_add(dr.max(da).saturating_mul(4));
            dst_row[dst_o + 1] = base.saturating_add(dg.saturating_mul(4));
            dst_row[dst_o + 2] = base.saturating_add(db.saturating_mul(4));
            dst_row[dst_o + 3] = 255;
        }
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_graphics::kCGColorSpaceDisplayP3;
    use objc2_image_io::{kCGImageDestinationLossyCompressionQuality, CGImageDestination};

    /// Generate a rich multi-frequency 8-bit sRGB RGBA synthetic photo (smooth gradients,
    /// sharp geometric edges, fine patterns, and varied colors).
    fn make_photo_rgba(w: usize, h: usize) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            let fy = y as f64 / h as f64;
            for x in 0..w {
                let fx = x as f64 / w as f64;
                // Sky-to-ground gradient + hills + architectural rectangle + fine foliage waves.
                let hill = 0.55 + 0.12 * (fx * 7.5).sin() + 0.04 * (fx * 23.0).cos();
                let (mut r, mut g, mut b) = if fy < hill {
                    let sky = (fy / hill).clamp(0.0, 1.0);
                    (
                        70.0 + sky * 130.0 + 18.0 * (fx * 11.0).cos(),
                        115.0 + sky * 95.0 + 12.0 * (fy * 19.0).sin(),
                        190.0 + (1.0 - sky) * 55.0,
                    )
                } else {
                    let ground = ((fy - hill) / (1.0 - hill)).clamp(0.0, 1.0);
                    let tex = (fx * 41.0).sin() * (fy * 37.0).cos() * 28.0;
                    (
                        55.0 + ground * 85.0 + tex,
                        105.0 + (1.0 - ground) * 65.0 + tex * 0.8,
                        45.0 + ground * 40.0 + tex * 0.4,
                    )
                };
                // Distinct warm building silhouette on the right.
                if (0.62..0.82).contains(&fx) && (0.32..0.72).contains(&fy) {
                    r = 185.0 + 25.0 * (fy * 30.0).sin();
                    g = 115.0 + 18.0 * (fx * 40.0).cos();
                    b = 85.0;
                    // Windows
                    let wx = ((fx - 0.62) * 30.0) as usize;
                    let wy = ((fy - 0.32) * 24.0) as usize;
                    if wx % 2 == 1 && wy % 2 == 1 {
                        r = 240.0;
                        g = 225.0;
                        b = 150.0;
                    }
                }
                // Bright sun circle on upper left.
                if (fx - 0.22).hypot(fy - 0.22) < 0.08 {
                    r = 250.0;
                    g = 225.0;
                    b = 120.0;
                }
                let o = (y * w + x) * 4;
                buf[o] = r.clamp(0.0, 255.0) as u8;
                buf[o + 1] = g.clamp(0.0, 255.0) as u8;
                buf[o + 2] = b.clamp(0.0, 255.0) as u8;
                buf[o + 3] = 255;
            }
        }
        buf
    }

    fn cg_from_rgba(rgba: &[u8], w: usize, h: usize, p3: bool) -> CFRetained<CGImage> {
        let space = CGColorSpace::with_name(Some(unsafe {
            if p3 {
                kCGColorSpaceDisplayP3
            } else {
                kCGColorSpaceSRGB
            }
        }))
        .unwrap();
        let bpr = w * 4;
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                w,
                h,
                8,
                bpr,
                Some(&*space),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .unwrap();
        let stride = CGBitmapContextGetBytesPerRow(Some(&ctx));
        let ptr = CGBitmapContextGetData(Some(&ctx)) as *mut u8;
        let dst = unsafe { std::slice::from_raw_parts_mut(ptr, stride * h) };
        for y in 0..h {
            for x in 0..w {
                let s = (y * w + x) * 4;
                let d = y * stride + x * 4;
                let a = u32::from(rgba[s + 3]);
                dst[d] = ((u32::from(rgba[s]) * a + 127) / 255) as u8;
                dst[d + 1] = ((u32::from(rgba[s + 1]) * a + 127) / 255) as u8;
                dst[d + 2] = ((u32::from(rgba[s + 2]) * a + 127) / 255) as u8;
                dst[d + 3] = rgba[s + 3];
            }
        }
        CGBitmapContextCreateImage(Some(&ctx)).unwrap()
    }

    fn write_cg(
        img: &CGImage,
        path: &Path,
        uti: &str,
        quality: Option<f64>,
        orientation: Option<i32>,
    ) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let url = CFURL::from_file_path(path).unwrap();
        unsafe {
            let dest =
                CGImageDestination::with_url(&url, &CFString::from_str(uti), 1, None).unwrap();
            let mut keys: Vec<&CFString> = Vec::new();
            let mut vals: Vec<CFRetained<CFType>> = Vec::new();
            if let Some(q) = quality {
                keys.push(kCGImageDestinationLossyCompressionQuality);
                vals.push(CFNumber::new_f64(q).into());
            }
            if let Some(o) = orientation {
                keys.push(kCGImagePropertyOrientation);
                vals.push(CFNumber::new_i32(o).into());
            }
            if keys.is_empty() {
                dest.add_image(img, None);
            } else {
                let val_refs: Vec<&CFType> = vals.iter().map(|v| v.as_ref()).collect();
                let props: CFRetained<CFDictionary<CFString, CFType>> =
                    CFDictionary::from_slices(&keys, &val_refs);
                dest.add_image(img, Some(props.as_opaque()));
            }
            assert!(dest.finalize(), "failed to encode {}", path.display());
        }
    }

    fn write_webp(rgba: &[u8], w: u32, h: u32, quality: f32, path: &Path) {
        let enc = webp::Encoder::from_rgba(rgba, w, h);
        let mem = enc.encode(quality);
        std::fs::write(path, &*mem).unwrap();
    }

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blickli-dedup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn scan_dir(dir: &Path, mode: DedupMode) -> DedupResult {
        let files = collect_folder_images(dir, true, |_| false);
        let cancel = AtomicBool::new(false);
        scan_duplicates(&files, mode, Some(dir.to_path_buf()), &cancel, |_| {})
    }

    #[test]
    fn exact_mode_finds_byte_duplicates_including_animated_gif_and_keeps_original() {
        let dir = make_temp_dir("exact-mode");
        let base = cg_from_rgba(&make_photo_rgba(240, 180), 240, 180, false);
        let orig = dir.join("photo.jpg");
        write_cg(&base, &orig, "public.jpeg", Some(0.90), None);
        let bytes = std::fs::read(&orig).unwrap();
        std::fs::write(dir.join("photo copy.jpg"), &bytes).unwrap();
        std::fs::create_dir_all(dir.join("backup")).unwrap();
        std::fs::write(dir.join("backup/photo (1).jpg"), &bytes).unwrap();
        // Lower-quality re-encode should NOT match in ExactOnly mode.
        write_cg(
            &base,
            &dir.join("reencoded.jpg"),
            "public.jpeg",
            Some(0.75),
            None,
        );

        // Animated GIF exact copies ARE found in ExactOnly mode.
        std::fs::write(dir.join("anim.gif"), crate::e2e::ANIMATED_GIF).unwrap();
        std::fs::write(dir.join("anim copy.gif"), crate::e2e::ANIMATED_GIF).unwrap();

        let res = scan_dir(&dir, DedupMode::ExactOnly);
        assert_eq!(res.groups.len(), 2);
        let photo_group = res
            .groups
            .iter()
            .find(|g| g.items.len() == 3)
            .expect("3 exact photo copies");
        assert_eq!(photo_group.kind, MatchKind::Exact);
        assert_eq!(photo_group.items[0].meta.path, orig);
        assert!(photo_group.items[0].keep);
        assert!(!photo_group.items[1].keep);
        assert!(!photo_group.items[2].keep);

        let anim_group = res
            .groups
            .iter()
            .find(|g| g.items.len() == 2)
            .expect("2 exact animated GIF copies");
        assert_eq!(anim_group.items[0].meta.path, dir.join("anim.gif"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn near_identical_groups_recompressed_converted_resized_and_keeps_best_quality() {
        let dir = make_temp_dir("near-tp");
        let rgba = make_photo_rgba(640, 480);
        let full = cg_from_rgba(&rgba, 640, 480, false);
        let half = edit::resize_cg(&full, 320, 240).unwrap();

        let master_png = dir.join("master.png");
        let master_tiff = dir.join("master.tiff");
        let master_bmp = dir.join("master.bmp");
        let jpg_hi = dir.join("copy_q92.jpg");
        let jpg_lo = dir.join("copy_q75.jpg");
        let webp_copy = dir.join("copy_webp.webp");
        let half_jpg = dir.join("small_half.jpg");
        let half_jpg_dup = dir.join("small_half copy.jpg");

        write_cg(&full, &master_png, "public.png", None, None);
        write_cg(&full, &master_tiff, "public.tiff", None, None);
        write_cg(&full, &master_bmp, "com.microsoft.bmp", None, None);
        write_cg(&full, &jpg_hi, "public.jpeg", Some(0.92), None);
        write_cg(&full, &jpg_lo, "public.jpeg", Some(0.75), None);
        write_webp(&rgba, 640, 480, 82.0, &webp_copy);
        write_cg(&half, &half_jpg, "public.jpeg", Some(0.82), None);
        std::fs::copy(&half_jpg, &half_jpg_dup).unwrap();

        let res = scan_dir(&dir, DedupMode::ExactAndNearIdentical);
        assert_eq!(
            res.groups.len(),
            1,
            "all 8 variants must merge into 1 group: {:#?}",
            res.groups
        );
        let g = &res.groups[0];
        assert_eq!(g.items.len(), 8);
        assert!(g.items[0].meta.format == FormatKind::LosslessHigh);
        assert!(g.items[0].keep);
        assert_eq!(g.trash_count(), 7);

        // Lossy-only subset: high-res Q92 must beat Q75 and downscaled half-res.
        let dir_lossy = make_temp_dir("near-lossy");
        let l_q92 = dir_lossy.join("photo_q92.jpg");
        let l_q75 = dir_lossy.join("photo_q75.jpg");
        let l_half = dir_lossy.join("photo_half.jpg");
        write_cg(&full, &l_q92, "public.jpeg", Some(0.92), None);
        write_cg(&full, &l_q75, "public.jpeg", Some(0.75), None);
        write_cg(&half, &l_half, "public.jpeg", Some(0.85), None);
        let res_lossy = scan_dir(&dir_lossy, DedupMode::ExactAndNearIdentical);
        assert_eq!(res_lossy.groups.len(), 1);
        assert_eq!(res_lossy.groups[0].items.len(), 3);
        assert_eq!(res_lossy.groups[0].items[0].meta.path, l_q92);

        // Higher-resolution JPEG must beat lower-resolution lossless PNG.
        let dir_res = make_temp_dir("near-res-vs-lossless");
        let r_jpg = dir_res.join("full.jpg");
        let r_small_png = dir_res.join("small.png");
        write_cg(&full, &r_jpg, "public.jpeg", Some(0.90), None);
        write_cg(&half, &r_small_png, "public.png", None, None);
        let res_dim = scan_dir(&dir_res, DedupMode::ExactAndNearIdentical);
        assert_eq!(res_dim.groups.len(), 1);
        assert_eq!(res_dim.groups[0].items[0].meta.path, r_jpg);

        // Display P3 image properly color-converted to sRGB must match.
        let dir_p3 = make_temp_dir("near-p3");
        let p3_img = cg_from_rgba(&rgba, 640, 480, true);
        let p3_path = dir_p3.join("wide.png");
        let srgb_path = dir_p3.join("srgb.jpg");
        write_cg(&p3_img, &p3_path, "public.png", None, None);
        let srgb_converted = rasterize_srgb_rgba(&p3_img, 640, 480).unwrap();
        let srgb_cg = cg_from_rgba(&srgb_converted.data, 640, 480, false);
        write_cg(&srgb_cg, &srgb_path, "public.jpeg", Some(0.90), None);
        let res_p3 = scan_dir(&dir_p3, DedupMode::ExactAndNearIdentical);
        assert_eq!(res_p3.groups.len(), 1);
        assert_eq!(res_p3.groups[0].items[0].meta.path, p3_path);

        // EXIF-oriented JPEG vs physically upright PNG of the exact same photo must match.
        let dir_rot = make_temp_dir("near-exif-rot");
        let upright_bytes = make_photo_rgba(320, 240);
        let upright_cg = cg_from_rgba(&upright_bytes, 320, 240, false);
        let inv6 = blickli_core::Orientation::from_exif(6).inverse();
        let stored_cg = edit::draw_oriented(&upright_cg, inv6, None).unwrap();
        let upright_png = dir_rot.join("upright.png");
        let exif6_jpg = dir_rot.join("exif6.jpg");
        write_cg(&upright_cg, &upright_png, "public.png", None, None);
        write_cg(&stored_cg, &exif6_jpg, "public.jpeg", Some(0.92), Some(6));
        let res_rot = scan_dir(&dir_rot, DedupMode::ExactAndNearIdentical);
        assert_eq!(res_rot.groups.len(), 1);
        assert_eq!(res_rot.groups[0].items[0].meta.path, upright_png);

        for d in [dir, dir_lossy, dir_res, dir_p3, dir_rot] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn zero_false_positives_across_adversarial_near_misses() {
        let dir = make_temp_dir("zero-fp");
        let w = 640usize;
        let h = 480usize;
        let base_rgba = make_photo_rgba(w, h);
        let base_cg = cg_from_rgba(&base_rgba, w, h, false);
        write_cg(&base_cg, &dir.join("00_base.png"), "public.png", None, None);

        // 1. Localized blink / expression edit (28×20 region altered).
        let mut blink = base_rgba.clone();
        for y in 180..200 {
            for x in 280..308 {
                let o = (y * w + x) * 4;
                blink[o] = 240;
                blink[o + 1] = 40;
                blink[o + 2] = 40;
            }
        }
        write_cg(
            &cg_from_rgba(&blink, w, h, false),
            &dir.join("01_blink.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 2. Corner watermark / badge added (44×18 region).
        let mut watermark = base_rgba.clone();
        for y in (h - 28)..(h - 10) {
            for x in (w - 56)..(w - 12) {
                let o = (y * w + x) * 4;
                watermark[o] = 250;
                watermark[o + 1] = 250;
                watermark[o + 2] = 250;
            }
        }
        write_cg(
            &cg_from_rgba(&watermark, w, h, false),
            &dir.join("02_watermark.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 3. Same-size lossless PNG screenshot with tiny 10×8 clock-digit edit in top-right!
        let mut clock_edit = base_rgba.clone();
        for y in 4..12 {
            for x in (w - 18)..(w - 8) {
                let o = (y * w + x) * 4;
                clock_edit[o] = 255 - clock_edit[o];
                clock_edit[o + 1] = 255 - clock_edit[o + 1];
                clock_edit[o + 2] = 255 - clock_edit[o + 2];
            }
        }
        write_cg(
            &cg_from_rgba(&clock_edit, w, h, false),
            &dir.join("03_clock_png.png"),
            "public.png",
            None,
            None,
        );

        // 4. Camera pan / burst shift by 10px (~1.5%).
        let mut panned = base_rgba.clone();
        for y in 0..h {
            for x in 0..w {
                let sx = (x + 10).min(w - 1);
                let dst = (y * w + x) * 4;
                let src = (y * w + sx) * 4;
                panned[dst..dst + 4].copy_from_slice(&base_rgba[src..src + 4]);
            }
        }
        write_cg(
            &cg_from_rgba(&panned, w, h, false),
            &dir.join("04_pan.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 5. Horizontal edge crop (5%).
        let cropped = edit::draw_oriented(
            &base_cg,
            blickli_core::Orientation::UP,
            Some(edit::CropRect {
                x: 0.0,
                y: 0.0,
                width: 0.95,
                height: 1.0,
            }),
        )
        .unwrap();
        write_cg(
            &cropped,
            &dir.join("05_edge_crop.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 6. Aspect-preserving zoomed-in center crop (8%).
        let zoomed = edit::draw_oriented_scaled(
            &base_cg,
            blickli_core::Orientation::UP,
            Some((w, h)),
            Some(edit::CropRect {
                x: 0.04,
                y: 0.04,
                width: 0.92,
                height: 0.92,
            }),
        )
        .unwrap();
        write_cg(
            &zoomed,
            &dir.join("06_zoom_crop.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 7. Horizontal flip.
        let flipped = edit::draw_oriented(
            &base_cg,
            blickli_core::Orientation::from_view(0, true),
            None,
        )
        .unwrap();
        write_cg(
            &flipped,
            &dir.join("07_flipped.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 8. 180-degree rotation.
        let rot180 = edit::draw_oriented(
            &base_cg,
            blickli_core::Orientation::from_view(180, false),
            None,
        )
        .unwrap();
        write_cg(
            &rot180,
            &dir.join("08_rot180.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 9. Brightness / exposure boost (+14).
        let mut brighter = base_rgba.clone();
        for px in brighter.chunks_exact_mut(4) {
            px[0] = px[0].saturating_add(14);
            px[1] = px[1].saturating_add(14);
            px[2] = px[2].saturating_add(14);
        }
        write_cg(
            &cg_from_rgba(&brighter, w, h, false),
            &dir.join("09_brighter.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 10. Warm color filter (+12 R, -10 B).
        let mut warm = base_rgba.clone();
        for px in warm.chunks_exact_mut(4) {
            px[0] = px[0].saturating_add(12);
            px[2] = px[2].saturating_sub(10);
        }
        write_cg(
            &cg_from_rgba(&warm, w, h, false),
            &dir.join("10_warm.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 11. Transparent cutout PNG vs opaque base.
        let mut cutout = base_rgba.clone();
        for y in 0..80 {
            for x in 0..80 {
                cutout[(y * w + x) * 4 + 3] = 0;
            }
        }
        write_cg(
            &cg_from_rgba(&cutout, w, h, false),
            &dir.join("11_cutout.png"),
            "public.png",
            None,
            None,
        );

        // 12. Animated GIF vs static frame-0 PNG & different second-frame animated GIF.
        std::fs::write(dir.join("12_anim_a.gif"), crate::e2e::ANIMATED_GIF).unwrap();
        let mut anim_b = crate::e2e::ANIMATED_GIF.to_vec();
        // Change palette entry 1 (frame 2 color) from white to red.
        anim_b[16] = 0xFF;
        anim_b[17] = 0x00;
        anim_b[18] = 0x00;
        std::fs::write(dir.join("13_anim_b.gif"), &anim_b).unwrap();
        // Static 1×1 black PNG matching frame 0 of ANIMATED_GIF.
        let black_1x1 = cg_from_rgba(&[0, 0, 0, 255], 1, 1, false);
        write_cg(
            &black_1x1,
            &dir.join("14_still_frame0.png"),
            "public.png",
            None,
            None,
        );

        // 15. Subtle 4px horizontal camera pan (~0.6% shift).
        let mut subtle_pan = base_rgba.clone();
        for y in 0..h {
            for x in 0..w {
                let sx = (x + 4).min(w - 1);
                let dst = (y * w + x) * 4;
                let src = (y * w + sx) * 4;
                subtle_pan[dst..dst + 4].copy_from_slice(&base_rgba[src..src + 4]);
            }
        }
        write_cg(
            &cg_from_rgba(&subtle_pan, w, h, false),
            &dir.join("15_subtle_pan.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 16. Subtle tiny localized JPEG edit (16×14px).
        let mut tiny_blink = base_rgba.clone();
        for y in 180..194 {
            for x in 280..296 {
                let o = (y * w + x) * 4;
                tiny_blink[o] = tiny_blink[o].saturating_add(95);
                tiny_blink[o + 1] = tiny_blink[o + 1].saturating_sub(75);
            }
        }
        write_cg(
            &cg_from_rgba(&tiny_blink, w, h, false),
            &dir.join("16_tiny_blink.jpg"),
            "public.jpeg",
            Some(0.85),
            None,
        );

        // 17. Subtle contrast S-curve (mean unchanged, darks darker and lights brighter).
        let mut contrast = base_rgba.clone();
        for px in contrast.chunks_exact_mut(4) {
            for ch in px.iter_mut().take(3) {
                let v = f64::from(*ch);
                let centered = (v - 128.0) * 1.18 + 128.0;
                *ch = centered.clamp(0.0, 255.0) as u8;
            }
        }
        write_cg(
            &cg_from_rgba(&contrast, w, h, false),
            &dir.join("17_contrast.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        // 18. Gentle warm tint (+6 R, -6 B).
        let mut gentle_warm = base_rgba.clone();
        for px in gentle_warm.chunks_exact_mut(4) {
            px[0] = px[0].saturating_add(6);
            px[2] = px[2].saturating_sub(6);
        }
        write_cg(
            &cg_from_rgba(&gentle_warm, w, h, false),
            &dir.join("18_gentle_warm.jpg"),
            "public.jpeg",
            Some(0.90),
            None,
        );

        let res = scan_dir(&dir, DedupMode::ExactAndNearIdentical);
        assert!(
            res.groups.is_empty(),
            "ZERO false positives required, but found groups: {:#?}",
            res.groups
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_hd_screenshot_catches_real_copies_and_rejects_tiny_clock_edit() {
        let dir = make_temp_dir("full-hd");
        let w = 1920usize;
        let h = 1080usize;
        let base_rgba = make_photo_rgba(w, h);
        let base_cg = cg_from_rgba(&base_rgba, w, h, false);
        let half_cg = edit::resize_cg(&base_cg, 960, 540).unwrap();

        let png = dir.join("screen.png");
        let jpg_full = dir.join("screen_q85.jpg");
        let jpg_half = dir.join("screen_half.jpg");
        write_cg(&base_cg, &png, "public.png", None, None);
        write_cg(&base_cg, &jpg_full, "public.jpeg", Some(0.85), None);
        write_cg(&half_cg, &jpg_half, "public.jpeg", Some(0.80), None);

        // Tiny 48×24 menu-bar clock change on a 1920×1080 JPEG AND a 2×2 pixel edit on a PNG.
        let mut clock_jpg = base_rgba.clone();
        for y in 8..32 {
            for x in (w - 64)..(w - 16) {
                let o = (y * w + x) * 4;
                clock_jpg[o] = 255 - clock_jpg[o];
                clock_jpg[o + 1] = 255 - clock_jpg[o + 1];
                clock_jpg[o + 2] = 255 - clock_jpg[o + 2];
            }
        }
        let clock_jpg_path = dir.join("screen_clock_changed.jpg");
        write_cg(
            &cg_from_rgba(&clock_jpg, w, h, false),
            &clock_jpg_path,
            "public.jpeg",
            Some(0.88),
            None,
        );

        let mut tiny_png = base_rgba.clone();
        for y in 10..12 {
            for x in 10..12 {
                let o = (y * w + x) * 4;
                tiny_png[o] = 255 - tiny_png[o];
            }
        }
        let tiny_png_path = dir.join("screen_2px_edit.png");
        write_cg(
            &cg_from_rgba(&tiny_png, w, h, false),
            &tiny_png_path,
            "public.png",
            None,
            None,
        );

        let res = scan_dir(&dir, DedupMode::ExactAndNearIdentical);
        assert_eq!(
            res.groups.len(),
            1,
            "only true duplicates should group: {:#?}",
            res.groups
        );
        let paths: HashSet<PathBuf> = res.groups[0]
            .items
            .iter()
            .map(|i| i.meta.path.clone())
            .collect();
        assert_eq!(res.groups[0].items[0].meta.path, png);
        assert!(paths.contains(&jpg_full));
        assert!(paths.contains(&jpg_half));
        assert!(
            !paths.contains(&clock_jpg_path),
            "clock-changed JPEG must not match"
        );
        assert!(
            !paths.contains(&tiny_png_path),
            "2px-edited PNG must not match"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_preview_renders_aligned_image() {
        let a = cg_from_rgba(&make_photo_rgba(320, 240), 320, 240, false);
        let b = edit::resize_cg(&a, 160, 120).unwrap();
        let diff = render_diff_preview(&a, &b, 200).expect("renders diff");
        assert_eq!(CGImage::width(Some(&diff)), 200);
        assert_eq!(CGImage::height(Some(&diff)), 150);
    }
}
