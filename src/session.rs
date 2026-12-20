//! Which session a call belongs to. A call is started from the [`Session`] signed in at that time: its answer is dropped
//! once that session is over, and a failure can only end that one, never the session signed in since.

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};

use crate::app::{App, error_key};
use crate::runtime::background;

/// The session signed in, if any. Signing in again makes another one, even to the same server as the same user.
#[derive(Default)]
pub struct Current(RefCell<Option<Arc<ManaxApi>>>);

impl Current {
    pub fn get(&self) -> Option<Arc<ManaxApi>> {
        self.0.borrow().clone()
    }

    pub fn set(&self, api: Arc<ManaxApi>) {
        *self.0.borrow_mut() = Some(api);
    }

    /// Ends the session, whichever it is.
    pub fn take(&self) -> Option<Arc<ManaxApi>> {
        self.0.borrow_mut().take()
    }

    pub fn is(&self, api: &Arc<ManaxApi>) -> bool {
        self.0
            .borrow()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, api))
    }

    /// Whether this failure of a call of `api` ends the session signed in.
    fn is_ended_by(&self, api: &Arc<ManaxApi>, error: &ApiError) -> bool {
        error.is_authentication_lost() && self.is(api)
    }
}

/// The session some work was started in, from [`App::session`].
#[derive(Clone)]
pub struct Session {
    app: Rc<App>,
    api: Arc<ManaxApi>,
}

impl Session {
    pub fn new(app: &Rc<App>, api: Arc<ManaxApi>) -> Self {
        Self { app: app.clone(), api }
    }

    pub fn api(&self) -> Arc<ManaxApi> {
        self.api.clone()
    }

    /// Whether it is still the session signed in.
    pub fn is_current(&self) -> bool {
        self.app.current.is(&self.api)
    }

    /// Makes a call on the runtime; `None` when the session ended before the answer.
    pub async fn ask<F>(&self, call: impl FnOnce(Arc<ManaxApi>) -> F) -> Option<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let answer = background(call(self.api())).await;
        self.is_current().then_some(answer)
    }

    /// Handles a failed call of this session (`ManaxApi` has logged it): when the server refused the session, and it is
    /// still the one signed in, goes back to the sign-in screen. Returns the key of the text to show (see `error_key`).
    pub fn failed(&self, error: &ApiError) -> String {
        if self.app.current.is_ended_by(&self.api, error) {
            self.app.session_refused();
        }
        error_key(error)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use manax_library::api::{ApiError, ManaxApi};

    use super::Current;

    fn session() -> Arc<ManaxApi> {
        Arc::new(ManaxApi::new("http://localhost:1").unwrap())
    }

    #[test]
    fn a_late_refusal_of_the_session_before_keeps_the_one_signed_in() {
        let current = Current::default();
        let before = session();
        current.set(before.clone());
        assert!(current.is_ended_by(&before, &ApiError::NotSignedIn));

        // Signed out, then in again at the same address.
        current.take();
        assert!(!current.is_ended_by(&before, &ApiError::NotSignedIn));
        let after = session();
        current.set(after.clone());
        assert!(!current.is(&before));
        assert!(!current.is_ended_by(&before, &ApiError::NotSignedIn));
        assert!(current.is_ended_by(&after, &ApiError::NotSignedIn));
    }

    #[test]
    fn only_a_refused_session_ends() {
        let current = Current::default();
        let api = session();
        current.set(api.clone());
        assert!(!current.is_ended_by(&api, &ApiError::Timeout));
        assert!(!current.is_ended_by(&api, &ApiError::Unreachable));
    }
}
