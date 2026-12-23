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
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_graphics::{CGImage, CGImageAlphaInfo, CGInterpolationQuality};
use objc2_image_io::{
    kCGImagePropertyDepth, kCGImagePropertyExifDateTimeDigitized,
    kCGImagePropertyExifDateTimeOriginal, kCGImagePropertyExifDictionary,
    kCGImagePropertyExifExposureTime, kCGImagePropertyExifFNumber, kCGImagePropertyExifFocalLength,
    kCGImagePropertyExifISOSpeedRatings, kCGImagePropertyExifLensModel,
    kCGImagePropertyGPSDictionary, kCGImagePropertyProfileName, kCGImagePropertyTIFFCompression,
    kCGImagePropertyTIFFDictionary, kCGImagePropertyTIFFMake, kCGImagePropertyTIFFModel,
    CGImageSource,
};

use crate::bitmap::{self, Bitmap};
use crate::decoder::{
    decode_upright, integer, open_source_uncached, shown_dimensions, source_properties,
    sub_dictionary, text, Properties,
};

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
        // Only duplicate groups need metadata. Read one header per distinct file
        // and keep the compact indices local to grouping.
        let needed: Vec<_> = exact_clusters.iter().map(|cluster| cluster[0]).collect();
        let mut headers = read_metadata_batch(files, &needed, cancel);
        let mut metadata = Vec::new();
        let mut clusters = Vec::with_capacity(exact_clusters.len());
        for cluster in exact_clusters {
            if cancel.load(Ordering::Acquire) {
                return DedupResult::empty(scanned, mode, root, true);
            }
            let start = metadata.len();
            let header = headers.remove(&cluster[0]).unwrap();
            metadata.push(header);
            for &idx in &cluster[1..] {
                metadata.push(copy_metadata(&metadata[start], &files[idx].0));
            }
            clusters.push((start..metadata.len()).collect());
        }
        let groups = build_duplicate_groups(&metadata, &clusters, &[], root.as_deref());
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

    for cluster in &exact_clusters {
        for &idx in &cluster[1..] {
            let meta = copy_metadata(&rep_meta_map[&cluster[0]], &files[idx].0);
            rep_meta_map.insert(idx, meta);
        }
    }
    let all_meta: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(i, (path, size))| {
            rep_meta_map
                .remove(&i)
                .unwrap_or_else(|| ImageMetadata::fallback(path.clone(), *size))
        })
        .collect();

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

fn copy_metadata(source: &ImageMetadata, path: &Path) -> ImageMetadata {
    let modified = std::fs::symlink_metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .unwrap_or(UNIX_EPOCH);
    ImageMetadata {
        path: path.to_path_buf(),
        modified,
        ..source.clone()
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
    let Some(cg) = decode_upright(&src, 128) else {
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
    let frames = unsafe { src.count() }.max(1);
    let basic = ImageMetadata {
        frames,
        ..ImageMetadata::fallback(path.to_path_buf(), size)
    };
    let Some(props) = source_properties(src) else {
        return basic;
    };
    unsafe {
        let uti = src.r#type().map(|t| t.to_string()).unwrap_or_default();
        let compression = sub_dictionary(&props, kCGImagePropertyTIFFDictionary)
            .and_then(|tiff| integer(&tiff, kCGImagePropertyTIFFCompression));
        let (format, format_name) = classify_format(&uti, path, compression);
        let (width, height) = shown_dimensions(&props)
            .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)))
            .unwrap_or((0, 0));
        let has_wide_gamut = text(&props, kCGImagePropertyProfileName).is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            ["p3", "2020", "adobe rgb", "prophoto"]
                .iter()
                .any(|gamut| name.contains(gamut))
        });
        ImageMetadata {
            width,
            height,
            bit_depth: integer(&props, kCGImagePropertyDepth).map_or(8, |d| d.clamp(1, 32) as u8),
            format,
            format_name,
            has_exif: has_meaningful_exif(&props),
            has_wide_gamut,
            ..basic
        }
    }
}

