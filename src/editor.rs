//! The image editor: crop, row removal and pencil on the images
//! picked in the manual cleanup. The page is shown as one image, sent again after each change.

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::app::{App, bind};
use crate::editable::{Area, EditableImage, SaveError, Tip};
use crate::local_settings::Stored;
use crate::navigation::Page;
use crate::runtime::compute;
use crate::ui_int::{from_ui, to_ui, ui_index};
use crate::upload::{UploadPage, hold, page_quality};
use crate::upload_settings::{BrushShape, Button, Pencil, Shortcut, UploadSettings, key_name};
use crate::{EditorData, EditorEntry, UploadTab, chapters, manual, notices};

const MIN_ZOOM: f32 = 0.02;
const MAX_ZOOM: f32 = 32.0;
/// How far from an edge of the crop it can be grabbed.
const EDGE_TOLERANCE: f32 = 6.0;
const FIT_MARGIN: f32 = 48.0;
const MAX_PENCIL: u32 = 10000;
const THUMBNAIL_WIDTH: u32 = 112;

/// How the image is placed in the view.
#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    zoom: f32,
    x: f32,
    y: f32,
}

impl View {
    /// Fits the image in the view, never past 100%.
    fn fit(image: (u32, u32), view: (f32, f32)) -> Self {
        let (width, height) = (image.0.max(1) as f32, image.1.max(1) as f32);
        let available = (
            (view.0 - 2.0 * FIT_MARGIN).max(1.0),
            (view.1 - 2.0 * FIT_MARGIN).max(1.0),
        );
        let zoom = (available.0 / width).min(available.1 / height).clamp(MIN_ZOOM, 1.0);
        Self {
            zoom,
            x: (view.0 - width * zoom) / 2.0,
            y: (view.1 - height * zoom) / 2.0,
        }
    }

    fn to_image(self, x: f32, y: f32) -> (f32, f32) {
        ((x - self.x) / self.zoom, (y - self.y) / self.zoom)
    }

    fn to_pixel(self, x: f32, y: f32) -> (i32, i32) {
        let (x, y) = self.to_image(x, y);
        (x.floor() as i32, y.floor() as i32)
    }

    /// The nearest line between two pixels, kept inside the image.
    fn to_edge(self, x: f32, y: f32, image: (u32, u32)) -> (u32, u32) {
        let (x, y) = self.to_image(x, y);
        (
            x.round().clamp(0.0, image.0 as f32) as u32,
            y.round().clamp(0.0, image.1 as f32) as u32,
        )
    }

    /// Zooms keeping the pixel under the pointer where it is.
    fn zoomed(self, x: f32, y: f32, factor: f32) -> Self {
        let zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let image = self.to_image(x, y);
        Self {
            zoom,
            x: x - image.0 * zoom,
            y: y - image.1 * zoom,
        }
    }

