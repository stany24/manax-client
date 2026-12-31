//! The auto cleanup of the processing folder: series are taken out of their source
//! folders, archives extracted, images converted to the server's settings, short ones merged, and what is not wanted
//! removed. All of it is blocking.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use fast_image_resize as fir;
use image::{DynamicImage, GenericImage, GrayImage, RgbImage, RgbaImage};
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};

use crate::archives::{ARCHIVE_EXTENSIONS, extract_in_place};
use crate::pictures::{self, PictureError};

const IMAGE_EXTENSIONS: [&str; 8] = ["jpg", "jpeg", "png", "webp", "heif", "heic", "avif", "jxl"];
/// Folders of series a source gives, taken out of them.
const SOURCE_SUFFIXES: [&str; 2] = ["(EN)", "(ALL)"];
/// A page this tall and thin is split into pages of about this height.
const SPLIT_HEIGHT: u32 = 2560;

pub struct Options {
    pub processing: PathBuf,
    /// The server's.
    pub settings: SettingsDataDto,
    pub small_image_height: u32,
    pub formats_to_delete: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupError {
    /// What failed, as the key of its message.
    pub key: &'static str,
    /// Relative to the processing folder.
    pub file: String,
    pub detail: String,
}

/// How many images there are, and their size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Weight {
    pub images: usize,
    pub bytes: u64,
}

impl Weight {
    fn add(&mut self, bytes: u64) {
        self.images += 1;
        self.bytes += bytes;
    }
}

/// When the images are weighed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The archives are extracted, nothing is converted.
    Extracted,
    /// The images are converted, the tall ones split.
    Split,
    /// The short images are merged and what is not wanted removed.
    Merged,
}

#[derive(Debug)]
pub enum Event {
    Archives { done: usize, total: usize },
    Images { done: usize, total: usize },
    Weighed(Step, Weight),
    Error(CleanupError),
}

/// Tells `report` how far it is and what failed; what failed is left as it was.
pub fn clean(options: &Options, report: impl Fn(Event) + Sync) {
    let _busy = crate::fetch::lock();
    let run = || -> io::Result<()> {
        move_series_to_root(&options.processing)?;
        extract_archives(options, &report)?;
        settle_partials(&options.processing)?;
        convert_images(options, &report)?;
        merge_small_images(options, &report)?;
        let merged = remove_unwanted(options)?;
        report(Event::Weighed(Step::Merged, merged));
        Ok(())
    };
    if let Err(error) = run() {
        tracing::error!(%error, "the automatic cleanup failed");
        report(Event::Error(CleanupError {
            key: "CleanupStopped",
            file: String::new(),
            detail: error.to_string(),
        }));
    }
}

fn move_series_to_root(processing: &Path) -> io::Result<()> {
    for source in entries(processing)? {
        let from_source = source.file_name().is_some_and(|name| {
            SOURCE_SUFFIXES
                .iter()
                .any(|suffix| name.to_string_lossy().ends_with(suffix))
        });
        if !from_source || !source.is_dir() {
            continue;
        }
        for serie in entries(&source)?.into_iter().filter(|path| path.is_dir()) {
            let Some(name) = serie.file_name() else { continue };
            let destination = processing.join(name);
            if !destination.is_dir() {
                fs::rename(&serie, destination)?;
                continue;
            }
            for file in entries(&serie)?.into_iter().filter(|path| path.is_file()) {
                let Some(name) = file.file_name() else { continue };
                let target = destination.join(name);
                if target.exists() {
                    return Err(io::Error::other(format!("{} already exists", target.display())));
                }
                fs::rename(&file, target)?;
            }
            // Fails with folders left in it, which stay.
            fs::remove_dir(&serie)?;
        }
        fs::remove_dir(&source)?;
    }
    Ok(())
}

fn extract_archives(options: &Options, report: &(impl Fn(Event) + Sync)) -> io::Result<()> {
    let mut archives = Vec::new();
    for file in files_under(&options.processing)? {
        if has_extension(&file, &ARCHIVE_EXTENSIONS) {
            archives.push((fs::metadata(&file)?.len(), file));
        }
    }
    // The longest first, so they do not end alone.
    archives.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    let total = archives.len();
    report(Event::Archives { done: 0, total });
    let done = AtomicUsize::new(0);
    in_parallel(&archives, |(_, file)| {
        let failure = match catch_unwind(AssertUnwindSafe(|| extract_in_place(file))) {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some((error.key, error.source.to_string())),
            Err(_) => Some(("ExtractRar", "the archive could not be read".into())),
        };
        if let Some((key, detail)) = failure {
            report(error(options, key, file, detail));
        }
        report(Event::Archives {
            done: done.fetch_add(1, Relaxed) + 1,
            total,
        });
    });
    Ok(())
}

