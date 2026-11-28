//! Exact and near-identical image deduplication engine.
//!
//! Designed for zero false positives:
//! 1. Exact duplicates are grouped by file size, fast partial hash, and full SHA-256.
//! 2. Near-identical candidates are indexed via 64-bit 2D-DCT pHash multi-index hashing
//!    (plus a mean-color grid for low-variance images), strictly gated by single-frame count,
//!    aspect ratio compatibility, transparency compatibility, and 16×16 RGB pre-filtering.
//! 3. Every candidate pair must pass strict multi-scale photometric, chromatic, structural
//!    (global and worst-patch SSIM), worst-patch mean, and 1-pixel neighborhood-tolerant
//!    residual verification.
//! 4. Grouping uses keeper-anchored verification rather than unconstrained transitive chaining,
//!    so every duplicate in a group is directly verified against the highest-quality keeper.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::order::natural_str_cmp;

/// Maximum long-edge resolution used for Stage 4 pixel verification.
pub const VERIFY_MAX_DIM: u32 = 512;

/// Dimension of the canonical sRGB thumbnail used for coarse perceptual indexing.
pub const COARSE_DIM: usize = 32;

const PARTIAL_HASH_CHUNK: u64 = 16 * 1024;
const FULL_HASH_BUF: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DedupMode {
    /// Only byte-for-byte identical files (fastest, zero image decoding).
    ExactOnly,
    /// Byte-identical, pixel-identical, and strictly verified near-identical copies.
    #[default]
    ExactAndNearIdentical,
}

impl DedupMode {
    pub const fn tag(self) -> isize {
        match self {
            DedupMode::ExactAndNearIdentical => 0,
            DedupMode::ExactOnly => 1,
        }
    }

