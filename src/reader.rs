//! The reader, a long strip or one page at a time ([`ReadingMode`]). A chapter is laid out from its page sizes before any image loads, so nothing moves while
//! they arrive. Pages are fetched nearest to the current one first (on screen, then ahead, then behind), decoded at
//! the width they are shown at, and released once far from the screen. A chapter opens at the page it was left at,
//! and how far the reader got is saved once they moved, with the time spent reading ([`ReadingTime`]). The
//! horizontal paged modes can show two pages side by side ([`spreads`]). In the paged modes a page fits the screen, its
//! width or its height ([`PageFit`]) and can be zoomed; what overflows is panned.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::{ChapterDto, PageSizeDto};
use manax_library::dto::read::{ReadCreateDto, is_finished};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::app::{App, bind};
use crate::images::{DecodeError, Pixels, decode_to_width};
use crate::reader_settings::{self, PageFit, ReadingMode};
use crate::runtime::{compute, page_permits};
use crate::session::Session;
use crate::store::Change;
use crate::ui_int::{to_ui, ui_index};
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
/// Between two pages of the long strip with gaps.
const PAGE_GAP: f32 = 24.0;
const MAX_ZOOM: f32 = 5.0;
/// What a key press or a wheel notch zooms by.
const ZOOM_STEP: f32 = 1.25;
/// How long the reader stays still before the place is saved.
const SAVE_DELAY: Duration = Duration::from_millis(1500);
/// How long without input before the reader is no longer counted as reading.
const IDLE_AFTER: Duration = Duration::from_secs(30);

/// The time spent reading a chapter that was not reported yet.
#[derive(Default)]
struct ReadingTime {
    counted: Duration,
    /// While the chapter is shown: up to when the time is counted, and the last input.
    clock: Option<(Instant, Instant)>,
}

impl ReadingTime {
    /// The chapter is shown, which counts as an input.
    fn start(&mut self, now: Instant) {
        self.clock.get_or_insert((now, now));
    }

    fn input(&mut self, now: Instant) {
        self.settle(now);
        if let Some((_, input)) = &mut self.clock {
            *input = now;
        }
    }

    /// The chapter is no longer shown.
    fn stop(&mut self, now: Instant) {
        self.settle(now);
        self.clock = None;
    }

    fn settle(&mut self, now: Instant) {
        if let Some((since, input)) = &mut self.clock {
            self.counted += now.min(*input + IDLE_AFTER).saturating_duration_since(*since);
            *since = now;
        }
    }

    /// The whole seconds to report; the rest is kept for the next report.
    fn take(&mut self) -> u32 {
        let seconds = self.counted.as_secs();
        self.counted -= Duration::from_secs(seconds);
        u32::try_from(seconds).unwrap_or(u32::MAX)
    }
}

#[derive(Clone, Copy, Default)]
struct Slot {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    /// Paged: how far down its screen the page is, to be centered.
    inset: f32,
    /// The first and last pages of the screen this one is on: itself unless paired.
    first: usize,
    last: usize,
}

struct Decoded {
    image: slint::Image,
    width: u32,
}

/// The rows of the view that no longer show the state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Rows {
    #[default]
    None,
    /// Those of the pages on screen: a turn or a pan.
    Shown,
    All,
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