fn convert_images(options: &Options, report: &(impl Fn(Event) + Sync)) -> io::Result<()> {
    let images: Vec<PathBuf> = files_under(&options.processing)?
        .into_iter()
        .filter(|file| has_extension(file, &IMAGE_EXTENSIONS))
        .collect();
    // Two images of one name would be written to the same file, one page lost.
    let mut names: HashMap<PathBuf, usize> = HashMap::new();
    for image in &images {
        *names.entry(image.with_extension("")).or_default() += 1;
    }
    let total = images.len();
    report(Event::Images { done: 0, total });
    let done = AtomicUsize::new(0);
    // Weighed along the way, to read no folder again.
    let extracted_bytes = AtomicU64::new(0);
    let (split_images, split_bytes) = (AtomicUsize::new(0), AtomicU64::new(0));
    in_parallel(&images, |file| {
        let bytes = fs::metadata(file).map_or(0, |file| file.len());
        extracted_bytes.fetch_add(bytes, Relaxed);
        let mut weight = Weight { images: 1, bytes };
        let failure = if names[&file.with_extension("")] > 1 {
            Some(("SameName", String::new()))
        } else {
            match catch_unwind(AssertUnwindSafe(|| convert(file, &options.settings))) {
                Ok(Ok(written)) => {
                    weight = written.unwrap_or(weight);
                    None
                }
                Ok(Err(error)) => Some(("ConvertImage", error.to_string())),
                Err(_) => Some(("ConvertImage", "the image could not be read".into())),
            }
        };
        if let Some((key, detail)) = failure {
            report(error(options, key, file, detail));
        }
        split_images.fetch_add(weight.images, Relaxed);
        split_bytes.fetch_add(weight.bytes, Relaxed);
        report(Event::Images {
            done: done.fetch_add(1, Relaxed) + 1,
            total,
        });
    });
    let extracted = Weight {
        images: total,
        bytes: extracted_bytes.into_inner(),
    };
    report(Event::Weighed(Step::Extracted, extracted));
    let split = Weight {
        images: split_images.into_inner(),
        bytes: split_bytes.into_inner(),
    };
    report(Event::Weighed(Step::Split, split));
    Ok(())
}

fn part_count(width: u32, height: u32) -> u32 {
    if u64::from(height) <= 3 * u64::from(width) || height < SPLIT_HEIGHT {
        return 1;
    }
    (f64::from(height) / f64::from(SPLIT_HEIGHT)).round_ties_even() as u32
}

/// Writes an image in the server's format and width, split when too tall. Left as it is when it already fits. At the
/// server's quality, or the image's own if known and lower. Tells what was written, `None` when left as it is.
fn convert(file: &Path, settings: &SettingsDataDto) -> Result<Option<Weight>, PictureError> {
    let source = pictures::source_quality(file)?;
    let quality = source.map_or(settings.image_quality, |source| source.min(settings.image_quality));
    let extension = settings.image_format.extension();
    if !has_extension(file, &["jxl"])
        && has_extension(file, &[extension])
        && source.is_none_or(|source| source <= settings.image_quality)
    {
        let (width, height) = pictures::dimensions(file)?;
        if part_count(width, height) == 1 && width <= settings.max_chapter_width {
            return Ok(None);
        }
    }

    let mut image = pictures::decode(file)?;
    let parts = part_count(image.width(), image.height());
    if image.width() > settings.max_chapter_width {
        image = resize(image, settings.max_chapter_width)?;
    }
    if image.color().has_alpha() {
        image = DynamicImage::ImageRgb8(image.into_rgb8());
    }
    let part_height = image.height() / parts;
    let mut encoded = Vec::new();
    let mut weight = Weight::default();
    for part in 0..parts {
        let offset = part * part_height;
        let bytes = if parts == 1 {
            pictures::encode(&image, settings.image_format, quality)?
        } else {
            let height = if part == parts - 1 {
                image.height() - offset
            } else {
                part_height
            };
            let cropped = image.crop_imm(0, offset, image.width(), height);
            pictures::encode(&cropped, settings.image_format, quality)?
        };
        let name = if parts == 1 {
            file.with_extension(extension)
        } else {
            let mut name = file.file_stem().unwrap_or_default().to_owned();
            name.push(format!("_{:03}.{extension}", part + 1));
            file.with_file_name(name)
        };
        weight.add(bytes.len() as u64);
        encoded.push((name, bytes));
    }
    replace(file, &encoded)?;
    Ok(Some(weight))
}

