//! The chapter folders of the processing folder and what the manual cleanup does to their images.
//! Removed files are kept aside until the page is dropped, to be undone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use image::{DynamicImage, GenericImage, Rgba, RgbaImage};
use manax_library::dto::setting::ImageFormat;

use crate::cleanup::temporary;
use crate::files::move_file;
use crate::{archives, cleanup, pictures};

pub struct SerieFolder {
    pub name: String,
    pub chapters: Vec<PathBuf>,
}

pub fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn sorted(folder: &Path, folders: bool) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() == folders {
            found.push(path);
        }
    }
    found
        .sort_by(|a, b| cleanup::natural_compare(a.file_name().unwrap_or_default(), b.file_name().unwrap_or_default()));
    Ok(found)
}

pub fn series(processing: &Path) -> io::Result<Vec<SerieFolder>> {
    sorted(processing, true)?
        .into_iter()
        .map(|folder| {
            Ok(SerieFolder {
                name: name_of(&folder),
                chapters: sorted(&folder, true)?
                    .into_iter()
                    .filter(|chapter| !archives::is_partial(chapter))
                    .collect(),
            })
        })
        .collect()
}

/// The images of a chapter folder, in reading order.
pub fn images(chapter: &Path) -> io::Result<Vec<PathBuf>> {
    sorted(chapter, false)
}

/// The format a file name asks for, among those that can be written.
fn format_of(file: &Path) -> Option<ImageFormat> {
    match file.extension()?.to_str()?.to_lowercase().as_str() {
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::Webp),
        _ => None,
    }
}

/// `right` is the earlier page and `left` the next one, as a right-to-left spread; shorter pages are completed in
/// white, then the whole is shrunk to the width of the widest page.
fn spread(left: DynamicImage, right: DynamicImage) -> Result<DynamicImage, pictures::PictureError> {
    let width = left.width().max(right.width());
    let height = left.height().max(right.height());
    let mut merged = RgbaImage::from_pixel(left.width() + right.width(), height, Rgba([255; 4]));
    merged.copy_from(&left.to_rgba8(), 0, 0)?;
    merged.copy_from(&right.to_rgba8(), left.width(), 0)?;
    let merged = DynamicImage::ImageRgba8(merged);
    let color = left.color().has_color() || right.color().has_color();
    let alpha = left.color().has_alpha() || right.color().has_alpha();
    let merged = match (alpha, color) {
        (true, _) => merged,
        (false, true) => DynamicImage::ImageRgb8(merged.into_rgb8()),
        (false, false) => DynamicImage::ImageLuma8(merged.into_luma8()),
    };
    cleanup::resize(merged, width)
}

enum Action {
    /// Each removed file and where it is kept.
    Delete(Vec<(PathBuf, PathBuf)>),
    /// The merged file, then the two pages it was made of.
    Merge(PathBuf, Vec<(PathBuf, PathBuf)>),
}

/// The deletions and merges that can be undone.
pub struct Edits {
    trash: PathBuf,
    next: u64,
    actions: Vec<(PathBuf, Action)>,
}

impl Edits {
    /// `trash` is a folder of its own: it is removed when this is dropped.
    pub fn new(trash: PathBuf) -> Self {
        Self {
            trash,
            next: 0,
            actions: Vec::new(),
        }
    }

    fn set_aside(&mut self, file: &Path) -> io::Result<PathBuf> {
        fs::create_dir_all(&self.trash)?;
        self.next += 1;
        let kept = self.trash.join(format!("{}-{}", self.next, name_of(file)));
        move_file(file, &kept)?;
        Ok(kept)
    }

    /// One undo for the whole batch, also covering the pages removed before a failure.
    pub fn delete(&mut self, chapter: &Path, images: &[PathBuf]) -> io::Result<()> {
        let mut removed = Vec::new();
        let mut outcome = Ok(());
        for image in images {
            match self.set_aside(image) {
                Ok(kept) => removed.push((image.clone(), kept)),
                Err(error) => {
                    outcome = Err(error);
                    break;
                }
            }
        }
        if !removed.is_empty() {
            self.actions.push((chapter.to_path_buf(), Action::Delete(removed)));
        }
        outcome
    }