    pub const fn from_tag(tag: isize) -> Self {
        match tag {
            1 => DedupMode::ExactOnly,
            _ => DedupMode::ExactAndNearIdentical,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    /// Byte-for-byte identical files (same size and SHA-256).
    Exact,
    /// Identical upright decoded pixels (e.g. different metadata, EXIF tag, or lossless format).
    SamePixels,
    /// Visually near-identical copy (lossy re-encode, format conversion, or uniform resize).
    NearIdentical,
}

impl MatchKind {
    pub const fn label(self) -> &'static str {
        match self {
            MatchKind::Exact => "Exact",
            MatchKind::SamePixels => "Same pixels",
            MatchKind::NearIdentical => "Near-identical",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FormatKind {
    /// Lossless image format with metadata/compression support (PNG, lossless TIFF/WebP/JXL).
    LosslessHigh,
    /// Uncompressed lossless format lacking modern metadata/compression (BMP).
    LosslessUncompressed,
    LossyAvif,
    LossyJxl,
    LossyHeic,
    LossyWebp,
    LossyJpeg,
    Gif,
    #[default]
    Other,
}

impl FormatKind {
    pub const fn is_lossless(self) -> bool {
        matches!(
            self,
            FormatKind::LosslessHigh | FormatKind::LosslessUncompressed
        )
    }

    /// Relative codec quality efficiency vs. JPEG at equivalent bitrate.
    pub const fn bitrate_weight(self) -> f64 {
        match self {
            FormatKind::LossyAvif | FormatKind::LossyJxl => 2.0,
            FormatKind::LossyHeic => 1.8,
            FormatKind::LossyWebp => 1.35,
            FormatKind::LossyJpeg | FormatKind::Other => 1.0,
            FormatKind::Gif => 0.75,
            FormatKind::LosslessHigh | FormatKind::LosslessUncompressed => 3.0,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            FormatKind::LosslessHigh => "Lossless",
            FormatKind::LosslessUncompressed => "BMP",
            FormatKind::LossyAvif => "AVIF",
            FormatKind::LossyJxl => "JXL",
            FormatKind::LossyHeic => "HEIC",
            FormatKind::LossyWebp => "WebP",
            FormatKind::LossyJpeg => "JPEG",
            FormatKind::Gif => "GIF",
            FormatKind::Other => "Image",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImageMetadata {
    pub path: PathBuf,
    pub size: u64,
    pub modified: SystemTime,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub bit_depth: u8,
    pub format: FormatKind,
    pub format_name: String,
    pub has_exif: bool,
    pub has_wide_gamut: bool,
    pub has_transparency: bool,
}

impl ImageMetadata {
    pub fn pixels(&self) -> u64 {
        u64::from(self.width).saturating_mul(u64::from(self.height))
    }

    pub fn bits_per_pixel(&self) -> f64 {
        let px = self.pixels();
        if px == 0 {
            0.0
        } else {
            (self.size as f64 * 8.0) / px as f64
        }
    }

    pub fn metadata_score(&self) -> u8 {
        (u8::from(self.has_exif) * 2) + u8::from(self.has_wide_gamut)
    }

    pub fn fallback(path: PathBuf, size: u64) -> Self {
        let modified = std::fs::symlink_metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        Self {
            path,
            size,
            modified,
            width: 0,
            height: 0,
            frames: 1,
            bit_depth: 8,
            format: FormatKind::Other,
            format_name: if ext.is_empty() {
                "Image".to_owned()
            } else {
                ext
            },
            has_exif: false,
            has_wide_gamut: false,
            has_transparency: false,
        }
    }
}

/// Straight 8-bit sRGB RGBA pixel buffer (`width * height * 4` bytes).
#[derive(Clone, Debug)]
pub struct RgbaImage {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl RgbaImage {
    pub fn new(width: usize, height: usize, data: Vec<u8>) -> Self {
        debug_assert_eq!(data.len(), width * height * 4);
        Self {
            width,
            height,
            data,
        }
    }

    /// True if the image has genuine transparency beyond single-LSB rounding noise.
    pub fn has_transparency(&self) -> bool {
        let total = self.width * self.height;
        if total == 0 {
            return false;
        }
        let mut min_alpha = 255u8;
        let mut semi_count = 0usize;
        for px in self.data.chunks_exact(4) {
            let a = px[3];
            if a < min_alpha {
                min_alpha = a;
            }
            if a < 245 {
                semi_count += 1;
            }
        }
        min_alpha < 240 || (semi_count as f64 / total as f64) > 0.001
    }

    /// Composite straight RGBA over neutral gray (128, 128, 128) so RGB under alpha=0 is canonical.
    fn composited_rgb(&self) -> Vec<u8> {
        let pixels = self.width * self.height;
        let mut out = Vec::with_capacity(pixels * 3);
        for px in self.data.chunks_exact(4) {
            let a = u32::from(px[3]);
            if a == 255 {
                out.push(px[0]);
                out.push(px[1]);
                out.push(px[2]);
            } else {
                let inv = 255 - a;
                out.push(((u32::from(px[0]) * a + 128 * inv + 127) / 255) as u8);
                out.push(((u32::from(px[1]) * a + 128 * inv + 127) / 255) as u8);
                out.push(((u32::from(px[2]) * a + 128 * inv + 127) / 255) as u8);
            }
        }
        out
    }
}

/// Compact perceptual index entry for one unique-byte image representative.
#[derive(Clone, Debug)]
pub struct CoarseSignature {
    pub phash: u64,
    pub luma_std: f32,
    pub mean_rgb: [u8; 3],
    pub thumb16: [u8; 16 * 16 * 3],
    pub has_transparency: bool,
}

/// Input entry to candidate generation.
#[derive(Clone, Debug)]
pub struct IndexedImage {
    pub id: usize,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub sig: CoarseSignature,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VerifyMetrics {
    pub max_abs_rgba_diff: u8,
    pub global_rgb_mae: f32,
    pub global_rgb_rmse: f32,
    pub global_ssim: f32,
    pub global_tolerant_mae: f32,
    pub p995_tolerant_err: u8,
    pub max_patch_tolerant_mae: f32,
    pub lp_rgb_mae: f32,
    pub lp_rgb_rmse: f32,
    pub lp_chroma_mae: f32,
    pub lp_chroma_rmse: f32,
    pub max_channel_bias: f32,
    pub luma_std_diff: f32,
    pub lp_ssim: f32,
    pub min_patch_ssim: f32,
    pub max_patch_mean_diff: f32,
    pub max_patch_rgb_mae: f32,
    pub max_patch_chroma_mae: f32,
    pub alpha_mae: f32,
    pub alpha_rmse: f32,
    pub max_patch_alpha_mae: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct VerifyResult {
    pub matched: bool,
    pub kind: Option<MatchKind>,
    pub similarity: f32,
    pub metrics: VerifyMetrics,
}

impl VerifyResult {
    fn rejected(metrics: VerifyMetrics) -> Self {
        Self {
            matched: false,
            kind: None,
            similarity: 0.0,
            metrics,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DuplicateItem {
    pub meta: ImageMetadata,
    /// Whether this copy is kept (default: `true` for highest quality, `false` for duplicates).
    pub keep: bool,
    pub match_kind: MatchKind,
    /// Visual similarity in `[0.0, 1.0]` relative to the group's recommended keeper.
    pub similarity: f32,
    /// Short note shown in UI (e.g. `"Best quality"`, `"Exact copy"`, `"99.6% match"`).
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub items: Vec<DuplicateItem>,
    pub kind: MatchKind,
    pub reason: String,
}

impl DuplicateGroup {
    /// Number of files currently marked for Trash in this group.
    pub fn trash_count(&self) -> usize {
        self.items.iter().filter(|item| !item.keep).count()
    }

    /// Total bytes recoverable by trashing unchecked items in this group.
    pub fn recoverable_bytes(&self) -> u64 {
        self.items
            .iter()
            .filter(|item| !item.keep)
            .map(|item| item.meta.size)
            .sum()
    }

    /// Index of the primary kept item (or 0 if all were kept).
    pub fn keeper_index(&self) -> usize {
        self.items.iter().position(|item| item.keep).unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependencies)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize()
}

/// Fast pre-filter hash: full SHA-256 when `size <= 32 KB`, otherwise SHA-256 of
/// `(first 16 KB || last 16 KB || size)`.
fn partial_file_hash(path: &Path, size: u64) -> io::Result<([u8; 32], bool)> {
    let mut file = File::open(path)?;
    if size <= PARTIAL_HASH_CHUNK * 2 {
        let mut buf = Vec::with_capacity(size as usize);
        file.read_to_end(&mut buf)?;
        if buf.len() as u64 != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "size changed"));
        }
        return Ok((sha256_bytes(&buf), true));
    }
    let mut head = [0u8; PARTIAL_HASH_CHUNK as usize];
    let mut tail = [0u8; PARTIAL_HASH_CHUNK as usize];
    file.read_exact(&mut head)?;
    file.seek(SeekFrom::Start(size - PARTIAL_HASH_CHUNK))?;
    file.read_exact(&mut tail)?;
    let mut h = Sha256::new();
    h.update(&head);
    h.update(&tail);
    h.update(&size.to_le_bytes());
    Ok((h.finalize(), false))
}

/// Full streaming SHA-256 of a file, returning an error if cancelled or modified mid-read.
pub fn full_file_hash(
    path: &Path,
    expected_size: u64,
    cancel: &AtomicBool,
) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; FULL_HASH_BUF];
    let mut read_total = 0u64;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        read_total += n as u64;
        h.update(&buf[..n]);
    }
    if read_total != expected_size {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "size changed"));
    }
    Ok(h.finalize())
}

/// Run `work` over `items` across a bounded thread pool, stopping early if `cancel` is set.
/// Invokes `on_progress(done, total)` every `report_every` items and on completion.
pub fn parallel_for_each<T: Sync>(
    items: &[T],
    cancel: &AtomicBool,
    report_every: usize,
    on_progress: impl Fn(usize, usize) + Send + Sync,
    work: impl Fn(&T) + Send + Sync,
) {
    let total = items.len();
    if total == 0 {
        return;
    }
    let threads = std::thread::available_parallelism()
        .map_or(2, std::num::NonZeroUsize::get)
        .clamp(1, 6)
        .min(total);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let stride = report_every.max(1);

    on_progress(0, total);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let next = &next;
            let done = &done;
            let on_progress = &on_progress;
            let work = &work;
            scope.spawn(move || loop {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let pos = next.fetch_add(1, Ordering::AcqRel);
                if pos >= total {
                    return;
                }
                work(&items[pos]);
                let finished = done.fetch_add(1, Ordering::AcqRel) + 1;
                if finished == total || finished.is_multiple_of(stride) {
                    on_progress(finished, total);
                }
            });
        }
    });
}

// ---------------------------------------------------------------------------
// Stage 1: Parallel exact byte-identical clustering
// ---------------------------------------------------------------------------

/// Group input `files` (`(path, size)`) into exact byte-identical clusters of index positions.
///
/// Returns `(exact_clusters, unique_representatives)`:
/// - `exact_clusters`: groups of `>= 2` indices into `files` that are guaranteed byte-identical.
/// - `unique_representatives`: one index per distinct byte content (every singleton plus one
///   index per exact cluster), used so near-identical indexing decodes each unique file once.
pub fn find_exact_clusters(
    files: &[(PathBuf, u64)],
    cancel: &AtomicBool,
    on_progress: impl Fn(usize, usize) + Send + Sync,
) -> (Vec<Vec<usize>>, Vec<usize>) {
    type PartialKey = (u64, [u8; 32], bool);
    type FullKey = (u64, [u8; 32]);

    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut reps = Vec::new();
    for (idx, &(_, size)) in files.iter().enumerate() {
        if size == 0 {
            continue;
        }
        by_size.entry(size).or_default().push(idx);
    }

    let mut candidate_indices = Vec::new();
    for (_, bucket) in by_size {
        if bucket.len() == 1 {
            reps.push(bucket[0]);
        } else {
            candidate_indices.extend(bucket);
        }
    }

    if candidate_indices.is_empty() {
        reps.sort_unstable();
        return (Vec::new(), reps);
    }

    // Step 1a: Partial hash in parallel.
    let partial_map: Mutex<HashMap<PartialKey, Vec<usize>>> = Mutex::new(HashMap::new());
    let failed_singles: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    parallel_for_each(&candidate_indices, cancel, 16, &on_progress, |&idx| {
        let (path, size) = &files[idx];
        match partial_file_hash(path, *size) {
            Ok((digest, is_full)) => {
                partial_map
                    .lock()
                    .unwrap()
                    .entry((*size, digest, is_full))
                    .or_default()
                    .push(idx);
            }
            Err(_) => failed_singles.lock().unwrap().push(idx),
        }
    });

    if cancel.load(Ordering::Acquire) {
        return (Vec::new(), Vec::new());
    }

    reps.extend(failed_singles.into_inner().unwrap());

    let mut clusters: Vec<Vec<usize>> = Vec::new();
    let mut need_full: Vec<usize> = Vec::new();

    for ((_, _, is_full), mut group) in partial_map.into_inner().unwrap() {
        if group.len() == 1 {
            reps.push(group[0]);
        } else if is_full {
            group.sort_unstable();
            reps.push(group[0]);
            clusters.push(group);
        } else {
            need_full.extend(group);
        }
    }

    // Step 1b: Full SHA-256 on partial-hash collisions (> 32 KB).
    if !need_full.is_empty() {
        let full_map: Mutex<HashMap<FullKey, Vec<usize>>> = Mutex::new(HashMap::new());
        let failed: Mutex<Vec<usize>> = Mutex::new(Vec::new());

        parallel_for_each(&need_full, cancel, 8, &on_progress, |&idx| {
            let (path, size) = &files[idx];
            match full_file_hash(path, *size, cancel) {
                Ok(digest) => {
                    full_map
                        .lock()
                        .unwrap()
                        .entry((*size, digest))
                        .or_default()
                        .push(idx);
                }
                Err(_) => failed.lock().unwrap().push(idx),
            }
        });

        if cancel.load(Ordering::Acquire) {
            return (Vec::new(), Vec::new());
        }

        reps.extend(failed.into_inner().unwrap());
        for (_, mut group) in full_map.into_inner().unwrap() {
            group.sort_unstable();
            reps.push(group[0]);
            if group.len() >= 2 {
                clusters.push(group);
            }
        }
    }

    clusters.sort_by_key(|g| g[0]);
    reps.sort_unstable();
    (clusters, reps)
}

// ---------------------------------------------------------------------------
// Stage 2 & 3: Aspect guard, 2D-DCT pHash, and Multi-Index Candidate Generation
// ---------------------------------------------------------------------------

/// Strict aspect-ratio compatibility allowing only integer resize/macroblock rounding.
/// Rejects crops (even ~4–5%) and 90° rotations.
pub fn aspect_ratios_compatible(w1: u32, h1: u32, w2: u32, h2: u32) -> bool {
    if w1 == 0 || h1 == 0 || w2 == 0 || h2 == 0 {
        return false;
    }
    let r1 = f64::from(w1) / f64::from(h1);
    let r2 = f64::from(w2) / f64::from(h2);
    let rel = (r1 / r2 - 1.0).abs().max((r2 / r1 - 1.0).abs());
    let min_w = f64::from(w1.min(w2));
    let min_h = f64::from(h1.min(h2));
    let slack = (0.015 + 0.75 / min_w + 0.75 / min_h).min(0.03);
    rel <= slack
}

/// Compute target verification dimensions `(vw, vh)` bounded by `VERIFY_MAX_DIM`
/// and never exceeding either image's native resolution.
pub fn verification_dimensions(w1: u32, h1: u32, w2: u32, h2: u32) -> Option<(usize, usize)> {
    if !aspect_ratios_compatible(w1, h1, w2, h2) {
        return None;
    }
    let min_w = w1.min(w2);
    let min_h = h1.min(h2);
    let long = min_w.max(min_h);
    if long == 0 {
        return None;
    }
    if long <= VERIFY_MAX_DIM {
        Some((min_w as usize, min_h as usize))
    } else {
        let scale = f64::from(VERIFY_MAX_DIM) / f64::from(long);
        let vw = ((f64::from(min_w) * scale).round() as usize).max(1);
        let vh = ((f64::from(min_h) * scale).round() as usize).max(1);
        Some((vw, vh))
    }
}

/// Precomputed 9×32 DCT-II cosine table for 32×32 → 9×9 low-frequency transform.
fn dct_cos_table() -> &'static [[f32; COARSE_DIM]; 9] {
    static TABLE: OnceLock<[[f32; COARSE_DIM]; 9]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [[0.0f32; COARSE_DIM]; 9];
        let denom = (2 * COARSE_DIM) as f64;
        for (k, row) in table.iter_mut().enumerate() {
            for (n, cell) in row.iter_mut().enumerate() {
                let angle = std::f64::consts::PI * (2 * n + 1) as f64 * k as f64 / denom;
                *cell = angle.cos() as f32;
            }
        }
        table
    })
}

#[inline]
fn rgb_to_luma(r: u8, g: u8, b: u8) -> f32 {
    0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)
}

#[inline]
fn rgb_to_cb_cr(r: u8, g: u8, b: u8) -> (f32, f32) {
    let rf = f32::from(r);
    let gf = f32::from(g);
    let bf = f32::from(b);
    let cb = -0.114572 * rf - 0.385428 * gf + 0.5 * bf;
    let cr = 0.5 * rf - 0.454153 * gf - 0.045847 * bf;
    (cb, cr)
}

