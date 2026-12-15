//! The stats pages, with bars for charts and a column chart for the reads per day, week, month or year.
//! Loaded when the page is made. The days of the reads are in UTC: the client has no time zone database.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::chrono::{Datelike, Days, Months, NaiveDate};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::stats::{ServerStatsDto, UserStatsDto};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::App;
use crate::models::patch;
use crate::posters::{self, Owner};
use crate::runtime::background;
use crate::{AppWindow, CardMetrics, PeriodReads, ReadsSeries, StatRow, StatSerie, StatsData};

const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// What a stats page holds, until it is shown.
struct Loaded<T> {
    shown: bool,
    /// The key of the error when they could not be loaded.
    error: Option<String>,
    stats: Option<T>,
}

impl<T> Default for Loaded<T> {
    fn default() -> Self {
        Self {
            shown: false,
            error: None,
            stats: None,
        }
    }
}

pub struct UserStatsPage {
    state: RefCell<Loaded<UserStatsDto>>,
    ranks: Rc<VecModel<StatRow>>,
}

pub struct ServerStatsPage {
    state: RefCell<Loaded<ServerStatsDto>>,
    libraries: Rc<VecModel<StatRow>>,
    never_read: Rc<VecModel<StatSerie>>,
    /// Of the never read series; `None` while loading and when there is none.
    posters: RefCell<HashMap<i64, Option<slint::Image>>>,
    /// Set when the page closes, for the posters still queued.
    canceled: RefCell<Arc<AtomicBool>>,
}

impl UserStatsPage {
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
            ranks: Rc::default(),
        });
        app.store().subscribe(&page, |app, page, change| {
            if matches!(change, crate::store::Change::Features) && page.state.borrow().shown {
                show_ranks(app);
            }
        });
        if let Some(api) = app.api() {
            let (app, page) = (app.clone(), page.clone());
            App::spawn(async move {
                let result = background(async move { api.my_stats().await }).await;
                match result {
                    Ok(stats) => page.state.borrow_mut().stats = Some(stats),
                    Err(error) => page.state.borrow_mut().error = Some(app.failed(&error)),
                }
                render_user(&page, &app);
            });
        }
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
            canceled: RefCell::default(),
        });
        app.store().ensure_series(app);
        app.store().subscribe(&page, |app, page, change| {
            if let crate::store::Change::Poster(id) = change {
                page.posters.borrow_mut().remove(id);
                render_server(page, app);
            }
            if matches!(
                change,
                crate::store::Change::SeriesLoaded
                    | crate::store::Change::Serie(_)
                    | crate::store::Change::SerieRemoved(_)
            ) {
                render_server(page, app);
            }
        });
        if let Some(api) = app.api() {
            let (app, page) = (app.clone(), page.clone());
            App::spawn(async move {
                let result = background(async move { api.server_stats().await }).await;
                match result {
                    Ok(stats) => page.state.borrow_mut().stats = Some(stats),
                    Err(error) => page.state.borrow_mut().error = Some(app.failed(&error)),
                }
                render_server(&page, &app);
            });
        }
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let weak = Rc::downgrade(app);
    window.global::<StatsData>().on_open_serie(move |id| {
        if let Some(app) = weak.upgrade() {
            app.window().invoke_open_serie(id);
        }
    });
}

pub fn user_opened(app: &Rc<App>, page: &Rc<UserStatsPage>) {
    page.state.borrow_mut().shown = true;
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_ranks(ModelRc::from(page.ranks.clone()));
    show_ranks(app);
    render_user(page, app);
}

pub fn user_closed(page: &Rc<UserStatsPage>) {
    page.state.borrow_mut().shown = false;
}

pub fn server_opened(app: &Rc<App>, page: &Rc<ServerStatsPage>) {
    page.state.borrow_mut().shown = true;
    page.canceled.take();
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_libraries(ModelRc::from(page.libraries.clone()));
    data.set_never_read(ModelRc::from(page.never_read.clone()));
    render_server(page, app);
}

