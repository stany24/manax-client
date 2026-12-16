//! The stats pages, with bars for charts and a column chart for the reads per day, week, month or year.
//! Loaded when the page is made. The days of the reads are in UTC: the client has no time zone database.

use std::cell::{RefCell, RefMut};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use manax_library::chrono::{Datelike, Days, Months, NaiveDate};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::rank::{RankDto, UserRankCreateDto};
use manax_library::dto::serie::SerieDto;
use manax_library::dto::stats::{ServerStatsDto, UserStatsDto};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Slots};
use crate::models::patch;
use crate::runtime::background;
use crate::store::{self, Change, Domain, Load, Stage};
use crate::ui_int::to_ui;
use crate::view::{self, View};
use crate::{AppWindow, CardMetrics, PeriodReads, ReadsSeries, StatRow, StatSerie, StatsData, Tier, notices};

/// The width of a poster of the tier list.
const TIER_POSTER_WIDTH: f32 = 64.0;
/// What `StatsData.move-serie` gets for the unranked series.
const UNRANKED: i64 = -1;

const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// What a stats page holds, until it is shown.
struct Loaded<T> {
    shown: bool,
    stats: Load<T>,
}

impl<T> Default for Loaded<T> {
    fn default() -> Self {
        Self {
            shown: false,
            stats: Load::default(),
        }
    }
}

pub struct UserStatsPage {
    state: RefCell<Loaded<UserStatsDto>>,
    ranks: Rc<VecModel<StatRow>>,
    tiers: Tiers,
}

/// The tier list: the series of each rank the user gave, and those without one.
#[derive(Default)]
struct Tiers {
    /// The rank the user gave each serie, by serie.
    given: RefCell<Load<HashMap<i64, i64>>>,
    rows: Rc<VecModel<Tier>>,
    /// The series of each rank, kept so that their rows are patched in place.
    series: RefCell<HashMap<i64, Rc<VecModel<StatSerie>>>>,
    unranked: Rc<VecModel<StatSerie>>,
    posters: RefCell<Slots<slint::Image>>,
}

pub struct ServerStatsPage {
    state: RefCell<Loaded<ServerStatsDto>>,
    libraries: Rc<VecModel<StatRow>>,
    never_read: Rc<VecModel<StatSerie>>,
    /// Of the never read series.
    posters: RefCell<Slots<slint::Image>>,
}

impl UserStatsPage {
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
            ranks: Rc::default(),
            tiers: Tiers::default(),
        });
        view::subscribe(app, &page);
        store::load_own(
            app,
            &page,
            |page| RefMut::map(page.state.borrow_mut(), |state| &mut state.stats),
            |stats| stats.start(false),
            |api| async move { api.my_stats().await },
            |app, page| render_user(page, app),
        );
        page
    }
}

impl ServerStatsPage {
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
            libraries: Rc::default(),
            never_read: Rc::default(),
            posters: RefCell::default(),
        });
        view::subscribe(app, &page);
        page
    }
}

/// Fetches the server stats and asks for the series their never-read list is made of.
fn load_server(app: &Rc<App>, page: &Rc<ServerStatsPage>) {
    // Their posters are only asked for the series the store knows.
    app.store().ensure_series(app);
    store::load_own(
        app,
        page,
        |page| RefMut::map(page.state.borrow_mut(), |state| &mut state.stats),
        Load::refresh,
        |api| async move { api.server_stats().await },
        |app, page| render_server(page, app),
    );
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.global::<StatsData>().on_open_serie(bind!(app, |app, id| {
        app.window().invoke_open_serie(id);
    }));
    window
        .global::<StatsData>()
        .on_move_serie(bind!(app, |app, serie_id, rank_id| {
            if let Some(crate::navigation::Page::UserStats(page)) = app.current_page() {
                move_serie(&app, &page, i64::from(serie_id), i64::from(rank_id));
            }
        }));
}

pub fn user_opened(app: &Rc<App>, page: &Rc<UserStatsPage>) {
    page.state.borrow_mut().shown = true;
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_ranks(ModelRc::from(page.ranks.clone()));
    data.set_tiers(ModelRc::from(page.tiers.rows.clone()));
    data.set_unranked(ModelRc::from(page.tiers.unranked.clone()));
    data.set_dragged(-1);
    data.set_drop_target(-2);
    // The serie page may have changed the ranks given meanwhile: `load` asks again.
    view::open(app, page);
}