    /// Left, top, width, height on screen.
    fn to_screen(self, area: Area) -> (f32, f32, f32, f32) {
        (
            self.x + area.x as f32 * self.zoom,
            self.y + area.y as f32 * self.zoom,
            area.width as f32 * self.zoom,
            area.height as f32 * self.zoom,
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Edges {
    left: bool,
    top: bool,
    right: bool,
    bottom: bool,
}

impl Edges {
    fn any(self) -> bool {
        self != Self::default()
    }
}

/// The edges of the crop under the pointer.
fn hit_edges(view: View, area: Area, x: f32, y: f32) -> Edges {
    let (left, top, width, height) = view.to_screen(area);
    let (right, bottom) = (left + width, top + height);
    let near = |value: f32, edge: f32| (value - edge).abs() <= EDGE_TOLERANCE;
    let within_x = x >= left - EDGE_TOLERANCE && x <= right + EDGE_TOLERANCE;
    let within_y = y >= top - EDGE_TOLERANCE && y <= bottom + EDGE_TOLERANCE;
    Edges {
        left: within_y && near(x, left),
        right: within_y && !near(x, left) && near(x, right),
        top: within_x && near(y, top),
        bottom: within_x && !near(y, top) && near(y, bottom),
    }
}

fn from_corners(a: (u32, u32), b: (u32, u32)) -> Area {
    Area {
        x: a.0.min(b.0),
        y: a.1.min(b.1),
        width: a.0.abs_diff(b.0),
        height: a.1.abs_diff(b.1),
    }
}

fn contains(area: Area, pixel: (i32, i32)) -> bool {
    let (x, y) = (i64::from(pixel.0), i64::from(pixel.1));
    x >= i64::from(area.x)
        && y >= i64::from(area.y)
        && x < i64::from(area.x + area.width)
        && y < i64::from(area.y + area.height)
}

#[derive(Clone, Copy)]
enum Interaction {
    None,
    Drawing,
    Panning { from: (f32, f32), view: View },
    CreatingCrop { anchor: (u32, u32) },
    MovingCrop { from: (f32, f32), area: Area },
    ResizingCrop { area: Area, edges: Edges },
    RemovingRows { anchor: u32, edge: u32 },
}

struct Entry {
    path: PathBuf,
    image: Option<EditableImage>,
    loading: bool,
}

pub struct Editor {
    entries: Vec<Entry>,
    rows: Rc<VecModel<EditorEntry>>,
    page: slint::Image,
    selected: usize,
    crop_tool: bool,
    crop: Option<Area>,
    view: View,
    size: (f32, f32),
    fit_pending: bool,
    interaction: Interaction,
    pointer: Option<(f32, f32)>,
    shift: bool,
    last_pixel: Option<(i32, i32)>,
    pencil: Pencil,
    saved: HashSet<PathBuf>,
    /// A save is running.
    saving: bool,
    confirm_back: bool,
}

impl Editor {
    /// The crop tool, else the pencil.
    fn select_tool(&mut self, crop: bool) {
        self.crop_tool = crop;
        self.interaction = Interaction::None;
        if !crop {
            self.crop = None;
        }
    }

    fn image(&self) -> Option<&EditableImage> {
        self.entries.get(self.selected)?.image.as_ref()
    }

    fn image_mut(&mut self) -> Option<&mut EditableImage> {
        self.entries.get_mut(self.selected)?.image.as_mut()
    }

    fn tip(&self) -> Tip {
        Tip {
            shape: self.pencil.shape,
            width: self.pencil.size,
            height: match self.pencil.shape {
                BrushShape::Circle => self.pencil.size,
                BrushShape::Rectangle => self.pencil.height,
            },
        }
    }

    /// Sends the pixels of the image to the view again.
    fn refresh(&mut self) {
        self.page = self.image().map_or_else(slint::Image::default, |image| {
            let buffer =
                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(image.pixels(), image.width(), image.height());
            slint::Image::from_rgba8(buffer)
        });
    }

    /// Sends another image; the view is fitted when the size changed.
    fn rebuild(&mut self) {
        self.refresh();
        self.fit_pending |= self.image().is_some();
    }

    fn draw(&mut self, from: (i32, i32), to: (i32, i32)) {
        let (tip, color) = (self.tip(), self.pencil.color);
        if self
            .image_mut()
            .and_then(|image| image.draw_line(from, to, tip, color))
            .is_some()
        {
            self.refresh();
        }
    }

    fn mark(&self, index: usize) {
        if let Some(mut row) = self.rows.row_data(index) {
            row.modified = self.entries[index].image.as_ref().is_some_and(EditableImage::modified);
            self.rows.set_row_data(index, row);
        }
    }

    /// The thumbnail follows the pixels once the image is left.
    fn refresh_thumbnail(&self, index: usize) {
        let (Some(image), Some(mut row)) = (self.entries[index].image.as_ref(), self.rows.row_data(index)) else {
            return;
        };
        let width = THUMBNAIL_WIDTH.min(image.width()).max(1);
        let height = (u64::from(image.height()) * u64::from(width) / u64::from(image.width().max(1))).max(1) as u32;
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
        let target = buffer.make_mut_bytes();
        for y in 0..height {
            let source_y = u64::from(y) * u64::from(image.height()) / u64::from(height);
            for x in 0..width {
                let source_x = u64::from(x) * u64::from(image.width()) / u64::from(width);
                let from = ((source_y * u64::from(image.width()) + source_x) * 4) as usize;
                let to = ((y * width + x) * 4) as usize;
                target[to..to + 4].copy_from_slice(&image.pixels()[from..from + 4]);
            }
        }
        row.thumbnail = slint::Image::from_rgba8(buffer);
        self.rows.set_row_data(index, row);
    }

    fn commit_crop(&mut self) {
        let Some(area) = self.crop.take() else { return };
        if self.image_mut().is_some_and(|image| image.crop(area)) {
            self.rebuild();
        }
    }

    /// The crop given by the number fields.
    fn set_crop(&mut self, x: i32, y: i32, width: i32, height: i32) {
        let Some(image) = self.image() else { return };
        if self.crop.is_none() {
            return;
        }
        let x = from_ui::<u32>(x).min(image.width() - 1);
        let y = from_ui::<u32>(y).min(image.height() - 1);
        self.crop = Some(Area {
            x,
            y,
            width: from_ui::<u32>(width.max(1)).min(image.width() - x),
            height: from_ui::<u32>(height.max(1)).min(image.height() - y),
        });
    }

    fn press(&mut self, x: f32, y: f32, button: Button, shift: bool, control: bool) {
        self.shift = shift;
        if self.image().is_none() {
            return;
        }
        let size = self.image().map(|i| (i.width(), i.height())).unwrap_or_default();
        match button {
            Button::Middle => {
                self.interaction = Interaction::Panning {
                    from: (x, y),
                    view: self.view,
                };
            }
            Button::Right if self.crop_tool && matches!(self.interaction, Interaction::None) => {
                let anchor = self.view.to_edge(x, y, size).1;
                self.interaction = Interaction::RemovingRows { anchor, edge: anchor };
            }
            Button::Right => {}
            Button::Left if self.crop_tool => self.press_crop(x, y, size),
            Button::Left => {
                let pixel = self.view.to_pixel(x, y);
                if control {
                    if let Some(color) = self.image().and_then(|image| image.pixel(pixel.0, pixel.1)) {
                        self.pencil.color = color;
                    }
                    return;
                }
                let start = self.last_pixel.filter(|_| shift).unwrap_or(pixel);
                if let Some(image) = self.image_mut() {
                    image.begin_edit();
                }
                self.draw(start, pixel);
                self.last_pixel = Some(pixel);
                self.interaction = Interaction::Drawing;
            }
        }
    }

    fn press_crop(&mut self, x: f32, y: f32, size: (u32, u32)) {
        let inside = self.crop.is_some_and(|area| contains(area, self.view.to_pixel(x, y)));
        let edges = self
            .crop
            .map(|area| hit_edges(self.view, area, x, y))
            .unwrap_or_default();
        self.interaction = match self.crop {
            Some(area) if edges.any() => Interaction::ResizingCrop { area, edges },
            Some(area) if inside => Interaction::MovingCrop {
                from: self.view.to_image(x, y),
                area,
            },
            _ => {
                self.crop = None;
                Interaction::CreatingCrop {
                    anchor: self.view.to_edge(x, y, size),
                }
            }
        };
    }

    fn moved(&mut self, x: f32, y: f32, shift: bool) {
        self.pointer = Some((x, y));
        self.shift = shift;
        let size = self.image().map(|i| (i.width(), i.height())).unwrap_or_default();
        match self.interaction {
            Interaction::None => {}
            Interaction::Panning { from, view } => {
                self.view = View {
                    x: view.x + x - from.0,
                    y: view.y + y - from.1,
                    ..view
                };
            }
            Interaction::Drawing => {
                let pixel = self.view.to_pixel(x, y);
                if let Some(last) = self.last_pixel
                    && last != pixel
                {
                    self.draw(last, pixel);
                }
                self.last_pixel = Some(pixel);
            }
            Interaction::CreatingCrop { anchor } => {
                self.crop = Some(from_corners(anchor, self.view.to_edge(x, y, size)));
            }
            Interaction::MovingCrop { from, area } => {
                let to = self.view.to_image(x, y);
                let place = |start: u32, delta: f32, room: u32| {
                    (i64::from(start) + delta.round() as i64).clamp(0, i64::from(room)) as u32
                };
                self.crop = Some(Area {
                    x: place(area.x, to.0 - from.0, size.0.saturating_sub(area.width)),
                    y: place(area.y, to.1 - from.1, size.1.saturating_sub(area.height)),
                    ..area
                });
            }
            Interaction::ResizingCrop { area, edges } => {
                let edge = self.view.to_edge(x, y, size);
                let first = (
                    if edges.left { edge.0 } else { area.x },
                    if edges.top { edge.1 } else { area.y },
                );
                let second = (
                    if edges.right { edge.0 } else { area.x + area.width },
                    if edges.bottom { edge.1 } else { area.y + area.height },
                );
                self.crop = Some(from_corners(first, second));
            }
            Interaction::RemovingRows { anchor, .. } => {
                let edge = self.view.to_edge(x, y, size).1;
                self.interaction = Interaction::RemovingRows { anchor, edge };
            }
        }
    }

    fn release(&mut self, button: Button) {
        if let Interaction::RemovingRows { anchor, edge } = self.interaction {
            if button != Button::Right {
                return;
            }
            let (top, bottom) = (anchor.min(edge), anchor.max(edge));
            if bottom > top
                && self
                    .image_mut()
                    .is_some_and(|image| image.remove_rows(top, bottom - top))
            {
                self.crop = None;
                self.rebuild();
            }
        }
        if self.crop.is_some_and(|area| area.width == 0 || area.height == 0) {
            self.crop = None;
        }
        self.interaction = Interaction::None;
    }

    fn scrolled(&mut self, x: f32, y: f32, delta: (f32, f32), shift: bool, control: bool) {
        if self.image().is_none() {
            return;
        }
        // A wheel step is 60 logical pixels.
        if control {
            self.view = self.view.zoomed(x, y, 1.2f32.powf(delta.1 / 60.0));
        } else if shift {
            self.view.x += delta.0 + delta.1;
        } else {
            self.view.x += delta.0;
            self.view.y += delta.1;
        }
        self.fit_pending = false;
    }

    /// The cursor of `image-editor.slint`.
    fn cursor(&self) -> i32 {
        let (Some(area), Some((x, y)), true) = (self.crop, self.pointer, self.crop_tool) else {
            return 0;
        };
        let edges = hit_edges(self.view, area, x, y);
        match (edges.left, edges.top, edges.right, edges.bottom) {
            (true, true, ..) | (_, _, true, true) => 1,
            (_, true, true, _) | (true, _, _, true) => 2,
            (true, ..) | (_, _, true, _) => 3,
            (_, true, ..) | (_, _, _, true) => 4,
            _ if contains(area, self.view.to_pixel(x, y)) => 5,
            _ => 0,
        }
    }

    /// Writes everything the view shows but the thumbnails.
    fn bind(&mut self, data: &EditorData) {
        if self.fit_pending
            && self.size.0 > 0.0
            && let Some(image) = self.image()
        {
            self.view = View::fit((image.width(), image.height()), self.size);
            self.fit_pending = false;
        }
        let image = self.image();
        data.set_selected(to_ui(self.selected));
        data.set_page(self.page.clone());
        data.set_name(
            self.entries
                .get(self.selected)
                .map(|entry| chapters::name_of(&entry.path))
                .unwrap_or_default()
                .into(),
        );
        data.set_loading(self.entries.get(self.selected).is_some_and(|entry| entry.loading));
        data.set_image_width(image.map_or(0, |i| to_ui(i.width())));
        data.set_image_height(image.map_or(0, |i| to_ui(i.height())));
        data.set_zoom(self.view.zoom);
        data.set_origin_x(self.view.x);
        data.set_origin_y(self.view.y);
        data.set_can_undo(image.is_some_and(EditableImage::can_undo));
        data.set_can_redo(image.is_some_and(EditableImage::can_redo));
        data.set_modified(image.is_some_and(EditableImage::modified));
        data.set_confirm_back(self.confirm_back);
        data.set_saving(self.saving);

        self.bind_crop(data);
        self.bind_pencil(data);
        self.bind_brush(data, image.is_some());
    }

    /// The crop tool, its selection and the rows being removed.
    fn bind_crop(&self, data: &EditorData) {
        data.set_crop_tool(self.crop_tool);
        let crop = self.crop.filter(|_| self.crop_tool);
        data.set_has_crop(crop.is_some());
        let area = crop.unwrap_or_default();
        data.set_crop_x(to_ui(area.x));
        data.set_crop_y(to_ui(area.y));
        data.set_crop_width(to_ui(area.width));
        data.set_crop_height(to_ui(area.height));
        let screen = self.view.to_screen(area);
        data.set_selection_x(screen.0);
        data.set_selection_y(screen.1);
        data.set_selection_width(screen.2);
        data.set_selection_height(screen.3);

        let rows = match self.interaction {
            Interaction::RemovingRows { anchor, edge } => Some((anchor.min(edge), anchor.max(edge))),
            _ => None,
        };
        data.set_removing(rows.is_some());
        let rows = rows.unwrap_or_default();
        data.set_removed_y(self.view.y + rows.0 as f32 * self.view.zoom);
        data.set_removed_height((rows.1 - rows.0) as f32 * self.view.zoom);
    }

    /// The pencil and the cursor.
    fn bind_pencil(&self, data: &EditorData) {
        data.set_pencil_size(to_ui(self.pencil.size));
        data.set_pencil_height(to_ui(self.pencil.height));
        data.set_rectangle(self.pencil.shape == BrushShape::Rectangle);
        let [red, green, blue] = self.pencil.color;
        data.set_color(slint::Color::from_rgb_u8(red, green, blue));
        data.set_color_hex(format!("#{red:02X}{green:02X}{blue:02X}").into());
        data.set_cursor(self.cursor());
    }

    /// The outline of the brush under the pointer, and the line to draw with shift.
    fn bind_brush(&self, data: &EditorData, has_image: bool) {
        // A stamp of even size is centred on a pixel corner, one of odd size on a pixel centre.
        let tip = self.tip();
        let center = |pixel: i32, size: u32| {
            let low = -((i64::from(size) - 1) / 2);
            pixel as f32 + low as f32 + (size as f32 - 1.0) / 2.0 + 0.5
        };
        let hover = self
            .pointer
            .filter(|_| !self.crop_tool && has_image && !matches!(self.interaction, Interaction::Panning { .. }))
            .map(|(x, y)| self.view.to_pixel(x, y));
        data.set_brush_visible(hover.is_some());
        let mut line = SharedString::default();
        if let Some(pixel) = hover {
            let place = |(x, y): (i32, i32)| {
                (
                    self.view.x + center(x, tip.width) * self.view.zoom,
                    self.view.y + center(y, tip.height) * self.view.zoom,
                )
            };
            let (x, y) = place(pixel);
            let width = (tip.width as f32 * self.view.zoom).max(4.0);
            let height = (tip.height as f32 * self.view.zoom).max(4.0);
            data.set_brush_x(x - width / 2.0);
            data.set_brush_y(y - height / 2.0);
            data.set_brush_width(width);
            data.set_brush_height(height);
            if let Some(last) = self.last_pixel.filter(|_| self.shift) {
                let from = place(last);
                line = format!("M {} {} L {x} {y}", from.0, from.1).into();
            }
        }
        data.set_line(line);
    }

    /// Writes the pencil to the settings when it changed.
    fn save_pencil(&self, upload: &Stored<UploadSettings>) {
        if upload.read(|settings| settings.pencil != self.pencil) {
            upload.change(|settings| settings.pencil = self.pencil.clone());
        }
    }

    fn unsaved(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.image.as_ref().is_some_and(EditableImage::modified))
    }

    /// False when the image could not be written.
    fn finish_save(&mut self, app: &Rc<App>, path: PathBuf, outcome: Result<u64, SaveError>) -> bool {
        match outcome {
            Ok(version) => {
                if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
                    if let Some(image) = self.entries[index].image.as_mut() {
                        image.saved(version);
                    }
                    self.mark(index);
                }
                self.saved.insert(path);
                true
            }
            Err(SaveError::Format) => {
                notices::show(app, "ImageSaveFormat");
                false
            }
            Err(SaveError::Write(error)) => {
                tracing::warn!(%error, "could not save an image");
                notices::show(app, "ImageSaveFailed");
                false
            }
        }
    }
}

/// Writes the image shown, or all the modified ones, off the UI thread; nothing while a save runs. With `leaving`, goes
/// back to the manual cleanup once nothing is left unsaved.
fn save(app: &Rc<App>, page: &Rc<UploadPage>, all: bool, leaving: bool) {
    let Some(folder) = hold(app, page) else { return };
    let mut pending = None;
    with(app, page, |editor| {
        if editor.saving {
            return;
        }
        let range = if all {
            0..editor.entries.len()
        } else {
            editor.selected..editor.selected + 1
        };
        let images = editor.entries.get(range).unwrap_or_default().iter();
        pending = Some(
            images
                .filter_map(|entry| entry.image.as_ref())
                .filter(|image| image.modified())
                .map(EditableImage::pending_save)
                .collect::<Vec<_>>(),
        );
        editor.saving = true;
    });
    let Some(pending) = pending else { return };
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let quality = page_quality(&app).await;
        let written = compute(move || {
            let _folder = folder;
            pending
                .into_iter()
                .map(|save| (save.path.clone(), save.write(quality)))
                .collect::<Vec<_>>()
        })
        .await;
        // Counted even when the editor was left meanwhile.
        for (path, _) in written.iter().filter(|(_, outcome)| outcome.is_ok()) {
            page.stats.edited(path);
        }
        let mut stay = false;
        with(&app, &page, |editor| {
            editor.saving = false;
            for (path, outcome) in written {
                stay |= !editor.finish_save(&app, path, outcome);
            }
            stay |= editor.unsaved();
        });
        let shown = matches!(current(&app), Some(shown) if Rc::ptr_eq(&shown, &page));
        if leaving && !stay && shown && page.tab() == UploadTab::ImageEditor {
            leave(&app, &page);
        }
    });
}

