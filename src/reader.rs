//! The continuous reader. A chapter is laid out from its page sizes before any image loads, so nothing moves while
//! they arrive. Pages are fetched nearest to the current one first (on screen, then ahead, then behind), decoded at
//! the width they are shown at, and released once far from the screen.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use manax_library::api::ApiError;
use manax_library::dto::chapter::{ChapterDto, PageSizeDto};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::App;
use crate::images::{DecodeError, Pixels, decode_to_width};
use crate::runtime::{background, compute, page_permits};
use crate::{AppWindow, PageSlot};

/// Pages loaded ahead of and behind the ones on screen.
const LOAD_AHEAD: usize = 5;
const LOAD_BEHIND: usize = 2;
/// Decoded pages kept around the screen; farther ones are released.
const KEEP_AHEAD: usize = 10;
const KEEP_BEHIND: usize = 5;
/// Downloaded pages kept around the screen, so a width change or a step back only decodes again.
const BYTES_AHEAD: usize = 30;
const BYTES_BEHIND: usize = 15;
/// Height over width of a page whose size the server could not read.
const UNKNOWN_RATIO: f32 = 1.5;

#[derive(Clone, Copy, Default)]
struct Slot {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

struct Decoded {
    image: slint::Image,
    width: u32,
}

enum PageResult {
    Loaded(Pixels),
    Skipped,
    Failed(ApiError),
    Undecodable(DecodeError),
}

/// What the loading tasks read off the UI thread.
#[derive(Default)]
struct Shared {
    generation: AtomicU64,
    keep: Mutex<Range<usize>>,
    bytes: Mutex<HashMap<usize, Arc<Vec<u8>>>>,
}

impl Shared {
    fn wants(&self, generation: u64, index: usize) -> bool {
        self.generation.load(Ordering::Relaxed) == generation && self.keep.lock().unwrap().contains(&index)
    }
}

/// The reader of one serie's chapters; Previous and Next change the chapter in place, as in C#.
pub struct ReaderPage {
    serie_title: String,
    /// By number.
    chapters: Rc<[ChapterDto]>,
    state: RefCell<ReaderState>,
}

impl ReaderPage {
    pub fn new(serie_title: String, chapters: Rc<[ChapterDto]>, index: usize) -> Rc<Self> {
        Rc::new(Self {
            serie_title,
            chapters,
            state: RefCell::new(ReaderState {
                chapter_index: index,
                ..ReaderState::default()
            }),
        })
    }
}

struct ReaderState {
    generation: u64,
    /// The page sizes of the chapter arrived; until then, opening the page loads them.
    loaded: bool,
    /// Closed: nothing is loaded, and what was is released.
    suspended: bool,
    position: String,
    /// A key of `Texts` (loading, failed), shown instead of the position.
    status: String,
    chapter_index: usize,
    chapter_id: i64,
    sizes: Vec<PageSizeDto>,
    slots: Vec<Slot>,
    content_height: f32,
    offset: f32,
    width: f32,
    height: f32,
    current: usize,
    decoded: HashMap<usize, Decoded>,
    in_flight: HashSet<usize>,
    failed: HashSet<usize>,
    model: Rc<VecModel<PageSlot>>,
    shared: Arc<Shared>,
}

impl Default for ReaderState {
    fn default() -> Self {
        Self {
            generation: 0,
            loaded: false,
            suspended: false,
            position: String::new(),
            status: String::new(),
            chapter_index: 0,
            chapter_id: 0,
            sizes: Vec::new(),
            slots: Vec::new(),
            content_height: 0.0,
            offset: 0.0,
            width: 0.0,
            height: 0.0,
            current: 0,
            decoded: HashMap::new(),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            model: Rc::new(VecModel::default()),
            shared: Arc::default(),
        }
    }
}

impl ReaderState {
    /// Stops the loading tasks, which find out from the generation, and releases the images.
    fn release(&mut self) -> u64 {
        self.generation += 1;
        self.shared.generation.store(self.generation, Ordering::Relaxed);
        *self.shared.keep.lock().unwrap() = 0..0;
        self.shared.bytes.lock().unwrap().clear();
        self.decoded.clear();
        self.in_flight.clear();
        self.generation
    }

    /// Drops the open chapter.
    fn reset(&mut self) -> u64 {
        self.release();
        self.loaded = false;
        self.sizes.clear();
        self.slots.clear();
        self.content_height = 0.0;
        self.offset = 0.0;
        self.current = 0;
        self.failed.clear();
        self.model.set_vec(Vec::new());
        self.generation
    }

