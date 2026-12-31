//! The manual cleanup tab of the upload page: the chapters of the processing folder,
//! their images, what is done to them and the list of those to edit.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use manax_library::dto::feature::FeatureType;
use slint::{ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::app::{App, bind};
use crate::navigation::Page;
use crate::runtime::{compute, page_permits};
use crate::ui_int::{to_ui, ui_index};
use crate::upload::{UploadPage, page_quality};
use crate::upload_settings::{Button, Shortcut, UploadSettings, ZoomMode, key_name};
use crate::{
    CleanupChapter, CleanupImage, CleanupSerie, ManualData, UploadTab, chapters, cleanup, editor, notices, pictures,
    special, split, storage,
};

pub const MAX_COLUMNS: u32 = 20;
const SPACING: f32 = 8.0;
/// The images are not made narrower than this, unless the user zooms out.
const MIN_IMAGE_WIDTH: f32 = 100.0;
/// The file name under each image.
const NAME_HEIGHT: f32 = 20.0;
pub const PREVIEW_WIDTH: u32 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Merge,
    Delete,
    DeleteUpTo,
    Edit,
    NextChapter,
    PreviousChapter,
    MoveUp,
    MoveDown,
}

/// The actions on the image under the pointer come first.
fn command_of(settings: &UploadSettings, shortcut: &Shortcut, on_image: bool) -> Option<Command> {
    use Command::*;
    let commands = [
        Merge,
        Delete,
        DeleteUpTo,
        Edit,
        NextChapter,
        PreviousChapter,
        MoveUp,
        MoveDown,
    ];
    let order: [usize; 8] = [1, 2, 3, 0, 4, 5, 6, 7];
    let shortcuts = settings.shortcuts.all();
    order
        .into_iter()
        .filter(|&index| on_image || index > 3)
        .find(|&index| shortcuts[index] == shortcut)
        .map(|index| commands[index])
}

#[derive(Clone, PartialEq)]
struct Image {
    path: PathBuf,
    size: (u32, u32),
    /// When the file changed last and its length, to tell whether its preview still holds.
    stamp: Option<(SystemTime, u64)>,
}

/// A file as it was when its preview was decoded.
type PreviewKey = (PathBuf, (SystemTime, u64));

pub struct ManualState {
    series: RefCell<Vec<chapters::SerieFolder>>,
    serie_rows: Rc<VecModel<CleanupSerie>>,
    selected: RefCell<Option<PathBuf>>,
    images: RefCell<Vec<Image>>,
    rows: Rc<VecModel<CleanupImage>>,
    to_edit: RefCell<Vec<PathBuf>>,
    to_edit_rows: Rc<VecModel<SharedString>>,
    edits: Arc<Mutex<chapters::Edits>>,
    columns: Cell<u32>,
    zoomed_by_user: Cell<bool>,
    view: Cell<(f32, f32)>,
    scroll: Cell<f32>,
    hovered: Cell<Option<usize>>,
    /// Tells the previews of a chapter left from those of the one shown.
    generation: Cell<u64>,
    /// The previews of the chapter shown and of the ones before and after it, so going to those shows them at once.
    previews: RefCell<HashMap<PreviewKey, slint::Image>>,
    /// The images of the same chapters, by folder, as last listed.
    listings: RefCell<HashMap<PathBuf, Vec<Image>>>,
    /// A merge is running.
    busy: Cell<bool>,
    loaded: Cell<bool>,
}

impl ManualState {
    /// With the number of columns the settings ask for.
    pub fn new(zoom_columns: u32) -> Self {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let trash =
            storage::data_folder()
                .join("manual-trash")
                .join(format!("{}-{}", std::process::id(), since.as_nanos()));
        Self {
            series: RefCell::default(),
            serie_rows: Rc::default(),
            selected: RefCell::default(),
            images: RefCell::default(),
            rows: Rc::default(),
            to_edit: RefCell::default(),
            to_edit_rows: Rc::default(),
            edits: Arc::new(Mutex::new(chapters::Edits::new(trash))),
            columns: Cell::new(zoom_columns.clamp(1, MAX_COLUMNS)),
            zoomed_by_user: Cell::new(false),
            view: Cell::default(),
            scroll: Cell::new(0.0),
            hovered: Cell::new(None),
            generation: Cell::new(0),
            previews: RefCell::default(),
            listings: RefCell::default(),
            busy: Cell::new(false),
            loaded: Cell::new(false),
        }
    }

