//! Acting on the series selected in a grid: what the action bar of the browse page offers, and its popups.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::batch::{BatchFailureDto, SeriesCategoriesDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::UserCategoryCreateDto;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::popup::{self, Form, Popup};
use crate::series::{self, SeriesPage};
use crate::ui_int::{from_ui, to_ui, ui_index};
use crate::{AppWindow, BrowseData, BulkAction, FailureRow, PopupData, PopupKind, TagOption, categories};

/// The serie and the title of each serie selected, in the order shown.
type Selected = Vec<(i64, String)>;

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<BrowseData>();
    data.on_select_mode(bind!(app, |app, on| {
        if let Some(page) = app.current_series() {
            series::set_selecting(&app, &page, on);
        }
    }));
    data.on_pick_serie(bind!(app, |app, id, range| {
        if let Some(page) = app.current_series() {
            series::pick(&app, &page, from_ui::<u32>(id).into(), range);
        }
    }));
    data.on_select_all(bind!(app, |app| {
        if let Some(page) = app.current_series() {
            series::select_all(&app, &page);
        }
    }));
    data.on_act(bind!(app, |app, action| {
        if let Some(page) = app.current_series() {
            act(&app, &page, action);
        }
    }));
}

/// Offers the actions the user may do.
pub fn show_actions(app: &Rc<App>) {
    let store = app.store();
    let window = app.window();
    let data = window.global::<BrowseData>();
    data.set_can_mark(store.allows(Permission::WriteChapterRead));
    data.set_can_categorize(store.allows(Permission::ReadMyCategories) && store.allows(Permission::WriteMyCategories));
    data.set_can_rank(store.allows(Permission::ReadRanks) && store.allows(Permission::SetMyRank));
}

fn act(app: &Rc<App>, page: &Rc<SeriesPage>, action: BulkAction) {
    let selected = series::selected(page);
    if selected.is_empty() {
        return;
    }
    match action {
        BulkAction::MarkRead => mark(app, selected, true),
        BulkAction::MarkUnread => mark(app, selected, false),
        BulkAction::Categories => categorize(app, selected),
        BulkAction::Rank => rank(app, selected),
    }
}

fn ids(selected: &Selected) -> Arc<[i64]> {
    selected.iter().map(|(id, _)| *id).collect()
}

/// A confirmation naming how many series are touched.
struct Count(usize);

impl Form for Count {
    type Value = ();

    fn fill(&self, app: &Rc<App>) {
        app.window().global::<PopupData>().set_count(to_ui(self.0));
    }

    fn read(&self, _: &Rc<App>) -> Option<()> {
        Some(())
    }
}

/// The series a call of several could not change, filled by the call and read once it succeeded.
#[derive(Clone, Default)]
struct Failures(Arc<Mutex<Vec<BatchFailureDto>>>);

impl Failures {
    async fn keep(self, call: impl Future<Output = Result<Vec<BatchFailureDto>, ApiError>>) -> Result<(), ApiError> {
        let failed = call.await?;
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = failed;
        Ok(())
    }

    /// Names the series that could not be changed, and why; they stay selected.
    fn report(&self, app: &Rc<App>, selected: &Selected) {
        let failed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if failed.is_empty() {
            return;
        }
        let rows: Vec<FailureRow> = failed
            .iter()
            .map(|failure| {
                let title = selected.iter().find(|(id, _)| *id == failure.serie_id);
                FailureRow {
                    title: title.map_or_else(String::new, |(_, title)| title.clone()).into(),
                    reason: failure.code.name().into(),
                }
            })
            .collect();
        popup::open(
            app,
            Popup::new(PopupKind::BulkFailures, Report(rows), |_, ()| async { Ok(()) }),
        );
    }
}

struct Report(Vec<FailureRow>);

impl Form for Report {
    type Value = ();

    fn fill(&self, app: &Rc<App>) {
        let rows = Rc::new(VecModel::from(self.0.clone()));
        app.window().global::<PopupData>().set_failures(ModelRc::from(rows));
    }

    fn read(&self, _: &Rc<App>) -> Option<()> {
        Some(())
    }
}

/// A popup whose call changes several series: once it succeeded, `done` runs and the failures are reported.
fn open<F, T, R>(
    app: &Rc<App>,
    kind: PopupKind,
    form: F,
    build: impl Fn(F::Value) -> Option<T> + 'static,
    selected: Selected,
    send: impl Fn(Arc<ManaxApi>, T) -> R + 'static,
    done: impl Fn(&Rc<App>) + 'static,
) -> Rc<Popup>
where
    F: Form,
    T: 'static,
    R: Future<Output = Result<Vec<BatchFailureDto>, ApiError>> + Send + 'static,
{
    let failures = Failures::default();
    let kept = failures.clone();
    let popup =
        Popup::checked(kind, form, build, move |api, value| kept.clone().keep(send(api, value))).then(move |app| {
            done(app);
            failures.report(app, &selected);
        });
    popup::open(app, popup)
}

