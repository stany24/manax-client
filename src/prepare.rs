//! Making what is uploaded fit the server's settings: the server converts nothing, it refuses what does not match.
//! What fits already is sent as it is.

use std::error::Error;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use image::DynamicImage;
use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
use rayon::prelude::*;
use reqwest::StatusCode;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::{cleanup, pictures};

type Failure = Box<dyn Error + Send + Sync>;

#[derive(Clone, Copy)]
pub enum Kind {
    Poster,
    Banner,
    PersonPoster,
}

/// The cbz of a chapter, its pages in the format and at most the width of the settings.
pub async fn chapter(api: &ManaxApi, archive: Vec<u8>) -> Result<Vec<u8>, ApiError> {
    let Some(settings) = settings(api).await? else {
        return Ok(archive);
    };
    blocking(ErrorCode::InvalidChapterData, move || fit_chapter(&archive, &settings)).await
}

/// One cbz of the pages of `current`, then those of `added`, as they are.
pub async fn joined(current: Vec<u8>, added: Vec<u8>) -> Result<Vec<u8>, ApiError> {
    blocking(ErrorCode::InvalidChapterData, move || join(&current, &added)).await
}

/// A poster or banner in the format, and at most the width, of the settings.
pub async fn image(api: &ManaxApi, bytes: Vec<u8>, kind: Kind) -> Result<Vec<u8>, ApiError> {
    let Some(settings) = settings(api).await? else {
        return Ok(bytes);
    };
    let (format, quality, max_width, code) = match kind {
        Kind::Poster => (
            settings.poster_format,
            settings.poster_quality,
            Some(settings.max_poster_width),
            ErrorCode::InvalidPosterData,
        ),
        Kind::Banner => (
            settings.banner_format,
            settings.banner_quality,
            Some(settings.max_banner_width),
            ErrorCode::InvalidBannerData,
        ),
        Kind::PersonPoster => (
            settings.poster_format,
            settings.poster_quality,
            Some(settings.max_poster_width),
            ErrorCode::InvalidPersonPosterData,
        ),
    };
    blocking(code, move || {
        Ok(fit(&bytes, format, quality, max_width)?.unwrap_or(bytes))
    })
    .await
}

/// The banner with `overlay` on it as the sources that keep them apart show them: centred at the top, the banner cut to
/// the height of the overlay. Without loss, for `image` to convert.
pub async fn overlaid(banner: Vec<u8>, overlay: Vec<u8>) -> Result<Vec<u8>, ApiError> {
    blocking(ErrorCode::InvalidBannerData, move || lay_over(&banner, &overlay)).await
}