    /// Locked during a merge: not to be locked on the UI thread then.
    pub fn edits(&self) -> Arc<Mutex<chapters::Edits>> {
        self.edits.clone()
    }
}

fn current(app: &Rc<App>) -> Option<Rc<UploadPage>> {
    match app.current_page() {
        Some(Page::Upload(page)) => Some(page),
        _ => None,
    }
}

fn is_current(app: &App, page: &Rc<UploadPage>) -> bool {
    matches!(app.current_page(), Some(Page::Upload(current)) if Rc::ptr_eq(&current, page))
}

/// A small copy of an image of any format the auto cleanup reads.
pub fn preview(path: &Path, width: u32) -> Result<SharedPixelBuffer<Rgba8Pixel>, pictures::PictureError> {
    let image = pictures::decode(path)?;
    let image = cleanup::resize(image, width.min(PREVIEW_WIDTH))?.into_rgba8();
    Ok(SharedPixelBuffer::clone_from_slice(
        image.as_raw(),
        image.width(),
        image.height(),
    ))
}

/// Binds the tab to the window, reading the processing folder the first time.
pub fn show(app: &Rc<App>, page: &Rc<UploadPage>) {
    let state = &page.manual;
    let window = app.window();
    let data = window.global::<ManualData>();
    let settings = app.local.upload.get();
    data.set_series(ModelRc::from(state.serie_rows.clone()));
    data.set_images(ModelRc::from(state.rows.clone()));
    data.set_to_edit(ModelRc::from(state.to_edit_rows.clone()));
    data.set_scroll_step(settings.scroll_step as f32);
    data.set_show_merge(settings.show_merge_button);
    data.set_can_mark(app.store().feature(FeatureType::SpecialChapters));
    data.set_chapter(
        state
            .selected
            .borrow()
            .as_deref()
            .map(chapters::name_of)
            .unwrap_or_default()
            .into(),
    );
    data.set_scroll_y(state.scroll.get());
    if let Some(chapter) = state.selected.borrow().as_deref() {
        show_mark(app, page, chapter);
    }
    // The view only tells its size when it changes: another upload page may have had it last.
    if data.get_view_width() > 0.0 {
        state.view.set((data.get_view_width(), data.get_view_height()));
    }
    if !state.loaded.replace(true) {
        reload(app, page);
    } else {
        layout(app, page);
    }
}

fn chapter_row(chapter: &Path) -> CleanupChapter {
    let mark = special::read(chapter).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not read the mark of a special chapter");
        None
    });
    CleanupChapter {
        name: chapters::name_of(chapter).into(),
        special: special::is_marked(chapter),
        title: mark.map(|mark| mark.title).unwrap_or_default().into(),
    }
}

/// Shows whether the chapter is marked as special, in the list and above its images.
fn show_mark(app: &Rc<App>, page: &Rc<UploadPage>, chapter: &Path) {
    let state = &page.manual;
    let row = chapter_row(chapter);
    let place = state.series.borrow().iter().enumerate().find_map(|(serie, folder)| {
        let index = folder.chapters.iter().position(|c| c == chapter)?;
        Some((serie, index))
    });
    if let Some((serie, index)) = place
        && let Some(serie) = state.serie_rows.row_data(serie)
        && index < serie.chapters.row_count()
    {
        serie.chapters.set_row_data(index, row.clone());
    }
    if state.selected.borrow().as_deref() == Some(chapter) && is_current(app, page) {
        let window = app.window();
        let data = window.global::<ManualData>();
        data.set_special(row.special);
        data.set_special_title(row.title);
    }
}

