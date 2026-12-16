//! The persons page: every person with their poster, and the person roles.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonCreateDto;
use manax_library::dto::person_role::{PersonRoleCreateDto, PersonRoleDto, PersonRoleUpdateDto};
use slint::{ComponentHandle, Model, ModelRc, Timer, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Fetched, Picture, Slots};
use crate::browse::full_name;
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::store::{Change, Domain, Stage};
use crate::ui_int::{from_ui, to_ui};
use crate::view::{self, View};
use crate::{AppWindow, PersonCard, PersonRow, PersonsData, PopupKind, RoleRow, collate};

/// In logical pixels.
const POSTER: (f32, f32) = (150.0, 200.0);
/// Long enough for a frame to be laid out.
const LAYOUT_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

pub struct PersonsPage {
    state: RefCell<PersonsState>,
}

#[derive(Default)]
struct PersonsState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    columns: usize,
    rows: Rc<VecModel<PersonRow>>,
    row_models: Vec<Rc<VecModel<PersonCard>>>,
    /// The place of each person in the grid.
    positions: HashMap<i64, usize>,
    roles: Rc<VecModel<RoleRow>>,
    /// `None` while loading and when there is none.
    posters: Slots<slint::Image>,
}

impl PersonsState {
    /// Fills the grid; the rows are replaced only when their number changes.
    fn show(&mut self, cards: Vec<PersonCard>) {
        self.positions = cards
            .iter()
            .enumerate()
            .map(|(position, card)| (i64::from(card.id), position))
            .collect();
        let chunks: Vec<Vec<PersonCard>> = cards.chunks(self.columns.max(1)).map(<[_]>::to_vec).collect();
        if chunks.len() == self.row_models.len() {
            for (model, chunk) in self.row_models.iter().zip(chunks) {
                patch(model, chunk, |card| card.id);
            }
            return;
        }
        self.row_models = chunks.into_iter().map(|chunk| Rc::new(VecModel::from(chunk))).collect();
        let rows: Vec<PersonRow> = self
            .row_models
            .iter()
            .map(|cards| PersonRow {
                cards: ModelRc::from(cards.clone()),
            })
            .collect();
        self.rows.set_vec(rows);
    }

    fn set_poster(&mut self, id: i64, load: &Arc<AtomicBool>, fetched: Fetched<slint::Image>) {
        let picture = Picture::PersonPoster(id);
        // Closed or changed meanwhile.
        if !self.posters.finish(picture, load, fetched) {
            return;
        }
        let (Some(image), Some(&position)) = (self.posters.get(picture).cloned(), self.positions.get(&id)) else {
            return;
        };
        let columns = self.columns.max(1);
        let Some(cards) = self.row_models.get(position / columns) else {
            return;
        };
        if let Some(mut card) = cards.row_data(position % columns) {
            card.poster = image;
            cards.set_row_data(position % columns, card);
        }
    }
}

impl PersonsPage {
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
    let data = window.global::<PersonsData>();

    data.on_columns_changed(bind!(app, |app, columns| {
        let Some(page) = app.current_persons() else { return };
        page.state.borrow_mut().columns = from_ui::<usize>(columns.max(1));
        render(&app, &page);
    }));

