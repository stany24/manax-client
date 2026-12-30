//! Where the reader is in a chapter and how its pages are laid out, turned, zoomed and saved: nothing is loaded or
//! shown from here, so that it is tested alone.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use manax_library::dto::chapter::PageSizeDto;
use manax_library::dto::read::{is_finished, start_page};
use manax_library::reading::{ReadingMode, spreads};
use slint::{Model, Timer, VecModel};

use super::time::ReadingTime;
use crate::PageSlot;
use crate::reader_settings::PageFit;

/// Height over width of a page whose size the server could not read.
const UNKNOWN_RATIO: f32 = 1.5;
/// Between two pages of the long strip with gaps.
const PAGE_GAP: f32 = 24.0;
const MAX_ZOOM: f32 = 5.0;

#[derive(Clone, Copy, Default)]
pub(super) struct Slot {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) width: f32,
    pub(super) height: f32,
    /// Paged: how far down its screen the page is, to be centered.
    pub(super) inset: f32,
    /// The first and last pages of the screen this one is on: itself unless paired.
    pub(super) first: usize,
    pub(super) last: usize,
}

/// What the server is told about the chapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Progress {
    /// The page reached, from 0, and the time spent reading since the last report.
    Read { page: u32, seconds: u32 },
    /// Taken back to its first page and left there: its read goes.
    Unread,
}

pub(super) struct Decoded {
    pub(super) image: slint::Image,
    pub(super) width: u32,
}

/// The rows of the view that no longer show the state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Rows {
    #[default]
    None,
    /// Those of the pages on screen: a turn or a pan.
    Shown,
    All,
}

/// What the loading tasks read off the UI thread.
#[derive(Default)]
pub(super) struct Shared {
    pub(super) generation: AtomicU64,
    pub(super) keep: Mutex<Range<usize>>,
    pub(super) bytes: Mutex<HashMap<usize, Arc<Vec<u8>>>>,
}

impl Shared {
    pub(super) fn wants(&self, generation: u64, index: usize) -> bool {
        self.generation.load(Ordering::Relaxed) == generation && self.keep.lock().unwrap().contains(&index)
    }
}

pub(super) struct ReaderState {
    pub(super) generation: u64,
    /// The page sizes of the chapter arrived.
    pub(super) sized: bool,
    /// The chapter is laid out at its starting place; until then, opening the page loads it.
    pub(super) loaded: bool,
    /// Only a reader who moved has a place worth keeping: opening and leaving a chapter writes nothing.
    /// Showing a chapter of one page counts as a move.
    pub(super) moved: bool,
    /// The page the server has, as far as this reader knows.
    pub(super) saved_page: Option<u32>,
    /// The chapter's read is finished, which it stays.
    pub(super) finished: bool,
    pub(super) save_timer: Rc<Timer>,
    pub(super) reading: ReadingTime,
    /// Closed: nothing is loaded, and what was is released.
    pub(super) suspended: bool,
    /// What [`update`](super::update) has yet to hand to the view, noted by what changes it.
    pub(super) behind: Rows,
    /// The place was set here, not by the reader scrolling: the view goes to it.
    pub(super) placed: bool,
    /// A key of `Texts` (loading, failed), shown instead of the position.
    pub(super) status: String,
    pub(super) chapter_index: usize,
    pub(super) chapter_id: i64,
    pub(super) sizes: Vec<PageSizeDto>,
    pub(super) slots: Vec<Slot>,
    pub(super) content_height: f32,
    pub(super) offset: f32,
    pub(super) width: f32,
    pub(super) height: f32,
    /// Paged and paired: either page of the screen shown, so a change of pairing does not drift.
    pub(super) current: usize,
    /// Two pages side by side, if the mode can.
    pub(super) double: bool,
    /// The pairing is shifted by one. Kept from chapter to chapter, not saved.
    pub(super) shifted: bool,
    pub(super) fit: PageFit,
    /// Paged: on top of the fit, from 1. Kept while the reader is open, not saved.
    pub(super) zoom: f32,
    /// Paged: how far right and down the screen shown is panned.
    pub(super) pan: (f32, f32),
    /// How the chapter is laid out: never auto. In the paged modes each page has a screen of its own, one below
    /// the other, and `offset` is that of the screen shown.
    pub(super) mode: ReadingMode,
    /// The chapter was entered by turning back from the one after it: it opens at its last page.
    pub(super) from_end: bool,
    pub(super) decoded: HashMap<usize, Decoded>,
    pub(super) in_flight: HashSet<usize>,
    pub(super) failed: HashSet<usize>,
    pub(super) model: Rc<VecModel<PageSlot>>,
    pub(super) shared: Arc<Shared>,
}

