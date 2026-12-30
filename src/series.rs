//! The series grid of a library or category tab, filtered and sorted by its [`Filter`]. Rows are virtualized by the list;
//! posters are fetched for the rows on screen (and a few around), decoded at card size, and dropped again past
//! `MAX_POSTERS`, least recently seen first.

use std::cell::{RefCell, RefMut};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use manax_library::dto::read::SerieProgressDto;
use manax_library::dto::serie::SerieDto;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Pictured, Slot, Slots};
use crate::filter::Filter;
use crate::filter_memory::SharedFilter;
use crate::home_rating::HomeLimit;
use crate::selection::Selection;
use crate::store::Change;
use crate::ui_int::{from_ui, to_ui};
use crate::{AppWindow, BrowseData, CardMetrics, SerieCard, SerieRow};

const MAX_POSTERS: usize = 600;
/// Rows above and below the screen whose posters are loaded too.
const ROW_MARGIN: usize = 2;

#[derive(PartialEq)]
pub struct SerieEntry {
    pub id: i64,
    pub title: String,
    pub chapter_count: i32,
}

pub struct Cover {
    image: slint::Image,
    /// The tick it was last around the screen.
    seen: u64,
}

/// The series a grid holds.
#[derive(PartialEq)]
pub enum Source {
    /// Every serie, in a library or not.
    All,
    Library(i64),
    /// The series of a category of the user.
    Category(HashSet<i64>),
}

impl Source {
    /// `limit` is that of the home page, which the categories page does not follow.
    fn holds(&self, serie: &SerieDto, limit: &HomeLimit) -> bool {
        match self {
            Source::All => limit.shows(serie),
            Source::Library(id) => serie.library_id == Some(*id) && limit.shows(serie),
            Source::Category(ids) => ids.contains(&serie.id),
        }
    }
}

/// The grid of one library or category. Each one has its own list, posters and scroll position; its filter is one of
/// `App::filters`.
pub struct SeriesPage {
    source: RefCell<Source>,
    filter: RefCell<SharedFilter>,
    state: RefCell<SeriesState>,
}

impl SeriesPage {
    /// Follows the store as long as it lives.
    pub fn new(source: Source, filter: SharedFilter) -> Rc<Self> {
        Rc::new(Self {
            source: RefCell::new(source),
            filter: RefCell::new(filter),
            state: RefCell::default(),
        })
    }

    /// The filter of the grid; [`refilter`] applies a change to it.
    pub fn with_filter<R>(&self, work: impl FnOnce(&mut Filter) -> R) -> R {
        let filter = self.filter.borrow().clone();
        work(&mut filter.borrow_mut())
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
    /// The filter the series shown passed.
    applied: Filter,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    series: Vec<SerieEntry>,
    positions: HashMap<i64, usize>,
    rows: Rc<VecModel<SerieRow>>,
    row_models: Vec<Rc<VecModel<SerieCard>>>,
    columns: usize,
    offset: f32,
    height: f32,
    posters: Slots<Cover>,
    tick: u64,
    /// The width the posters were decoded at, in physical pixels.
    poster_width: u32,
    /// The series of the source, before the filter.
    total: usize,
    /// How far the user is in the series they started, by serie.
    progress: Rc<HashMap<i64, SerieProgressDto>>,
    selection: Selection,
}

impl Default for SeriesState {
    fn default() -> Self {
        Self {
            load: Load::NotStarted,
            status: String::new(),
            applied: Filter::default(),
            scroll: 0.0,
            series: Vec::new(),
            positions: HashMap::new(),
            rows: Rc::new(VecModel::default()),
            row_models: Vec::new(),
            columns: 1,
            offset: 0.0,
            height: 0.0,
            posters: Slots::default(),
            tick: 0,
            poster_width: 0,
            total: 0,
            progress: Rc::default(),
            selection: Selection::default(),
        }
    }
}

impl SeriesState {
    fn card(&self, position: usize) -> SerieCard {
        let serie = &self.series[position];
        let (unread, progress, finished) = marks(self.progress.get(&serie.id));
        SerieCard {
            id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            chapter_count: serie.chapter_count,
            unread,
            progress,
            finished,
            selected: self.selection.contains(serie.id),
            poster: self
                .posters
                .get(Picture::Poster(serie.id))
                .map(|cover| cover.image.clone())
                .unwrap_or_default(),
        }
    }

