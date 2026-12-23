//! 8-bit Core Graphics bitmaps: color spaces, drawing, and direct pixel access.

use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    kCGColorSpaceDisplayP3, kCGColorSpaceSRGB, CGBitmapContextCreate, CGBitmapContextCreateImage,
    CGBitmapContextGetBytesPerRow, CGBitmapContextGetData, CGColorSpace, CGColorSpaceModel,
    CGContext, CGImage, CGImageAlphaInfo, CGInterpolationQuality,
};

pub(crate) fn srgb() -> Option<CFRetained<CGColorSpace>> {
    CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
}

/// Width and height in pixels.
pub(crate) fn size(image: &CGImage) -> (usize, usize) {
    (CGImage::width(Some(image)), CGImage::height(Some(image)))
}

pub(crate) fn has_alpha_channel(image: &CGImage) -> bool {
    !matches!(
        CGImage::alpha_info(Some(image)),
        CGImageAlphaInfo::None | CGImageAlphaInfo::NoneSkipFirst | CGImageAlphaInfo::NoneSkipLast
    )
}

/// The four-byte pixel layout that keeps `image`'s alpha channel, if it has one.
fn rgb_layout(image: &CGImage) -> CGImageAlphaInfo {
    if has_alpha_channel(image) {
        CGImageAlphaInfo::PremultipliedLast
    } else {
        CGImageAlphaInfo::NoneSkipLast
    }
}

/// Pick a non-extended 8-bit output-capable RGB `CGColorSpace` for `image`.
/// Extended-range HDR spaces (`ExtendedSRGB`, `ExtendedDisplayP3`, etc.) report
/// `supports_output == true` yet fail 8-bit `CGBitmapContextCreate`, so map them
/// to Display P3 (when wide-gamut) or sRGB.
pub(crate) fn output_rgb_space(image: &CGImage) -> Option<CFRetained<CGColorSpace>> {
    if let Some(space) = CGImage::color_space(Some(image)) {
        if CGColorSpace::model(Some(&space)) == CGColorSpaceModel::RGB {
            if space.supports_output() && !space.uses_extended_range() {
                return Some(space);
            }
            if space.is_wide_gamut_rgb() {
                if let Some(p3) = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceDisplayP3 })) {
                    return Some(p3);
                }
            }
        }
    }
    srgb()
}

/// The color space and layout for redrawing `image` without changing its kind.
pub(crate) fn bitmap_format(
    image: &CGImage,
) -> (Option<CFRetained<CGColorSpace>>, CGImageAlphaInfo) {
    let info = rgb_layout(image);
    // Preserve a standard grayscale space when supported by 8-bit CGBitmapContext.
    if info == CGImageAlphaInfo::NoneSkipLast {
        if let Some(space) = CGImage::color_space(Some(image)) {
            if CGColorSpace::model(Some(&space)) == CGColorSpaceModel::Monochrome
                && space.supports_output()
                && !space.uses_extended_range()
            {
                return (Some(space), CGImageAlphaInfo::None);
            }
        }
    }
    (output_rgb_space(image), info)
}

/// Create an 8-bit `CGBitmapContext`, retrying in sRGB if CoreGraphics rejects `space`.
/// Returns both the context and the actual `CGColorSpace` backing it.
pub(crate) fn make_bitmap_context(
    width: usize,
    height: usize,
    bytes_per_row: usize,
    space: Option<CFRetained<CGColorSpace>>,
    info: CGImageAlphaInfo,
) -> Option<(CFRetained<CGContext>, Option<CFRetained<CGColorSpace>>)> {
    let create = |bytes_per_row, space: Option<&CGColorSpace>, info: CGImageAlphaInfo| unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            bytes_per_row,
            space,
            info.0,
        )
    };
    if let Some(context) = create(bytes_per_row, space.as_deref(), info) {
        return Some((context, space));
    }
    let space = srgb();
    let info = if info == CGImageAlphaInfo::None {
        CGImageAlphaInfo::NoneSkipLast
    } else {
        info
    };
    let bytes_per_row = if bytes_per_row == 0 {
        0
    } else {
        width.checked_mul(4)?
    };
    Some((create(bytes_per_row, space.as_deref(), info)?, space))
}

