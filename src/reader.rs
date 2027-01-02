//! The reader, a long strip or one page at a time ([`ReadingMode`]). A chapter is laid out from its page sizes before any image loads, so nothing moves while
//! they arrive. Pages are fetched nearest to the current one first (on screen, then ahead, then behind), decoded at
//! the width they are shown at, and released once far from the screen. A chapter opens at the page it was left at,
//! and how far the reader got is saved once they moved, with the time spent reading ([`time::ReadingTime`]). The
//! horizontal paged modes can show two pages side by side ([`manax_library::reading::spreads`]). In the paged modes a page fits the screen, its
//! width or its height ([`PageFit`]) and can be zoomed; what overflows is panned.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::read::ReadCreateDto;
use manax_library::reading::ReadingMode;
use slint::{ComponentHandle, Model, ModelRc, TimerMode};

use crate::AppWindow;
use crate::app::{App, bind};
use crate::images::{DecodeError, Pixels, decode_to_width};
use crate::reader_settings::{self, PageFit};
use crate::runtime::{compute, page_permits};
use crate::session::Session;
use crate::store::Change;
use crate::ui_int::{chapter_to_ui, to_ui, ui_index};

mod state;
mod time;

use state::{Decoded, Progress, ReaderState, Turn};

/// Pages loaded ahead of and behind the ones on screen.
const LOAD_AHEAD: usize = 5;
const LOAD_BEHIND: usize = 2;
/// Decoded pages kept around the screen; farther ones are released.
const KEEP_AHEAD: usize = 10;
const KEEP_BEHIND: usize = 5;
/// Downloaded pages kept around the screen, so a width change or a step back only decodes again.
const BYTES_AHEAD: usize = 30;
const BYTES_BEHIND: usize = 15;
/// What a key press or a wheel notch zooms by.
const ZOOM_STEP: f32 = 1.25;
/// How long the reader stays still before the place is saved.
const SAVE_DELAY: Duration = Duration::from_millis(1500);

enum PageResult {
    Loaded(Pixels),
    Skipped,
    Failed(ApiError),
    Undecodable(DecodeError),
}

/// The reader of one serie's chapters; Previous and Next change the chapter in place.
pub struct ReaderPage {
    serie_id: i64,
    serie_title: String,
    /// By number.
    chapters: Rc<[ChapterDto]>,
    state: RefCell<ReaderState>,
}

impl ReaderPage {
    /// `chapters` are those of one serie. Follows the store as long as it lives.
    pub fn new(app: &Rc<App>, serie_title: String, chapters: Rc<[ChapterDto]>, index: usize) -> Rc<Self> {
        let page = Rc::new(Self {
            serie_id: chapters.get(index).map_or(0, |chapter| chapter.serie_id),
            serie_title,
            chapters,
            state: RefCell::new(ReaderState {
                chapter_index: index,
                ..ReaderState::default()
            }),
        });
        app.store().subscribe(&page, changed);
        page
    }
}

