//! A form the server fills once a session: what is typed stays across the page's openings, an answer from a session
//! that ended is dropped, and the form is forgotten on sign-out. Loading only: sending the form is the page's.

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};

use super::fetch::{Outcome, drive};
use super::resource::{Finish, Load, Stage};
use crate::app::App;
use crate::runtime::background;

/// The server's side of a form: where its load stands, and the value once it is there.
pub struct LoadedForm<T> {
    load: RefCell<Load<T>>,
}

impl<T> Default for LoadedForm<T> {
    fn default() -> Self {
        Self {
            load: RefCell::default(),
        }
    }
}

impl<T> LoadedForm<T> {
    /// The form was filled: later openings leave it as it is.
    pub fn is_loaded(&self) -> bool {
        self.load.borrow().value().is_some()
    }

    /// Forgets the value and drops the load in flight, when the session ends.
    pub fn reset(&self) {
        *self.load.borrow_mut() = Load::default();
    }

    /// Whether to fetch now: not once the form is there, nor while it is coming.
    fn begin(&self) -> bool {
        self.load.borrow_mut().start(false)
    }

    /// Takes an answer, unless the session it was asked in has ended (`None`).
    fn settle(&self, session_is_current: bool, result: Result<T, ApiError>) -> Option<Finish> {
        session_is_current.then(|| self.load.borrow_mut().finish(result))
    }
}

impl<T: Send + 'static> LoadedForm<T> {
    /// The page is shown: fetches the form unless it is there or coming. `render` follows each stage the form reaches,
    /// the value only once; the page fills its fields from it.
    pub fn open<F>(
        self: &Rc<Self>,
        app: &Rc<App>,
        fetch: impl Fn(Arc<ManaxApi>) -> F + 'static,
        render: fn(&Rc<App>, Stage<&T>),
    ) where
        F: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        let Some(api) = app.api() else { return };
        if !self.begin() {
            return;
        }
        render(app, Stage::Loading);
        let (form, app) = (self.clone(), app.clone());
        App::spawn(async move {
            let outcome = drive(
                || background(fetch(api.clone())),
                |result| {
                    let current = app.api().is_some_and(|current| Arc::ptr_eq(&current, &api));
                    form.settle(current, result)
                },
            )
            .await;
            if matches!(outcome, Outcome::Dropped) {
                return;
            }
            render(&app, form.load.borrow().stage());
            // After the render: a lost session forgets the form.
            if let Outcome::Failed(error) = outcome {
                app.failed(&error);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::future;

    use manax_library::api::ApiError;

    use super::{LoadedForm, Outcome, Stage, drive};

    /// Drives the form with one answer; `current` says whether the session is still the one that asked.
    fn answer(form: &LoadedForm<i32>, current: bool, result: Result<i32, ApiError>) -> Outcome {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let result = std::cell::RefCell::new(Some(result));
        runtime.block_on(drive(
            || future::ready(result.borrow_mut().take().expect("one fetch too many")),
            |result| form.settle(current, result),
        ))
    }

    #[test]
    fn a_second_opening_keeps_what_was_typed() {
        let form = LoadedForm::default();
        assert!(form.begin());
        assert!(!form.begin(), "coming");
        assert!(matches!(answer(&form, true, Ok(1)), Outcome::Done));
        assert!(form.is_loaded());
        assert!(!form.begin(), "there");
        assert_eq!(form.load.borrow().stage(), Stage::Ready(&1));
    }

    #[test]
    fn an_answer_for_an_ended_session_is_dropped() {
        let form = LoadedForm::default();
        assert!(form.begin());
        // Signed out, in again, and the form asked again before the first answer comes.
        form.reset();
        assert!(form.begin());
        assert!(matches!(answer(&form, false, Ok(1)), Outcome::Dropped));
        assert!(!form.is_loaded());
        assert_eq!(form.load.borrow().stage(), Stage::Loading);
        assert!(matches!(answer(&form, true, Ok(2)), Outcome::Done));
        assert_eq!(form.load.borrow().stage(), Stage::Ready(&2));
    }

    #[test]
    fn an_answer_after_the_reset_is_dropped() {
        let form = LoadedForm::default();
        assert!(form.begin());
        form.reset();
        assert!(matches!(answer(&form, true, Ok(1)), Outcome::Dropped));
        assert!(!form.is_loaded());
    }

    #[test]
    fn a_failure_shows_through_the_load_and_is_tried_again() {
        let form = LoadedForm::default();
        assert!(form.begin());
        assert!(matches!(
            answer(&form, true, Err(ApiError::Timeout)),
            Outcome::Failed(ApiError::Timeout)
        ));
        assert!(!form.is_loaded());
        assert_eq!(form.load.borrow().stage(), Stage::Failed("Timeout".to_owned()));
        assert!(form.begin(), "asked again by the next opening");
        assert_eq!(form.load.borrow().stage(), Stage::Loading);
    }
}
