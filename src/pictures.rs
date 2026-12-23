//! Reading and writing the images the auto cleanup converts, as ImageMagick does: orientation and
//! profiles are dropped, and the quality of a source bounds the quality it is written with.

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read};
use std::path::Path;
use std::sync::Once;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageError, ImageReader};
use jxl_oxide::integration::JxlDecoder;
use manax_library::dto::setting::ImageFormat;

/// What a source of unknown quality is written with, as ImageMagick.
const DEFAULT_WEBP_QUALITY: u32 = 75;
const DEFAULT_JPEG_QUALITY: u32 = 92;

#[derive(Debug)]
pub enum PictureError {
    Io(io::Error),
    Image(ImageError),
    Webp(String),
}

impl fmt::Display for PictureError {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::Image(error) => error.fmt(formatter),
            Self::Webp(error) => write!(formatter, "WebP encoding failed: {error}"),
        }
    }
}

impl std::error::Error for PictureError {}

impl From<io::Error> for PictureError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ImageError> for PictureError {
    fn from(error: ImageError) -> Self {
        Self::Image(error)
    }
}

/// HEIF and AVIF are read by `heifer`.
fn register_decoders() {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        heifer::image_crate::register_image_decoder_hooks();
    });
}

fn start_of(path: &Path) -> io::Result<Vec<u8>> {
    let mut start = Vec::new();
    File::open(path)?.take(12).read_to_end(&mut start)?;
    Ok(start)
}

fn is_jxl(path: &Path) -> io::Result<bool> {
    let start = start_of(path)?;
    Ok(start.starts_with(&[0xFF, 0x0A]) || start == b"\0\0\0\x0cJXL \r\n\x87\n")
}

/// A container without its Brotli compressed metadata boxes (`brob`): the converted image
/// drops metadata anyway. A bare codestream, or a container that cannot be parsed, is returned as it is.
fn without_compressed_boxes(data: Vec<u8>) -> Vec<u8> {
    if !data.starts_with(b"\0\0\0\x0cJXL ") {
        return data;
    }
    let mut kept = Vec::with_capacity(data.len());
    let mut position = 0;
    while position < data.len() {
        let rest = &data[position..];
        let Some(size) = box_size(rest) else { return data };
        if rest.get(4..8) != Some(b"brob") {
            kept.extend_from_slice(&rest[..size]);
        }
        position += size;
    }
    kept
}

/// The size of the box `data` starts with, header included.
fn box_size(data: &[u8]) -> Option<usize> {
    let short = u32::from_be_bytes(data.get(..4)?.try_into().ok()?);
    let (size, header) = match short {
        // Runs to the end.
        0 => (data.len() as u64, 8),
        1 => (u64::from_be_bytes(data.get(8..16)?.try_into().ok()?), 16),
        size => (u64::from(size), 8),
    };
    let size = usize::try_from(size).ok()?;
    (data.len() >= 8 && size >= header && size <= data.len()).then_some(size)
}

fn jxl_decoder(path: &Path) -> Result<JxlDecoder<Cursor<Vec<u8>>>, PictureError> {
    let data = without_compressed_boxes(std::fs::read(path)?);
    Ok(JxlDecoder::new(Cursor::new(data))?)
}

/// The format is told by the content, not by the name.
fn reader(path: &Path) -> Result<ImageReader<BufReader<File>>, PictureError> {
    register_decoders();
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    reader.no_limits();
    Ok(reader)
}

/// Read from the header where the format allows.
pub fn dimensions(path: &Path) -> Result<(u32, u32), PictureError> {
    if is_jxl(path)? {
        return Ok(jxl_decoder(path)?.dimensions());
    }
    Ok(reader(path)?.into_dimensions()?)
}

/// `heifer` gives a monochrome HEIF or AVIF as RGB: one without any colour or transparency is made gray again.
fn gray_heif(start: &[u8], image: DynamicImage) -> DynamicImage {
    let colourless = start.get(4..8) == Some(b"ftyp")
        && !image.color().has_alpha()
        && image
            .to_rgb8()
            .pixels()
            .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2]);
    if colourless { image.grayscale() } else { image }
}

/// 8 bits per channel: gray stays gray, an image with transparency is RGBA.
pub fn decode(path: &Path) -> Result<DynamicImage, PictureError> {
    let image = if is_jxl(path)? {
        DynamicImage::from_decoder(jxl_decoder(path)?)?
    } else {
        let image = reader(path)?.decode()?;
        gray_heif(&start_of(path)?, image)
    };
    Ok(eight_bits(image))
}