fn current(app: &Rc<App>) -> Option<Rc<UploadPage>> {
    match app.current_page() {
        Some(Page::Upload(page)) => Some(page),
        _ => None,
    }
}

/// Runs `change` on the editor of the page and shows the outcome.
fn with(app: &Rc<App>, page: &Rc<UploadPage>, change: impl FnOnce(&mut Editor)) {
    let mut editor = page.editor.borrow_mut();
    let Some(editor) = editor.as_mut() else { return };
    change(editor);
    editor.mark(editor.selected);
    if matches!(current(app), Some(shown) if Rc::ptr_eq(&shown, page)) {
        editor.bind(&app.window().global::<EditorData>());
    }
}

/// Binds the editor of the page to the window.
pub fn show(app: &Rc<App>, page: &Rc<UploadPage>) {
    let window = app.window();
    let data = window.global::<EditorData>();
    if let Some(editor) = page.editor.borrow().as_ref() {
        data.set_entries(ModelRc::from(editor.rows.clone()));
    }
    with(app, page, |_| {});
}

pub fn open(app: &Rc<App>, page: &Rc<UploadPage>, images: Vec<PathBuf>) {
    let rows: Vec<EditorEntry> = images
        .iter()
        .map(|path| EditorEntry {
            name: chapters::name_of(path).into(),
            folder: path.parent().map(chapters::name_of).unwrap_or_default().into(),
            ..Default::default()
        })
        .collect();
    let window = app.window();
    let data = window.global::<EditorData>();
    let size = (data.get_view_width(), data.get_view_height());
    page.editor.replace(Some(Editor {
        entries: images
            .iter()
            .map(|path| Entry {
                path: path.clone(),
                image: None,
                loading: false,
            })
            .collect(),
        rows: Rc::new(VecModel::from(rows)),
        page: slint::Image::default(),
        selected: 0,
        crop_tool: false,
        crop: None,
        view: View {
            zoom: 1.0,
            x: 0.0,
            y: 0.0,
        },
        size,
        fit_pending: true,
        interaction: Interaction::None,
        pointer: None,
        shift: false,
        last_pixel: None,
        pencil: app.local.upload.read(|settings| settings.pencil.clone()),
        saved: HashSet::new(),
        saving: false,
        confirm_back: false,
    }));
    for (index, path) in images.into_iter().enumerate() {
        let (app, page) = (app.clone(), page.clone());
        App::spawn(async move {
            // Formats that cannot be previewed get their thumbnail once opened.
            let Ok(pixels) = compute(move || manual::preview(&path, THUMBNAIL_WIDTH)).await else {
                return;
            };
            with(&app, &page, |editor| {
                if let Some(mut row) = editor.rows.row_data(index) {
                    row.thumbnail = slint::Image::from_rgba8(pixels);
                    editor.rows.set_row_data(index, row);
                }
            });
        });
    }
    page.set_tab(UploadTab::ImageEditor);
    crate::upload::show(app, page);
    select(app, page, 0);
}

