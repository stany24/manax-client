//! The page of a person: poster, description, and the series they worked on, filtered by role.

use std::cell::{RefCell, RefMut};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use manax_library::api::ManaxApi;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::{PersonDto, PersonSerieDto, PersonUpdateDto};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Slots};
use crate::browse::full_name;
use crate::manga_updates::{self, Author, Candidate};
use crate::models::patch;
use crate::navigation::Page;
use crate::notices;
use crate::popup::{self, Form, Popup};
use crate::prepare;
use crate::runtime::background;
use crate::store::{Change, Domain};
use crate::ui_int::{to_ui, ui_index};
use crate::view::{self, View};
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
    /// The role the series are filtered by.
    role: Option<i64>,
    roles: Rc<VecModel<RoleRow>>,
    series: Rc<VecModel<LinkedCard>>,
    /// The person's poster and those of the series.
    posters: Slots<slint::Image>,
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
        view::subscribe(app, &page);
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
        let form = PersonForm {
            first_name: person.first_name.clone(),
            last_name: person.last_name.clone(),
            pseudonym: person.pseudonym.clone(),
            description: person.description.clone(),
        };
        let popup = Popup::checked(PopupKind::Person, form, update_of, move |api, person| async move {
            api.update_person(id, &person).await
        });
        popup::open(&app, popup);
    }));

    data.on_enrich(bind!(app, |app| {
        let Some(page) = app.current_person() else { return };
        enrich(&app, &page);
    }));

    data.on_delete(bind!(app, |app| {
        let Some(page) = app.current_person() else { return };
        let id = page.person_id;
        let Some(person) = person(&app, id) else { return };
        let popup = Popup::confirmation(PopupKind::DeletePerson, full_name(&person), move |api| async move {
            api.delete_person(id).await
        })
        // Back from the page of a person deleted from it.
        .then(move |app| {
            if app.current_person().is_some_and(|page| page.person_id == id) {
                app.go_back();
            }
        });
        popup::open(&app, popup);
    }));
}

/// The fields of a person.
#[derive(Default)]
pub struct PersonForm {
    pub first_name: String,
    pub last_name: String,
    pub pseudonym: String,
    pub description: String,
}

impl Form for PersonForm {
    type Value = PersonForm;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_first_name(self.first_name.as_str().into());
        data.set_last_name(self.last_name.as_str().into());
        data.set_pseudonym(self.pseudonym.as_str().into());
        data.set_description(self.description.as_str().into());
    }

    fn read(&self, app: &Rc<App>) -> Option<PersonForm> {
        let window = app.window();
        let data = window.global::<PopupData>();
        Some(PersonForm {
            first_name: popup::trimmed(data.get_first_name()),
            last_name: popup::trimmed(data.get_last_name()),
            pseudonym: popup::trimmed(data.get_pseudonym()),
            description: popup::trimmed(data.get_description()),
        })
    }
}

/// The author picked among those found for this name, by position.
struct AuthorForm {
    name: String,
    candidates: Vec<SharedString>,
}

impl Form for AuthorForm {
    type Value = usize;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_name(self.name.as_str().into());
        data.set_candidates(ModelRc::from(Rc::new(VecModel::from(self.candidates.clone()))));
        data.set_candidate(-1);
    }

    fn read(&self, app: &Rc<App>) -> Option<usize> {
        ui_index(app.window().global::<PopupData>().get_candidate())
    }
}

