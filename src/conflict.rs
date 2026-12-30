//! The choice the auto upload asks for when the server refuses a chapter with `ChapterAlreadyExists`: the chapter it has
//! on the left, the new one on the right: one of them is kept, the new one is added to the end of the other, or it is
//! uploaded under another number. A chapter without a number in its name is shown alone, to be given one.

use std::cell::{Cell, RefCell};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use image::ImageReader;
use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::ChapterDto;
use slint::{ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use tokio::sync::oneshot;
use zip::ZipArchive;

use crate::app::{App, bind};
use crate::manual::{MAX_COLUMNS, PREVIEW_WIDTH, columns_for, grid, within};
use crate::navigation::Page;
use crate::runtime::{compute, page_permits};
use crate::session::Session;
use crate::ui_int::{chapter_to_ui, from_ui, to_ui};
use crate::upload::UploadPage;
use crate::upload_settings::ZoomMode;
use crate::{CleanupImage, ConflictChoice, ConflictData, cleanup, pictures};

/// What the user wants done with the new chapter.
#[derive(Clone, Copy, Debug)]
pub enum Answer {
    Choice(ConflictChoice),
    /// Uploaded under this number instead.
    Number(u32),
}

/// One of the two chapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Which {
    Current,
    New,
}

/// The pages of one of the two chapters.
#[derive(Default)]
struct Side {
    rows: Rc<VecModel<CleanupImage>>,
    sizes: RefCell<Vec<(u32, u32)>>,
    /// `Loading`, the key of an error, or empty once the pages are there.
    status: RefCell<String>,
}

#[derive(Default)]
pub struct ConflictState {
    /// The serie folder and the file.
    name: RefCell<String>,
    current: Side,
    new: Side,
    columns: Cell<u32>,
    zoomed_by_user: Cell<bool>,
    /// Waited for by the auto upload; dropped without an answer when the page is left.
    answer: RefCell<Option<oneshot::Sender<Answer>>>,
    /// Tells the pages of a conflict answered from those of the one shown.
    generation: Cell<u64>,
}

impl ConflictState {
    fn side(&self, which: Which) -> &Side {
        match which {
            Which::Current => &self.current,
            Which::New => &self.new,
        }
    }
}

struct PageFile {
    name: String,
    bytes: Vec<u8>,
    size: (u32, u32),
}

fn displayed(app: &Rc<App>) -> Option<Rc<UploadPage>> {
    match app.current_page() {
        Some(Page::Upload(page)) => Some(page),
        _ => None,
    }
}

fn is_displayed(app: &Rc<App>, page: &Rc<UploadPage>) -> bool {
    displayed(app).is_some_and(|shown| Rc::ptr_eq(&shown, page))
}

/// Shows both chapters, or the new one alone without a `number`, and waits for a choice; `None` when it is skipped or
/// the page is left first.
pub async fn ask(
    app: &Rc<App>,
    page: &Rc<UploadPage>,
    session: &Session,
    name: String,
    file: &Path,
    (serie_id, number): (i64, Option<u32>),
) -> Option<Answer> {
    let state = &page.conflict;
    let settings = app.local.upload.get();
    let generation = state.generation.get() + 1;
    state.generation.set(generation);
    state.name.replace(name);
    state.zoomed_by_user.set(false);
    state.columns.set(settings.zoom_columns.clamp(1, MAX_COLUMNS));
    for side in [&state.current, &state.new] {
        side.rows.set_vec(Vec::new());
        side.sizes.borrow_mut().clear();
        side.status.replace("Loading".to_owned());
    }
    let (sender, answer) = oneshot::channel();
    state.answer.replace(Some(sender));
    {
        let window = app.window();
        let data = window.global::<ConflictData>();
        data.set_taken_number(chapter_to_ui(number));
        data.set_number(number.map_or(0, to_ui));
        data.set_current_scroll_y(0.0);
        data.set_new_scroll_y(0.0);
        data.set_scroll_step(settings.scroll_step as f32);
    }
    show(app, page);
    if let Some(number) = number {
        load_current(app, page, session, generation, (serie_id, number));
    }
    load_new(app, page, generation, file.to_path_buf());

    let choice = answer.await.ok();
    // The pages still being decoded are dropped, the others freed.
    state.generation.set(generation + 1);
    state.answer.replace(None);
    for side in [&state.current, &state.new] {
        side.rows.set_vec(Vec::new());
        side.sizes.borrow_mut().clear();
    }
    show(app, page);
    choice
}

/// The page is left, or the chapter skipped: the one waiting for a choice stays in its folder.
pub fn cancel(page: &UploadPage) {
    page.conflict.answer.replace(None);
}