/// Draw `image` scaled to fill a `width` × `height` context.
pub(crate) fn draw_filling(
    context: &CGContext,
    image: &CGImage,
    (width, height): (usize, usize),
    quality: CGInterpolationQuality,
) {
    CGContext::set_interpolation_quality(Some(context), quality);
    CGContext::draw_image(
        Some(context),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width as f64, height as f64),
        ),
        Some(image),
    );
}

/// A bitmap of four-byte RGBA or RGBX pixels whose rows can be read and written directly.
pub(crate) struct Bitmap {
    context: CFRetained<CGContext>,
    /// The space in use: sRGB if CoreGraphics rejected the one asked for.
    pub(crate) space: Option<CFRetained<CGColorSpace>>,
    width: usize,
    height: usize,
    stride: usize,
}

impl Bitmap {
    /// `info` is `PremultipliedLast` or `NoneSkipLast`.
    pub(crate) fn new(
        width: usize,
        height: usize,
        space: Option<CFRetained<CGColorSpace>>,
        info: CGImageAlphaInfo,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let row_bytes = width.checked_mul(4)?;
        let (context, space) = make_bitmap_context(width, height, row_bytes, space, info)?;
        let stride = CGBitmapContextGetBytesPerRow(Some(&context));
        let readable = stride >= row_bytes && !CGBitmapContextGetData(Some(&context)).is_null();
        readable.then_some(Bitmap {
            context,
            space,
            width,
            height,
            stride,
        })
    }

    /// `image` at its own size, in RGB, with an alpha channel only if it has one.
    pub(crate) fn from_image(image: &CGImage) -> Option<Self> {
        let (width, height) = size(image);
        let mut bitmap = Self::new(width, height, output_rgb_space(image), rgb_layout(image))?;
        bitmap.draw(image, CGInterpolationQuality::None);
        Some(bitmap)
    }

    /// Draw `image` over the whole bitmap.
    pub(crate) fn draw(&mut self, image: &CGImage, quality: CGInterpolationQuality) {
        draw_filling(&self.context, image, (self.width, self.height), quality);
    }

    /// Rows from the top, each exactly `width * 4` bytes.
    pub(crate) fn rows(&self) -> impl Iterator<Item = &[u8]> {
        let data = CGBitmapContextGetData(Some(&self.context)) as *const u8;
        // SAFETY: `new` checked the pointer. The context owns `stride * height` bytes for
        // as long as `self` lives, and only `&mut self` methods write to them.
        let bytes = unsafe { std::slice::from_raw_parts(data, self.stride * self.height) };
        bytes
            .chunks_exact(self.stride)
            .map(|row| &row[..self.width * 4])
    }

    /// Rows from the top, each exactly `width * 4` bytes, to write to.
    pub(crate) fn rows_mut(&mut self) -> impl Iterator<Item = &mut [u8]> {
        let row_bytes = self.width * 4;
        let data = CGBitmapContextGetData(Some(&self.context)) as *mut u8;
        // SAFETY: as in `rows`, and `&mut self` makes this the only access.
        let bytes = unsafe { std::slice::from_raw_parts_mut(data, self.stride * self.height) };
        bytes
            .chunks_exact_mut(self.stride)
            .map(move |row| &mut row[..row_bytes])
    }

    pub(crate) fn image(&self) -> Option<CFRetained<CGImage>> {
        CGBitmapContextCreateImage(Some(&self.context))
    }
}

/// Recover straight RGBA from a premultiplied pixel. Fully transparent pixels become zero.
#[inline]
pub(crate) fn unpremultiply(px: &[u8]) -> [u8; 4] {
    let a = px[3];
    match a {
        255 => [px[0], px[1], px[2], 255],
        0 => [0; 4],
        _ => {
            let wide = u32::from(a);
            let straight = |v: u8| ((u32::from(v) * 255 + wide / 2) / wide).min(255) as u8;
            [straight(px[0]), straight(px[1]), straight(px[2]), a]
        }
    }
}
