//! The issues page: what the server found (automatic) and what users reported, of
//! chapters and series, filtered by title, origin, scope, library and type of problem, grouped by serie. Opening an
//! issue opens its serie; the file of its chapter can be replaced, and a reported one closed.

use std::cell::{RefCell, RefMut};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use manax_library::api::ManaxApi;
use manax_library::dto::action::Action;
use manax_library::dto::chapter::{ChapterDto, ChapterPlace};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::issue::{ChapterRangeDto, IssueChapterAutomaticType, IssueSerieAutomaticType};
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserDto;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Pictured, Slot, Slots};
use crate::models::patch;
use crate::navigation::Page;
use crate::serie_page::SeriePage;
use crate::store::{Change, Domain, Stage, Store};
use crate::ui_int::{chapter_to_ui, to_ui};
use crate::view::{self, View};
use crate::{AppWindow, IssueRow, IssuesData, NamedRow, TypeChip, collate, replace};

/// What a type chip does when clicked: any, then included, then excluded, then any again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TypeState {
    #[default]
    Any,
    Included,
    Excluded,
}

impl TypeState {
    fn cycled(self) -> Self {
        match self {
            Self::Any => Self::Included,
            Self::Included => Self::Excluded,
            Self::Excluded => Self::Any,
        }
    }

    fn number(self) -> i32 {
        self as i32
    }
}

/// The poster of a serie, in logical pixels.
const POSTER: (f32, f32) = (40.0, 60.0);

/// How the series are sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    /// Of their newest issue when descending, else of their oldest.
    Date,
    Title,
    Count,
}

impl SortMode {
    fn from_index(index: i32) -> Option<Self> {
        [Self::Date, Self::Title, Self::Count]
            .into_iter()
            .find(|mode| *mode as i32 == index)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Order {
    mode: SortMode,
    descending: bool,
}

impl Default for Order {
    fn default() -> Self {
        Self {
            mode: SortMode::Date,
            descending: true,
        }
    }
}

impl Order {
    /// Picks the order, or turns it round when it is the one in use.
    fn sort_by(&mut self, mode: SortMode) {
        *self = Self {
            mode,
            descending: if self.mode == mode {
                !self.descending
            } else {
                mode != SortMode::Title
            },
        };
    }

    /// The issues by serie, those whose serie is not known last. In a serie, its own issues come before those of its
    /// chapters, the special ones last.
    fn group(self, mut items: Vec<Item>) -> Vec<Group> {
        items.sort_by(|a, b| {
            let of = |item: &Item| (item.serie, item.about_chapter, item.special, item.place);
            of(a).cmp(&of(b)).then_with(|| a.key.cmp(&b.key))
        });
        let mut groups: Vec<Group> = Vec::new();
        for item in items {
            match groups.last_mut() {
                Some(group) if group.serie == item.serie => group.items.push(item),
                _ => groups.push(Group {
                    serie: item.serie,
                    title: item.title.clone(),
                    items: vec![item],
                }),
            }
        }
        groups.sort_by(|a, b| {
            let order = match self.mode {
                SortMode::Date => self.date(a).cmp(&self.date(b)),
                SortMode::Title => collate::compare(&a.title, &b.title),
                SortMode::Count => a.items.len().cmp(&b.items.len()),
            };
            let unknown = a.serie.is_none().cmp(&b.serie.is_none());
            unknown
                .then(if self.descending { order.reverse() } else { order })
                .then_with(|| match self.mode {
                    SortMode::Title => Ordering::Equal,
                    _ => collate::compare(&a.title, &b.title),
                })
                .then(a.serie.cmp(&b.serie))
        });
        groups
    }

    fn date(self, group: &Group) -> Option<i64> {
        let dates = group.items.iter().map(|item| item.created_at);
        if self.descending { dates.max() } else { dates.min() }
    }
}

/// The issues of one serie, or those whose serie is not known.
struct Group {
    serie: Option<i64>,
    title: String,
    items: Vec<Item>,
}

/// The filters of the page. A group of filters that is not constrained (both or none of its choices on) lets
/// everything through.
#[derive(Debug, Clone, PartialEq)]
pub struct Filters {
    pub automatic: bool,
    pub reported: bool,
    pub chapters: bool,
    pub series: bool,
    pub library: Option<i64>,
    /// An issue must match every filter that constrains, else any of them.
    pub match_all: bool,
    /// In lowercase. The title of the serie must hold it, whatever `match_all`.
    pub search: String,
    pub types: HashMap<String, TypeState>,
}

impl Default for Filters {
    fn default() -> Self {
        Self {
            automatic: false,
            reported: false,
            chapters: false,
            series: false,
            library: None,
            match_all: true,
            search: String::new(),
            types: HashMap::new(),
        }
    }
}

/// What the filters and the order look at in an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub key: String,
    /// `ac:`, `as:`, `rc:` or `rs:` and the number of the automatic problem or the id of the reported one.
    pub type_id: String,
    pub automatic: bool,
    pub about_chapter: bool,
    /// None while the serie is not known.
    pub serie: Option<i64>,
    /// Of the serie.
    pub title: String,
    /// Of the chapter it is about, once known.
    pub place: Option<ChapterPlace>,
    pub special: bool,
    pub library: Option<i64>,
    pub created_at: i64,
}

impl Filters {
    pub fn accepts(&self, item: &Item) -> bool {
        if self.types.get(&item.type_id) == Some(&TypeState::Excluded) {
            return false;
        }
        if !self.search.is_empty() && !collate::contains(&item.title, &self.search) {
            return false;
        }
        let included = |state: &&TypeState| **state == TypeState::Included;
        let type_constrains = self.types.values().any(|state| included(&state));
        let checks = [
            (self.automatic != self.reported).then_some(item.automatic == self.automatic),
            (self.chapters != self.series).then_some(item.about_chapter == self.chapters),
            type_constrains.then(|| self.types.get(&item.type_id) == Some(&TypeState::Included)),
            self.library.map(|library| item.library == Some(library)),
        ];
        let mut checks = checks.into_iter().flatten().peekable();
        if checks.peek().is_none() {
            return true;
        }
        if self.match_all {
            checks.all(|matched| matched)
        } else {
            checks.any(|matched| matched)
        }
    }