/// Writes the conflict to the window, or hides it without one.
pub fn show(app: &Rc<App>, page: &Rc<UploadPage>) {
    if !is_displayed(app, page) {
        return;
    }
    let state = &page.conflict;
    let window = app.window();
    let data = window.global::<ConflictData>();
    data.set_name(state.name.borrow().as_str().into());
    data.set_current_images(ModelRc::from(state.current.rows.clone()));
    data.set_new_images(ModelRc::from(state.new.rows.clone()));
    data.set_current_status(state.current.status.borrow().as_str().into());
    data.set_new_status(state.new.status.borrow().as_str().into());
    data.set_open(state.answer.borrow().is_some());
}

fn load_current(
    app: &Rc<App>,
    page: &Rc<UploadPage>,
    session: &Session,
    generation: u64,
    (serie_id, number): (i64, u32),
) {
    let (app, page, session) = (app.clone(), page.clone(), session.clone());
    App::spawn(async move {
        let answer = session.ask(move |api| download(api, serie_id, number)).await;
        let pages = match answer {
            Some(Ok(archive)) => compute(move || pages_of(&archive)).await,
            Some(Err(error)) => Err(session.failed(&error)),
            None => return,
        };
        loaded(&app, &page, generation, Which::Current, pages);
    });
}

/// The chapter of the serie with this number. Asked of the server, not of the store: the refusal may be more recent.
pub async fn existing(api: &ManaxApi, serie_id: i64, number: u32) -> Result<ChapterDto, ApiError> {
    let ids = api.serie_chapter_ids(serie_id).await?;
    let chapters = api.chapters(&ids).await?;
    chapters
        .into_iter()
        .find(|chapter| chapter.number == Some(number))
        .ok_or_else(|| ApiError::Decode(format!("chapter {number} is not listed")))
}

async fn download(api: Arc<ManaxApi>, serie_id: i64, number: u32) -> Result<Vec<u8>, ApiError> {
    let chapter = existing(&api, serie_id, number).await?;
    api.chapter_archive(chapter.id).await
}

fn load_new(app: &Rc<App>, page: &Rc<UploadPage>, generation: u64, file: PathBuf) {
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let pages = compute(move || {
            let archive = std::fs::read(file).map_err(|error| unreadable(&error))?;
            pages_of(&archive)
        })
        .await;
        loaded(&app, &page, generation, Which::New, pages);
    });
}

fn unreadable(error: &dyn std::error::Error) -> String {
    tracing::warn!(%error, "could not read a chapter to compare");
    ErrorCode::InvalidChapterData.name().to_owned()
}

/// The pages of a cbz, in the natural order of their names as on the server; fails with the key of the error.
fn pages_of(archive: &[u8]) -> Result<Vec<PageFile>, String> {
    let read = || -> zip::result::ZipResult<Vec<PageFile>> {
        let mut archive = ZipArchive::new(Cursor::new(archive))?;
        let mut pages = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name()?.into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            let size = size_of(&bytes);
            pages.push(PageFile { name, bytes, size });
        }
        pages.sort_by(|a, b| cleanup::natural_compare(a.name.as_ref(), b.name.as_ref()));
        Ok(pages)
    };
    read().map_err(|error| unreadable(&error))
}

/// From the header alone; the shape of a usual page when it does not tell, until the page is decoded.
fn size_of(bytes: &[u8]) -> (u32, u32) {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .unwrap_or((2, 3))
}

fn loaded(app: &Rc<App>, page: &Rc<UploadPage>, generation: u64, which: Which, pages: Result<Vec<PageFile>, String>) {
    let state = &page.conflict;
    if state.generation.get() != generation {
        return;
    }
    let side = state.side(which);
    let pages = match pages {
        Ok(pages) => {
            side.status.replace(String::new());
            pages
        }
        Err(key) => {
            side.status.replace(key);
            Vec::new()
        }
    };
    side.sizes.replace(pages.iter().map(|page| page.size).collect());
    side.rows.set_vec(
        pages
            .iter()
            .map(|page| CleanupImage {
                name: page.name.as_str().into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    );
    show(app, page);
    layout(app, page);
    for (row, file) in pages.into_iter().enumerate() {
        decode(app, page, generation, which, row, file.bytes);
    }
}

fn decode(app: &Rc<App>, page: &Rc<UploadPage>, generation: u64, which: Which, row: usize, bytes: Vec<u8>) {
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let Ok(_permit) = page_permits().acquire_owned().await else {
            return;
        };
        let state = &page.conflict;
        if state.generation.get() != generation {
            return;
        }
        let decoded = compute(move || preview(&bytes)).await;
        if state.generation.get() != generation {
            return;
        }
        let (size, pixels) = match decoded {
            Ok(decoded) => decoded,
            Err(error) => {
                tracing::warn!(%error, page = row, "unreadable page");
                return;
            }
        };
        let side = state.side(which);
        if let Some(mut shown) = side.rows.row_data(row) {
            shown.source = slint::Image::from_rgba8(pixels);
            side.rows.set_row_data(row, shown);
        }
        // The header had not told it, or not as the page is turned.
        let known = side.sizes.borrow().get(row).copied();
        if known.is_some_and(|known| known != size) {
            side.sizes.borrow_mut()[row] = size;
            layout(&app, &page);
        }
    });
}