/// To a smaller width, keeping the ratio. Transparent images are filtered with Mitchell, as ImageMagick does.
pub(crate) fn resize(image: DynamicImage, width: u32) -> Result<DynamicImage, PictureError> {
    let height = (f64::from(image.height()) * f64::from(width) / f64::from(image.width())).round() as u32;
    let height = height.max(1);
    let (pixel, filter) = match &image {
        DynamicImage::ImageLuma8(_) => (fir::PixelType::U8, fir::FilterType::Lanczos3),
        DynamicImage::ImageRgba8(_) => (fir::PixelType::U8x4, fir::FilterType::Mitchell),
        _ => (fir::PixelType::U8x3, fir::FilterType::Lanczos3),
    };
    let failed = |error: String| PictureError::Io(io::Error::other(error));
    let (source_width, source_height) = (image.width(), image.height());
    let source = fir::images::Image::from_vec_u8(source_width, source_height, image.into_bytes(), pixel)
        .map_err(|error| failed(error.to_string()))?;
    let mut destination = fir::images::Image::new(width, height, pixel);
    let options = fir::ResizeOptions::new().resize_alg(fir::ResizeAlg::Convolution(filter));
    fir::Resizer::new()
        .resize(&source, &mut destination, &options)
        .map_err(|error| failed(error.to_string()))?;
    let bytes = destination.into_vec();
    let resized = match pixel {
        fir::PixelType::U8 => GrayImage::from_raw(width, height, bytes).map(DynamicImage::ImageLuma8),
        fir::PixelType::U8x4 => RgbaImage::from_raw(width, height, bytes).map(DynamicImage::ImageRgba8),
        _ => RgbImage::from_raw(width, height, bytes).map(DynamicImage::ImageRgb8),
    };
    resized.ok_or_else(|| failed("the resized image has the wrong size".into()))
}

/// Ends the name, before the extension, of an image being written. Not a name a user would give: such a file may be
/// deleted.
const PARTIAL: &str = ".manax-part";

/// The name an image is written under before it replaces the original, the extension kept last.
pub fn temporary(file: &Path) -> PathBuf {
    let mut name = file.file_stem().unwrap_or_default().to_owned();
    name.push(PARTIAL);
    if let Some(extension) = file.extension() {
        name.push(".");
        name.push(extension);
    }
    file.with_file_name(name)
}

/// The name the image written under this one was to take; none for a file that is not one.
fn finished(file: &Path) -> Option<PathBuf> {
    let mut name = file.file_stem()?.to_str()?.strip_suffix(PARTIAL)?.to_owned();
    if let Some(extension) = file.extension() {
        name.push('.');
        name.push_str(extension.to_str()?);
    }
    Some(file.with_file_name(name))
}

/// Ends the writes that were interrupted. An original goes only once what replaces it is whole: with the original still
/// there the partial image is deleted, else it is the only copy of the page and takes its name.
fn settle_partials(processing: &Path) -> io::Result<()> {
    for file in files_under(processing)? {
        let Some(page) = finished(&file) else { continue };
        if has_extension(&file, &IMAGE_EXTENSIONS) && !has_original(&page)? {
            fs::rename(&file, page)?;
        } else {
            fs::remove_file(&file)?;
        }
    }
    Ok(())
}

/// Whether what `page` was made from is still there: an image of its name, or the tall one it is a part of (`3` for
/// `3_001`).
fn has_original(page: &Path) -> io::Result<bool> {
    let name = page.file_stem().unwrap_or_default().to_string_lossy();
    let whole = name
        .rsplit_once('_')
        .filter(|(_, part)| part.len() >= 3 && part.bytes().all(|byte| byte.is_ascii_digit()))
        .map(|(whole, _)| whole);
    let siblings = entries(page.parent().unwrap_or(Path::new("")))?;
    Ok(siblings
        .iter()
        .filter(|file| file.is_file() && has_extension(file, &IMAGE_EXTENSIONS))
        .any(|file| {
            let stem = file.file_stem().unwrap_or_default().to_string_lossy();
            stem == name
                || Some(stem.as_ref()) == whole
                    && pictures::dimensions(file).is_ok_and(|(width, height)| part_count(width, height) > 1)
        }))
}