/// Shows another image, applying the crop being made on the one left.
fn select(app: &Rc<App>, page: &Rc<UploadPage>, index: usize) {
    let mut to_load = None;
    with(app, page, |editor| {
        if index >= editor.entries.len() {
            return;
        }
        editor.commit_crop();
        editor.mark(editor.selected);
        editor.refresh_thumbnail(editor.selected);
        editor.selected = index;
        editor.interaction = Interaction::None;
        editor.last_pixel = None;
        editor.rebuild();
        let entry = &mut editor.entries[index];
        if entry.image.is_none() && !entry.loading {
            entry.loading = true;
            to_load = Some(entry.path.clone());
        }
    });
    let Some(path) = to_load else { return };
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let opened = path.clone();
        let loaded = compute(move || EditableImage::load(&opened)).await;
        let loaded = loaded
            .inspect_err(|error| {
                tracing::warn!(%error, "could not open an image");
                notices::show(&app, "ImageLoadFailed");
            })
            .ok();
        with(&app, &page, |editor| {
            // The editor may have been opened again on other images.
            let Some(entry) = editor.entries.get_mut(index).filter(|entry| entry.path == path) else {
                return;
            };
            entry.image = loaded;
            entry.loading = false;
            editor.refresh_thumbnail(index);
            if editor.selected == index {
                editor.rebuild();
            }
        });
    });
}