    /// How many issues of each type the other filters let through: what a type holds, chosen or not.
    pub fn type_counts<'a>(&self, items: impl Iterator<Item = &'a Item>) -> HashMap<String, usize> {
        let others = Self {
            types: HashMap::new(),
            ..self.clone()
        };
        let mut counts = HashMap::new();
        for item in items.filter(|item| others.accepts(item)) {
            *counts.entry(item.type_id.clone()).or_default() += 1;
        }
        counts
    }
}

/// What opening, replacing or closing an issue is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    /// None while the serie is not known.
    serie: Option<i64>,
    chapter: Option<i64>,
    /// The report to close.
    closes: Option<i64>,
}

pub struct IssuesPage {
    state: RefCell<IssuesState>,
}

#[derive(Default)]
struct IssuesState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    filters: Filters,
    order: Order,
    /// The series whose issues are hidden.
    folded: HashSet<Option<i64>>,
    /// From where the list is on screen.
    offset: f32,
    posters: Slots<slint::Image>,
    rows: Rc<VecModel<IssueRow>>,
    types: Rc<VecModel<TypeChip>>,
    libraries: Rc<VecModel<NamedRow>>,
    /// By key of the rows shown.
    targets: HashMap<String, Target>,
}

impl IssuesPage {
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
    let data = window.global::<IssuesData>();

    data.on_filtered(bind!(app, |app| {
        let Some(page) = app.current_issues() else { return };
        {
            let window = app.window();
            let data = window.global::<IssuesData>();
            let mut state = page.state.borrow_mut();
            let filters = &mut state.filters;
            filters.automatic = data.get_show_automatic();
            filters.reported = data.get_show_reported();
            filters.chapters = data.get_show_chapters();
            filters.series = data.get_show_series();
            filters.search = data.get_search().trim().to_lowercase();
            filters.match_all = data.get_match_all();
            filters.library = Some(i64::from(data.get_library())).filter(|id| *id >= 0);
        }
        render(&app, &page);
    }));

    data.on_cycle_type(bind!(app, |app, id| {
        let Some(page) = app.current_issues() else { return };
        {
            let mut state = page.state.borrow_mut();
            let state = state.filters.types.entry(id.to_string()).or_default();
            *state = state.cycled();
        }
        render(&app, &page);
    }));

    data.on_sort_by(bind!(app, |app, index| {
        let (Some(page), Some(mode)) = (app.current_issues(), SortMode::from_index(index)) else {
            return;
        };
        page.state.borrow_mut().order.sort_by(mode);
        render(&app, &page);
    }));

    data.on_toggle(bind!(app, |app, serie| {
        let Some(page) = app.current_issues() else { return };
        {
            let mut state = page.state.borrow_mut();
            let serie = Some(i64::from(serie)).filter(|id| *id >= 0);
            if !state.folded.remove(&serie) {
                state.folded.insert(serie);
            }
        }
        render(&app, &page);
    }));