/// The original is replaced only once every new file holds its data.
fn replace(original: &Path, files: &[(PathBuf, Vec<u8>)]) -> Result<(), PictureError> {
    let written = files
        .iter()
        .try_for_each(|(name, bytes)| fs::write(temporary(name), bytes));
    if let Err(error) = written {
        for (name, _) in files {
            // The write already failed: its error is the one to tell.
            let _ = fs::remove_file(temporary(name));
        }
        return Err(error.into());
    }
    // Removed first: where the case of names is ignored, it may be one of the new ones.
    fs::remove_file(original)?;
    for (name, _) in files {
        fs::rename(temporary(name), name)?;
    }
    Ok(())
}

fn merge_small_images(options: &Options, report: &(impl Fn(Event) + Sync)) -> io::Result<()> {
    for serie in entries(&options.processing)?.into_iter().filter(|path| path.is_dir()) {
        for chapter in entries(&serie)?.into_iter().filter(|path| path.is_dir()) {
            if let Err(failure) = merge_chapter(&chapter, options.small_image_height, options.settings.image_quality) {
                report(error(options, "MergeImages", &chapter, failure.to_string()));
            }
        }
    }
    Ok(())
}

/// Appends each run of short images to the one before them.
fn merge_chapter(chapter: &Path, small_height: u32, server_quality: u32) -> Result<(), PictureError> {
    let mut images: Vec<PathBuf> = entries(chapter)?
        .into_iter()
        .filter(|file| file.is_file() && has_extension(file, &IMAGE_EXTENSIONS))
        .collect();
    images.sort_by(|a, b| natural_compare(a.as_os_str(), b.as_os_str()));
    let mut start = 0;
    while start < images.len() {
        let mut end = start + 1;
        while end < images.len() && pictures::dimensions(&images[end])?.1 < small_height {
            end += 1;
        }
        if end - start > 1 {
            merge(&images[start..end], server_quality)?;
        }
        start = end;
    }
    Ok(())
}

/// One below the other, left aligned on white, into the first, decoding and encoding each page once. At the quality of
/// the first, the server's when unknown.
fn merge(images: &[PathBuf], server_quality: u32) -> Result<(), PictureError> {
    let target = &images[0];
    let format = match target.extension().map(OsStr::to_ascii_lowercase) {
        Some(extension) if extension == "png" => ImageFormat::Png,
        Some(extension) if extension == "webp" => ImageFormat::Webp,
        Some(extension) if extension == "jpg" || extension == "jpeg" => ImageFormat::Jpeg,
        _ => return Err(io::Error::other("this format cannot be written").into()),
    };
    let quality = pictures::source_quality(target)?.unwrap_or(server_quality);
    let pages = images
        .iter()
        .map(|image| pictures::decode(image))
        .collect::<Result<Vec<_>, _>>()?;
    let width = pages.iter().map(DynamicImage::width).max().unwrap_or(0);
    let height = pages.iter().map(DynamicImage::height).sum();
    let mut merged = RgbImage::from_pixel(width, height, image::Rgb([255; 3]));
    let mut offset = 0;
    for page in &pages {
        merged.copy_from(&page.to_rgb8(), 0, offset)?;
        offset += page.height();
    }
    let mut merged = DynamicImage::ImageRgb8(merged);
    if pages.iter().all(|page| !page.color().has_color()) {
        merged = DynamicImage::ImageLuma8(merged.into_luma8());
    }
    let bytes = pictures::encode(&merged, format, quality)?;
    replace(target, &[(target.clone(), bytes)])?;
    for image in &images[1..] {
        fs::remove_file(image)?;
    }
    Ok(())
}