impl Default for ReaderState {
    fn default() -> Self {
        Self {
            generation: 0,
            sized: false,
            loaded: false,
            moved: false,
            saved_page: None,
            finished: false,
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
    pub(super) fn release(&mut self) -> u64 {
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
    pub(super) fn reset(&mut self) -> u64 {
        self.release();
        self.save_timer.stop();
        self.sized = false;
        self.loaded = false;
        self.moved = false;
        self.saved_page = None;
        self.finished = false;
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
    pub(super) fn layout(&mut self) {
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
    pub(super) fn within_page(&self) -> f32 {
        match self.slots.get(self.current) {
            Some(slot) if !self.mode.is_paged() && slot.height > 0.0 => {
                ((self.offset - slot.y) / slot.height).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }

    /// Lays the chapter out again, keeping the current page where it was.
    pub(super) fn relayout(&mut self, within: f32) {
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
    pub(super) fn screen_box(&self) -> (f32, f32, f32, f32) {
        let Some(slot) = self.slots.get(self.current) else {
            return (0.0, 0.0, 0.0, 0.0);
        };
        let pages = &self.slots[slot.first..=slot.last];
        let left = pages.iter().map(|page| page.x).fold(f32::MAX, f32::min);
        let width = pages.iter().map(|page| page.width).sum();
        (left, slot.inset, width, slot.height)
    }

    /// How far the screen shown can be panned: nowhere in the strip.
    pub(super) fn max_pan(&self) -> (f32, f32) {
        if !self.mode.is_paged() {
            return (0.0, 0.0);
        }
        let (_, _, width, height) = self.screen_box();
        // Less than half a pixel is rounding.
        let over = |length: f32, room: f32| if length - room < 0.5 { 0.0 } else { length - room };
        (over(width, self.width), over(height, self.height.max(1.0)))
    }

    pub(super) fn set_pan(&mut self, (x, y): (f32, f32)) {
        let max = self.max_pan();
        let pan = (x.clamp(0.0, max.0), y.clamp(0.0, max.1));
        if pan != self.pan {
            self.pan = pan;
            self.behind = self.behind.max(Rows::Shown);
        }
    }

    /// Pans by this much, if there is room to.
    pub(super) fn pan_by(&mut self, x: f32, y: f32) -> bool {
        let before = self.pan;
        self.set_pan((before.0 + x, before.1 + y));
        self.pan != before
    }

    /// Pans to where reading the screen starts.
    pub(super) fn show_start(&mut self) {
        let right = self.mode == ReadingMode::PagedRightToLeft;
        self.set_pan((if right { f32::MAX } else { 0.0 }, 0.0));
    }

    /// Pans to where reading the screen ends.
    pub(super) fn show_end(&mut self) {
        let right = self.mode == ReadingMode::PagedRightToLeft;
        self.set_pan((if right { 0.0 } else { f32::MAX }, f32::MAX));
    }

    /// Zooms by `factor`, keeping what is at (`x`, `y`) of the view in place.
    pub(super) fn zoom_by(&mut self, factor: f32, x: f32, y: f32) -> bool {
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

    pub(super) fn reset_zoom(&mut self) -> bool {
        if !self.loaded || !self.mode.is_paged() || self.zoom == 1.0 {
            return false;
        }
        self.zoom = 1.0;
        self.layout();
        self.show_start();
        true
    }

    pub(super) fn set_mode(&mut self, mode: ReadingMode) {
        if mode != self.mode {
            let within = self.within_page();
            self.mode = mode;
            self.relayout(within);
            self.show_start();
        }
    }

    pub(super) fn set_pairing(&mut self, double: bool, shifted: bool) {
        if (double, shifted) != (self.double, self.shifted) {
            let within = self.within_page();
            self.double = double;
            self.shifted = shifted;
            self.relayout(within);
            self.show_start();
        }
    }

    pub(super) fn set_fit(&mut self, fit: PageFit) {
        if fit != self.fit {
            let within = self.within_page();
            self.fit = fit;
            self.relayout(within);
            self.show_start();
        }
    }

    /// The furthest page on screen: `current`, or the second of its pair.
    pub(super) fn last_shown(&self) -> usize {
        self.slots.get(self.current).map_or(self.current, |slot| slot.last)
    }

    /// Goes one screen on or back, if the chapter has one there.
    pub(super) fn turn(&mut self, forward: bool) -> Turn {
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
    pub(super) fn open_at(&mut self, read: Option<u32>, number_of_pages: u32) {
        self.layout();
        self.loaded = true;
        self.placed = true;
        self.saved_page = read;
        self.finished = read.is_some_and(|page| is_finished(page, number_of_pages));
        if self.slots.is_empty() {
            return;
        }
        let last = self.slots.len() - 1;
        let start = if self.from_end {
            last
        } else {
            (start_page(read, number_of_pages) as usize).min(last)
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

    /// The chapter laid out is on screen: its time counts from here. One of a single page is read by that alone.
    pub(super) fn shown(&mut self, now: Instant) {
        self.reading.start(now);
        if self.slots.len() == 1 {
            self.moved = true;
        }
    }

    /// Whether a new viewport is the reader scrolling, rather than a navigation or a change of layout.
    pub(super) fn scrolled_by_user(&self, offset: f32, width: f32, height: f32) -> bool {
        self.loaded
            && (width - self.width).abs() < 0.5
            && (height - self.height).abs() < 0.5
            && (offset - self.offset).abs() >= 0.5
    }

    /// The view was scrolled or resized; `offset` means nothing in the paged modes, which do not scroll.
    pub(super) fn viewed(&mut self, offset: f32, width: f32, height: f32) {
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
    pub(super) fn is_unsaved(&self) -> bool {
        self.moved && !self.slots.is_empty() && self.saved_page != Some(self.last_shown() as u32)
    }

    /// What to report now, if anything. A finished chapter is reported too, for the history: the server keeps its
    /// read finished. While the chapter stays open only a new page is worth a report, on `leaving` it the time spent
    /// since the last one is too. The first page of an unfinished chapter is never reported: the time spent there waits
    /// for a further one, and only on `leaving` it is a read the chapter had removed.
    pub(super) fn take_progress(&mut self, leaving: bool, now: Instant) -> Option<Progress> {
        if !self.moved || self.slots.is_empty() {
            return None;
        }
        self.reading.settle(now);
        // A slot per page and pages counted in `u32` by the server, so the index fits.
        let page = self.last_shown() as u32;
        self.finished |= is_finished(page, self.slots.len() as u32);
        if page == 0 && !self.finished {
            if !leaving {
                return None;
            }
            return self.saved_page.take().map(|_| Progress::Unread);
        }
        let timed = leaving && self.reading.counted.as_secs() > 0;
        if self.saved_page == Some(page) && !timed {
            return None;
        }
        self.saved_page = Some(page);
        Some(Progress::Read {
            page,
            seconds: self.reading.take(),
        })
    }

    pub(super) fn page_slot(&self, index: usize) -> PageSlot {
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
    pub(super) fn push_rows(&mut self) {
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

    pub(super) fn page_at(&self, y: f32) -> usize {
        self.slots.partition_point(|slot| slot.y <= y).saturating_sub(1)
    }

    /// The page at the top of the screen; the last one once scrolled to the end.
    pub(super) fn update_current(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        self.current = if self.offset + self.height >= self.content_height - 1.0 {
            self.slots.len() - 1
        } else {
            self.page_at(self.offset + 1.0)
        };
    }

    pub(super) fn visible(&self) -> Range<usize> {
        if self.mode.is_paged()
            && let Some(slot) = self.slots.get(self.current)
        {
            return slot.first..slot.last + 1;
        }
        let first = self.page_at(self.offset);
        let last = self.page_at(self.offset + self.height.max(1.0) - 1.0);
        first..(last + 1).min(self.slots.len())
    }

    pub(super) fn target_width(&self, index: usize, scale: f32) -> u32 {
        let shown = (self.slots[index].width * scale).round().max(1.0) as u32;
        match self.sizes[index].width {
            0 => shown,
            width => shown.min(width),
        }
    }

    /// The pages shown out of how many; empty until the chapter is laid out.
    pub(super) fn position_text(&self) -> String {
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
pub(super) enum Turn {
    Page,
    NextChapter,
    PreviousChapter,
    Nothing,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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

    fn read(page: u32, seconds: u32) -> Option<Progress> {
        Some(Progress::Read { page, seconds })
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
        assert_eq!(state.take_progress(false, Instant::now()), read(9, 0));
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
        assert_eq!(state.take_progress(false, Instant::now()), read(2, 0));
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
        assert_eq!(state.take_progress(false, Instant::now()), read(2, 0));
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
        assert_eq!(state.take_progress(false, now), read(5, 0));
        assert_eq!(state.take_progress(false, now), None);
        assert_eq!(state.take_progress(true, now), None);
    }

    #[test]
    fn a_finished_chapter_is_reported() {
        let mut state = opened(Some(9));
        let start = Instant::now();
        state.reading.start(start);
        scroll(&mut state, 5000.0);
        assert_eq!(state.take_progress(false, start + secs(4)), read(5, 4));
    }

    #[test]
    fn time_alone_is_reported_on_leaving() {
        let mut state = opened(Some(3));
        let start = Instant::now();
        state.reading.start(start);
        scroll(&mut state, 5000.0);
        assert_eq!(state.take_progress(false, start), read(5, 0));
        assert_eq!(state.take_progress(false, start + secs(8)), None);
        assert_eq!(state.take_progress(true, start + secs(8)), read(5, 8));
    }

    #[test]
    fn an_unread_chapter_left_on_its_first_page_is_not_started() {
        let mut state = opened(None);
        let start = Instant::now();
        state.shown(start);
        scroll(&mut state, 400.0);
        assert_eq!(state.take_progress(false, start + secs(5)), None);
        assert_eq!(state.take_progress(true, start + secs(6)), None);
        // The time spent there goes with the first report.
        scroll(&mut state, 3000.0);
        assert_eq!(state.take_progress(false, start + secs(9)), read(3, 9));
    }

    #[test]
    fn a_chapter_left_back_on_its_first_page_is_unread() {
        let mut state = opened(Some(3));
        scroll(&mut state, 0.0);
        // Only passing by while it stays open.
        assert_eq!(state.take_progress(false, Instant::now()), None);
        assert_eq!(state.take_progress(true, Instant::now()), Some(Progress::Unread));
        assert_eq!(state.take_progress(true, Instant::now()), None);
    }

    #[test]
    fn a_read_saved_while_open_is_removed_on_leaving_from_the_first_page() {
        let mut state = opened(None);
        scroll(&mut state, 5000.0);
        assert_eq!(state.take_progress(false, Instant::now()), read(5, 0));
        scroll(&mut state, 0.0);
        assert_eq!(state.take_progress(true, Instant::now()), Some(Progress::Unread));
    }

    #[test]
    fn a_finished_chapter_is_never_unread() {
        // Finished before it was opened, then during this reading.
        let mut before = opened(Some(9));
        scroll(&mut before, 3000.0);
        scroll(&mut before, 0.0);
        assert_eq!(before.take_progress(true, Instant::now()), read(0, 0));
        let mut during = opened(Some(3));
        let end = during.content_height - during.height;
        scroll(&mut during, end);
        assert_eq!(during.take_progress(false, Instant::now()), read(9, 0));
        scroll(&mut during, 0.0);
        assert_eq!(during.take_progress(true, Instant::now()), read(0, 0));
    }

    #[test]
    fn a_chapter_of_one_page_is_read_by_showing_it() {
        let mut state = ReaderState {
            width: 500.0,
            height: 800.0,
            sizes: sizes(&[500]),
            ..ReaderState::default()
        };
        state.open_at(None, 1);
        // Laid out but not on screen: nothing was read.
        assert_eq!(state.take_progress(true, Instant::now()), None);
        state.shown(Instant::now());
        assert!(state.is_unsaved());
        assert_eq!(state.take_progress(true, Instant::now()), read(0, 0));
    }
}