/// Reads the processing folder again, keeping the chapter shown if it is still there.
fn reload(app: &Rc<App>, page: &Rc<UploadPage>) {
    let state = &page.manual;
    let processing = app.local.upload.read(|settings| settings.processing_folder.clone());
    if let Err(error) = special::forget_missing(&processing) {
        tracing::warn!(%error, "could not remove the marks of chapters gone");
    }
    let series = chapters::series(&processing).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not read the processing folder");
        notices::show(app, "CleanupFolderMissing");
        Vec::new()
    });
    state.serie_rows.set_vec(
        series
            .iter()
            .map(|serie| {
                let rows: Vec<CleanupChapter> = serie.chapters.iter().map(|chapter| chapter_row(chapter)).collect();
                CleanupSerie {
                    name: serie.name.as_str().into(),
                    chapters: ModelRc::new(VecModel::from(rows)),
                }
            })
            .collect::<Vec<_>>(),
    );
    let selected = state
        .selected
        .borrow()
        .clone()
        .filter(|selected| series.iter().any(|serie| serie.chapters.contains(selected)))
        .or_else(|| series.first().and_then(|serie| serie.chapters.first().cloned()));
    state.series.replace(series);
    state.to_edit.borrow_mut().retain(|image| image.is_file());
    show_to_edit(page);
    select(app, page, selected);
}

fn select(app: &Rc<App>, page: &Rc<UploadPage>, chapter: Option<PathBuf>) {
    let state = &page.manual;
    if *state.selected.borrow() != chapter {
        state.scroll.set(0.0);
    }
    state.selected.replace(chapter.clone());
    if is_current(app, page) {
        let data = app.window();
        let data = data.global::<ManualData>();
        data.set_special(false);
        data.set_special_title(SharedString::default());
        data.set_chapter(chapter.as_deref().map(chapters::name_of).unwrap_or_default().into());
        let (serie, index) = chapter
            .as_ref()
            .and_then(|chapter| {
                state.series.borrow().iter().enumerate().find_map(|(serie, folder)| {
                    let index = folder.chapters.iter().position(|c| c == chapter)?;
                    Some((to_ui(serie), to_ui(index)))
                })
            })
            .unwrap_or((-1, -1));
        data.set_serie_index(serie);
        data.set_chapter_index(index);
    }
    if let Some(chapter) = &chapter {
        show_mark(app, page, chapter);
    }
    load_images(app, page, true);
}

/// Lists the images of the chapter shown, their previews coming as they are decoded. Files that did not change keep
/// the preview they had. With `rescroll`, for a chapter just selected, what is known of it is shown at once, nothing
/// if it was never listed: listing can be slow, and the images of the chapter left must not stay under its name.
fn load_images(app: &Rc<App>, page: &Rc<UploadPage>, rescroll: bool) {
    let state = &page.manual;
    let generation = state.generation.get() + 1;
    state.generation.set(generation);
    state.hovered.set(None);
    let chapter = state.selected.borrow().clone();
    if rescroll {
        let known = chapter
            .as_deref()
            .map(|chapter| known(state, chapter))
            .unwrap_or_default();
        show_images(app, page, generation, known);
        apply_scroll(app, page);
    }
    let Some(chapter) = chapter else {
        return;
    };
    let neighbours: Vec<PathBuf> = [false, true]
        .into_iter()
        .filter_map(|forward| neighbour(&state.series.borrow(), &chapter, forward))
        .collect();
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let listed = compute({
            let chapter = chapter.clone();
            move || list(&chapter)
        })
        .await;
        let state = &page.manual;
        if state.generation.get() != generation {
            return;
        }
        let images = listed.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not list a chapter");
            Vec::new()
        });
        // Only the previews and the listings of this chapter and its neighbours are kept.
        let kept = |folder: &Path| std::iter::once(&chapter).chain(&neighbours).any(|kept| kept == folder);
        state
            .previews
            .borrow_mut()
            .retain(|(path, _), _| path.parent().is_some_and(kept));
        state.listings.borrow_mut().retain(|folder, _| kept(folder));
        state.listings.borrow_mut().insert(chapter, images.clone());
        // Nothing to show again when what was known still holds.
        if !rescroll || *state.images.borrow() != images {
            show_images(&app, &page, generation, images);
        }
        decode_neighbours(&page, generation, neighbours);
    });
}