    /// Merges `image` with `next`, the page after it, into one file named as `image`, at the quality of `next`, the
    /// server's when unknown.
    pub fn merge(
        &mut self,
        chapter: &Path,
        image: &Path,
        next: &Path,
        server_quality: u32,
    ) -> Result<(), pictures::PictureError> {
        let format = format_of(image).ok_or_else(|| io::Error::other("the format of the page cannot be written"))?;
        let merged = spread(pictures::decode(next)?, pictures::decode(image)?)?;
        let quality = pictures::source_quality(next)?.unwrap_or(server_quality);
        let bytes = pictures::encode(&merged, format, quality)?;
        let written = temporary(image);
        fs::write(&written, bytes).inspect_err(|_| {
            let _ = fs::remove_file(&written);
        })?;
        let kept_image = self.set_aside(image).inspect_err(|_| {
            let _ = fs::remove_file(&written);
        })?;
        let kept_next = match self.set_aside(next) {
            Ok(kept) => kept,
            Err(error) => {
                move_file(&kept_image, image)?;
                let _ = fs::remove_file(&written);
                return Err(error.into());
            }
        };
        let pages = vec![(image.to_path_buf(), kept_image), (next.to_path_buf(), kept_next)];
        self.actions
            .push((chapter.to_path_buf(), Action::Merge(image.to_path_buf(), pages)));
        fs::rename(written, image)?;
        Ok(())
    }

    /// How many images were deleted and how many merges made, without those undone.
    pub fn counts(&self) -> (usize, usize) {
        self.actions
            .iter()
            .fold((0, 0), |(deleted, merged), (_, action)| match action {
                Action::Delete(pages) => (deleted + pages.len(), merged),
                Action::Merge(..) => (deleted, merged + 1),
            })
    }

    /// Reverts the last deletion or merge made in `chapter`; false when there is none.
    pub fn undo(&mut self, chapter: &Path) -> io::Result<bool> {
        let Some(index) = self.actions.iter().rposition(|(of, _)| of == chapter) else {
            return Ok(false);
        };
        let pages = match self.actions.remove(index).1 {
            Action::Delete(pages) => pages,
            Action::Merge(merged, pages) => {
                fs::remove_file(merged)?;
                pages
            }
        };
        for (original, kept) in pages {
            move_file(&kept, &original)?;
        }
        Ok(true)
    }
}

impl Drop for Edits {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.trash);
    }
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, Rgb, RgbImage};
    use manax_library::dto::setting::ImageFormat;

    use super::{Edits, images, name_of, series};
    use crate::pictures;
    use crate::storage::TestFolder;

    fn page(width: u32, height: u32, shade: u8) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, Rgb([shade; 3])));
        pictures::encode(&image, ImageFormat::Png, 0).unwrap()
    }

    #[test]
    fn folders_and_pages_are_listed_in_reading_order() {
        let folder = TestFolder::new();
        for chapter in ["Serie/10", "Serie/2", "Other/1"] {
            std::fs::create_dir_all(folder.path().join(chapter)).unwrap();
        }
        std::fs::write(folder.path().join("Serie/2/10.png"), "").unwrap();
        std::fs::write(folder.path().join("Serie/2/9.png"), "").unwrap();

        let series = series(folder.path()).unwrap();
        let names: Vec<&str> = series.iter().map(|serie| serie.name.as_str()).collect();
        assert_eq!(names, ["Other", "Serie"]);
        let chapters: Vec<String> = series[1].chapters.iter().map(|c| name_of(c)).collect();
        assert_eq!(chapters, ["2", "10"]);
        let pages: Vec<String> = images(&series[1].chapters[0])
            .unwrap()
            .iter()
            .map(|p| name_of(p))
            .collect();
        assert_eq!(pages, ["9.png", "10.png"]);
    }

    #[test]
    fn deletions_and_merges_are_undone_in_turn() {
        let folder = TestFolder::new();
        let chapter = folder.path().join("chapter");
        std::fs::create_dir_all(&chapter).unwrap();
        let originals = [page(4, 6, 10), page(8, 4, 200), page(2, 2, 90)];
        for (index, bytes) in originals.iter().enumerate() {
            std::fs::write(chapter.join(format!("{index}.png")), bytes).unwrap();
        }
        let pages = images(&chapter).unwrap();
        let trash = folder.path().join("trash");
        let mut edits = Edits::new(trash.clone());

        edits.delete(&chapter, &pages[2..]).unwrap();
        edits.merge(&chapter, &pages[0], &pages[1], 94).unwrap();
        assert_eq!(images(&chapter).unwrap(), [pages[0].clone()]);
        assert_eq!(edits.counts(), (1, 1));
        // 12 pixels wide shrunk to the widest page, the next page on the left.
        let merged = pictures::decode(&pages[0]).unwrap().into_rgb8();
        assert_eq!(merged.dimensions(), (8, 4));
        assert!(merged.get_pixel(0, 0).0[0] > 180);
        assert!(merged.get_pixel(7, 0).0[0] < 40);

        assert!(edits.undo(&chapter).unwrap());
        assert!(edits.undo(&chapter).unwrap());
        assert!(!edits.undo(&chapter).unwrap());
        assert_eq!(edits.counts(), (0, 0));
        for (path, bytes) in pages.iter().zip(&originals) {
            assert_eq!(&std::fs::read(path).unwrap(), bytes);
        }

        edits.delete(&chapter, &pages[..1]).unwrap();
        drop(edits);
        assert!(!trash.exists());
    }
}
