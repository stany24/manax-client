//! The popup over the window: the edit forms and delete confirmations. One at a
//! time; it stays open, with the error, when the server refuses.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::permission::Permission;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc;

use crate::app::{App, bind};
use crate::session::Session;
use crate::store::{Change, Stage};
use crate::ui_int::to_ui;
use crate::{AgeOption, AppWindow, PopupData, PopupKind, notices};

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

/// What is asked of the open popup.
type Ask<T> = dyn Fn(&Rc<App>) -> T;
type Call<T> = Pin<Box<dyn Future<Output = Result<T, ApiError>> + Send>>;
/// Makes the call of the confirm button; `None` when the form is not ready.
type Submit<T> = dyn Fn(&Rc<App>, Arc<ManaxApi>) -> Option<Call<T>>;
/// What follows a call that succeeded, given what it answered and whether the popup was still open.
type Done<T> = dyn Fn(&Rc<App>, T, bool);
/// The call sent, then what follows it when it succeeded; `None` once the session ended.
type Sent = Pin<Box<dyn Future<Output = Option<Result<Finish, ApiError>>>>>;
/// Sends what the form reads; `None` when it is not ready.
type SendForm = dyn Fn(&Rc<App>, Session) -> Option<Sent>;
type Finish = Box<dyn FnOnce(&Rc<App>, bool)>;

/// A popup to [`open`], whose call answers a `T`.
pub struct Popup<T> {
    kind: PopupKind,
    fill: Box<Ask<()>>,
    changed: Box<Ask<()>>,
    ready: Box<Ask<bool>>,
    call: Box<Submit<T>>,
    done: Rc<Done<T>>,
}

impl<T: Send + 'static> Popup<T> {
    /// `send` makes the call of the confirm button from what the form reads.
    pub fn new<F, R>(kind: PopupKind, form: F, send: impl Fn(Arc<ManaxApi>, F::Value) -> R + 'static) -> Self
    where
        F: Form,
        R: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        Self::checked(kind, form, Some, send)
    }

    /// As `new`, with what `build` makes of the fields, the DTO the call sends: `None` when the server would refuse it.
    pub fn checked<F, D, R>(
        kind: PopupKind,
        form: F,
        build: impl Fn(F::Value) -> Option<D> + 'static,
        send: impl Fn(Arc<ManaxApi>, D) -> R + 'static,
    ) -> Self
    where
        F: Form,
        D: 'static,
        R: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        let form = Rc::new(form);
        let (filled, changed) = (form.clone(), form.clone());
        let read: Rc<Ask<Option<D>>> = Rc::new(move |app| form.read(app).and_then(&build));
        let ready = read.clone();
        Self {
            kind,
            fill: Box::new(move |app| filled.fill(app)),
            changed: Box::new(move |app| changed.changed(app)),
            ready: Box::new(move |app| ready(app).is_some()),
            call: Box::new(move |app, api| Some(Box::pin(send(api, read(app)?)))),
            done: Rc::new(|_, _, _| ()),
        }
    }

    /// Asks before a deletion, naming what goes.
    pub fn confirmation<R>(
        kind: PopupKind,
        name: impl Into<String>,
        send: impl Fn(Arc<ManaxApi>) -> R + 'static,
    ) -> Self
    where
        R: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        Self::new(kind, Confirmation(name.into()), move |api, ()| send(api))
    }

    /// Runs after the call succeeded, with what it answered, even when the user left the popup meanwhile: its last
    /// argument is whether they had not. Once they left, it opens no page and no popup.
    pub fn then(mut self, done: impl Fn(&Rc<App>, T, bool) + 'static) -> Self {
        self.done = Rc::new(done);
        self
    }
}

/// The popup shown, or one that was.
pub struct OpenPopup {
    kind: PopupKind,
    changed: Box<Ask<()>>,
    ready: Box<Ask<bool>>,
    send: Box<SendForm>,
}

impl OpenPopup {
    /// Shows what arrived since the popup opened, then checks the form again. Nothing happens once it is closed.
    pub fn update(self: &Rc<Self>, app: &Rc<App>, show: impl FnOnce(&AppWindow)) {
        if is_open(app, self) {
            show(&app.window());
            revalidate(app);
        }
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

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<PopupData>();
    let on = |work: fn(&Rc<App>)| bind!(app, |app| work(&app));
    data.on_edited(on(validate));
    data.on_confirm(on(|app| confirm_then(app, |_| ())));
    data.on_cancel(on(close));
}

/// Shows the popup in place of any other.
pub fn open<T: Send + 'static>(app: &Rc<App>, popup: Popup<T>) -> Rc<OpenPopup> {
    close(app);
    (popup.fill)(app);
    let Popup {
        kind,
        changed,
        ready,
        call,
        done,
        ..
    } = popup;
    let popup = Rc::new(OpenPopup {
        kind,
        changed,
        ready,
        send: Box::new(move |app, session| {
            let call = call(app, session.api())?;
            let done = done.clone();
            Some(Box::pin(async move {
                let result = session.ask(|_| call).await?;
                Some(result.map(|answer| Box::new(move |app: &Rc<App>, open| done(app, answer, open)) as Finish))
            }))
        }),
    });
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

/// Opens the popup and waits for what its call answers, given even when the user left the popup during the call. `None`
/// when they left it without a call that succeeded.
pub async fn ask<T: Send + 'static>(app: &Rc<App>, popup: Popup<T>) -> Option<T> {
    let (sender, mut answers) = mpsc::unbounded_channel();
    // Leaving the popup drops it, and the sender with it once no call is out.
    open(
        app,
        popup.then(move |_, answer, _| {
            let _ = sender.send(answer);
        }),
    );
    answers.recv().await
}

fn is_open(app: &App, popup: &Rc<OpenPopup>) -> bool {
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

/// Checks the form again, after what it needs was loaded.
pub fn revalidate(app: &Rc<App>) {
    validate(app);
}

/// Sends the form; `then` runs once the server took it, unless the user left the popup meanwhile.
pub fn confirm_then(app: &Rc<App>, then: impl FnOnce(&Rc<App>) + 'static) {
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
    let Some(sent) = (popup.send)(app, session.clone()) else {
        return;
    };
    data.set_busy(true);
    data.set_error(Default::default());
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = sent.await else { return };
        match result {
            Ok(finish) => {
                let open = is_open(&app, &popup);
                if open {
                    close(&app);
                }
                finish(&app, open);
                if open {
                    then(&app);
                }
            }
            Err(error) => {
                // May end the session, and close the popup with its page.
                let key = session.failed(&error);
                if is_open(&app, &popup) {
                    let window = app.window();
                    let data = window.global::<PopupData>();
                    data.set_busy(false);
                    data.set_error(key.into());
                } else if session.is_current() {
                    notices::show(&app, &key);
                }
            }
        }
    });
}

/// Offers the age ratings in the popup: with the feature on, to those who may read them. `select_first` picks
/// the lowest when none is chosen. Returns whether they are offered.
pub fn offer_age_ratings(app: &Rc<App>, popup: &Rc<OpenPopup>, select_first: bool) -> bool {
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

fn show_age_ratings(app: &Rc<App>, popup: &Rc<OpenPopup>, select_first: bool) {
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

#[cfg(test)]
mod tests {
    use super::level;

    #[test]
    fn a_level_is_a_number() {
        assert_eq!((level(" -2 "), level("10")), (Some(-2), Some(10)));
        assert_eq!((level(""), level("one"), level("1.5")), (None, None, None));
    }
}
