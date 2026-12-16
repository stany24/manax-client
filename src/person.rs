//! The page of a person: poster, description, and the series they worked on, filtered by role.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use manax_library::dto::permission::Permission;
use manax_library::dto::person::{PersonDto, PersonSerieDto, PersonUpdateDto};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::browse::full_name;
use crate::manga_updates::{self, Author, Candidate};
use crate::models::patch;
use crate::navigation::Page;
use crate::notices;
use crate::popup::{self, Form, Popup};
use crate::posters::{self, Owner};
use crate::prepare;
use crate::runtime::background;
use crate::store::{Change, Domain};
use crate::ui_int::to_ui;
use crate::{AppWindow, LinkedCard, PersonData, PopupData, PopupKind, RoleRow};

/// The sizes of the posters, in logical pixels.
const POSTER: (f32, f32) = (180.0, 240.0);
const SERIE_POSTER: (f32, f32) = (160.0, 240.0);

pub struct PersonPage {
    person_id: i64,
    state: RefCell<PersonState>,
}

#[derive(Default)]
struct PersonState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    /// The key of the error when the persons could not be loaded.
    error: Option<String>,
    /// The role the series are filtered by.
    role: Option<i64>,
    roles: Rc<VecModel<RoleRow>>,
    series: Rc<VecModel<LinkedCard>>,
    /// `None` while loading and when there is none.
    poster: Option<Option<slint::Image>>,
    serie_posters: HashMap<i64, Option<slint::Image>>,
    /// Set when the page closes, for the posters still queued.
    canceled: Arc<AtomicBool>,
    /// Asking MangaUpdates.
    enriching: bool,
}

impl PersonPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>, person_id: i64) -> Rc<Self> {
        let page = Rc::new(Self {
            person_id,
            state: RefCell::default(),
        });
        app.store().subscribe(&page, changed);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<PersonData>();

    data.on_open(bind!(app, |app, id| {
        // From the persons page and the person chips.
        app.open_page(Page::Person(PersonPage::new(&app, i64::from(id))));
    }));

    data.on_select_role(bind!(app, |app, role| {
        let Some(page) = app.current_person() else { return };
        page.state.borrow_mut().role = (role != 0).then_some(i64::from(role));
        render(&app, &page);
    }));