fn is_current(app: &App, page: &Rc<ReaderPage>) -> bool {
    app.current_reader().is_some_and(|current| Rc::ptr_eq(&current, page))
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.on_reader_viewport_changed(bind!(app, |app, offset, width, height| {
        if let Some(page) = app.current_reader() {
            update(&app, &page, |state| state.viewed(offset, width, height));
        }
    }));

    window.on_reader_back(bind!(app, |app| {
        app.go_back();
    }));

    window.on_reader_previous(bind!(app, |app| {
        if let Some(page) = app.current_reader() {
            previous_chapter(&app, &page, false);
        }
    }));

    window.on_reader_next(bind!(app, |app| {
        if let Some(page) = app.current_reader() {
            next_chapter(&app, &page);
        }
    }));

    window.on_reader_turn(bind!(app, |app, forward, scrolled| {
        if let Some(page) = app.current_reader() {
            turn(&app, &page, forward, scrolled);
        }
    }));

    // Not `bind!`: it answers whether there was room to pan.
    let weak = Rc::downgrade(app);
    window.on_reader_pan(move |x, y| {
        let Some(app) = weak.upgrade() else { return false };
        let Some(page) = app.current_reader() else {
            return false;
        };
        update(&app, &page, |state| state.pan_by(x, y))
    });

    window.on_reader_zoom(bind!(app, |app, steps, x, y| {
        if let Some(page) = app.current_reader() {
            update(&app, &page, |state| state.zoom_by(ZOOM_STEP.powf(steps), x, y));
        }
    }));

    window.on_reader_zoom_reset(bind!(app, |app| {
        if let Some(page) = app.current_reader() {
            update(&app, &page, ReaderState::reset_zoom);
        }
    }));

    // Index 0 follows the default, the fits come after it.
    window.on_reader_serie_fit_picked(bind!(app, |app, index| {
        let Some(page) = app.current_reader() else { return };
        let fit = ui_index(index - 1).and_then(|index| PageFit::ALL.get(index).copied());
        pick_mode(&app, &page, |settings, server| {
            settings.set_serie_fit(server, page.serie_id, fit)
        });
    }));

    window.on_reader_default_fit_picked(bind!(app, |app, index| {
        let Some(page) = app.current_reader() else { return };
        let Some(fit) = ui_index(index).and_then(|index| PageFit::ALL.get(index).copied()) else {
            return;
        };
        pick_mode(&app, &page, |settings, _| settings.default_fit = fit);
    }));

    // Index 0 follows the default, the modes come after it.
    window.on_reader_serie_mode_picked(bind!(app, |app, index| {
        let Some(page) = app.current_reader() else { return };
        let mode = ui_index(index - 1).and_then(|index| ReadingMode::ALL.get(index).copied());
        pick_mode(&app, &page, |settings, server| {
            settings.set_serie_mode(server, page.serie_id, mode)
        });
    }));

    window.on_reader_default_mode_picked(bind!(app, |app, index| {
        let Some(page) = app.current_reader() else { return };
        let Some(mode) = ui_index(index).and_then(|index| ReadingMode::ALL.get(index).copied()) else {
            return;
        };
        pick_mode(&app, &page, |settings, _| settings.default_mode = mode);
    }));

    // Follow the default, off, on.
    window.on_reader_serie_double_picked(bind!(app, |app, index| {
        let Some(page) = app.current_reader() else { return };
        let double = (index > 0).then_some(index == 2);
        pick_mode(&app, &page, |settings, server| {
            settings.set_serie_double(server, page.serie_id, double)
        });
    }));

    window.on_reader_default_double_picked(bind!(app, |app, index| {
        let Some(page) = app.current_reader() else { return };
        pick_mode(&app, &page, |settings, _| settings.default_double = index == 1);
    }));

    window.on_reader_shift_pairing(bind!(app, |app| {
        if let Some(page) = app.current_reader() {
            shift_pairing(&app, &page);
        }
    }));
}

fn previous_chapter(app: &Rc<App>, page: &Rc<ReaderPage>, at_end: bool) {
    let index = page.state.borrow().chapter_index;
    if index > 0 {
        save_progress(app, page, true);
        load_chapter(app, page, index - 1, at_end);
    }
}

fn next_chapter(app: &Rc<App>, page: &Rc<ReaderPage>) {
    let index = page.state.borrow().chapter_index + 1;
    if index >= page.chapters.len() {
        return;
    }
    {
        // Moving on from the last page finishes the chapter, even one too short to be scrolled. Not one only seen
        // by turning back into it.
        let mut state = page.state.borrow_mut();
        if state.last_shown() + 1 == state.slots.len() && !state.from_end {
            state.moved = true;
        }
    }
    save_progress(app, page, true);
    load_chapter(app, page, index, false);
}

