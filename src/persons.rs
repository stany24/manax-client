//! The persons page, as C# `PersonsPage`: every person with their poster, and the person roles.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonCreateDto;
use manax_library::dto::person_role::{PersonRoleCreateDto, PersonRoleDto, PersonRoleUpdateDto};
use slint::{ComponentHandle, Model, ModelRc, Timer, VecModel};

use crate::app::App;
use crate::browse::full_name;
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::posters::{self, Owner};
use crate::store::{Change, Domain};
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
    /// The key of the error when the persons could not be loaded.
    error: Option<String>,
    columns: usize,
    rows: Rc<VecModel<PersonRow>>,
    row_models: Vec<Rc<VecModel<PersonCard>>>,
    /// The place of each person in the grid.
    positions: HashMap<i64, usize>,
    roles: Rc<VecModel<RoleRow>>,
    /// `None` while loading and when there is none.
    posters: HashMap<i64, Option<slint::Image>>,
    /// Set when the page closes, for the posters still queued.
    canceled: Arc<AtomicBool>,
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

    fn set_poster(&mut self, id: i64, image: slint::Image) {
        // Closed or gone meanwhile.
        let (Some(slot), Some(&position)) = (self.posters.get_mut(&id), self.positions.get(&id)) else {
            return;
        };
        *slot = Some(image.clone());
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
        app.store().subscribe(&page, changed);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<PersonsData>();

    let weak = Rc::downgrade(app);
    data.on_columns_changed(move |columns| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_persons() else { return };
        page.state.borrow_mut().columns = columns.max(1) as usize;
        render(&app, &page);
    });

    let weak = Rc::downgrade(app);
    data.on_create_person(move |first_name, last_name| {
        let Some(app) = weak.upgrade() else { return };
        let popup = Popup::new(PopupKind::Person, |api, form| async move {
            let person = PersonCreateDto {
                first_name: form.first_name,
                last_name: form.last_name,
                pseudonym: form.pseudonym,
                description: form.description,
            };
            api.create_person(&person).await.map(drop)
        });
        let form = Form {
            first_name: first_name.into(),
            last_name: last_name.into(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });

    let weak = Rc::downgrade(app);
    data.on_create_role(move |name| {
        let Some(app) = weak.upgrade() else { return };
        let popup = Popup::new(PopupKind::Role, |api, form| async move {
            let role = PersonRoleCreateDto { name: form.name };
            api.create_person_role(&role).await.map(drop)
        });
        let form = Form {
            name: name.into(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });

    let weak = Rc::downgrade(app);
    data.on_edit_role(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let id = id as i64;
        let Some(role) = role(&app, id) else { return };
        let popup = Popup::new(PopupKind::Role, move |api, form| async move {
            let role = PersonRoleUpdateDto { name: form.name };
            api.update_person_role(id, &role).await
        });
        let form = Form {
            name: role.name.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });

    let weak = Rc::downgrade(app);
    data.on_delete_role(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let id = id as i64;
        let Some(role) = role(&app, id) else { return };
        let popup = Popup::new(PopupKind::DeleteRole, move |api, _| async move {
            api.delete_person_role(id).await
        });
        let form = Form {
            name: role.name.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });
}

fn role(app: &App, id: i64) -> Option<Rc<PersonRoleDto>> {
    app.store().person_roles()?.into_iter().find(|role| role.id == id)
}

/// Binds the page to the persons view, loads what is missing and puts the scroll position back.
pub fn opened(app: &Rc<App>, page: &Rc<PersonsPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        state.canceled = Arc::default();
        let window = app.window();
        state.columns = window.get_persons_columns().max(1) as usize;
        let data = window.global::<PersonsData>();
        data.set_rows(ModelRc::from(state.rows.clone()));
        data.set_roles(ModelRc::from(state.roles.clone()));
        state.scroll
    };
    app.store().ensure_catalogs(app);
    page.state.borrow_mut().error = None;
    render(app, page);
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
    state.canceled.store(true, Ordering::Relaxed);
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
            id: role.id as i32,
            name: role.name.as_str().into(),
        })
        .collect();

    let mut state = page.state.borrow_mut();
    patch(&state.roles, roles, |role| role.id);

    let Some(mut persons) = store.persons() else {
        data.set_count(0);
        data.set_status(state.error.as_deref().unwrap_or("Loading").into());
        return;
    };
    // As in C#, by last name then first name.
    persons.sort_by(|a, b| {
        collate::compare(&a.last_name, &b.last_name)
            .then_with(|| collate::compare(&a.first_name, &b.first_name))
            .then(a.id.cmp(&b.id))
    });
    data.set_count(persons.len() as i32);
    data.set_status(if persons.is_empty() {
        "NoPersons".into()
    } else {
        Default::default()
    });
    let cards = persons
        .iter()
        .map(|person| PersonCard {
            id: person.id as i32,
            name: full_name(person).into(),
            poster: state.posters.get(&person.id).cloned().flatten().unwrap_or_default(),
        })
        .collect();
    state.show(cards);

    let missing: Vec<i64> = persons
        .iter()
        .map(|person| person.id)
        .filter(|id| !state.posters.contains_key(id))
        .collect();
    for &id in &missing {
        state.posters.insert(id, None);
    }
    let canceled = state.canceled.clone();
    drop(state);
    for id in missing {
        let page: Weak<PersonsPage> = Rc::downgrade(page);
        posters::fetch(app, Owner::Person(id), POSTER, canceled.clone(), move |image| {
            if let Some(page) = page.upgrade() {
                page.state.borrow_mut().set_poster(id, image);
            }
        });
    }
}

/// Follows the store.
fn changed(app: &Rc<App>, page: &Rc<PersonsPage>, change: &Change) {
    if !page.state.borrow().shown {
        return;
    }
    match change {
        Change::Resync => {
            page.state.borrow_mut().error = None;
            app.store().ensure_catalogs(app);
        }
        Change::CatalogFailed(Domain::Persons, key) => page.state.borrow_mut().error = Some(key.clone()),
        Change::Catalog(Domain::Persons | Domain::PersonRoles) | Change::Permissions => {}
        _ => return,
    }
    render(app, page);
}

#[cfg(test)]
mod tests {
    use slint::Model;

    use super::PersonsState;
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
}
