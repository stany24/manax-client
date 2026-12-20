//! The history page: one entry per serie, last read first, grouped by local day, with the chapter read last. A click
//! resumes that chapter; a serie can be removed, or all of them. The server pushes no history events: the page asks
//! again when a read changes and when this client's reader has reported one (`Change::History`).

use std::cell::{Cell, RefCell, RefMut};
use std::collections::HashSet;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Local, TimeZone, Utc};
use manax_library::api::ApiError;
use manax_library::dto::action::Action;
use manax_library::dto::history::HistoryEntryDto;
use manax_library::dto::permission::Permission;
use slint::{ComponentHandle, ModelRc, Timer, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Slot, Slots};
use crate::models::patch;
use crate::open_chapter::OpenChapter;
use crate::popup::{self, Form, Popup};
use crate::store::{self, Change, Load, Stage};
use crate::ui_int::{to_ui, ui_index};
use crate::view::{self, View};
use crate::{AppWindow, HistoryData, HistoryRow, PopupKind, notices};

/// Entries asked at once.
const PAGE_SIZE: usize = 50;
/// The most the server gives at once.
const MAX_COUNT: usize = 100;
const REFRESH_DELAY: Duration = Duration::from_millis(500);
/// The poster of a row, in logical pixels.
const POSTER: (f32, f32) = (40.0, 60.0);

pub struct HistoryPage {
    state: RefCell<HistoryState>,
    open: Rc<OpenChapter>,
}

#[derive(Default)]
struct HistoryState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    listing: Load<Listing>,
    /// How many entries the next answer is to hold, once older ones were asked for (see `count`).
    wanted: Rc<Cell<usize>>,
    /// Why the series could not be loaded.
    series_error: Option<String>,
    rows: Rc<VecModel<HistoryRow>>,
    posters: Slots<slint::Image>,
    timer: Rc<Timer>,
}

/// The entries read last, as the server gave them.
struct Listing {
    entries: Vec<HistoryEntryDto>,
    /// How many were asked for.
    asked: usize,
    /// There may be older ones on the server.
    more: bool,
}

impl HistoryState {
    fn entries(&self) -> &[HistoryEntryDto] {
        self.listing.value().map_or(&[], |listing| &listing.entries)
    }

    /// Older entries than the ones held are on their way.
    fn loading_more(&self) -> bool {
        self.listing.is_loading()
            && self
                .listing
                .value()
                .is_some_and(|listing| count(&self.wanted) > listing.asked)
    }
}

fn count(wanted: &Cell<usize>) -> usize {
    wanted.get().max(PAGE_SIZE)
}

impl HistoryPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
            open: OpenChapter::new(app),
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
            .entries()
            .iter()
            .find(|entry| entry.chapter.serie_id == serie_id)
            .map(|entry| entry.chapter.id);
        let Some(chapter_id) = chapter_id else { return };
        page.open.ask(&app, serie_id, chapter_id);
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
                if let Some(listing) = state.listing.value_mut() {
                    listing.entries.clear();
                    listing.more = false;
                }
                state.wanted.set(PAGE_SIZE);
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
    page.open.cancel();
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.timer.stop();
    state.posters.retain(|_, slot| matches!(slot, Slot::Loaded(_)));
    state.scroll = app.window().global::<HistoryData>().get_content_y();
}

fn listing(page: &HistoryPage) -> RefMut<'_, Load<Listing>> {
    RefMut::map(page.state.borrow_mut(), |state| &mut state.listing)
}

/// Asks for the entries read last again, as many as are wanted.
fn refresh(app: &Rc<App>, page: &Rc<HistoryPage>) {
    if !app.store().allows_action(Action::ReadProgress) {
        *listing(page) = Load::default();
        render(app, page);
        return;
    }
    let wanted = page.state.borrow().wanted.clone();
    store::load_own(
        app,
        page,
        listing,
        Load::refresh,
        move |api| {
            fetch(count(&wanted), move |count, before| {
                let api = api.clone();
                async move { api.history(count, before).await }
            })
        },
        |app, page| {
            {
                // Older entries that could not be had are no longer wanted: they can be asked for again.
                let state = page.state.borrow();
                state
                    .wanted
                    .set(state.listing.value().map_or(PAGE_SIZE, |listing| listing.asked));
            }
            render(app, page);
        },
    );
}

/// The `asked` entries read last, in as many requests as it takes. `page` gives so many entries, read before a date.
async fn fetch<F>(asked: usize, page: impl Fn(u32, Option<DateTime<Utc>>) -> F) -> Result<Listing, ApiError>
where
    F: Future<Output = Result<Vec<HistoryEntryDto>, ApiError>>,
{
    let mut entries: Vec<HistoryEntryDto> = Vec::new();
    let mut series: HashSet<i64> = HashSet::new();
    let mut missing = asked;
    let mut more = true;
    while more && missing > 0 {
        let size = missing.min(MAX_COUNT);
        let older = page(size as u32, entries.last().map(|entry| entry.date)).await?;
        more = older.len() == size;
        missing -= size;
        // A serie whose last read changed between two requests is kept where it was found first.
        entries.extend(older.into_iter().filter(|entry| series.insert(entry.chapter.serie_id)));
    }
    Ok(Listing { entries, asked, more })
}

