//! Image I/O backend for `ImageDecoder`. Runs on worker threads; only finished
//! `CGImage` values cross threads.

use std::path::Path;
use std::time::SystemTime;

use blickli_core::{FileDates, ImageDecoder};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CFURL,
};
use objc2_core_graphics::CGImage;
use objc2_image_io::{
    kCGImagePropertyColorModel, kCGImagePropertyExifApertureValue,
    kCGImagePropertyExifDateTimeOriginal, kCGImagePropertyExifDictionary,
    kCGImagePropertyExifExposureTime, kCGImagePropertyExifFNumber, kCGImagePropertyExifFocalLength,
    kCGImagePropertyExifISOSpeedRatings, kCGImagePropertyExifLensModel,
    kCGImagePropertyGIFDelayTime, kCGImagePropertyGIFDictionary,
    kCGImagePropertyGIFUnclampedDelayTime, kCGImagePropertyGPSDictionary,
    kCGImagePropertyGPSLatitude, kCGImagePropertyGPSLatitudeRef, kCGImagePropertyGPSLongitude,
    kCGImagePropertyGPSLongitudeRef, kCGImagePropertyOrientation, kCGImagePropertyPixelHeight,
    kCGImagePropertyPixelWidth, kCGImagePropertyProfileName, kCGImagePropertyTIFFDictionary,
    kCGImagePropertyTIFFMake, kCGImagePropertyTIFFModel, kCGImagePropertyWebPDelayTime,
    kCGImagePropertyWebPDictionary, kCGImagePropertyWebPUnclampedDelayTime,
    kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailFromImageIfAbsent,
    kCGImageSourceCreateThumbnailWithTransform, kCGImageSourceShouldCache,
    kCGImageSourceShouldCacheImmediately, kCGImageSourceThumbnailMaxPixelSize, CGImageSource,
};

use crate::bitmap;

/// Image I/O metadata: values of any type under string keys.
pub(crate) type Properties = CFDictionary<CFString, CFType>;

/// Oriented pixel dimensions read from the image header without decoding pixels.
pub fn image_dimensions(path: &Path) -> Option<(i64, i64)> {
    let src = open_source(path)?;
    source_dimensions(&src)
}

fn source_dimensions(src: &CGImageSource) -> Option<(i64, i64)> {
    let props = source_properties(src)?;
    shown_dimensions(&props)
}

/// Swap width and height for EXIF orientations 5–8 to match decoded output.
pub(crate) fn shown_dimensions(props: &Properties) -> Option<(i64, i64)> {
    let width = integer(props, unsafe { kCGImagePropertyPixelWidth })?;
    let height = integer(props, unsafe { kCGImagePropertyPixelHeight })?;
    let on_its_side = integer(props, unsafe { kCGImagePropertyOrientation })
        .is_some_and(|orientation| (5..=8).contains(&orientation));
    Some(if on_its_side {
        (height, width)
    } else {
        (width, height)
    })
}

