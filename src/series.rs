//! The series grid. Rows are virtualized by the list; posters are fetched for the rows on screen (and a few around),
//! decoded at card size, and dropped again past `MAX_POSTERS`, least recently seen first.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::api::ApiError;
use manax_library::dto::serie::SerieDto;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::App;
use crate::chapters::ChaptersPage;
use crate::images::{Pixels, decode_to_cover};
use crate::navigation::Page;
use crate::runtime::{background, compute, poster_permits};
use crate::store::Change;
use crate::{AppWindow, CardMetrics, SerieCard, SerieRow};

const MAX_POSTERS: usize = 600;
/// Rows above and below the screen whose posters are loaded too.
const ROW_MARGIN: usize = 2;

pub struct SerieEntry {
    pub id: i64,
    pub title: String,
    pub chapter_count: i32,
}

enum Poster {
    /// Set to cancel it, when it scrolled away before its turn came.
    Loading(Arc<AtomicBool>),
    Missing,
    Failed,
    Loaded {
        image: slint::Image,
        seen: u64,
    },
}

enum PosterResult {
    Loaded(Pixels),
    Missing,
    Canceled,
    Failed(Option<ApiError>),
}

/// The series grid page. Each one has its own list, posters and scroll position.
pub struct SeriesPage {
    state: RefCell<SeriesState>,
}

impl SeriesPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
        });
        app.store().subscribe(&page, changed);
        page
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Load {
    #[default]
    NotStarted,
    Loading,
    Done,
}

pub struct SeriesState {
    load: Load,
    status: String,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    series: Vec<SerieEntry>,
    positions: HashMap<i64, usize>,
    rows: Rc<VecModel<SerieRow>>,
    row_models: Vec<Rc<VecModel<SerieCard>>>,
    columns: usize,
    offset: f32,
    height: f32,
    posters: HashMap<i64, Poster>,
    tick: u64,
}

impl Default for SeriesState {
    fn default() -> Self {
        Self {
            load: Load::NotStarted,
            status: String::new(),
            scroll: 0.0,
            series: Vec::new(),
            positions: HashMap::new(),
            rows: Rc::new(VecModel::default()),
            row_models: Vec::new(),
            columns: 1,
            offset: 0.0,
            height: 0.0,
            posters: HashMap::new(),
            tick: 0,
        }
    }
}

impl SeriesState {
    pub fn get(&self, id: i64) -> Option<&SerieEntry> {
        self.positions.get(&id).map(|&position| &self.series[position])
    }

    fn card(&self, position: usize) -> SerieCard {
        let serie = &self.series[position];
        SerieCard {
            id: serie.id as i32,
            title: serie.title.as_str().into(),
            chapter_count: serie.chapter_count,
            poster: match self.posters.get(&serie.id) {
                Some(Poster::Loaded { image, .. }) => image.clone(),
                _ => slint::Image::default(),
            },
        }
    }

    /// Sorts the series and rebuilds the positions and rows.
    fn sort(&mut self) {
        self.series.sort_by_cached_key(sort_key);
        self.reindex();
    }

    fn reindex(&mut self) {
        self.positions = self
            .series
            .iter()
            .enumerate()
            .map(|(position, serie)| (serie.id, position))
            .collect();
        self.rebuild_rows();
    }

    /// Adds or replaces a serie. The rows are rebuilt only when it moves; otherwise its card is.
    fn upsert(&mut self, serie: SerieEntry) {
        let Some(&position) = self.positions.get(&serie.id) else {
            self.series.push(serie);
            self.sort();
            return;
        };
        let key = sort_key(&serie);
        let in_order = position
            .checked_sub(1)
            .is_none_or(|before| sort_key(&self.series[before]) <= key)
            && self.series.get(position + 1).is_none_or(|after| key <= sort_key(after));
        let id = serie.id;
        self.series[position] = serie;
        if in_order {
            self.refresh_card(id);
        } else {
            self.sort();
        }
    }

    /// Removes a serie; returns whether none is left.
    fn remove(&mut self, id: i64) -> bool {
        if let Some(position) = self.positions.get(&id).copied() {
            self.series.remove(position);
            if let Some(Poster::Loading(cancel)) = self.posters.remove(&id) {
                cancel.store(true, Ordering::Relaxed);
            }
            self.reindex();
        }
        self.series.is_empty()
    }