/// Changes the state of the reader, then all that follows, whatever the change: the rows, the place and the position of
/// the view, the save of a page newly reached, and the pages to load. Every change goes through here, but for the
/// images, which the loading puts in their row itself.
fn update<T>(app: &Rc<App>, page: &Rc<ReaderPage>, change: impl FnOnce(&mut ReaderState) -> T) -> T {
    let (result, unsaved) = {
        let mut state = page.state.borrow_mut();
        let result = change(&mut state);
        state.push_rows();
        let placed = std::mem::take(&mut state.placed);
        if is_current(app, page) {
            present(app, &state, placed);
        }
        (result, state.is_unsaved())
    };
    if unsaved {
        save_later(app, page);
    }
    schedule(app, page);
    result
}

/// Turns a page of the paged modes, going on to the next or previous chapter at the ends. A page `scrolled` back into
/// shows its end.
fn turn(app: &Rc<App>, page: &Rc<ReaderPage>, forward: bool, scrolled: bool) {
    let turned = update(app, page, |state| {
        let turned = state.turn(forward);
        if turned == Turn::Page && scrolled && !forward {
            state.show_end();
        }
        turned
    });
    match turned {
        Turn::NextChapter => next_chapter(app, page),
        Turn::PreviousChapter => previous_chapter(app, page, true),
        Turn::Page | Turn::Nothing => {}
    }
}

/// Shifts the pairing of the pages, if they are paired.
fn shift_pairing(app: &Rc<App>, page: &Rc<ReaderPage>) {
    update(app, page, |state| {
        if state.loaded && state.double && state.mode.can_pair() {
            state.set_pairing(true, !state.shifted);
        }
    });
}

/// The mode, double page and fit chosen for the serie on the server signed in to.
fn chosen_layout(app: &App, serie_id: i64) -> (ReadingMode, bool, PageFit) {
    let server = app.api().map(|api| api.authority()).unwrap_or_default();
    app.local.reader.read(|settings| {
        (
            settings.mode_of(&server, serie_id),
            settings.double_of(&server, serie_id),
            settings.fit_of(&server, serie_id),
        )
    })
}

/// Saves a choice of mode and shows the chapter in it.
fn pick_mode(app: &Rc<App>, page: &Rc<ReaderPage>, pick: impl FnOnce(&mut reader_settings::ReaderSettings, &str)) {
    let Some(api) = app.api() else { return };
    app.local.reader.change(|settings| pick(settings, &api.authority()));
    show_modes(app, page.serie_id);
    update(app, page, |state| arrange(app, page, state));
}

/// Sets the pickers to what is saved.
fn show_modes(app: &App, serie_id: i64) {
    let Some(api) = app.api() else { return };
    let settings = app.local.reader.get();
    let serie = settings
        .serie_mode(&api.authority(), serie_id)
        .map_or(0, |mode| mode.index() + 1);
    let window = app.window();
    window.set_reader_serie_mode(to_ui(serie));
    window.set_reader_default_mode(to_ui(settings.default_mode.index()));
    let double = settings.serie_double(&api.authority(), serie_id);
    window.set_reader_serie_double(double.map_or(0, |double| 1 + i32::from(double)));
    window.set_reader_default_double(i32::from(settings.default_double));
    let fit = settings
        .serie_fit(&api.authority(), serie_id)
        .map_or(0, |fit| fit.index() + 1);
    window.set_reader_serie_fit(to_ui(fit));
    window.set_reader_default_fit(to_ui(settings.default_fit.index()));
}

/// Hands the layout and the position to the view, and the place when it was not the reader scrolling there.
fn present(app: &App, state: &ReaderState, placed: bool) {
    let window = app.window();
    let paged = state.mode.is_paged();
    window.set_reader_paged(paged);
    window.set_reader_right_to_left(state.mode == ReadingMode::PagedRightToLeft);
    window.set_reader_can_pair(state.mode.can_pair());
    let first = state.slots.get(state.current).map_or(state.current, |slot| slot.first);
    window.set_reader_page(to_ui(first));
    window.set_reader_last_page(to_ui(state.last_shown()));
    // The strip is hidden in the paged modes, where only the current page is drawn.
    window.set_reader_content_height(if paged { 0.0 } else { state.content_height });
    if placed && !paged {
        window.set_reader_viewport_y(-state.offset);
    }
    window.set_reader_status(state.status.as_str().into());
    window.set_reader_position(state.position_text().into());
}

