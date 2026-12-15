//! The home page: the recent tab, then one tab per library with its filtered grid. The categories page is the same
//! page with one tab per category of the user and no recent tab.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonDto;
use manax_library::dto::user_category::UserCategoryDto;
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::app::App;
use crate::filter::{Choice, Filter, SortMode};
use crate::models::patch;
use crate::recent::{self, Recent};
use crate::series::{self, SeriesPage, Source};
use crate::store::{Change, Domain};
use crate::{AppWindow, BrowseData, BrowseTab, PersonOption, TagOption, categories, collate};

/// The tab id of the recent tab, and of no tab on the categories page; library and category ids start at 1.
const RECENT: i64 = 0;
const SEARCH_DELAY: Duration = Duration::from_millis(250);
/// Persons offered under the person search.
const SUGGESTIONS: usize = 8;

pub struct BrowsePage {
    kind: Kind,
    state: RefCell<BrowseState>,
}

enum Kind {
    Home(Rc<Recent>),
    Categories(RefCell<Categories>),
}

/// The categories of the user. The server pushes no event for them: they are loaded when the page opens and after
/// each change of its own ([`categories::reload`]).
#[derive(Default)]
pub struct Categories {
    /// `None` until loaded.
    pub list: Option<Vec<UserCategoryDto>>,
    /// The key of the error when they could not be loaded.
    pub error: Option<String>,
}

#[derive(Default)]
struct BrowseState {
    /// The library shown, or `RECENT`.
    selected: i64,
    /// Made when their tab is first shown; each keeps its filter and scroll position.
    grids: HashMap<i64, Rc<SeriesPage>>,
    /// A key of `Texts`.
    status: String,
    tabs: Rc<VecModel<BrowseTab>>,
    tags: Rc<VecModel<TagOption>>,
    person_query: String,
    search_timer: Rc<Timer>,
}

impl BrowsePage {
    /// The home page. Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        Self::make(app, Kind::Home(Recent::new(app)))
    }

    /// The categories page. Follows the store as long as it lives.
    pub fn categories(app: &Rc<App>) -> Rc<Self> {
        Self::make(app, Kind::Categories(RefCell::default()))
    }

    fn make(app: &Rc<App>, kind: Kind) -> Rc<Self> {
        let page = Rc::new(Self {
            kind,
            state: RefCell::default(),
        });
        app.store().subscribe(&page, changed);
        page
    }

    fn recent(&self) -> Option<Rc<Recent>> {
        match &self.kind {
            Kind::Home(recent) => Some(recent.clone()),
            Kind::Categories(_) => None,
        }
    }

    /// The categories of the categories page; `None` on the home page.
    pub fn with_categories<R>(&self, work: impl FnOnce(&mut Categories) -> R) -> Option<R> {
        match &self.kind {
            Kind::Home(_) => None,
            Kind::Categories(categories) => Some(work(&mut categories.borrow_mut())),
        }
    }

    /// The grid of the tab shown, when it is a library's.
    pub fn grid(&self) -> Option<Rc<SeriesPage>> {
        let state = self.state.borrow();
        state.grids.get(&state.selected).cloned()
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<BrowseData>();
    recent::attach(app, window, |app| app.current_browse().and_then(|page| page.recent()));

    let on = |work: fn(&Rc<App>, &Rc<BrowsePage>, i32)| {
        let weak = Rc::downgrade(app);
        move |value: i32| {
            let Some(app) = weak.upgrade() else { return };
            let Some(page) = app.current_browse() else { return };
            work(&app, &page, value);
        }
    };

    data.on_select_tab(on(|app, page, id| select(app, page, id as i64)));
    data.on_cycle_status(on(|app, page, index| {
        edit(app, page, |grid| grid.with_filter(|f| f.cycle_status(index as usize)));
    }));
    data.on_cycle_tag(on(|app, page, id| {
        edit(app, page, |grid| grid.with_filter(|f| f.cycle_tag(id as i64)));
    }));
    data.on_clear_status(on(|app, page, index| {
        edit(app, page, |grid| {
            grid.with_filter(|f| {
                if let Some(choice) = f.statuses.get_mut(index as usize) {
                    *choice = Choice::Off;
                }
            });
        });
    }));
    data.on_clear_tag(on(|app, page, id| {
        edit(app, page, |grid| {
            grid.with_filter(|f| f.tags.remove(&(id as i64)));
        });
    }));
    let weak = Rc::downgrade(app);
    data.on_clear_filters(move || {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_browse() else { return };
        edit(&app, &page, |grid| grid.with_filter(Filter::clear));
    });
    data.on_set_match_all(on(|app, page, all| {
        edit(app, page, |grid| grid.with_filter(|f| f.match_all_tags = all != 0));
    }));
    data.on_sort_by(on(|app, page, index| {
        let Some(mode) = SortMode::from_index(index) else {
            return;
        };
        edit(app, page, |grid| grid.with_filter(|f| f.sort_by(mode)));
    }));
    data.on_add_person(on(|app, page, id| {
        page.state.borrow_mut().person_query.clear();
        app.window().global::<BrowseData>().set_person_query(Default::default());
        edit(app, page, |grid| {
            grid.with_filter(|f| f.persons.insert(id as i64));
        });
    }));
    data.on_remove_person(on(|app, page, id| {
        edit(app, page, |grid| {
            grid.with_filter(|f| f.persons.remove(&(id as i64)));
        });
    }));

    let weak = Rc::downgrade(app);
    data.on_person_search(move |query| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_browse() else { return };
        page.state.borrow_mut().person_query = query.into();
        show_persons(&app, &page);
    });

    let weak = Rc::downgrade(app);
    data.on_search_edited(move |text| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_browse() else { return };
        let Some(grid) = page.grid() else { return };
        grid.with_filter(|filter| filter.search = text.into());
        let timer = page.state.borrow().search_timer.clone();
        let weak = Rc::downgrade(&app);
        let grid = Rc::downgrade(&grid);
        timer.start(TimerMode::SingleShot, SEARCH_DELAY, move || {
            if let (Some(app), Some(grid)) = (weak.upgrade(), grid.upgrade()) {
                series::refilter(&app, &grid);
            }
        });
    });
}

