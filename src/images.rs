//! Decoding off the UI thread, straight to the size the image is shown at: an image is never held larger than
//! its pixels on screen.

use fast_image_resize::images::Image as ResizeImage;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use slint::{Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

/// Decoded pixels; `Send`, unlike `slint::Image`, which is made from them on the UI thread.
pub enum Pixels {
    Rgb(SharedPixelBuffer<Rgb8Pixel>),
    Rgba(SharedPixelBuffer<Rgba8Pixel>),
}

impl Pixels {
    pub fn into_image(self) -> slint::Image {
        match self {
            Self::Rgb(buffer) => slint::Image::from_rgb8(buffer),
            Self::Rgba(buffer) => slint::Image::from_rgba8(buffer),
        }
    }
}

#[derive(Debug)]
pub struct DecodeError(pub String);

/// Decodes and shrinks the image to at most `max_width` pixels wide, keeping its ratio. Never enlarges.
pub fn decode_to_width(bytes: &[u8], max_width: u32) -> Result<Pixels, DecodeError> {
    let image = image::load_from_memory(bytes).map_err(|e| DecodeError(e.to_string()))?;
    let (width, height) = (image.width(), image.height());
    let target_width = max_width.clamp(1, width.max(1));
    let target_height = scaled(height, target_width, width);
    convert(image, target_width, target_height)
}

/// Decodes and shrinks the image to the smallest size covering a `box_width`×`box_height` box. Never enlarges.
pub fn decode_to_cover(bytes: &[u8], box_width: u32, box_height: u32) -> Result<Pixels, DecodeError> {
    let image = image::load_from_memory(bytes).map_err(|e| DecodeError(e.to_string()))?;
    let (width, height) = (image.width().max(1), image.height().max(1));
    let scale = (f64::from(box_width) / f64::from(width))
        .max(f64::from(box_height) / f64::from(height))
        .min(1.0);
    let target_width = ((f64::from(width) * scale).ceil() as u32).clamp(1, width);
    let target_height = ((f64::from(height) * scale).ceil() as u32).clamp(1, height);
    convert(image, target_width, target_height)
}

fn scaled(length: u32, numerator: u32, denominator: u32) -> u32 {
    ((u64::from(length) * u64::from(numerator) + u64::from(denominator) / 2) / u64::from(denominator.max(1))).max(1)
        as u32
}

fn convert(image: image::DynamicImage, width: u32, height: u32) -> Result<Pixels, DecodeError> {
    if image.color().has_alpha() {
        let source = image.into_rgba8();
        let (w, h) = source.dimensions();
        let pixels = resize(source.into_raw(), w, h, width, height, PixelType::U8x4)?;
        Ok(Pixels::Rgba(SharedPixelBuffer::clone_from_slice(
            &pixels, width, height,
        )))
    } else {
        let source = image.into_rgb8();
        let (w, h) = source.dimensions();
        let pixels = resize(source.into_raw(), w, h, width, height, PixelType::U8x3)?;
        Ok(Pixels::Rgb(SharedPixelBuffer::clone_from_slice(&pixels, width, height)))
    }
}

fn resize(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    target_width: u32,
    target_height: u32,
    pixel_type: PixelType,
) -> Result<Vec<u8>, DecodeError> {
    if (width, height) == (target_width, target_height) {
        return Ok(pixels);
    }
    let source = ResizeImage::from_vec_u8(width, height, pixels, pixel_type).map_err(|e| DecodeError(e.to_string()))?;
    let mut target = ResizeImage::new(target_width, target_height, pixel_type);
    Resizer::new()
        .resize(
            &source,
            &mut target,
            &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3)),
        )
        .map_err(|e| DecodeError(e.to_string()))?;
    Ok(target.into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32, alpha: bool) -> Vec<u8> {
        let image = if alpha {
            image::DynamicImage::ImageRgba8(image::RgbaImage::new(width, height))
        } else {
            image::DynamicImage::ImageRgb8(image::RgbImage::new(width, height))
        };
        let mut bytes = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    fn size(pixels: &Pixels) -> (u32, u32) {
        match pixels {
            Pixels::Rgb(buffer) => (buffer.width(), buffer.height()),
            Pixels::Rgba(buffer) => (buffer.width(), buffer.height()),
        }
    }

    #[test]
    fn shrinks_to_width_keeping_ratio() {
        let pixels = decode_to_width(&png(800, 1200, false), 400).unwrap();
        assert!(matches!(pixels, Pixels::Rgb(_)));
        assert_eq!(size(&pixels), (400, 600));
    }

    #[test]
    fn never_enlarges() {
        assert_eq!(size(&decode_to_width(&png(300, 500, true), 1000).unwrap()), (300, 500));
        assert_eq!(
            size(&decode_to_cover(&png(100, 150, false), 320, 480).unwrap()),
            (100, 150)
        );
    }

    #[test]
    fn covers_the_box() {
        let (width, height) = size(&decode_to_cover(&png(1000, 1000, false), 320, 480).unwrap());
        assert!(width >= 320 && height >= 480 && (width == 480 || height == 480));
    }
}
