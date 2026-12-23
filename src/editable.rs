//! An image opened in the editor: its pixels as RGBA bytes, edited in place and written back
//! over the file in its own format.

use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use image::{DynamicImage, RgbaImage};
use manax_library::dto::setting::ImageFormat;

use crate::chapters::temporary;
use crate::pictures::{self, PictureError};
use crate::upload_settings::BrushShape;

/// Every entry is a full copy of the pixels.
const MAX_HISTORY: usize = 20;

/// A rectangle of pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The pixels one stamp of the pencil covers: an ellipse or a rectangle.
#[derive(Clone, Copy, Debug)]
pub struct Tip {
    pub shape: BrushShape,
    pub width: u32,
    pub height: u32,
}

struct Snapshot {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

#[derive(Debug)]
pub enum SaveError {
    /// Only JPEG, PNG and WebP are written.
    Format,
    Write(PictureError),
}

pub struct EditableImage {
    path: PathBuf,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    format: Option<ImageFormat>,
    alpha: bool,
    gray: bool,
    /// `None` when the file does not tell.
    quality: Option<u32>,
    modified: bool,
    /// Grows with each change of the pixels.
    version: u64,
    /// A stroke has started and not painted yet.
    edit_pending: bool,
    undo: VecDeque<Snapshot>,
    redo: Vec<Snapshot>,
}

pub struct PendingSave {
    pub path: PathBuf,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    format: Option<ImageFormat>,
    alpha: bool,
    gray: bool,
    /// `None` when the file does not tell.
    quality: Option<u32>,
    version: u64,
}

impl PendingSave {
    /// Written next to the file first, so a failed write leaves the original untouched. At the file's own quality, the
    /// server's when unknown. Returns the version written.
    pub fn write(self, server_quality: u32) -> Result<u64, SaveError> {
        let format = self.format.ok_or(SaveError::Format)?;
        // A gray image stays gray unless colour was painted on it.
        let gray = self.gray
            && self
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] == p[1] && p[1] == p[2]);
        let image = RgbaImage::from_raw(self.width, self.height, self.pixels)
            .map(DynamicImage::ImageRgba8)
            .ok_or(SaveError::Format)?;
        let image = match (self.alpha, gray) {
            (true, _) => image,
            (false, false) => DynamicImage::ImageRgb8(image.into_rgb8()),
            (false, true) => DynamicImage::ImageLuma8(image.into_luma8()),
        };
        let quality = self.quality.unwrap_or(server_quality);
        let bytes = pictures::encode(&image, format, quality).map_err(SaveError::Write)?;
        let written = temporary(&self.path);
        fs::write(&written, bytes)
            .and_then(|()| fs::rename(&written, &self.path))
            .map_err(|error| {
                let _ = fs::remove_file(&written);
                SaveError::Write(error.into())
            })?;
        Ok(self.version)
    }
}

/// Told by the content, not by the name.
fn format_of(path: &Path) -> std::io::Result<Option<ImageFormat>> {
    let mut start = Vec::new();
    fs::File::open(path)?.take(12).read_to_end(&mut start)?;
    Ok(if start.starts_with(&[0xFF, 0xD8]) {
        Some(ImageFormat::Jpeg)
    } else if start.starts_with(b"\x89PNG") {
        Some(ImageFormat::Png)
    } else if start.starts_with(b"RIFF") && start.get(8..) == Some(b"WEBP") {
        Some(ImageFormat::Webp)
    } else {
        None
    })
}