struct ReaderState {
    generation: u64,
    /// The page sizes of the chapter arrived.
    sized: bool,
    /// The chapter is laid out at its starting place; until then, opening the page loads it.
    loaded: bool,
    /// Only a reader who moved has a place worth keeping: opening and leaving a chapter writes nothing.
    moved: bool,
    /// The page the server has, as far as this reader knows.
    saved_page: Option<u32>,
    save_timer: Rc<Timer>,
    reading: ReadingTime,
    /// Closed: nothing is loaded, and what was is released.
    suspended: bool,
    /// What [`update`] has yet to hand to the view, noted by what changes it.
    behind: Rows,
    /// The place was set here, not by the reader scrolling: the view goes to it.
    placed: bool,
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
    /// Paged and paired: either page of the screen shown, so a change of pairing does not drift.
    current: usize,
    /// Two pages side by side, if the mode can.
    double: bool,
    /// The pairing is shifted by one. Kept from chapter to chapter, not saved.
    shifted: bool,
    fit: PageFit,
    /// Paged: on top of the fit, from 1. Kept while the reader is open, not saved.
    zoom: f32,
    /// Paged: how far right and down the screen shown is panned.
    pan: (f32, f32),
    /// How the chapter is laid out: never auto. In the paged modes each page has a screen of its own, one below
    /// the other, and `offset` is that of the screen shown.
    mode: ReadingMode,
    /// The chapter was entered by turning back from the one after it: it opens at its last page.
    from_end: bool,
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
            sized: false,
            loaded: false,
            moved: false,
            saved_page: None,
            save_timer: Rc::default(),
            reading: ReadingTime::default(),
            suspended: false,
            behind: Rows::None,
            placed: false,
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
            double: false,
            shifted: false,
            fit: PageFit::Screen,
            zoom: 1.0,
            pan: (0.0, 0.0),
            mode: ReadingMode::LongStrip,
            from_end: false,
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
        self.behind = Rows::All;
        self.generation
    }

    /// Drops the open chapter.
    fn reset(&mut self) -> u64 {
        self.release();
        self.save_timer.stop();
        self.sized = false;
        self.loaded = false;
        self.moved = false;
        self.saved_page = None;
        self.reading = ReadingTime::default();
        self.sizes.clear();
        self.slots.clear();
        self.content_height = 0.0;
        self.offset = 0.0;
        self.current = 0;
        self.pan = (0.0, 0.0);
        self.from_end = false;
        self.failed.clear();
        self.placed = true;
        self.generation
    }

    /// Pages are shrunk to the width of the reader, never enlarged, and centered. In the paged modes they are sized
    /// by the fit and the zoom. The two pages of a pair get the same height.
    fn layout(&mut self) {
        let paged = self.mode.is_paged();
        let gap = if self.mode == ReadingMode::LongStripGaps {
            PAGE_GAP
        } else {
            0.0
        };
        // Never zero, so each screen keeps an offset of its own.
        let screen = self.height.max(1.0);
        let groups = if self.double && self.mode.can_pair() {
            spreads(&self.sizes, self.shifted)
        } else {
            (0..self.sizes.len()).map(|page| page..page + 1).collect()
        };
        let mut slots = vec![Slot::default(); self.sizes.len()];
        let mut y = 0.0;
        for group in groups {
            let natural: Vec<(f32, f32)> = self.sizes[group.clone()]
                .iter()
                .map(|size| {
                    if size.width == 0 || size.height == 0 {
                        // Never zero, which the sizes are divided by.
                        let width = self.width.max(1.0);
                        (width, width * UNKNOWN_RATIO)
                    } else {
                        (size.width as f32, size.height as f32)
                    }
                })
                .collect();
            let mut height = natural.iter().map(|page| page.1).fold(f32::MAX, f32::min);
            let total: f32 = natural.iter().map(|(w, h)| w * height / h).sum();
            if paged {
                let scale = match self.fit {
                    PageFit::Screen => (self.width / total).min(screen / height).min(1.0),
                    PageFit::Width => self.width / total,
                    PageFit::Height => screen / height,
                };
                height *= scale * self.zoom;
            } else if total > self.width {
                height *= self.width / total;
            }
            let widths: Vec<f32> = natural.iter().map(|(w, h)| w * height / h).collect();
            let mut x = ((self.width - widths.iter().sum::<f32>()) / 2.0).max(0.0);
            let mut order: Vec<usize> = (0..widths.len()).collect();
            if self.mode == ReadingMode::PagedRightToLeft {
                order.reverse();
            }
            for index in order {
                slots[group.start + index] = Slot {
                    x,
                    y,
                    width: widths[index],
                    height,
                    inset: if paged { ((screen - height) / 2.0).max(0.0) } else { 0.0 },
                    first: group.start,
                    last: group.end - 1,
                };
                x += widths[index];
            }
            y += if paged { screen } else { height + gap };
        }
        self.slots = slots;
        self.behind = Rows::All;
        self.content_height = (y - gap).max(0.0);
    }

    /// How far down the current page the top of the long strip is, from 0 to 1.
    fn within_page(&self) -> f32 {
        match self.slots.get(self.current) {
            Some(slot) if !self.mode.is_paged() && slot.height > 0.0 => {
                ((self.offset - slot.y) / slot.height).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }

    /// Lays the chapter out again, keeping the current page where it was.
    fn relayout(&mut self, within: f32) {
        self.layout();
        let Some(slot) = self.slots.get(self.current) else {
            return;
        };
        self.offset = if self.mode.is_paged() {
            slot.y
        } else {
            (slot.y + within * slot.height).min((self.content_height - self.height).max(0.0))
        };
        self.placed = true;
        self.set_pan(self.pan);
    }

    /// Where the pages of the screen shown are before panning: left, top, width and height.
    fn screen_box(&self) -> (f32, f32, f32, f32) {
        let Some(slot) = self.slots.get(self.current) else {
            return (0.0, 0.0, 0.0, 0.0);
        };
        let pages = &self.slots[slot.first..=slot.last];
        let left = pages.iter().map(|page| page.x).fold(f32::MAX, f32::min);
        let width = pages.iter().map(|page| page.width).sum();
        (left, slot.inset, width, slot.height)
    }

    /// How far the screen shown can be panned: nowhere in the strip.
    fn max_pan(&self) -> (f32, f32) {
        if !self.mode.is_paged() {
            return (0.0, 0.0);
        }
        let (_, _, width, height) = self.screen_box();
        // Less than half a pixel is rounding.
        let over = |length: f32, room: f32| if length - room < 0.5 { 0.0 } else { length - room };
        (over(width, self.width), over(height, self.height.max(1.0)))
    }

    fn set_pan(&mut self, (x, y): (f32, f32)) {
        let max = self.max_pan();
        let pan = (x.clamp(0.0, max.0), y.clamp(0.0, max.1));
        if pan != self.pan {
            self.pan = pan;
            self.behind = self.behind.max(Rows::Shown);
        }
    }

    /// Pans by this much, if there is room to.
    fn pan_by(&mut self, x: f32, y: f32) -> bool {
        let before = self.pan;
        self.set_pan((before.0 + x, before.1 + y));
        self.pan != before
    }

    /// Pans to where reading the screen starts.
    fn show_start(&mut self) {
        let right = self.mode == ReadingMode::PagedRightToLeft;
        self.set_pan((if right { f32::MAX } else { 0.0 }, 0.0));
    }

    /// Pans to where reading the screen ends.
    fn show_end(&mut self) {
        let right = self.mode == ReadingMode::PagedRightToLeft;
        self.set_pan((if right { 0.0 } else { f32::MAX }, f32::MAX));
    }

    /// Zooms by `factor`, keeping what is at (`x`, `y`) of the view in place.
    fn zoom_by(&mut self, factor: f32, x: f32, y: f32) -> bool {
        let zoom = (self.zoom * factor).clamp(1.0, MAX_ZOOM);
        if !self.loaded || !self.mode.is_paged() || self.slots.is_empty() || zoom == self.zoom {
            return false;
        }
        let (left, top, width, height) = self.screen_box();
        let across = (x - left + self.pan.0) / width.max(1.0);
        let down = (y - top + self.pan.1) / height.max(1.0);
        self.zoom = zoom;
        self.layout();
        let (left, top, width, height) = self.screen_box();
        self.set_pan((left + across * width - x, top + down * height - y));
        true
    }

    fn reset_zoom(&mut self) -> bool {
        if !self.loaded || !self.mode.is_paged() || self.zoom == 1.0 {
            return false;
        }
        self.zoom = 1.0;
        self.layout();
        self.show_start();
        true
    }

    fn set_mode(&mut self, mode: ReadingMode) {
        if mode != self.mode {
            let within = self.within_page();
            self.mode = mode;
            self.relayout(within);
            self.show_start();
        }
    }

    fn set_pairing(&mut self, double: bool, shifted: bool) {
        if (double, shifted) != (self.double, self.shifted) {
            let within = self.within_page();
            self.double = double;
            self.shifted = shifted;
            self.relayout(within);
            self.show_start();
        }
    }

    fn set_fit(&mut self, fit: PageFit) {
        if fit != self.fit {
            let within = self.within_page();
            self.fit = fit;
            self.relayout(within);
            self.show_start();
        }
    }

    /// The furthest page on screen: `current`, or the second of its pair.
    fn last_shown(&self) -> usize {
        self.slots.get(self.current).map_or(self.current, |slot| slot.last)
    }

    /// Goes one screen on or back, if the chapter has one there.
    fn turn(&mut self, forward: bool) -> Turn {
        if !self.loaded || self.slots.is_empty() {
            return Turn::Nothing;
        }
        let shown = self.slots[self.current];
        let target = if forward {
            Some(shown.last + 1).filter(|&page| page < self.slots.len())
        } else {
            shown.first.checked_sub(1)
        };
        match target {
            Some(page) => {
                self.current = page;
                self.offset = self.slots[page].y;
                self.show_start();
                self.moved = true;
                // Last handed to the view with the pan of another screen.
                self.behind = self.behind.max(Rows::Shown);
                Turn::Page
            }
            None if forward => Turn::NextChapter,
            None => Turn::PreviousChapter,
        }
    }

    /// Lays the chapter out and goes to the page where the reader left it: `read` is the page of its read.
    fn open_at(&mut self, read: Option<u32>, number_of_pages: u32) {
        self.layout();
        self.loaded = true;
        self.placed = true;
        self.saved_page = read;
        if self.slots.is_empty() {
            return;
        }
        let last = self.slots.len() - 1;
        let start = if self.from_end {
            last
        } else {
            start_page(read, number_of_pages).min(last)
        };
        if self.mode.is_paged() {
            self.current = start;
            self.offset = self.slots[start].y;
            if self.from_end {
                self.show_end();
            } else {
                self.show_start();
            }
        } else {
            self.offset = self.slots[start].y.min((self.content_height - self.height).max(0.0));
            self.update_current();
        }
    }

    /// Whether a new viewport is the reader scrolling, rather than a navigation or a change of layout.
    fn scrolled_by_user(&self, offset: f32, width: f32, height: f32) -> bool {
        self.loaded
            && (width - self.width).abs() < 0.5
            && (height - self.height).abs() < 0.5
            && (offset - self.offset).abs() >= 0.5
    }

    /// The view was scrolled or resized; `offset` means nothing in the paged modes, which do not scroll.
    fn viewed(&mut self, offset: f32, width: f32, height: f32) {
        let resized_width = (width - self.width).abs() >= 0.5;
        if self.mode.is_paged() {
            if resized_width || (height - self.height).abs() >= 0.5 {
                self.width = width;
                self.height = height;
                self.relayout(0.0);
            }
            return;
        }
        if self.scrolled_by_user(offset, width, height) {
            self.moved = true;
        }
        self.offset = offset;
        self.height = height;
        if resized_width {
            // Keeps the page on top where it was, as the heights above it change.
            let within = self.within_page();
            self.width = width;
            self.relayout(within);
        }
        self.update_current();
    }

    /// Whether the reader got to a page that was not saved.
    fn is_unsaved(&self) -> bool {
        self.moved && !self.slots.is_empty() && self.saved_page != Some(self.last_shown() as u32)
    }

    /// The page and seconds to report now, if any. A finished chapter is reported too, for the history: the server
    /// keeps its read finished. While the chapter stays open only a new page is worth a report, on `leaving` it the
    /// time spent since the last one is too.
    fn take_progress(&mut self, leaving: bool, now: Instant) -> Option<(u32, u32)> {
        if !self.moved || self.slots.is_empty() {
            return None;
        }
        self.reading.settle(now);
        // A slot per page and pages counted in `u32` by the server, so the index fits.
        let page = self.last_shown() as u32;
        let timed = leaving && self.reading.counted.as_secs() > 0;
        if self.saved_page == Some(page) && !timed {
            return None;
        }
        self.saved_page = Some(page);
        Some((page, self.reading.take()))
    }

    fn page_slot(&self, index: usize) -> PageSlot {
        let slot = self.slots[index];
        PageSlot {
            x: slot.x - self.pan.0,
            y: if self.mode.is_paged() {
                slot.inset - self.pan.1
            } else {
                slot.y
            },
            width: slot.width,
            height: slot.height,
            image: self.decoded.get(&index).map(|d| d.image.clone()).unwrap_or_default(),
        }
    }

    /// Hands the view the rows it is behind on.
    fn push_rows(&mut self) {
        let rows = match std::mem::take(&mut self.behind) {
            Rows::None => return,
            Rows::Shown => self.visible(),
            Rows::All if self.model.row_count() == self.slots.len() => 0..self.slots.len(),
            Rows::All => {
                let slots: Vec<PageSlot> = (0..self.slots.len()).map(|index| self.page_slot(index)).collect();
                self.model.set_vec(slots);
                return;
            }
        };
        for index in rows {
            self.model.set_row_data(index, self.page_slot(index));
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
        if self.mode.is_paged()
            && let Some(slot) = self.slots.get(self.current)
        {
            return slot.first..slot.last + 1;
        }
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

    /// The pages shown out of how many; empty until the chapter is laid out.
    fn position_text(&self) -> String {
        let Some(slot) = self.slots.get(self.current) else {
            return String::new();
        };
        let count = self.slots.len();
        if slot.first == slot.last {
            format!("{} / {count}", self.current + 1)
        } else {
            format!("{}-{} / {count}", slot.first + 1, slot.last + 1)
        }
    }
}

/// What turning a page came to.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    Page,
    NextChapter,
    PreviousChapter,
    Nothing,
}

/// The pages shown together when paired: the first alone, then two by two, a wide page always alone and the pairing
/// starting over after it. `shifted` moves it by one, after each wide page too.
fn spreads(sizes: &[PageSizeDto], shifted: bool) -> Vec<Range<usize>> {
    let wide = |page: usize| sizes[page].width > sizes[page].height;
    let mut spreads = Vec::new();
    let mut page = 0;
    let mut alone = !shifted;
    while page < sizes.len() {
        let pair = !alone && !wide(page) && page + 1 < sizes.len() && !wide(page + 1);
        let end = page + if pair { 2 } else { 1 };
        spreads.push(page..end);
        alone = wide(page) && shifted;
        page = end;
    }
    spreads
}

/// Where a chapter opens: an unread or finished one starts over.
fn start_page(read: Option<u32>, number_of_pages: u32) -> usize {
    match read {
        Some(page) if !is_finished(page, number_of_pages) => page as usize,
        _ => 0,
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
            state.reading.start(Instant::now());
            // The mode may have been changed and the window resized meanwhile.
            window.set_reader_paged(state.mode.is_paged());
            arrange(app, page, state);
            let (width, height) = (window.get_reader_view_width(), window.get_reader_view_height());
            state.viewed(state.offset, width, height);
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
    window.set_reader_chapter_number(chapter.map_or(-1, |chapter| to_ui(chapter.number)));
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
            state.reading.start(Instant::now());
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
    let read = {
        let mut state = page.state.borrow_mut();
        state.save_timer.stop();
        let Some(chapter) = page.chapters.get(state.chapter_index) else {
            return;
        };
        let Some((reached, seconds)) = state.take_progress(leaving, Instant::now()) else {
            return;
        };
        ReadCreateDto {
            chapter_id: chapter.id,
            page: reached,
            date: None,
            seconds,
            mark: false,
        }
    };
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|api| async move { api.mark_as_read(&read).await }).await else {
            return;
        };
        match result {
            Ok(()) => app.store().history_reported(&app),
            Err(error) => {
                session.failed(&error);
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
                session.failed(&error);
                return;
            }
        }
    }
    schedule(app, &page);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ten pages of the reader's width, 1000 high, on a screen of 800.
    fn opened(read: Option<u32>) -> ReaderState {
        let mut state = ReaderState {
            width: 500.0,
            height: 800.0,
            sizes: serde_json::from_value(serde_json::json!(vec![
                serde_json::json!({"width": 500, "height": 1000});
                10
            ]))
            .unwrap(),
            ..ReaderState::default()
        };
        state.open_at(read, 10);
        state
    }

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn scroll(state: &mut ReaderState, offset: f32) {
        state.viewed(offset, state.width, state.height);
    }

    #[test]
    fn a_change_of_mode_keeps_the_place() {
        use ReadingMode::{LongStrip, LongStripGaps, PagedRightToLeft};
        let mut state = opened(Some(3));
        scroll(&mut state, 3500.0);
        state.set_mode(LongStripGaps);
        // Halfway down the fourth page still, three gaps further.
        assert_eq!((state.current, state.offset), (3, 3500.0 + 3.0 * PAGE_GAP));
        state.set_mode(PagedRightToLeft);
        assert_eq!((state.current, state.offset), (3, 3.0 * 800.0));
        assert_eq!(state.visible(), 3..4);
        state.set_mode(LongStrip);
        assert_eq!((state.current, state.offset), (3, 3000.0));
    }

    #[test]
    fn a_page_fits_the_width_or_the_height() {
        let mut state = opened(None);
        state.set_mode(ReadingMode::PagedLeftToRight);
        // Enlarged or not, the width is filled and the rest is panned.
        state.width = 1000.0;
        state.relayout(0.0);
        state.set_fit(PageFit::Width);
        assert_eq!((state.page_slot(0).width, state.page_slot(0).height), (1000.0, 2000.0));
        assert_eq!(state.max_pan(), (0.0, 1200.0));
        state.set_fit(PageFit::Height);
        assert_eq!((state.page_slot(0).width, state.max_pan()), (400.0, (0.0, 0.0)));
    }

    #[test]
    fn a_zoomed_page_is_panned_and_is_not_progress() {
        let mut state = opened(None);
        state.set_mode(ReadingMode::PagedRightToLeft);
        // The 400×800 page, twice as large, keeps the middle of the screen where it was.
        assert!(state.zoom_by(2.0, 250.0, 400.0));
        assert_eq!((state.max_pan(), state.pan), ((300.0, 800.0), (150.0, 400.0)));
        assert!(state.pan_by(1000.0, -1000.0));
        assert_eq!(state.pan, (300.0, 0.0));
        assert!(!state.pan_by(1.0, -1.0));
        assert!(!state.moved);
        assert_eq!(state.take_progress(true, Instant::now()), None);
        // The next page starts at its top right corner.
        assert!(state.pan_by(-100.0, 100.0));
        state.turn(true);
        assert_eq!(state.pan, (300.0, 0.0));
        state.show_end();
        assert_eq!(state.pan, (0.0, 800.0));
        assert!(state.reset_zoom());
        assert_eq!((state.zoom, state.pan), (1.0, (0.0, 0.0)));
        // Never smaller than the fit.
        assert!(!state.zoom_by(0.5, 0.0, 0.0));
        // Decoded at the width shown, never above the image's own.
        state.zoom_by(MAX_ZOOM, 0.0, 0.0);
        assert_eq!(state.target_width(1, 1.0), 500);
    }

    #[test]
    fn a_paged_page_fits_the_screen() {
        let mut state = opened(None);
        state.set_mode(ReadingMode::PagedLeftToRight);
        let slot = state.page_slot(1);
        assert_eq!((slot.x, slot.y, slot.width, slot.height), (50.0, 0.0, 400.0, 800.0));
        // A short one is centered.
        state.height = 1200.0;
        state.relayout(0.0);
        assert_eq!(state.page_slot(1).y, 100.0);
    }

    #[test]
    fn pages_turn_up_to_the_ends_of_the_chapter() {
        let mut state = opened(Some(8));
        state.set_mode(ReadingMode::PagedLeftToRight);
        assert_eq!(state.turn(true), Turn::Page);
        assert_eq!(state.take_progress(false, Instant::now()), Some((9, 0)));
        assert_eq!(state.turn(true), Turn::NextChapter);
        assert_eq!(state.turn(false), Turn::Page);
        assert_eq!(state.current, 8);
        state.current = 0;
        assert_eq!(state.turn(false), Turn::PreviousChapter);
    }

    #[test]
    fn a_chapter_turned_back_into_opens_at_its_last_page() {
        for mode in [ReadingMode::PagedRightToLeft, ReadingMode::LongStrip] {
            let mut state = opened(None);
            state.from_end = true;
            state.mode = mode;
            state.open_at(Some(3), 10);
            assert_eq!(state.current, 9);
            assert_eq!(state.take_progress(true, Instant::now()), None);
        }
    }

    fn sizes(widths: &[u32]) -> Vec<PageSizeDto> {
        widths
            .iter()
            .map(|width| serde_json::from_value(serde_json::json!({"width": width, "height": 1000})).unwrap())
            .collect()
    }

    /// Six narrow pages on a screen of 1000 by 800, paired.
    fn paired(mode: ReadingMode, read: Option<u32>) -> ReaderState {
        let mut state = ReaderState {
            width: 1000.0,
            height: 800.0,
            sizes: sizes(&[500; 6]),
            mode,
            double: true,
            ..ReaderState::default()
        };
        state.open_at(read, 6);
        state
    }

    #[test]
    fn pages_pair_after_the_first_one() {
        let narrow = sizes(&[500; 6]);
        assert_eq!(spreads(&narrow, false), [0..1, 1..3, 3..5, 5..6]);
        assert_eq!(spreads(&narrow, true), [0..2, 2..4, 4..6]);
        assert!(spreads(&[], false).is_empty());
    }

    #[test]
    fn a_wide_page_is_alone() {
        // The third and sixth are wide.
        let pages = sizes(&[500, 500, 1500, 500, 500, 1500, 500]);
        assert_eq!(spreads(&pages, false), [0..1, 1..2, 2..3, 3..5, 5..6, 6..7]);
        // The shift holds after a wide page too.
        assert_eq!(spreads(&pages, true), [0..2, 2..3, 3..4, 4..5, 5..6, 6..7]);
        // An unknown size is not wide.
        assert_eq!(spreads(&sizes(&[500, 0, 0]), false), [0..1, 1..3]);
    }

    #[test]
    fn a_pair_shares_the_screen_from_the_side_it_is_read() {
        let state = paired(ReadingMode::PagedLeftToRight, Some(1));
        let (first, second) = (state.page_slot(1), state.page_slot(2));
        assert_eq!((first.x, first.width, first.height), (100.0, 400.0, 800.0));
        assert_eq!((second.x, second.y), (500.0, first.y));
        let state = paired(ReadingMode::PagedRightToLeft, Some(1));
        assert_eq!((state.page_slot(1).x, state.page_slot(2).x), (500.0, 100.0));
    }

    #[test]
    fn pairs_turn_together_and_count_up_to_the_second_page() {
        let mut state = paired(ReadingMode::PagedRightToLeft, None);
        assert_eq!(state.turn(true), Turn::Page);
        assert_eq!((state.visible(), state.position_text()), (1..3, "2-3 / 6".into()));
        assert_eq!(state.take_progress(false, Instant::now()), Some((2, 0)));
        assert_eq!(state.turn(true), Turn::Page);
        assert_eq!(state.turn(true), Turn::Page);
        assert_eq!(state.turn(true), Turn::NextChapter);
        assert_eq!(state.turn(false), Turn::Page);
        assert_eq!(state.visible(), 3..5);
    }

    #[test]
    fn shifting_twice_shows_the_same_pages() {
        let mut state = paired(ReadingMode::PagedLeftToRight, Some(3));
        assert_eq!(state.visible(), 3..5);
        state.set_pairing(true, true);
        assert_eq!(state.visible(), 2..4);
        state.set_pairing(true, false);
        assert_eq!(state.visible(), 3..5);
        // The strip pairs nothing.
        state.set_mode(ReadingMode::LongStrip);
        assert_eq!(state.page_slot(3).width, 500.0);
    }

    /// What the view is behind on, as `update` takes it.
    fn behind(state: &mut ReaderState) -> (Rows, bool) {
        (std::mem::take(&mut state.behind), std::mem::take(&mut state.placed))
    }

    #[test]
    fn a_change_notes_what_the_view_is_behind_on() {
        let mut state = opened(Some(3));
        assert_eq!(behind(&mut state), (Rows::All, true));
        // Scrolled by the reader: the view is there already, and is not sent back.
        scroll(&mut state, 3500.0);
        assert_eq!(behind(&mut state), (Rows::None, false));
        // A new width moves the page under it.
        state.viewed(3500.0, 400.0, 800.0);
        assert_eq!(behind(&mut state), (Rows::All, true));
        state.set_mode(ReadingMode::PagedLeftToRight);
        assert_eq!(behind(&mut state), (Rows::All, true));
        state.turn(true);
        assert_eq!(behind(&mut state), (Rows::Shown, false));
        assert!(!state.pan_by(1.0, 1.0));
        assert_eq!(behind(&mut state), (Rows::None, false));
        state.zoom_by(2.0, 0.0, 0.0);
        assert_eq!(behind(&mut state).0, Rows::All);
        assert!(state.pan_by(1.0, 1.0));
        assert_eq!(behind(&mut state), (Rows::Shown, false));
        state.release();
        assert_eq!(behind(&mut state).0, Rows::All);
    }

    #[test]
    fn a_layout_showing_a_further_page_is_saved_once_the_reader_moved() {
        let mut state = paired(ReadingMode::PagedLeftToRight, Some(3));
        state.set_pairing(false, false);
        assert_eq!(state.position_text(), "4 / 6");
        // Not moved yet: opening a chapter and changing its layout is no progress.
        state.set_pairing(true, false);
        assert_eq!(state.position_text(), "4-5 / 6");
        assert!(!state.is_unsaved());
        state.set_pairing(false, false);
        state.turn(false);
        assert!(state.is_unsaved());
        assert_eq!(state.take_progress(false, Instant::now()), Some((2, 0)));
        assert!(!state.is_unsaved());
        state.set_pairing(true, true);
        assert_eq!(state.position_text(), "3-4 / 6");
        assert!(state.is_unsaved());
    }

    #[test]
    fn a_chapter_opens_at_the_saved_page() {
        assert_eq!((opened(None).current, opened(None).offset), (0, 0.0));
        assert_eq!((opened(Some(3)).current, opened(Some(3)).offset), (3, 3000.0));
        // Finished: starts over.
        assert_eq!(opened(Some(9)).current, 0);
    }

    #[test]
    fn opening_without_scrolling_saves_nothing() {
        for read in [None, Some(3), Some(8)] {
            let mut state = opened(read);
            // The view reports the place it was sent to.
            let offset = state.offset;
            scroll(&mut state, offset);
            assert_eq!(state.take_progress(true, Instant::now()), None);
        }
    }

    #[test]
    fn a_resize_is_not_a_move() {
        let state = opened(Some(3));
        assert!(!state.scrolled_by_user(2000.0, 400.0, 800.0));
        assert!(!state.scrolled_by_user(2900.0, 500.0, 900.0));
    }

    #[test]
    fn a_move_is_saved_once() {
        let mut state = opened(Some(3));
        scroll(&mut state, 5000.0);
        let now = Instant::now();
        assert_eq!(state.take_progress(false, now), Some((5, 0)));
        assert_eq!(state.take_progress(false, now), None);
        assert_eq!(state.take_progress(true, now), None);
    }

    #[test]
    fn a_finished_chapter_is_reported() {
        let mut state = opened(Some(9));
        let start = Instant::now();
        state.reading.start(start);
        scroll(&mut state, 5000.0);
        assert_eq!(state.take_progress(false, start + secs(4)), Some((5, 4)));
    }

    #[test]
    fn time_alone_is_reported_on_leaving() {
        let mut state = opened(Some(3));
        let start = Instant::now();
        state.reading.start(start);
        scroll(&mut state, 5000.0);
        assert_eq!(state.take_progress(false, start), Some((5, 0)));
        assert_eq!(state.take_progress(false, start + secs(8)), None);
        assert_eq!(state.take_progress(true, start + secs(8)), Some((5, 8)));
    }

    #[test]
    fn reading_stops_without_input_and_resumes_with_it() {
        let start = Instant::now();
        let mut reading = ReadingTime::default();
        reading.start(start);
        reading.input(start + secs(20));
        // Idle from 50 s on.
        reading.input(start + secs(200));
        reading.settle(start + secs(210));
        assert_eq!(reading.take(), 60);
        reading.stop(start + secs(300));
        assert_eq!(reading.take(), 20);
        // Not shown: neither time nor input counts.
        reading.input(start + secs(400));
        reading.settle(start + secs(410));
        assert_eq!(reading.take(), 0);
    }

    #[test]
    fn parts_of_a_second_are_kept() {
        let start = Instant::now();
        let mut reading = ReadingTime::default();
        reading.start(start);
        reading.settle(start + Duration::from_millis(1600));
        assert_eq!(reading.take(), 1);
        reading.settle(start + Duration::from_millis(2100));
        assert_eq!(reading.take(), 1);
    }
}