/// The images of a chapter as last listed, none if it was not.
fn known(state: &ManualState, chapter: &Path) -> Vec<Image> {
    state.listings.borrow().get(chapter).cloned().unwrap_or_default()
}

/// Replaces the images shown and decodes the previews missing.
fn show_images(app: &Rc<App>, page: &Rc<UploadPage>, generation: u64, images: Vec<Image>) {
    let missing = replace_rows(&page.manual, images);
    layout(app, page);
    decode_rows(page, generation, missing);
}

/// Returns the rows without a preview.
fn replace_rows(state: &ManualState, images: Vec<Image>) -> Vec<Missing> {
    let mut missing = Vec::new();
    let rows: Vec<CleanupImage> = images
        .iter()
        .enumerate()
        .map(|(row, image)| {
            let source = cached(state, image);
            if source.is_none() {
                missing.push((row, image.path.clone(), image.stamp));
            }
            CleanupImage {
                name: chapters::name_of(&image.path).into(),
                source: source.unwrap_or_default(),
                ..Default::default()
            }
        })
        .collect();
    state.images.replace(images);
    state.rows.set_vec(rows);
    missing
}

/// A row without preview: its place, its file and the file's stamp.
type Missing = (usize, PathBuf, Option<(SystemTime, u64)>);

/// Decodes the previews of the rows without one, each into its row.
fn decode_rows(page: &Rc<UploadPage>, generation: u64, missing: Vec<Missing>) {
    for (row, path, stamp) in missing {
        let page = page.clone();
        App::spawn(async move {
            let Some(source) = decode(&page, generation, path, stamp).await else {
                return;
            };
            if let Some(mut shown) = page.manual.rows.row_data(row) {
                shown.source = source;
                page.manual.rows.set_row_data(row, shown);
            }
        });
    }
}

/// Then the neighbours, after the chapter shown since the permits are taken in turn.
fn decode_neighbours(page: &Rc<UploadPage>, generation: u64, neighbours: Vec<PathBuf>) {
    for neighbour in neighbours {
        let page = page.clone();
        App::spawn(async move {
            let listed = compute({
                let neighbour = neighbour.clone();
                move || list(&neighbour)
            })
            .await;
            let Ok(images) = listed else {
                return;
            };
            if page.manual.generation.get() != generation {
                return;
            }
            page.manual.listings.borrow_mut().insert(neighbour, images.clone());
            for image in images {
                if page.manual.generation.get() != generation {
                    return;
                }
                if cached(&page.manual, &image).is_some() {
                    continue;
                }
                let page = page.clone();
                App::spawn(async move {
                    decode(&page, generation, image.path, image.stamp).await;
                });
            }
        });
    }
}

fn apply_scroll(app: &Rc<App>, page: &Rc<UploadPage>) {
    if is_current(app, page) {
        app.window()
            .global::<ManualData>()
            .set_scroll_y(page.manual.scroll.get());
    }
}

/// The images of a chapter, with their sizes and stamps.
fn list(chapter: &Path) -> std::io::Result<Vec<Image>> {
    chapters::images(chapter).map(|images| {
        images
            .into_iter()
            .map(|path| {
                let size = pictures::dimensions(&path).unwrap_or((2, 3));
                let stamp = fs::metadata(&path)
                    .ok()
                    .and_then(|file| Some((file.modified().ok()?, file.len())));
                Image { path, size, stamp }
            })
            .collect()
    })
}

/// The preview of this image if it was decoded and the file has not changed since.
fn cached(state: &ManualState, image: &Image) -> Option<slint::Image> {
    let key = (image.path.clone(), image.stamp?);
    state.previews.borrow().get(&key).cloned()
}