    data.on_viewport_changed(bind!(app, |app, offset| {
        let Some(page) = app.current_issues() else { return };
        page.state.borrow_mut().offset = offset;
        load_posters(&app, &page);
    }));

    data.on_open_serie(bind!(app, |app, serie| {
        open_serie(&app, i64::from(serie));
    }));

    data.on_open(bind!(app, |app, key| {
        if let Some(serie) = target(&app, &key).and_then(|target| target.serie) {
            open_serie(&app, serie);
        }
    }));

    data.on_replace(bind!(app, |app, key| {
        let chapter = target(&app, &key).and_then(|target| target.chapter);
        if let Some(chapter) = chapter.and_then(|id| app.store().issue_chapter(id)) {
            replace::open(&app, &chapter);
        }
    }));

    data.on_close(bind!(app, |app, key| {
        let Some(target) = target(&app, &key) else { return };
        let (chapter, Some(id)) = (target.chapter.is_some(), target.closes) else {
            return;
        };
        let Some(session) = app.session() else { return };
        tracing::info!(issue = id, chapter, "close issue");
        App::spawn(async move {
            let call = |api: Arc<ManaxApi>| async move {
                if chapter {
                    api.close_chapter_issue(id).await
                } else {
                    api.close_serie_issue(id).await
                }
            };
            // The row goes with the event the server sends back.
            if let Some(Err(error)) = session.ask(call).await {
                session.failed(&error);
            }
        });
    }));
}

fn target(app: &Rc<App>, key: &str) -> Option<Target> {
    app.current_issues()?.state.borrow().targets.get(key).copied()
}

fn open_serie(app: &Rc<App>, serie_id: i64) {
    let Some(serie) = app.store().serie(serie_id) else {
        return;
    };
    app.open_page(Page::Serie(SeriePage::new(app, serie_id, serie.title.clone())));
}

/// Binds the page to the issues view and loads what is missing.
pub fn opened(app: &Rc<App>, page: &Rc<IssuesPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        state.offset = -state.scroll;
        let window = app.window();
        let data = window.global::<IssuesData>();
        data.set_rows(ModelRc::from(state.rows.clone()));
        data.set_types(ModelRc::from(state.types.clone()));
        data.set_libraries(ModelRc::from(state.libraries.clone()));
        let filters = &state.filters;
        data.set_show_automatic(filters.automatic);
        data.set_show_reported(filters.reported);
        data.set_show_chapters(filters.chapters);
        data.set_show_series(filters.series);
        data.set_search(filters.search.as_str().into());
        data.set_match_all(filters.match_all);
        data.set_library(filters.library.map_or(-1, to_ui));
        state.scroll
    };
    view::open(app, page);
    app.window().global::<IssuesData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<IssuesPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.posters.release(|_, slot| matches!(slot, Slot::Loaded(_)));
    state.scroll = app.window().global::<IssuesData>().get_content_y();
}

fn load(app: &Rc<App>) {
    let store = app.store();
    store.ensure_features(app);
    store.ensure_issues(app);
    // The titles and libraries of the series, the libraries to filter on, the names of the reporters.
    store.ensure_series(app);
    store.ensure_libraries(app);
    store.ensure_users(app);
}

