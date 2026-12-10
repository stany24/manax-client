//! The tags page, as C# `TagPage`: every tag with its color, created, edited and deleted from there.

use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::tag::{TagCreateDto, TagDto, TagUpdateDto};
use slint::{Color, ComponentHandle, ModelRc, VecModel};

use crate::app::App;
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::runtime::background;
use crate::store::{Change, Domain};
use crate::{AgeOption, AppWindow, PopupData, PopupKind, TagRow, TagsData, collate};

/// The color of a new tag, C#'s `Color.Blue`.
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

    let weak = Rc::downgrade(app);
    data.on_create(move |name| {
        let Some(app) = weak.upgrade() else { return };
        let popup = Popup::new(PopupKind::Tag, |api, form| async move {
            let tag = TagCreateDto {
                name: form.name,
                color_argb: form.color_argb,
            };
            api.create_tag(&tag).await.map(drop)
        });
        let form = Form {
            name: name.into(),
            color_argb: NEW_COLOR as i32,
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });

    let weak = Rc::downgrade(app);
    data.on_edit(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let Some(tag) = tag(&app, id as i64) else { return };
        edit(&app, &tag);
    });

    let weak = Rc::downgrade(app);
    data.on_delete(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let id = id as i64;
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
    });
}

fn tag(app: &App, id: i64) -> Option<Rc<TagDto>> {
    app.store().tags()?.into_iter().find(|tag| tag.id == id)
}

fn edit(app: &Rc<App>, tag: &TagDto) {
    let id = tag.id;
    let popup = Popup::new(PopupKind::Tag, move |api, form| async move {
        let tag = TagUpdateDto {
            id,
            name: form.name,
            color_argb: form.color_argb,
            // The one the tag had when it cannot be chosen.
            age_rating_id: form.age_rating_id,
        };
        api.update_tag(id, &tag).await
    });
    let form = Form {
        name: tag.name.clone(),
        color_argb: tag.color_argb,
        age_rating_id: tag.age_rating_id,
        ..Form::default()
    };
    let popup = popup::open(app, popup, form);

    // As in C#, the age rating is offered with the feature on, to those who may read the ratings.
    if !app.store().feature(FeatureType::AgeRating) || !app.store().can(Permission::ReadAgeRatings) {
        return;
    }
    let Some(api) = app.api() else { return };
    let app = app.clone();
    App::spawn(async move {
        match background(async move { api.age_ratings().await }).await {
            Ok(mut ratings) => {
                if !popup::is_open(&app, &popup) {
                    return;
                }
                ratings.sort_by_key(|rating| (rating.value, rating.id));
                let options: Vec<AgeOption> = ratings
                    .iter()
                    .map(|rating| AgeOption {
                        id: rating.id as i32,
                        name: rating.name.as_str().into(),
                    })
                    .collect();
                let window = app.window();
                let data = window.global::<PopupData>();
                data.set_age_ratings(ModelRc::from(Rc::new(VecModel::from(options))));
                data.set_show_age_rating(true);
            }
            Err(error) => {
                app.failed(&error);
            }
        }
    });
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
                    id: tag.id as i32,
                    name: tag.name.as_str().into(),
                    color: Color::from_argb_encoded(tag.color_argb as u32),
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