/// Moves to the image before or after.
fn step(app: &Rc<App>, page: &Rc<UploadPage>, forward: bool) {
    let next = page.editor.borrow().as_ref().and_then(|editor| {
        let next = if forward {
            editor.selected + 1
        } else {
            editor.selected.checked_sub(1)?
        };
        (next < editor.entries.len()).then_some(next)
    });
    if let Some(next) = next {
        select(app, page, next);
    }
}

fn leave(app: &Rc<App>, page: &Rc<UploadPage>) {
    page.editor.replace(None);
    page.set_tab(UploadTab::ManualCleanup);
    crate::upload::show(app, page);
    manual::images_edited(app, page);
}

/// What a shortcut of the manual cleanup does in the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// To the next image, or the previous one.
    Step(bool),
    SwitchTool,
}

/// The previous and next images are walked with the shortcuts that change chapter; the tool has a shortcut of its own.
fn action_of(app: &App, shortcut: &Shortcut) -> Option<Action> {
    let shortcuts = app.local.upload.read(|settings| settings.shortcuts.clone());
    if *shortcut == shortcuts.previous_chapter {
        Some(Action::Step(false))
    } else if *shortcut == shortcuts.next_chapter {
        Some(Action::Step(true))
    } else if *shortcut == shortcuts.switch_tool {
        Some(Action::SwitchTool)
    } else {
        None
    }
}