    /// Pages are shrunk to the width of the reader, never enlarged, and centered.
    fn layout(&mut self) {
        let mut y = 0.0;
        self.slots = self
            .sizes
            .iter()
            .map(|size| {
                let (width, height) = if size.width == 0 || size.height == 0 {
                    (self.width, self.width * UNKNOWN_RATIO)
                } else {
                    let width = (size.width as f32).min(self.width);
                    (width, size.height as f32 * width / size.width as f32)
                };
                let slot = Slot {
                    x: ((self.width - width) / 2.0).max(0.0),
                    y,
                    width,
                    height,
                };
                y += height;
                slot
            })
            .collect();
        self.content_height = y;
    }

    fn page_slot(&self, index: usize) -> PageSlot {
        let slot = self.slots[index];
        PageSlot {
            x: slot.x,
            y: slot.y,
            width: slot.width,
            height: slot.height,
            image: self.decoded.get(&index).map(|d| d.image.clone()).unwrap_or_default(),
        }
    }

    fn push_layout(&self) {
        if self.model.row_count() == self.slots.len() {
            for index in 0..self.slots.len() {
                self.model.set_row_data(index, self.page_slot(index));
            }
        } else {
            self.model.set_vec(
                (0..self.slots.len())
                    .map(|index| self.page_slot(index))
                    .collect::<Vec<_>>(),
            );
        }
    }

    fn page_at(&self, y: f32) -> usize {
        self.slots.partition_point(|slot| slot.y <= y).saturating_sub(1)
    }

    /// The page at the top of the screen; the last one once scrolled to the end.
    fn update_current(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        self.current = if self.offset + self.height >= self.content_height - 1.0 {
            self.slots.len() - 1
        } else {
            self.page_at(self.offset + 1.0)
        };
    }

    fn visible(&self) -> Range<usize> {
        let first = self.page_at(self.offset);
        let last = self.page_at(self.offset + self.height.max(1.0) - 1.0);
        first..(last + 1).min(self.slots.len())
    }

    fn target_width(&self, index: usize, scale: f32) -> u32 {
        let shown = (self.slots[index].width * scale).round().max(1.0) as u32;
        match self.sizes[index].width {
            0 => shown,
            width => shown.min(width),
        }
    }