fn update_of(form: PersonForm) -> Option<PersonUpdateDto> {
    let PersonForm {
        first_name,
        last_name,
        pseudonym,
        description,
    } = form;
    let person = PersonUpdateDto {
        first_name,
        last_name,
        pseudonym,
        description,
    };
    Some(person).filter(PersonUpdateDto::is_valid)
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
    let form = AuthorForm {
        name: name.to_owned(),
        candidates: names,
    };
    let popup = Popup::new(PopupKind::PickAuthor, form, move |_, picked| {
        choice.store(picked, Ordering::Relaxed);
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
    popup::open(app, popup);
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
    let (Some(session), Some(person)) = (app.session(), person(app, person_id)) else {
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
        let call = |api: Arc<ManaxApi>| async move { api.update_person(person_id, &update).await };
        let Some(result) = session.ask(call).await else { return };
        if let Err(error) = result {
            let key = session.failed(&error);
            notices::show(app, &key);
            done = false;
        }
    }

    if !image_url.trim().is_empty() {
        match background(async move { manga_updates::image(&image_url).await }).await {
            Ok(image) => {
                let upload = |api: Arc<ManaxApi>| async move {
                    let image = prepare::image(&api, image, prepare::Kind::PersonPoster).await?;
                    api.set_person_poster(person_id, &image, "poster.jpg").await
                };
                let Some(result) = session.ask(upload).await else {
                    return;
                };
                match result {
                    Ok(()) => reload_poster(app, person_id),
                    Err(error) => {
                        let key = session.failed(&error);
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
    page.state.borrow_mut().posters.forget(Picture::PersonPoster(person_id));
    render(app, &page);
}

/// Binds the page to the person view, loads what is missing and puts the scroll position back.
pub fn opened(app: &Rc<App>, page: &Rc<PersonPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        let window = app.window();
        let data = window.global::<PersonData>();
        data.set_roles(ModelRc::from(state.roles.clone()));
        data.set_series(ModelRc::from(state.series.clone()));
        state.scroll
    };
    view::open(app, page);
    app.window().global::<PersonData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<PersonPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<PersonData>().get_content_y();
    // Released; the response cache gives them back.
    state.posters.clear();
}

fn load(app: &Rc<App>) {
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
        let status = store.person_stage().status(|_| "PersonDoesNotExist");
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
                .posters
                .get(Picture::Poster(serie.id))
                .cloned()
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
    data.set_poster(
        state
            .posters
            .get(Picture::PersonPoster(page.person_id))
            .cloned()
            .unwrap_or_default(),
    );

    let loads: Vec<_> = series
        .iter()
        .map(|serie| Picture::Poster(serie.id))
        .chain([Picture::PersonPoster(page.person_id)])
        .collect();
    drop(state);

    for picture in loads {
        let size = if let Picture::PersonPoster(_) = picture {
            POSTER
        } else {
            SERIE_POSTER
        };
        artwork::want(
            app,
            page,
            |page| RefMut::map(page.state.borrow_mut(), |state| &mut state.posters),
            picture,
            Decode::cover(app, size),
            |_, image| image,
            |app, page, _| render(app, page),
        );
    }
}

impl View for PersonPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, _page: &Rc<Self>) {
        load(app);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::Catalog(Domain::Persons | Domain::PersonRoles)
                | Change::CatalogFailed(Domain::Persons, _)
                | Change::SeriesLoaded
                | Change::Serie(_)
                | Change::SerieRemoved(_)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        let forgotten = page.state.borrow_mut().posters.invalidate(change);
        // Missing again: the render fetches it.
        if forgotten && matches!(change, Change::Poster(_) | Change::PersonPoster(_)) {
            render(app, page);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::store::{Change, Domain};
    use crate::view::View;
    use manax_library::dto::person::{PersonDto, PersonSerieDto};

    use super::{PersonForm, clear_match, credits, search_name, update_of};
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
        let pseudonym = PersonForm {
            pseudonym: "ONE".into(),
            ..PersonForm::default()
        };
        assert!(update_of(pseudonym).is_some());
        assert!(update_of(PersonForm::default()).is_none());
    }

    #[test]
    fn the_page_shows_the_person_and_their_series() {
        let page = super::PersonPage {
            person_id: 1,
            state: Default::default(),
        };
        assert!(page.shows(&Change::Catalog(Domain::PersonRoles)));
        assert!(page.shows(&Change::Serie(2)));
        assert!(!page.shows(&Change::Catalog(Domain::Tags)));
        assert!(!page.shows(&Change::Chapters(2)));
    }
}