fn render(app: &Rc<App>, page: &Rc<IssuesPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<IssuesData>();
    let mut state = page.state.borrow_mut();

    // The origin is a choice only when both kinds of issues are on.
    let show_origin = store.feature(FeatureType::AutomaticIssues) && store.feature(FeatureType::ReportedIssues);
    data.set_show_origin(show_origin);
    if !show_origin {
        state.filters.automatic = false;
        state.filters.reported = false;
        data.set_show_automatic(false);
        data.set_show_reported(false);
    }

    let issues = collect(app);
    // Not counted while an issue may be missing.
    let counts = matches!(store.issues_stage(), Stage::Ready(()))
        .then(|| state.filters.type_counts(issues.iter().map(|issue| &issue.item)));
    let items: Vec<Item> = issues
        .iter()
        .map(|issue| issue.item.clone())
        .filter(|item| state.filters.accepts(item))
        .collect();
    data.set_sort(state.order.mode as i32);
    data.set_descending(state.order.descending);
    let mut by_key: HashMap<String, Issue> = issues
        .into_iter()
        .map(|issue| (issue.item.key.clone(), issue))
        .collect();
    let mut rows = Vec::with_capacity(items.len());
    let mut targets = HashMap::new();
    for group in state.order.group(items) {
        let folded = state.folded.contains(&group.serie);
        let poster = group.serie.and_then(|id| state.posters.get(Picture::Poster(id)));
        rows.push(IssueRow {
            key: format!("serie:{}", group.serie.unwrap_or(-1)).into(),
            group: true,
            serie: group.serie.map_or(-1, to_ui),
            title: group.title.into(),
            poster: poster.cloned().unwrap_or_default(),
            count: to_ui(group.items.len()),
            folded,
            ..IssueRow::default()
        });
        for item in group.items.iter().filter(|_| !folded) {
            if let Some(issue) = by_key.remove(&item.key) {
                targets.insert(item.key.clone(), issue.target);
                rows.push(issue.row);
            }
        }
    }
    state.targets = targets;
    patch(&state.rows, rows, |row| row.key.clone());

    let chips = type_chips(store, &state.filters, counts.as_ref());
    patch(&state.types, chips, |chip| chip.id.clone());

    let mut libraries = store.libraries().unwrap_or_default();
    libraries.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    let libraries = libraries
        .iter()
        .map(|library| NamedRow {
            id: to_ui(library.id),
            name: library.name.as_str().into(),
        })
        .collect();
    patch(&state.libraries, libraries, |row| row.id);

    let empty = state.rows.row_count() == 0;
    let status = store.issues_stage().status(|()| if empty { "NoIssues" } else { "" });
    data.set_status(status.into());
    drop(state);
    load_posters(app, page);
}

/// Loads the posters of the series around the screen, and cancels those that scrolled away.
fn load_posters(app: &Rc<App>, page: &Rc<IssuesPage>) {
    let window = app.window();
    let data = window.global::<IssuesData>();
    let heights = (data.get_group_height(), data.get_issue_height());
    let wanted: Vec<Picture> = {
        let mut state = page.state.borrow_mut();
        if !state.shown {
            return;
        }
        // The list is lower than the window. A screen more on both sides.
        let height = window.window().size().to_logical(window.window().scale_factor()).height;
        let near = state.offset - height..state.offset + 2.0 * height;
        let wanted = series_within(state.rows.iter(), heights, near);
        let wanted: Vec<Picture> = wanted.into_iter().map(Picture::Poster).collect();
        state
            .posters
            .retain(|picture, slot| !matches!(slot, Slot::Loading(_)) || wanted.contains(&picture));
        wanted
    };
    let decode = Decode::cover(app, POSTER);
    artwork::want(app, page, wanted.into_iter().map(|picture| (picture, decode)));
}

/// The series whose header is in this part of the list, given the heights of a header and of an issue.
fn series_within(rows: impl Iterator<Item = IssueRow>, heights: (f32, f32), part: Range<f32>) -> Vec<i64> {
    let mut top = 0.0;
    let mut series = Vec::new();
    for row in rows {
        let bottom = top + if row.group { heights.0 } else { heights.1 };
        if row.group && row.serie >= 0 && bottom > part.start && top < part.end {
            series.push(i64::from(row.serie));
        }
        top = bottom;
    }
    series
}

/// One issue, for the filters and for the row.
struct Issue {
    item: Item,
    row: IssueRow,
    target: Target,
}

fn date(created_at: &impl std::fmt::Display) -> SharedString {
    created_at.to_string().into()
}

fn collect(app: &Rc<App>) -> Vec<Issue> {
    let store = app.store();
    let mut issues = automatic_chapter_issues(store);
    issues.extend(automatic_serie_issues(store));
    let users = store.users();
    issues.extend(reported_chapter_issues(store, users.as_deref()));
    issues.extend(reported_serie_issues(store, users.as_deref()));
    issues
}

/// The missing chapters as they are shown: `4, 7–9`.
fn ranges_text(ranges: &[ChapterRangeDto]) -> String {
    let texts: Vec<String> = ranges
        .iter()
        .map(|range| match range.last - range.first {
            0 => range.first.to_string(),
            1 => format!("{}, {}", range.first, range.last),
            _ => format!("{}–{}", range.first, range.last),
        })
        .collect();
    texts.join(", ")
}

/// None while the reporter is not known; `Some(None)` when the user was deleted.
fn reporter_of(users: Option<&[Rc<UserDto>]>, user_id: Option<i64>) -> Option<Option<String>> {
    match user_id {
        None => Some(None),
        Some(id) => users?
            .iter()
            .find(|user| user.id == id)
            .map(|user| Some(user.username.clone())),
    }
}