fn mark(app: &Rc<App>, selected: Selected, read: bool) {
    let kind = if read {
        PopupKind::BulkRead
    } else {
        PopupKind::BulkUnread
    };
    let series = ids(&selected);
    let send = move |api: Arc<ManaxApi>, ()| {
        let series = series.clone();
        async move { api.mark_series(&series, read).await }
    };
    // The server tells which reads changed.
    open(app, kind, Count(selected.len()), Some, selected, send, |_| ());
}

/// What the categories popup is filled with: nothing changes until the user picks.
struct CategoriesForm {
    /// The categories offered, in the order shown. Empty until they are loaded.
    offered: Rc<RefCell<Vec<i64>>>,
}

#[derive(Clone)]
struct Categorized {
    add: Vec<i64>,
    remove: Vec<i64>,
    new: Option<UserCategoryCreateDto>,
}

impl Form for CategoriesForm {
    type Value = Categorized;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_name(Default::default());
        data.set_choices(ModelRc::default());
    }

    fn read(&self, app: &Rc<App>) -> Option<Categorized> {
        let (add, remove) = choices(app, &self.offered.borrow());
        let new = categories::new_category_of(popup::trimmed(app.window().global::<PopupData>().get_name()))?;
        Some(Categorized { add, remove, new })
            .filter(|chosen| !chosen.add.is_empty() || !chosen.remove.is_empty() || chosen.new.is_some())
    }
}

/// The ids of `offered` picked to be added and to be removed, in the three state checkboxes of the popup.
fn choices(app: &App, offered: &[i64]) -> (Vec<i64>, Vec<i64>) {
    let rows = app.window().global::<PopupData>().get_choices();
    let picked = |state: i32| -> Vec<i64> {
        offered
            .iter()
            .zip(rows.iter())
            .filter(|(_, row)| row.state == state)
            .map(|(id, _)| *id)
            .collect()
    };
    (picked(1), picked(2))
}

/// A three state checkbox, leaving its id as it is until picked.
fn choice(id: i64, name: &str) -> TagOption {
    TagOption {
        id: to_ui(id),
        name: name.into(),
        state: 0,
    }
}

fn categorize(app: &Rc<App>, selected: Selected) {
    let Some(session) = app.session() else { return };
    let offered: Rc<RefCell<Vec<i64>>> = Rc::default();
    let form = CategoriesForm {
        offered: offered.clone(),
    };
    let series = ids(&selected);
    let send = move |api: Arc<ManaxApi>, mut chosen: Categorized| {
        let serie_ids = series.to_vec();
        async move {
            if let Some(category) = &chosen.new {
                chosen.add.push(api.create_category(category).await?);
            }
            let change = SeriesCategoriesDto {
                serie_ids,
                add_category_ids: chosen.add,
                remove_category_ids: chosen.remove,
            };
            api.categorize_series(&change).await
        }
    };
    let popup = open(
        app,
        PopupKind::BulkCategories,
        form,
        Some,
        selected,
        send,
        categories::reload,
    );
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
                    *offered.borrow_mut() = categories.iter().map(|category| category.id).collect();
                    let rows: Vec<TagOption> = categories
                        .iter()
                        .map(|category| choice(category.id, &category.name))
                        .collect();
                    data.set_choices(ModelRc::from(Rc::new(VecModel::from(rows))));
                }
                Err(key) => data.set_error(key.into()),
            }
        });
    });
}

/// The ranks from the best, then none.
struct RankForm(Vec<(i64, String)>);

impl Form for RankForm {
    /// `None` to remove the rank.
    type Value = Option<i64>;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        let names: Vec<slint::SharedString> = self.0.iter().map(|(_, name)| name.into()).collect();
        data.set_problems(ModelRc::from(Rc::new(VecModel::from(names))));
        data.set_problem(-1);
    }

    fn read(&self, app: &Rc<App>) -> Option<Option<i64>> {
        let picked = ui_index(app.window().global::<PopupData>().get_problem())?;
        Some(self.0.get(picked).map(|(id, _)| *id))
    }
}

fn rank(app: &Rc<App>, selected: Selected) {
    let Some(mut ranks) = app.store().ranks() else { return };
    ranks.sort_by(|a, b| b.value.cmp(&a.value).then(a.id.cmp(&b.id)));
    let form = RankForm(ranks.iter().map(|rank| (rank.id, rank.name.clone())).collect());
    let series = ids(&selected);
    let send = move |api: Arc<ManaxApi>, rank_id| {
        let series = series.clone();
        async move { api.rank_series(&series, rank_id).await }
    };
    open(app, PopupKind::BulkRank, form, Some, selected, send, |app| {
        app.store().reload_my_ranks(app);
    });
}