impl EditableImage {
    pub fn load(path: &Path) -> Result<Self, PictureError> {
        let image = pictures::decode(path)?;
        let (alpha, gray) = (image.color().has_alpha(), !image.color().has_color());
        let (width, height) = (image.width(), image.height());
        Ok(Self {
            path: path.to_path_buf(),
            width,
            height,
            pixels: image.into_rgba8().into_raw(),
            format: format_of(path)?,
            alpha,
            gray,
            quality: pictures::source_quality(path)?,
            modified: false,
            version: 0,
            edit_pending: false,
            undo: VecDeque::new(),
            redo: Vec::new(),
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// RGBA rows, without padding.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn modified(&self) -> bool {
        self.modified
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// The colour of a pixel of the image, `None` outside.
    pub fn pixel(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return None;
        }
        let index = (y as usize * self.width as usize + x as usize) * 4;
        Some([self.pixels[index], self.pixels[index + 1], self.pixels[index + 2]])
    }

    /// A copy of what a save writes, to be encoded off the UI thread.
    pub fn pending_save(&self) -> PendingSave {
        PendingSave {
            path: self.path.clone(),
            width: self.width,
            height: self.height,
            pixels: self.pixels.clone(),
            format: self.format,
            alpha: self.alpha,
            gray: self.gray,
            quality: self.quality,
            version: self.version,
        }
    }

    /// The pixels of `version` are on disk: the image stays modified if it changed since.
    pub fn saved(&mut self, version: u64) {
        self.modified = self.version != version;
    }

    /// Saves on the spot, for the tests.
    #[cfg(test)]
    pub fn save(&mut self) -> Result<(), SaveError> {
        let version = self.pending_save().write(94)?;
        self.saved(version);
        Ok(())
    }

    /// Before each stroke: the history is saved when it first paints, so a stroke outside the image leaves it as is.
    pub fn begin_edit(&mut self) {
        self.edit_pending = true;
    }

    /// A hard edged line of stamps without anti-aliasing, ends included, possibly outside the image. Returns the
    /// area that changed.
    pub fn draw_line(&mut self, from: (i32, i32), to: (i32, i32), tip: Tip, color: [u8; 3]) -> Option<Area> {
        let tip = Tip {
            width: tip.width.max(1),
            height: tip.height.max(1),
            ..tip
        };
        let dx = (to.0 - from.0).abs();
        let dy = -(to.1 - from.1).abs();
        let step = (if from.0 < to.0 { 1 } else { -1 }, if from.1 < to.1 { 1 } else { -1 });
        let mut error = dx + dy;
        let (mut x, mut y) = from;
        let mut painted = false;
        loop {
            painted |= self.stamp(x, y, tip, color);
            if (x, y) == to {
                break;
            }
            let doubled = 2 * error;
            if doubled >= dy {
                error += dy;
                x += step.0;
            }
            if doubled <= dx {
                error += dx;
                y += step.1;
            }
        }
        if !painted {
            return None;
        }
        self.modified = true;
        self.version += 1;
        let reach = (i64::from(tip.width) / 2 + 1, i64::from(tip.height) / 2 + 1);
        let left = (i64::from(from.0.min(to.0)) - reach.0).max(0);
        let top = (i64::from(from.1.min(to.1)) - reach.1).max(0);
        let right = (i64::from(from.0.max(to.0)) + reach.0 + 1).min(i64::from(self.width));
        let bottom = (i64::from(from.1.max(to.1)) + reach.1 + 1).min(i64::from(self.height));
        Some(Area {
            x: left as u32,
            y: top as u32,
            width: (right - left).max(0) as u32,
            height: (bottom - top).max(0) as u32,
        })
    }

    /// Fills the rows of the tip centred on the pixel, clipped to the image.
    fn stamp(&mut self, center_x: i32, center_y: i32, tip: Tip, color: [u8; 3]) -> bool {
        let (width, height) = (i64::from(tip.width), i64::from(tip.height));
        let left = i64::from(center_x) - (width - 1) / 2;
        let top = i64::from(center_y) - (height - 1) / 2;
        let middle_x = left as f64 + (width - 1) as f64 / 2.0;
        let middle_y = top as f64 + (height - 1) as f64 / 2.0;
        let packed = [color[0], color[1], color[2], 255];
        let mut painted = false;
        for y in top.max(0)..(top + height).min(i64::from(self.height)) {
            let (mut from, mut to) = (left, left + width - 1);
            if tip.shape == BrushShape::Circle {
                let normalized = (y as f64 - middle_y) / (height as f64 / 2.0);
                let reach = width as f64 / 2.0 * (1.0 - normalized * normalized).max(0.0).sqrt();
                from = (middle_x - reach - 1e-9).ceil() as i64;
                to = (middle_x + reach + 1e-9).floor() as i64;
            }
            let (from, to) = (from.max(0), to.min(i64::from(self.width) - 1));
            if to < from {
                continue;
            }
            if self.edit_pending {
                self.save_in_history();
            }
            painted = true;
            let row = y as usize * self.width as usize;
            let painted_row = &mut self.pixels[(row + from as usize) * 4..(row + to as usize + 1) * 4];
            painted_row.as_chunks_mut::<4>().0.fill(packed);
        }
        painted
    }

    /// Keeps only the area, clamped to the image. Nothing happens when it is empty or the whole image.
    pub fn crop(&mut self, area: Area) -> bool {
        let x = area.x.min(self.width);
        let y = area.y.min(self.height);
        let width = area.width.min(self.width - x);
        let height = area.height.min(self.height - y);
        if width == 0 || height == 0 || (width, height) == (self.width, self.height) {
            return false;
        }
        let mut cropped = Vec::with_capacity(width as usize * height as usize * 4);
        for row in y..y + height {
            let start = (row as usize * self.width as usize + x as usize) * 4;
            cropped.extend_from_slice(&self.pixels[start..start + width as usize * 4]);
        }
        self.change_size(Snapshot {
            width,
            height,
            pixels: cropped,
        });
        true
    }

    /// Removes the rows from `top` on and joins what is above and below; removing every row does nothing.
    pub fn remove_rows(&mut self, top: u32, height: u32) -> bool {
        let first = top.min(self.height);
        let last = top.saturating_add(height).min(self.height);
        if last <= first || last - first >= self.height {
            return false;
        }
        let row = self.width as usize * 4;
        let mut remaining = self.pixels[..first as usize * row].to_vec();
        remaining.extend_from_slice(&self.pixels[last as usize * row..]);
        self.change_size(Snapshot {
            width: self.width,
            height: self.height - (last - first),
            pixels: remaining,
        });
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo.pop_back() else {
            return false;
        };
        let current = self.restore(previous);
        self.redo.push(current);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        let current = self.restore(next);
        self.push_undo(current);
        true
    }

    fn change_size(&mut self, next: Snapshot) {
        self.edit_pending = false;
        let current = self.restore(next);
        self.push_undo(current);
        self.redo.clear();
    }

    /// Gives back what it replaces.
    fn restore(&mut self, snapshot: Snapshot) -> Snapshot {
        self.modified = true;
        self.version += 1;
        Snapshot {
            width: std::mem::replace(&mut self.width, snapshot.width),
            height: std::mem::replace(&mut self.height, snapshot.height),
            pixels: std::mem::replace(&mut self.pixels, snapshot.pixels),
        }
    }

    fn push_undo(&mut self, snapshot: Snapshot) {
        self.undo.push_back(snapshot);
        while self.undo.len() > MAX_HISTORY {
            self.undo.pop_front();
        }
    }

    fn save_in_history(&mut self) {
        self.edit_pending = false;
        self.push_undo(Snapshot {
            width: self.width,
            height: self.height,
            pixels: self.pixels.clone(),
        });
        self.redo.clear();
    }
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, GrayImage, Luma};
    use manax_library::dto::setting::ImageFormat;

    use super::{Area, EditableImage, Tip};
    use crate::pictures;
    use crate::storage::TestFolder;
    use crate::upload_settings::BrushShape;

    /// A gray PNG whose every row has its own shade.
    fn open(folder: &TestFolder, width: u32, height: u32) -> EditableImage {
        let image = GrayImage::from_fn(width, height, |_, y| Luma([y as u8]));
        let bytes = pictures::encode(&DynamicImage::ImageLuma8(image), ImageFormat::Png, 0).unwrap();
        let path = folder.path().join("page.png");
        std::fs::write(&path, bytes).unwrap();
        EditableImage::load(&path).unwrap()
    }

    fn painted(image: &EditableImage) -> Vec<String> {
        (0..image.height() as i32)
            .map(|y| {
                (0..image.width() as i32)
                    .map(|x| {
                        if image.pixel(x, y) == Some([255, 0, 0]) {
                            '#'
                        } else {
                            '.'
                        }
                    })
                    .collect()
            })
            .collect()
    }

    const RED: [u8; 3] = [255, 0, 0];

    #[test]
    fn stamps_have_the_shape_of_the_tip() {
        let folder = TestFolder::new();
        let mut image = open(&folder, 6, 5);
        let rectangle = Tip {
            shape: BrushShape::Rectangle,
            width: 4,
            height: 2,
        };
        image.begin_edit();
        image.draw_line((2, 2), (2, 2), rectangle, RED);
        assert_eq!(painted(&image), ["......", "......", ".####.", ".####.", "......"]);

        let mut image = open(&folder, 6, 5);
        let circle = Tip {
            shape: BrushShape::Circle,
            width: 5,
            height: 5,
        };
        image.begin_edit();
        image.draw_line((2, 2), (2, 2), circle, RED);
        assert_eq!(painted(&image), [".###..", "#####.", "#####.", "#####.", ".###.."]);
    }

    #[test]
    fn strokes_crops_and_removed_rows_are_undone_and_redone() {
        let folder = TestFolder::new();
        let mut image = open(&folder, 4, 6);
        let dot = Tip {
            shape: BrushShape::Circle,
            width: 1,
            height: 1,
        };
        image.begin_edit();
        assert_eq!(image.draw_line((-5, -5), (-2, -2), dot, RED), None);
        assert!(!image.can_undo() && !image.modified());

        image.begin_edit();
        image.draw_line((0, 0), (3, 3), dot, RED);
        image.draw_line((3, 3), (3, 3), dot, RED);
        assert_eq!(painted(&image)[..4], ["#...", ".#..", "..#.", "...#"]);

        assert!(image.remove_rows(1, 3));
        assert_eq!(image.height(), 3);
        assert_eq!(image.pixel(1, 1), Some([4; 3]));
        assert!(!image.remove_rows(0, 3));

        assert!(image.crop(Area {
            x: 1,
            y: 1,
            width: 10,
            height: 1
        }));
        assert_eq!((image.width(), image.height()), (3, 1));

        assert!(image.undo() && image.undo() && image.undo());
        assert!(!image.undo());
        assert_eq!((image.width(), image.height()), (4, 6));
        assert_eq!(painted(&image)[0], "....");
        assert!(image.redo() && image.redo());
        assert_eq!(image.height(), 3);
    }

    #[test]
    fn a_saved_image_keeps_its_format_and_stays_gray_without_colour() {
        let folder = TestFolder::new();
        let mut image = open(&folder, 4, 6);
        let path = folder.path().join("page.png");
        assert!(image.remove_rows(0, 1));
        image.save().unwrap();
        assert!(!image.modified());
        let saved = pictures::decode(&path).unwrap();
        assert!(!saved.color().has_color());
        assert_eq!((saved.width(), saved.height()), (4, 5));

        let dot = Tip {
            shape: BrushShape::Circle,
            width: 1,
            height: 1,
        };
        image.draw_line((0, 0), (0, 0), dot, RED);
        image.save().unwrap();
        assert_eq!(pictures::decode(&path).unwrap().into_rgb8().get_pixel(0, 0).0, RED);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }
}
