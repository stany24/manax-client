//! The tags page: every tag with its color, created, edited and deleted from there.

use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::permission::Permission;
use manax_library::dto::tag::{TagCreateDto, TagDto, TagUpdateDto};
use slint::{Color, ComponentHandle, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::store::{Change, Domain};
use crate::ui_int::to_ui;
use crate::{AppWindow, PopupKind, TagRow, TagsData, collate};

/// The color of a new tag, blue.
const NEW_COLOR: u32 = 0xff00_00ff;

pub struct TagsPage {
    state: RefCell<TagsState>,
}

#[derive(Default)]
struct TagsState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    /// The key of the error when the tags could not be loaded.
    error: Option<String>,
    rows: Rc<VecModel<TagRow>>,
}

impl TagsPage {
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
    let data = window.global::<TagsData>();

    data.on_create(bind!(app, |app, name| {
        let popup = Popup::checked(
            PopupKind::Tag,
            |form| tag_of(form).is_valid(),
            |api, form| async move { api.create_tag(&tag_of(&form)).await.map(drop) },
        );
        let form = Form {
            name: name.into(),
            color_argb: NEW_COLOR.cast_signed(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_edit(bind!(app, |app, id| {
        let Some(tag) = tag(&app, i64::from(id)) else { return };
        edit(&app, &tag);
    }));

    data.on_delete(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(tag) = tag(&app, id) else { return };
        let popup = Popup::new(
            PopupKind::DeleteTag,
            move |api, _| async move { api.delete_tag(id).await },
        );
        let form = Form {
            name: tag.name.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));
}

fn tag(app: &App, id: i64) -> Option<Rc<TagDto>> {
    app.store().tags()?.into_iter().find(|tag| tag.id == id)
}

fn edit(app: &Rc<App>, tag: &TagDto) {
    let id = tag.id;
    let popup = Popup::checked(
        PopupKind::Tag,
        |form| update_of(0, form).is_valid(),
        move |api, form| async move { api.update_tag(id, &update_of(id, &form)).await },
    );
    let form = Form {
        name: tag.name.clone(),
        color_argb: tag.color_argb,
        age_rating_id: tag.age_rating_id,
        ..Form::default()
    };
    let popup = popup::open(app, popup, form);
    popup::offer_age_ratings(app, &popup, false);
}

fn tag_of(form: &Form) -> TagCreateDto {
    TagCreateDto {
        name: form.name.clone(),
        color_argb: form.color_argb,
    }
}

fn update_of(id: i64, form: &Form) -> TagUpdateDto {
    TagUpdateDto {
        id,
        name: form.name.clone(),
        color_argb: form.color_argb,
        // The one the tag had when it cannot be chosen.
        age_rating_id: form.age_rating_id,
    }
}

/// Binds the page to the tags view and loads what is missing.
pub fn opened(app: &Rc<App>, page: &Rc<TagsPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        app.window()
            .global::<TagsData>()
            .set_rows(ModelRc::from(state.rows.clone()));
        state.scroll
    };
    load(app, page);
    render(app, page);
    app.window().global::<TagsData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<TagsPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<TagsData>().get_content_y();
}

fn load(app: &Rc<App>, page: &Rc<TagsPage>) {
    page.state.borrow_mut().error = None;
    app.store().ensure_catalogs(app);
    app.store().ensure_features(app);
}

fn render(app: &Rc<App>, page: &Rc<TagsPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<TagsData>();
    data.set_can_write(store.can(Permission::WriteTags));
    data.set_can_delete(store.can(Permission::DeleteTags));

    let state = page.state.borrow();
    let status = match store.tags() {
        Some(mut tags) => {
            tags.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
            let rows = tags
                .iter()
                .map(|tag| TagRow {
                    id: to_ui(tag.id),
                    name: tag.name.as_str().into(),
                    color: Color::from_argb_encoded(tag.color_argb.cast_unsigned()),
                })
                .collect();
            patch(&state.rows, rows, |row| row.id);
            if tags.is_empty() { "NoTags" } else { "" }
        }
        None => state.error.as_deref().unwrap_or("Loading"),
    };
    data.set_status(status.into());
}

/// Follows the store.
fn changed(app: &Rc<App>, page: &Rc<TagsPage>, change: &Change) {
    if !page.state.borrow().shown {
        return;
    }
    match change {
        Change::Resync => load(app, page),
        // Features need a permission to be loaded.
        Change::Permissions => app.store().ensure_features(app),
        Change::CatalogFailed(Domain::Tags, key) => page.state.borrow_mut().error = Some(key.clone()),
        Change::Catalog(Domain::Tags) => {}
        _ => return,
    }
    render(app, page);
}

#[cfg(test)]
mod tests {
    use super::{Form, tag_of, update_of};

    #[test]
    fn a_tag_needs_a_name() {
        let form = |name: &str| Form {
            name: name.into(),
            ..Form::default()
        };
        assert!(tag_of(&form("Action")).is_valid());
        assert!(!tag_of(&form("  ")).is_valid());
        assert!(update_of(1, &form("Action")).is_valid());
        assert!(!update_of(1, &form("  ")).is_valid());
    }
}