fn act(app: &Rc<App>, page: &Rc<UploadPage>, action: Action) {
    match action {
        Action::Step(forward) => step(app, page, forward),
        Action::SwitchTool => with(app, page, |editor| editor.select_tool(!editor.crop_tool)),
    }
}

fn button_of(button: i32) -> Option<Button> {
    match button {
        0 => Some(Button::Left),
        1 => Some(Button::Right),
        2 => Some(Button::Middle),
        _ => None,
    }
}

pub(crate) fn parse_color(hex: &str) -> Option<[u8; 3]> {
    let hex = hex.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?])
}

pub fn attach(app: &Rc<App>, data: EditorData) {
    attach_pointer(app, &data);
    attach_tools(app, &data);
    attach_keys(app, &data);
    attach_pages(app, &data);
}

/// Choosing, walking through, saving and leaving the images.
fn attach_pages(app: &Rc<App>, data: &EditorData) {
    data.on_select(bind!(app, |app, index| {
        let Some(page) = current(&app) else { return };
        let Some(index) = ui_index(index) else { return };
        select(&app, &page, index)
    }));
    data.on_previous(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        step(&app, &page, false)
    }));
    data.on_next(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        step(&app, &page, true)
    }));
    data.on_resized(bind!(app, |app, width, height| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| {
            editor.size = (width, height);
        })
    }));
    data.on_fit(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.fit_pending = true)
    }));
    data.on_save(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        save(&app, &page, false, false)
    }));
    data.on_save_all(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        save(&app, &page, true, false)
    }));
    data.on_back(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        if page.editor.borrow().as_ref().is_some_and(Editor::unsaved) {
            with(&app, &page, |editor| editor.confirm_back = true);
        } else {
            leave(&app, &page);
        }
    }));
    // 0 save, 1 discard, else stay.
    data.on_answer_back(bind!(app, |app, answer| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.confirm_back = false);
        match answer {
            0 => save(&app, &page, true, true),
            1 => leave(&app, &page),
            _ => {}
        }
    }));
}