    fn rebuild_rows(&mut self) {
        let columns = self.columns.max(1);
        self.row_models = (0..self.series.len())
            .step_by(columns)
            .map(|start| {
                let end = (start + columns).min(self.series.len());
                Rc::new(VecModel::from(
                    (start..end).map(|position| self.card(position)).collect::<Vec<_>>(),
                ))
            })
            .collect();
        let rows: Vec<SerieRow> = self
            .row_models
            .iter()
            .map(|cards| SerieRow {
                cards: ModelRc::from(cards.clone()),
            })
            .collect();
        self.rows.set_vec(rows);
    }

    fn refresh_card(&self, id: i64) {
        let Some(&position) = self.positions.get(&id) else {
            return;
        };
        let columns = self.columns.max(1);
        if let Some(cards) = self.row_models.get(position / columns) {
            let column = position % columns;
            if column < cards.row_count() {
                cards.set_row_data(column, self.card(position));
            }
        }
    }

    /// The positions of the series on screen, with `ROW_MARGIN` rows around.
    fn wanted(&self, row_height: f32) -> std::ops::Range<usize> {
        if self.series.is_empty() || row_height <= 0.0 {
            return 0..0;
        }
        let first_row = (self.offset / row_height).floor().max(0.0) as usize;
        let last_row = ((self.offset + self.height.max(row_height)) / row_height).ceil() as usize;
        let start = first_row.saturating_sub(ROW_MARGIN) * self.columns;
        let end = ((last_row + ROW_MARGIN) * self.columns).min(self.series.len());
        start.min(end)..end
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let weak = Rc::downgrade(app);
    window.on_series_columns_changed(move |columns| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_series() else { return };
        {
            let mut state = page.state.borrow_mut();
            let columns = columns.max(1) as usize;
            if state.columns == columns {
                return;
            }
            state.columns = columns;
            state.rebuild_rows();
        }
        update_visible(&app, &page);
    });

    let weak = Rc::downgrade(app);
    window.on_series_viewport_changed(move |offset, height| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_series() else { return };
        {
            let mut state = page.state.borrow_mut();
            state.offset = offset;
            state.height = height;
        }
        update_visible(&app, &page);
    });

    let weak = Rc::downgrade(app);
    window.on_open_serie(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_series() else { return };
        let id = id as i64;
        let title = page
            .state
            .borrow()
            .get(id)
            .map(|serie| serie.title.clone())
            .unwrap_or_default();
        app.open_page(Page::Chapters(ChaptersPage::new(&app, id, title)));
    });
}

/// Binds the page to the series view and puts its scroll position back; loads the series the first time.
pub fn opened(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let window = app.window();
    let first = {
        let mut state = page.state.borrow_mut();
        window.set_serie_rows(ModelRc::from(state.rows.clone()));
        window.set_series_status(state.status.as_str().into());
        let columns = window.get_series_columns().max(1) as usize;
        if state.columns != columns {
            state.columns = columns;
            state.rebuild_rows();
        }
        window.set_series_viewport_y(state.scroll);
        state.offset = -state.scroll;
        matches!(state.load, Load::NotStarted)
    };
    if first {
        load(app, page);
    } else {
        update_visible(app, page);
    }
}

/// Saves the scroll position and keeps only the posters on screen, so coming back shows them at once.
pub fn closed(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let window = app.window();
    let mut state = page.state.borrow_mut();
    state.scroll = window.get_series_viewport_y();
    let wanted = state.wanted(window.get_series_row_height());
    let on_screen = |state: &SeriesState, id: i64| state.positions.get(&id).is_some_and(|p| wanted.contains(p));
    let released: Vec<i64> = state
        .posters
        .iter()
        .filter(|(id, poster)| match poster {
            Poster::Loading(_) => true,
            Poster::Loaded { .. } => !on_screen(&state, **id),
            Poster::Missing | Poster::Failed => false,
        })
        .map(|(id, _)| *id)
        .collect();
    for id in released {
        if let Some(Poster::Loading(cancel)) = state.posters.remove(&id) {
            cancel.store(true, Ordering::Relaxed);
        }
        state.refresh_card(id);
    }
}

fn set_status(app: &Rc<App>, page: &Rc<SeriesPage>, status: String) {
    if is_current(app, page) {
        app.window().set_series_status(status.as_str().into());
    }
    page.state.borrow_mut().status = status;
}

