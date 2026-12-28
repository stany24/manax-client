//! The issues page: what the server found (automatic) and what users reported, of
//! chapters and series, filtered by origin, scope, library and type of problem, newest or oldest first. Opening an
//! issue replaces the file of its chapter or opens its serie; a reported one can be closed.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::ManaxApi;
use manax_library::dto::action::Action;
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::issue::{IssueChapterAutomaticType, IssueSerieAutomaticType};
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::user::UserDto;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::models::patch;
use crate::navigation::Page;
use crate::serie_page::SeriePage;
use crate::store::{Change, Domain, Stage, Store};
use crate::ui_int::to_ui;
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
    pub newest_first: bool,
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
            newest_first: true,
            types: HashMap::new(),
        }
    }
}

/// What the filters look at in an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub key: String,
    /// `ac:`, `as:`, `rc:` or `rs:` and the number of the automatic problem or the id of the reported one.
    pub type_id: String,
    pub automatic: bool,
    pub about_chapter: bool,
    pub library: Option<i64>,
    pub created_at: i64,
}

impl Filters {
    pub fn accepts(&self, item: &Item) -> bool {
        if self.types.get(&item.type_id) == Some(&TypeState::Excluded) {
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

    /// Sorts by date, ties by key so the order does not move.
    pub fn sort(&self, items: &mut [Item]) {
        items.sort_by(|a, b| {
            let order = a.created_at.cmp(&b.created_at).then_with(|| a.key.cmp(&b.key));
            if self.newest_first { order.reverse() } else { order }
        });
    }
}

/// What opening or closing an issue does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Chapter { chapter: i64, closes: Option<i64> },
    Serie { serie: i64, closes: Option<i64> },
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
            filters.newest_first = data.get_newest_first();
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

    data.on_open(bind!(app, |app, key| {
        let Some(page) = app.current_issues() else { return };
        let target = page.state.borrow().targets.get(key.as_str()).cloned();
        match target {
            Some(Target::Chapter { chapter, .. }) => open_chapter(&app, chapter),
            Some(Target::Serie { serie, .. }) => open_serie(&app, serie),
            None => {}
        }
    }));

    data.on_close(bind!(app, |app, key| {
        let Some(page) = app.current_issues() else { return };
        let target = page.state.borrow().targets.get(key.as_str()).cloned();
        let (chapter, id) = match target {
            Some(Target::Chapter { closes: Some(id), .. }) => (true, id),
            Some(Target::Serie { closes: Some(id), .. }) => (false, id),
            _ => return,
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

/// Replaces the file of the chapter; a user who cannot, sees its serie.
fn open_chapter(app: &Rc<App>, chapter_id: i64) {
    let store = app.store();
    let Some(chapter) = store.issue_chapter(chapter_id) else {
        return;
    };
    if store.allows_action(Action::ReplaceChapter) {
        replace::open(app, &chapter);
    } else {
        open_serie(app, chapter.serie_id);
    }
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
        data.set_newest_first(filters.newest_first);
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
    let mut items: Vec<Item> = issues
        .iter()
        .map(|issue| issue.item.clone())
        .filter(|item| state.filters.accepts(item))
        .collect();
    state.filters.sort(&mut items);
    let mut by_key: HashMap<String, Issue> = issues
        .into_iter()
        .map(|issue| (issue.item.key.clone(), issue))
        .collect();
    let mut rows = Vec::with_capacity(items.len());
    let mut targets = HashMap::new();
    for item in &items {
        if let Some(issue) = by_key.remove(&item.key) {
            targets.insert(item.key.clone(), issue.target);
            rows.push(issue.row);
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

fn library_of_serie(store: &Store, serie_id: i64) -> Option<i64> {
    store.serie(serie_id).and_then(|serie| serie.library_id)
}

/// The number of a chapter, once the chapter is fetched.
fn chapter_number(chapter: Option<&ChapterDto>) -> SharedString {
    chapter
        .and_then(|chapter| Some(chapter.number?.to_string()))
        .unwrap_or_default()
        .into()
}

fn serie_title(serie: Option<&SerieDto>) -> SharedString {
    serie.map(|serie| serie.title.as_str()).unwrap_or_default().into()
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

fn automatic_chapter_issues(store: &Store) -> Vec<Issue> {
    let mut issues = Vec::new();
    for issue in store.automatic_chapter_issues().unwrap_or_default() {
        // The serie of a chapter issue, and its number, once the chapter is fetched.
        let chapter = store.issue_chapter(issue.chapter_id);
        let type_id = format!("ac:{}", issue.problem as i32);
        // One row per problem: a chapter can have several.
        let key = format!("ac:{}:{}", issue.chapter_id, issue.problem as i32);
        issues.push(Issue {
            item: Item {
                key: key.clone(),
                type_id,
                automatic: true,
                about_chapter: true,
                library: chapter
                    .as_ref()
                    .and_then(|chapter| library_of_serie(store, chapter.serie_id)),
                created_at: issue.created_at.timestamp_millis(),
            },
            row: IssueRow {
                key: key.into(),
                automatic: true,
                problem_key: chapter_problem_key(issue.problem).into(),
                subject_kind: if chapter.is_some() { 1 } else { 0 },
                subject: chapter_number(chapter.as_deref()),
                date: date(&issue.created_at.format(DATE)),
                ..IssueRow::default()
            },
            target: Target::Chapter {
                chapter: issue.chapter_id,
                closes: None,
            },
        });
    }
    issues
}

fn automatic_serie_issues(store: &Store) -> Vec<Issue> {
    let mut issues = Vec::new();
    for issue in store.automatic_serie_issues().unwrap_or_default() {
        let serie = store.serie(issue.serie_id);
        // One row per problem: a serie can have several.
        let key = format!("as:{}:{}", issue.serie_id, issue.problem as i32);
        issues.push(Issue {
            item: Item {
                key: key.clone(),
                type_id: format!("as:{}", issue.problem as i32),
                automatic: true,
                about_chapter: false,
                library: serie.as_ref().and_then(|serie| serie.library_id),
                created_at: issue.created_at.timestamp_millis(),
            },
            row: IssueRow {
                key: key.into(),
                automatic: true,
                problem_key: serie_problem_key(issue.problem).into(),
                subject_kind: if serie.is_some() { 2 } else { 0 },
                subject: serie_title(serie.as_deref()),
                date: date(&issue.created_at.format(DATE)),
                ..IssueRow::default()
            },
            target: Target::Serie {
                serie: issue.serie_id,
                closes: None,
            },
        });
    }
    issues
}

fn reported_chapter_issues(store: &Store, users: Option<&[Rc<UserDto>]>) -> Vec<Issue> {
    let can_close = store.can(Permission::DeleteIssues);
    let problems = store.chapter_problems().unwrap_or_default();
    let mut issues = Vec::new();
    for issue in store.reported_chapter_issues().unwrap_or_default() {
        let chapter = store.issue_chapter(issue.chapter_id);
        let reporter = reporter_of(users, issue.user_id);
        let known = chapter.is_some() && reporter.is_some();
        let key = format!("rc:{}", issue.id);
        issues.push(Issue {
            item: Item {
                key: key.clone(),
                type_id: format!("rc:{}", issue.problem_id),
                automatic: false,
                about_chapter: true,
                library: chapter
                    .as_ref()
                    .and_then(|chapter| library_of_serie(store, chapter.serie_id)),
                created_at: issue.created_at.timestamp_millis(),
            },
            row: IssueRow {
                key: key.into(),
                closable: can_close,
                problem: problem_name(&problems, issue.problem_id).into(),
                subject_kind: if known { 1 } else { 0 },
                subject: chapter_number(chapter.as_deref()),
                reporter_deleted: matches!(reporter, Some(None)),
                reporter: reporter.flatten().unwrap_or_default().into(),
                date: date(&issue.created_at.format(DATE)),
                ..IssueRow::default()
            },
            target: Target::Chapter {
                chapter: issue.chapter_id,
                closes: Some(issue.id),
            },
        });
    }
    issues
}

fn reported_serie_issues(store: &Store, users: Option<&[Rc<UserDto>]>) -> Vec<Issue> {
    let can_close = store.can(Permission::DeleteIssues);
    let problems = store.serie_problems().unwrap_or_default();
    let mut issues = Vec::new();
    for issue in store.reported_serie_issues().unwrap_or_default() {
        let serie = store.serie(issue.serie_id);
        let reporter = reporter_of(users, issue.user_id);
        let known = serie.is_some() && reporter.is_some();
        let key = format!("rs:{}", issue.id);
        issues.push(Issue {
            item: Item {
                key: key.clone(),
                type_id: format!("rs:{}", issue.problem_id),
                automatic: false,
                about_chapter: false,
                library: serie.as_ref().and_then(|serie| serie.library_id),
                created_at: issue.created_at.timestamp_millis(),
            },
            row: IssueRow {
                key: key.into(),
                closable: can_close,
                problem: problem_name(&problems, issue.problem_id).into(),
                subject_kind: if known { 2 } else { 0 },
                subject: serie_title(serie.as_deref()),
                reporter_deleted: matches!(reporter, Some(None)),
                reporter: reporter.flatten().unwrap_or_default().into(),
                date: date(&issue.created_at.format(DATE)),
                ..IssueRow::default()
            },
            target: Target::Serie {
                serie: issue.serie_id,
                closes: Some(issue.id),
            },
        });
    }
    issues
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
}

#[cfg(test)]
mod tests {
    use super::{Filters, Item, TypeState};
    use crate::store::{Change, Domain};
    use crate::view::View;

    fn item(key: &str, type_id: &str, automatic: bool, about_chapter: bool, library: Option<i64>) -> Item {
        Item {
            key: key.into(),
            type_id: type_id.into(),
            automatic,
            about_chapter,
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
    fn issues_are_sorted_by_date_then_key() {
        let mut list = items();
        list[0].created_at = 5;
        list[1].created_at = 5;
        let mut filters = Filters::default();
        filters.sort(&mut list);
        let keys: Vec<_> = list.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(keys, ["as:2", "ac:1", "rs:4", "rc:3"]);
        filters.newest_first = false;
        filters.sort(&mut list);
        let keys: Vec<_> = list.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(keys, ["rc:3", "rs:4", "ac:1", "as:2"]);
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