/// What an issue is about, as far as it is known.
struct Subject {
    serie_id: Option<i64>,
    /// With the chapter, once it is fetched.
    chapter: Option<(i64, Option<Rc<ChapterDto>>)>,
}

impl Subject {
    fn serie(id: i64) -> Self {
        Self {
            serie_id: Some(id),
            chapter: None,
        }
    }

    fn chapter(store: &Store, id: i64) -> Self {
        let chapter = store.issue_chapter(id);
        Self {
            serie_id: chapter.as_ref().map(|chapter| chapter.serie_id),
            chapter: Some((id, chapter)),
        }
    }
}

/// The issue, whose `row` says what the subject does not.
fn issue(
    store: &Store,
    subject: Subject,
    type_id: String,
    created_at: DateTime<Utc>,
    closes: Option<i64>,
    row: IssueRow,
) -> Issue {
    let serie = subject.serie_id.and_then(|id| store.serie(id));
    let chapter = subject.chapter.as_ref().and_then(|(_, chapter)| chapter.as_deref());
    Issue {
        item: Item {
            key: row.key.to_string(),
            type_id,
            automatic: row.automatic,
            about_chapter: subject.chapter.is_some(),
            serie: serie.as_ref().map(|serie| serie.id),
            title: serie.as_ref().map(|serie| serie.title.clone()).unwrap_or_default(),
            place: chapter.map(ChapterDto::place),
            special: chapter.is_some_and(|chapter| chapter.special.is_some()),
            library: serie.as_ref().and_then(|serie| serie.library_id),
            created_at: created_at.timestamp_millis(),
        },
        target: Target {
            serie: serie.as_ref().map(|serie| serie.id),
            chapter: subject.chapter.as_ref().map(|(id, _)| *id),
            closes,
        },
        row: IssueRow {
            chapter: chapter.is_some(),
            number: chapter_to_ui(chapter.and_then(|chapter| chapter.number)),
            chapter_title: chapter
                .and_then(|chapter| chapter.title.as_deref())
                .unwrap_or_default()
                .into(),
            replaceable: chapter.is_some() && store.allows_action(Action::ReplaceChapter),
            date: date(&created_at.format(DATE)),
            ..row
        },
    }
}

fn automatic_chapter_issues(store: &Store) -> Vec<Issue> {
    let issues = store.automatic_chapter_issues().unwrap_or_default();
    let shown = issues.into_iter().map(|found| {
        let problem = found.problem as i32;
        let row = IssueRow {
            // One row per problem: a chapter can have several.
            key: format!("ac:{}:{problem}", found.chapter_id).into(),
            automatic: true,
            problem_key: chapter_problem_key(found.problem).into(),
            ..IssueRow::default()
        };
        let subject = Subject::chapter(store, found.chapter_id);
        issue(store, subject, format!("ac:{problem}"), found.created_at, None, row)
    });
    shown.collect()
}

fn automatic_serie_issues(store: &Store) -> Vec<Issue> {
    let issues = store.automatic_serie_issues().unwrap_or_default();
    let shown = issues.into_iter().map(|found| {
        let problem = found.problem as i32;
        let row = IssueRow {
            // One row per problem: a serie can have several.
            key: format!("as:{}:{problem}", found.serie_id).into(),
            automatic: true,
            problem_key: serie_problem_key(found.problem).into(),
            missing: ranges_text(&found.missing_chapters).into(),
            ..IssueRow::default()
        };
        let subject = Subject::serie(found.serie_id);
        issue(store, subject, format!("as:{problem}"), found.created_at, None, row)
    });
    shown.collect()
}

/// What the row of a reported issue says of its problem and reporter.
fn reported_row(store: &Store, key: String, problem: &str, reporter: Option<Option<String>>) -> IssueRow {
    IssueRow {
        key: key.into(),
        closable: store.can(Permission::DeleteIssues),
        problem: problem.into(),
        reporter_deleted: matches!(reporter, Some(None)),
        reporter: reporter.flatten().unwrap_or_default().into(),
        ..IssueRow::default()
    }
}

fn reported_chapter_issues(store: &Store, users: Option<&[Rc<UserDto>]>) -> Vec<Issue> {
    let problems = store.chapter_problems().unwrap_or_default();
    let issues = store.reported_chapter_issues().unwrap_or_default();
    let shown = issues.into_iter().map(|found| {
        let (id, problem) = (found.id, found.problem_id);
        let reporter = reporter_of(users, found.user_id);
        let row = reported_row(store, format!("rc:{id}"), problem_name(&problems, problem), reporter);
        let subject = Subject::chapter(store, found.chapter_id);
        issue(store, subject, format!("rc:{problem}"), found.created_at, Some(id), row)
    });
    shown.collect()
}