    fn position_text(&self) -> String {
        if self.slots.is_empty() {
            String::new()
        } else {
            format!("{} / {}", self.current + 1, self.slots.len())
        }
    }
}

fn is_current(app: &App, page: &Rc<ReaderPage>) -> bool {
    app.current_reader().is_some_and(|current| Rc::ptr_eq(&current, page))
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let weak = Rc::downgrade(app);
    window.on_reader_viewport_changed(move |offset, width, height| {
        let Some(app) = weak.upgrade() else { return };
        if let Some(page) = app.current_reader() {
            viewport_changed(&app, &page, offset, width, height);
        }
    });

    let weak = Rc::downgrade(app);
    window.on_reader_back(move || {
        if let Some(app) = weak.upgrade() {
            app.go_back();
        }
    });

    let weak = Rc::downgrade(app);
    window.on_reader_previous(move || {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_reader() else { return };
        let index = page.state.borrow().chapter_index;
        if index > 0 {
            load_chapter(&app, &page, index - 1);
        }
    });

    let weak = Rc::downgrade(app);
    window.on_reader_next(move || {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_reader() else { return };
        let index = page.state.borrow().chapter_index + 1;
        if index < page.chapters.len() {
            load_chapter(&app, &page, index);
        }
    });
}

/// Binds the page to the reader view at the place it was left, and resumes loading the pages around it.
pub fn opened(app: &Rc<App>, page: &Rc<ReaderPage>) {
    let window = app.window();
    let (loaded, index) = {
        let mut state = page.state.borrow_mut();
        state.suspended = false;
        window.set_reader_pages(ModelRc::from(state.model.clone()));
        window.set_reader_content_height(state.content_height);
        window.set_reader_viewport_y(-state.offset);
        (state.loaded, state.chapter_index)
    };
    if loaded {
        show_chapter(app, page);
        schedule(app, page);
    } else {
        load_chapter(app, page, index);
    }
}

/// Suspends the reader: loading stops and the images are released; the layout and the place stay.
pub fn closed(_app: &Rc<App>, page: &Rc<ReaderPage>) {
    let mut state = page.state.borrow_mut();
    state.suspended = true;
    state.release();
    state.push_layout();
}

/// Shows the title, position and chapter buttons of the page.
fn show_chapter(app: &Rc<App>, page: &Rc<ReaderPage>) {
    if !is_current(app, page) {
        return;
    }
    let window = app.window();
    let state = page.state.borrow();
    let index = state.chapter_index;
    let chapter = page.chapters.get(index);
    window.set_reader_serie_title(page.serie_title.as_str().into());
    window.set_reader_chapter_number(chapter.map_or(-1, |chapter| chapter.number as i32));
    window.set_reader_chapter_title(
        chapter
            .and_then(|chapter| chapter.title.as_deref())
            .unwrap_or_default()
            .into(),
    );
    window.set_reader_status(state.status.as_str().into());
    window.set_reader_position(state.position.as_str().into());
    window.set_reader_has_previous(index > 0);
    window.set_reader_has_next(index + 1 < page.chapters.len());
}

fn set_position(app: &Rc<App>, page: &Rc<ReaderPage>, position: String) {
    if is_current(app, page) {
        app.window().set_reader_position(position.as_str().into());
    }
    page.state.borrow_mut().position = position;
}

fn set_status(app: &Rc<App>, page: &Rc<ReaderPage>, status: String) {
    if is_current(app, page) {
        app.window().set_reader_status(status.as_str().into());
    }
    page.state.borrow_mut().status = status;
}

/// Opens the chapter at `index` of the serie's chapters, from its top.
fn load_chapter(app: &Rc<App>, page: &Rc<ReaderPage>, index: usize) {
    let Some(api) = app.api() else { return };
    let Some(chapter_id) = page.chapters.get(index).map(|chapter| chapter.id) else {
        return;
    };

    let generation = {
        let mut state = page.state.borrow_mut();
        let generation = state.reset();
        state.chapter_index = index;
        state.chapter_id = chapter_id;
        state.position = String::new();
        state.status = "Loading".into();
        generation
    };
    show_chapter(app, page);
    if is_current(app, page) {
        let window = app.window();
        window.set_reader_content_height(0.0);
        window.set_reader_viewport_y(0.0);
    }

    let app = app.clone();
    let weak = Rc::downgrade(page);
    App::spawn(async move {
        let result = background(async move { api.chapter_page_sizes(chapter_id).await }).await;
        let Some(page) = weak.upgrade() else { return };
        let window = app.window();
        let current = is_current(&app, &page);
        let position = {
            let mut state = page.state.borrow_mut();
            if state.generation != generation {
                return;
            }
            match result {
                Ok(sizes) => {
                    if state.width <= 0.0 {
                        state.width = window.get_reader_fallback_width();
                    }
                    state.sizes = sizes;
                    state.loaded = true;
                    state.layout();
                    state.push_layout();
                    if current {
                        window.set_reader_content_height(state.content_height);
                    }
                    state.update_current();
                    state.position_text()
                }
                Err(error) => {
                    drop(state);
                    let key = app.failed(&error);
                    set_status(&app, &page, key);
                    return;
                }
            }
        };
        set_status(&app, &page, String::new());
        set_position(&app, &page, position);
        schedule(&app, &page);
    });
}

fn viewport_changed(app: &Rc<App>, page: &Rc<ReaderPage>, offset: f32, width: f32, height: f32) {
    let window = app.window();
    let position = {
        let mut state = page.state.borrow_mut();
        state.offset = offset;
        state.height = height;
        if (width - state.width).abs() >= 0.5 {
            state.width = width;
            if !state.slots.is_empty() {
                // Keeps the page on top where it was, as the heights above it change.
                let anchor = state.slots[state.current];
                let within = if anchor.height > 0.0 {
                    ((offset - anchor.y) / anchor.height).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let current = state.current;
                state.layout();
                state.push_layout();
                window.set_reader_content_height(state.content_height);
                let slot = state.slots[current];
                let offset = (slot.y + within * slot.height).min((state.content_height - height).max(0.0));
                state.offset = offset;
                window.set_reader_viewport_y(-offset);
            }
        }
        state.update_current();
        state.position_text()
    };
    if page.state.borrow().loaded {
        set_position(app, page, position);
    }
    schedule(app, page);
}

/// Requests the pages around the screen that are not shown at their width yet, and releases the far ones.
fn schedule(app: &Rc<App>, page: &Rc<ReaderPage>) {
    let Some(api) = app.api() else { return };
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
        request(app, page, &state, api.clone(), index, target);
    }
}

fn request(
    app: &Rc<App>,
    page: &Rc<ReaderPage>,
    state: &ReaderState,
    api: Arc<manax_library::api::ManaxApi>,
    index: usize,
    target: u32,
) {
    let shared = state.shared.clone();
    let generation = state.generation;
    let chapter_id = state.chapter_id;
    let app = app.clone();
    let page = Rc::downgrade(page);
    App::spawn(async move {
        let result = background(async move {
            let Ok(_permit) = page_permits().acquire_owned().await else {
                return PageResult::Skipped;
            };
            if !shared.wants(generation, index) {
                return PageResult::Skipped;
            }
            let cached = shared.bytes.lock().unwrap().get(&index).cloned();
            let bytes = match cached {
                Some(bytes) => bytes,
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
        })
        .await;
        page_loaded(&app, &page, generation, index, target, result);
    });
}

fn page_loaded(app: &Rc<App>, page: &Weak<ReaderPage>, generation: u64, index: usize, target: u32, result: PageResult) {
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
                app.failed(&error);
                return;
            }
        }
    }
    schedule(app, &page);
}