/// Tells the weight of the images left.
fn remove_unwanted(options: &Options) -> io::Result<Weight> {
    settle_partials(&options.processing)?;
    let mut left = Weight::default();
    for file in files_under(&options.processing)? {
        let unwanted = options
            .formats_to_delete
            .iter()
            .any(|format| has_extension(&file, &[format]));
        if unwanted {
            fs::remove_file(file)?;
        } else if has_extension(&file, &IMAGE_EXTENSIONS) {
            left.add(fs::metadata(&file)?.len());
        }
    }
    remove_empty_folders(&options.processing)?;
    Ok(left)
}

/// The weight of the images under a folder. The kind and size of a file come with its folder's listing where the
/// system gives them, so thousands of pages stay quick.
pub fn weigh(folder: &Path) -> io::Result<Weight> {
    let mut weight = Weight::default();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                folders.push(path);
            } else if has_extension(&path, &IMAGE_EXTENSIONS) {
                let file = if kind.is_symlink() {
                    fs::metadata(&path)
                } else {
                    entry.metadata()
                };
                // A link to nothing is no image.
                if let Ok(file) = file
                    && file.is_file()
                {
                    weight.add(file.len());
                }
            }
        }
    }
    Ok(weight)
}

fn remove_empty_folders(folder: &Path) -> io::Result<()> {
    for child in entries(folder)? {
        if is_folder(&child) {
            remove_empty_folders(&child)?;
            if fs::read_dir(&child)?.next().is_none() {
                fs::remove_dir(child)?;
            }
        }
    }
    Ok(())
}

fn entries(folder: &Path) -> io::Result<Vec<PathBuf>> {
    fs::read_dir(folder)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect()
}

/// Not a link to a folder: what is outside the processing folder is left alone.
fn is_folder(path: &Path) -> bool {
    path.is_dir() && !path.is_symlink()
}

fn files_under(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for path in entries(&folder)? {
            if is_folder(&path) {
                folders.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    Ok(files)
}

/// The case is ignored.
fn has_extension(file: &Path, extensions: &[&str]) -> bool {
    file.extension()
        .is_some_and(|extension| extensions.iter().any(|wanted| extension.eq_ignore_ascii_case(wanted)))
}

fn error(options: &Options, key: &'static str, file: &Path, detail: String) -> Event {
    let file = file.strip_prefix(&options.processing).unwrap_or(file);
    Event::Error(CleanupError {
        key,
        file: file.display().to_string(),
        detail,
    })
}

/// All cores but one, left to the interface.
fn in_parallel<T: Sync>(items: &[T], work: impl Fn(&T) + Sync) {
    let threads = std::thread::available_parallelism().map_or(1, |count| count.get().saturating_sub(1).max(1));
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads.min(items.len()) {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Relaxed)) {
                    work(item);
                }
            });
        }
    });
}