/// Lays a chapter already open out in the mode now chosen, at the same page.
fn arrange(app: &App, page: &ReaderPage, state: &mut ReaderState) {
    let (chosen, double, fit) = chosen_layout(app, page.serie_id);
    let mode = chosen.resolve(&state.sizes);
    // The same layout: a resize meanwhile is left to `viewed`.
    if !state.loaded || (mode, double, fit) == (state.mode, state.double, state.fit) {
        return;
    }
    let window = app.window();
    // The strip leaves room for its scroll bar, so the width goes with the mode.
    window.set_reader_paged(mode.is_paged());
    state.width = window.get_reader_view_width();
    state.height = window.get_reader_view_height();
    let shifted = state.shifted;
    state.set_fit(fit);
    state.set_pairing(double, shifted);
    state.set_mode(mode);
}

/// The user did something: they are still reading.
pub fn input(app: &App) {
    if let Some(page) = app.current_reader() {
        page.state.borrow_mut().reading.input(Instant::now());
    }
}

/// Binds the page to the reader view at the place it was left, and resumes loading the pages around it.
pub fn opened(app: &Rc<App>, page: &Rc<ReaderPage>) {
    let window = app.window();
    window.set_reader_pages(ModelRc::from(page.state.borrow().model.clone()));
    show_modes(app, page.serie_id);
    show_chapter(app, page);
    let (loaded, index, from_end) = update(app, page, |state| {
        state.suspended = false;
        state.placed = true;
        if state.loaded {
            // The mode may have been changed and the window resized meanwhile.
            window.set_reader_paged(state.mode.is_paged());
            arrange(app, page, state);
            let (width, height) = (window.get_reader_view_width(), window.get_reader_view_height());
            state.viewed(state.offset, width, height);
            state.shown(Instant::now());
        }
        (state.loaded, state.chapter_index, state.from_end)
    });
    if !loaded {
        load_chapter(app, page, index, from_end);
    }
}

/// Saves the place, then suspends the reader: loading stops and the images are released; the layout stays.
pub fn closed(app: &Rc<App>, page: &Rc<ReaderPage>) {
    save_progress(app, page, true);
    let mut state = page.state.borrow_mut();
    state.reading.stop(Instant::now());
    state.suspended = true;
    state.release();
    state.push_rows();
}

/// Shows the title and chapter buttons of the page.
fn show_chapter(app: &Rc<App>, page: &Rc<ReaderPage>) {
    if !is_current(app, page) {
        return;
    }
    let window = app.window();
    let state = page.state.borrow();
    let index = state.chapter_index;
    let chapter = page.chapters.get(index);
    window.set_reader_serie_title(page.serie_title.as_str().into());
    window.set_reader_chapter_number(chapter.map_or(-1, |chapter| chapter_to_ui(chapter.number)));
    window.set_reader_chapter_title(
        chapter
            .and_then(|chapter| chapter.title.as_deref())
            .unwrap_or_default()
            .into(),
    );
    window.set_reader_has_previous(index > 0);
    window.set_reader_has_next(index + 1 < page.chapters.len());
}

/// Opens the chapter at `index` of the serie's chapters, at its last page if `at_end`.
fn load_chapter(app: &Rc<App>, page: &Rc<ReaderPage>, index: usize, at_end: bool) {
    let Some(session) = app.session() else { return };
    let Some(chapter_id) = page.chapters.get(index).map(|chapter| chapter.id) else {
        return;
    };

    let generation = update(app, page, |state| {
        let generation = state.reset();
        state.chapter_index = index;
        state.chapter_id = chapter_id;
        state.from_end = at_end;
        state.status = "Loading".into();
        generation
    });
    app.store().ensure_reads(app, page.serie_id);
    show_chapter(app, page);

    let app = app.clone();
    let weak = Rc::downgrade(page);
    App::spawn(async move {
        let Some(result) = session
            .ask(|api| async move { api.chapter_page_sizes(chapter_id).await })
            .await
        else {
            return;
        };
        let Some(page) = weak.upgrade() else { return };
        {
            let mut state = page.state.borrow_mut();
            if state.generation != generation {
                return;
            }
            match result {
                Ok(sizes) => {
                    state.sizes = sizes;
                    state.sized = true;
                }
                Err(error) => {
                    drop(state);
                    let key = session.failed(&error);
                    update(&app, &page, |state| state.status = key);
                    return;
                }
            }
        }
        show_pages(&app, &page);
    });
}