fn reported_serie_issues(store: &Store, users: Option<&[Rc<UserDto>]>) -> Vec<Issue> {
    let problems = store.serie_problems().unwrap_or_default();
    let issues = store.reported_serie_issues().unwrap_or_default();
    let shown = issues.into_iter().map(|found| {
        let (id, problem) = (found.id, found.problem_id);
        let reporter = reporter_of(users, found.user_id);
        let row = reported_row(store, format!("rs:{id}"), problem_name(&problems, problem), reporter);
        let subject = Subject::serie(found.serie_id);
        issue(store, subject, format!("rs:{problem}"), found.created_at, Some(id), row)
    });
    shown.collect()
}

/// The dates are in UTC: the client has no time zone database.
const DATE: &str = "%d/%m/%Y %H:%M";

fn problem_name(problems: &[manax_library::dto::issue::IssueReportedTypeDto], id: i64) -> &str {
    problems
        .iter()
        .find(|problem| problem.id == id)
        .map_or("", |problem| problem.name.as_str())
}

/// The key of `Texts` for the problem.
fn chapter_problem_key(problem: IssueChapterAutomaticType) -> &'static str {
    match problem {
        IssueChapterAutomaticType::ImageTooSmall => "IssueImageTooSmall",
    }
}

fn serie_problem_key(problem: IssueSerieAutomaticType) -> &'static str {
    match problem {
        IssueSerieAutomaticType::PosterCouldNotOpen => "IssuePosterCouldNotOpen",
        IssueSerieAutomaticType::PosterMissing => "IssuePosterMissing",
        IssueSerieAutomaticType::PosterTooSmall => "IssuePosterTooSmall",
        IssueSerieAutomaticType::MissingChapter => "IssueMissingChapter",
        IssueSerieAutomaticType::DescriptionTooShort => "IssueDescriptionTooShort",
        IssueSerieAutomaticType::DescriptionTooLong => "IssueDescriptionTooLong",
    }
}

/// The problems to filter on: those the server finds, if turned on, then the ones users can report by name.
/// `counts` is none while the issues are not there.
fn type_chips(store: &Store, filters: &Filters, counts: Option<&HashMap<String, usize>>) -> Vec<TypeChip> {
    let state = |id: &str| filters.types.get(id).copied().unwrap_or_default().number();
    let count = |id: &str| counts.map_or(-1, |counts| to_ui(counts.get(id).copied().unwrap_or_default()));
    let mut chips = Vec::new();
    if store.feature(FeatureType::AutomaticIssues) {
        for problem in (0..).map(IssueChapterAutomaticType::try_from).map_while(Result::ok) {
            let id = format!("ac:{}", problem as i32);
            chips.push(TypeChip {
                state: state(&id),
                count: count(&id),
                key: chapter_problem_key(problem).into(),
                id: id.into(),
                ..TypeChip::default()
            });
        }
        for problem in (0..).map(IssueSerieAutomaticType::try_from).map_while(Result::ok) {
            let id = format!("as:{}", problem as i32);
            chips.push(TypeChip {
                state: state(&id),
                count: count(&id),
                key: serie_problem_key(problem).into(),
                id: id.into(),
                ..TypeChip::default()
            });
        }
    }
    for (prefix, problems) in [("rc", store.chapter_problems()), ("rs", store.serie_problems())] {
        let mut problems = problems.unwrap_or_default();
        problems.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
        for problem in problems {
            let id = format!("{prefix}:{}", problem.id);
            chips.push(TypeChip {
                state: state(&id),
                count: count(&id),
                name: problem.name.as_str().into(),
                id: id.into(),
                ..TypeChip::default()
            });
        }
    }
    chips
}

impl Pictured for IssuesPage {
    type Kept = slint::Image;

    fn slots(&self) -> RefMut<'_, Slots<slint::Image>> {
        RefMut::map(self.state.borrow_mut(), |state| &mut state.posters)
    }

    fn keep(&self, image: slint::Image) -> slint::Image {
        image
    }

    fn show(_app: &Rc<App>, page: &Rc<Self>, picture: Picture) {
        let state = page.state.borrow();
        let Picture::Poster(id) = picture else { return };
        let header = |row: &IssueRow| row.group && i64::from(row.serie) == id;
        if let Some((index, row)) = state.rows.iter().enumerate().find(|(_, row)| header(row)) {
            let poster = state.posters.get(picture).cloned().unwrap_or_default();
            state.rows.set_row_data(index, IssueRow { poster, ..row });
        }
    }
}