pub fn user_closed(page: &Rc<UserStatsPage>) {
    page.state.borrow_mut().shown = false;
    // Posters are released; the response cache gives them back.
    let tiers = &page.tiers;
    tiers.posters.borrow_mut().clear();
    tiers.series.borrow_mut().clear();
    tiers.rows.set_vec(Vec::new());
    tiers.unranked.set_vec(Vec::new());
}

impl View for UserStatsPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, page: &Rc<Self>) {
        load_tiers(app, page);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::Catalog(Domain::Ranks)
                | Change::CatalogFailed(Domain::Ranks, _)
                | Change::SeriesLoaded
                | Change::SeriesFailed(_)
                | Change::Serie(_)
                | Change::SerieRemoved(_)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        show_ranks(app);
        render_user(page, app);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        let forgotten = page.tiers.posters.borrow_mut().invalidate(change);
        // Missing again: the render fetches it.
        if forgotten && matches!(change, Change::Poster(_)) {
            render_user(page, app);
        }
    }
}

impl View for ServerStatsPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, page: &Rc<Self>) {
        load_server(app, page);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::SeriesLoaded | Change::Serie(_) | Change::SerieRemoved(_)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render_server(page, app);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        let forgotten = page.posters.borrow_mut().invalidate(change);
        // Missing again: the render fetches it.
        if forgotten && matches!(change, Change::Poster(_)) {
            render_server(page, app);
        }
    }
}

/// Whether the tier list is offered: the ranks feature is on and the user may read them.
fn tiers_allowed(app: &App) -> bool {
    app.store().allows(Permission::ReadRanks)
}

/// Loads the ranks, the series and the ranks the user gave them.
fn load_tiers(app: &Rc<App>, page: &Rc<UserStatsPage>) {
    if !tiers_allowed(app) {
        return;
    }
    app.store().ensure_ranks(app);
    app.store().ensure_series(app);
    store::load_own(
        app,
        page,
        |page| page.tiers.given.borrow_mut(),
        Load::refresh,
        |api| async move {
            let given = api.my_ranks().await?;
            Ok(given.iter().map(|rank| (rank.serie_id, rank.rank_id)).collect())
        },
        |app, page| render_user(page, app),
    );
}

/// Gives the serie the rank dropped on, or none, at once; put back as it was when the server refuses.
fn move_serie(app: &Rc<App>, page: &Rc<UserStatsPage>, serie_id: i64, rank_id: i64) {
    let Some(api) = app.api() else { return };
    let before = {
        let mut given = page.tiers.given.borrow_mut();
        let Some(given) = given.value_mut() else { return };
        let before = given.get(&serie_id).copied();
        if before == Some(rank_id) || (before.is_none() && rank_id == UNRANKED) {
            return;
        }
        if rank_id == UNRANKED {
            given.remove(&serie_id);
        } else {
            given.insert(serie_id, rank_id);
        }
        before
    };
    render_user(page, app);
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let result = background(async move {
            if rank_id == UNRANKED {
                api.remove_my_rank(serie_id).await
            } else {
                api.set_my_rank(&UserRankCreateDto { serie_id, rank_id }).await
            }
        })
        .await;
        let Err(error) = result else { return };
        let key = app.failed(&error);
        notices::show(&app, &key);
        if let Some(given) = page.tiers.given.borrow_mut().value_mut()
            && given.get(&serie_id).copied().unwrap_or(UNRANKED) == rank_id
        {
            match before {
                Some(before) => given.insert(serie_id, before),
                None => given.remove(&serie_id),
            };
        }
        render_user(&page, &app);
    });
}

pub fn server_opened(app: &Rc<App>, page: &Rc<ServerStatsPage>) {
    page.state.borrow_mut().shown = true;
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_libraries(ModelRc::from(page.libraries.clone()));
    data.set_never_read(ModelRc::from(page.never_read.clone()));
    view::open(app, page);
}

pub fn server_closed(page: &Rc<ServerStatsPage>) {
    page.state.borrow_mut().shown = false;
    // Posters are released; the response cache gives them back.
    page.posters.borrow_mut().clear();
    page.never_read.set_vec(Vec::new());
}