fn eight_bits(image: DynamicImage) -> DynamicImage {
    match (image.color().has_alpha(), image.color().has_color()) {
        (true, _) => DynamicImage::ImageRgba8(image.into_rgba8()),
        (false, true) => DynamicImage::ImageRgb8(image.into_rgb8()),
        (false, false) => DynamicImage::ImageLuma8(image.into_luma8()),
    }
}

/// As [`decode`], from memory, the EXIF orientation applied.
pub fn decode_bytes(bytes: &[u8]) -> Result<DynamicImage, PictureError> {
    register_decoders();
    if bytes.starts_with(&[0xFF, 0x0A]) || bytes.starts_with(b"\0\0\0\x0cJXL ") {
        let data = without_compressed_boxes(bytes.to_vec());
        let decoder = JxlDecoder::new(Cursor::new(data))?;
        return Ok(eight_bits(DynamicImage::from_decoder(decoder)?));
    }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.no_limits();
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(eight_bits(gray_heif(bytes, image)))
}

/// Whether the image can be sent as it is: in `format`, upright and no wider than `max_width`.
pub fn fits(bytes: &[u8], format: ImageFormat, max_width: u32) -> bool {
    let wanted = match format {
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Webp => image::ImageFormat::WebP,
    };
    let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return false;
    };
    if reader.format() != Some(wanted) {
        return false;
    }
    reader.into_decoder().is_ok_and(|mut decoder| {
        decoder.dimensions().0 <= max_width
            && decoder
                .orientation()
                .is_ok_and(|orientation| orientation == Orientation::NoTransforms)
    })
}

/// The quality a file was written with, `None` when it does not tell: only JPEG (estimated from its tables) and lossless
/// WebP do. The server's is used then.
pub fn source_quality(path: &Path) -> Result<Option<u32>, PictureError> {
    let start = start_of(path)?;
    if start.starts_with(&[0xFF, 0xD8]) {
        return Ok(Some(jpeg_quality(&std::fs::read(path)?)).filter(|quality| *quality > 0));
    }
    if start.starts_with(b"RIFF") && start.get(8..) == Some(b"WEBP") && is_lossless_webp(&std::fs::read(path)?) {
        return Ok(Some(100));
    }
    Ok(None)
}

fn is_lossless_webp(data: &[u8]) -> bool {
    let mut position = 12;
    while let Some(header) = data.get(position..position + 8) {
        if &header[..4] == b"VP8L" {
            return true;
        }
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        position = position.saturating_add(8 + size + size % 2);
    }
    false
}

/// The zigzag order the tables are stored in: the natural index of each stored value.
#[rustfmt::skip]
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5,
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// The luminance and chrominance tables of the JPEG standard, which libjpeg scales by the quality.
#[rustfmt::skip]
const STANDARD: [[u32; 64]; 2] = [
    [
        16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55,
        14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62,
        18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92,
        49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
    ],
    [
        17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99,
        24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    ],
];

/// The quantization tables of a JPEG, in natural order.
fn quantization_tables(data: &[u8]) -> [Option<[u32; 64]>; 4] {
    let mut tables = [None; 4];
    let mut position = 2;
    while let Some(&[0xFF, marker, high, low]) = data.get(position..position + 4) {
        // The scan data starts: the tables come before.
        if marker == 0xDA {
            break;
        }
        if marker == 0xFF {
            position += 1;
            continue;
        }
        let length = usize::from(u16::from_be_bytes([high, low]));
        if marker == 0xDB {
            let mut segment = data.get(position + 4..position + 2 + length).unwrap_or_default();
            while let Some((&info, rest)) = segment.split_first() {
                let width = if info >> 4 == 0 { 1 } else { 2 };
                let Some(values) = rest.get(..64 * width) else { break };
                let mut table = [0; 64];
                for (index, value) in values.chunks(width).enumerate() {
                    table[ZIGZAG[index]] = value.iter().fold(0, |sum, &byte| sum << 8 | u32::from(byte));
                }
                if let Some(slot) = tables.get_mut(usize::from(info & 15)) {
                    *slot = Some(table);
                }
                segment = &rest[64 * width..];
            }
        }
        position += 2 + length;
    }
    tables
}