/// Decodes a preview and keeps it, unless another chapter was selected meanwhile.
async fn decode(
    page: &Rc<UploadPage>,
    generation: u64,
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
) -> Option<slint::Image> {
    let _permit = page_permits().acquire_owned().await.ok()?;
    if page.manual.generation.get() != generation {
        return None;
    }
    let decoded = compute({
        let path = path.clone();
        move || preview(&path, PREVIEW_WIDTH)
    })
    .await;
    if page.manual.generation.get() != generation {
        return None;
    }
    let source = slint::Image::from_rgba8(decoded.ok()?);
    if let Some(stamp) = stamp {
        page.manual.previews.borrow_mut().insert((path, stamp), source.clone());
    }
    Some(source)
}

/// Where each image goes: a grid of equal columns, each row as high as its highest image, the others centered in it.
pub fn grid(sizes: &[(u32, u32)], columns: u32, width: f32) -> (Vec<(f32, f32, f32, f32)>, f32) {
    let columns = columns.max(1) as usize;
    let cell = ((width - SPACING * (columns - 1) as f32) / columns as f32).max(1.0);
    let mut places = Vec::with_capacity(sizes.len());
    let mut top = 0.0;
    for row in sizes.chunks(columns) {
        let height = |&(w, h): &(u32, u32)| cell * h as f32 / w.max(1) as f32 + NAME_HEIGHT;
        let tallest = row.iter().map(height).fold(0.0, f32::max);
        for (column, tall) in row.iter().map(height).enumerate() {
            let y = top + (tallest - tall) / 2.0;
            places.push((column as f32 * (cell + SPACING), y, cell, tall));
        }
        top += tallest + SPACING;
    }
    (places, (top - SPACING).max(0.0))
}

/// The number of columns asked for, or fewer in a narrow view, whose images would be too small to be read.
pub fn columns_within(width: f32, columns: u32) -> u32 {
    let most = ((width + SPACING) / (MIN_IMAGE_WIDTH + SPACING)).floor();
    columns.min(most as u32).clamp(1, MAX_COLUMNS)
}

/// How many images of about `image_width` fit side by side.
pub fn columns_for(width: f32, image_width: u32) -> u32 {
    let columns = ((width + SPACING) / (image_width as f32 + SPACING)).round();
    (columns as u32).clamp(1, MAX_COLUMNS)
}

/// The scroll position closest to `scroll` that leaves no blank under the last row.
pub fn within(scroll: f32, view: f32, content: f32) -> f32 {
    scroll.clamp((view - content).min(0.0), 0.0)
}

fn layout(app: &Rc<App>, page: &Rc<UploadPage>) {
    let state = &page.manual;
    let sizes: Vec<(u32, u32)> = state.images.borrow().iter().map(|image| image.size).collect();
    let (places, height) = grid(&sizes, state.columns.get(), state.view.get().0);
    for (row, (x, y, width, tall)) in places.into_iter().enumerate() {
        if let Some(mut shown) = state.rows.row_data(row) {
            (shown.x, shown.y, shown.width, shown.height) = (x, y, width, tall);
            state.rows.set_row_data(row, shown);
        }
    }
    if is_current(app, page) {
        app.window().global::<ManualData>().set_content_height(height);
    }
    // A shorter grid (zoomed out, images removed) could leave all of it above the view.
    let scroll = within(state.scroll.get(), state.view.get().1, height);
    if scroll != state.scroll.get() {
        state.scroll.set(scroll);
        apply_scroll(app, page);
    }
}

fn show_to_edit(page: &UploadPage) {
    page.manual.to_edit_rows.set_vec(
        page.manual
            .to_edit
            .borrow()
            .iter()
            .map(|path| path.display().to_string().into())
            .collect::<Vec<SharedString>>(),
    );
}

/// The chapter `step` away, going over to the next or previous serie.
fn neighbour(series: &[chapters::SerieFolder], chapter: &Path, forward: bool) -> Option<PathBuf> {
    let (serie, index) = series.iter().enumerate().find_map(|(serie, folder)| {
        let index = folder.chapters.iter().position(|c| c == chapter)?;
        Some((serie, index))
    })?;
    if forward {
        series[serie]
            .chapters
            .get(index + 1)
            .or_else(|| series[serie + 1..].iter().find_map(|folder| folder.chapters.first()))
    } else if index > 0 {
        series[serie].chapters.get(index - 1)
    } else {
        series[..serie].iter().rev().find_map(|folder| folder.chapters.last())
    }
    .cloned()
}