type Preview = ((u32, u32), SharedPixelBuffer<Rgba8Pixel>);

/// The size of the page and a small copy of it.
fn preview(bytes: &[u8]) -> Result<Preview, pictures::PictureError> {
    let image = pictures::decode_bytes(bytes)?;
    let size = (image.width(), image.height());
    let image = cleanup::resize(image, size.0.min(PREVIEW_WIDTH))?.into_rgba8();
    let pixels = SharedPixelBuffer::clone_from_slice(image.as_raw(), image.width(), image.height());
    Ok((size, pixels))
}

/// Places the pages of both chapters, in as many columns.
fn layout(app: &Rc<App>, page: &Rc<UploadPage>) {
    if !is_displayed(app, page) {
        return;
    }
    let state = &page.conflict;
    let window = app.window();
    let data = window.global::<ConflictData>();
    let columns = state.columns.get();
    let height = data.get_view_height();
    let content = place(&state.current, columns, data.get_view_width());
    data.set_current_content_height(content);
    data.set_current_scroll_y(within(data.get_current_scroll_y(), height, content));
    let content = place(&state.new, columns, data.get_view_width());
    data.set_new_content_height(content);
    data.set_new_scroll_y(within(data.get_new_scroll_y(), height, content));
}

/// Returns the height of the whole grid.
fn place(side: &Side, columns: u32, width: f32) -> f32 {
    let (places, content) = grid(&side.sizes.borrow(), columns, width);
    for (row, (x, y, width, tall)) in places.into_iter().enumerate() {
        if let Some(mut shown) = side.rows.row_data(row) {
            (shown.x, shown.y, shown.width, shown.height) = (x, y, width, tall);
            side.rows.set_row_data(row, shown);
        }
    }
    content
}

fn reply(page: &UploadPage, answer: Answer) {
    if let Some(sender) = page.conflict.answer.take() {
        let _ = sender.send(answer);
    }
}

pub fn attach(app: &Rc<App>, data: ConflictData) {
    data.on_choose(bind!(app, |app, choice| {
        let Some(page) = displayed(&app) else { return };
        reply(&page, Answer::Choice(choice));
    }));
    data.on_renumber(bind!(app, |app, number| {
        let Some(page) = displayed(&app) else { return };
        reply(&page, Answer::Number(from_ui(number)));
    }));
    data.on_skip(bind!(app, |app| {
        let Some(page) = displayed(&app) else { return };
        cancel(&page);
    }));
    data.on_resized(bind!(app, |app| {
        let Some(page) = displayed(&app) else { return };
        let state = &page.conflict;
        let settings = app.local.upload.get();
        if !state.zoomed_by_user.get() && settings.zoom_mode == ZoomMode::Width {
            let width = app.window().global::<ConflictData>().get_view_width();
            state.columns.set(columns_for(width, settings.zoom_image_width));
        }
        layout(&app, &page);
    }));
    data.on_zoom(bind!(app, |app, closer| {
        let Some(page) = displayed(&app) else { return };
        let state = &page.conflict;
        state.zoomed_by_user.set(true);
        let columns = state.columns.get();
        let columns = if closer { columns.saturating_sub(1) } else { columns + 1 };
        state.columns.set(columns.clamp(1, MAX_COLUMNS));
        layout(&app, &page);
    }));
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::pages_of;
    use crate::archives::compress;
    use crate::storage::TestFolder;

    #[test]
    fn the_pages_of_a_cbz_are_in_natural_order() {
        let test = TestFolder::new();
        for page in ["10.png", "2.png", "1.png"] {
            fs::write(test.path().join(page), page).unwrap();
        }
        let pages = pages_of(&compress(test.path()).unwrap()).unwrap();
        let names: Vec<&str> = pages.iter().map(|page| page.name.as_str()).collect();
        assert_eq!(names, ["1.png", "2.png", "10.png"]);
        assert_eq!(pages[2].bytes, b"10.png");
        assert_eq!(pages[0].size, (2, 3));
    }

    #[test]
    fn a_broken_cbz_is_told() {
        assert_eq!(pages_of(b"no zip").err().as_deref(), Some("InvalidChapterData"));
    }
}
