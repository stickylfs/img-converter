use crate::color::linear_to_srgb_u8;
use image::DynamicImage;
use img_converter_common::ImageFormat;
use std::borrow::Cow;

/// Internal pixel color representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgb8,
    Rgba8,
    Luma8,
    LumaA8,
}

impl PixelFormat {
    pub fn bytes_per_pixel(&self) -> usize {
        match self {
            PixelFormat::Rgb8 => 3,
            PixelFormat::Rgba8 => 4,
            PixelFormat::Luma8 => 1,
            PixelFormat::LumaA8 => 2,
        }
    }

    pub fn has_alpha(&self) -> bool {
        matches!(self, PixelFormat::Rgba8 | PixelFormat::LumaA8)
    }
}

/// Normalized in-memory decoded image (8-bit sRGB) with its metadata.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
    pub source_format: ImageFormat,
    /// Embedded ICC color profile, if any.
    pub icc_profile: Option<Vec<u8>>,
    /// Raw EXIF block (TIFF structure, without the `Exif\0\0` prefix), if any.
    pub exif_data: Option<Vec<u8>>,
    /// EXIF orientation (1-8) that still has to be applied to `pixels`.
    pub orientation: u8,
}

impl DecodedImage {
    pub fn new(
        width: u32,
        height: u32,
        format: PixelFormat,
        pixels: Vec<u8>,
        source_format: ImageFormat,
    ) -> Self {
        Self {
            width,
            height,
            format,
            pixels,
            source_format,
            icc_profile: None,
            exif_data: None,
            orientation: 1,
        }
    }

    /// Converts a decoded `image` crate buffer into the internal 8-bit representation.
    ///
    /// High bit depth images are scaled down to 8 bits; floating point images
    /// (HDR, EXR) hold linear light and are converted to sRGB.
    pub fn from_dynamic(img: DynamicImage, source_format: ImageFormat) -> Self {
        let (width, height) = (img.width(), img.height());
        let (format, pixels) = match img {
            DynamicImage::ImageRgb8(i) => (PixelFormat::Rgb8, i.into_raw()),
            DynamicImage::ImageRgba8(i) => (PixelFormat::Rgba8, i.into_raw()),
            DynamicImage::ImageLuma8(i) => (PixelFormat::Luma8, i.into_raw()),
            DynamicImage::ImageLumaA8(i) => (PixelFormat::LumaA8, i.into_raw()),
            DynamicImage::ImageLuma16(_) => (PixelFormat::Luma8, img.to_luma8().into_raw()),
            DynamicImage::ImageLumaA16(_) => (PixelFormat::LumaA8, img.to_luma_alpha8().into_raw()),
            DynamicImage::ImageRgb32F(i) => (
                PixelFormat::Rgb8,
                i.into_raw().into_iter().map(linear_to_srgb_u8).collect(),
            ),
            DynamicImage::ImageRgba32F(i) => {
                let mut out = Vec::with_capacity(i.as_raw().len());
                for px in i.into_raw().chunks_exact(4) {
                    out.push(linear_to_srgb_u8(px[0]));
                    out.push(linear_to_srgb_u8(px[1]));
                    out.push(linear_to_srgb_u8(px[2]));
                    // Alpha is not gamma encoded.
                    out.push((px[3].clamp(0.0, 1.0) * 255.0).round() as u8);
                }
                (PixelFormat::Rgba8, out)
            }
            other if other.color().has_alpha() => (PixelFormat::Rgba8, other.to_rgba8().into_raw()),
            other => (PixelFormat::Rgb8, other.to_rgb8().into_raw()),
        };
        Self::new(width, height, format, pixels, source_format)
    }

    pub fn has_alpha(&self) -> bool {
        self.format.has_alpha()
    }

    /// Pixels as RGBA8 (borrowed when they already are).
    pub fn to_rgba8(&self) -> Cow<'_, [u8]> {
        let px = &self.pixels;
        Cow::Owned(match self.format {
            PixelFormat::Rgba8 => return Cow::Borrowed(px),
            PixelFormat::Rgb8 => px
                .chunks_exact(3)
                .flat_map(|c| [c[0], c[1], c[2], 255])
                .collect(),
            PixelFormat::Luma8 => px.iter().flat_map(|&y| [y, y, y, 255]).collect(),
            PixelFormat::LumaA8 => px
                .chunks_exact(2)
                .flat_map(|c| [c[0], c[0], c[0], c[1]])
                .collect(),
        })
    }

    /// Pixels as RGB8 (borrowed when they already are), discarding alpha without compositing.
    pub fn to_rgb8_raw(&self) -> Cow<'_, [u8]> {
        let px = &self.pixels;
        Cow::Owned(match self.format {
            PixelFormat::Rgb8 => return Cow::Borrowed(px),
            PixelFormat::Rgba8 => px
                .chunks_exact(4)
                .flat_map(|c| [c[0], c[1], c[2]])
                .collect(),
            PixelFormat::Luma8 => px.iter().flat_map(|&y| [y, y, y]).collect(),
            PixelFormat::LumaA8 => px
                .chunks_exact(2)
                .flat_map(|c| [c[0], c[0], c[0]])
                .collect(),
        })
    }

    /// Drops the alpha channel when every pixel is fully opaque (common for WIC,
    /// DDS and AVIF decoders that always return RGBA), so opaque sources do not
    /// produce needlessly larger outputs or trigger matte compositing.
    pub fn drop_opaque_alpha(&mut self) {
        match self.format {
            PixelFormat::Rgba8 if self.pixels.chunks_exact(4).all(|c| c[3] == 255) => {
                shrink_pixels(&mut self.pixels, |[r, g, b, _]: [u8; 4]| [r, g, b]);
                self.format = PixelFormat::Rgb8;
            }
            PixelFormat::LumaA8 if self.pixels.chunks_exact(2).all(|c| c[1] == 255) => {
                shrink_pixels(&mut self.pixels, |[y, _]: [u8; 2]| [y]);
                self.format = PixelFormat::Luma8;
            }
            _ => {}
        }
    }

    /// Returns an RGBA8 `image` crate buffer (used for resizing and GIF/ICO encoding).
    pub fn to_rgba_image(&self) -> Option<image::RgbaImage> {
        image::RgbaImage::from_raw(self.width, self.height, self.to_rgba8().into_owned())
    }
}

/// Converts pixels in place to a smaller format, without a second image buffer.
pub(crate) fn shrink_pixels<const FROM: usize, const TO: usize>(
    pixels: &mut Vec<u8>,
    convert: impl Fn([u8; FROM]) -> [u8; TO],
) {
    const { assert!(TO <= FROM) };
    let count = pixels.len() / FROM;
    for i in 0..count {
        let mut pixel = [0u8; FROM];
        pixel.copy_from_slice(&pixels[i * FROM..][..FROM]);
        pixels[i * TO..][..TO].copy_from_slice(&convert(pixel));
    }
    pixels.truncate(count * TO);
    pixels.shrink_to_fit();
}