/// The ranks card and the tier list follow the ranks feature.
fn show_ranks(app: &Rc<App>) {
    let on = app.store().feature(FeatureType::Ranks);
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_show_ranks(on);
    data.set_show_tiers(tiers_allowed(app));
    data.set_can_rank(tiers_allowed(app) && app.store().allows(Permission::SetMyRank));
}

fn render_user(page: &Rc<UserStatsPage>, app: &Rc<App>) {
    let state = page.state.borrow();
    if !state.shown {
        return;
    }
    render_tiers(page, app);
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_status(state.stats.stage().status(|_| "").into());
    let Some(stats) = state.stats.value() else { return };
    data.set_series_completed(to_ui(stats.series_completed));
    data.set_series_in_progress(to_ui(stats.series_in_progress));
    data.set_series_remaining(to_ui(stats.series_remaining()));
    data.set_chapters_read(to_ui(stats.chapters_read));
    data.set_chapters_remaining(to_ui(stats.chapters_remaining()));

    // From the ranks given once known, so that the tier list's changes show.
    let counts = match (app.store().ranks(), page.tiers.given.borrow().value()) {
        (Some(ranks), Some(given)) => distribution(&ranks, given),
        _ => {
            let mut ranks: Vec<_> = stats.ranks.iter().collect();
            ranks.sort_by_key(|count| (count.rank.value, count.rank.id));
            ranks
                .iter()
                .map(|count| (count.rank.name.clone(), i64::from(count.count)))
                .collect()
        }
    };
    patch(&page.ranks, bars(&counts), |row| row.label.clone());
    let series: Vec<ReadsSeries> = Period::ALL.iter().map(|period| reads_series(stats, *period)).collect();
    // The top goes back to its default for the period shown.
    let period = usize::try_from(data.get_reads_period())
        .unwrap_or(0)
        .min(series.len() - 1);
    data.set_reads_cap(series[period].default_cap);
    data.set_reads(ModelRc::new(VecModel::from(series)));
}

/// The series per rank given, lowest rank first, ranks given no serie left out (as the server counts them).
fn distribution(ranks: &[Rc<RankDto>], given: &HashMap<i64, i64>) -> Vec<(String, i64)> {
    let mut ranks: Vec<&RankDto> = ranks.iter().map(|rank| &**rank).collect();
    ranks.sort_by_key(|rank| (rank.value, rank.id));
    ranks
        .iter()
        .map(|rank| {
            let count = given.values().filter(|id| **id == rank.id).count();
            (rank.name.clone(), i64::try_from(count).unwrap_or(i64::MAX))
        })
        .filter(|(_, count)| *count > 0)
        .collect()
}

/// The series of each rank, best rank first, and those without one (a rank no longer known counts as none); each by
/// title.
fn group<'a>(
    ranks: &'a [Rc<RankDto>],
    series: &'a [Rc<SerieDto>],
    given: &HashMap<i64, i64>,
) -> (Vec<(&'a RankDto, Vec<&'a SerieDto>)>, Vec<&'a SerieDto>) {
    let mut ranks: Vec<&RankDto> = ranks.iter().map(|rank| &**rank).collect();
    ranks.sort_by(|a, b| b.value.cmp(&a.value).then(a.id.cmp(&b.id)));
    let mut series: Vec<&SerieDto> = series.iter().map(|serie| &**serie).collect();
    series.sort_by(|a, b| crate::collate::compare(&a.title, &b.title).then(a.id.cmp(&b.id)));
    let mut tiers: Vec<(&RankDto, Vec<&SerieDto>)> = ranks.into_iter().map(|rank| (rank, Vec::new())).collect();
    let mut unranked = Vec::new();
    for serie in series {
        let tier = given
            .get(&serie.id)
            .and_then(|rank| tiers.iter_mut().find(|(known, _)| known.id == *rank));
        match tier {
            Some((_, list)) => list.push(serie),
            None => unranked.push(serie),
        }
    }
    (tiers, unranked)
}

