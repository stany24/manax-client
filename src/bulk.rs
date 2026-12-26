//! Acting on the series selected in a grid: what the action bar of the browse page offers, and its popups.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::batch::{
    AgeRatingChange, BatchFailureDto, LibraryChangeDto, SeriesCategoriesDto, SeriesEditDto,
};
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::Status;
use manax_library::dto::user_category::UserCategoryCreateDto;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::popup::{self, Form, Popup};
use crate::series::{self, SeriesPage};
use crate::ui_int::{from_ui, to_ui, ui_index};
use crate::{
    AgeOption, AppWindow, BrowseData, BulkAction, FailureRow, PopupData, PopupKind, TagOption, categories, collate,
};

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
    data.set_can_edit(store.allows(Permission::WriteSeries));
    data.set_can_delete(store.allows(Permission::DeleteSeries));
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
        BulkAction::Edit => edit(app, selected),
        BulkAction::Delete => delete(app, selected),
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

/// What the edit popup offers beside the statuses, as known when it opens. Every field starts unchanged.
struct EditForm {
    series: Vec<i64>,
    /// By name; `None` when the user may not read the libraries.
    libraries: Option<Vec<(i64, String)>>,
    /// By name.
    tags: Vec<(i64, String)>,
}

/// The values of `PopupData` that leave a field of the edit popup as it is; see `ui/popup.slint`.
const SAME_STATUS: i32 = -1;
const SAME_LIBRARY: i32 = -2;
const SAME_AGE_RATING: i32 = -3;

fn status_of(picked: i32) -> Option<Status> {
    [Status::Ongoing, Status::Completed, Status::Hiatus, Status::Cancelled]
        .into_iter()
        .find(|status| *status as i32 == picked)
}

fn library_of(picked: i32) -> Option<LibraryChangeDto> {
    (picked != SAME_LIBRARY).then(|| LibraryChangeDto {
        library_id: Some(i64::from(picked)).filter(|id| *id >= 0),
    })
}

fn age_rating_of(picked: i32) -> Option<AgeRatingChange> {
    match picked {
        SAME_AGE_RATING => None,
        -2 => Some(AgeRatingChange::Automatic),
        -1 => Some(AgeRatingChange::Unrated),
        id => Some(AgeRatingChange::Rating(id.into())),
    }
}

impl Form for EditForm {
    type Value = SeriesEditDto;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_status(SAME_STATUS);
        data.set_library(SAME_LIBRARY);
        data.set_age_rating(SAME_AGE_RATING);
        data.set_age_ratings(ModelRc::default());
        data.set_show_age_rating(false);
        data.set_show_library(self.libraries.is_some());
        let libraries: Vec<AgeOption> = self
            .libraries
            .iter()
            .flatten()
            .map(|(id, name)| AgeOption {
                id: to_ui(*id),
                name: name.into(),
            })
            .collect();
        data.set_libraries(ModelRc::from(Rc::new(VecModel::from(libraries))));
        let tags: Vec<TagOption> = self.tags.iter().map(|(id, name)| choice(*id, name)).collect();
        data.set_choices(ModelRc::from(Rc::new(VecModel::from(tags))));
    }

    fn read(&self, app: &Rc<App>) -> Option<SeriesEditDto> {
        let window = app.window();
        let data = window.global::<PopupData>();
        let offered: Vec<i64> = self.tags.iter().map(|(id, _)| *id).collect();
        let (add_tag_ids, remove_tag_ids) = choices(app, &offered);
        Some(SeriesEditDto {
            serie_ids: self.series.clone(),
            status: status_of(data.get_status()),
            library: library_of(data.get_library()),
            age_rating: age_rating_of(data.get_age_rating()),
            add_tag_ids,
            remove_tag_ids,
        })
        .filter(SeriesEditDto::is_valid)
    }
}

/// Pairs of id and name, by name.
fn by_name(mut items: Vec<(i64, String)>) -> Vec<(i64, String)> {
    items.sort_by(|a, b| collate::compare(&a.1, &b.1).then(a.0.cmp(&b.0)));
    items
}

fn edit(app: &Rc<App>, selected: Selected) {
    let store = app.store();
    let libraries = store.libraries().map(|libraries| {
        by_name(
            libraries
                .iter()
                .map(|library| (library.id, library.name.clone()))
                .collect(),
        )
    });
    let tags = store.tags().unwrap_or_default();
    let tags = by_name(tags.iter().map(|tag| (tag.id, tag.name.clone())).collect());
    let form = EditForm {
        series: ids(&selected).to_vec(),
        libraries,
        tags,
    };
    let send = |api: Arc<ManaxApi>, change| async move { api.edit_series(&change).await };
    let popup = open(app, PopupKind::BulkEdit, form, Some, selected, send, |_| ());
    popup::offer_age_ratings(app, &popup, false);
}

/// Asks to type how many series go before removing them.
struct DeleteForm {
    titles: String,
    count: usize,
}

/// Whether what is typed is the number of series.
fn confirms(typed: &str, count: usize) -> bool {
    typed.trim().parse() == Ok(count)
}

impl Form for DeleteForm {
    type Value = ();

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_name(self.titles.as_str().into());
        data.set_value(Default::default());
        data.set_count(to_ui(self.count));
    }

    fn read(&self, app: &Rc<App>) -> Option<()> {
        confirms(&app.window().global::<PopupData>().get_value(), self.count).then_some(())
    }
}

fn delete(app: &Rc<App>, selected: Selected) {
    let titles: Vec<&str> = selected.iter().map(|(_, title)| title.as_str()).collect();
    let form = DeleteForm {
        titles: titles.join("\n"),
        count: selected.len(),
    };
    let series = ids(&selected);
    let send = move |api: Arc<ManaxApi>, ()| {
        let series = series.clone();
        async move { api.delete_series(&series).await }
    };
    open(app, PopupKind::BulkDelete, form, Some, selected, send, |_| ());
}

#[cfg(test)]
mod tests {
    use manax_library::dto::batch::AgeRatingChange;
    use manax_library::dto::serie::Status;

    use super::{age_rating_of, confirms, library_of, status_of};

    #[test]
    fn a_field_left_unchanged_is_not_sent() {
        assert_eq!((status_of(-1), library_of(-2), age_rating_of(-3)), (None, None, None));
        assert_eq!(status_of(2), Some(Status::Hiatus));
        assert_eq!(library_of(-1).unwrap().library_id, None);
        assert_eq!(library_of(4).unwrap().library_id, Some(4));
        assert_eq!(age_rating_of(-2), Some(AgeRatingChange::Automatic));
        assert_eq!(age_rating_of(-1), Some(AgeRatingChange::Unrated));
        assert_eq!(age_rating_of(7), Some(AgeRatingChange::Rating(7)));
    }

    #[test]
    fn a_deletion_is_confirmed_by_the_number_of_series() {
        assert!(confirms(" 12 ", 12));
        assert!(!confirms("1", 12));
        assert!(!confirms("", 0));
    }
}
