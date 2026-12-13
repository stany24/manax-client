//! The categories of the signed-in user, which C# only has in ManaxWeb (`CategoriesView`, `CategoryView`,
//! `SerieCategories`): the page lists them in their order, with the series of the one selected, and creates, renames,
//! deletes and reorders them; [`edit_serie`] is the popup of the serie page that puts the serie in or out of them. The
//! server pushes no event for them, so the page loads them when opened and after each change of its own.

use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::{UserCategoryCreateDto, UserCategoryDto, UserCategoryUpdateDto};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::App;
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::runtime::background;
use crate::store::Change;
use crate::{AppWindow, CategoriesData, CategoryRow, PopupData, PopupKind, SplitRow, StatSerie};

pub struct CategoriesPage {
    state: RefCell<CategoriesState>,
}

#[derive(Default)]
struct CategoriesState {
    shown: bool,
    /// The key of the error when the categories could not be loaded; `None` while loading and once loaded.
    error: Option<String>,
    categories: Option<Vec<UserCategoryDto>>,
    /// The category whose series are listed.
    selected: Option<i64>,
    rows: Rc<VecModel<CategoryRow>>,
    series: Rc<VecModel<StatSerie>>,
}

impl CategoriesPage {
    /// Follows the store, for the titles of the series.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
        });
        app.store().subscribe(&page, changed);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<CategoriesData>();

    let weak = Rc::downgrade(app);
    data.on_select(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_categories() else { return };
        page.state.borrow_mut().selected = Some(i64::from(id));
        render(&app, &page);
    });

    let weak = Rc::downgrade(app);
    data.on_create(move |name| {
        let Some(app) = weak.upgrade() else { return };
        let popup = Popup::new(PopupKind::Category, |api, form| async move {
            api.create_category(&UserCategoryCreateDto { name: form.name })
                .await
                .map(drop)
        })
        .then(reload);
        let form = Form {
            name: name.into(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });

    let weak = Rc::downgrade(app);
    data.on_rename(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let id = i64::from(id);
        let Some(category) = category(&app, id) else { return };
        let popup = Popup::new(PopupKind::Category, move |api, form| async move {
            api.update_category(id, &UserCategoryUpdateDto { name: form.name })
                .await
        })
        .then(reload);
        let form = Form {
            name: category.name,
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });

    let weak = Rc::downgrade(app);
    data.on_delete(move |id| {
        let Some(app) = weak.upgrade() else { return };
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
    });

    let weak = Rc::downgrade(app);
    data.on_move(move |id, step| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_categories() else { return };
        let ids: Vec<i64> = page
            .state
            .borrow()
            .categories
            .iter()
            .flatten()
            .map(|category| category.id)
            .collect();
        let Some(ids) = moved(ids, i64::from(id), step) else {
            return;
        };
        let Some(api) = app.api() else { return };
        App::spawn(async move {
            match background(async move { api.order_categories(&ids).await }).await {
                Ok(()) => reload(&app),
                Err(error) => {
                    app.failed(&error);
                }
            }
        });
    });

    let weak = Rc::downgrade(app);
    data.on_open_serie(move |id| {
        if let Some(app) = weak.upgrade() {
            app.window().invoke_open_serie(id);
        }
    });
}

/// `ids` with this one moved by `step` places, `None` when that leaves the list.
fn moved(mut ids: Vec<i64>, id: i64, step: i32) -> Option<Vec<i64>> {
    let from = ids.iter().position(|other| *other == id)?;
    let to = from.checked_add_signed(step as isize).filter(|to| *to < ids.len())?;
    ids.swap(from, to);
    Some(ids)
}

fn category(app: &App, id: i64) -> Option<UserCategoryDto> {
    app.current_categories()?
        .state
        .borrow()
        .categories
        .iter()
        .flatten()
        .find(|category| category.id == id)
        .cloned()
}

/// Binds the page to the categories view and loads them.
pub fn opened(app: &Rc<App>, page: &Rc<CategoriesPage>) {
    {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        let window = app.window();
        let data = window.global::<CategoriesData>();
        data.set_rows(ModelRc::from(state.rows.clone()));
        data.set_series(ModelRc::from(state.series.clone()));
    }
    app.store().ensure_series(app);
    reload(app);
    render(app, page);
}