/// Asks for the entries older than the ones held.
fn load_more(app: &Rc<App>, page: &Rc<HistoryPage>) {
    {
        let state = page.state.borrow();
        let Some(listing) = state.listing.value().filter(|_| !state.loading_more()) else {
            return;
        };
        state.wanted.set(listing.asked + PAGE_SIZE);
    }
    refresh(app, page);
    render(app, page);
}

fn remove(app: &Rc<App>, page: &Rc<HistoryPage>, serie_id: i64) {
    let Some(session) = app.session() else { return };
    let app = app.clone();
    let page = Rc::downgrade(page);
    App::spawn(async move {
        let Some(result) = session
            .ask(|api| async move { api.remove_from_history(serie_id).await })
            .await
        else {
            return;
        };
        if let Err(error) = result {
            let key = session.failed(&error);
            notices::show(&app, &key);
            return;
        }
        let Some(page) = page.upgrade() else { return };
        if let Some(listing) = listing(&page).value_mut() {
            listing.entries.retain(|entry| entry.chapter.serie_id != serie_id);
        }
        // A list asked for before the removal would bring the serie back.
        refresh(&app, &page);
        render(&app, &page);
    });
}

/// Refreshes once the changes stop for a moment. Hidden, the page asks again when it is opened.
fn refresh_later(app: &Rc<App>, page: &Rc<HistoryPage>) {
    let timer = {
        let state = page.state.borrow();
        if !state.shown {
            return;
        }
        state.timer.clone()
    };
    store::refresh_later(app, page, listing, (&timer, REFRESH_DELAY), refresh);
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
            .entries()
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
        let status = match (state.listing.stage(), &state.series_error) {
            (Stage::Failed(key), _) => key,
            (_, Some(key)) => key.clone(),
            _ if !allowed => String::new(),
            (stage, None) => stage.status(|_| match (series_loaded, rows.is_empty()) {
                (false, _) => "Loading",
                (true, true) => "NoHistory",
                (true, false) => "",
            }),
        };
        data.set_status(status.into());
        data.set_more(state.listing.value().is_some_and(|listing| listing.more) && !rows.is_empty());
        data.set_loading_more(state.loading_more());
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
                    .entries()
                    .iter()
                    .any(|entry| entry.chapter.serie_id == *serie_id);
                if listed {
                    refresh_later(app, page);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future;

    use chrono::{FixedOffset, TimeDelta, Utc};
    use manax_library::api::ApiError;
    use manax_library::dto::history::HistoryEntryDto;

    use super::{Listing, day_and_time, fetch};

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

    /// Fetches from a server holding `held` series, one read a minute; returns the sizes asked too.
    fn fetched(asked: usize, held: i64) -> (Listing, Vec<u32>) {
        let newest = "2026-12-10T10:00:00Z".parse::<chrono::DateTime<Utc>>().unwrap();
        let history: Vec<HistoryEntryDto> = (0..held)
            .map(|index| entry(index + 1, &(newest - TimeDelta::minutes(index)).to_rfc3339()))
            .collect();
        let sizes = RefCell::new(Vec::new());
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let listing = runtime.block_on(fetch(asked, |count, before| {
            sizes.borrow_mut().push(count);
            let older = history
                .iter()
                .filter(|entry| before.is_none_or(|before| entry.date < before));
            future::ready(Ok::<_, ApiError>(older.take(count as usize).cloned().collect()))
        }));
        (listing.unwrap(), sizes.into_inner())
    }

    #[test]
    fn many_entries_take_several_requests_without_a_gap() {
        let (listing, sizes) = fetched(250, 1000);
        assert_eq!(sizes, [100, 100, 50]);
        let series: Vec<i64> = listing.entries.iter().map(|entry| entry.chapter.serie_id).collect();
        assert_eq!(series, (1..=250).collect::<Vec<_>>());
        assert!(listing.more);
        assert_eq!(listing.asked, 250);
    }

    #[test]
    fn nothing_more_is_asked_once_the_history_ends() {
        let (listing, sizes) = fetched(250, 120);
        assert_eq!(sizes, [100, 100]);
        assert_eq!(listing.entries.len(), 120);
        assert!(!listing.more);
        let (empty, _) = fetched(50, 0);
        assert!(empty.entries.is_empty() && !empty.more);
    }

    #[test]
    fn a_serie_met_again_further_down_is_listed_once() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let listing = runtime.block_on(fetch(150, |count, before| {
            let first = if before.is_none() { 1 } else { 100 };
            let entries = (first..first + i64::from(count)).map(|id| entry(id, "2026-12-09T10:00:00Z"));
            future::ready(Ok(entries.collect()))
        }));
        let listing = listing.unwrap();
        assert_eq!(listing.entries.len(), 149);
        assert!(listing.more);
    }

    #[test]
    fn the_day_is_the_one_of_the_zone() {
        let date = "2026-12-09T23:30:00Z".parse::<chrono::DateTime<Utc>>().unwrap();
        let zone = FixedOffset::east_opt(3600).unwrap();
        assert_eq!(day_and_time(date, &zone), ("10/12/2026".into(), "00:30".into()));
    }
}