/// Compute a 64-bit DCT perceptual hash, luminance variance, mean RGB, and 16×16 RGB preview
/// from a `32×32` straight sRGB RGBA image.
pub fn compute_coarse_signature(img32: &RgbaImage) -> CoarseSignature {
    assert_eq!(img32.width, COARSE_DIM);
    assert_eq!(img32.height, COARSE_DIM);

    let has_transparency = img32.has_transparency();
    let rgb = img32.composited_rgb();

    let mut luma = [0.0f32; COARSE_DIM * COARSE_DIM];
    let mut sum_r = 0u32;
    let mut sum_g = 0u32;
    let mut sum_b = 0u32;
    let mut sum_y = 0.0f64;
    let mut sum_y2 = 0.0f64;

    for i in 0..(COARSE_DIM * COARSE_DIM) {
        let r = rgb[i * 3];
        let g = rgb[i * 3 + 1];
        let b = rgb[i * 3 + 2];
        sum_r += u32::from(r);
        sum_g += u32::from(g);
        sum_b += u32::from(b);
        let y = rgb_to_luma(r, g, b);
        luma[i] = y;
        let yd = f64::from(y);
        sum_y += yd;
        sum_y2 += yd * yd;
    }

    let n = (COARSE_DIM * COARSE_DIM) as f64;
    let mean_y = sum_y / n;
    let luma_std = (sum_y2 / n - mean_y * mean_y).max(0.0).sqrt() as f32;
    let mean_rgb = [
        ((sum_r + 512) / 1024) as u8,
        ((sum_g + 512) / 1024) as u8,
        ((sum_b + 512) / 1024) as u8,
    ];

    // 2×2 box downsample from 32×32 to 16×16 RGB.
    let mut thumb16 = [0u8; 16 * 16 * 3];
    for y in 0..16 {
        for x in 0..16 {
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            for dy in 0..2 {
                let row_off = (y * 2 + dy) * COARSE_DIM;
                for dx in 0..2 {
                    let idx = (row_off + x * 2 + dx) * 3;
                    r += u32::from(rgb[idx]);
                    g += u32::from(rgb[idx + 1]);
                    b += u32::from(rgb[idx + 2]);
                }
            }
            let dst = (y * 16 + x) * 3;
            thumb16[dst] = ((r + 2) / 4) as u8;
            thumb16[dst + 1] = ((g + 2) / 4) as u8;
            thumb16[dst + 2] = ((b + 2) / 4) as u8;
        }
    }

    // Separable 2D DCT-II (32×32 → 9×9).
    let cos = dct_cos_table();
    let mut tmp = [[0.0f32; 9]; COARSE_DIM];
    for y in 0..COARSE_DIM {
        let row = &luma[y * COARSE_DIM..(y + 1) * COARSE_DIM];
        for (u, cu) in cos.iter().enumerate() {
            let mut acc = 0.0f32;
            for x in 0..COARSE_DIM {
                acc += row[x] * cu[x];
            }
            tmp[y][u] = acc;
        }
    }
    let mut dct = [[0.0f32; 9]; 9];
    for v in 0..9 {
        let cv = &cos[v];
        for u in 0..9 {
            let mut acc = 0.0f32;
            for y in 0..COARSE_DIM {
                acc += tmp[y][u] * cv[y];
            }
            dct[v][u] = acc;
        }
    }

    // Collect 64 AC coefficients: (v, u) in 0..8 × 0..8, replacing DC (0, 0) with (0, 8).
    let mut coeffs = [0.0f32; 64];
    let mut k = 0usize;
    for v in 0..8 {
        for u in 0..8 {
            coeffs[k] = if v == 0 && u == 0 {
                dct[0][8]
            } else {
                dct[v][u]
            };
            k += 1;
        }
    }
    let mut sorted = coeffs;
    sorted.sort_by(f32::total_cmp);
    let median = 0.5 * (sorted[31] + sorted[32]);

    let mut phash = 0u64;
    for (bit, &val) in coeffs.iter().enumerate() {
        if val > median {
            phash |= 1u64 << bit;
        }
    }

    CoarseSignature {
        phash,
        luma_std,
        mean_rgb,
        thumb16,
        has_transparency,
    }
}

/// Fast sub-microsecond 16×16 RGB pre-filter before disk decode in Stage 4.
fn thumb16_compatible(a: &CoarseSignature, b: &CoarseSignature) -> bool {
    let mut abs_rgb = 0u32;
    let mut max_px_diff = 0u8;
    let mut abs_chroma = 0.0f32;
    let mut sum_ra = 0i32;
    let mut sum_ga = 0i32;
    let mut sum_ba = 0i32;
    let mut sum_rb = 0i32;
    let mut sum_gb = 0i32;
    let mut sum_bb = 0i32;

    for i in 0..256 {
        let o = i * 3;
        let (ra, ga, ba) = (a.thumb16[o], a.thumb16[o + 1], a.thumb16[o + 2]);
        let (rb, gb, bb) = (b.thumb16[o], b.thumb16[o + 1], b.thumb16[o + 2]);
        sum_ra += i32::from(ra);
        sum_ga += i32::from(ga);
        sum_ba += i32::from(ba);
        sum_rb += i32::from(rb);
        sum_gb += i32::from(gb);
        sum_bb += i32::from(bb);
        let dr = ra.abs_diff(rb);
        let dg = ga.abs_diff(gb);
        let db = ba.abs_diff(bb);
        abs_rgb += u32::from(dr) + u32::from(dg) + u32::from(db);
        max_px_diff = max_px_diff.max(dr).max(dg).max(db);
        let (cba, cra) = rgb_to_cb_cr(ra, ga, ba);
        let (cbb, crb) = rgb_to_cb_cr(rb, gb, bb);
        abs_chroma += (cba - cbb).abs() + (cra - crb).abs();
    }

    let mae = abs_rgb as f32 / (256.0 * 3.0);
    let chroma_mae = abs_chroma / (256.0 * 2.0);
    let max_bias = ((sum_ra - sum_rb)
        .abs()
        .max((sum_ga - sum_gb).abs())
        .max((sum_ba - sum_bb).abs())) as f32
        / 256.0;

    mae <= 10.0 && chroma_mae <= 7.0 && max_bias <= 6.5 && max_px_diff <= 64
}

/// Extract 6 disjoint bit-bands (11+11+11+11+10+10 = 64 bits) for pigeonhole MIH lookup.
/// Guarantees 100% recall for Hamming distance <= 5.
#[inline]
fn phash_bands(h: u64) -> [u16; 6] {
    [
        (h & 0x7FF) as u16,
        ((h >> 11) & 0x7FF) as u16,
        ((h >> 22) & 0x7FF) as u16,
        ((h >> 33) & 0x7FF) as u16,
        ((h >> 44) & 0x3FF) as u16,
        ((h >> 54) & 0x3FF) as u16,
    ]
}