/// Key-value metadata rows from the image header for the Info panel and EXIF overlay.
pub fn image_info(path: &Path) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let Some(props) = open_source(path).and_then(|src| source_properties(&src)) else {
        return rows;
    };
    unsafe {
        if let Some((width, height)) = shown_dimensions(&props) {
            rows.push(("Dimensions".into(), format!("{width} × {height}")));
        }
        if let Some(model) = text(&props, kCGImagePropertyColorModel) {
            rows.push(("Color model".into(), model));
        }
        if let Some(profile) = text(&props, kCGImagePropertyProfileName) {
            rows.push(("Color profile".into(), profile));
        }

        if let Some(tiff) = sub_dictionary(&props, kCGImagePropertyTIFFDictionary) {
            let make = text(&tiff, kCGImagePropertyTIFFMake);
            let model = text(&tiff, kCGImagePropertyTIFFModel);
            let camera = match (make, model) {
                (Some(make), Some(model)) if model.starts_with(&make) => model,
                (Some(make), Some(model)) => format!("{make} {model}"),
                (Some(make), None) => make,
                (None, Some(model)) => model,
                (None, None) => String::new(),
            };
            if !camera.is_empty() {
                rows.push(("Camera".into(), camera));
            }
        }

        if let Some(exif) = sub_dictionary(&props, kCGImagePropertyExifDictionary) {
            if let Some(lens) = text(&exif, kCGImagePropertyExifLensModel) {
                rows.push(("Lens".into(), lens));
            }
            if let Some(taken) = text(&exif, kCGImagePropertyExifDateTimeOriginal) {
                let shown = crate::exif_date_text(&taken).unwrap_or(taken);
                rows.push(("Taken".into(), shown));
            }
            if let Some(seconds) = decimal(&exif, kCGImagePropertyExifExposureTime) {
                rows.push(("Exposure".into(), exposure(seconds)));
            }
            let aperture = decimal(&exif, kCGImagePropertyExifFNumber).or_else(|| {
                decimal(&exif, kCGImagePropertyExifApertureValue).map(|av| 2.0_f64.powf(av / 2.0))
            });
            if let Some(aperture) = aperture {
                rows.push(("Aperture".into(), format!("f/{aperture:.1}")));
            }
            if let Some(iso) = first_number(&exif, kCGImagePropertyExifISOSpeedRatings) {
                rows.push(("ISO".into(), format!("{iso}")));
            }
            if let Some(focal) = decimal(&exif, kCGImagePropertyExifFocalLength) {
                rows.push(("Focal length".into(), format!("{focal:.0} mm")));
            }
        }

        if let Some(gps) = sub_dictionary(&props, kCGImagePropertyGPSDictionary) {
            let lat = decimal(&gps, kCGImagePropertyGPSLatitude);
            let lon = decimal(&gps, kCGImagePropertyGPSLongitude);
            if let (Some(lat), Some(lon)) = (lat, lon) {
                let lat_ref = text(&gps, kCGImagePropertyGPSLatitudeRef).unwrap_or_default();
                let lon_ref = text(&gps, kCGImagePropertyGPSLongitudeRef).unwrap_or_default();
                rows.push((
                    "Location".into(),
                    format!("{lat:.5}° {lat_ref}, {lon:.5}° {lon_ref}"),
                ));
            }
        }
    }
    rows
}

fn exposure(seconds: f64) -> String {
    if seconds <= 0.0 {
        return String::new();
    }
    // Cameras show slow exposures in decimals: 0.8 s, not 1/1 s.
    if seconds >= 0.3 {
        format!("{} s", (seconds * 10.0).round() / 10.0)
    } else {
        format!("1/{:.0} s", 1.0 / seconds)
    }
}

pub(crate) fn text(dict: &Properties, key: &CFString) -> Option<String> {
    let value = dict.get(key)?.downcast::<CFString>().ok()?.to_string();
    (!value.trim().is_empty()).then_some(value)
}

pub(crate) fn integer(dict: &Properties, key: &CFString) -> Option<i64> {
    dict.get(key)?.downcast::<CFNumber>().ok()?.as_i64()
}

fn decimal(dict: &Properties, key: &CFString) -> Option<f64> {
    dict.get(key)?.downcast::<CFNumber>().ok()?.as_f64()
}

/// ISO arrives as an array of one number.
fn first_number(dict: &Properties, key: &CFString) -> Option<i64> {
    let value = dict.get(key)?;
    if let Ok(number) = value.clone().downcast::<CFNumber>() {
        return number.as_i64();
    }
    let array = value.downcast::<objc2_core_foundation::CFArray>().ok()?;
    let array: CFRetained<objc2_core_foundation::CFArray<CFType>> =
        unsafe { CFRetained::cast_unchecked(array) };
    array
        .iter()
        .next()
        .and_then(|first| first.downcast::<CFNumber>().ok())
        .and_then(|number| number.as_i64())
}

pub(crate) fn sub_dictionary(dict: &Properties, key: &CFString) -> Option<CFRetained<Properties>> {
    let value = dict.get(key)?.downcast::<CFDictionary>().ok()?;
    Some(unsafe { CFRetained::cast_unchecked(value) })
}

pub struct ImageIoDecoder;

/// EXIF capture date from the header, no decode.
fn exif_date(path: &Path) -> Option<SystemTime> {
    let src = open_source(path)?;
    let props = source_properties(&src)?;
    let exif = sub_dictionary(&props, unsafe { kCGImagePropertyExifDictionary })?;
    let taken = text(&exif, unsafe { kCGImagePropertyExifDateTimeOriginal })?;
    blickli_core::parse_exif_datetime(&taken)
}