    data.on_edit(bind!(app, |app| {
        let Some(page) = app.current_person() else { return };
        let id = page.person_id;
        let Some(person) = person(&app, id) else { return };
        let popup = Popup::checked(
            PopupKind::Person,
            |form| update_of(form).is_valid(),
            move |api, form| async move { api.update_person(id, &update_of(&form)).await },
        );
        let form = Form {
            first_name: person.first_name.clone(),
            last_name: person.last_name.clone(),
            pseudonym: person.pseudonym.clone(),
            description: person.description.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_enrich(bind!(app, |app| {
        let Some(page) = app.current_person() else { return };
        enrich(&app, &page);
    }));

    data.on_delete(bind!(app, |app| {
        let Some(page) = app.current_person() else { return };
        let id = page.person_id;
        let Some(person) = person(&app, id) else { return };
        let popup = Popup::new(PopupKind::DeletePerson, move |api, _| async move {
            api.delete_person(id).await
        })
        // Back from the page of a person deleted from it.
        .then(move |app| {
            if app.current_person().is_some_and(|page| page.person_id == id) {
                app.go_back();
            }
        });
        let form = Form {
            name: full_name(&person),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));
}

fn update_of(form: &Form) -> PersonUpdateDto {
    PersonUpdateDto {
        first_name: form.first_name.clone(),
        last_name: form.last_name.clone(),
        pseudonym: form.pseudonym.clone(),
        description: form.description.clone(),
    }
}

fn person(app: &App, id: i64) -> Option<Rc<PersonDto>> {
    app.store().persons()?.into_iter().find(|person| person.id == id)
}

/// The name MangaUpdates is asked about: the real one, else the pseudonym.
fn search_name(person: &PersonDto) -> String {
    let real = format!("{} {}", person.first_name, person.last_name);
    match real.trim() {
        "" => person.pseudonym.trim().to_owned(),
        real => real.to_owned(),
    }
}

/// The candidate with the searched name, case, punctuation and spacing aside.
fn clear_match<'a>(candidates: &'a [Candidate], query: &str) -> Option<&'a Candidate> {
    fn normalized(name: &str) -> String {
        let kept: String = name.chars().filter(|c| !c.is_ascii_punctuation()).collect();
        kept.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
    }
    let query = normalized(query);
    candidates.iter().find(|candidate| normalized(&candidate.name) == query)
}

fn set_enriching(app: &Rc<App>, page: &Rc<PersonPage>, enriching: bool) {
    page.state.borrow_mut().enriching = enriching;
    render(app, page);
}

/// Fills from MangaUpdates: applies the author of the same name, else asks which of those found it is.
fn enrich(app: &Rc<App>, page: &Rc<PersonPage>) {
    if page.state.borrow().enriching {
        return;
    }
    let Some(person) = person(app, page.person_id) else {
        return;
    };
    set_enriching(app, page, true);
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let name = search_name(&person);
        tracing::info!(person = person.id, name, "searching MangaUpdates");
        let query = name.clone();
        match background(async move { manga_updates::search_authors(&query).await }).await {
            Err(error) => {
                tracing::warn!(person = person.id, %error, "MangaUpdates search failed");
                notices::show(&app, "EnrichFailed");
            }
            Ok(candidates) if candidates.is_empty() => notices::show(&app, "EnrichNotFound"),
            Ok(candidates) => {
                if let Some(found) = clear_match(&candidates, &name) {
                    apply(&app, person.id, found.id).await;
                } else if app.current_person().is_some_and(|current| Rc::ptr_eq(&current, &page)) {
                    // Not over another page, if this one was left meanwhile.
                    pick_author(&app, page.clone(), &name, candidates);
                }
            }
        }
        set_enriching(&app, &page, false);
    });
}

fn pick_author(app: &Rc<App>, page: Rc<PersonPage>, name: &str, candidates: Vec<Candidate>) {
    // Nothing goes to the server before the popup closes.
    let chosen = Arc::new(AtomicUsize::new(0));
    let choice = chosen.clone();
    let names: Vec<SharedString> = candidates
        .iter()
        .map(|candidate| candidate.name.as_str().into())
        .collect();
    let popup = Popup::new(PopupKind::PickAuthor, move |_, form| {
        choice.store(form.candidate.unwrap_or_default(), Ordering::Relaxed);
        async { Ok(()) }
    })
    .then(move |app| {
        let Some(candidate) = candidates.get(chosen.load(Ordering::Relaxed)) else {
            return;
        };
        let (app, page, author) = (app.clone(), page.clone(), candidate.id);
        set_enriching(&app, &page, true);
        App::spawn(async move {
            apply(&app, page.person_id, author).await;
            set_enriching(&app, &page, false);
        });
    });
    let form = Form {
        name: name.to_owned(),
        ..Form::default()
    };
    popup::open(app, popup, form);
    let window = app.window();
    window
        .global::<PopupData>()
        .set_candidates(ModelRc::from(Rc::new(VecModel::from(names))));
}

/// Gives the person the description and poster of this MangaUpdates author.
async fn apply(app: &Rc<App>, person_id: i64, author_id: i64) {
    let Author { description, image_url } = match background(manga_updates::author(author_id)).await {
        Ok(author) => author,
        Err(error) => {
            tracing::warn!(person = person_id, author = author_id, %error, "MangaUpdates author not read");
            notices::show(app, "EnrichFailed");
            return;
        }
    };
    if description.trim().is_empty() && image_url.trim().is_empty() {
        notices::show(app, "EnrichEmpty");
        return;
    }
    // Signed out or deleted meanwhile.
    let (Some(api), Some(person)) = (app.api(), person(app, person_id)) else {
        return;
    };
    let mut done = true;

    if !description.trim().is_empty() {
        let update = PersonUpdateDto {
            first_name: person.first_name.clone(),
            last_name: person.last_name.clone(),
            pseudonym: person.pseudonym.clone(),
            description,
        };
        let api = api.clone();
        if let Err(error) = background(async move { api.update_person(person_id, &update).await }).await {
            let key = app.failed(&error);
            notices::show(app, &key);
            done = false;
        }
    }

    if !image_url.trim().is_empty() {
        match background(async move { manga_updates::image(&image_url).await }).await {
            Ok(image) => {
                let upload = async move {
                    let image = prepare::image(&api, image, prepare::Kind::PersonPoster).await?;
                    api.set_person_poster(person_id, &image, "poster.jpg").await
                };
                match background(upload).await {
                    Ok(()) => reload_poster(app, person_id),
                    Err(error) => {
                        let key = app.failed(&error);
                        notices::show(app, &key);
                        done = false;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(person = person_id, %error, "MangaUpdates image not downloaded");
                notices::show(app, "EnrichFailed");
                done = false;
            }
        }
    }

    if done {
        notices::show(app, "EnrichSuccess");
    }
}

/// Fetches the poster again if the page of this person is shown; the others load it when opened.
fn reload_poster(app: &Rc<App>, person_id: i64) {
    let Some(page) = app.current_person().filter(|page| page.person_id == person_id) else {
        return;
    };
    page.state.borrow_mut().poster = None;
    render(app, &page);
}

/// Binds the page to the person view, loads what is missing and puts the scroll position back.
pub fn opened(app: &Rc<App>, page: &Rc<PersonPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        state.canceled = Arc::default();
        let window = app.window();
        let data = window.global::<PersonData>();
        data.set_roles(ModelRc::from(state.roles.clone()));
        data.set_series(ModelRc::from(state.series.clone()));
        state.scroll
    };
    load(app, page);
    render(app, page);
    app.window().global::<PersonData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<PersonPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<PersonData>().get_content_y();
    // Released; the response cache gives them back.
    state.canceled.store(true, Ordering::Relaxed);
    state.poster = None;
    state.serie_posters.clear();
}

fn load(app: &Rc<App>, page: &Rc<PersonPage>) {
    page.state.borrow_mut().error = None;
    app.store().ensure_catalogs(app);
    app.store().ensure_series(app);
}

/// The roles of the credits and the series of the ones with `role` (every one for `None`), each once, in the order of
/// the credits.
fn credits(credits: &[PersonSerieDto], role: Option<i64>) -> (Vec<i64>, Vec<i64>) {
    let mut seen = HashSet::new();
    let roles = credits
        .iter()
        .map(|credit| credit.person_role_id)
        .filter(|id| seen.insert(*id))
        .collect();
    let mut seen = HashSet::new();
    let series = credits
        .iter()
        .filter(|credit| role.is_none_or(|role| credit.person_role_id == role))
        .map(|credit| credit.serie_id)
        .filter(|id| seen.insert(*id))
        .collect();
    (roles, series)
}

/// Brings the view in step with the store.
fn render(app: &Rc<App>, page: &Rc<PersonPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<PersonData>();
    data.set_can_write(store.can(Permission::WritePersons));
    data.set_can_delete(store.can(Permission::DeletePersons));

    let person = person(app, page.person_id);
    data.set_known(person.is_some());
    let mut state = page.state.borrow_mut();
    let Some(person) = person else {
        let status = match store.persons() {
            Some(_) => "PersonDoesNotExist",
            None => state.error.as_deref().unwrap_or("Loading"),
        };
        data.set_status(status.into());
        return;
    };
    data.set_status(Default::default());

    let (mut roles, mut series) = credits(&person.series, state.role);
    // The role filtered by is gone.
    if state.role.is_some_and(|role| !roles.contains(&role)) {
        state.role = None;
        (roles, series) = credits(&person.series, None);
    }
    let names: HashMap<i64, String> = store
        .person_roles()
        .unwrap_or_default()
        .iter()
        .map(|role| (role.id, role.name.clone()))
        .collect();
    let roles = roles
        .iter()
        .map(|id| RoleRow {
            id: to_ui(*id),
            name: names.get(id).cloned().unwrap_or_else(|| id.to_string()).into(),
        })
        .collect();
    patch(&state.roles, roles, |role| role.id);

    let series: Vec<_> = series.iter().filter_map(|id| store.serie(*id)).collect();
    let cards = series
        .iter()
        .map(|serie| LinkedCard {
            id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            poster: state
                .serie_posters
                .get(&serie.id)
                .cloned()
                .flatten()
                .unwrap_or_default(),
            // No relation to show.
            relation: -1,
        })
        .collect();
    patch(&state.series, cards, |card| card.id);

    data.set_name(full_name(&person).into());
    data.set_description(person.description.as_str().into());
    data.set_enriching(state.enriching);
    data.set_selected_role(to_ui(state.role.unwrap_or(0)));
    data.set_poster(state.poster.clone().flatten().unwrap_or_default());

    let missing: Vec<i64> = series
        .iter()
        .map(|serie| serie.id)
        .filter(|id| !state.serie_posters.contains_key(id))
        .collect();
    for &id in &missing {
        state.serie_posters.insert(id, None);
    }
    let poster_missing = state.poster.is_none();
    if poster_missing {
        state.poster = Some(None);
    }
    let canceled = state.canceled.clone();
    drop(state);

    for id in missing {
        load_poster(app, page, Owner::Serie(id), SERIE_POSTER, canceled.clone());
    }
    if poster_missing {
        load_poster(app, page, Owner::Person(page.person_id), POSTER, canceled);
    }
}

fn load_poster(app: &Rc<App>, page: &Rc<PersonPage>, owner: Owner, size: (f32, f32), canceled: Arc<AtomicBool>) {
    let weak_app = Rc::downgrade(app);
    let page = Rc::downgrade(page);
    posters::fetch(app, owner, size, canceled, move |image| {
        let (Some(app), Some(page)) = (weak_app.upgrade(), page.upgrade()) else {
            return;
        };
        {
            let mut state = page.state.borrow_mut();
            let slot = match owner {
                Owner::Serie(id) => state.serie_posters.get_mut(&id),
                Owner::Person(_) => state.poster.as_mut(),
            };
            // Closed meanwhile.
            let Some(slot) = slot else { return };
            *slot = Some(image);
        }
        render(&app, &page);
    });
}

/// Follows the store.
fn changed(app: &Rc<App>, page: &Rc<PersonPage>, change: &Change) {
    if !page.state.borrow().shown {
        return;
    }
    match change {
        Change::Resync => load(app, page),
        Change::CatalogFailed(Domain::Persons, key) => page.state.borrow_mut().error = Some(key.clone()),
        Change::Poster(id) => {
            if page.state.borrow_mut().serie_posters.remove(id).is_none() {
                return;
            }
        }
        // Missing again: the render fetches it.
        Change::PersonPoster(id) if *id == page.person_id => page.state.borrow_mut().poster = None,
        Change::Catalog(Domain::Persons | Domain::PersonRoles)
        | Change::SeriesLoaded
        | Change::Serie(_)
        | Change::SerieRemoved(_)
        | Change::Permissions => {}
        _ => return,
    }
    render(app, page);
}

#[cfg(test)]
mod tests {
    use manax_library::dto::person::{PersonDto, PersonSerieDto};

    use super::{Form, clear_match, credits, search_name, update_of};
    use crate::manga_updates::Candidate;

    #[test]
    fn the_real_name_is_searched_before_the_pseudonym() {
        let person = |first: &str, last: &str| PersonDto {
            first_name: first.into(),
            last_name: last.into(),
            pseudonym: "ONE".into(),
            id: 1,
            description: String::new(),
            serie_ids: Vec::new(),
            series: Vec::new(),
        };
        assert_eq!(search_name(&person("Eiichiro", "Oda")), "Eiichiro Oda");
        assert_eq!(search_name(&person("", "Oda")), "Oda");
        assert_eq!(search_name(&person("", " ")), "ONE");
    }

    #[test]
    fn a_clear_match_ignores_case_punctuation_and_spacing() {
        let candidates: Vec<Candidate> = ["ODA Eiichiro", "ODA, Tomohito"]
            .iter()
            .zip(1..)
            .map(|(name, id)| Candidate {
                id,
                name: (*name).into(),
            })
            .collect();
        assert_eq!(
            clear_match(&candidates, " oda  tomohito").map(|found| found.id),
            Some(2)
        );
        assert!(clear_match(&candidates, "Oda").is_none());
    }

    #[test]
    fn series_are_listed_once_and_filtered_by_role() {
        let credit = |serie_id, person_role_id| PersonSerieDto {
            serie_id,
            person_role_id,
        };
        let all = [credit(2, 10), credit(1, 11), credit(2, 11)];
        assert_eq!(credits(&all, None), (vec![10, 11], vec![2, 1]));
        assert_eq!(credits(&all, Some(11)), (vec![10, 11], vec![1, 2]));
        assert_eq!(credits(&all, Some(10)), (vec![10, 11], vec![2]));
    }

    #[test]
    fn an_edited_person_needs_one_name() {
        let pseudonym = Form {
            pseudonym: "ONE".into(),
            ..Form::default()
        };
        assert!(update_of(&pseudonym).is_valid());
        assert!(!update_of(&Form::default()).is_valid());
    }
}
