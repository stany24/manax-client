//! The popup over the window: the edit forms and delete confirmations. One at a
//! time; it stays open, with the error, when the server refuses.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::permission::Permission;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::password;
use crate::serie_edit;
use crate::store::{Change, Stage};
use crate::ui_int::to_ui;
use crate::{AgeOption, AppWindow, PermissionRow, PopupData, PopupKind};

/// What a popup asks for. Each form lives beside the page opening it.
pub trait Form: 'static {
    /// The fields as typed.
    type Value;

    /// Sets every field the view shows for it: the form open before may have used the same ones.
    fn fill(&self, app: &Rc<App>);

    /// Shows what depends on the fields, as the form opens and at each change.
    fn changed(&self, _app: &Rc<App>) {}

    /// The fields, trimmed; `None` while something is missing.
    fn read(&self, app: &Rc<App>) -> Option<Self::Value>;
}

pub type Call = Pin<Box<dyn Future<Output = Result<(), ApiError>> + Send>>;

/// What is asked of the open popup.
type Ask<T> = dyn Fn(&Rc<App>) -> T;
type Done = Box<Ask<()>>;
type Submit = dyn Fn(&Rc<App>, Arc<ManaxApi>) -> Option<Call>;

pub struct Popup {
    kind: PopupKind,
    fill: Done,
    changed: Done,
    ready: Box<Ask<bool>>,
    /// The call of the confirm button; `None` when the form is not ready.
    call: Box<Submit>,
    done: Option<Done>,
    search: Option<Done>,
    /// The user a user form edits.
    user: Option<i64>,
}

