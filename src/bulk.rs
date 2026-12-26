//! Acting on the series selected in a grid: what the action bar of the browse page offers, and its popups.

use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::batch::BatchFailureDto;
use manax_library::dto::permission::Permission;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::popup::{self, Form, Popup};
use crate::series::{self, SeriesPage};
use crate::ui_int::{from_ui, to_ui};
use crate::{AppWindow, BrowseData, BulkAction, FailureRow, PopupData, PopupKind};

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
}

fn act(app: &Rc<App>, page: &Rc<SeriesPage>, action: BulkAction) {
    let selected = series::selected(page);
    if selected.is_empty() {
        return;
    }
    match action {
        BulkAction::MarkRead => mark(app, selected, true),
        BulkAction::MarkUnread => mark(app, selected, false),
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
) -> Rc<Popup>
where
    F: Form,
    T: 'static,
    R: Future<Output = Result<Vec<BatchFailureDto>, ApiError>> + Send + 'static,
{
    let failures = Failures::default();
    let kept = failures.clone();
    let popup = Popup::checked(kind, form, build, move |api, value| kept.clone().keep(send(api, value)))
        .then(move |app| failures.report(app, &selected));
    popup::open(app, popup)
}

fn mark(app: &Rc<App>, selected: Selected, read: bool) {
    let kind = if read {
        PopupKind::BulkRead
    } else {
        PopupKind::BulkUnread
    };
    let series = ids(&selected);
    open(app, kind, Count(series.len()), Some, selected, move |api, ()| {
        let series = series.clone();
        async move { api.mark_series(&series, read).await }
    });
}