/// Builds the grid from the store, or asks it for the series; `SeriesLoaded` builds it then.
fn load(app: &Rc<App>, page: &Rc<SeriesPage>) {
    page.state.borrow_mut().load = Load::Loading;
    match app.store().series() {
        Some(_) => build(app, page),
        None => {
            if page.state.borrow().series.is_empty() {
                set_status(app, page, "Loading".into());
            }
            app.store().ensure_series(app);
        }
    }
}

fn entry(serie: &SerieDto) -> SerieEntry {
    SerieEntry {
        id: serie.id,
        title: serie.title.clone(),
        chapter_count: serie.chapter_count,
    }
}

/// The order of the grid.
fn sort_key(entry: &SerieEntry) -> String {
    entry.title.to_lowercase()
}

fn build(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let Some(series) = app.store().series() else { return };
    let empty = {
        let mut state = page.state.borrow_mut();
        state.series = series.iter().map(|serie| entry(serie)).collect();
        state.load = Load::Done;
        state.sort();
        state.series.is_empty()
    };
    set_status(app, page, if empty { "NoSeries".into() } else { String::new() });
    if is_current(app, page) {
        update_visible(app, page);
    }
}

fn is_current(app: &Rc<App>, page: &Rc<SeriesPage>) -> bool {
    app.current_series().is_some_and(|current| Rc::ptr_eq(&current, page))
}

/// Follows the store: the series as they are loaded, created, renamed and removed, and their posters.
fn changed(app: &Rc<App>, page: &Rc<SeriesPage>, change: &Change) {
    let state = page.state.borrow().load;
    let done = state == Load::Done;
    match change {
        Change::Resync => {
            // The grid stays as it is until the series come back.
            page.state.borrow_mut().load = Load::NotStarted;
            if is_current(app, page) {
                load(app, page);
            }
        }
        Change::SeriesLoaded if state == Load::Loading => build(app, page),
        Change::SeriesFailed(key) if state == Load::Loading => {
            page.state.borrow_mut().load = Load::NotStarted;
            set_status(app, page, key.clone());
        }
        Change::Serie(id) if done => {
            let Some(serie) = app.store().serie(*id) else { return };
            let empty_before = page.state.borrow().series.is_empty();
            page.state.borrow_mut().upsert(entry(&serie));
            if empty_before {
                set_status(app, page, String::new());
            }
            if is_current(app, page) {
                update_visible(app, page);
            }
        }
        Change::SerieRemoved(id) if done => {
            let empty = page.state.borrow_mut().remove(*id);
            if empty {
                set_status(app, page, "NoSeries".into());
            }
            if is_current(app, page) {
                update_visible(app, page);
            }
        }
        Change::Poster(id) => {
            {
                let mut state = page.state.borrow_mut();
                if let Some(Poster::Loading(cancel)) = state.posters.remove(id) {
                    cancel.store(true, Ordering::Relaxed);
                }
                state.refresh_card(*id);
            }
            if is_current(app, page) {
                update_visible(app, page);
            }
        }
        _ => {}
    }
}