/// Natural order: runs of digits compare as numbers.
pub fn natural_compare(a: &OsStr, b: &OsStr) -> Ordering {
    fn parts(text: &str) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut start = 0;
        let mut digits = false;
        for (index, character) in text.char_indices() {
            if index > start && character.is_ascii_digit() != digits {
                parts.push(&text[start..index]);
                start = index;
            }
            digits = character.is_ascii_digit();
        }
        parts.push(&text[start..]);
        parts
    }
    let (a, b) = (a.to_string_lossy(), b.to_string_lossy());
    let (first, second) = (parts(&a), parts(&b));
    first
        .iter()
        .zip(&second)
        .map(|(x, y)| match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            _ => x.cmp(y),
        })
        .find(|order| order.is_ne())
        .unwrap_or_else(|| first.len().cmp(&second.len()).then_with(|| a.cmp(&b)))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::sync::Mutex;

    use image::{DynamicImage, RgbImage};
    use manax_library::dto::setting::{ImageFormat, SettingsDataDto};

    use super::{CleanupError, Event, Options, Step, Weight, clean, natural_compare, part_count, temporary, weigh};
    use crate::pictures::{dimensions, encode};
    use crate::storage::TestFolder;

    fn page(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, [10, 20, 30].into()));
        encode(&image, format, 0).unwrap()
    }

    fn run(processing: &Path) -> Vec<CleanupError> {
        let options = Options {
            processing: processing.to_path_buf(),
            settings: SettingsDataDto::default(),
            small_image_height: 150,
            formats_to_delete: vec!["xml".into()],
        };
        let errors = Mutex::new(Vec::new());
        clean(&options, |event| {
            if let Event::Error(error) = event {
                errors.lock().unwrap().push(error);
            }
        });
        errors.into_inner().unwrap()
    }

    #[test]
    fn a_source_folder_is_extracted_converted_merged_and_emptied_of_what_is_not_wanted() {
        let folder = TestFolder::new();
        let serie = folder.path().join("Source (EN)/Serie");
        fs::create_dir_all(&serie).unwrap();
        let mut archive = zip::ZipWriter::new(fs::File::create(serie.join("Chapter 1.cbz")).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, content) in [
            ("1.png", page(900, 450, ImageFormat::Png)),
            ("2.png", page(900, 100, ImageFormat::Png)),
            ("3.jpg", page(100, 5200, ImageFormat::Jpeg)),
            ("info.XML", b"<info/>".to_vec()),
            ("empty/left.manax-part.txt", Vec::from("half")),
        ] {
            archive.start_file(name, options).unwrap();
            archive.write_all(&content).unwrap();
        }
        archive.finish().unwrap();

        assert_eq!(run(folder.path()), []);

        let chapter = folder.path().join("Serie/Chapter 1");
        let mut names: Vec<_> = fs::read_dir(&chapter)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["1.webp", "3_001.webp", "3_002.webp"]);
        // 800x400 and the 800x89 below it.
        assert_eq!(dimensions(&chapter.join("1.webp")).unwrap(), (800, 489));
        assert_eq!(dimensions(&chapter.join("3_002.webp")).unwrap(), (100, 2600));
        assert!(!folder.path().join("Source (EN)").exists());
    }

    #[test]
    fn the_images_are_weighed_at_each_step() {
        let folder = TestFolder::new();
        let chapter = folder.path().join("Serie/Chapter");
        fs::create_dir_all(&chapter).unwrap();
        let pages = [
            ("1.png", page(900, 450, ImageFormat::Png)),
            ("2.png", page(900, 100, ImageFormat::Png)),
            ("3.jpg", page(100, 5200, ImageFormat::Jpeg)),
            ("broken.png", b"not an image".to_vec()),
        ];
        for (name, bytes) in &pages {
            fs::write(chapter.join(name), bytes).unwrap();
        }
        fs::write(chapter.join("info.xml"), "<info/>").unwrap();
        let options = Options {
            processing: folder.path().to_path_buf(),
            settings: SettingsDataDto::default(),
            // No page is short enough to be merged.
            small_image_height: 0,
            formats_to_delete: vec!["xml".into(), "png".into()],
        };
        let weights = Mutex::new(Vec::new());
        clean(&options, |event| {
            if let Event::Weighed(step, weight) = event {
                weights.lock().unwrap().push((step, weight));
            }
        });

        let weights = weights.into_inner().unwrap();
        let extracted = Weight {
            images: 4,
            bytes: pages.iter().map(|(_, bytes)| bytes.len() as u64).sum(),
        };
        assert_eq!(weights[0], (Step::Extracted, extracted));
        // The tall page became two, the broken one is still there.
        assert_eq!((weights[1].0, weights[1].1.images), (Step::Split, 5));
        let left = weigh(folder.path()).unwrap();
        assert_eq!(weights[2], (Step::Merged, left));
        assert_eq!(left.images, 4);
        // Only the broken page went between the two.
        assert_eq!(weights[1].1.bytes - left.bytes, 12);
    }

    #[test]
    fn what_cannot_be_processed_is_told_and_kept() {
        let folder = TestFolder::new();
        let chapter = folder.path().join("Serie/Chapter");
        fs::create_dir_all(&chapter).unwrap();
        fs::write(chapter.join("broken.cbz"), "not an archive").unwrap();
        fs::write(chapter.join("broken.png"), "not an image").unwrap();
        fs::write(chapter.join("same.png"), page(10, 200, ImageFormat::Png)).unwrap();
        fs::write(chapter.join("same.jpg"), page(10, 200, ImageFormat::Jpeg)).unwrap();

        let mut errors: Vec<_> = run(folder.path()).into_iter().map(|error| error.key).collect();
        errors.sort_unstable();

        assert_eq!(errors, ["ConvertImage", "ExtractZip", "SameName", "SameName"]);
        for name in ["broken.cbz", "broken.png", "same.png", "same.jpg"] {
            assert!(chapter.join(name).is_file(), "{name}");
        }
    }

    #[test]
    fn a_page_named_like_a_partial_write_is_kept() {
        let folder = TestFolder::new();
        let chapter = folder.path().join("Serie/Chapter");
        fs::create_dir_all(&chapter).unwrap();
        fs::write(chapter.join("ch.part.1.png"), page(10, 200, ImageFormat::Png)).unwrap();

        assert_eq!(run(folder.path()), []);

        assert!(chapter.join("ch.part.1.webp").is_file(), "the page was deleted");
    }

    /// The original goes before the new page takes its name: stopped in between, only the partial one is left.
    #[test]
    fn a_page_whose_replacement_was_interrupted_is_not_lost() {
        let folder = TestFolder::new();
        let chapter = folder.path().join("Serie/Chapter");
        fs::create_dir_all(&chapter).unwrap();
        let bytes = page(10, 200, ImageFormat::Webp);
        fs::write(temporary(&chapter.join("1.webp")), &bytes).unwrap();

        run(folder.path());

        let left: Vec<_> = fs::read_dir(&chapter)
            .map(|entries| entries.map(|entry| fs::read(entry.unwrap().path()).unwrap()).collect())
            .unwrap_or_default();
        assert_eq!(left, [bytes], "the only copy of the page was deleted");
    }

    /// Pages `3_001` and `3_002` are made from the tall page 3.
    #[test]
    fn a_partial_page_goes_when_its_original_is_there() {
        let part = page(100, 2600, ImageFormat::Webp);
        for (original, partial, left) in [
            (
                Some(("1.webp", page(10, 200, ImageFormat::Webp))),
                "1.webp",
                vec!["1.webp"],
            ),
            (
                Some(("3.png", page(100, 5200, ImageFormat::Png))),
                "3_001.webp",
                vec!["3_001.webp", "3_002.webp"],
            ),
            // The first part took its name, and the original is gone.
            (
                Some(("3_001.webp", part.clone())),
                "3_002.webp",
                vec!["3_001.webp", "3_002.webp"],
            ),
            // Not tall: another page.
            (
                Some(("3.webp", page(10, 200, ImageFormat::Webp))),
                "3_001.webp",
                vec!["3.webp", "3_001.webp"],
            ),
            (None, "3_001.webp", vec!["3_001.webp"]),
        ] {
            let folder = TestFolder::new();
            let chapter = folder.path().join("Serie/Chapter");
            fs::create_dir_all(&chapter).unwrap();
            if let Some((name, bytes)) = original {
                fs::write(chapter.join(name), bytes).unwrap();
            }
            fs::write(temporary(&chapter.join(partial)), &part).unwrap();

            assert_eq!(run(folder.path()), []);

            let mut names: Vec<_> = fs::read_dir(&chapter)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, left);
        }
    }

    /// PNG, like HEIF, AVIF, JPEG XL and lossy WebP, tells no quality.
    #[test]
    fn a_page_of_unknown_quality_is_written_at_the_servers() {
        let folder = TestFolder::new();
        let chapter = folder.path().join("Serie/Chapter");
        fs::create_dir_all(&chapter).unwrap();
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(200, 200, |x, y| {
            [(x * 37 % 256) as u8, (y * 91 % 256) as u8, (x * y % 256) as u8].into()
        }));
        fs::write(chapter.join("1.png"), encode(&image, ImageFormat::Png, 0).unwrap()).unwrap();

        assert_eq!(run(folder.path()), []);

        let quality = SettingsDataDto::default().image_quality;
        let expected = encode(&image, ImageFormat::Webp, quality).unwrap();
        assert_ne!(expected, encode(&image, ImageFormat::Webp, 0).unwrap());
        assert!(fs::read(chapter.join("1.webp")).unwrap() == expected);
    }

    #[test]
    fn a_missing_processing_folder_stops_the_cleanup() {
        let errors = run(Path::new(""));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].key, "CleanupStopped");
    }

    #[test]
    fn tall_pages_are_split_and_digits_compare_as_numbers() {
        assert_eq!(part_count(1000, 3000), 1);
        assert_eq!(part_count(100, 2559), 1);
        assert_eq!(part_count(800, 6400), 2);
        assert_eq!(part_count(800, 12800), 5);
        let mut names = ["10.png", "2.png", "1.png"];
        names.sort_by(|a, b| natural_compare(a.as_ref(), b.as_ref()));
        assert_eq!(names, ["1.png", "2.png", "10.png"]);
    }
}