impl Popup {
    /// `send` makes the call of the confirm button from what the form reads.
    pub fn new<F, R>(kind: PopupKind, form: F, send: impl Fn(Arc<ManaxApi>, F::Value) -> R + 'static) -> Self
    where
        F: Form,
        R: Future<Output = Result<(), ApiError>> + Send + 'static,
    {
        Self::checked(kind, form, Some, send)
    }

    /// As `new`, with what `build` makes of the fields, the DTO the call sends: `None` when the server would refuse it.
    pub fn checked<F, T, R>(
        kind: PopupKind,
        form: F,
        build: impl Fn(F::Value) -> Option<T> + 'static,
        send: impl Fn(Arc<ManaxApi>, T) -> R + 'static,
    ) -> Self
    where
        F: Form,
        T: 'static,
        R: Future<Output = Result<(), ApiError>> + Send + 'static,
    {
        let form = Rc::new(form);
        let (filled, changed) = (form.clone(), form.clone());
        let read: Rc<Ask<Option<T>>> = Rc::new(move |app| form.read(app).and_then(&build));
        let ready = read.clone();
        Self {
            kind,
            fill: Box::new(move |app| filled.fill(app)),
            changed: Box::new(move |app| changed.changed(app)),
            ready: Box::new(move |app| ready(app).is_some()),
            call: Box::new(move |app, api| Some(Box::pin(send(api, read(app)?)))),
            done: None,
            search: None,
            user: None,
        }
    }

    /// Asks before a deletion, naming what goes.
    pub fn confirmation<R>(
        kind: PopupKind,
        name: impl Into<String>,
        send: impl Fn(Arc<ManaxApi>) -> R + 'static,
    ) -> Self
    where
        R: Future<Output = Result<(), ApiError>> + Send + 'static,
    {
        Self::new(kind, Confirmation(name.into()), move |api, ()| send(api))
    }

    /// Runs after the call succeeded.
    pub fn then(mut self, done: impl Fn(&Rc<App>) + 'static) -> Self {
        self.done = Some(Box::new(done));
        self
    }

    /// Shows what arrived since the popup opened, then checks the form again. Nothing happens once it is closed.
    pub fn update(self: &Rc<Self>, app: &Rc<App>, show: impl FnOnce(&AppWindow)) {
        if is_open(app, self) {
            show(&app.window());
            revalidate(app);
        }
    }

    pub fn old<R>(kind: PopupKind, submit: impl Fn(Arc<ManaxApi>, OldForm) -> R + 'static) -> Self
    where
        R: Future<Output = Result<(), ApiError>> + Send + 'static,
    {
        Self {
            kind,
            fill: Box::new(|_| {}),
            changed: Box::new(|_| {}),
            ready: Box::new(move |app| ready_old(app, kind)),
            call: Box::new(move |app, api| Some(Box::pin(submit(api, read_old(app))))),
            done: None,
            search: None,
            user: None,
        }
    }

    /// Runs when the search of the popup changes.
    pub fn on_search(mut self, search: impl Fn(&Rc<App>) + 'static) -> Self {
        self.search = Some(Box::new(search));
        self
    }

    pub fn for_user(mut self, id: i64) -> Self {
        self.user = Some(id);
        self
    }

    pub fn user(&self) -> Option<i64> {
        self.user
    }
}

struct Confirmation(String);

impl Form for Confirmation {
    type Value = ();

    fn fill(&self, app: &Rc<App>) {
        app.window().global::<PopupData>().set_name(self.0.as_str().into());
    }

    fn read(&self, _: &Rc<App>) -> Option<()> {
        Some(())
    }
}

/// A name, or a path.
pub struct NameForm(pub String);

impl Form for NameForm {
    type Value = String;

    fn fill(&self, app: &Rc<App>) {
        app.window().global::<PopupData>().set_name(self.0.as_str().into());
    }

    fn read(&self, app: &Rc<App>) -> Option<String> {
        Some(trimmed(app.window().global::<PopupData>().get_name()))
    }
}

/// A name and a number, as typed.
pub struct LevelForm {
    pub name: String,
    pub value: String,
}

impl Form for LevelForm {
    type Value = (String, i32);

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_name(self.name.as_str().into());
        data.set_value(self.value.as_str().into());
    }

    fn read(&self, app: &Rc<App>) -> Option<(String, i32)> {
        let window = app.window();
        let data = window.global::<PopupData>();
        Some((trimmed(data.get_name()), level(&data.get_value())?))
    }
}

/// `None` without a number.
fn level(text: &str) -> Option<i32> {
    text.trim().parse().ok()
}

pub fn trimmed(text: SharedString) -> String {
    text.trim().to_owned()
}

/// Sets the age rating of a form, not offered until [`offer_age_ratings`].
pub fn fill_age_rating(app: &App, chosen: Option<i64>) {
    let window = app.window();
    let data = window.global::<PopupData>();
    data.set_age_rating(chosen.map_or(-1, to_ui));
    data.set_age_ratings(ModelRc::default());
    data.set_show_age_rating(false);
}

/// The age rating chosen, the one the form was filled with when none is offered.
pub fn age_rating(app: &App) -> Option<i64> {
    let chosen = app.window().global::<PopupData>().get_age_rating();
    Some(i64::from(chosen)).filter(|id| *id >= 0)
}

/// The positions of the rows checked.
pub fn checked_rows(app: &App) -> Vec<usize> {
    app.window()
        .global::<PopupData>()
        .get_splits()
        .iter()
        .enumerate()
        .filter(|(_, row)| row.checked)
        .map(|(index, _)| index)
        .collect()
}

/// The fields of the forms; each kind uses some.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OldForm {
    pub name: String,
    pub age_rating_id: Option<i64>,
    pub first_name: String,
    pub last_name: String,
    pub pseudonym: String,
    pub description: String,
    pub password: String,
    /// The value of an age rating, as typed.
    pub value: String,
    /// A `UserRole` number.
    pub role: i32,
    /// The codes of the permissions checked.
    pub permissions: Vec<i32>,
    /// The author picked among those of MangaUpdates.
    pub candidate: Option<usize>,
    /// The split chapters checked, by position.
    pub splits: Vec<usize>,
    /// The serie picked for an upload folder.
    pub serie: Option<i64>,
    /// The position of the problem picked to report an issue.
    pub problem: Option<usize>,
}

pub fn open_old(app: &Rc<App>, popup: Popup, form: OldForm) -> Rc<Popup> {
    close(app);
    let window = app.window();
    let data = window.global::<PopupData>();
    data.set_name(form.name.as_str().into());
    data.set_first_name(form.first_name.as_str().into());
    data.set_last_name(form.last_name.as_str().into());
    data.set_pseudonym(form.pseudonym.as_str().into());
    data.set_description(form.description.as_str().into());
    data.set_age_rating(form.age_rating_id.map_or(-1, to_ui));
    data.set_age_ratings(ModelRc::default());
    data.set_problems(ModelRc::default());
    data.set_problem(-1);
    data.set_show_age_rating(false);
    data.set_move_above(Default::default());
    data.set_move_below(Default::default());
    data.set_password(form.password.as_str().into());
    data.set_role(form.role);
    data.set_roles(ModelRc::default());
    data.set_new_password(Default::default());
    data.set_can_reset(false);
    data.set_can_edit_permissions(false);
    data.set_permissions_loaded(false);
    data.set_read_permissions(ModelRc::default());
    data.set_write_permissions(ModelRc::default());
    data.set_delete_permissions(ModelRc::default());
    data.set_other_permissions(ModelRc::default());
    data.set_value(form.value.as_str().into());
    data.set_candidate(form.candidate.map_or(-1, to_ui));
    data.set_candidates(ModelRc::default());
    data.set_preview(0);
    data.set_folder(Default::default());
    data.set_splits(ModelRc::default());
    data.set_search(Default::default());
    data.set_options(ModelRc::default());
    data.set_picked(-1);
    data.set_current(Default::default());
    data.set_refusal(Default::default());
    open(app, popup)
}

