//! Shared helpers for the app's tests: images from raw pixels, and image files.

use std::path::Path;

use blickli_core::dedup::RgbaImage;
pub(crate) use blickli_core::testing::{edited, panned, recolored, TempDir};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, CFURL};
use objc2_core_graphics::{CGColorSpace, CGImage, CGImageAlphaInfo};
use objc2_image_io::{kCGImageDestinationLossyCompressionQuality, CGImageDestination};

use crate::bitmap::{self, Bitmap};

/// An RGBA image whose pixel at `(x, y)` is `color(x, y)`.
pub(crate) fn pixels(
    width: usize,
    height: usize,
    color: impl Fn(usize, usize) -> [u8; 4],
) -> RgbaImage {
    let color = &color;
    let data = (0..height)
        .flat_map(|y| (0..width).flat_map(move |x| color(x, y)))
        .collect();
    RgbaImage::new(width, height, data)
}

/// An sRGB image without an alpha channel.
pub(crate) fn opaque_image(pixels: &RgbaImage) -> CFRetained<CGImage> {
    image(pixels, bitmap::srgb(), CGImageAlphaInfo::NoneSkipLast)
}

/// An sRGB image with an alpha channel, even where every pixel is opaque.
pub(crate) fn alpha_image(pixels: &RgbaImage) -> CFRetained<CGImage> {
    image(pixels, bitmap::srgb(), CGImageAlphaInfo::PremultipliedLast)
}

/// An image with the straight-alpha `pixels` read as colors in `space`.
pub(crate) fn image(
    pixels: &RgbaImage,
    space: Option<CFRetained<CGColorSpace>>,
    info: CGImageAlphaInfo,
) -> CFRetained<CGImage> {
    let mut bitmap = Bitmap::new(pixels.width, pixels.height, space, info).unwrap();
    let out = bitmap.rows_mut().flat_map(|row| row.chunks_exact_mut(4));
    for (out, px) in out.zip(pixels.data.chunks_exact(4)) {
        let a = u32::from(px[3]);
        for (out, &value) in out.iter_mut().zip(&px[..3]) {
            *out = ((u32::from(value) * a + 127) / 255) as u8;
        }
        out[3] = px[3];
    }
    bitmap.image().unwrap()
}

/// Write `image` in the format its extension names, at `quality` if the format is lossy.
pub(crate) fn write_image(image: &CGImage, path: &Path, quality: f64) {
    let uti = match path.extension().and_then(|ext| ext.to_str()) {
        Some("jpg") => "public.jpeg",
        Some("png") => "public.png",
        Some("tiff") => "public.tiff",
        Some("bmp") => "com.microsoft.bmp",
        other => panic!("no test writer for {other:?}"),
    };
    let url = CFURL::from_file_path(path).unwrap();
    unsafe {
        let destination =
            CGImageDestination::with_url(&url, &CFString::from_str(uti), 1, None).unwrap();
        let quality = CFNumber::new_f64(quality);
        let options = CFDictionary::<CFString, CFType>::from_slices(
            &[kCGImageDestinationLossyCompressionQuality],
            &[quality.as_ref()],
        );
        destination.add_image(image, Some(options.as_opaque()));
        assert!(destination.finalize(), "cannot write {}", path.display());
    }
}