impl View for IssuesPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, _page: &Rc<Self>) {
        load(app);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::Issues
                | Change::IssuesFailed(_)
                | Change::FeaturesFailed(_)
                | Change::SeriesLoaded
                | Change::Serie(_)
                | Change::SerieRemoved(_)
                | Change::Chapters(_)
                | Change::UnknownChapterRemoved
                | Change::Catalog(Domain::Libraries | Domain::Users)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        artwork::changed(app, page, change);
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::chapter::ChapterPlace;
    use manax_library::dto::issue::ChapterRangeDto;

    use super::{Filters, Item, Order, SortMode, TypeState, ranges_text, series_within};
    use crate::IssueRow;
    use crate::store::{Change, Domain};
    use crate::view::View;

    fn item(key: &str, type_id: &str, automatic: bool, about_chapter: bool, library: Option<i64>) -> Item {
        Item {
            key: key.into(),
            type_id: type_id.into(),
            automatic,
            about_chapter,
            serie: None,
            title: String::new(),
            place: None,
            special: false,
            library,
            created_at: 0,
        }
    }

    fn accepted(filters: &Filters, items: &[Item]) -> Vec<String> {
        items
            .iter()
            .filter(|item| filters.accepts(item))
            .map(|item| item.key.clone())
            .collect()
    }

    fn items() -> Vec<Item> {
        vec![
            item("ac:1", "ac:0", true, true, Some(1)),
            item("as:2", "as:3", true, false, Some(2)),
            item("rc:3", "rc:7", false, true, Some(1)),
            item("rs:4", "rs:8", false, false, None),
        ]
    }

    #[test]
    fn no_filter_lets_everything_through() {
        assert_eq!(accepted(&Filters::default(), &items()).len(), 4);
        // Both choices of a group on constrain nothing.
        let both = Filters {
            automatic: true,
            reported: true,
            chapters: true,
            series: true,
            ..Filters::default()
        };
        assert_eq!(accepted(&both, &items()).len(), 4);
    }

    #[test]
    fn one_choice_of_a_group_constrains() {
        let automatic = Filters {
            automatic: true,
            ..Filters::default()
        };
        assert_eq!(accepted(&automatic, &items()), ["ac:1", "as:2"]);
        let series = Filters {
            series: true,
            ..Filters::default()
        };
        assert_eq!(accepted(&series, &items()), ["as:2", "rs:4"]);
    }

    #[test]
    fn filters_match_all_or_any() {
        let mut filters = Filters {
            automatic: true,
            chapters: true,
            library: Some(1),
            ..Filters::default()
        };
        assert_eq!(accepted(&filters, &items()), ["ac:1"]);
        filters.match_all = false;
        assert_eq!(accepted(&filters, &items()), ["ac:1", "as:2", "rc:3"]);
    }

    #[test]
    fn types_are_included_or_excluded() {
        let mut filters = Filters::default();
        filters.types.insert("rc:7".into(), TypeState::Included);
        assert_eq!(accepted(&filters, &items()), ["rc:3"]);
        filters.types.insert("rc:7".into(), TypeState::Excluded);
        assert_eq!(accepted(&filters, &items()), ["ac:1", "as:2", "rs:4"]);
        // An exclusion wins even when any filter may match.
        filters.match_all = false;
        filters.automatic = true;
        assert_eq!(accepted(&filters, &items()), ["ac:1", "as:2"]);
    }

    #[test]
    fn types_are_counted_under_the_other_filters() {
        let mut list = items();
        list.push(item("ac:5", "ac:0", true, true, Some(2)));
        let mut filters = Filters::default();
        assert_eq!(filters.type_counts(list.iter()).get("ac:0"), Some(&2));
        filters.library = Some(1);
        // The types chosen do not change the counts.
        filters.types.insert("rc:7".into(), TypeState::Included);
        filters.types.insert("ac:0".into(), TypeState::Excluded);
        let counts = filters.type_counts(list.iter());
        assert_eq!(counts.get("ac:0"), Some(&1));
        assert_eq!(counts.get("rc:7"), Some(&1));
        assert_eq!(counts.get("as:3"), None);
    }

    #[test]
    fn a_type_cycles_through_its_states() {
        let state = TypeState::Any;
        assert_eq!(state.cycled(), TypeState::Included);
        assert_eq!(state.cycled().cycled(), TypeState::Excluded);
        assert_eq!(state.cycled().cycled().cycled(), TypeState::Any);
    }