pub fn server_closed(page: &Rc<ServerStatsPage>) {
    page.state.borrow_mut().shown = false;
    // Posters are released; the response cache gives them back.
    page.canceled.borrow().store(true, Ordering::Relaxed);
    page.posters.borrow_mut().clear();
    page.never_read.set_vec(Vec::new());
}

fn status<T>(loaded: &Loaded<T>) -> &str {
    match (&loaded.stats, &loaded.error) {
        (Some(_), _) => "",
        (None, Some(key)) => key,
        (None, None) => "Loading",
    }
}

/// The ranks card follows the ranks feature.
fn show_ranks(app: &Rc<App>) {
    let on = app.store().feature(FeatureType::Ranks);
    app.window().global::<StatsData>().set_show_ranks(on);
}

fn render_user(page: &Rc<UserStatsPage>, app: &Rc<App>) {
    let state = page.state.borrow();
    if !state.shown {
        return;
    }
    let window = app.window();
    let data = window.global::<StatsData>();
    data.set_status(status(&state).into());
    let Some(stats) = &state.stats else { return };
    data.set_series_completed(stats.series_completed as i32);
    data.set_series_in_progress(stats.series_in_progress as i32);
    data.set_series_remaining(stats.series_remaining() as i32);
    data.set_chapters_read(stats.chapters_read as i32);
    data.set_chapters_remaining(stats.chapters_remaining() as i32);

    let mut ranks: Vec<_> = stats.ranks.iter().collect();
    ranks.sort_by_key(|count| (count.rank.value, count.rank.id));
    let counts: Vec<(String, i64)> = ranks
        .iter()
        .map(|count| (count.rank.name.clone(), i64::from(count.count)))
        .collect();
    patch(&page.ranks, bars(&counts), |row| row.label.clone());
    let series: Vec<ReadsSeries> = Period::ALL.iter().map(|period| reads_series(stats, *period)).collect();
    // The top goes back to its default for the period shown.
    let period = usize::try_from(data.get_reads_period())
        .unwrap_or(0)
        .min(series.len() - 1);
    data.set_reads_cap(series[period].default_cap);
    data.set_reads(ModelRc::new(VecModel::from(series)));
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
            count: *count as i32,
        })
        .collect();
    ReadsSeries {
        most: counts.iter().map(|(_, count)| *count).max().unwrap_or(0) as i32,
        default_cap: cap(&counts) as i32,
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
    data.set_status(status(&state).into());
    let Some(stats) = &state.stats else { return };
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
            id: serie.id as i32,
            title: serie.title.as_str().into(),
            chapter_count: serie.chapter_count,
            poster: posters.get(&serie.id).cloned().flatten().unwrap_or_default(),
        })
        .collect();
    patch(&page.never_read, rows, |row| row.id);

    // At the widest a preview gets.
    let width = window.global::<CardMetrics>().get_max_width();
    for serie in never {
        let id = serie.id;
        if posters.contains_key(&id) {
            continue;
        }
        posters.insert(id, None);
        let page_ref = Rc::downgrade(page);
        let canceled = page.canceled.borrow().clone();
        posters::fetch(app, Owner::Serie(id), (width, width * 1.5), canceled, move |image| {
            if let Some(page) = page_ref.upgrade() {
                set_poster(&page, id, image);
            }
        });
    }
}

fn set_poster(page: &ServerStatsPage, id: i64, image: slint::Image) {
    // Closed or changed meanwhile.
    let mut posters = page.posters.borrow_mut();
    let Some(slot) = posters.get_mut(&id) else { return };
    *slot = Some(image.clone());
    let model = &page.never_read;
    let found = (0..model.row_count()).find(|&row| model.row_data(row).is_some_and(|serie| i64::from(serie.id) == id));
    if let Some(row) = found
        && let Some(mut serie) = model.row_data(row)
    {
        serie.poster = image;
        model.set_row_data(row, serie);
    }
}

/// `12.3 GB`, one decimal.
fn gigabytes(bytes: i64) -> String {
    format!("{:.1} GB", bytes as f64 / BYTES_PER_GB)
}

#[cfg(test)]
mod tests {
    use super::{Period, bars, cap, gigabytes, reads_per};
    use manax_library::dto::stats::UserStatsDto;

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
}
