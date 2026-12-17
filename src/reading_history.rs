//! The history page: one entry per serie, last read first, grouped by local day, with the chapter read last. A click
//! resumes that chapter; a serie can be removed, or all of them. The server pushes no history events: the page asks
//! again when a read changes and when this client's reader has reported one (`Change::History`).

use std::cell::{RefCell, RefMut};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Local, TimeZone, Utc};
use manax_library::dto::action::Action;
use manax_library::dto::history::HistoryEntryDto;
use manax_library::dto::permission::Permission;
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Slot, Slots};
use crate::models::patch;
use crate::navigation::Page;
use crate::popup::{self, Form, Popup};
use crate::reader::ReaderPage;
use crate::runtime::background;
use crate::store::Change;
use crate::ui_int::{to_ui, ui_index};
use crate::view::{self, View};
use crate::{AppWindow, HistoryData, HistoryRow, PopupKind};

/// Entries asked at once.
const PAGE_SIZE: usize = 50;
/// The most the server gives at once.
const MAX_COUNT: usize = 100;
const REFRESH_DELAY: Duration = Duration::from_millis(500);
/// The poster of a row, in logical pixels.
const POSTER: (f32, f32) = (40.0, 60.0);

pub struct HistoryPage {
    state: RefCell<HistoryState>,
}

#[derive(Default)]
struct HistoryState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    entries: Vec<HistoryEntryDto>,
    /// The first answer arrived.
    loaded: bool,
    /// There may be older entries on the server.
    more: bool,
    loading_more: bool,
    /// Why the history or the series could not be loaded.
    error: Option<String>,
    series_error: Option<String>,
    /// Moves when the list asked for would be out of date.
    version: u64,
    rows: Rc<VecModel<HistoryRow>>,
    posters: Slots<slint::Image>,
    timer: Rc<Timer>,
    /// The serie and chapter to open once the chapters of the serie are loaded.
    opening: Option<(i64, i64)>,
}

impl HistoryPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
        });
        view::subscribe(app, &page);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<HistoryData>();

    data.on_resume(bind!(app, |app, serie_id| {
        let (Some(page), Some(serie_id)) = (app.current_history(), ui_index(serie_id)) else {
            return;
        };
        let serie_id = serie_id as i64;
        let chapter_id = page
            .state
            .borrow()
            .entries
            .iter()
            .find(|entry| entry.chapter.serie_id == serie_id)
            .map(|entry| entry.chapter.id);
        let Some(chapter_id) = chapter_id else { return };
        page.state.borrow_mut().opening = Some((serie_id, chapter_id));
        app.store().ensure_reads(&app, serie_id);
        app.store().ensure_chapters(&app, serie_id);
        open_pending(&app, &page);
    }));

    data.on_remove(bind!(app, |app, serie_id| {
        let Some(page) = app.current_history() else { return };
        remove(&app, &page, i64::from(serie_id));
    }));

    data.on_more_asked(bind!(app, |app| {
        let Some(page) = app.current_history() else { return };
        load_more(&app, &page);
    }));

    data.on_clear(bind!(app, |app| {
        let popup = Popup::new(
            PopupKind::ClearHistory,
            |api, _| async move { api.clear_history().await },
        )
        .then(|app| {
            let Some(page) = app.current_history() else { return };
            {
                let mut state = page.state.borrow_mut();
                state.entries.clear();
                state.more = false;
            }
            refresh(app, &page);
            render(app, &page);
        });
        popup::open(&app, popup, Form::default());
    }));
}

/// Binds the page to the history view and asks for the history again.
pub fn opened(app: &Rc<App>, page: &Rc<HistoryPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        app.window()
            .global::<HistoryData>()
            .set_rows(ModelRc::from(state.rows.clone()));
        state.scroll
    };
    view::open(app, page);
    refresh(app, page);
    app.window().global::<HistoryData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<HistoryPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.version += 1;
    state.loading_more = false;
    state.opening = None;
    state.timer.stop();
    state.posters.retain(|_, slot| matches!(slot, Slot::Loaded(_)));
    state.scroll = app.window().global::<HistoryData>().get_content_y();
}

/// Opens the reader on the chapter asked for, once the serie's chapters are there.
fn open_pending(app: &Rc<App>, page: &Rc<HistoryPage>) {
    let Some((serie_id, chapter_id)) = page.state.borrow().opening else {
        return;
    };
    let Some(chapters) = app.store().chapters(serie_id) else {
        return;
    };
    page.state.borrow_mut().opening = None;
    let Some(index) = chapters.iter().position(|chapter| chapter.id == chapter_id) else {
        return;
    };
    let title = app
        .store()
        .serie(serie_id)
        .map(|serie| serie.title.clone())
        .unwrap_or_default();
    app.open_page(Page::Reader(ReaderPage::new(app, title, chapters, index)));
}