fn render_tiers(page: &Rc<UserStatsPage>, app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<StatsData>();
    if !tiers_allowed(app) {
        return;
    }
    let store = app.store();
    let tiers = &page.tiers;
    let given = tiers.given.borrow();
    let (Some(ranks), Some(series), Some(given)) = (store.ranks(), store.series(), given.value()) else {
        // Only the failure of the ranks given shows; the others leave it loading.
        let status = match given.stage() {
            Stage::Failed(key) => key,
            _ => "Loading".to_owned(),
        };
        data.set_tiers_status(status.into());
        return;
    };
    data.set_tiers_status(if ranks.is_empty() { "NoRanks" } else { "" }.into());
    let (grouped, unranked) = group(&ranks, &series, given);

    let mut posters = tiers.posters.borrow_mut();
    let card = |serie: &SerieDto| StatSerie {
        id: to_ui(serie.id),
        title: serie.title.as_str().into(),
        chapter_count: serie.chapter_count,
        poster: posters.get(Picture::Poster(serie.id)).cloned().unwrap_or_default(),
    };
    let mut models = tiers.series.borrow_mut();
    models.retain(|id, _| grouped.iter().any(|(rank, _)| rank.id == *id));
    let rows = grouped
        .iter()
        .map(|(rank, list)| {
            let model = models.entry(rank.id).or_default().clone();
            patch(&model, list.iter().map(|serie| card(serie)).collect(), |row| row.id);
            Tier {
                id: to_ui(rank.id),
                name: rank.name.as_str().into(),
                series: ModelRc::from(model),
            }
        })
        .collect();
    patch(&tiers.rows, rows, |row| row.id);
    patch(
        &tiers.unranked,
        unranked.iter().map(|serie| card(serie)).collect(),
        |row| row.id,
    );
    drop(models);

    let decode = Decode::cover(app, (TIER_POSTER_WIDTH, TIER_POSTER_WIDTH * 1.5));
    for serie in &series {
        let id = serie.id;
        let Some(load) = posters.ask(Picture::Poster(id)) else {
            continue;
        };
        let page_ref = Rc::downgrade(page);
        artwork::fetch(app, Picture::Poster(id), decode, load.clone(), move |fetched| {
            let Some(page) = page_ref.upgrade() else { return };
            let mut posters = page.tiers.posters.borrow_mut();
            // Closed or changed meanwhile.
            if posters.finish(Picture::Poster(id), &load, fetched)
                && let Some(image) = posters.get(Picture::Poster(id))
            {
                set_tier_poster(&page, id, image);
            }
        });
    }
}

fn set_tier_poster(page: &UserStatsPage, id: i64, image: &slint::Image) {
    let tiers = &page.tiers;
    let models = tiers.series.borrow();
    for model in models.values().map(|model| &**model).chain([&*tiers.unranked]) {
        set_poster_in(model, id, image);
    }
}

/// Gives the serie of the list its poster, if the list has it.
fn set_poster_in(model: &VecModel<StatSerie>, id: i64, image: &slint::Image) {
    let found = (0..model.row_count()).find(|&row| model.row_data(row).is_some_and(|serie| i64::from(serie.id) == id));
    if let Some(row) = found
        && let Some(mut serie) = model.row_data(row)
    {
        serie.poster = image.clone();
        model.set_row_data(row, serie);
    }
}

/// What the reads chart groups the reads by, in the order of its choices (`StatsData.reads-period`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Period {
    Day,
    Week,
    Month,
    Year,
}

impl Period {
    const ALL: [Self; 4] = [Self::Day, Self::Week, Self::Month, Self::Year];

    /// The first day of the period holding `day`; weeks start on Monday.
    fn start(self, day: NaiveDate) -> NaiveDate {
        match self {
            Self::Day => day,
            Self::Week => day - Days::new(u64::from(day.weekday().num_days_from_monday())),
            Self::Month => day.with_day(1).unwrap_or(day),
            Self::Year => day.with_ordinal(1).unwrap_or(day),
        }
    }

    /// The start of the next period, from the start of one.
    fn next(self, start: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::Day => start.checked_add_days(Days::new(1)),
            Self::Week => start.checked_add_days(Days::new(7)),
            Self::Month => start.checked_add_months(Months::new(1)),
            Self::Year => start.checked_add_months(Months::new(12)),
        }
    }

    /// Days and weeks (by their Monday) `dd/MM`, `dd/MM/yy` when they span more than one year; months `MM/yyyy`;
    /// years `yyyy`.
    fn format(self, first: NaiveDate, last: NaiveDate) -> &'static str {
        match self {
            Self::Day | Self::Week if first.year() == last.year() => "%d/%m",
            Self::Day | Self::Week => "%d/%m/%y",
            Self::Month => "%m/%Y",
            Self::Year => "%Y",
        }
    }
}