fn changed(app: &Rc<App>, page: &Rc<ReaderPage>, change: &Change) {
    match change {
        Change::ReadsLoaded(serie_id) | Change::ReadsFailed(serie_id, _) if *serie_id == page.serie_id => {
            show_pages(app, page)
        }
        Change::Resync => app.store().ensure_reads(app, page.serie_id),
        _ => {}
    }
}

/// Shows the chapter once both its page sizes and the reads, which tell where it starts, are there.
fn show_pages(app: &Rc<App>, page: &Rc<ReaderPage>) {
    if !app.store().reads_settled(page.serie_id) {
        return;
    }
    let chapter = {
        let state = page.state.borrow();
        if !state.sized || state.loaded {
            return;
        }
        let Some(chapter) = page.chapters.get(state.chapter_index) else {
            return;
        };
        chapter
    };
    let (chosen, double, fit) = chosen_layout(app, page.serie_id);
    let read = app.store().read(chapter.id).map(|read| read.page);
    let window = app.window();
    update(app, page, |state| {
        state.status = String::new();
        state.mode = chosen.resolve(&state.sizes);
        state.double = double;
        state.fit = fit;
        let current = is_current(app, page);
        if current {
            // The view's size goes with the mode.
            window.set_reader_paged(state.mode.is_paged());
        }
        state.width = window.get_reader_view_width();
        state.height = window.get_reader_view_height();
        state.open_at(read, chapter.number_of_pages);
        if current {
            state.shown(Instant::now());
        }
    });
}

/// Saves the place once the reader stays still.
fn save_later(app: &Rc<App>, page: &Rc<ReaderPage>) {
    let timer = page.state.borrow().save_timer.clone();
    let app = Rc::downgrade(app);
    let page = Rc::downgrade(page);
    timer.start(TimerMode::SingleShot, SAVE_DELAY, move || {
        if let (Some(app), Some(page)) = (app.upgrade(), page.upgrade()) {
            save_progress(&app, &page, false);
        }
    });
}

fn save_progress(app: &Rc<App>, page: &Rc<ReaderPage>, leaving: bool) {
    let (chapter_id, progress) = {
        let mut state = page.state.borrow_mut();
        state.save_timer.stop();
        let Some(chapter) = page.chapters.get(state.chapter_index) else {
            return;
        };
        let Some(progress) = state.take_progress(leaving, Instant::now()) else {
            return;
        };
        (chapter.id, progress)
    };
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        let report = |api: Arc<ManaxApi>| async move {
            match progress {
                Progress::Read { page, seconds } => {
                    let read = ReadCreateDto {
                        chapter_id,
                        page,
                        date: None,
                        seconds,
                        mark: false,
                    };
                    api.mark_as_read(&read).await
                }
                Progress::Unread => api.mark_as_unread(chapter_id).await,
            }
        };
        let Some(result) = session.ask(report).await else {
            return;
        };
        match result {
            Ok(()) => app.store().history_reported(&app),
            Err(error) => {
                session.failed_quietly(&error);
            }
        }
    });
}