/// Asks for the newest entries again, as many as are shown when the server gives that many at once.
fn refresh(app: &Rc<App>, page: &Rc<HistoryPage>) {
    let (version, count) = {
        let mut state = page.state.borrow_mut();
        state.version += 1;
        state.loading_more = false;
        (state.version, state.entries.len().clamp(PAGE_SIZE, MAX_COUNT))
    };
    let allowed = app.store().allows_action(Action::ReadProgress);
    let Some(api) = app.api().filter(|_| allowed) else {
        page.state.borrow_mut().entries.clear();
        render(app, page);
        return;
    };
    let app = app.clone();
    let page = Rc::downgrade(page);
    App::spawn(async move {
        let result = background(async move { api.history(count as u32, None).await }).await;
        let Some(page) = page.upgrade() else { return };
        if page.state.borrow().version != version {
            return;
        }
        match result {
            Ok(newest) => {
                let mut state = page.state.borrow_mut();
                let held = std::mem::take(&mut state.entries);
                if newest.len() < count {
                    state.more = false;
                    state.entries = newest;
                } else {
                    // Entries past what one request gives are kept.
                    if held.len() <= count {
                        state.more = true;
                    }
                    state.entries = merge(newest, held);
                }
                state.loaded = true;
                state.error = None;
            }
            Err(error) => {
                let key = app.failed(&error);
                page.state.borrow_mut().error = Some(key);
            }
        }
        render(&app, &page);
    });
}

/// Asks for the entries older than the ones held.
fn load_more(app: &Rc<App>, page: &Rc<HistoryPage>) {
    let (version, before) = {
        let mut state = page.state.borrow_mut();
        let Some(before) = state.entries.last().map(|entry| entry.date) else {
            return;
        };
        if state.loading_more {
            return;
        }
        state.loading_more = true;
        (state.version, before)
    };
    let Some(api) = app.api() else { return };
    render(app, page);
    let app = app.clone();
    let page = Rc::downgrade(page);
    App::spawn(async move {
        let result = background(async move { api.history(PAGE_SIZE as u32, Some(before)).await }).await;
        let Some(page) = page.upgrade() else { return };
        if page.state.borrow().version != version {
            return;
        }
        match result {
            Ok(older) => {
                let mut state = page.state.borrow_mut();
                state.loading_more = false;
                state.more = older.len() == PAGE_SIZE;
                let held = std::mem::take(&mut state.entries);
                state.entries = merge(held, older);
                state.error = None;
            }
            Err(error) => {
                let key = app.failed(&error);
                let mut state = page.state.borrow_mut();
                state.loading_more = false;
                state.error = Some(key);
            }
        }
        render(&app, &page);
    });
}

fn remove(app: &Rc<App>, page: &Rc<HistoryPage>, serie_id: i64) {
    let Some(api) = app.api() else { return };
    let app = app.clone();
    let page = Rc::downgrade(page);
    App::spawn(async move {
        let result = background(async move { api.remove_from_history(serie_id).await }).await;
        let Some(page) = page.upgrade() else { return };
        match result {
            Ok(()) => {
                page.state
                    .borrow_mut()
                    .entries
                    .retain(|entry| entry.chapter.serie_id != serie_id);
                // A list asked for before the removal would bring the serie back.
                refresh(&app, &page);
            }
            Err(error) => {
                let key = app.failed(&error);
                page.state.borrow_mut().error = Some(key);
            }
        }
        render(&app, &page);
    });
}

/// Refreshes once the changes stop for a moment.
fn refresh_later(app: &Rc<App>, page: &Rc<HistoryPage>) {
    let timer = {
        let state = page.state.borrow();
        if !state.shown {
            return;
        }
        state.timer.clone()
    };
    let app = Rc::downgrade(app);
    let page = Rc::downgrade(page);
    timer.start(TimerMode::SingleShot, REFRESH_DELAY, move || {
        if let (Some(app), Some(page)) = (app.upgrade(), page.upgrade()) {
            refresh(&app, &page);
        }
    });
}

/// `first`, then the entries of `older` read before all of them, of series it does not hold.
fn merge(mut first: Vec<HistoryEntryDto>, older: Vec<HistoryEntryDto>) -> Vec<HistoryEntryDto> {
    let last = first.last().map(|entry| entry.date);
    let series: HashSet<i64> = first.iter().map(|entry| entry.chapter.serie_id).collect();
    first.extend(
        older
            .into_iter()
            .filter(|entry| last.is_none_or(|last| entry.date < last) && !series.contains(&entry.chapter.serie_id)),
    );
    first
}

/// The day and the time of `date` in `zone`.
pub(crate) fn day_and_time<Zone: TimeZone>(date: DateTime<Utc>, zone: &Zone) -> (String, String)
where
    Zone::Offset: std::fmt::Display,
{
    let local = date.with_timezone(zone);
    (local.format("%d/%m/%Y").to_string(), local.format("%H:%M").to_string())
}