/// None from a server which does not let this user read them: what is sent is then left as it is.
async fn settings(api: &ManaxApi) -> Result<Option<SettingsDataDto>, ApiError> {
    match api.server_settings().await {
        Ok(settings) => Ok(Some(settings)),
        Err(error) if error.status() == Some(StatusCode::FORBIDDEN) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Fails as the server would refuse what cannot be converted.
async fn blocking(
    code: ErrorCode,
    work: impl FnOnce() -> Result<Vec<u8>, Failure> + Send + 'static,
) -> Result<Vec<u8>, ApiError> {
    let failed = |error: String| {
        tracing::warn!(%error, "could not prepare an upload");
        ApiError::Refused {
            status: StatusCode::BAD_REQUEST,
            code,
        }
    };
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| failed(error.to_string()))
}

/// The image converted to `format` and shrunk to `max_width`; None when it fits as it is.
fn fit(bytes: &[u8], format: ImageFormat, quality: u32, max_width: Option<u32>) -> Result<Option<Vec<u8>>, Failure> {
    let max_width = max_width.filter(|width| *width > 0).unwrap_or(u32::MAX);
    if pictures::fits(bytes, format, max_width) {
        return Ok(None);
    }
    let mut image = pictures::decode_bytes(bytes)?;
    if image.width() > max_width {
        image = cleanup::resize(image, max_width)?;
    }
    if format == ImageFormat::Jpeg && image.color().has_alpha() {
        image = on_white(&image);
    }
    Ok(Some(pictures::encode(&image, format, quality)?))
}

fn lay_over(banner: &[u8], overlay: &[u8]) -> Result<Vec<u8>, Failure> {
    let banner = pictures::decode_bytes(banner)?;
    let overlay = pictures::decode_bytes(overlay)?.to_rgba8();
    let height = banner.height().min(overlay.height());
    let mut merged = banner.crop_imm(0, 0, banner.width(), height).to_rgba8();
    let left = (i64::from(merged.width()) - i64::from(overlay.width())) / 2;
    image::imageops::overlay(&mut merged, &overlay, left, 0);
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(merged).write_to(&mut bytes, image::ImageFormat::Png)?;
    Ok(bytes.into_inner())
}

/// JPEG has no transparency: what shows through is white, as the page behind.
fn on_white(image: &DynamicImage) -> DynamicImage {
    let source = image.to_rgba8();
    DynamicImage::ImageRgb8(image::RgbImage::from_fn(source.width(), source.height(), |x, y| {
        let [red, green, blue, alpha] = source.get_pixel(x, y).0.map(u32::from);
        let over = |channel: u32| ((channel * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
        image::Rgb([over(red), over(green), over(blue)])
    }))
}

/// The names and contents of the pages, in the natural order of their names.
fn pages_of(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>, Failure> {
    let mut source = ZipArchive::new(Cursor::new(archive))?;
    let mut pages = Vec::new();
    for index in 0..source.len() {
        let entry = source.by_index_raw(index)?;
        if !entry.is_dir() {
            pages.push((index, entry.name()?.into_owned()));
        }
    }
    pages.sort_by(|(_, a), (_, b)| cleanup::natural_compare(a.as_ref(), b.as_ref()));

    let mut read = Vec::with_capacity(pages.len());
    for (index, name) in pages {
        let mut bytes = Vec::new();
        source.by_index(index)?.read_to_end(&mut bytes)?;
        read.push((name, bytes));
    }
    Ok(read)
}

/// Pages stored uncompressed, each with its name.
fn cbz(pages: impl IntoIterator<Item = (String, Vec<u8>)>) -> Result<Vec<u8>, Failure> {
    let mut target = ZipWriter::new(Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, page) in pages {
        target.start_file(name, stored)?;
        target.write_all(&page)?;
    }
    Ok(target.finish()?.into_inner())
}

/// Numbered again: both chapters may have a page of the same name.
fn join(current: &[u8], added: &[u8]) -> Result<Vec<u8>, Failure> {
    let mut pages = pages_of(current)?;
    pages.extend(pages_of(added)?);
    cbz(pages.into_iter().enumerate().map(|(number, (name, bytes))| {
        let extension = Path::new(&name).extension().and_then(|extension| extension.to_str());
        let name = extension.map_or_else(|| number.to_string(), |extension| format!("{number}.{extension}"));
        (name, bytes)
    }))
}

/// The pages, in the natural order of their names, as `0.webp`, `1.webp`…, stored uncompressed.
pub(crate) fn fit_chapter(archive: &[u8], settings: &SettingsDataDto) -> Result<Vec<u8>, Failure> {
    let format = settings.image_format;
    // Read in order, then converted on every core: a page takes long to encode.
    let fitted: Vec<Vec<u8>> = pages_of(archive)?
        .into_par_iter()
        .map(|(_, bytes)| {
            Ok(fit(&bytes, format, settings.image_quality, Some(settings.max_chapter_width))?.unwrap_or(bytes))
        })
        .collect::<Result<_, Failure>>()?;

    let named = |(number, page)| (format!("{number}.{}", format.extension()), page);
    cbz(fitted.into_iter().enumerate().map(named))
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Write};

    use image::{DynamicImage, RgbImage, Rgba, RgbaImage};
    use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
    use zip::write::SimpleFileOptions;
    use zip::{ZipArchive, ZipWriter};

    use super::{cbz, fit, fit_chapter, join, lay_over, pages_of};
    use crate::pictures::{decode_bytes, encode};

    fn picture(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        encode(&DynamicImage::ImageRgb8(RgbImage::new(width, height)), format, 90).unwrap()
    }

    fn png(image: DynamicImage) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn an_overlay_is_centred_on_the_banner_cut_to_its_height() {
        let banner = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            8,
            6,
            image::Rgb([0, 0, 255]),
        )));
        let mut characters = RgbaImage::new(4, 3);
        characters.put_pixel(0, 0, Rgba([255, 0, 0, 255]));

        let merged = decode_bytes(&lay_over(&banner, &png(characters.into())).unwrap())
            .unwrap()
            .to_rgba8();
        assert_eq!(merged.dimensions(), (8, 3));
        assert_eq!(merged.get_pixel(2, 0).0, [255, 0, 0, 255]);
        // Transparent there: the banner shows.
        assert_eq!(merged.get_pixel(3, 0).0, [0, 0, 255, 255]);
        assert_eq!(merged.get_pixel(0, 2).0, [0, 0, 255, 255]);

        // Wider and higher than the banner: cut to it.
        let large = png(RgbaImage::from_pixel(20, 20, Rgba([255, 0, 0, 255])).into());
        let merged = decode_bytes(&lay_over(&banner, &large).unwrap()).unwrap();
        assert_eq!((merged.width(), merged.height()), (8, 6));
        assert!(lay_over(&banner, b"not an image").is_err());
    }

    #[test]
    fn what_fits_is_left_and_the_rest_converted() {
        let small = picture(40, 60, ImageFormat::Webp);
        assert!(fit(&small, ImageFormat::Webp, 90, Some(40)).unwrap().is_none());
        let shrunk = fit(&small, ImageFormat::Jpeg, 90, Some(20)).unwrap().unwrap();
        let image = decode_bytes(&shrunk).unwrap();
        assert_eq!((image.width(), image.height()), (20, 30));
        assert!(fit(b"hello", ImageFormat::Webp, 90, None).is_err());
    }

    #[test]
    fn the_added_pages_come_after_the_current_ones() {
        let chapter = |pages: &[(&str, &str)]| {
            cbz(pages
                .iter()
                .map(|(name, page)| ((*name).to_owned(), page.as_bytes().to_vec())))
            .unwrap()
        };
        let current = chapter(&[("10.webp", "b"), ("1.webp", "a")]);
        let added = chapter(&[("1.webp", "c"), ("extra/2.png", "d"), ("3", "a")]);

        let pages = pages_of(&join(&current, &added).unwrap()).unwrap();

        let pages: Vec<(&str, &[u8])> = pages.iter().map(|(name, page)| (name.as_str(), &page[..])).collect();
        let expected: [(&str, &[u8]); 5] = [
            ("0.webp", b"a"),
            ("1.webp", b"b"),
            ("2.webp", b"c"),
            ("3", b"a"),
            ("4.png", b"d"),
        ];
        assert_eq!(pages, expected);
        assert!(join(b"no zip", &added).is_err());
        assert!(join(&current, b"no zip").is_err());
    }

    #[test]
    fn pages_are_converted_and_numbered_in_natural_order() {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, width) in [("10.png", 30), ("2.png", 1000)] {
            writer.start_file(name, SimpleFileOptions::default()).unwrap();
            writer.write_all(&picture(width, 10, ImageFormat::Png)).unwrap();
        }
        let archive = writer.finish().unwrap().into_inner();

        let fitted = fit_chapter(&archive, &SettingsDataDto::default()).unwrap();

        let mut archive = ZipArchive::new(Cursor::new(fitted)).unwrap();
        for (index, name, width) in [(0, "0.webp", 800), (1, "1.webp", 30)] {
            let mut entry = archive.by_index(index).unwrap();
            assert_eq!(entry.name().unwrap(), name);
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            assert_eq!(decode_bytes(&bytes).unwrap().width(), width);
        }
    }
}