/// Finder's "date added".
fn date_added(path: &Path) -> Option<SystemTime> {
    use objc2_foundation::{NSArray, NSURLAddedToDirectoryDateKey, NSURL};
    let url = NSURL::from_file_path(path)?;
    let keys = NSArray::from_slice(&[unsafe { NSURLAddedToDirectoryDateKey }]);
    let values = url.resourceValuesForKeys_error(&keys).ok()?;
    let date = values.objectForKey(unsafe { NSURLAddedToDirectoryDateKey })?;
    let date = date.downcast::<objc2_foundation::NSDate>().ok()?;
    let secs = date.timeIntervalSince1970();
    std::time::Duration::try_from_secs_f64(secs)
        .ok()
        .map(|d| std::time::UNIX_EPOCH + d)
}

fn open_source(path: &Path) -> Option<CFRetained<CGImageSource>> {
    let url = CFURL::from_file_path(path)?;
    unsafe { CGImageSource::with_url(&url, None) }
}

/// Open an image for a one-off decode, without Image I/O keeping the pixels.
pub(crate) fn open_source_uncached(path: &Path) -> Option<CFRetained<CGImageSource>> {
    let url = CFURL::from_file_path(path)?;
    unsafe {
        let no: &CFBoolean = CFBoolean::new(false);
        let opts: CFRetained<CFDictionary<CFString, CFType>> =
            CFDictionary::from_slices(&[kCGImageSourceShouldCache], &[no.as_ref()]);
        CGImageSource::with_url(&url, Some(opts.as_ref()))
    }
}

/// Header properties of the primary image.
pub(crate) fn source_properties(src: &CGImageSource) -> Option<CFRetained<Properties>> {
    unsafe {
        let props = src.properties_at_index(src.primary_image_index(), None)?;
        Some(CFRetained::cast_unchecked(props))
    }
}

/// A full decode, turned upright and at most `max_px` on its long edge.
pub(crate) fn decode_upright(src: &CGImageSource, max_px: i32) -> Option<CFRetained<CGImage>> {
    thumbnail_from_source(src, max_px, unsafe {
        kCGImageSourceCreateThumbnailFromImageAlways
    })
}

/// A capped, oriented decode. `from_image` is
/// `Always` for a real decode and `IfAbsent` to accept the file's embedded preview.
fn thumbnail_from_source(
    src: &CGImageSource,
    max_px: i32,
    from_image: &'static CFString,
) -> Option<CFRetained<CGImage>> {
    unsafe {
        let idx = src.primary_image_index();
        let yes: &CFBoolean = CFBoolean::new(true);
        let size = CFNumber::new_i32(max_px);
        let opts: CFRetained<CFDictionary<CFString, CFType>> = CFDictionary::from_slices(
            &[
                from_image,
                kCGImageSourceThumbnailMaxPixelSize,
                kCGImageSourceCreateThumbnailWithTransform,
                kCGImageSourceShouldCacheImmediately,
            ],
            &[yes.as_ref(), size.as_ref(), yes.as_ref(), yes.as_ref()],
        );
        src.thumbnail_at_index(idx, Some(opts.as_ref()))
    }
}

impl ImageDecoder for ImageIoDecoder {
    type Image = CFRetained<CGImage>;

    fn decode(&self, path: &Path, max_px: i32) -> Option<Self::Image> {
        objc2::rc::autoreleasepool(|_| {
            let src = open_source_uncached(path)?;
            decode_upright(&src, max_px)
        })
    }

    /// Use the embedded thumbnail if it is at least half `max_px` (or already full-size);
    /// otherwise decode from the same open `CGImageSource`.
    fn decode_thumb(&self, path: &Path, max_px: i32) -> Option<Self::Image> {
        objc2::rc::autoreleasepool(|_| {
            let src = open_source_uncached(path)?;
            let fast = thumbnail_from_source(&src, max_px, unsafe {
                kCGImageSourceCreateThumbnailFromImageIfAbsent
            });
            if let Some(image) = &fast {
                let (width, height) = bitmap::size(image);
                let long_edge = width.max(height);
                if long_edge * 2 >= max_px as usize {
                    return fast;
                }
                // Avoid double-decoding small images that are already at native size.
                if let Some((w, h)) = source_dimensions(&src) {
                    if long_edge >= w.max(h).max(0) as usize {
                        return fast;
                    }
                }
            }
            decode_upright(&src, max_px).or(fast)
        })
    }

    fn dimensions(&self, path: &Path) -> Option<(i64, i64)> {
        objc2::rc::autoreleasepool(|_| image_dimensions(path))
    }

    fn file_dates(&self, path: &Path, want_exif: bool) -> FileDates {
        objc2::rc::autoreleasepool(|_| FileDates {
            exif_date: want_exif.then(|| exif_date(path)).flatten(),
            added: date_added(path),
            exif_loaded: want_exif,
            added_loaded: true,
        })
    }

