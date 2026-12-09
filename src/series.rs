//! The series grid. Rows are virtualized by the list; posters are fetched for the rows on screen (and a few around),
//! decoded at card size, and dropped again past `MAX_POSTERS`, least recently seen first.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::api::ApiError;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::App;
use crate::chapters::ChaptersPage;
use crate::images::{Pixels, decode_to_cover};
use crate::navigation::Page;
use crate::runtime::{background, compute, poster_permits};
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
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            state: RefCell::default(),
        })
    }
}

#[derive(Default)]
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
        app.open_page(Page::Chapters(ChaptersPage::new(id, title)));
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
    if app.current_series().is_some_and(|current| Rc::ptr_eq(&current, page)) {
        app.window().set_series_status(status.as_str().into());
    }
    page.state.borrow_mut().status = status;
}

fn load(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let Some(api) = app.api() else { return };
    page.state.borrow_mut().load = Load::Loading;
    set_status(app, page, "Loading…".into());

    let app = app.clone();
    let weak = Rc::downgrade(page);
    App::spawn(async move {
        let result = background(async move {
            let ids = api.serie_ids().await?;
            api.series(&ids).await
        })
        .await;
        let Some(page) = weak.upgrade() else { return };
        let series = match result {
            Ok(series) => series,
            Err(error) => {
                page.state.borrow_mut().load = Load::NotStarted;
                let text = app.failed(&error);
                set_status(&app, &page, text);
                return;
            }
        };
        let empty = {
            let mut state = page.state.borrow_mut();
            let mut series: Vec<SerieEntry> = series
                .into_iter()
                .map(|serie| SerieEntry {
                    id: serie.id,
                    title: serie.title,
                    chapter_count: serie.chapter_count,
                })
                .collect();
            series.sort_by_cached_key(|serie| serie.title.to_lowercase());
            state.positions = series
                .iter()
                .enumerate()
                .map(|(position, serie)| (serie.id, position))
                .collect();
            state.series = series;
            state.load = Load::Done;
            state.rebuild_rows();
            state.series.is_empty()
        };
        set_status(&app, &page, if empty { "No series yet.".into() } else { String::new() });
        if app.current_series().is_some_and(|current| Rc::ptr_eq(&current, &page)) {
            update_visible(&app, &page);
        }
    });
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
