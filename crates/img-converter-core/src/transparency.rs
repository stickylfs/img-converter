use crate::decoded::{shrink_pixels, DecodedImage, PixelFormat};
use img_converter_common::TransparencyPolicy;

/// Composites an image with transparency onto the solid background of `policy`.
pub fn composite_transparency(mut image: DecodedImage, policy: TransparencyPolicy) -> DecodedImage {
    if !image.has_alpha() {
        return image;
    }
    if image.format == PixelFormat::LumaA8 {
        image.pixels = image.to_rgba8().into_owned();
    }

    let matte = policy.matte_color();
    shrink_pixels(&mut image.pixels, |[r, g, b, a]: [u8; 4]| {
        let a = a as u32;
        let blend = |color: u8, matte: u8| {
            ((color as u32 * a + matte as u32 * (255 - a) + 127) / 255) as u8
        };
        [blend(r, matte[0]), blend(g, matte[1]), blend(b, matte[2])]
    });
    image.format = PixelFormat::Rgb8;
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use img_converter_common::ImageFormat;

    #[test]
    fn test_alpha_compositing_white() {
        let pixels = vec![255, 0, 0, 128, 0, 0, 0, 0, 9, 8, 7, 255];
        let img = DecodedImage::new(3, 1, PixelFormat::Rgba8, pixels, ImageFormat::Png);
        let composited = composite_transparency(img, TransparencyPolicy::White);
        assert_eq!(composited.pixels, [255, 127, 127, 255, 255, 255, 9, 8, 7]);
    }
}