/// The pointer on the image: buttons, moves, the wheel and the double click.
fn attach_pointer(app: &Rc<App>, data: &EditorData) {
    data.on_pressed(bind!(app, |app, x, y, button, shift, control| {
        let Some(page) = current(&app) else { return };
        if let Some(button) = button_of(button) {
            let action = (!matches!(button, Button::Left | Button::Middle))
                .then(|| action_of(&app, &Shortcut::Button(button)))
                .flatten();
            match action {
                Some(action) => act(&app, &page, action),
                None => with(&app, &page, |editor| editor.press(x, y, button, shift, control)),
            }
        }
    }));
    data.on_moved(bind!(app, |app, x, y, shift| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.moved(x, y, shift))
    }));
    data.on_released(bind!(app, |app, button| {
        let Some(page) = current(&app) else { return };
        if let Some(button) = button_of(button) {
            with(&app, &page, |editor| {
                editor.release(button);
                editor.save_pencil(&app.local.upload);
            });
        }
    }));
    data.on_exited(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.pointer = None)
    }));
    data.on_wheel(bind!(app, |app, x, y, dx, dy, shift, control| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.scrolled(x, y, (dx, dy), shift, control))
    }));
    data.on_double_clicked(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| {
            if let (true, Some((x, y)), Some(area)) = (editor.crop_tool, editor.pointer, editor.crop)
                && contains(area, editor.view.to_pixel(x, y))
            {
                editor.interaction = Interaction::None;
                editor.commit_crop();
            }
        })
    }));
}