    #[test]
    fn the_search_narrows_even_when_any_filter_may_match() {
        let mut list = items();
        list[0].title = "Glass Harbor".into();
        list[1].title = "Quiet Orbit".into();
        let filters = Filters {
            search: "harbor".into(),
            automatic: true,
            match_all: false,
            ..Filters::default()
        };
        assert_eq!(accepted(&filters, &list), ["ac:1"]);
        assert_eq!(filters.type_counts(list.iter()).get("as:3"), None);
    }

    /// An issue of the serie, about its chapter of this number if any.
    fn of(serie: i64, title: &str, chapter: Option<u32>, created_at: i64) -> Item {
        Item {
            serie: Some(serie),
            title: title.into(),
            place: chapter.map(ChapterPlace::numbered),
            created_at,
            ..item(&format!("{serie}:{chapter:?}"), "ac:0", true, chapter.is_some(), None)
        }
    }

    #[test]
    fn series_are_sorted_and_the_unknown_one_stays_last() {
        let list = vec![
            item("unknown", "ac:0", true, true, None),
            of(1, "beta", Some(1), 10),
            of(1, "beta", Some(2), 40),
            of(1, "beta", Some(3), 20),
            of(2, "Alpha", None, 30),
            of(2, "Alpha", Some(1), 25),
            of(3, "gamma", None, 50),
        ];
        let series = |mode, descending| -> Vec<Option<i64>> {
            let groups = Order { mode, descending }.group(list.clone());
            groups.iter().map(|group| group.serie).collect()
        };
        // By the newest issue, else by the oldest.
        assert_eq!(series(SortMode::Date, true), [Some(3), Some(1), Some(2), None]);
        assert_eq!(series(SortMode::Date, false), [Some(1), Some(2), Some(3), None]);
        assert_eq!(series(SortMode::Title, false), [Some(2), Some(1), Some(3), None]);
        assert_eq!(series(SortMode::Title, true), [Some(3), Some(1), Some(2), None]);
        assert_eq!(series(SortMode::Count, true), [Some(1), Some(2), Some(3), None]);
        assert_eq!(series(SortMode::Count, false), [Some(3), Some(2), Some(1), None]);
    }

    #[test]
    fn in_a_serie_its_own_issues_come_first_and_special_chapters_last() {
        let special = Item {
            key: "special".into(),
            special: true,
            ..of(1, "beta", Some(1), 0)
        };
        let list = vec![
            special,
            of(1, "beta", Some(10), 0),
            of(1, "beta", Some(9), 0),
            of(1, "beta", None, 0),
        ];
        let groups = Order::default().group(list);
        let keys: Vec<_> = groups[0].items.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(keys, ["1:None", "1:Some(9)", "1:Some(10)", "special"]);
    }

    #[test]
    fn picking_the_order_in_use_turns_it_round() {
        let mut order = Order::default();
        order.sort_by(SortMode::Date);
        assert!(!order.descending);
        order.sort_by(SortMode::Title);
        assert!(!order.descending);
        order.sort_by(SortMode::Count);
        assert!(order.descending);
    }

    #[test]
    fn missing_chapters_are_written_as_ranges() {
        let ranges = [(4, 4), (7, 9), (11, 12)].map(|(first, last)| ChapterRangeDto { first, last });
        assert_eq!(ranges_text(&ranges), "4, 7–9, 11, 12");
        assert_eq!(ranges_text(&[]), "");
    }

    #[test]
    fn the_posters_wanted_are_those_near_the_screen() {
        let row = |serie: i32| IssueRow {
            group: serie != 0,
            serie,
            ..IssueRow::default()
        };
        // Headers from 0, 30 and 60 to 80; the unknown serie has no poster.
        let rows = [row(1), row(0), row(2), row(0), row(3), row(-1)];
        let within = |part| series_within(rows.iter().cloned(), (20.0, 10.0), part);
        assert_eq!(within(-10.0..200.0), [1, 2, 3]);
        assert_eq!(within(20.0..60.0), [2]);
    }

    #[test]
    fn the_page_shows_the_issues_and_what_names_them() {
        let page = super::IssuesPage {
            state: Default::default(),
        };
        assert!(page.shows(&Change::Issues));
        assert!(page.shows(&Change::IssuesFailed(String::new())));
        assert!(page.shows(&Change::Catalog(Domain::Users)));
        assert!(!page.shows(&Change::Catalog(Domain::Tags)));
        assert!(!page.shows(&Change::Progress));
    }
}