/// The reads of each period from the first to the last, oldest first, periods without reads at zero: the chart is a
/// time axis.
fn reads_per(stats: &UserStatsDto, period: Period) -> Vec<(String, i64)> {
    let mut counts = BTreeMap::new();
    for read in &stats.reads {
        *counts.entry(period.start(read.date.date_naive())).or_insert(0_i64) += 1;
    }
    let (Some((&first, _)), Some((&last, _))) = (counts.first_key_value(), counts.last_key_value()) else {
        return Vec::new();
    };
    let format = period.format(first, last);
    std::iter::successors(Some(first), |start| period.next(*start))
        .take_while(|start| *start <= last)
        .map(|start| {
            (
                start.format(format).to_string(),
                counts.get(&start).copied().unwrap_or(0),
            )
        })
        .collect()
}

/// The chart of one period, its top at first `cap`.
fn reads_series(stats: &UserStatsDto, period: Period) -> ReadsSeries {
    let counts = reads_per(stats, period);
    let rows: Vec<PeriodReads> = counts
        .iter()
        .map(|(label, count)| PeriodReads {
            label: label.as_str().into(),
            count: to_ui(*count),
        })
        .collect();
    ReadsSeries {
        most: to_ui(counts.iter().map(|(_, count)| *count).max().unwrap_or(0)),
        default_cap: to_ui(cap(&counts)),
        rows: ModelRc::new(VecModel::from(rows)),
    }
}

/// The top of the reads chart: the 95th percentile (nearest rank) of the periods with reads, so that one huge period
/// leaves the others readable; at least 1.
fn cap(days: &[(String, i64)]) -> i64 {
    let mut counts: Vec<i64> = days
        .iter()
        .map(|(_, count)| *count)
        .filter(|count| *count > 0)
        .collect();
    counts.sort_unstable();
    let rank = (counts.len() * 95).div_ceil(100);
    counts.get(rank.saturating_sub(1)).copied().unwrap_or(0).max(1)
}

/// A bar for each count, the largest full.
fn bars(counts: &[(String, i64)]) -> Vec<StatRow> {
    let largest = counts.iter().map(|(_, count)| *count).max().unwrap_or(0).max(1);
    counts
        .iter()
        .map(|(label, count)| StatRow {
            label: label.as_str().into(),
            value: count.to_string().into(),
            fraction: *count as f32 / largest as f32,
        })
        .collect()
}

fn render_server(page: &Rc<ServerStatsPage>, app: &Rc<App>) {
    let state = page.state.borrow();
    if !state.shown {
        return;
    }
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_status(state.stats.stage().status(|_| "").into());
    let Some(stats) = state.stats.value() else { return };
    data.set_disk_used(gigabytes(stats.disk_size).into());
    data.set_disk_available(gigabytes(stats.available_disk_size).into());
    data.set_active_users(stats.active_users);
    data.set_inactive_users(stats.inactive_users());
    data.set_series(stats.series);
    data.set_chapters(stats.chapters);

    let counts: Vec<(String, i64)> = stats
        .series_in_libraries
        .iter()
        .map(|(name, count)| (name.clone(), i64::from(*count)))
        .collect();
    patch(&page.libraries, bars(&counts), |row| row.label.clone());

    // The series come with the store: only those it knows are listed, by title.
    let mut never: Vec<_> = stats
        .never_read_serie_ids
        .iter()
        .filter_map(|id| app.store().serie(*id))
        .collect();
    never.sort_by(|a, b| crate::collate::compare(&a.title, &b.title).then(a.id.cmp(&b.id)));
    let mut posters = page.posters.borrow_mut();
    let rows = never
        .iter()
        .map(|serie| StatSerie {
            id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            chapter_count: serie.chapter_count,
            poster: posters.get(Picture::Poster(serie.id)).cloned().unwrap_or_default(),
        })
        .collect();
    patch(&page.never_read, rows, |row| row.id);

    // At the widest a preview gets.
    let width = window.global::<CardMetrics>().get_max_width();
    let decode = Decode::cover(app, (width, width * 1.5));
    for serie in never {
        let id = serie.id;
        let Some(load) = posters.ask(Picture::Poster(id)) else {
            continue;
        };
        let page_ref = Rc::downgrade(page);
        artwork::fetch(app, Picture::Poster(id), decode, load.clone(), move |fetched| {
            let Some(page) = page_ref.upgrade() else { return };
            let mut posters = page.posters.borrow_mut();
            // Closed or changed meanwhile.
            if posters.finish(Picture::Poster(id), &load, fetched)
                && let Some(image) = posters.get(Picture::Poster(id))
            {
                set_poster_in(&page.never_read, id, image);
            }
        });
    }
}

