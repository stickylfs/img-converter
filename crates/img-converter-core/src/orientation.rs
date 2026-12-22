use crate::decoded::DecodedImage;
use std::io::Cursor;

/// Reads the EXIF orientation (1-8) from any container supported by
/// `kamadak-exif` (TIFF-based camera RAWs, JPEG, PNG, WebP, HEIF). Returns 1 when
/// the file has no orientation tag.
pub fn orientation_from_container(bytes: &[u8]) -> u8 {
    exif::Reader::new()
        .read_from_container(&mut Cursor::new(bytes))
        .ok()
        .and_then(|exif| {
            exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|field| field.value.get_uint(0))
        })
        .filter(|o| (1..=8).contains(o))
        .map(|o| o as u8)
        .unwrap_or(1)
}

/// Rotates/flips the pixels according to `image.orientation` so the image is
/// upright, then resets the orientation (including inside the preserved EXIF
/// block) to 1 so viewers do not rotate the output a second time.
pub fn apply_exif_orientation(mut image: DecodedImage) -> DecodedImage {
    let orientation = image.orientation;
    image.orientation = 1;
    if let Some(exif) = image.exif_data.as_mut() {
        let _ = image::metadata::Orientation::remove_from_exif_chunk(exif);
    }
    if !(2..=8).contains(&orientation) {
        return image;
    }

    let bpp = image.format.bytes_per_pixel();
    let (width, height) = (image.width as usize, image.height as usize);
    let stride = width * bpp;
    match orientation {
        // Mirror horizontal.
        2 => image
            .pixels
            .chunks_exact_mut(stride)
            .for_each(|row| reverse_pixels(row, bpp)),
        // Rotate 180.
        3 => reverse_pixels(&mut image.pixels, bpp),
        // Mirror vertical.
        4 => {
            let (top, bottom) = image.pixels.split_at_mut(height / 2 * stride);
            let bottom = bottom.chunks_exact_mut(stride).rev();
            for (a, b) in top.chunks_exact_mut(stride).zip(bottom) {
                a.swap_with_slice(b);
            }
        }
        // Transpose, rotate 90 clockwise, transverse, rotate 270 clockwise.
        _ => {
            let (flip_x, flip_y) = (matches!(orientation, 6 | 7), matches!(orientation, 7 | 8));
            image.pixels = transpose(&image.pixels, width, height, bpp, flip_x, flip_y);
            std::mem::swap(&mut image.width, &mut image.height);
        }
    }
    image
}

fn reverse_pixels(pixels: &mut [u8], bpp: usize) {
    pixels.reverse();
    pixels.chunks_exact_mut(bpp).for_each(<[u8]>::reverse);
}

/// Swaps rows and columns, optionally mirroring the result. Works in small
/// tiles: following whole columns would miss the CPU cache on every pixel.
fn transpose(
    src: &[u8],
    width: usize,
    height: usize,
    bpp: usize,
    flip_x: bool,
    flip_y: bool,
) -> Vec<u8> {
    const TILE: usize = 32;
    let mut out = vec![0u8; src.len()];
    for tile_y in (0..height).step_by(TILE) {
        for tile_x in (0..width).step_by(TILE) {
            for y in tile_y..(tile_y + TILE).min(height) {
                for x in tile_x..(tile_x + TILE).min(width) {
                    let out_x = if flip_x { height - 1 - y } else { y };
                    let out_y = if flip_y { width - 1 - x } else { x };
                    let from = (y * width + x) * bpp;
                    let to = (out_y * height + out_x) * bpp;
                    out[to..to + bpp].copy_from_slice(&src[from..from + bpp]);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoded::PixelFormat;
    use img_converter_common::ImageFormat;

    /// 3x2 luma image:
    /// ```text
    /// 1 2 3
    /// 4 5 6
    /// ```
    fn sample(orientation: u8) -> DecodedImage {
        let mut img = DecodedImage::new(
            3,
            2,
            PixelFormat::Luma8,
            vec![1, 2, 3, 4, 5, 6],
            ImageFormat::Jpeg,
        );
        img.orientation = orientation;
        img
    }

    fn apply(orientation: u8) -> (u32, u32, Vec<u8>) {
        let out = apply_exif_orientation(sample(orientation));
        assert_eq!(out.orientation, 1);
        (out.width, out.height, out.pixels)
    }

    #[test]
    fn test_all_orientations() {
        assert_eq!(apply(1), (3, 2, vec![1, 2, 3, 4, 5, 6]));
        assert_eq!(apply(2), (3, 2, vec![3, 2, 1, 6, 5, 4]));
        assert_eq!(apply(3), (3, 2, vec![6, 5, 4, 3, 2, 1]));
        // Pixels of several bytes keep their channel order.
        let mut rgb = sample(3);
        (rgb.width, rgb.height, rgb.format) = (2, 1, PixelFormat::Rgb8);
        assert_eq!(apply_exif_orientation(rgb).pixels, [4, 5, 6, 1, 2, 3]);
        assert_eq!(apply(4), (3, 2, vec![4, 5, 6, 1, 2, 3]));
        assert_eq!(apply(5), (2, 3, vec![1, 4, 2, 5, 3, 6]));
        assert_eq!(apply(6), (2, 3, vec![4, 1, 5, 2, 6, 3]));
        assert_eq!(apply(7), (2, 3, vec![6, 3, 5, 2, 4, 1]));
        assert_eq!(apply(8), (2, 3, vec![3, 6, 2, 5, 1, 4]));
    }

    #[test]
    fn test_invalid_orientation_is_ignored() {
        assert_eq!(apply(0), (3, 2, vec![1, 2, 3, 4, 5, 6]));
        assert_eq!(apply(9), (3, 2, vec![1, 2, 3, 4, 5, 6]));
    }
}