/// Changes the filter of the tab shown, and shows it.
fn edit(app: &Rc<App>, page: &Rc<BrowsePage>, change: impl FnOnce(&SeriesPage)) {
    let Some(grid) = page.grid() else { return };
    change(&grid);
    series::refilter(app, &grid);
    show_filter(app, page);
}

/// Binds the page to the browse view, loads what it needs and shows its tab.
pub fn opened(app: &Rc<App>, page: &Rc<BrowsePage>) {
    {
        let state = page.state.borrow();
        let data = app.window();
        let data = data.global::<BrowseData>();
        data.set_tabs(ModelRc::from(state.tabs.clone()));
        data.set_tags(ModelRc::from(state.tags.clone()));
        data.set_status(state.status.as_str().into());
        data.set_person_query(state.person_query.as_str().into());
        data.set_home(page.recent().is_some());
    }
    app.store().ensure_catalogs(app);
    app.store().ensure_series(app);
    if page.recent().is_none() {
        categories::opened(app);
    }
    sync_tabs(app, page);
    show_tab(app, page);
}

pub fn closed(app: &Rc<App>, page: &Rc<BrowsePage>) {
    hide_tab(app, page);
}

pub fn is_current(app: &Rc<App>, page: &Rc<BrowsePage>) -> bool {
    app.current_browse().is_some_and(|current| Rc::ptr_eq(&current, page))
}

fn select(app: &Rc<App>, page: &Rc<BrowsePage>, id: i64) {
    if page.state.borrow().selected == id {
        return;
    }
    hide_tab(app, page);
    {
        let mut state = page.state.borrow_mut();
        state.selected = id;
        state.person_query.clear();
    }
    app.window().global::<BrowseData>().set_person_query(Default::default());
    show_tab(app, page);
}

fn show_tab(app: &Rc<App>, page: &Rc<BrowsePage>) {
    let selected = page.state.borrow().selected;
    app.window().global::<BrowseData>().set_selected(selected as i32);
    if selected == RECENT {
        if let Some(recent) = page.recent() {
            recent::opened(app, &recent);
        }
        return;
    }
    let source = match page.recent() {
        Some(_) => Source::Library(selected),
        None => category_source(page, selected),
    };
    let grid = page
        .state
        .borrow_mut()
        .grids
        .entry(selected)
        .or_insert_with(|| SeriesPage::new(app, source))
        .clone();
    series::opened(app, &grid);
    show_filter(app, page);
}

