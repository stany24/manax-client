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
use crate::popup::{self, Form, NameForm, Popup};
use crate::store::{self, Load, Stage};
use crate::ui_int::to_ui;
use crate::{AppWindow, CategoriesData, PopupData, PopupKind, SplitRow};

/// The categories page shown, if it is.
fn current(app: &App) -> Option<Rc<BrowsePage>> {
    app.current_browse().filter(|page| page.user_categories().is_some())
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<CategoriesData>();

    data.on_create(bind!(app, |app, name| {
        let popup = Popup::checked(
            PopupKind::Category,
            NameForm(name.into()),
            category_of,
            |api, category| async move { api.create_category(&category).await.map(drop) },
        )
        .then(|app, (), _| reload(app));
        popup::open(&app, popup);
    }));

    data.on_rename(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(category) = category(&app, id) else { return };
        let popup = Popup::checked(
            PopupKind::Category,
            NameForm(category.name),
            rename_of,
            move |api, category| async move { api.update_category(id, &category).await },
        )
        .then(|app, (), _| reload(app));
        popup::open(&app, popup);
    }));

    data.on_delete(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(category) = category(&app, id) else { return };
        let popup = Popup::confirmation(PopupKind::DeleteCategory, category.name, move |api| async move {
            api.delete_category(id).await
        })
        .then(|app, (), _| reload(app));
        popup::open(&app, popup);
    }));

    data.on_move(bind!(app, |app, id, step| {
        let Some(categories) = current(&app).and_then(|page| page.user_categories()) else {
            return;
        };
        let ids: Vec<i64> = categories.list().iter().map(|category| category.id).collect();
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
    let categories = current(app)?.user_categories()?.list();
    categories.into_iter().find(|category| category.id == id)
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
    let Some(page) = current(app) else { return };
    let Some(categories) = page.user_categories() else {
        return;
    };
    let shown = page.clone();
    store::load_own(
        app,
        &categories,
        |categories| categories.0.borrow_mut(),
        Load::refresh,
        |api| async move { api.my_categories().await },
        move |app, categories| {
            browse::set_status(app, &shown, status(categories.0.borrow().stage()));
            browse::sync_tabs(app, &shown);
        },
    );
    browse::set_status(app, &page, status(categories.0.borrow().stage()));
}

/// Categories loaded before stay shown when loading them again fails.
fn status(categories: Stage<&Vec<UserCategoryDto>>) -> String {
    categories.status(|list| if list.is_empty() { "NoCategories" } else { "" })
}

fn category_of(name: String) -> Option<UserCategoryCreateDto> {
    Some(UserCategoryCreateDto { name }).filter(UserCategoryCreateDto::is_valid)
}

fn rename_of(name: String) -> Option<UserCategoryUpdateDto> {
    Some(UserCategoryUpdateDto { name }).filter(UserCategoryUpdateDto::is_valid)
}

/// The category the popup of a serie makes: `Some(None)` with the field left empty, as it is optional.
pub(crate) fn new_category_of(name: String) -> Option<Option<UserCategoryCreateDto>> {
    match name.is_empty() {
        true => Some(None),
        false => category_of(name).map(Some),
    }
}

/// The categories of a serie.
struct SerieForm {
    /// Those offered, in the order shown, with whether the serie was in each. Empty until they are loaded.
    offered: Rc<RefCell<Vec<(i64, bool)>>>,
}

struct SerieCategories {
    /// Each category the serie goes in (or out of).
    changes: Vec<(i64, bool)>,
    new: Option<UserCategoryCreateDto>,
}

impl Form for SerieForm {
    type Value = SerieCategories;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_name(Default::default());
        data.set_splits(ModelRc::default());
    }

    fn read(&self, app: &Rc<App>) -> Option<SerieCategories> {
        let checked = popup::checked_rows(app);
        let offered = self.offered.borrow();
        let changes = offered.iter().enumerate().filter_map(|(index, (id, was))| {
            let is = checked.contains(&index);
            (is != *was).then_some((*id, is))
        });
        Some(SerieCategories {
            changes: changes.collect(),
            new: new_category_of(popup::trimmed(app.window().global::<PopupData>().get_name()))?,
        })
    }
}

/// The popup of the serie page: a checkbox for each category, and a field to make a new one that gets the serie.
pub fn edit_serie(app: &Rc<App>, serie_id: i64) {
    let Some(session) = app.session() else { return };
    let offered: Rc<RefCell<Vec<(i64, bool)>>> = Rc::default();
    let form = SerieForm {
        offered: offered.clone(),
    };
    let popup = Popup::new(PopupKind::SerieCategories, form, move |api, chosen| async move {
        for (id, is) in chosen.changes {
            match is {
                true => api.add_serie_to_category(id, serie_id).await?,
                false => api.remove_serie_from_category(id, serie_id).await?,
            }
        }
        // A new category has the serie at once: that is why it was made from here.
        if let Some(category) = &chosen.new {
            let id = api.create_category(category).await?;
            api.add_serie_to_category(id, serie_id).await?;
        }
        Ok(())
    });
    let popup = popup::open(app, popup);
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|api| async move { api.my_categories().await }).await else {
            return;
        };
        let result = result.map_err(|error| session.failed(&error));
        popup.update(&app, |window| {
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
                Err(key) => data.set_error(key.into()),
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::{category_of, moved, new_category_of, rename_of};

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
        assert!(category_of("Later".into()).is_some());
        assert!(category_of("  ".into()).is_none());
        assert!(category_of("a".repeat(51)).is_none());
        assert!(rename_of("Later".into()).is_some());
        assert!(rename_of("  ".into()).is_none());
        assert_eq!(new_category_of(String::new()), Some(None));
        assert!(new_category_of("a".repeat(51)).is_none());
        assert!(new_category_of("Later".into()).is_some_and(|category| category.is_some()));
    }
}