/// Loads the posters of the series around the screen, cancels the ones that scrolled away and drops the oldest.
fn update_visible(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let Some(api) = app.api() else { return };
    let window = app.window();
    let scale = window.window().scale_factor();
    let metrics = window.global::<CardMetrics>();
    let card_width = (metrics.get_width() * scale).round() as u32;
    let card_height = (metrics.get_poster_height() * scale).round() as u32;

    let mut state = page.state.borrow_mut();
    let wanted = state.wanted(window.get_series_row_height());
    state.tick += 1;
    let tick = state.tick;

    let wanted_ids: Vec<i64> = state.series[wanted.clone()].iter().map(|serie| serie.id).collect();
    let mut to_load = Vec::new();
    for &id in &wanted_ids {
        match state.posters.get_mut(&id) {
            Some(Poster::Loaded { seen, .. }) => *seen = tick,
            Some(_) => {}
            None => to_load.push(id),
        }
    }

    let is_wanted = |state: &SeriesState, id: i64| state.positions.get(&id).is_some_and(|p| wanted.contains(p));
    let canceled: Vec<i64> = state
        .posters
        .iter()
        .filter(|(id, poster)| matches!(poster, Poster::Loading(_)) && !is_wanted(&state, **id))
        .map(|(id, _)| *id)
        .collect();
    for id in canceled {
        if let Some(Poster::Loading(cancel)) = state.posters.remove(&id) {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    let loaded = state
        .posters
        .values()
        .filter(|p| matches!(p, Poster::Loaded { .. }))
        .count();
    if loaded > MAX_POSTERS {
        let mut evictable: Vec<(u64, i64)> = state
            .posters
            .iter()
            .filter_map(|(id, poster)| match poster {
                Poster::Loaded { seen, .. } if *seen != tick => Some((*seen, *id)),
                _ => None,
            })
            .collect();
        evictable.sort_unstable();
        for (_, id) in evictable.into_iter().take(loaded - MAX_POSTERS) {
            state.posters.remove(&id);
            state.refresh_card(id);
        }
    }

    for id in to_load {
        let cancel = Arc::new(AtomicBool::new(false));
        state.posters.insert(id, Poster::Loading(cancel.clone()));
        let api = api.clone();
        let app = app.clone();
        let page = Rc::downgrade(page);
        App::spawn(async move {
            let result = background(async move {
                let Ok(_permit) = poster_permits().acquire_owned().await else {
                    return PosterResult::Canceled;
                };
                if cancel.load(Ordering::Relaxed) {
                    return PosterResult::Canceled;
                }
                match api.serie_poster(id).await {
                    Ok(Some(bytes)) => match compute(move || decode_to_cover(&bytes, card_width, card_height)).await {
                        Ok(pixels) => PosterResult::Loaded(pixels),
                        Err(error) => {
                            tracing::warn!(serie = id, error = error.0, "unreadable poster");
                            PosterResult::Failed(None)
                        }
                    },
                    Ok(None) => PosterResult::Missing,
                    Err(error) => PosterResult::Failed(Some(error)),
                }
            })
            .await;
            poster_loaded(&app, &page, id, result);
        });
    }
}

fn poster_loaded(app: &Rc<App>, page: &Weak<SeriesPage>, id: i64, result: PosterResult) {
    let Some(page) = page.upgrade() else { return };
    let mut state = page.state.borrow_mut();
    if !matches!(state.posters.get(&id), Some(Poster::Loading(_))) {
        return;
    }
    match result {
        PosterResult::Loaded(pixels) => {
            let seen = state.tick;
            state.posters.insert(
                id,
                Poster::Loaded {
                    image: pixels.into_image(),
                    seen,
                },
            );
            state.refresh_card(id);
        }
        PosterResult::Missing => {
            state.posters.insert(id, Poster::Missing);
        }
        PosterResult::Canceled => {
            state.posters.remove(&id);
        }
        PosterResult::Failed(error) => {
            state.posters.insert(id, Poster::Failed);
            if let Some(error) = error {
                drop(state);
                app.failed(&error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use slint::Model;

    use super::{SerieEntry, SeriesState};

    fn entry(id: i64, title: &str) -> SerieEntry {
        SerieEntry {
            id,
            title: title.into(),
            chapter_count: 0,
        }
    }

    fn titles(state: &SeriesState) -> Vec<String> {
        state
            .row_models
            .iter()
            .flat_map(|row| row.iter().map(|card| card.title.to_string()).collect::<Vec<_>>())
            .collect()
    }

    fn grid() -> SeriesState {
        let mut state = SeriesState {
            columns: 2,
            series: vec![entry(1, "Alpha"), entry(2, "Beta"), entry(3, "Gamma")],
            ..SeriesState::default()
        };
        state.sort();
        state
    }

    #[test]
    fn a_rename_in_place_updates_its_card() {
        let mut state = grid();
        state.upsert(entry(2, "Bravo"));
        assert_eq!(titles(&state), ["Alpha", "Bravo", "Gamma"]);
        assert_eq!(state.get(2).unwrap().title, "Bravo");
    }

    #[test]
    fn a_rename_moves_the_serie_to_its_place() {
        let mut state = grid();
        state.upsert(entry(1, "Zeta"));
        assert_eq!(titles(&state), ["Beta", "Gamma", "Zeta"]);
        assert_eq!(state.positions[&1], 2);
        assert_eq!(state.rows.row_count(), 2);
    }

    #[test]
    fn created_and_removed_series_follow() {
        let mut state = grid();
        state.upsert(entry(4, "Delta"));
        assert_eq!(titles(&state), ["Alpha", "Beta", "Delta", "Gamma"]);
        assert!(!state.remove(2));
        assert_eq!(titles(&state), ["Alpha", "Delta", "Gamma"]);
        assert_eq!(state.positions[&3], 2);
    }
}
