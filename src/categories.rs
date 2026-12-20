//! The categories of the signed-in user. Their page is the browse page with one tab per category
//! ([`BrowsePage::categories`]); this module creates, renames, deletes and reorders them from its tabs, and
//! [`edit_serie`] is the popup of the serie page that puts the serie in or out of them. The server pushes no event
//! for them, so the page loads them when opened and after each change of its own.

use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::{UserCategoryCreateDto, UserCategoryDto, UserCategoryUpdateDto};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::browse::{self, BrowsePage};
use crate::popup::{self, Form, Popup};
use crate::ui_int::to_ui;
use crate::{AppWindow, CategoriesData, PopupData, PopupKind, SplitRow};

/// The categories page shown, if it is.
fn current(app: &App) -> Option<Rc<BrowsePage>> {
    app.current_browse()
        .filter(|page| page.with_categories(|_| ()).is_some())
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<CategoriesData>();

    data.on_create(bind!(app, |app, name| {
        let popup = Popup::checked(
            PopupKind::Category,
            |form| category_of(form).is_valid(),
            |api, form| async move { api.create_category(&category_of(&form)).await.map(drop) },
        )
        .then(reload);
        let form = Form {
            name: name.into(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_rename(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(category) = category(&app, id) else { return };
        let popup = Popup::checked(
            PopupKind::Category,
            |form| rename_of(form).is_valid(),
            move |api, form| async move { api.update_category(id, &rename_of(&form)).await },
        )
        .then(reload);
        let form = Form {
            name: category.name,
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_delete(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(category) = category(&app, id) else { return };
        let popup = Popup::new(PopupKind::DeleteCategory, move |api, _| async move {
            api.delete_category(id).await
        })
        .then(reload);
        let form = Form {
            name: category.name,
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_move(bind!(app, |app, id, step| {
        let Some(page) = current(&app) else { return };
        let ids: Vec<i64> = page
            .with_categories(|categories| categories.list.iter().flatten().map(|category| category.id).collect())
            .unwrap_or_default();
        let Some(ids) = moved(ids, i64::from(id), step) else {
            return;
        };
        let Some(session) = app.session() else { return };
        App::spawn(async move {
            let Some(result) = session.ask(|api| async move { api.order_categories(&ids).await }).await else {
                return;
            };
            match result {
                Ok(()) => reload(&app),
                Err(error) => {
                    session.failed(&error);
                }
            }
        });
    }));
}

/// `ids` with this one moved by `step` places, `None` when that leaves the list.
fn moved(mut ids: Vec<i64>, id: i64, step: i32) -> Option<Vec<i64>> {
    let from = ids.iter().position(|other| *other == id)?;
    let to = from.checked_add_signed(step as isize).filter(|to| *to < ids.len())?;
    ids.swap(from, to);
    Some(ids)
}

fn category(app: &App, id: i64) -> Option<UserCategoryDto> {
    current(app)?
        .with_categories(|categories| {
            categories
                .list
                .iter()
                .flatten()
                .find(|category| category.id == id)
                .cloned()
        })
        .flatten()
}

/// Called when the categories page is bound to the browse view: loads them.
pub fn opened(app: &Rc<App>) {
    let window = app.window();
    window
        .global::<CategoriesData>()
        .set_can_write(app.store().can(Permission::WriteMyCategories));
    reload(app);
}

/// Loads the categories again into the page shown.
pub fn reload(app: &Rc<App>) {
    let (Some(page), Some(session)) = (current(app), app.session()) else {
        return;
    };
    let loading = page
        .with_categories(|categories| {
            categories.error = None;
            categories.list.is_none()
        })
        .unwrap_or_default();
    if loading {
        browse::set_status(app, &page, "Loading".into());
    }
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|api| async move { api.my_categories().await }).await else {
            return;
        };
        let loaded = result.map_err(|error| session.failed(&error));
        let status = page.with_categories(|categories| {
            match loaded {
                Ok(list) => categories.list = Some(list),
                Err(key) => categories.error = Some(key),
            }
            // Categories loaded before stay shown when loading them again fails.
            match (&categories.list, &categories.error) {
                (Some(list), _) if list.is_empty() => "NoCategories".to_owned(),
                (Some(_), _) => String::new(),
                (None, error) => error.clone().unwrap_or_else(|| "Loading".to_owned()),
            }
        });
        browse::set_status(&app, &page, status.unwrap_or_default());
        browse::sync_tabs(&app, &page);
    });
}

fn category_of(form: &Form) -> UserCategoryCreateDto {
    UserCategoryCreateDto {
        name: form.name.clone(),
    }
}

fn rename_of(form: &Form) -> UserCategoryUpdateDto {
    UserCategoryUpdateDto {
        name: form.name.clone(),
    }
}

/// The category the popup of a serie makes, none with the field left empty.
fn new_category_of(form: &Form) -> Option<UserCategoryCreateDto> {
    (!form.name.is_empty()).then(|| category_of(form))
}

/// The popup of the serie page: a checkbox for each category, and a field to make a new one that gets the serie.
pub fn edit_serie(app: &Rc<App>, serie_id: i64) {
    let Some(session) = app.session() else { return };
    // The categories offered, by position, with whether the serie was in each.
    let offered: Rc<RefCell<Vec<(i64, bool)>>> = Rc::default();
    let shared = offered.clone();
    // The new category is optional.
    let valid = |form: &Form| new_category_of(form).is_none_or(|category| category.is_valid());
    let popup = Popup::checked(PopupKind::SerieCategories, valid, move |api, form| {
        let offered = shared.borrow().clone();
        async move {
            for (index, (id, was)) in offered.iter().enumerate() {
                let is = form.splits.contains(&index);
                match (*was, is) {
                    (false, true) => api.add_serie_to_category(*id, serie_id).await?,
                    (true, false) => api.remove_serie_from_category(*id, serie_id).await?,
                    _ => {}
                }
            }
            // A new category has the serie at once: that is why it was made from here.
            if let Some(category) = new_category_of(&form) {
                let id = api.create_category(&category).await?;
                api.add_serie_to_category(id, serie_id).await?;
            }
            Ok(())
        }
    });
    let popup = popup::open(app, popup, Form::default());
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|api| async move { api.my_categories().await }).await else {
            return;
        };
        if !popup::is_open(&app, &popup) {
            return;
        }
        let window = app.window();
        let data = window.global::<PopupData>();
        match result {
            Ok(categories) => {
                *offered.borrow_mut() = categories
                    .iter()
                    .map(|category| (category.id, category.serie_ids.contains(&serie_id)))
                    .collect();
                let rows: Vec<SplitRow> = categories
                    .iter()
                    .map(|category| SplitRow {
                        serie: category.name.as_str().into(),
                        number: to_ui(category.serie_ids.len()),
                        parts: Default::default(),
                        checked: category.serie_ids.contains(&serie_id),
                    })
                    .collect();
                data.set_splits(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
            Err(error) => data.set_error(session.failed(&error).into()),
        }
        popup::revalidate(&app);
    });
}

#[cfg(test)]
mod tests {
    use super::{Form, category_of, moved, new_category_of, rename_of};

    #[test]
    fn a_category_moves_one_place_and_not_out_of_the_list() {
        assert_eq!(moved(vec![1, 2, 3], 2, -1), Some(vec![2, 1, 3]));
        assert_eq!(moved(vec![1, 2, 3], 2, 1), Some(vec![1, 3, 2]));
        assert_eq!(moved(vec![1, 2, 3], 1, -1), None);
        assert_eq!(moved(vec![1, 2, 3], 3, 1), None);
        assert_eq!(moved(vec![1, 2, 3], 9, 1), None);
    }

    #[test]
    fn a_category_needs_a_short_name_and_a_new_one_is_optional() {
        let form = |name: &str| Form {
            name: name.into(),
            ..Form::default()
        };
        assert!(category_of(&form("Later")).is_valid());
        assert!(!category_of(&form("  ")).is_valid());
        assert!(!category_of(&form(&"a".repeat(51))).is_valid());
        assert!(rename_of(&form("Later")).is_valid());
        assert!(!rename_of(&form("  ")).is_valid());
        assert!(new_category_of(&form("")).is_none());
        assert!(new_category_of(&form("Later")).is_some_and(|category| category.is_valid()));
    }
}