/// Whether a camera or a location is on record, rather than only an editor's bookkeeping.
fn has_meaningful_exif(props: &Properties) -> bool {
    unsafe {
        let has_any = |dictionary, keys: &[&CFString]| {
            sub_dictionary(props, dictionary)
                .is_some_and(|dict| keys.iter().any(|key| dict.get(key).is_some()))
        };
        props.get(kCGImagePropertyGPSDictionary).is_some()
            || has_any(
                kCGImagePropertyExifDictionary,
                &[
                    kCGImagePropertyExifDateTimeOriginal,
                    kCGImagePropertyExifDateTimeDigitized,
                    kCGImagePropertyExifLensModel,
                    kCGImagePropertyExifExposureTime,
                    kCGImagePropertyExifFNumber,
                    kCGImagePropertyExifISOSpeedRatings,
                    kCGImagePropertyExifFocalLength,
                ],
            )
            || has_any(
                kCGImagePropertyTIFFDictionary,
                &[kCGImagePropertyTIFFMake, kCGImagePropertyTIFFModel],
            )
    }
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

fn decode_srgb_rgba(
    path: &Path,
    target_w: usize,
    target_h: usize,
    max_px: i32,
) -> Option<RgbaImage> {
    let src = open_source_uncached(path)?;
    let cg = decode_upright(&src, max_px)?;
    rasterize_srgb_rgba(&cg, target_w, target_h)
}

/// Rasterize `image` into an exact `width × height` straight 8-bit sRGB RGBA buffer.
fn rasterize_srgb_rgba(image: &CGImage, width: usize, height: usize) -> Option<RgbaImage> {
    let layout = CGImageAlphaInfo::PremultipliedLast;
    let mut bitmap = Bitmap::new(width, height, bitmap::srgb(), layout)?;
    bitmap.draw(image, CGInterpolationQuality::High);
    let mut data = Vec::with_capacity(width * height * 4);
    bitmap
        .rows()
        .flat_map(|row| row.chunks_exact(4))
        .for_each(|px| data.extend_from_slice(&bitmap::unpremultiply(px)));
    Some(RgbaImage::new(width, height, data))
}

/// Decode an oriented preview `CGImage` capped at `max_px` for the duplicate review UI.
pub fn decode_preview_image(path: &Path, max_px: i32) -> Option<CFRetained<CGImage>> {
    objc2::rc::autoreleasepool(|_| {
        let src = open_source_uncached(path)?;
        decode_upright(&src, max_px)
    })
}

/// Render an amplified (×4) visual pixel-difference preview between `a` and `b`
/// so the user can visually confirm that near-identical matches have no semantic edits.
pub fn render_diff_preview(a: &CGImage, b: &CGImage, max_px: usize) -> Option<CFRetained<CGImage>> {
    let (wa, ha) = bitmap::size(a);
    if wa == 0 || ha == 0 {
        return None;
    }
    let scale = (max_px as f64 / wa.max(ha) as f64).min(1.0);
    let w = ((wa as f64 * scale).round() as usize).max(1);
    let h = ((ha as f64 * scale).round() as usize).max(1);
    let ra = rasterize_srgb_rgba(a, w, h)?;
    let rb = rasterize_srgb_rgba(b, w, h)?;

    let mut diff = Bitmap::new(w, h, bitmap::srgb(), CGImageAlphaInfo::NoneSkipLast)?;
    let pixels = ra.data.chunks_exact(4).zip(rb.data.chunks_exact(4));
    let out = diff.rows_mut().flat_map(|row| row.chunks_exact_mut(4));
    for (out, (pa, pb)) in out.zip(pixels) {
        // Amplify ×4 and blend subtle grayscale context so unchanged areas stay dark and readable.
        let base = (pa[..3].iter().map(|&v| u16::from(v)).sum::<u16>() / 18) as u8;
        let amplified = |channel: usize| pa[channel].abs_diff(pb[channel]).saturating_mul(4);
        out[0] = base.saturating_add(amplified(0).max(amplified(3)));
        out[1] = base.saturating_add(amplified(1));
        out[2] = base.saturating_add(amplified(2));
        out[3] = 255;
    }
    diff.image()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::{self, CropRect};
    use crate::testing::{
        alpha_image, edited, image, panned, pixels, recolored, write_image, TempDir,
    };
    use blickli_core::Orientation;
    use objc2_core_graphics::{kCGColorSpaceDisplayP3, CGColorSpace};

    /// Generate a rich multi-frequency 8-bit sRGB RGBA synthetic photo (smooth gradients,
    /// sharp geometric edges, fine patterns, and varied colors).
    fn photo(w: usize, h: usize) -> RgbaImage {
        pixels(w, h, |x, y| {
            let (fx, fy) = (x as f64 / w as f64, y as f64 / h as f64);
            // Sky-to-ground gradient + hills + architectural rectangle + fine foliage waves.
            let hill = 0.55 + 0.12 * (fx * 7.5).sin() + 0.04 * (fx * 23.0).cos();
            let mut rgb = if fy < hill {
                let sky = (fy / hill).clamp(0.0, 1.0);
                [
                    70.0 + sky * 130.0 + 18.0 * (fx * 11.0).cos(),
                    115.0 + sky * 95.0 + 12.0 * (fy * 19.0).sin(),
                    190.0 + (1.0 - sky) * 55.0,
                ]
            } else {
                let ground = ((fy - hill) / (1.0 - hill)).clamp(0.0, 1.0);
                let tex = (fx * 41.0).sin() * (fy * 37.0).cos() * 28.0;
                [
                    55.0 + ground * 85.0 + tex,
                    105.0 + (1.0 - ground) * 65.0 + tex * 0.8,
                    45.0 + ground * 40.0 + tex * 0.4,
                ]
            };
            // A warm building with windows on the right.
            if (0.62..0.82).contains(&fx) && (0.32..0.72).contains(&fy) {
                let window = |start: f64, at: f64, per: f64| ((at - start) * per) as usize % 2 == 1;
                rgb = if window(0.62, fx, 30.0) && window(0.32, fy, 24.0) {
                    [240.0, 225.0, 150.0]
                } else {
                    [
                        185.0 + 25.0 * (fy * 30.0).sin(),
                        115.0 + 18.0 * (fx * 40.0).cos(),
                        85.0,
                    ]
                };
            }
            // A bright sun on the upper left.
            if (fx - 0.22).hypot(fy - 0.22) < 0.08 {
                rgb = [250.0, 225.0, 120.0];
            }
            let [r, g, b] = rgb.map(|v| v.clamp(0.0, 255.0) as u8);
            [r, g, b, 255]
        })
    }

    fn invert(px: &mut [u8]) {
        px[..3].iter_mut().for_each(|ch| *ch = 255 - *ch);
    }

    fn scan_dir(dir: &Path, mode: DedupMode) -> Vec<DuplicateGroup> {
        let files = blickli_core::collect_images(dir, true, |_| false);
        let cancel = AtomicBool::new(false);
        scan_duplicates(&files, mode, Some(dir.to_path_buf()), &cancel, |_| {}).groups
    }

    /// Scans for near-identical images and returns the only group, best image first.
    #[track_caller]
    fn only_group(dir: &Path) -> DuplicateGroup {
        let mut groups = scan_dir(dir, DedupMode::ExactAndNearIdentical);
        assert_eq!(groups.len(), 1, "expected one group: {groups:#?}");
        groups.remove(0)
    }

    #[test]
    fn exact_mode_finds_byte_duplicates_including_animated_gif_and_keeps_original() {
        let dir = TempDir::new("dedup-exact-mode");
        let base = alpha_image(&photo(240, 180));
        let original = dir.join("photo.jpg");
        write_image(&base, &original, 0.90);
        std::fs::create_dir(dir.join("backup")).unwrap();
        for copy in ["photo copy.jpg", "backup/photo (1).jpg"] {
            std::fs::copy(&original, dir.join(copy)).unwrap();
        }
        // A lower-quality copy is not byte-identical, so this mode leaves it out.
        write_image(&base, &dir.join("reencoded.jpg"), 0.75);
        for name in ["anim.gif", "anim copy.gif"] {
            std::fs::write(dir.join(name), crate::e2e::ANIMATED_GIF).unwrap();
        }

        let groups = scan_dir(&dir, DedupMode::ExactOnly);
        assert_eq!(groups.len(), 2);
        let group_of = |count: usize| groups.iter().find(|g| g.items.len() == count).unwrap();
        let photos = group_of(3);
        assert_eq!(photos.kind, MatchKind::Exact);
        assert_eq!(photos.items[0].meta.path, original);
        let keep: Vec<bool> = photos.items.iter().map(|item| item.keep).collect();
        assert_eq!(keep, [true, false, false]);
        assert_eq!(group_of(2).items[0].meta.path, dir.join("anim.gif"));
    }

    #[test]
    fn recompressed_converted_and_resized_copies_form_one_group() {
        let dir = TempDir::new("dedup-near");
        let rgba = photo(640, 480);
        let full = alpha_image(&rgba);
        let half = edit::resize_cg(&full, 320, 240).unwrap();
        for lossless in ["master.png", "master.tiff", "master.bmp"] {
            write_image(&full, &dir.join(lossless), 1.0);
        }
        write_image(&full, &dir.join("copy_q92.jpg"), 0.92);
        write_image(&full, &dir.join("copy_q75.jpg"), 0.75);
        let webp = webp::Encoder::from_rgba(&rgba.data, 640, 480).encode(82.0);
        std::fs::write(dir.join("copy_webp.webp"), &*webp).unwrap();
        write_image(&half, &dir.join("small_half.jpg"), 0.82);
        std::fs::copy(dir.join("small_half.jpg"), dir.join("small_half copy.jpg")).unwrap();

        let group = only_group(&dir);
        assert_eq!(group.items.len(), 8);
        assert_eq!(group.items[0].meta.format, FormatKind::LosslessHigh);
        assert!(group.items[0].keep);
        assert_eq!(group.trash_count(), 7);
    }

    #[test]
    fn the_best_copy_has_the_most_pixels_then_the_highest_quality() {
        let full = alpha_image(&photo(640, 480));
        let half = edit::resize_cg(&full, 320, 240).unwrap();

        let dir = TempDir::new("dedup-lossy");
        write_image(&full, &dir.join("photo_q92.jpg"), 0.92);
        write_image(&full, &dir.join("photo_q75.jpg"), 0.75);
        write_image(&half, &dir.join("photo_half.jpg"), 0.85);
        let group = only_group(&dir);
        assert_eq!(group.items.len(), 3);
        assert_eq!(group.items[0].meta.path, dir.join("photo_q92.jpg"));

        // More pixels beat a lossless format.
        let dir = TempDir::new("dedup-resolution");
        write_image(&full, &dir.join("full.jpg"), 0.90);
        write_image(&half, &dir.join("small.png"), 1.0);
        assert_eq!(only_group(&dir).items[0].meta.path, dir.join("full.jpg"));
    }

    #[test]
    fn a_wide_gamut_photo_matches_its_srgb_conversion() {
        let dir = TempDir::new("dedup-p3");
        let p3 = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceDisplayP3 }));
        let wide = image(&photo(640, 480), p3, CGImageAlphaInfo::PremultipliedLast);
        let converted = rasterize_srgb_rgba(&wide, 640, 480).unwrap();
        write_image(&wide, &dir.join("wide.png"), 1.0);
        write_image(&alpha_image(&converted), &dir.join("srgb.jpg"), 0.90);
        assert_eq!(only_group(&dir).items[0].meta.path, dir.join("wide.png"));
    }

    #[test]
    fn a_photo_on_its_side_matches_its_upright_copy() {
        let dir = TempDir::new("dedup-rotated");
        let upright = alpha_image(&photo(320, 240));
        let stored = Orientation::from_exif(6).inverse();
        let on_its_side = edit::draw_oriented(&upright, stored, None).unwrap();
        write_image(&upright, &dir.join("upright.png"), 1.0);
        write_image(&on_its_side, &dir.join("exif6.jpg"), 0.92);
        edit::write_orientation(&dir.join("exif6.jpg"), 6).unwrap();
        assert_eq!(only_group(&dir).items[0].meta.path, dir.join("upright.png"));
    }

    #[test]
    fn zero_false_positives_across_adversarial_near_misses() {
        let dir = TempDir::new("dedup-near-misses");
        let (w, h) = (640, 480);
        let base = photo(w, h);
        let base_cg = alpha_image(&base);
        write_image(&base_cg, &dir.join("base.png"), 1.0);

        let warmer = |red: u8, blue: u8| {
            recolored(&base, |px| {
                px[0] = px[0].saturating_add(red);
                px[2] = px[2].saturating_sub(blue);
            })
        };
        // Edits of the pixels themselves. The PNGs are lossless, the JPEGs also recompressed.
        let edits = [
            (
                "blink.jpg",
                edited(&base, 280..308, 180..200, |px| px[..3].copy_from_slice(&[240, 40, 40])),
            ),
            (
                "tiny_blink.jpg",
                edited(&base, 280..296, 180..194, |px| {
                    px[0] = px[0].saturating_add(95);
                    px[1] = px[1].saturating_sub(75);
                }),
            ),
            (
                "watermark.jpg",
                edited(&base, w - 56..w - 12, h - 28..h - 10, |px| px[..3].fill(250)),
            ),
            // One digit of a screenshot's clock.
            ("clock.png", edited(&base, w - 18..w - 8, 4..12, invert)),
            ("cutout.png", edited(&base, 0..80, 0..80, |px| px[3] = 0)),
            ("pan_10px.jpg", panned(&base, 10)),
            ("pan_4px.jpg", panned(&base, 4)),
            (
                "brighter.jpg",
                recolored(&base, |px| {
                    px[..3].iter_mut().for_each(|ch| *ch = ch.saturating_add(14));
                }),
            ),
            // The mean stays put: darks get darker and lights brighter.
            (
                "contrast.jpg",
                recolored(&base, |px| {
                    for ch in &mut px[..3] {
                        *ch = ((f64::from(*ch) - 128.0) * 1.18 + 128.0).clamp(0.0, 255.0) as u8;
                    }
                }),
            ),
            ("warm.jpg", warmer(12, 10)),
            ("slightly_warm.jpg", warmer(6, 6)),
        ];
        for (name, image) in &edits {
            let quality = if *name == "tiny_blink.jpg" { 0.85 } else { 0.90 };
            write_image(&alpha_image(image), &dir.join(name), quality);
        }

        // Crops and turns, drawn by Core Graphics.
        let edge_crop = CropRect {
            x: 0.0,
            y: 0.0,
            width: 0.95,
            height: 1.0,
        };
        let center_crop = CropRect {
            x: 0.04,
            y: 0.04,
            width: 0.92,
            height: 0.92,
        };
        let redraws = [
            ("edge_crop.jpg", Orientation::UP, None, Some(edge_crop)),
            ("zoom_crop.jpg", Orientation::UP, Some((w, h)), Some(center_crop)),
            ("flipped.jpg", Orientation::from_view(0, true), None, None),
            ("upside_down.jpg", Orientation::from_view(180, false), None, None),
        ];
        for (name, orientation, size, crop) in redraws {
            let redrawn = edit::draw_oriented_scaled(&base_cg, orientation, size, crop).unwrap();
            write_image(&redrawn, &dir.join(name), 0.90);
        }

        // Animations that differ only in their second frame, and a still of the first.
        std::fs::write(dir.join("anim_a.gif"), crate::e2e::ANIMATED_GIF).unwrap();
        let mut red_second_frame = crate::e2e::ANIMATED_GIF.to_vec();
        red_second_frame[16..19].copy_from_slice(&[0xFF, 0, 0]);
        std::fs::write(dir.join("anim_b.gif"), red_second_frame).unwrap();
        let first_frame = alpha_image(&pixels(1, 1, |_, _| [0, 0, 0, 255]));
        write_image(&first_frame, &dir.join("first_frame.png"), 1.0);

        assert_eq!(blickli_core::collect_images(&dir, false, |_| false).len(), 19);
        let groups = scan_dir(&dir, DedupMode::ExactAndNearIdentical);
        assert!(groups.is_empty(), "found false positives: {groups:#?}");
    }

    #[test]
    fn full_hd_screenshot_catches_real_copies_and_rejects_tiny_clock_edit() {
        let dir = TempDir::new("dedup-full-hd");
        let (w, h) = (1920, 1080);
        let base = photo(w, h);
        let full = alpha_image(&base);
        let half = edit::resize_cg(&full, 960, 540).unwrap();
        write_image(&full, &dir.join("screen.png"), 1.0);
        write_image(&full, &dir.join("screen_q85.jpg"), 0.85);
        write_image(&half, &dir.join("screen_half.jpg"), 0.80);

        // A changed menu-bar clock, and two by two pixels in a lossless copy.
        let clock = edited(&base, w - 64..w - 16, 8..32, invert);
        write_image(&alpha_image(&clock), &dir.join("clock_changed.jpg"), 0.88);
        let tiny = edited(&base, 10..12, 10..12, |px| px[0] = 255 - px[0]);
        write_image(&alpha_image(&tiny), &dir.join("2px_edit.png"), 1.0);

        let group = only_group(&dir);
        assert_eq!(group.items[0].meta.path, dir.join("screen.png"));
        let found: HashSet<_> = group.items.iter().map(|i| i.meta.path.clone()).collect();
        let copies = ["screen.png", "screen_q85.jpg", "screen_half.jpg"];
        assert_eq!(found, HashSet::from(copies.map(|name| dir.join(name))));
    }

    #[test]
    fn diff_preview_renders_aligned_image() {
        let a = alpha_image(&photo(320, 240));
        let b = edit::resize_cg(&a, 160, 120).unwrap();
        let diff = render_diff_preview(&a, &b, 200).expect("renders diff");
        assert_eq!(bitmap::size(&diff), (200, 150));
    }
}