fn read_old(app: &App) -> OldForm {
    let window = app.window();
    let data = window.global::<PopupData>();
    let trimmed = |text: slint::SharedString| text.trim().to_owned();
    OldForm {
        name: trimmed(data.get_name()),
        age_rating_id: Some(i64::from(data.get_age_rating())).filter(|id| *id >= 0),
        first_name: trimmed(data.get_first_name()),
        last_name: trimmed(data.get_last_name()),
        pseudonym: trimmed(data.get_pseudonym()),
        description: trimmed(data.get_description()),
        password: trimmed(data.get_password()),
        value: trimmed(data.get_value()),
        candidate: usize::try_from(data.get_candidate()).ok(),
        problem: usize::try_from(data.get_problem()).ok(),
        serie: Some(i64::from(data.get_picked())).filter(|id| *id >= 0),
        role: data.get_role(),
        splits: data
            .get_splits()
            .iter()
            .enumerate()
            .filter(|(_, split)| split.checked)
            .map(|(index, _)| index)
            .collect(),
        permissions: [
            data.get_read_permissions(),
            data.get_write_permissions(),
            data.get_delete_permissions(),
            data.get_other_permissions(),
        ]
        .iter()
        .flat_map(|rows| rows.iter())
        .filter(|row| row.checked)
        .map(|row| row.code)
        .collect(),
    }
}

/// Whether the server would take these fields, for the popups without a DTO that checks them (see `Popup::checked`).
fn is_valid(kind: PopupKind, form: &OldForm) -> bool {
    match kind {
        PopupKind::Library | PopupKind::SavePoint | PopupKind::User => !form.name.is_empty(),
        PopupKind::NewUser => !form.name.is_empty(),
        PopupKind::ChooseRank | PopupKind::DeleteRank => form.problem.is_some(),
        PopupKind::PickAuthor => form.candidate.is_some(),
        PopupKind::MergeChapters => !form.splits.is_empty(),
        PopupKind::PickSerie => form.serie.is_some(),
        PopupKind::ReportChapterIssue | PopupKind::ReportSerieIssue => form.problem.is_some(),
        _ => true,
    }
}

fn ready_old(app: &Rc<App>, kind: PopupKind) -> bool {
    let window = app.window();
    let data = window.global::<PopupData>();
    let form = read_old(app);
    // A new user gets a rating when one can be chosen; permissions not loaded would all be removed.
    let ready = match kind {
        PopupKind::NewUser => {
            let check = password::check(&form.password, data.get_min_password_length());
            data.set_password_checks(password::shown(check));
            check.passes() && (!data.get_show_age_rating() || form.age_rating_id.is_some())
        }
        PopupKind::Serie => serie_edit::check(app),
        PopupKind::Permissions => data.get_permissions_loaded(),
        PopupKind::ReplaceChapter => data.get_preview() == 1,
        // A refused deletion is not asked for; one that could not be checked is.
        PopupKind::DeleteSavePoint => match data.get_preview() {
            1 => data.get_refusal().is_empty(),
            preview => preview == 2,
        },
        _ => true,
    };
    ready && is_valid(kind, &form)
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<PopupData>();
    let on = |work: fn(&Rc<App>)| bind!(app, |app| work(&app));
    data.on_edited(on(validate));
    data.on_confirm(on(|app| confirm(app, None)));
    data.on_cancel(on(close));
    data.on_search_edited(on(|app| {
        search(app);
        validate(app);
    }));
}

/// Shows the popup in place of any other.
pub fn open(app: &Rc<App>, popup: Popup) -> Rc<Popup> {
    close(app);
    let popup = Rc::new(popup);
    (popup.fill)(app);
    let window = app.window();
    let data = window.global::<PopupData>();
    data.set_busy(false);
    data.set_error(Default::default());
    *app.popup.borrow_mut() = Some(popup.clone());
    tracing::info!(popup = ?popup.kind, "popup opened");
    data.set_kind(popup.kind);
    validate(app);
    popup
}