/// `12.3 GB`, one decimal.
fn gigabytes(bytes: i64) -> String {
    format!("{:.1} GB", bytes as f64 / BYTES_PER_GB)
}

#[cfg(test)]
mod tests {
    use crate::store::{Change, Domain};
    use crate::view::View;
    use std::collections::HashMap;
    use std::rc::Rc;

    use super::{Period, bars, cap, distribution, gigabytes, group, reads_per};
    use manax_library::dto::rank::RankDto;
    use manax_library::dto::serie::SerieDto;
    use manax_library::dto::stats::UserStatsDto;

    fn rank(id: i64, value: i32) -> Rc<RankDto> {
        Rc::new(RankDto {
            id,
            value,
            name: format!("rank {id}"),
        })
    }

    fn serie(id: i64, title: &str) -> Rc<SerieDto> {
        Rc::new(
            serde_json::from_value(serde_json::json!({
                "id": id, "persons": [], "tagIds": [], "libraryId": null, "title": title, "description": "",
                "status": 0, "creation": "2026-12-09T10:20:30Z", "lastModification": "2026-12-09T10:20:30Z",
                "ageRatingId": 1, "isAgeRatingManual": false, "alternativeTitles": [], "relations": [],
                "similarSerieIds": [], "chapterCount": 0
            }))
            .unwrap(),
        )
    }

    #[test]
    fn tiers_go_from_the_best_rank_each_by_title_the_rest_unranked() {
        let ranks = [rank(1, 10), rank(2, 90), rank(3, 50)];
        let series = [
            serie(1, "Zeta"),
            serie(2, "alpha"),
            serie(3, "Beta"),
            serie(4, "Gamma"),
            serie(5, "Delta"),
        ];
        // Serie 5 has a rank no longer known.
        let given = HashMap::from([(1, 2), (2, 2), (3, 1), (5, 99)]);
        let (tiers, unranked) = group(&ranks, &series, &given);
        let ids: Vec<(i64, Vec<i64>)> = tiers
            .iter()
            .map(|(rank, list)| (rank.id, list.iter().map(|serie| serie.id).collect()))
            .collect();
        assert_eq!(ids, [(2, vec![2, 1]), (3, vec![]), (1, vec![3])]);
        assert_eq!(unranked.iter().map(|serie| serie.id).collect::<Vec<_>>(), [5, 4]);
    }

    #[test]
    fn the_distribution_counts_the_ranks_given_lowest_first() {
        let ranks = [rank(1, 10), rank(2, 90), rank(3, 50)];
        let given = HashMap::from([(1, 2), (2, 2), (3, 1)]);
        assert_eq!(
            distribution(&ranks, &given),
            [("rank 1".to_owned(), 1), ("rank 2".to_owned(), 2)]
        );
    }

    #[test]
    fn disk_sizes_are_in_gigabytes_with_one_decimal() {
        assert_eq!(gigabytes(0), "0.0 GB");
        assert_eq!(gigabytes(3 * 1024 * 1024 * 1024 + 512 * 1024 * 1024), "3.5 GB");
    }

    #[test]
    fn the_largest_count_fills_its_bar() {
        let rows = bars(&[("a".into(), 2), ("b".into(), 4), ("c".into(), 0)]);
        let fractions: Vec<f32> = rows.iter().map(|row| row.fraction).collect();
        assert_eq!(fractions, [0.5, 1.0, 0.0]);
        assert!(bars(&[]).is_empty());
        assert_eq!(bars(&[("z".into(), 0)])[0].fraction, 0.0);
    }