fn hide_tab(app: &Rc<App>, page: &Rc<BrowsePage>) {
    match page.grid() {
        Some(grid) => series::closed(app, &grid),
        None => {
            if let Some(recent) = page.recent() {
                recent::closed(&recent);
            }
        }
    }
}

/// The series of this category, as last loaded.
fn category_source(page: &BrowsePage, id: i64) -> Source {
    let ids = page.with_categories(|categories| {
        categories
            .list
            .iter()
            .flatten()
            .find(|category| category.id == id)
            .map(|category| category.serie_ids.iter().copied().collect())
    });
    Source::Category(ids.flatten().unwrap_or_default())
}

/// One tab per library, by name, or per category, in the user's order. The tab of a library that is gone gives way
/// to the recent one, that of a category to the first one.
pub fn sync_tabs(app: &Rc<App>, page: &Rc<BrowsePage>) {
    let tabs: Vec<(i64, String)> = match &page.kind {
        Kind::Home(_) => {
            let Some(mut libraries) = app.store().libraries() else {
                return;
            };
            libraries.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
            libraries
                .into_iter()
                .map(|library| (library.id, library.name.clone()))
                .collect()
        }
        Kind::Categories(categories) => {
            let categories = categories.borrow();
            let Some(list) = &categories.list else { return };
            list.iter()
                .map(|category| (category.id, category.name.clone()))
                .collect()
        }
    };
    let ids: HashSet<i64> = tabs.iter().map(|(id, _)| *id).collect();
    let grids: Vec<(i64, Rc<SeriesPage>)> = {
        let mut state = page.state.borrow_mut();
        state.grids.retain(|id, _| ids.contains(id));
        state.grids.iter().map(|(id, grid)| (*id, grid.clone())).collect()
    };
    if page.recent().is_none() {
        for (id, grid) in grids {
            series::set_source(app, &grid, category_source(page, id));
        }
    }
    let selected = page.state.borrow().selected;
    let fallback = match page.recent() {
        Some(_) => RECENT,
        None => tabs.first().map_or(RECENT, |(id, _)| *id),
    };
    if selected != fallback && !ids.contains(&selected) {
        if is_current(app, page) {
            select(app, page, fallback);
        } else {
            page.state.borrow_mut().selected = fallback;
        }
    }
    let tabs = tabs
        .iter()
        .map(|(id, name)| BrowseTab {
            id: *id as i32,
            name: name.as_str().into(),
        })
        .collect();
    patch(&page.state.borrow().tabs, tabs, |tab| tab.id);
}

pub fn set_status(app: &Rc<App>, page: &Rc<BrowsePage>, status: String) {
    if is_current(app, page) {
        app.window().global::<BrowseData>().set_status(status.as_str().into());
    }
    page.state.borrow_mut().status = status;
}

/// Shows the filter of the grid on screen.
fn show_filter(app: &Rc<App>, page: &Rc<BrowsePage>) {
    if !is_current(app, page) {
        return;
    }
    let Some(grid) = page.grid() else { return };
    let window = app.window();
    let data = window.global::<BrowseData>();
    let mut tags = app.store().tags().unwrap_or_default();
    tags.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    let tags = grid.with_filter(|filter| {
        data.set_search(filter.search.as_str().into());
        data.set_status_states(ModelRc::from(Rc::new(VecModel::from(
            filter.statuses.map(state_number).to_vec(),
        ))));
        data.set_match_all(filter.match_all_tags);
        data.set_sort(filter.sort as i32);
        data.set_descending(filter.descending);
        tags.iter()
            .map(|tag| TagOption {
                id: tag.id as i32,
                name: tag.name.as_str().into(),
                state: state_number(filter.tag(tag.id)),
            })
            .collect::<Vec<_>>()
    });
    let chosen: Vec<TagOption> = tags.iter().filter(|tag| tag.state != 0).cloned().collect();
    data.set_chosen_tags(ModelRc::from(Rc::new(VecModel::from(chosen))));
    patch(&page.state.borrow().tags, tags, |tag| tag.id);
    show_persons(app, page);
}

/// The numbers `ui/filter.slint` colors the buttons by.
fn state_number(choice: Choice) -> i32 {
    match choice {
        Choice::Off => 0,
        Choice::Included => 1,
        Choice::Excluded => 2,
    }
}