    /// Shows these series, in this order. The rows are rebuilt only when the series or their order change;
    /// otherwise the changed cards are.
    fn show(&mut self, series: Vec<SerieEntry>) {
        let same_places =
            self.series.len() == series.len() && self.series.iter().zip(&series).all(|(a, b)| a.id == b.id);
        if same_places {
            let changed: Vec<i64> = self
                .series
                .iter()
                .zip(&series)
                .filter(|(a, b)| a != b)
                .map(|(a, _)| a.id)
                .collect();
            self.series = series;
            for id in changed {
                self.refresh_card(id);
            }
            return;
        }
        self.series = series;
        self.positions = self
            .series
            .iter()
            .enumerate()
            .map(|(position, serie)| (serie.id, position))
            .collect();
        self.rebuild_rows();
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

    /// Changes the selection among the series shown, and redraws the covers that changed.
    fn select(&mut self, change: impl FnOnce(&mut Selection, &[i64])) {
        let shown: Vec<i64> = self.series.iter().map(|serie| serie.id).collect();
        let before: Vec<bool> = shown.iter().map(|id| self.selection.contains(*id)).collect();
        change(&mut self.selection, &shown);
        for (id, was) in shown.into_iter().zip(before) {
            if self.selection.contains(id) != was {
                self.refresh_card(id);
            }
        }
    }

    /// Forgets every poster, to load them again.
    fn drop_posters(&mut self) {
        self.posters.clear();
        for position in 0..self.series.len() {
            self.refresh_card(self.series[position].id);
        }
    }

    /// The positions of the series on screen, with `ROW_MARGIN` rows around.
    fn wanted(&self, row_height: f32) -> std::ops::Range<usize> {
        if self.series.is_empty() || row_height <= 0.0 {
            return 0..0;
        }
        // A float `as` an integer saturates (NaN gives 0), so a scroll past either end stays in range.
        let first_row = (self.offset / row_height).floor().max(0.0) as usize;
        let last_row = ((self.offset + self.height.max(row_height)) / row_height).ceil() as usize;
        let start = first_row.saturating_sub(ROW_MARGIN) * self.columns;
        let end = ((last_row + ROW_MARGIN) * self.columns).min(self.series.len());
        start.min(end)..end
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.on_series_columns_changed(bind!(app, |app, columns| {
        let Some(page) = app.current_series() else { return };
        {
            let mut state = page.state.borrow_mut();
            let columns = from_ui::<usize>(columns.max(1));
            if state.columns == columns {
                return;
            }
            state.columns = columns;
            state.rebuild_rows();
        }
        update_visible(&app, &page);
    }));

    window.on_series_viewport_changed(bind!(app, |app, offset, height| {
        let Some(page) = app.current_series() else { return };
        {
            let mut state = page.state.borrow_mut();
            state.offset = offset;
            state.height = height;
        }
        update_visible(&app, &page);
    }));
}

/// Binds the page to the series view and puts its scroll position back; loads the series the first time.
pub fn opened(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let window = app.window();
    {
        let mut state = page.state.borrow_mut();
        window.set_serie_rows(ModelRc::from(state.rows.clone()));
        window.set_series_status(state.status.as_str().into());
        show_counts(app, &state);
        show_selection(app, &state);
        let columns = from_ui::<usize>(window.get_series_columns().max(1));
        if state.columns != columns {
            state.columns = columns;
            state.rebuild_rows();
        }
        window.set_series_viewport_y(state.scroll);
        state.offset = -state.scroll;
        // The list reports its height only when it changes, and every grid shares it: a page bound for the first
        // time would load a single screen row.
        state.height = window.get_series_viewport_height();
    }
    load_shown(app, page);
}

/// Loads what the grid on screen lacks: its series, how far the user is in them, the posters.
pub fn load_shown(app: &Rc<App>, page: &Rc<SeriesPage>) {
    if page.state.borrow().load == Load::NotStarted {
        load(app, page);
    } else {
        app.store().ensure_progress(app);
    }
    update_visible(app, page);
}

/// Saves the scroll position and keeps only the posters on screen, so coming back shows them at once.
pub fn closed(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let window = app.window();
    let mut state = page.state.borrow_mut();
    state.scroll = window.get_series_viewport_y();
    // Leaving a tab leaves its selection.
    state.select(|selection, _| selection.leave());
    show_selection(app, &state);
    let wanted = state.wanted(window.get_series_row_height());
    let state = &mut *state;
    let mut released = Vec::new();
    state.posters.release(|picture, slot| {
        let Picture::Poster(id) = picture else { return true };
        let kept = match slot {
            Slot::Loading(_) => false,
            Slot::Loaded(_) => state.positions.get(&id).is_some_and(|p| wanted.contains(p)),
            Slot::Missing | Slot::Failed => true,
        };
        if !kept {
            released.push(id);
        }
        kept
    });
    for id in released {
        state.refresh_card(id);
    }
}

/// What a cover shows of a serie: the chapters not finished, the part finished and whether all are; nothing for a
/// serie not started or without chapters.
fn marks(progress: Option<&SerieProgressDto>) -> (i32, f32, bool) {
    match progress {
        Some(progress) if progress.chapters > 0 => {
            let finished = progress.finished >= progress.chapters;
            let unread = if finished {
                0
            } else {
                progress.chapters - progress.finished
            };
            (
                to_ui(unread),
                (progress.finished as f32 / progress.chapters as f32).min(1.0),
                finished,
            )
        }
        _ => (0, 0.0, false),
    }
}

/// Marks the covers with how far the user is in their series, as the store holds it.
fn show_progress(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let Some(progress) = app.store().progress() else { return };
    let mut state = page.state.borrow_mut();
    if Rc::ptr_eq(&state.progress, &progress) {
        return;
    }
    state.progress = progress;
    let ids: Vec<i64> = state.series.iter().map(|serie| serie.id).collect();
    for id in ids {
        state.refresh_card(id);
    }
}

/// How many series pass the filter, of all those of the tab.
fn show_counts(app: &Rc<App>, state: &SeriesState) {
    let window = app.window();
    let data = window.global::<BrowseData>();
    data.set_shown_count(to_ui(state.series.len()));
    data.set_total_count(to_ui(state.total));
}

/// Whether the grid is in selection mode, and how many series are selected.
fn show_selection(app: &Rc<App>, state: &SeriesState) {
    let window = app.window();
    let data = window.global::<BrowseData>();
    data.set_selecting(state.selection.is_active());
    data.set_selected_count(to_ui(state.selection.count()));
}

fn select(app: &Rc<App>, page: &Rc<SeriesPage>, change: impl FnOnce(&mut Selection, &[i64])) {
    let mut state = page.state.borrow_mut();
    state.select(change);
    show_selection(app, &state);
}

pub fn set_selecting(app: &Rc<App>, page: &Rc<SeriesPage>, on: bool) {
    select(app, page, |selection, _| match on {
        true => selection.start(),
        false => selection.leave(),
    });
}

/// Selects a serie, or every serie up to it with `range`.
pub fn pick(app: &Rc<App>, page: &Rc<SeriesPage>, id: i64, range: bool) {
    select(app, page, |selection, shown| selection.pick(shown, id, range));
}

/// Selects every serie passing the filter, on screen or not.
pub fn select_all(app: &Rc<App>, page: &Rc<SeriesPage>) {
    select(app, page, Selection::select_all);
}

/// The id and title of each serie selected, in the order shown.
pub fn selected(page: &Rc<SeriesPage>) -> Vec<(i64, String)> {
    let state = page.state.borrow();
    state
        .series
        .iter()
        .filter(|serie| state.selection.contains(serie.id))
        .map(|serie| (serie.id, serie.title.clone()))
        .collect()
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
    app.store().ensure_progress(app);
    show_progress(app, page);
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

/// Fills the grid with the series of the library passing the filter, in its order.
fn build(app: &Rc<App>, page: &Rc<SeriesPage>) {
    let Some(mut series) = app.store().series() else { return };
    let limit = HomeLimit::of(app);
    series.retain(|serie| page.source.borrow().holds(serie, &limit));
    let empty = series.is_empty();
    {
        let mut state = page.state.borrow_mut();
        state.total = series.len();
        state.applied = page.with_filter(|filter| filter.clone());
        let entries = state
            .applied
            .apply(series)
            .into_iter()
            .map(|serie| SerieEntry {
                id: serie.id,
                title: serie.title.clone(),
                chapter_count: serie.chapter_count,
            })
            .collect();
        state.load = Load::Done;
        state.show(entries);
        let SeriesState {
            selection, positions, ..
        } = &mut *state;
        selection.retain(|id| positions.contains_key(&id));
        if is_current(app, page) {
            show_counts(app, &state);
            show_selection(app, &state);
        }
    }
    set_status(app, page, if empty { "NoSeries".into() } else { String::new() });
    if is_current(app, page) {
        update_visible(app, page);
    }
}

/// Holds these series from now on.
pub fn set_source(app: &Rc<App>, page: &Rc<SeriesPage>, source: Source) {
    if *page.source.borrow() == source {
        return;
    }
    *page.source.borrow_mut() = source;
    refilter(app, page);
}

/// Takes this filter, before the grid is shown: another than the one it was last shown with shows it from the top.
pub fn use_filter(app: &Rc<App>, page: &Rc<SeriesPage>, filter: SharedFilter) {
    let same = *filter.borrow() == page.state.borrow().applied;
    *page.filter.borrow_mut() = filter;
    if same {
        return;
    }
    {
        let mut state = page.state.borrow_mut();
        state.scroll = 0.0;
        state.offset = 0.0;
    }
    refilter(app, page);
}

/// Applies a change of the filter.
pub fn refilter(app: &Rc<App>, page: &Rc<SeriesPage>) {
    if page.state.borrow().load == Load::Done {
        build(app, page);
    }
}

fn is_current(app: &Rc<App>, page: &Rc<SeriesPage>) -> bool {
    app.current_series().is_some_and(|current| Rc::ptr_eq(&current, page))
}

/// Told of every change by the page: the series as they are loaded, created, renamed and removed, and their posters.
/// The page loads the grid on screen again itself ([`load_shown`]).
pub fn changed(app: &Rc<App>, page: &Rc<SeriesPage>, change: &Change) {
    artwork::changed(app, page, change);
    let state = page.state.borrow().load;
    let done = state == Load::Done;
    match change {
        Change::Resync => {
            let mut state = page.state.borrow_mut();
            // The grid stays as it is until the series come back, without its posters.
            state.drop_posters();
            state.load = Load::NotStarted;
        }
        Change::SeriesLoaded if state == Load::Loading => build(app, page),
        Change::SeriesFailed(key) if state == Load::Loading => {
            page.state.borrow_mut().load = Load::NotStarted;
            set_status(app, page, key.clone());
        }
        Change::Serie(_) | Change::SerieRemoved(_) if done => build(app, page),
        Change::Progress => show_progress(app, page),
        _ => {}
    }
}

/// Loads the posters of the series around the screen, cancels the ones that scrolled away and drops the oldest.
fn update_visible(app: &Rc<App>, page: &Rc<SeriesPage>) {
    if app.api().is_none() {
        return;
    }
    let window = app.window();
    let scale = window.window().scale_factor();
    let metrics = window.global::<CardMetrics>();
    // Decoded at the widest a card gets.
    let card_width = (metrics.get_max_width() * scale).round() as u32;
    let card_height = card_width * 3 / 2;

    let on_screen: Vec<Picture>;
    {
        let mut state = page.state.borrow_mut();
        if state.poster_width != card_width {
            state.drop_posters();
            state.poster_width = card_width;
        }
        let wanted = state.wanted(window.get_series_row_height());
        state.tick += 1;
        let tick = state.tick;

        let state = &mut *state;
        on_screen = state.series[wanted.clone()]
            .iter()
            .map(|serie| Picture::Poster(serie.id))
            .collect();
        for &picture in &on_screen {
            if let Some(cover) = state.posters.get_mut(picture) {
                cover.seen = tick;
            }
        }

        // Those that scrolled away.
        state.posters.retain(|picture, slot| {
            let Picture::Poster(id) = picture else { return true };
            !matches!(slot, Slot::Loading(_)) || state.positions.get(&id).is_some_and(|p| wanted.contains(p))
        });

        let loaded = state.posters.loaded().count();
        if loaded > MAX_POSTERS {
            let mut evictable: Vec<(u64, i64)> = state
                .posters
                .loaded()
                .filter_map(|(picture, cover)| match picture {
                    Picture::Poster(id) if cover.seen != tick => Some((cover.seen, id)),
                    _ => None,
                })
                .collect();
            evictable.sort_unstable();
            for (_, id) in evictable.into_iter().take(loaded - MAX_POSTERS) {
                state.posters.forget(Picture::Poster(id));
                state.refresh_card(id);
            }
        }
    }

    let decode = Decode::Cover(card_width, card_height);
    artwork::want(app, page, on_screen.into_iter().map(|picture| (picture, decode)));
}

impl Pictured for SeriesPage {
    type Kept = Cover;

    fn slots(&self) -> RefMut<'_, Slots<Cover>> {
        RefMut::map(self.state.borrow_mut(), |state| &mut state.posters)
    }

    fn keep(&self, image: slint::Image) -> Cover {
        Cover {
            image,
            seen: self.state.borrow().tick,
        }
    }

    fn show(_: &Rc<App>, page: &Rc<Self>, picture: Picture) {
        let Picture::Poster(id) = picture else { return };
        page.state.borrow().refresh_card(id);
    }
}

#[cfg(test)]
mod tests {
    use slint::Model;

    use manax_library::dto::read::SerieProgressDto;

    use super::{SerieEntry, SeriesState, Source, marks};
    use crate::home_rating::tests::{rated, up_to};

    #[test]
    fn the_maximum_of_the_home_page_leaves_the_categories_alone() {
        let (teen, adult) = (rated(Some(1)), rated(Some(2)));
        let limit = up_to(12);
        for source in [Source::All, Source::Library(1)] {
            assert!(source.holds(&teen, &limit) && !source.holds(&adult, &limit));
        }
        assert!(Source::Category([1].into()).holds(&adult, &limit));
    }

    #[test]
    fn a_cover_shows_the_chapters_left_or_a_check() {
        let progress = |chapters, finished| SerieProgressDto {
            serie_id: 1,
            chapters,
            finished,
        };
        assert_eq!(marks(None), (0, 0.0, false));
        assert_eq!(marks(Some(&progress(0, 0))), (0, 0.0, false));
        assert_eq!(marks(Some(&progress(4, 1))), (3, 0.25, false));
        assert_eq!(marks(Some(&progress(4, 0))), (4, 0.0, false));
        assert_eq!(marks(Some(&progress(4, 4))), (0, 1.0, true));
        assert_eq!(marks(Some(&progress(3, 5))), (0, 1.0, true));
    }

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
            ..SeriesState::default()
        };
        state.show(vec![entry(1, "Alpha"), entry(2, "Beta"), entry(3, "Gamma")]);
        state
    }

    #[test]
    fn a_change_in_place_keeps_the_rows() {
        let mut state = grid();
        let row = state.row_models[0].clone();
        state.show(vec![entry(1, "Alpha"), entry(2, "Bravo"), entry(3, "Gamma")]);
        assert_eq!(titles(&state), ["Alpha", "Bravo", "Gamma"]);
        assert!(std::rc::Rc::ptr_eq(&row, &state.row_models[0]));
    }

    #[test]
    fn a_new_order_rebuilds_the_rows() {
        let mut state = grid();
        state.show(vec![entry(3, "Gamma"), entry(1, "Alpha")]);
        assert_eq!(titles(&state), ["Gamma", "Alpha"]);
        assert_eq!(state.positions[&1], 1);
        assert!(!state.positions.contains_key(&2));
        assert_eq!(state.rows.row_count(), 1);
    }
}
