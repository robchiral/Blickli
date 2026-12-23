//! Test support, shared with the app crate through the `testing` feature.

use std::ops::{Deref, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::dedup::RgbaImage;

/// An empty folder of the test's own, deleted when dropped, even if the test panics.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("blickli-{tag}-{pid}-{n}"));
        // A killed run with the same process ID may have left one behind.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        self
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A copy of `image` with `change` applied to each RGBA pixel in `xs` × `ys`.
pub fn edited(
    image: &RgbaImage,
    xs: Range<usize>,
    ys: Range<usize>,
    change: impl Fn(&mut [u8]),
) -> RgbaImage {
    let mut copy = image.clone();
    for y in ys {
        let row = &mut copy.data[(y * image.width + xs.start) * 4..][..xs.len() * 4];
        row.chunks_exact_mut(4).for_each(&change);
    }
    copy
}

/// A copy of `image` with `change` applied to every RGBA pixel.
pub fn recolored(image: &RgbaImage, change: impl Fn(&mut [u8])) -> RgbaImage {
    edited(image, 0..image.width, 0..image.height, change)
}

/// A copy of `image` as if the camera had moved `by` pixels to the right.
pub fn panned(image: &RgbaImage, by: usize) -> RgbaImage {
    let mut copy = image.clone();
    for y in 0..image.height {
        for x in 0..image.width {
            let to = (y * image.width + x) * 4;
            let from = (y * image.width + (x + by).min(image.width - 1)) * 4;
            copy.data[to..to + 4].copy_from_slice(&image.data[from..from + 4]);
        }
    }
    copy
}