/// The chosen persons, and the ones matching the person search.
fn show_persons(app: &Rc<App>, page: &Rc<BrowsePage>) {
    let Some(grid) = page.grid() else { return };
    let window = app.window();
    let data = window.global::<BrowseData>();
    let mut persons: Vec<(String, i64)> = app
        .store()
        .persons()
        .unwrap_or_default()
        .iter()
        .map(|person| (full_name(person), person.id))
        .collect();
    persons.sort_by(|a, b| collate::compare(&a.0, &b.0).then(a.1.cmp(&b.1)));
    let chosen = grid.with_filter(|filter| filter.persons.clone());
    let query = page.state.borrow().person_query.trim().to_lowercase();
    let option = |(name, id): &(String, i64)| PersonOption {
        id: *id as i32,
        name: name.as_str().into(),
    };
    let selected: Vec<PersonOption> = persons
        .iter()
        .filter(|(_, id)| chosen.contains(id))
        .map(option)
        .collect();
    let suggestions: Vec<PersonOption> = persons
        .iter()
        .filter(|(name, id)| !query.is_empty() && !chosen.contains(id) && collate::contains(name, &query))
        .take(SUGGESTIONS)
        .map(option)
        .collect();
    data.set_show_persons(persons_on(app));
    data.set_has_persons(!persons.is_empty());
    data.set_persons(ModelRc::from(Rc::new(VecModel::from(selected))));
    data.set_suggestions(ModelRc::from(Rc::new(VecModel::from(suggestions))));
}

/// Whether the person filter is offered: the feature is on and the user may read persons.
fn persons_on(app: &Rc<App>) -> bool {
    let store = app.store();
    store.feature(FeatureType::Persons) && store.can(Permission::ReadPersons)
}

/// "First 'Pseudonym' Last".
pub fn full_name(person: &PersonDto) -> String {
    let (first, last, pseudonym) = (&person.first_name, &person.last_name, &person.pseudonym);
    if pseudonym.trim().is_empty() {
        format!("{first} {last}").trim().to_owned()
    } else if first.trim().is_empty() && last.trim().is_empty() {
        pseudonym.clone()
    } else {
        format!("{first} '{pseudonym}' {last}").trim().to_owned()
    }
}

/// Follows the store: the libraries, and the tags and persons the filters offer.
fn changed(app: &Rc<App>, page: &Rc<BrowsePage>, change: &Change) {
    match change {
        Change::Resync if is_current(app, page) => {
            app.store().ensure_catalogs(app);
            app.store().ensure_series(app);
            if page.recent().is_none() {
                categories::reload(app);
            }
        }
        Change::Catalog(Domain::Libraries) if page.recent().is_some() => {
            set_status(app, page, String::new());
            sync_tabs(app, page);
        }
        Change::CatalogFailed(Domain::Libraries, key) if page.recent().is_some() => set_status(app, page, key.clone()),
        Change::Catalog(domain @ (Domain::Tags | Domain::Persons)) => {
            // A tag or person that is gone no longer filters.
            let kept: Option<HashSet<i64>> = match domain {
                Domain::Tags => app.store().tags().map(|tags| tags.iter().map(|tag| tag.id).collect()),
                _ => app
                    .store()
                    .persons()
                    .map(|persons| persons.iter().map(|person| person.id).collect()),
            };
            let Some(kept) = kept else { return };
            let grids: Vec<Rc<SeriesPage>> = page.state.borrow().grids.values().cloned().collect();
            for grid in grids {
                grid.with_filter(|filter| match domain {
                    Domain::Tags => filter.tags.retain(|id, _| kept.contains(id)),
                    _ => filter.persons.retain(|id| kept.contains(id)),
                });
                series::refilter(app, &grid);
            }
            show_filter(app, page);
        }
        Change::Features => {
            // With the person filter gone, no person filters.
            if !persons_on(app) {
                let grids: Vec<Rc<SeriesPage>> = page.state.borrow().grids.values().cloned().collect();
                for grid in grids {
                    if grid.with_filter(|filter| !filter.persons.is_empty()) {
                        grid.with_filter(|filter| filter.persons.clear());
                        series::refilter(app, &grid);
                    }
                }
            }
            show_filter(app, page);
        }
        _ => {}
    }
}