/// ImageMagick's `JPEGSetImageQuality`: the quality whose standard tables the file's are the closest to.
fn jpeg_quality(data: &[u8]) -> u32 {
    let tables = quantization_tables(data);
    let Some(luminance) = tables[0] else { return 0 };
    let sum: u32 = tables.iter().flatten().flatten().sum();
    let count = if tables[1].is_some() { 2 } else { 1 };
    let value = |first: &[u32; 64], second: Option<&[u32; 64]>| {
        first[2] + first[53] + second.map_or(0, |table| table[0] + table[63])
    };
    let file_value = value(&luminance, tables[1].as_ref());
    for quality in 1..=100 {
        let scale = if quality < 50 {
            5000 / quality
        } else {
            200 - quality * 2
        };
        let standard = STANDARD.map(|table| table.map(|base| ((base * scale + 50) / 100).clamp(1, 255)));
        let standard_value = value(&standard[0], (count == 2).then_some(&standard[1]));
        let standard_sum: u32 = standard[..count].iter().flatten().sum();
        if file_value < standard_value && sum < standard_sum {
            continue;
        }
        let close = file_value <= standard_value && sum <= standard_sum;
        return if close || quality > 50 { quality } else { 0 };
    }
    0
}

/// `quality` 0 is the format's default; a WebP of quality 100 is lossless.
pub fn encode(image: &DynamicImage, format: ImageFormat, quality: u32) -> Result<Vec<u8>, PictureError> {
    let mut bytes = Cursor::new(Vec::new());
    match format {
        ImageFormat::Png => image.write_with_encoder(PngEncoder::new(&mut bytes))?,
        ImageFormat::Jpeg => {
            let quality = if quality == 0 {
                DEFAULT_JPEG_QUALITY
            } else {
                quality.min(100)
            };
            let encoder = JpegEncoder::new_with_quality(&mut bytes, quality as u8);
            match image {
                DynamicImage::ImageRgba8(_) => DynamicImage::ImageRgb8(image.to_rgb8()).write_with_encoder(encoder)?,
                _ => image.write_with_encoder(encoder)?,
            }
        }
        ImageFormat::Webp => {
            let rgb;
            let encoder = match image {
                DynamicImage::ImageRgba8(pixels) => webp::Encoder::from_rgba(pixels, image.width(), image.height()),
                _ => {
                    rgb = image.to_rgb8();
                    webp::Encoder::from_rgb(&rgb, image.width(), image.height())
                }
            };
            let quality = if quality == 0 { DEFAULT_WEBP_QUALITY } else { quality };
            let encoded = encoder
                .encode_simple(quality >= 100, quality.min(100) as f32)
                .map_err(|error| PictureError::Webp(format!("{error:?}")))?;
            return Ok(encoded.to_vec());
        }
    }
    Ok(bytes.into_inner())
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, RgbImage};
    use manax_library::dto::setting::ImageFormat;

    use super::{decode, dimensions, encode, jpeg_quality};
    use crate::storage::TestFolder;

    #[test]
    fn the_quality_of_a_jpeg_is_estimated_from_its_tables() {
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(32, 32, |x, y| [x as u8, y as u8, 0].into()));
        for quality in [10, 50, 75, 90, 94, 100] {
            let colour = encode(&image, ImageFormat::Jpeg, quality).unwrap();
            assert_eq!(jpeg_quality(&colour), quality);
            let gray = encode(&image.grayscale(), ImageFormat::Jpeg, quality).unwrap();
            assert_eq!(jpeg_quality(&gray), quality);
        }
    }

    /// Fixtures made by `heif-enc` from a 48×32 image: red left half, blue right half.
    #[test]
    fn heif_and_avif_are_read() {
        let folder = TestFolder::new();
        for (name, data) in [
            ("page.heic", include_bytes!("../tests/pictures/page.heic").as_slice()),
            ("page.avif", include_bytes!("../tests/pictures/page.avif").as_slice()),
        ] {
            let path = folder.path().join(name);
            std::fs::write(&path, data).unwrap();
            assert_eq!(dimensions(&path).unwrap(), (48, 32), "{name}");
            let image = decode(&path).unwrap().into_rgb8();
            for (x, expected) in [(8, [255, 0, 0]), (40, [0, 0, 255])] {
                let pixel = image.get_pixel(x, 16).0;
                assert!(
                    pixel.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) < 8),
                    "{name}: {pixel:?}"
                );
            }
        }
    }

    #[test]
    fn a_monochrome_heif_stays_gray() {
        let folder = TestFolder::new();
        let path = folder.path().join("page.heic");
        std::fs::write(&path, include_bytes!("../tests/pictures/gray.heic")).unwrap();
        assert_eq!(decode(&path).unwrap().color(), image::ColorType::L8);
    }
}