pub fn closed(_: &Rc<App>, page: &Rc<CategoriesPage>) {
    page.state.borrow_mut().shown = false;
}

/// Loads the categories again into the page shown.
fn reload(app: &Rc<App>) {
    let (Some(page), Some(api)) = (app.current_categories(), app.api()) else {
        return;
    };
    page.state.borrow_mut().error = None;
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.my_categories().await }).await;
        let loaded = match result {
            Ok(categories) => Ok(categories),
            Err(error) => Err(app.failed(&error)),
        };
        {
            let mut state = page.state.borrow_mut();
            match loaded {
                Ok(categories) => {
                    // The one selected may be gone; the first is shown instead.
                    if !categories.iter().any(|category| Some(category.id) == state.selected) {
                        state.selected = categories.first().map(|category| category.id);
                    }
                    state.categories = Some(categories);
                }
                Err(key) => state.error = Some(key),
            }
        }
        render(&app, &page);
    });
}

fn render(app: &Rc<App>, page: &Rc<CategoriesPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<CategoriesData>();
    data.set_can_write(store.can(Permission::WriteMyCategories));

    let state = page.state.borrow();
    let status = match &state.categories {
        Some(categories) if categories.is_empty() => "NoCategories",
        Some(_) => "",
        None => state.error.as_deref().unwrap_or("Loading"),
    };
    data.set_status(status.into());
    data.set_selected(state.selected.map_or(-1, |id| id as i32));
    let categories = state.categories.as_deref().unwrap_or_default();
    patch(
        &state.rows,
        categories
            .iter()
            .map(|category| CategoryRow {
                id: category.id as i32,
                name: category.name.as_str().into(),
                count: category.serie_ids.len() as i32,
            })
            .collect(),
        |row| row.id,
    );
    let series: Vec<StatSerie> = categories
        .iter()
        .find(|category| Some(category.id) == state.selected)
        .into_iter()
        .flat_map(|category| &category.serie_ids)
        .filter_map(|id| store.serie(*id))
        .map(|serie| StatSerie {
            id: serie.id as i32,
            title: serie.title.as_str().into(),
            ..StatSerie::default()
        })
        .collect();
    patch(&state.series, series, |row| row.id);
}

/// Follows the store: the series the titles come from.
fn changed(app: &Rc<App>, page: &Rc<CategoriesPage>, change: &Change) {
    match change {
        Change::Resync => {
            if page.state.borrow().shown {
                app.store().ensure_series(app);
                reload(app);
            }
        }
        Change::SeriesLoaded | Change::Serie(_) | Change::SerieRemoved(_) => {}
        _ => return,
    }
    render(app, page);
}

/// The popup of the serie page: a checkbox for each category, and a field to make a new one that gets the serie.
pub fn edit_serie(app: &Rc<App>, serie_id: i64) {
    let Some(api) = app.api() else { return };
    // The categories offered, by position, with whether the serie was in each.
    let offered: Rc<RefCell<Vec<(i64, bool)>>> = Rc::default();
    let shared = offered.clone();
    let popup = Popup::new(PopupKind::SerieCategories, move |api, form| {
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
            if !form.name.is_empty() {
                let id = api.create_category(&UserCategoryCreateDto { name: form.name }).await?;
                api.add_serie_to_category(id, serie_id).await?;
            }
            Ok(())
        }
    });
    let popup = popup::open(app, popup, Form::default());
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.my_categories().await }).await;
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
                        number: category.serie_ids.len() as i32,
                        parts: Default::default(),
                        checked: category.serie_ids.contains(&serie_id),
                    })
                    .collect();
                data.set_splits(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
            Err(error) => data.set_error(app.failed(&error).into()),
        }
        popup::revalidate(&app);
    });
}

#[cfg(test)]
mod tests {
    use super::moved;

    #[test]
    fn a_category_moves_one_place_and_not_out_of_the_list() {
        assert_eq!(moved(vec![1, 2, 3], 2, -1), Some(vec![2, 1, 3]));
        assert_eq!(moved(vec![1, 2, 3], 2, 1), Some(vec![1, 3, 2]));
        assert_eq!(moved(vec![1, 2, 3], 1, -1), None);
        assert_eq!(moved(vec![1, 2, 3], 3, 1), None);
        assert_eq!(moved(vec![1, 2, 3], 9, 1), None);
    }
}