    /// Decode all frames of an animated GIF/WebP up front; falls back to still if over budget.
    fn decode_frames(&self, path: &Path) -> Option<Vec<(Self::Image, f64)>> {
        if !is_animated_ext(path) {
            return None;
        }
        objc2::rc::autoreleasepool(|_| {
            let src = open_source(path)?;
            unsafe {
                let count = src.count();
                if count < 2 {
                    return None;
                }
                const FRAME_BUDGET_BYTES: usize = 256 * 1024 * 1024;
                let (w, h) = source_dimensions(&src)?;
                let estimated_pixels = usize::try_from(w)
                    .ok()?
                    .checked_mul(usize::try_from(h).ok()?)?;
                let frame_table = count.checked_mul(std::mem::size_of::<(Self::Image, f64)>())?;
                let mut remaining = FRAME_BUDGET_BYTES.checked_sub(frame_table)?;
                if estimated_pixels.checked_mul(4)?.checked_mul(count)? > remaining {
                    return None;
                }
                // Decode now, on this thread, not lazily at first draw.
                let yes: &CFBoolean = CFBoolean::new(true);
                let decode_now: CFRetained<CFDictionary<CFString, CFType>> =
                    CFDictionary::from_slices(
                        &[kCGImageSourceShouldCacheImmediately],
                        &[yes.as_ref()],
                    );
                let mut frames = Vec::with_capacity(count);
                for index in 0..count {
                    let image = src.image_at_index(index, Some(decode_now.as_ref()))?;
                    remaining = remaining.checked_sub(crate::image_cost(&image))?;
                    frames.push((image, frame_delay(&src, index)));
                }
                Some(frames)
            }
        })
    }
}

pub fn is_animated_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif") || ext.eq_ignore_ascii_case("webp"))
}

/// A frame's delay in seconds; zero or missing means 0.1 s, as in
/// browsers.
fn frame_delay(src: &CGImageSource, index: usize) -> f64 {
    let delay = unsafe {
        src.properties_at_index(index, None).and_then(|props| {
            let props: CFRetained<Properties> = CFRetained::cast_unchecked(props);
            let delay = |format, unclamped, clamped| {
                let format = sub_dictionary(&props, format)?;
                decimal(&format, unclamped)
                    .filter(|&d| d > 0.0)
                    .or_else(|| decimal(&format, clamped))
            };
            delay(
                kCGImagePropertyGIFDictionary,
                kCGImagePropertyGIFUnclampedDelayTime,
                kCGImagePropertyGIFDelayTime,
            )
            .or_else(|| {
                delay(
                    kCGImagePropertyWebPDictionary,
                    kCGImagePropertyWebPUnclampedDelayTime,
                    kCGImagePropertyWebPDelayTime,
                )
            })
        })
    };
    delay.filter(|&d| d > 0.011).unwrap_or(0.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn animated_gifs_decode_every_frame() {
        let dir = TempDir::new("animated");
        let path = dir.join("a.gif");
        std::fs::write(&path, crate::e2e::ANIMATED_GIF).unwrap();
        let frames = ImageIoDecoder.decode_frames(&path).expect("animated");
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|(_, delay)| *delay > 0.0));
        assert!(ImageIoDecoder
            .decode_frames(Path::new("/x/a.jpg"))
            .is_none());
    }

    #[test]
    fn exposures_read_as_a_camera_shows_them() {
        assert_eq!(exposure(1.0 / 250.0), "1/250 s");
        assert_eq!(exposure(0.25), "1/4 s");
        assert_eq!(exposure(0.8), "0.8 s");
        assert_eq!(exposure(2.5), "2.5 s");
        assert_eq!(exposure(30.0), "30 s");
        assert_eq!(exposure(0.0), "");
    }

    #[test]
    fn a_photo_on_its_side_reports_its_shown_size() {
        // Stored 4×2 with EXIF orientation 6: shown 2×4.
        let dir = TempDir::new("rotated");
        let path = dir.join("a.jpg");
        std::fs::write(&path, include_bytes!("../testdata/rotated-6.jpg")).unwrap();
        assert_eq!(image_dimensions(&path), Some((2, 4)));
        let decoded = ImageIoDecoder.decode(&path, 100).expect("decodes");
        assert_eq!(bitmap::size(&decoded), (2, 4));
    }
}