fn render(app: &Rc<App>, page: &Rc<HistoryPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<HistoryData>();
    let allowed = store.allows_action(Action::ReadProgress);
    data.set_can_write(store.can(Permission::WriteChapterRead));

    let series_loaded = store.series().is_some();
    let mut wanted = Vec::new();
    {
        let state = page.state.borrow();
        let mut day_above = String::new();
        let rows: Vec<HistoryRow> = state
            .entries
            .iter()
            .filter(|_| allowed)
            .filter_map(|entry| {
                let serie = store.serie(entry.chapter.serie_id)?;
                let (day, time) = day_and_time(entry.date, &Local);
                let header = day != day_above;
                day_above.clone_from(&day);
                wanted.push(Picture::Poster(serie.id));
                Some(HistoryRow {
                    serie_id: to_ui(serie.id),
                    day: if header { day.into() } else { Default::default() },
                    title: serie.title.as_str().into(),
                    number: to_ui(entry.chapter.number),
                    time: time.into(),
                    poster: state
                        .posters
                        .get(Picture::Poster(serie.id))
                        .cloned()
                        .unwrap_or_default(),
                })
            })
            .collect();
        let status = if let Some(key) = state.error.as_ref().or(state.series_error.as_ref()) {
            key.as_str()
        } else if !allowed {
            ""
        } else if !state.loaded || !series_loaded {
            "Loading"
        } else if rows.is_empty() {
            "NoHistory"
        } else {
            ""
        };
        data.set_status(status.into());
        data.set_more(state.more && !rows.is_empty());
        data.set_loading_more(state.loading_more);
        patch(&state.rows, rows, |row| row.serie_id);
    }
    for picture in wanted {
        artwork::want(
            app,
            page,
            |page| RefMut::map(page.state.borrow_mut(), |state| &mut state.posters),
            picture,
            Decode::cover(app, POSTER),
            |_, image| image,
            |app, page, _| render(app, page),
        );
    }
}

impl View for HistoryPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, _page: &Rc<Self>) {
        app.store().ensure_series(app);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::SeriesLoaded
                | Change::SeriesFailed(_)
                | Change::Serie(_)
                | Change::SerieRemoved(_)
                | Change::Poster(_)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        {
            let mut state = page.state.borrow_mut();
            state.posters.invalidate(change);
            match change {
                Change::SeriesLoaded => state.series_error = None,
                Change::SeriesFailed(key) => state.series_error = Some(key.clone()),
                Change::ChaptersFailed(serie_id, _) if state.opening.is_some_and(|(serie, _)| serie == *serie_id) => {
                    state.opening = None;
                }
                _ => {}
            }
        }
        if !page.shown() {
            return;
        }
        match change {
            Change::History | Change::Read(_) | Change::UnknownChapterRemoved => refresh_later(app, page),
            Change::Resync | Change::Permissions => refresh(app, page),
            // A chapter may be gone, or numbered anew.
            Change::Chapters(serie_id) => {
                let listed = page
                    .state
                    .borrow()
                    .entries
                    .iter()
                    .any(|entry| entry.chapter.serie_id == *serie_id);
                if page.state.borrow().opening.is_some() {
                    open_pending(app, page);
                } else if listed {
                    refresh_later(app, page);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{FixedOffset, Utc};
    use manax_library::dto::history::HistoryEntryDto;

    use super::{day_and_time, merge};

    fn entry(serie_id: i64, date: &str) -> HistoryEntryDto {
        serde_json::from_value(serde_json::json!({
            "chapter": {
                "id": serie_id, "serieId": serie_id, "number": 1, "title": null, "numberOfPages": 10,
                "creation": "2026-12-09T10:20:30Z", "lastModification": "2026-12-09T10:20:30Z"
            },
            "date": date
        }))
        .unwrap()
    }

    #[test]
    fn older_entries_follow_without_repeating_a_serie() {
        let first = vec![entry(1, "2026-12-10T10:00:00Z"), entry(2, "2026-12-09T10:00:00Z")];
        let older = vec![
            entry(3, "2026-12-09T12:00:00Z"),
            entry(1, "2026-12-08T10:00:00Z"),
            entry(4, "2026-12-07T10:00:00Z"),
        ];
        let series: Vec<i64> = merge(first, older).iter().map(|entry| entry.chapter.serie_id).collect();
        assert_eq!(series, [1, 2, 4]);
    }

    #[test]
    fn the_day_is_the_one_of_the_zone() {
        let date = "2026-12-09T23:30:00Z".parse::<chrono::DateTime<Utc>>().unwrap();
        let zone = FixedOffset::east_opt(3600).unwrap();
        assert_eq!(day_and_time(date, &zone), ("10/12/2026".into(), "00:30".into()));
    }
}