    #[test]
    fn reads_are_counted_by_day_oldest_first() {
        let read = |date: &str| serde_json::json!({"chapterId": 1, "page": 0, "date": date, "userId": 1});
        let stats: UserStatsDto = serde_json::from_value(serde_json::json!({
            "seriesTotal": 0, "seriesCompleted": 0, "seriesInProgress": 0, "chaptersTotal": 0, "chaptersRead": 0,
            "readingTime": "00:00:00", "ranks": [],
            "reads": [read("2026-12-10T08:00:00Z"), read("2026-12-09T23:00:00Z"), read("2026-12-10T20:00:00Z")]
        }))
        .unwrap();
        assert_eq!(
            reads_per(&stats, Period::Day),
            [("09/12".to_owned(), 1), ("10/12".to_owned(), 2)]
        );
    }

    #[test]
    fn the_cap_leaves_out_the_top_twentieth_of_the_days_with_reads() {
        let days = |counts: &[i64]| counts.iter().map(|count| (String::new(), *count)).collect::<Vec<_>>();
        assert_eq!(cap(&days(&[])), 1);
        assert_eq!(cap(&days(&[0, 0])), 1);
        assert_eq!(cap(&days(&[3, 0, 50])), 50);
        let mut many: Vec<i64> = (1..=19).collect();
        many.push(400);
        assert_eq!(cap(&days(&many)), 19);
    }

    #[test]
    fn reads_are_grouped_by_week_month_and_year() {
        let read = |date: &str| serde_json::json!({"chapterId": 1, "page": 0, "date": date, "userId": 1});
        let stats: UserStatsDto = serde_json::from_value(serde_json::json!({
            "seriesTotal": 0, "seriesCompleted": 0, "seriesInProgress": 0, "chaptersTotal": 0, "chaptersRead": 0,
            "readingTime": "00:00:00", "ranks": [],
            // Wednesday 2026-12-30, Sunday 2027-01-03, Monday 2027-01-04, Monday 2027-03-01.
            "reads": [read("2026-12-30T08:00:00Z"), read("2027-01-03T08:00:00Z"), read("2027-01-04T08:00:00Z"),
                read("2027-03-01T08:00:00Z")]
        }))
        .unwrap();
        let weeks = reads_per(&stats, Period::Week);
        assert_eq!(weeks.len(), 10);
        assert_eq!(weeks[0], ("28/12/26".to_owned(), 2));
        assert_eq!(weeks[1], ("04/01/27".to_owned(), 1));
        assert_eq!(weeks[9], ("01/03/27".to_owned(), 1));
        assert_eq!(
            reads_per(&stats, Period::Month),
            [
                ("12/2026".to_owned(), 1),
                ("01/2027".to_owned(), 2),
                ("02/2027".to_owned(), 0),
                ("03/2027".to_owned(), 1)
            ]
        );
        assert_eq!(
            reads_per(&stats, Period::Year),
            [("2026".to_owned(), 1), ("2027".to_owned(), 3)]
        );
    }

    #[test]
    fn days_without_reads_are_at_zero() {
        let read = |date: &str| serde_json::json!({"chapterId": 1, "page": 0, "date": date, "userId": 1});
        let stats: UserStatsDto = serde_json::from_value(serde_json::json!({
            "seriesTotal": 0, "seriesCompleted": 0, "seriesInProgress": 0, "chaptersTotal": 0, "chaptersRead": 0,
            "readingTime": "00:00:00", "ranks": [],
            "reads": [read("2027-01-01T08:00:00Z"), read("2026-12-30T10:00:00Z")]
        }))
        .unwrap();
        assert_eq!(
            reads_per(&stats, Period::Day),
            [
                ("30/12/26".to_owned(), 1),
                ("31/12/26".to_owned(), 0),
                ("01/01/27".to_owned(), 1)
            ]
        );
    }

    #[test]
    fn each_stats_page_shows_its_series_and_the_tier_list_its_ranks() {
        let user = super::UserStatsPage {
            state: Default::default(),
            ranks: Default::default(),
            tiers: Default::default(),
        };
        let server = super::ServerStatsPage {
            state: Default::default(),
            libraries: Default::default(),
            never_read: Default::default(),
            posters: Default::default(),
        };
        assert!(user.shows(&Change::Serie(1)));
        assert!(server.shows(&Change::Serie(1)));
        assert!(user.shows(&Change::Catalog(Domain::Ranks)));
        assert!(!server.shows(&Change::Catalog(Domain::Ranks)));
        assert!(!user.shows(&Change::Progress));
    }
}