pub fn is_open(app: &App, popup: &Rc<Popup>) -> bool {
    app.popup.borrow().as_ref().is_some_and(|open| Rc::ptr_eq(open, popup))
}

pub fn close(app: &Rc<App>) {
    let Some(popup) = app.popup.borrow_mut().take() else {
        return;
    };
    tracing::info!(popup = ?popup.kind, "popup closed");
    app.window().global::<PopupData>().set_kind(PopupKind::None);
}

fn validate(app: &Rc<App>) {
    let Some(popup) = app.popup.borrow().clone() else {
        return;
    };
    (popup.changed)(app);
    let ready = (popup.ready)(app);
    app.window().global::<PopupData>().set_valid(ready);
}

/// Runs the search of the open popup.
pub fn search(app: &Rc<App>) {
    let popup = app.popup.borrow().clone();
    if let Some(search) = popup.as_ref().and_then(|popup| popup.search.as_ref()) {
        search(app);
    }
}

/// Checks the form again, after what it needs was loaded.
pub fn revalidate(app: &Rc<App>) {
    validate(app);
}

/// Sends the form; `then` also runs once the server took it.
pub fn confirm(app: &Rc<App>, then: Option<fn(&Rc<App>, i64)>) {
    let Some(popup) = app.popup.borrow().clone() else {
        return;
    };
    let window = app.window();
    let data = window.global::<PopupData>();
    validate(app);
    if data.get_busy() || !data.get_valid() {
        return;
    }
    let Some(session) = app.session() else { return };
    let Some(call) = (popup.call)(app, session.api()) else {
        return;
    };
    data.set_busy(true);
    data.set_error(Default::default());
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|_| call).await else {
            return;
        };
        match result {
            Ok(()) => {
                if is_open(&app, &popup) {
                    close(&app);
                }
                if let Some(done) = &popup.done {
                    done(&app);
                }
                if let (Some(then), Some(user)) = (then, popup.user) {
                    then(&app, user);
                }
            }
            Err(error) => {
                let key = session.failed(&error);
                if is_open(&app, &popup) {
                    let window = app.window();
                    let data = window.global::<PopupData>();
                    data.set_busy(false);
                    data.set_error(key.into());
                }
            }
        }
    });
}

/// Offers the age ratings in the popup: with the feature on, to those who may read them. `select_first` picks
/// the lowest when none is chosen. Returns whether they are offered.
pub fn offer_age_ratings(app: &Rc<App>, popup: &Rc<Popup>, select_first: bool) -> bool {
    if !app.store().allows(Permission::ReadAgeRatings) {
        return false;
    }
    if select_first {
        app.store().subscribe(popup, |app, popup, change| {
            if *change == Change::AgeRatings {
                show_age_ratings(app, popup, true);
            }
        });
    } else {
        app.store().subscribe(popup, |app, popup, change| {
            if *change == Change::AgeRatings {
                show_age_ratings(app, popup, false);
            }
        });
    }
    show_age_ratings(app, popup, select_first);
    app.store().ensure_age_ratings(app);
    true
}

fn show_age_ratings(app: &Rc<App>, popup: &Rc<Popup>, select_first: bool) {
    let Stage::Ready(ratings) = app.store().age_ratings() else {
        return;
    };
    let options: Vec<AgeOption> = ratings
        .iter()
        .map(|rating| AgeOption {
            id: to_ui(rating.id),
            name: rating.name.as_str().into(),
        })
        .collect();
    popup.update(app, |window| {
        let data = window.global::<PopupData>();
        if select_first && data.get_age_rating() < 0 {
            data.set_age_rating(options.first().map_or(-1, |option| option.id));
        }
        data.set_age_ratings(ModelRc::from(Rc::new(VecModel::from(options))));
        data.set_show_age_rating(true);
    });
}

/// A column of the permission editor.
pub fn permission_rows(permissions: impl Iterator<Item = (Permission, bool)>) -> ModelRc<PermissionRow> {
    let rows: Vec<PermissionRow> = permissions
        .map(|(permission, checked)| PermissionRow {
            code: permission as i32,
            checked,
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

#[cfg(test)]
mod tests {
    use super::level;

    #[test]
    fn a_level_is_a_number() {
        assert_eq!((level(" -2 "), level("10")), (Some(-2), Some(10)));
        assert_eq!((level(""), level("one"), level("1.5")), (None, None, None));
    }
}