fn run(app: &Rc<App>, page: &Rc<UploadPage>, command: Command, image: Option<usize>) {
    let state = &page.manual;
    let Some(chapter) = state.selected.borrow().clone() else {
        return;
    };
    let paths: Vec<PathBuf> = state.images.borrow().iter().map(|i| i.path.clone()).collect();
    let path = image.and_then(|index| paths.get(index));
    match command {
        Command::NextChapter | Command::PreviousChapter => {
            let next = neighbour(&state.series.borrow(), &chapter, command == Command::NextChapter);
            if next.is_some() {
                select(app, page, next);
            }
        }
        Command::MoveUp | Command::MoveDown => {
            let content = app.window().global::<ManualData>().get_content_height();
            let end = (state.view.get().1 - content).min(0.0);
            state.scroll.set(if command == Command::MoveUp { 0.0 } else { end });
            app.window().global::<ManualData>().set_scroll_y(state.scroll.get());
        }
        Command::Edit => {
            if let Some(path) = path {
                let mut to_edit = state.to_edit.borrow_mut();
                if !to_edit.contains(path) {
                    to_edit.push(path.clone());
                }
                drop(to_edit);
                show_to_edit(page);
            }
        }
        // A merge changes the files in the background.
        _ if state.busy.get() => {}
        Command::Delete | Command::DeleteUpTo => {
            let Some(index) = image.filter(|&index| index < paths.len()) else {
                return;
            };
            let first = if command == Command::Delete { index } else { 0 };
            let removed = state
                .edits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .delete(&chapter, &paths[first..=index]);
            if let Err(error) = removed {
                tracing::warn!(%error, "could not remove images");
                notices::show(app, "FileActionFailed");
            }
            load_images(app, page, false);
        }
        Command::Merge => {
            let (Some(path), Some(next)) = (path.cloned(), image.and_then(|index| paths.get(index + 1)).cloned())
            else {
                return;
            };
            state.busy.set(true);
            let edits = state.edits.clone();
            let (app, page) = (app.clone(), page.clone());
            App::spawn(async move {
                let quality = page_quality(&app).await;
                let merged = compute(move || {
                    edits
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .merge(&chapter, &path, &next, quality)
                })
                .await;
                page.manual.busy.set(false);
                if let Err(error) = merged {
                    tracing::warn!(%error, "could not merge images");
                    notices::show(&app, "MergeFailed");
                }
                load_images(&app, &page, false);
            });
        }
    }
}

fn undo(app: &Rc<App>, page: &Rc<UploadPage>) {
    let state = &page.manual;
    let Some(chapter) = state.selected.borrow().clone() else {
        return;
    };
    if state.busy.get() {
        return;
    }
    let undone = state
        .edits
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .undo(&chapter);
    match undone {
        Ok(false) => return,
        Ok(true) => {}
        Err(error) => {
            tracing::warn!(%error, "could not undo");
            notices::show(app, "FileActionFailed");
        }
    }
    load_images(app, page, false);
}

/// The saved images have new previews, the ones of chapters not shown are read when selected.
pub fn images_edited(app: &Rc<App>, page: &Rc<UploadPage>) {
    load_images(app, page, false);
}

fn button_of(button: i32) -> Option<Button> {
    match button {
        0 => Some(Button::Left),
        1 => Some(Button::Right),
        2 => Some(Button::Middle),
        _ => None,
    }
}