/// Generate deduplicated candidate pairs `(idx_a, idx_b)` (indices into `indexed`) for Stage 4.
pub fn generate_near_candidates(indexed: &[IndexedImage]) -> Vec<(usize, usize)> {
    const MAX_PHASH_HAMMING: u32 = 7;
    const FLAT_UPPER_STD: f32 = 5.0;
    const PHASH_LOWER_STD: f32 = 2.0;

    let mut band_tables: [HashMap<u16, Vec<usize>>; 6] = std::array::from_fn(|_| HashMap::new());
    let mut flat_grid: HashMap<(u8, u8, u8), Vec<usize>> = HashMap::new();

    for (pos, entry) in indexed.iter().enumerate() {
        if entry.frames != 1 || entry.width == 0 || entry.height == 0 {
            continue;
        }
        if entry.sig.luma_std >= PHASH_LOWER_STD {
            for (b, key) in phash_bands(entry.sig.phash).into_iter().enumerate() {
                band_tables[b].entry(key).or_default().push(pos);
            }
        }
        if entry.sig.luma_std < FLAT_UPPER_STD {
            let [r, g, b] = entry.sig.mean_rgb;
            flat_grid
                .entry((r / 6, g / 6, b / 6))
                .or_default()
                .push(pos);
        }
    }

    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();

    let mut consider = |i: usize, j: usize, check_hamming: bool| {
        if i == j {
            return;
        }
        let pair = if i < j { (i, j) } else { (j, i) };
        if !seen.insert(pair) {
            return;
        }
        let a = &indexed[pair.0];
        let b = &indexed[pair.1];
        if a.frames != 1 || b.frames != 1 {
            return;
        }
        if a.sig.has_transparency != b.sig.has_transparency {
            return;
        }
        if !aspect_ratios_compatible(a.width, a.height, b.width, b.height) {
            return;
        }
        if check_hamming && (a.sig.phash ^ b.sig.phash).count_ones() > MAX_PHASH_HAMMING {
            return;
        }
        if !thumb16_compatible(&a.sig, &b.sig) {
            return;
        }
        pairs.push(pair);
    };

    for table in &band_tables {
        for bucket in table.values() {
            if bucket.len() < 2 {
                continue;
            }
            for x in 0..bucket.len() {
                for y in (x + 1)..bucket.len() {
                    consider(bucket[x], bucket[y], true);
                }
            }
        }
    }

    for (&(qr, qg, qb), bucket) in &flat_grid {
        for dr in -1i16..=1 {
            for dg in -1i16..=1 {
                for db in -1i16..=1 {
                    let nr = i16::from(qr) + dr;
                    let ng = i16::from(qg) + dg;
                    let nb = i16::from(qb) + db;
                    if nr < 0 || ng < 0 || nb < 0 || nr > 43 || ng > 43 || nb > 43 {
                        continue;
                    }
                    if let Some(other) = flat_grid.get(&(nr as u8, ng as u8, nb as u8)) {
                        for &i in bucket {
                            for &j in other {
                                if i < j {
                                    consider(i, j, false);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pairs.sort_unstable();
    pairs
}

// ---------------------------------------------------------------------------
// Stage 4: Ultra-Strict Multi-Scale Pixel Verification (Zero False Positives)
// ---------------------------------------------------------------------------

/// Box-filter downsample an RGB buffer to target `(tw, th)` using exact area averaging.
fn downsample_rgb(src: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> Vec<u8> {
    if sw == tw && sh == th {
        return src.to_vec();
    }
    let mut out = vec![0u8; tw * th * 3];
    for ty in 0..th {
        let y0 = (ty * sh) / th;
        let y1 = (((ty + 1) * sh) / th).max(y0 + 1).min(sh);
        for tx in 0..tw {
            let x0 = (tx * sw) / tw;
            let x1 = (((tx + 1) * sw) / tw).max(x0 + 1).min(sw);
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            let mut count = 0u32;
            for y in y0..y1 {
                let row = y * sw;
                for x in x0..x1 {
                    let idx = (row + x) * 3;
                    r += u32::from(src[idx]);
                    g += u32::from(src[idx + 1]);
                    b += u32::from(src[idx + 2]);
                    count += 1;
                }
            }
            let half = count / 2;
            let dst = (ty * tw + tx) * 3;
            out[dst] = ((r + half) / count) as u8;
            out[dst + 1] = ((g + half) / count) as u8;
            out[dst + 2] = ((b + half) / count) as u8;
        }
    }
    out
}

/// Standard Wang et al. (2004) luminance SSIM on a window `[x0..x1) × [y0..y1)`.
fn window_ssim(
    ya: &[f32],
    yb: &[f32],
    w: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> (f32, f32, f32) {
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);

    let mut sa = 0.0f64;
    let mut sb = 0.0f64;
    let mut saa = 0.0f64;
    let mut sbb = 0.0f64;
    let mut sab = 0.0f64;
    let mut count = 0u32;

    for y in y0..y1 {
        let row = y * w;
        for x in x0..x1 {
            let a = f64::from(ya[row + x]);
            let b = f64::from(yb[row + x]);
            sa += a;
            sb += b;
            saa += a * a;
            sbb += b * b;
            sab += a * b;
            count += 1;
        }
    }
    let n = f64::from(count.max(1));
    let ma = sa / n;
    let mb = sb / n;
    let va = (saa / n - ma * ma).max(0.0);
    let vb = (sbb / n - mb * mb).max(0.0);
    let cov = sab / n - ma * mb;
    let num = (2.0 * ma * mb + C1) * (2.0 * cov + C2);
    let den = (ma * ma + mb * mb + C1) * (va + vb + C2);
    let ssim = (num / den).clamp(-1.0, 1.0) as f32;
    (ssim, va as f32, vb as f32)
}

/// Visit overlapping `(patch_w × patch_h)` windows covering `[0..w) × [0..h)` with step `stride`,
/// always anchoring the final window flush against the right/bottom edge.
fn for_each_window(
    w: usize,
    h: usize,
    patch: usize,
    stride: usize,
    mut f: impl FnMut(usize, usize, usize, usize),
) {
    let pw = patch.min(w).max(1);
    let ph = patch.min(h).max(1);
    let step = stride.max(1);

    let mut y = 0usize;
    loop {
        let y1 = (y + ph).min(h);
        let y0 = y1.saturating_sub(ph);
        let mut x = 0usize;
        loop {
            let x1 = (x + pw).min(w);
            let x0 = x1.saturating_sub(pw);
            f(x0, y0, x1, y1);
            if x1 == w {
                break;
            }
            x += step;
        }
        if y1 == h {
            break;
        }
        y += step;
    }
}

/// Compute global SSIM (8×8 grid) and worst textured patch SSIM (`patch × patch` sliding window).
fn compute_ssim_stats(
    ya: &[f32],
    yb: &[f32],
    w: usize,
    h: usize,
    patch: usize,
    stride: usize,
    min_var: f32,
) -> (f32, f32) {
    let mut sum_ssim = 0.0f64;
    let mut n_win = 0u32;
    let mut min_textured = 1.0f32;

    for_each_window(w, h, patch, stride, |x0, y0, x1, y1| {
        let (s, va, vb) = window_ssim(ya, yb, w, x0, y0, x1, y1);
        sum_ssim += f64::from(s);
        n_win += 1;
        if va.max(vb) >= min_var && s < min_textured {
            min_textured = s;
        }
    });

    let mean = if n_win > 0 {
        (sum_ssim / f64::from(n_win)) as f32
    } else {
        1.0
    };
    (mean, min_textured)
}

/// Symmetric 3×3 morphological interval residual map (`distance(c, [min_3x3, max_3x3])`).
///
/// Absorbs JPEG/WebP 4:2:0 chroma subsampling, bicubic/Lanczos smoothing, and sub-pixel
/// resampling phase along sharp edges (where intermediate values stay inside the 3×3
/// min-max envelope) while remaining sharply sensitive to any localized edit, camera shift,
/// blink, text change, watermark, or crop.
fn tolerant_residual_map(a: &[u8], b: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let y_lo = y.saturating_sub(1);
        let y_hi = (y + 1).min(h - 1);
        for x in 0..w {
            let x_lo = x.saturating_sub(1);
            let x_hi = (x + 1).min(w - 1);
            let o = (y * w + x) * 3;
            let (ra, ga, ba) = (a[o], a[o + 1], a[o + 2]);
            let (rb, gb, bb) = (b[o], b[o + 1], b[o + 2]);

            // Fast path when direct difference is already tiny.
            let direct = ra.abs_diff(rb).max(ga.abs_diff(gb)).max(ba.abs_diff(bb));
            if direct <= 2 {
                out[y * w + x] = direct;
                continue;
            }

            let mut lo_a = [255u8; 3];
            let mut hi_a = [0u8; 3];
            let mut lo_b = [255u8; 3];
            let mut hi_b = [0u8; 3];
            for ny in y_lo..=y_hi {
                let row = ny * w;
                for nx in x_lo..=x_hi {
                    let no = (row + nx) * 3;
                    for c in 0..3 {
                        let va = a[no + c];
                        let vb = b[no + c];
                        if va < lo_a[c] {
                            lo_a[c] = va;
                        }
                        if va > hi_a[c] {
                            hi_a[c] = va;
                        }
                        if vb < lo_b[c] {
                            lo_b[c] = vb;
                        }
                        if vb > hi_b[c] {
                            hi_b[c] = vb;
                        }
                    }
                }
            }

            let dist = |v: u8, lo: u8, hi: u8| -> u8 {
                if v < lo {
                    lo - v
                } else {
                    v.saturating_sub(hi)
                }
            };
            let px_a = [ra, ga, ba];
            let px_b = [rb, gb, bb];
            let mut err = 0u8;
            for c in 0..3 {
                let d_ab = dist(px_b[c], lo_a[c], hi_a[c]);
                let d_ba = dist(px_a[c], lo_b[c], hi_b[c]);
                err = err.max(d_ab).max(d_ba);
            }
            out[y * w + x] = err;
        }
    }
    out
}

/// Strictly verify whether two aligned sRGB RGBA images `a` and `b` are true duplicates.
///
/// Both buffers must have identical dimensions `(vw, vh)` produced by `verification_dimensions`.
/// Every orthogonal invariant must pass; any localized, chromatic, photometric, alpha,
/// structural, or framing difference rejects the pair.
pub fn verify_pair(
    a: &RgbaImage,
    b: &RgbaImage,
    meta_a: &ImageMetadata,
    meta_b: &ImageMetadata,
) -> VerifyResult {
    let mut m = VerifyMetrics::default();
    if a.width != b.width || a.height != b.height || a.width == 0 || a.height == 0 {
        return VerifyResult::rejected(m);
    }
    if meta_a.frames != 1 || meta_b.frames != 1 {
        return VerifyResult::rejected(m);
    }
    if !aspect_ratios_compatible(meta_a.width, meta_a.height, meta_b.width, meta_b.height) {
        return VerifyResult::rejected(m);
    }

    let w = a.width;
    let h = a.height;
    let pixels = w * h;

    // 1. Transparency / Alpha integrity check.
    let trans_a = a.has_transparency();
    let trans_b = b.has_transparency();
    if trans_a != trans_b {
        return VerifyResult::rejected(m);
    }

    let mut max_abs_rgba = 0u8;
    let mut sum_alpha_abs = 0u64;
    let mut sum_alpha_sq = 0u64;
    for (pa, pb) in a.data.chunks_exact(4).zip(b.data.chunks_exact(4)) {
        let da = pa[3].abs_diff(pb[3]);
        sum_alpha_abs += u64::from(da);
        sum_alpha_sq += u64::from(da) * u64::from(da);
        let d_all = da
            .max(pa[0].abs_diff(pb[0]))
            .max(pa[1].abs_diff(pb[1]))
            .max(pa[2].abs_diff(pb[2]));
        if d_all > max_abs_rgba {
            max_abs_rgba = d_all;
        }
    }
    m.max_abs_rgba_diff = max_abs_rgba;
    m.alpha_mae = sum_alpha_abs as f32 / pixels as f32;
    m.alpha_rmse = (sum_alpha_sq as f64 / pixels as f64).sqrt() as f32;

    if trans_a {
        let mut max_patch_alpha = 0.0f32;
        for_each_window(w, h, 8, 4, |x0, y0, x1, y1| {
            let mut acc = 0u32;
            let mut cnt = 0u32;
            for py in y0..y1 {
                let row = py * w;
                for px in x0..x1 {
                    let o = (row + px) * 4 + 3;
                    acc += u32::from(a.data[o].abs_diff(b.data[o]));
                    cnt += 1;
                }
            }
            max_patch_alpha = max_patch_alpha.max(acc as f32 / cnt.max(1) as f32);
        });
        m.max_patch_alpha_mae = max_patch_alpha;
        if m.alpha_mae > 2.5 || m.alpha_rmse > 7.0 || m.max_patch_alpha_mae > 10.0 {
            return VerifyResult::rejected(m);
        }
    }

    let same_native_dims = meta_a.width == meta_b.width && meta_a.height == meta_b.height;
    let native_within_verify = meta_a.width.max(meta_a.height) <= VERIFY_MAX_DIM;

    // 2. Fast path for zero pixel difference at full native resolution, plus strict guard
    //    for same-dimension lossless pairs (cannot differ beyond ±2 ICC rounding without edits).
    if same_native_dims && native_within_verify {
        if max_abs_rgba == 0 {
            m.global_ssim = 1.0;
            m.lp_ssim = 1.0;
            m.min_patch_ssim = 1.0;
            return VerifyResult {
                matched: true,
                kind: Some(MatchKind::SamePixels),
                similarity: 1.0,
                metrics: m,
            };
        }
        if meta_a.format.is_lossless() && meta_b.format.is_lossless() && max_abs_rgba > 2 {
            return VerifyResult::rejected(m);
        }
    }

    let rgb_a = a.composited_rgb();
    let rgb_b = b.composited_rgb();

    // 3. Full verification scale (vw × vh, up to 512px) global stats & luminance.
    let mut abs_rgb = 0u64;
    let mut sq_rgb = 0u64;
    let mut ya = vec![0.0f32; pixels];
    let mut yb = vec![0.0f32; pixels];
    let mut max_rgb_diff = 0u8;

    for i in 0..pixels {
        let o = i * 3;
        let (ra, ga, ba) = (rgb_a[o], rgb_a[o + 1], rgb_a[o + 2]);
        let (rb, gb, bb) = (rgb_b[o], rgb_b[o + 1], rgb_b[o + 2]);
        let dr = ra.abs_diff(rb);
        let dg = ga.abs_diff(gb);
        let db = ba.abs_diff(bb);
        max_rgb_diff = max_rgb_diff.max(dr).max(dg).max(db);
        abs_rgb += u64::from(dr) + u64::from(dg) + u64::from(db);
        sq_rgb += u64::from(dr) * u64::from(dr)
            + u64::from(dg) * u64::from(dg)
            + u64::from(db) * u64::from(db);
        ya[i] = rgb_to_luma(ra, ga, ba);
        yb[i] = rgb_to_luma(rb, gb, bb);
    }

    m.global_rgb_mae = abs_rgb as f32 / (pixels as f32 * 3.0);
    m.global_rgb_rmse = (sq_rgb as f64 / (pixels as f64 * 3.0)).sqrt() as f32;

    // Tiny images (< 48px on either side): avoid confusing small icons/sprites.
    let min_native = meta_a
        .width
        .min(meta_a.height)
        .min(meta_b.width.min(meta_b.height));
    if min_native < 48 {
        let ok = m.global_rgb_mae <= 1.5 && m.global_rgb_rmse <= 3.5 && max_rgb_diff <= 16;
        if !ok {
            return VerifyResult::rejected(m);
        }
        let kind = if max_abs_rgba == 0 && same_native_dims {
            MatchKind::SamePixels
        } else {
            MatchKind::NearIdentical
        };
        let sim = (1.0 - m.global_rgb_mae / 255.0).clamp(0.0, 1.0);
        return VerifyResult {
            matched: true,
            kind: Some(kind),
            similarity: sim,
            metrics: m,
        };
    }

    if m.global_rgb_mae > 6.0 || m.global_rgb_rmse > 12.0 {
        return VerifyResult::rejected(m);
    }

    // 4. Low-pass scale (<= 128px): removes JPEG 8×8 noise & Lanczos ringing while preserving
    // all real photometric, color, and spatial differences.
    let lp_long = w.max(h).min(128);
    let (lw, lh) = if w.max(h) <= 128 {
        (w, h)
    } else {
        let scale = lp_long as f64 / w.max(h) as f64;
        (
            ((w as f64 * scale).round() as usize).max(8),
            ((h as f64 * scale).round() as usize).max(8),
        )
    };
    let lp_a = downsample_rgb(&rgb_a, w, h, lw, lh);
    let lp_b = downsample_rgb(&rgb_b, w, h, lw, lh);
    let lp_pixels = lw * lh;

    let mut lp_abs_rgb = 0u64;
    let mut lp_sq_rgb = 0u64;
    let mut lp_abs_chroma = 0.0f64;
    let mut lp_sq_chroma = 0.0f64;
    let mut sum_rgb_a = [0i64; 3];
    let mut sum_rgb_b = [0i64; 3];
    let mut lp_ya = vec![0.0f32; lp_pixels];
    let mut lp_yb = vec![0.0f32; lp_pixels];
    let mut sum_ya = 0.0f64;
    let mut sum_ya2 = 0.0f64;
    let mut sum_yb = 0.0f64;
    let mut sum_yb2 = 0.0f64;

    for i in 0..lp_pixels {
        let o = i * 3;
        let (ra, ga, ba) = (lp_a[o], lp_a[o + 1], lp_a[o + 2]);
        let (rb, gb, bb) = (lp_b[o], lp_b[o + 1], lp_b[o + 2]);
        sum_rgb_a[0] += i64::from(ra);
        sum_rgb_a[1] += i64::from(ga);
        sum_rgb_a[2] += i64::from(ba);
        sum_rgb_b[0] += i64::from(rb);
        sum_rgb_b[1] += i64::from(gb);
        sum_rgb_b[2] += i64::from(bb);

        let dr = ra.abs_diff(rb);
        let dg = ga.abs_diff(gb);
        let db = ba.abs_diff(bb);
        lp_abs_rgb += u64::from(dr) + u64::from(dg) + u64::from(db);
        lp_sq_rgb += u64::from(dr) * u64::from(dr)
            + u64::from(dg) * u64::from(dg)
            + u64::from(db) * u64::from(db);

        let (cba, cra) = rgb_to_cb_cr(ra, ga, ba);
        let (cbb, crb) = rgb_to_cb_cr(rb, gb, bb);
        let dcb = f64::from((cba - cbb).abs());
        let dcr = f64::from((cra - crb).abs());
        lp_abs_chroma += dcb + dcr;
        lp_sq_chroma += dcb * dcb + dcr * dcr;

        let y1 = rgb_to_luma(ra, ga, ba);
        let y2 = rgb_to_luma(rb, gb, bb);
        lp_ya[i] = y1;
        lp_yb[i] = y2;
        sum_ya += f64::from(y1);
        sum_ya2 += f64::from(y1) * f64::from(y1);
        sum_yb += f64::from(y2);
        sum_yb2 += f64::from(y2) * f64::from(y2);
    }

    let lpf = lp_pixels as f64;
    m.lp_rgb_mae = (lp_abs_rgb as f64 / (lpf * 3.0)) as f32;
    m.lp_rgb_rmse = (lp_sq_rgb as f64 / (lpf * 3.0)).sqrt() as f32;
    m.lp_chroma_mae = (lp_abs_chroma / (lpf * 2.0)) as f32;
    m.lp_chroma_rmse = (lp_sq_chroma / (lpf * 2.0)).sqrt() as f32;
    m.max_channel_bias = (0..3)
        .map(|c| ((sum_rgb_a[c] - sum_rgb_b[c]).abs() as f64 / lpf) as f32)
        .fold(0.0f32, f32::max);
    let std_a = (sum_ya2 / lpf - (sum_ya / lpf).powi(2)).max(0.0).sqrt();
    let std_b = (sum_yb2 / lpf - (sum_yb / lpf).powi(2)).max(0.0).sqrt();
    m.luma_std_diff = (std_a - std_b).abs() as f32;

    if m.lp_rgb_mae > 3.5
        || m.lp_rgb_rmse > 6.0
        || m.lp_chroma_mae > 2.5
        || m.lp_chroma_rmse > 4.5
        || m.max_channel_bias > 3.0
        || m.luma_std_diff > 3.5
    {
        return VerifyResult::rejected(m);
    }

    // 5. Low-pass overlapping 8×8 patch checks (stride 4): kills localized color/brightness/object edits.
    let mut max_patch_mean_diff = 0.0f32;
    let mut max_patch_rgb_mae = 0.0f32;
    let mut max_patch_chroma_mae = 0.0f32;
    for_each_window(lw, lh, 8, 4, |x0, y0, x1, y1| {
        let mut sra = 0i32;
        let mut sga = 0i32;
        let mut sba = 0i32;
        let mut srb = 0i32;
        let mut sgb = 0i32;
        let mut sbb = 0i32;
        let mut abs_sum = 0u32;
        let mut chr_sum = 0.0f32;
        let mut cnt = 0u32;

        for py in y0..y1 {
            let row = py * lw;
            for px in x0..x1 {
                let o = (row + px) * 3;
                let (ra, ga, ba) = (lp_a[o], lp_a[o + 1], lp_a[o + 2]);
                let (rb, gb, bb) = (lp_b[o], lp_b[o + 1], lp_b[o + 2]);
                sra += i32::from(ra);
                sga += i32::from(ga);
                sba += i32::from(ba);
                srb += i32::from(rb);
                sgb += i32::from(gb);
                sbb += i32::from(bb);
                abs_sum += u32::from(ra.abs_diff(rb))
                    + u32::from(ga.abs_diff(gb))
                    + u32::from(ba.abs_diff(bb));
                let (cba, cra) = rgb_to_cb_cr(ra, ga, ba);
                let (cbb, crb) = rgb_to_cb_cr(rb, gb, bb);
                chr_sum += (cba - cbb).abs() + (cra - crb).abs();
                cnt += 1;
            }
        }
        let cf = cnt.max(1) as f32;
        let p_mean = ((sra - srb)
            .abs()
            .max((sga - sgb).abs())
            .max((sba - sbb).abs())) as f32
            / cf;
        max_patch_mean_diff = max_patch_mean_diff.max(p_mean);
        max_patch_rgb_mae = max_patch_rgb_mae.max(abs_sum as f32 / (cf * 3.0));
        max_patch_chroma_mae = max_patch_chroma_mae.max(chr_sum / (cf * 2.0));
    });
    m.max_patch_mean_diff = max_patch_mean_diff;
    m.max_patch_rgb_mae = max_patch_rgb_mae;
    m.max_patch_chroma_mae = max_patch_chroma_mae;

    if m.max_patch_mean_diff > 9.0 || m.max_patch_rgb_mae > 11.5 || m.max_patch_chroma_mae > 7.5 {
        return VerifyResult::rejected(m);
    }

    // 6. Structural similarity (SSIM) at both full verification scale and 128px low-pass scale.
    let (global_ssim, _) = compute_ssim_stats(&ya, &yb, w, h, 8, 8, 225.0);
    let (lp_ssim, lp_min_patch_ssim) = compute_ssim_stats(&lp_ya, &lp_yb, lw, lh, 12, 6, 225.0);
    m.global_ssim = global_ssim;
    m.lp_ssim = lp_ssim;
    m.min_patch_ssim = lp_min_patch_ssim;

    if m.global_ssim < 0.945 || m.lp_ssim < 0.975 || m.min_patch_ssim < 0.87 {
        return VerifyResult::rejected(m);
    }

    // 7. Full-scale 1-pixel neighborhood-tolerant residual: kills subtle camera shifts, blinks,
    //    small watermarks, single-word text diffs, and aspect-preserving crops while tolerating
    //    resampling ringing and JPEG DCT quantization.
    let tmap = tolerant_residual_map(&rgb_a, &rgb_b, w, h);
    let mut t_sum = 0u64;
    let mut hist = [0u32; 256];
    for &v in &tmap {
        t_sum += u64::from(v);
        hist[usize::from(v)] += 1;
    }
    m.global_tolerant_mae = t_sum as f32 / pixels as f32;

    let target_995 = ((pixels as f64) * 0.995).ceil() as u64;
    let mut cum = 0u64;
    let mut p995 = 0u8;
    for (val, &cnt) in hist.iter().enumerate() {
        cum += u64::from(cnt);
        if cum >= target_995 {
            p995 = val as u8;
            break;
        }
    }
    m.p995_tolerant_err = p995;

    let mut max_patch_tol = 0.0f32;
    for_each_window(w, h, 12, 6, |x0, y0, x1, y1| {
        let mut acc = 0u32;
        let mut cnt = 0u32;
        for py in y0..y1 {
            let row = py * w;
            for px in x0..x1 {
                acc += u32::from(tmap[row + px]);
                cnt += 1;
            }
        }
        max_patch_tol = max_patch_tol.max(acc as f32 / cnt.max(1) as f32);
    });
    m.max_patch_tolerant_mae = max_patch_tol;

    if m.global_tolerant_mae > 2.5 || m.p995_tolerant_err > 18 || m.max_patch_tolerant_mae > 10.5 {
        return VerifyResult::rejected(m);
    }

    // Also reject localized structural anomalies at mid/high resolution (16×16 patches at vw×vh).
    if w.max(h) > 128 {
        let (_, hi_min_patch_ssim) = compute_ssim_stats(&ya, &yb, w, h, 16, 8, 250.0);
        m.min_patch_ssim = m.min_patch_ssim.min(hi_min_patch_ssim);
        if hi_min_patch_ssim < 0.80 {
            return VerifyResult::rejected(m);
        }
    }

    let kind = if max_abs_rgba == 0 && same_native_dims && native_within_verify {
        MatchKind::SamePixels
    } else {
        MatchKind::NearIdentical
    };
    let similarity =
        (1.0 - (m.lp_rgb_mae / 255.0) * 0.5 - (1.0 - m.lp_ssim).max(0.0) * 0.5).clamp(0.0, 1.0);
    VerifyResult {
        matched: true,
        kind: Some(kind),
        similarity,
        metrics: m,
    }
}

// ---------------------------------------------------------------------------
// Quality ranking & keeper-anchored grouping
// ---------------------------------------------------------------------------

/// Strip common Finder/browser copy suffixes (` copy`, ` copy 2`, ` (1)`, ` 2`, `-1`)
/// to detect when a file is an auto-numbered copy of another file in the same group.
fn copy_base_stem(stem: &str) -> Option<&str> {
    let trimmed = stem.trim_end();
    // "name copy" or "name copy 2"
    if let Some(prefix) = trimmed.strip_suffix(" copy") {
        if !prefix.is_empty() {
            return Some(prefix);
        }
    }
    if let Some(pos) = trimmed.rfind(" copy ") {
        let suffix = &trimmed[pos + 6..];
        if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) && pos > 0 {
            return Some(&trimmed[..pos]);
        }
    }
    // "name (1)"
    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some(pos) = without_close.rfind(" (") {
            let digits = &without_close[pos + 2..];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && pos > 0 {
                return Some(&without_close[..pos]);
            }
        }
    }
    // "name 2" or "name-1" (only treated as copy when another file in the group has the exact base stem)
    for sep in [' ', '-', '_'] {
        if let Some(pos) = trimmed.rfind(sep) {
            let digits = &trimmed[pos + 1..];
            if !digits.is_empty()
                && digits.len() <= 3
                && digits.bytes().all(|b| b.is_ascii_digit())
                && pos > 0
            {
                return Some(&trimmed[..pos]);
            }
        }
    }
    None
}

fn path_depth(path: &Path, root: Option<&Path>) -> usize {
    match root.and_then(|r| path.strip_prefix(r).ok()) {
        Some(rel) => rel.components().count(),
        None => path.components().count(),
    }
}

fn file_stem_lower(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn file_name_str(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Compare two duplicate candidates so the higher-quality copy sorts FIRST (`CmpOrdering::Less`).
///
/// Ranking order:
/// 1. Higher pixel resolution (when >2% difference and not severely starved lossy vs. crisp smaller).
/// 2. Higher bit depth (16-bit > 8-bit).
/// 3. Lossless over lossy (and PNG/TIFF over uncompressed BMP).
/// 4. Higher codec-weighted bitrate / file size for lossy formats (>5% difference).
/// 5. Exact pixel count.
/// 6. Richer metadata (EXIF / wide-gamut ICC).
/// 7. Non-copy filename (e.g. `photo.jpg` beats `photo copy.jpg` / `photo (1).jpg`).
/// 8. Shallower path depth, earlier modification time, shorter filename, natural path order.
pub fn compare_quality(
    a: &ImageMetadata,
    b: &ImageMetadata,
    group_stems: &HashSet<String>,
    root: Option<&Path>,
) -> CmpOrdering {
    let px_a = a.pixels();
    let px_b = b.pixels();

    // 1. Meaningful resolution advantage (> 2% more pixels).
    if px_a > 0 && px_b > 0 {
        let hi = px_a.max(px_b) as f64;
        let lo = px_a.min(px_b) as f64;
        if hi / lo > 1.02 {
            // Guard against a severely starved lossy upscale beating a crisp native image.
            let (bigger, smaller) = if px_a > px_b { (a, b) } else { (b, a) };
            let starved_upscale = !bigger.format.is_lossless()
                && bigger.bits_per_pixel() < 0.12
                && smaller.bits_per_pixel() > 1.0;
            if !starved_upscale {
                return px_b.cmp(&px_a);
            }
        }
    }

    // 2. Higher bit depth.
    if a.bit_depth != b.bit_depth {
        return b.bit_depth.cmp(&a.bit_depth);
    }

    // 3. Lossless beats lossy; modern lossless (PNG/TIFF/WebP-L) beats uncompressed BMP.
    let lossless_tier = |fmt: FormatKind| match fmt {
        FormatKind::LosslessHigh => 2u8,
        FormatKind::LosslessUncompressed => 1u8,
        _ => 0u8,
    };
    let tier_a = lossless_tier(a.format);
    let tier_b = lossless_tier(b.format);
    if tier_a != tier_b {
        return tier_b.cmp(&tier_a);
    }

    // 4. For lossy images at comparable resolution, higher codec-weighted bitrate wins.
    if !a.format.is_lossless() && !b.format.is_lossless() {
        let eff_a = a.size as f64 * a.format.bitrate_weight();
        let eff_b = b.size as f64 * b.format.bitrate_weight();
        if eff_a > 0.0 && eff_b > 0.0 {
            let ratio = eff_a.max(eff_b) / eff_a.min(eff_b);
            if ratio > 1.05 {
                return eff_b.total_cmp(&eff_a);
            }
        }
    }

    // 5. Exact pixel count.
    if px_a != px_b {
        return px_b.cmp(&px_a);
    }

    // 6. Metadata richness (EXIF + wide-gamut ICC).
    let meta_cmp = b.metadata_score().cmp(&a.metadata_score());
    if meta_cmp != CmpOrdering::Equal {
        return meta_cmp;
    }

    // 7. Non-copy filename beats auto-suffixed copy (`photo copy.jpg`, `photo (1).jpg`, `photo 2.jpg`).
    let is_copy = |meta: &ImageMetadata| {
        let stem = file_stem_lower(&meta.path);
        copy_base_stem(&stem).is_some_and(|base| group_stems.contains(base))
    };
    let copy_a = is_copy(a);
    let copy_b = is_copy(b);
    if copy_a != copy_b {
        return copy_a.cmp(&copy_b);
    }

    // 8. Shallower path, earlier modification time, shorter name, natural path order.
    let depth_cmp = path_depth(&a.path, root).cmp(&path_depth(&b.path, root));
    if depth_cmp != CmpOrdering::Equal {
        return depth_cmp;
    }
    let mtime_cmp = a.modified.cmp(&b.modified);
    if mtime_cmp != CmpOrdering::Equal {
        return mtime_cmp;
    }
    let name_a = file_name_str(&a.path);
    let name_b = file_name_str(&b.path);
    let len_cmp = name_a.len().cmp(&name_b.len());
    if len_cmp != CmpOrdering::Equal {
        return len_cmp;
    }
    natural_str_cmp(&a.path.to_string_lossy(), &b.path.to_string_lossy())
}

/// Explain why `keeper` was selected over `other` in a short human-readable string.
pub fn explain_keep_reason(
    keeper: &ImageMetadata,
    others: &[&ImageMetadata],
    kind: MatchKind,
) -> String {
    if kind == MatchKind::Exact {
        return "Exact copies".to_owned();
    }
    if others
        .iter()
        .any(|o| keeper.pixels() > o.pixels() && keeper.pixels() * 100 > o.pixels() * 102)
    {
        if let Some(smallest) = others.iter().min_by_key(|o| o.pixels()) {
            return format!(
                "Higher resolution ({}×{} vs {}×{})",
                keeper.width, keeper.height, smallest.width, smallest.height
            );
        }
    }
    if keeper.format.is_lossless() && others.iter().any(|o| !o.format.is_lossless()) {
        return format!("Lossless {} kept over lossy copy", keeper.format_name);
    }
    if keeper.bit_depth > others.iter().map(|o| o.bit_depth).min().unwrap_or(8) {
        return format!("Higher bit depth ({}-bit)", keeper.bit_depth);
    }
    if !keeper.format.is_lossless() && others.iter().any(|o| keeper.size > o.size) {
        if let Some(smaller) = others.iter().min_by_key(|o| o.size) {
            return format!(
                "Higher quality ({} vs {})",
                crate::messages::format_bytes(keeper.size),
                crate::messages::format_bytes(smaller.size)
            );
        }
    }
    if keeper.has_exif && others.iter().any(|o| !o.has_exif) {
        return "Same pixels (keeps EXIF metadata)".to_owned();
    }
    if kind == MatchKind::SamePixels {
        return "Same pixels (different format or metadata)".to_owned();
    }
    "Near-identical (highest quality kept)".to_owned()
}

/// Verified edge between two unique-representative IDs.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedEdge {
    pub a: usize,
    pub b: usize,
    pub kind: MatchKind,
    pub similarity: f32,
}

/// Assemble strictly keeper-anchored duplicate groups from exact byte clusters and
/// verified near-identical edges between representative indices.
///
/// Prevents transitive chaining drift: every member included in a group either shares
/// identical bytes with the keeper or directly passed Stage 4 verification against the keeper.
pub fn build_duplicate_groups(
    all_meta: &[ImageMetadata],
    exact_clusters: &[Vec<usize>],
    verified_edges: &[VerifiedEdge],
    root: Option<&Path>,
) -> Vec<DuplicateGroup> {
    // Map every file index to its exact-byte cluster representative.
    let mut rep_of: Vec<usize> = (0..all_meta.len()).collect();
    let mut exact_members: HashMap<usize, Vec<usize>> = HashMap::new();
    for cluster in exact_clusters {
        if cluster.len() < 2 {
            continue;
        }
        let rep = cluster[0];
        for &idx in cluster {
            rep_of[idx] = rep;
        }
        exact_members.insert(rep, cluster.clone());
    }

    // Build adjacency map among representatives from verified edges.
    let mut adj: HashMap<usize, HashMap<usize, (MatchKind, f32)>> = HashMap::new();
    for edge in verified_edges {
        let ra = rep_of[edge.a];
        let rb = rep_of[edge.b];
        if ra == rb {
            continue;
        }
        adj.entry(ra)
            .or_default()
            .insert(rb, (edge.kind, edge.similarity));
        adj.entry(rb)
            .or_default()
            .insert(ra, (edge.kind, edge.similarity));
    }

    // Collect connected components of representatives that have either an exact cluster
    // or at least one verified near-identical neighbor.
    let mut active_reps: Vec<usize> = exact_members
        .keys()
        .chain(adj.keys())
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    active_reps.sort_unstable();

    let mut visited: HashSet<usize> = HashSet::new();
    let mut groups: Vec<DuplicateGroup> = Vec::new();

    for start in active_reps {
        if !visited.insert(start) {
            continue;
        }
        let mut comp = vec![start];
        let mut stack = vec![start];
        while let Some(u) = stack.pop() {
            if let Some(neighbors) = adj.get(&u) {
                for &v in neighbors.keys() {
                    if visited.insert(v) {
                        comp.push(v);
                        stack.push(v);
                    }
                }
            }
        }

        // Expand component to all underlying files to compute stem set for copy detection,
        // then greedily extract keeper-anchored cliques so no unverified chain ever merges.
        let mut remaining_reps: Vec<usize> = comp;
        while !remaining_reps.is_empty() {
            // Find the single best file across remaining representatives.
            let mut all_remaining_files: Vec<usize> = Vec::new();
            for &r in &remaining_reps {
                if let Some(members) = exact_members.get(&r) {
                    all_remaining_files.extend(members.iter().copied());
                } else {
                    all_remaining_files.push(r);
                }
            }
            let stems: HashSet<String> = all_remaining_files
                .iter()
                .map(|&i| file_stem_lower(&all_meta[i].path))
                .collect();

            // Rank remaining representatives by their best member file.
            let best_file_for_rep = |r: usize| -> usize {
                let mut members = exact_members.get(&r).cloned().unwrap_or_else(|| vec![r]);
                members.sort_by(|&i, &j| compare_quality(&all_meta[i], &all_meta[j], &stems, root));
                members[0]
            };

            remaining_reps.sort_by(|&ra, &rb| {
                let fa = best_file_for_rep(ra);
                let fb = best_file_for_rep(rb);
                compare_quality(&all_meta[fa], &all_meta[fb], &stems, root)
            });

            let anchor_rep = remaining_reps.remove(0);
            let mut chosen_reps: Vec<(usize, MatchKind, f32)> =
                vec![(anchor_rep, MatchKind::Exact, 1.0)];
            let mut leftovers: Vec<usize> = Vec::new();

            for r in remaining_reps {
                if let Some(&(kind, sim)) = adj.get(&anchor_rep).and_then(|m| m.get(&r)) {
                    chosen_reps.push((r, kind, sim));
                } else {
                    leftovers.push(r);
                }
            }
            remaining_reps = leftovers;

            // Expand chosen reps into full file list.
            let mut entries: Vec<(usize, MatchKind, f32)> = Vec::new();
            for (rep, rep_kind, rep_sim) in chosen_reps {
                let members = exact_members
                    .get(&rep)
                    .cloned()
                    .unwrap_or_else(|| vec![rep]);
                for idx in members {
                    entries.push((idx, rep_kind, rep_sim));
                }
            }

            if entries.len() < 2 {
                continue;
            }

            let group_stems: HashSet<String> = entries
                .iter()
                .map(|&(i, _, _)| file_stem_lower(&all_meta[i].path))
                .collect();
            entries.sort_by(|&(ia, _, _), &(ib, _, _)| {
                compare_quality(&all_meta[ia], &all_meta[ib], &group_stems, root)
            });

            // Determine overall group match kind (relative to the keeper at index 0).
            let keeper_idx = entries[0].0;
            let keeper_rep = rep_of[keeper_idx];
            let mut all_exact = true;
            let mut all_same_pixels = true;
            let mut items: Vec<DuplicateItem> = Vec::with_capacity(entries.len());

            for (pos, &(idx, _, _)) in entries.iter().enumerate() {
                let (item_kind, item_sim) = if rep_of[idx] == keeper_rep {
                    (MatchKind::Exact, 1.0)
                } else {
                    adj.get(&keeper_rep)
                        .and_then(|m| m.get(&rep_of[idx]))
                        .copied()
                        .unwrap_or((MatchKind::NearIdentical, 0.99))
                };
                if pos > 0 {
                    if item_kind != MatchKind::Exact {
                        all_exact = false;
                    }
                    if item_kind == MatchKind::NearIdentical {
                        all_same_pixels = false;
                    }
                }
                let note = if pos == 0 {
                    "Best quality".to_owned()
                } else {
                    match item_kind {
                        MatchKind::Exact => "Exact copy".to_owned(),
                        MatchKind::SamePixels => "Same pixels".to_owned(),
                        MatchKind::NearIdentical => format!("{:.1}% match", item_sim * 100.0),
                    }
                };
                items.push(DuplicateItem {
                    meta: all_meta[idx].clone(),
                    keep: pos == 0,
                    match_kind: item_kind,
                    similarity: item_sim,
                    note,
                });
            }

            let group_kind = if all_exact {
                MatchKind::Exact
            } else if all_same_pixels {
                MatchKind::SamePixels
            } else {
                MatchKind::NearIdentical
            };
            let others: Vec<&ImageMetadata> = items[1..].iter().map(|i| &i.meta).collect();
            let reason = explain_keep_reason(&items[0].meta, &others, group_kind);
            if group_kind == MatchKind::Exact {
                items[0].note.clear();
                items[0].note.push_str("Original");
            }

            groups.push(DuplicateGroup {
                items,
                kind: group_kind,
                reason,
            });
        }
    }

    // Sort groups by recoverable space descending, then keeper path.
    groups.sort_by(|a, b| {
        b.recoverable_bytes()
            .cmp(&a.recoverable_bytes())
            .then_with(|| {
                natural_str_cmp(
                    &a.items[0].meta.path.to_string_lossy(),
                    &b.items[0].meta.path.to_string_lossy(),
                )
            })
    });
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8; 32]) -> String {
        use std::fmt::Write;
        bytes.iter().fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }

    fn make_synthetic_photo(w: usize, h: usize) -> RgbaImage {
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            let fy = y as f32 / h as f32;
            for x in 0..w {
                let fx = x as f32 / w as f32;
                let wave = ((fx * 19.0).sin() * (fy * 13.0).cos()) * 42.0;
                let ring = (((fx - 0.35).hypot(fy - 0.4) * 32.0).sin()) * 35.0;
                let r = (110.0 + fx * 90.0 + wave + ring).clamp(0.0, 255.0) as u8;
                let g = (95.0 + fy * 100.0 - wave * 0.6 + ring * 0.5).clamp(0.0, 255.0) as u8;
                let b =
                    (130.0 + (1.0 - fx) * 80.0 + wave * 0.3 - ring * 0.7).clamp(0.0, 255.0) as u8;
                let o = (y * w + x) * 4;
                data[o] = r;
                data[o + 1] = g;
                data[o + 2] = b;
                data[o + 3] = 255;
            }
        }
        RgbaImage::new(w, h, data)
    }

    fn meta(name: &str, w: u32, h: u32, size: u64, fmt: FormatKind) -> ImageMetadata {
        ImageMetadata {
            path: PathBuf::from(format!("/photos/{name}")),
            size,
            modified: UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
            width: w,
            height: h,
            frames: 1,
            bit_depth: 8,
            format: fmt,
            format_name: fmt.label().to_owned(),
            has_exif: false,
            has_wide_gamut: false,
            has_transparency: false,
        }
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            hex(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            hex(&sha256_bytes(long)),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn exact_clusters_group_small_and_large_identical_files() {
        let dir = std::env::temp_dir().join(format!("blickli-dedup-exact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = dir.join("small_a.bin");
        let p2 = dir.join("small_b.bin");
        let p3 = dir.join("small_diff.bin");
        std::fs::write(&p1, b"hello-world-12345").unwrap();
        std::fs::write(&p2, b"hello-world-12345").unwrap();
        std::fs::write(&p3, b"hello-world-99999").unwrap();

        // Large files (> 32 KB) that share identical first & last 16 KB but differ in the middle!
        let large_a = vec![0xABu8; 80_000];
        let mut large_b = large_a.clone();
        large_b[40_000] = 0xCD;
        let p4 = dir.join("large_1.bin");
        let p5 = dir.join("large_2.bin");
        let p6 = dir.join("large_mid_diff.bin");
        std::fs::write(&p4, &large_a).unwrap();
        std::fs::write(&p5, &large_a).unwrap();
        std::fs::write(&p6, &large_b).unwrap();

        let files = vec![
            (p1, 17),
            (p2, 17),
            (p3, 17),
            (p4, 80_000),
            (p5, 80_000),
            (p6, 80_000),
        ];
        let cancel = AtomicBool::new(false);
        let (clusters, reps) = find_exact_clusters(&files, &cancel, |_, _| {});
        assert_eq!(clusters, vec![vec![0, 1], vec![3, 4]]);
        assert_eq!(reps, vec![0, 2, 3, 5]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aspect_ratio_allows_resize_rounding_and_rejects_crops() {
        assert!(aspect_ratios_compatible(4032, 3024, 1000, 750));
        assert!(aspect_ratios_compatible(4032, 3024, 333, 250));
        assert!(aspect_ratios_compatible(1920, 1080, 1920, 1088));
        assert!(!aspect_ratios_compatible(1000, 750, 950, 750));
        assert!(!aspect_ratios_compatible(1000, 750, 750, 1000));
    }

    #[test]
    fn verify_pair_rejects_localized_blink_watermark_shift_color_and_alpha() {
        let base = make_synthetic_photo(256, 192);
        let ma = meta("a.png", 256, 192, 120_000, FormatKind::LosslessHigh);
        let mb = meta("b.jpg", 256, 192, 45_000, FormatKind::LossyJpeg);

        // Identical passes as SamePixels.
        let same = verify_pair(&base, &base, &ma, &mb);
        assert!(same.matched);
        assert_eq!(same.kind, Some(MatchKind::SamePixels));

        // Mild uniform ±2 quantization noise (simulating high-quality recompression) passes.
        let mut noisy = base.clone();
        for (i, ch) in noisy.data.iter_mut().enumerate() {
            if i % 4 != 3 {
                let delta = if (i % 2) == 0 { 2i16 } else { -2i16 };
                *ch = (i16::from(*ch) + delta).clamp(0, 255) as u8;
            }
        }
        let mild = verify_pair(&base, &noisy, &ma, &mb);
        assert!(mild.matched, "mild noise should match: {:?}", mild.metrics);
        assert_eq!(mild.kind, Some(MatchKind::NearIdentical));

        // 1. Small localized change (14×14 patch changed — blink/watermark/text).
        let mut blink = base.clone();
        for y in 60..74 {
            for x in 100..114 {
                let o = (y * 256 + x) * 4;
                blink.data[o] = blink.data[o].saturating_add(90);
                blink.data[o + 1] = blink.data[o + 1].saturating_sub(70);
            }
        }
        assert!(!verify_pair(&base, &blink, &ma, &mb).matched);

        // 2. Small camera pan (shifted by 4px horizontally).
        let mut shifted = base.clone();
        for y in 0..192 {
            for x in 0..256 {
                let sx = (x + 4).min(255);
                let dst = (y * 256 + x) * 4;
                let src = (y * 256 + sx) * 4;
                shifted.data[dst..dst + 4].copy_from_slice(&base.data[src..src + 4]);
            }
        }
        assert!(!verify_pair(&base, &shifted, &ma, &mb).matched);

        // 3. Brightness boost (+12 across all pixels).
        let mut brighter = base.clone();
        for px in brighter.data.chunks_exact_mut(4) {
            px[0] = px[0].saturating_add(12);
            px[1] = px[1].saturating_add(12);
            px[2] = px[2].saturating_add(12);
        }
        assert!(!verify_pair(&base, &brighter, &ma, &mb).matched);

        // 4. Warm color tint (+10 R, -8 B).
        let mut warm = base.clone();
        for px in warm.data.chunks_exact_mut(4) {
            px[0] = px[0].saturating_add(10);
            px[2] = px[2].saturating_sub(8);
        }
        assert!(!verify_pair(&base, &warm, &ma, &mb).matched);

        // 5. Transparent cutout vs opaque image.
        let mut cutout = base.clone();
        for y in 0..40 {
            for x in 0..40 {
                cutout.data[(y * 256 + x) * 4 + 3] = 0;
            }
        }
        assert!(!verify_pair(&base, &cutout, &ma, &mb).matched);
    }

    #[test]
    fn quality_ranking_keeps_higher_resolution_lossless_bitrate_metadata_and_original_name() {
        let empty = HashSet::new();
        let hi_res = meta("hi.jpg", 4000, 3000, 1_500_000, FormatKind::LossyJpeg);
        let lo_res = meta("lo.png", 1600, 1200, 3_000_000, FormatKind::LosslessHigh);
        assert_eq!(
            compare_quality(&hi_res, &lo_res, &empty, None),
            CmpOrdering::Less
        );

        let png = meta("a.png", 2000, 1500, 2_500_000, FormatKind::LosslessHigh);
        let jpg_hi = meta("b.jpg", 2000, 1500, 1_800_000, FormatKind::LossyJpeg);
        let jpg_lo = meta("c.jpg", 2000, 1500, 400_000, FormatKind::LossyJpeg);
        let bmp = meta(
            "d.bmp",
            2000,
            1500,
            9_000_000,
            FormatKind::LosslessUncompressed,
        );
        assert_eq!(
            compare_quality(&png, &jpg_hi, &empty, None),
            CmpOrdering::Less
        );
        assert_eq!(compare_quality(&png, &bmp, &empty, None), CmpOrdering::Less);
        assert_eq!(
            compare_quality(&jpg_hi, &jpg_lo, &empty, None),
            CmpOrdering::Less
        );

        let orig = meta("beach.jpg", 2000, 1500, 1_000_000, FormatKind::LossyJpeg);
        let copy = meta(
            "beach copy.jpg",
            2000,
            1500,
            1_000_000,
            FormatKind::LossyJpeg,
        );
        let copy_num = meta(
            "beach (1).jpg",
            2000,
            1500,
            1_000_000,
            FormatKind::LossyJpeg,
        );
        let stems: HashSet<String> = ["beach", "beach copy", "beach (1)"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            compare_quality(&orig, &copy, &stems, None),
            CmpOrdering::Less
        );
        assert_eq!(
            compare_quality(&orig, &copy_num, &stems, None),
            CmpOrdering::Less
        );
    }

    #[test]
    fn keeper_anchored_grouping_blocks_transitive_chaining() {
        // 0 ~ 1 and 1 ~ 2 are verified, but 0 ~ 2 is NOT verified!
        // Keeper 0 must NOT pull 2 into its group.
        let m0 = meta("a.png", 2000, 1500, 4_000_000, FormatKind::LosslessHigh);
        let m1 = meta("b.jpg", 2000, 1500, 1_200_000, FormatKind::LossyJpeg);
        let m2 = meta("c.jpg", 2000, 1500, 800_000, FormatKind::LossyJpeg);
        let edges = vec![
            VerifiedEdge {
                a: 0,
                b: 1,
                kind: MatchKind::NearIdentical,
                similarity: 0.992,
            },
            VerifiedEdge {
                a: 1,
                b: 2,
                kind: MatchKind::NearIdentical,
                similarity: 0.991,
            },
        ];
        let groups = build_duplicate_groups(&[m0, m1, m2], &[], &edges, None);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].items.len(), 2);
        assert_eq!(groups[0].items[0].meta.path, PathBuf::from("/photos/a.png"));
        assert_eq!(groups[0].items[1].meta.path, PathBuf::from("/photos/b.jpg"));
    }
}