/// The tools: pencil, crop, undo and redo.
fn attach_tools(app: &Rc<App>, data: &EditorData) {
    data.on_select_tool(bind!(app, |app, crop| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.select_tool(crop))
    }));
    data.on_set_rectangle(bind!(app, |app, rectangle| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| {
            editor.pencil.shape = if rectangle {
                BrushShape::Rectangle
            } else {
                BrushShape::Circle
            };
            editor.save_pencil(&app.local.upload);
        })
    }));
    data.on_set_pencil_size(bind!(app, |app, size, height| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| {
            editor.pencil.size = from_ui::<u32>(size.max(1)).min(MAX_PENCIL);
            editor.pencil.height = from_ui::<u32>(height.max(1)).min(MAX_PENCIL);
            editor.save_pencil(&app.local.upload);
        })
    }));
    data.on_set_color_hex(bind!(app, |app, hex| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| {
            if let Some(color) = parse_color(&hex) {
                editor.pencil.color = color;
                editor.save_pencil(&app.local.upload);
            }
        })
    }));
    data.on_set_crop(bind!(app, |app, x, y, width, height| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.set_crop(x, y, width, height))
    }));
    data.on_commit_crop(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, Editor::commit_crop)
    }));
    data.on_cancel_crop(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| editor.crop = None)
    }));
    data.on_undo(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| {
            editor.crop = None;
            if editor.image_mut().is_some_and(EditableImage::undo) {
                editor.rebuild();
            }
        })
    }));
    data.on_redo(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        with(&app, &page, |editor| {
            editor.crop = None;
            if editor.image_mut().is_some_and(EditableImage::redo) {
                editor.rebuild();
            }
        })
    }));
}

/// The keyboard shortcuts.
fn attach_keys(app: &Rc<App>, data: &EditorData) {
    data.on_key(bind!(app, |app, text, shift, control| {
        let Some(page) = current(&app) else { return false };
        if page.tab() != UploadTab::ImageEditor {
            return false;
        }
        let Some(key) = key_name(&text) else {
            let escape = text.chars().eq([char::from(slint::platform::Key::Escape)]);
            if escape {
                with(&app, &page, |editor| {
                    editor.crop = None;
                    editor.interaction = Interaction::None;
                });
            }
            return escape;
        };
        let data = app.window();
        let data = data.global::<EditorData>();
        match (control, key.as_str()) {
            (true, "Z") if shift => data.invoke_redo(),
            (true, "Z") => data.invoke_undo(),
            (true, "Y") => data.invoke_redo(),
            (true, "S") if shift => data.invoke_save_all(),
            (true, "S") => data.invoke_save(),
            (false, "Enter") if data.get_crop_tool() => with(&app, &page, Editor::commit_crop),
            (false, _) => match action_of(&app, &Shortcut::Key(key)) {
                Some(action) => act(&app, &page, action),
                None => return false,
            },
            _ => return false,
        }
        true
    }));
}

#[cfg(test)]
mod tests {
    use super::{Edges, View, from_corners, hit_edges, parse_color};
    use crate::editable::Area;

    #[test]
    fn the_image_is_fitted_and_zoomed_around_the_pointer() {
        let view = View::fit((100, 200), (296.0, 496.0));
        assert_eq!(
            view,
            View {
                zoom: 1.0,
                x: 98.0,
                y: 148.0
            }
        );
        let large = View::fit((400, 800), (296.0, 496.0));
        assert_eq!(
            large,
            View {
                zoom: 0.5,
                x: 48.0,
                y: 48.0
            }
        );
        let zoomed = view.zoomed(148.0, 248.0, 2.0);
        assert_eq!(zoomed.to_image(148.0, 248.0), view.to_image(148.0, 248.0));
        assert_eq!(view.to_edge(0.0, 1000.0, (100, 200)), (0, 200));
    }

    #[test]
    fn the_edges_of_the_crop_are_grabbed_from_near() {
        let view = View {
            zoom: 1.0,
            x: 0.0,
            y: 0.0,
        };
        let area = from_corners((50, 60), (10, 20));
        assert_eq!(
            area,
            Area {
                x: 10,
                y: 20,
                width: 40,
                height: 40
            }
        );
        let corner = Edges {
            left: true,
            top: true,
            ..Default::default()
        };
        assert_eq!(hit_edges(view, area, 12.0, 18.0), corner);
        assert!(!hit_edges(view, area, 30.0, 40.0).any());
    }

    #[test]
    fn colours_are_read_from_six_hex_digits() {
        assert_eq!(parse_color(" #ff8000 "), Some([255, 128, 0]));
        assert_eq!(parse_color("red"), None);
        assert_eq!(parse_color("#ééé"), None);
    }
}