    data.on_create_person(bind!(app, |app, first_name, last_name| {
        let popup = Popup::checked(
            PopupKind::Person,
            |form| person_of(form).is_valid(),
            |api, form| async move { api.create_person(&person_of(&form)).await.map(drop) },
        );
        let form = Form {
            first_name: first_name.into(),
            last_name: last_name.into(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_create_role(bind!(app, |app, name| {
        let popup = Popup::checked(
            PopupKind::Role,
            |form| role_of(form).is_valid(),
            |api, form| async move { api.create_person_role(&role_of(&form)).await.map(drop) },
        );
        let form = Form {
            name: name.into(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_edit_role(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(role) = role(&app, id) else { return };
        let popup = Popup::checked(
            PopupKind::Role,
            |form| role_update_of(form).is_valid(),
            move |api, form| async move { api.update_person_role(id, &role_update_of(&form)).await },
        );
        let form = Form {
            name: role.name.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_delete_role(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(role) = role(&app, id) else { return };
        let popup = Popup::new(PopupKind::DeleteRole, move |api, _| async move {
            api.delete_person_role(id).await
        });
        let form = Form {
            name: role.name.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));
}

fn person_of(form: &Form) -> PersonCreateDto {
    PersonCreateDto {
        first_name: form.first_name.clone(),
        last_name: form.last_name.clone(),
        pseudonym: form.pseudonym.clone(),
        description: form.description.clone(),
    }
}

fn role_of(form: &Form) -> PersonRoleCreateDto {
    PersonRoleCreateDto {
        name: form.name.clone(),
    }
}

fn role_update_of(form: &Form) -> PersonRoleUpdateDto {
    PersonRoleUpdateDto {
        name: form.name.clone(),
    }
}

fn role(app: &App, id: i64) -> Option<Rc<PersonRoleDto>> {
    app.store().person_roles()?.into_iter().find(|role| role.id == id)
}

/// Binds the page to the persons view, loads what is missing and puts the scroll position back.
pub fn opened(app: &Rc<App>, page: &Rc<PersonsPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        let window = app.window();
        state.columns = from_ui::<usize>(window.get_persons_columns().max(1));
        let data = window.global::<PersonsData>();
        data.set_rows(ModelRc::from(state.rows.clone()));
        data.set_roles(ModelRc::from(state.roles.clone()));
        state.scroll
    };
    view::open(app, page);
    app.window().global::<PersonsData>().set_content_y(scroll);
    if scroll < 0.0 {
        // The list only estimates the height of new rows, and clamps the position by that estimate.
        let app = Rc::downgrade(app);
        let page = Rc::downgrade(page);
        Timer::single_shot(LAYOUT_DELAY, move || {
            let (Some(app), Some(page)) = (app.upgrade(), page.upgrade()) else {
                return;
            };
            if app.current_persons().is_some_and(|current| Rc::ptr_eq(&current, &page)) {
                app.window().global::<PersonsData>().set_content_y(scroll);
            }
        });
    }
}

pub fn closed(app: &Rc<App>, page: &Rc<PersonsPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<PersonsData>().get_content_y();
    // Posters are released; the response cache gives them back.
    state.posters.clear();
    state.row_models.clear();
    state.rows.set_vec(Vec::new());
}

fn render(app: &Rc<App>, page: &Rc<PersonsPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<PersonsData>();
    data.set_can_write(store.can(Permission::WritePersons));
    data.set_can_write_roles(store.can(Permission::WritePersonRoles));
    data.set_can_delete_roles(store.can(Permission::DeletePersonRoles));

    let mut roles = store.person_roles().unwrap_or_default();
    roles.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    let roles = roles
        .iter()
        .map(|role| RoleRow {
            id: to_ui(role.id),
            name: role.name.as_str().into(),
        })
        .collect();

    let mut state = page.state.borrow_mut();
    patch(&state.roles, roles, |role| role.id);

    let persons = match store.person_stage() {
        Stage::Ready(persons) => persons,
        missing => {
            data.set_count(0);
            data.set_status(missing.status(|_| "").into());
            return;
        }
    };
    data.set_count(to_ui(persons.len()));
    data.set_status(if persons.is_empty() {
        "NoPersons".into()
    } else {
        Default::default()
    });
    let mut cards: Vec<PersonCard> = persons
        .iter()
        .map(|person| PersonCard {
            id: to_ui(person.id),
            name: full_name(person).into(),
            poster: state
                .posters
                .get(Picture::PersonPoster(person.id))
                .cloned()
                .unwrap_or_default(),
        })
        .collect();
    // By the name shown, not last name then first name.
    cards.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    state.show(cards);

    let loads: Vec<_> = persons
        .iter()
        .filter_map(|person| Some((person.id, state.posters.ask(Picture::PersonPoster(person.id))?)))
        .collect();
    drop(state);
    for (id, load) in loads {
        let page: Weak<PersonsPage> = Rc::downgrade(page);
        let picture = Picture::PersonPoster(id);
        artwork::fetch(app, picture, Decode::cover(app, POSTER), load.clone(), move |fetched| {
            if let Some(page) = page.upgrade() {
                page.state.borrow_mut().set_poster(id, &load, fetched);
            }
        });
    }
}

impl View for PersonsPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, _page: &Rc<Self>) {
        app.store().ensure_catalogs(app);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::Catalog(Domain::Persons | Domain::PersonRoles) | Change::CatalogFailed(Domain::Persons, _)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        let forgotten = page.state.borrow_mut().posters.invalidate(change);
        // Missing again: the render fetches it.
        if forgotten && matches!(change, Change::PersonPoster(_)) {
            render(app, page);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::store::{Change, Domain};
    use crate::view::View;
    use slint::Model;

    use super::{Form, PersonsState, person_of, role_of, role_update_of};
    use crate::PersonCard;

    fn cards(ids: &[i32]) -> Vec<PersonCard> {
        ids.iter()
            .map(|&id| PersonCard {
                id,
                ..PersonCard::default()
            })
            .collect()
    }

    #[test]
    fn the_rows_are_kept_while_their_number_is() {
        let mut state = PersonsState {
            columns: 2,
            ..PersonsState::default()
        };
        state.show(cards(&[1, 2, 3]));
        let first = state.row_models[0].clone();
        state.show(cards(&[3, 1, 2, 4]));
        assert!(std::rc::Rc::ptr_eq(&first, &state.row_models[0]));
        assert_eq!(first.iter().map(|card| card.id).collect::<Vec<_>>(), [3, 1]);
        assert_eq!(state.positions[&4], 3);
        state.show(cards(&[1]));
        assert_eq!(state.rows.row_count(), 1);
    }

    #[test]
    fn a_person_needs_one_name_and_a_role_its_name() {
        let pseudonym = Form {
            pseudonym: "ONE".into(),
            ..Form::default()
        };
        assert!(person_of(&pseudonym).is_valid());
        assert!(!person_of(&Form::default()).is_valid());
        let role = |name: &str| Form {
            name: name.into(),
            ..Form::default()
        };
        assert!(role_of(&role("Author")).is_valid());
        assert!(!role_of(&role("  ")).is_valid());
        assert!(role_update_of(&role("Author")).is_valid());
        assert!(!role_update_of(&role("  ")).is_valid());
    }

    #[test]
    fn the_page_shows_the_persons_and_their_roles() {
        let page = super::PersonsPage {
            state: Default::default(),
        };
        assert!(page.shows(&Change::Catalog(Domain::Persons)));
        assert!(page.shows(&Change::Catalog(Domain::PersonRoles)));
        assert!(page.shows(&Change::CatalogFailed(Domain::Persons, String::new())));
        assert!(!page.shows(&Change::Catalog(Domain::Tags)));
        assert!(!page.shows(&Change::SeriesLoaded));
    }
}