/// Requests the pages around the screen that are not shown at their width yet, and releases the far ones.
fn schedule(app: &Rc<App>, page: &Rc<ReaderPage>) {
    let Some(session) = app.session() else { return };
    let scale = app.window().window().scale_factor();
    let mut state = page.state.borrow_mut();
    if state.suspended || state.slots.is_empty() {
        return;
    }
    let count = state.slots.len();
    let visible = state.visible();
    let keep = visible.start.saturating_sub(KEEP_BEHIND)..(visible.end + KEEP_AHEAD).min(count);
    *state.shared.keep.lock().unwrap() = keep.clone();

    let released: Vec<usize> = state.decoded.keys().copied().filter(|i| !keep.contains(i)).collect();
    for index in released {
        state.decoded.remove(&index);
        state.model.set_row_data(index, state.page_slot(index));
    }
    state
        .shared
        .bytes
        .lock()
        .unwrap()
        .retain(|&i, _| i + BYTES_BEHIND >= visible.start && i < visible.end + BYTES_AHEAD);

    let current = state.current;
    let mut order: Vec<usize> = visible.clone().collect();
    order.sort_by_key(|&i| i.abs_diff(current));
    order.extend(visible.end..(visible.end + LOAD_AHEAD).min(count));
    order.extend((visible.start.saturating_sub(LOAD_BEHIND)..visible.start).rev());

    for index in order {
        if state.in_flight.contains(&index) || state.failed.contains(&index) {
            continue;
        }
        let target = state.target_width(index, scale);
        if state.decoded.get(&index).is_some_and(|decoded| decoded.width == target) {
            continue;
        }
        state.in_flight.insert(index);
        request(app, page, &state, &session, index, target);
    }
}

fn request(app: &Rc<App>, page: &Rc<ReaderPage>, state: &ReaderState, session: &Session, index: usize, target: u32) {
    let shared = state.shared.clone();
    let generation = state.generation;
    let chapter_id = state.chapter_id;
    let (app, session) = (app.clone(), session.clone());
    let page = Rc::downgrade(page);
    App::spawn(async move {
        let call = |api: Arc<ManaxApi>| async move {
            let Ok(_permit) = page_permits().acquire_owned().await else {
                return PageResult::Skipped;
            };
            if !shared.wants(generation, index) {
                return PageResult::Skipped;
            }
            let cached = shared.bytes.lock().unwrap().get(&index).cloned();
            let bytes = match cached {
                Some(bytes) => bytes,
                // Pages counted in `u32` by the server, so the index fits.
                None => match api.chapter_page(chapter_id, index as u32).await {
                    Ok(bytes) => {
                        let bytes = Arc::new(bytes);
                        if shared.wants(generation, index) {
                            shared.bytes.lock().unwrap().insert(index, bytes.clone());
                        }
                        bytes
                    }
                    Err(error) => return PageResult::Failed(error),
                },
            };
            match compute(move || decode_to_width(&bytes, target)).await {
                Ok(pixels) => PageResult::Loaded(pixels),
                Err(error) => PageResult::Undecodable(error),
            }
        };
        let Some(result) = session.ask(call).await else { return };
        page_loaded(&app, &session, &page, generation, index, target, result);
    });
}

fn page_loaded(
    app: &Rc<App>,
    session: &Session,
    page: &Weak<ReaderPage>,
    generation: u64,
    index: usize,
    target: u32,
    result: PageResult,
) {
    let Some(page) = page.upgrade() else { return };
    {
        let mut state = page.state.borrow_mut();
        if state.generation != generation {
            return;
        }
        state.in_flight.remove(&index);
        match result {
            PageResult::Loaded(pixels) => {
                if state.shared.keep.lock().unwrap().contains(&index) {
                    state.decoded.insert(
                        index,
                        Decoded {
                            image: pixels.into_image(),
                            width: target,
                        },
                    );
                    state.model.set_row_data(index, state.page_slot(index));
                }
            }
            PageResult::Skipped => {}
            PageResult::Undecodable(error) => {
                tracing::warn!(
                    chapter = state.chapter_id,
                    page = index,
                    error = error.0,
                    "unreadable page"
                );
                state.failed.insert(index);
            }
            PageResult::Failed(error) => {
                state.failed.insert(index);
                drop(state);
                session.failed_quietly(&error);
                return;
            }
        }
    }
    schedule(app, &page);
}