pub fn attach(app: &Rc<App>, data: ManualData) {
    data.on_reload(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        reload(&app, &page)
    }));
    data.on_select(bind!(app, |app, serie, chapter| {
        let Some(page) = current(&app) else { return };
        let (Some(serie), Some(chapter)) = (ui_index(serie), ui_index(chapter)) else {
            return;
        };
        let selected = page
            .manual
            .series
            .borrow()
            .get(serie)
            .and_then(|serie| serie.chapters.get(chapter).cloned());
        if selected.is_some() {
            select(&app, &page, selected);
        }
    }));
    data.on_resized(bind!(app, |app, width, height| {
        let Some(page) = current(&app) else { return };
        let state = &page.manual;
        let widened = state.view.get().0 != width;
        state.view.set((width, height));
        if widened {
            let settings = app.local.upload.get();
            if !state.zoomed_by_user.get() {
                state.columns.set(match settings.zoom_mode {
                    ZoomMode::Width => columns_for(width, settings.zoom_image_width),
                    ZoomMode::Count => columns_within(width, settings.zoom_columns),
                });
            }
        }
        layout(&app, &page);
    }));
    data.on_zoom(bind!(app, |app, closer| {
        let Some(page) = current(&app) else { return };
        let state = &page.manual;
        state.zoomed_by_user.set(true);
        let columns = state.columns.get();
        let columns = if closer { columns.saturating_sub(1) } else { columns + 1 };
        state.columns.set(columns.clamp(1, MAX_COLUMNS));
        layout(&app, &page);
    }));
    data.on_scrolled(bind!(app, |app, y| {
        let Some(page) = current(&app) else { return };
        page.manual.scroll.set(y)
    }));
    data.on_hover(bind!(app, |app, index, inside| {
        let Some(page) = current(&app) else { return };
        let hovered = &page.manual.hovered;
        if inside {
            hovered.set(ui_index(index));
        } else if hovered.get() == ui_index(index) {
            hovered.set(None);
        }
    }));
    attach_actions(app, &data);
}

/// The mouse buttons, the merge and edit buttons and the keys of the manual cleanup.
fn attach_actions(app: &Rc<App>, data: &ManualData) {
    data.on_pressed(bind!(app, |app, index, button| {
        let Some(page) = current(&app) else { return };
        if let Some(button) = button_of(button) {
            let settings = app.local.upload.get();
            let image = ui_index(index);
            if let Some(command) = command_of(&settings, &Shortcut::Button(button), image.is_some()) {
                run(&app, &page, command, image);
            }
        }
    }));
    data.on_merge(bind!(app, |app, index| {
        let Some(page) = current(&app) else { return };
        let Some(index) = ui_index(index) else { return };
        run(&app, &page, Command::Merge, Some(index))
    }));
    data.on_mark_special(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        let Some(chapter) = page.manual.selected.borrow().clone() else {
            return;
        };
        // Offered after the chapter its name tells: 12 for "Chapter 12.5".
        let current = special::read(&chapter).ok().flatten().unwrap_or_else(|| special::Mark {
            title: String::new(),
            after: split::chapter_number(&chapters::name_of(&chapter)),
        });
        let marked = chapter.clone();
        special::mark(&app, chapter, current, move |app| show_mark(app, &page, &marked));
    }));
    data.on_unmark_special(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        let Some(chapter) = page.manual.selected.borrow().clone() else {
            return;
        };
        if let Err(error) = special::remove(&chapter) {
            tracing::warn!(%error, "could not remove the mark of a special chapter");
            notices::show(&app, "FileActionFailed");
        }
        show_mark(&app, &page, &chapter);
    }));
    data.on_remove_to_edit(bind!(app, |app, index| {
        let Some(page) = current(&app) else { return };
        let mut to_edit = page.manual.to_edit.borrow_mut();
        if let Some(index) = ui_index(index)
            && index < to_edit.len()
        {
            to_edit.remove(index);
        }
        drop(to_edit);
        show_to_edit(&page);
    }));
    data.on_clear_to_edit(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        page.manual.to_edit.borrow_mut().clear();
        show_to_edit(&page);
    }));
    data.on_edit_selected(bind!(app, |app| {
        let Some(page) = current(&app) else { return };
        let images: Vec<PathBuf> = page
            .manual
            .to_edit
            .borrow()
            .iter()
            .filter(|i| i.is_file())
            .cloned()
            .collect();
        if !images.is_empty() {
            editor::open(&app, &page, images);
        }
    }));

    data.on_key(bind!(app, |app, text, control| {
        let Some(page) = current(&app) else { return false };
        if page.tab() != UploadTab::ManualCleanup {
            return false;
        }
        let Some(key) = key_name(&text) else { return false };
        if control {
            let undoing = key == "Z";
            if undoing {
                undo(&app, &page);
            }
            return undoing;
        }
        let settings = app.local.upload.get();
        let image = page.manual.hovered.get();
        let command = command_of(&settings, &Shortcut::Key(key), image.is_some());
        if let Some(command) = command {
            run(&app, &page, command, image);
        }
        command.is_some()
    }));
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use slint::Model;

    use super::{
        Command, Image, ManualState, columns_for, columns_within, command_of, grid, known, neighbour, replace_rows,
        within,
    };
    use crate::chapters::SerieFolder;
    use crate::upload_settings::{Button, Shortcut, UploadSettings};

    #[test]
    fn the_grid_has_rows_as_high_as_their_highest_image() {
        let (places, height) = grid(&[(100, 200), (100, 100), (100, 100)], 2, 208.0);
        assert_eq!(places[1], (108.0, 50.0, 100.0, 120.0));
        assert_eq!(places[2], (0.0, 228.0, 100.0, 120.0));
        assert_eq!(height, 348.0);
        assert_eq!(columns_for(1000.0, 300), 3);
        assert_eq!(columns_for(10.0, 300), 1);
    }

    #[test]
    fn a_narrow_view_has_fewer_columns_than_asked() {
        assert_eq!(columns_within(1000.0, 4), 4);
        assert_eq!(columns_within(276.0, 4), 2);
        assert_eq!(columns_within(10.0, 4), 1);
    }

    #[test]
    fn the_scroll_stays_within_the_grid() {
        assert_eq!(within(-900.0, 200.0, 500.0), -300.0);
        assert_eq!(within(-100.0, 200.0, 500.0), -100.0);
        assert_eq!(within(-900.0, 200.0, 150.0), 0.0);
    }

    #[test]
    fn image_shortcuts_need_an_image_and_chapter_ones_do_not() {
        let settings = UploadSettings::default();
        let right = Shortcut::Button(Button::Right);
        assert_eq!(command_of(&settings, &right, true), Some(Command::Delete));
        assert_eq!(command_of(&settings, &right, false), None);
        let next = Shortcut::Key("Right".into());
        assert_eq!(command_of(&settings, &next, false), Some(Command::NextChapter));
    }

    #[test]
    fn a_chapter_not_listed_yet_does_not_keep_the_images_of_the_one_left() {
        let state = ManualState::new(1);
        let image = |path: &str| Image {
            path: path.into(),
            size: (2, 3),
            stamp: None,
        };
        let listings = [("a/1", image("a/1/first.png")), ("a/2", image("a/2/second.png"))];
        for (chapter, image) in listings {
            state.listings.borrow_mut().insert(chapter.into(), vec![image]);
        }
        let names = |chapter: &str| {
            replace_rows(&state, known(&state, Path::new(chapter)));
            assert_eq!(state.images.borrow().len(), state.rows.row_count());
            state.rows.iter().map(|row| row.name.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(names("a/1"), ["first.png"]);
        assert_eq!(names("a/2"), ["second.png"]);
        assert!(names("a/3").is_empty());
    }

    #[test]
    fn chapters_are_walked_across_series() {
        let serie = |name: &str, chapters: &[&str]| SerieFolder {
            name: name.into(),
            chapters: chapters.iter().map(PathBuf::from).collect(),
        };
        let series = [serie("a", &["a/1", "a/2"]), serie("empty", &[]), serie("b", &["b/1"])];
        let step = |from: &str, forward| neighbour(&series, Path::new(from), forward);
        assert_eq!(step("a/2", true), Some("b/1".into()));
        assert_eq!(step("b/1", false), Some("a/2".into()));
        assert_eq!(step("b/1", true), None);
        assert_eq!(step("a/1", false), None);
    }
}
