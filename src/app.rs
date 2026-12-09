use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use slint::ComponentHandle;

use crate::chapters::ChaptersState;
use crate::reader::ReaderState;
use crate::runtime::background;
use crate::series::SeriesState;
use crate::{AppWindow, Screen, chapters, reader, series};

/// The state of the client. Lives on the UI thread only; work started from it comes back to it.
pub struct App {
    window: slint::Weak<AppWindow>,
    api: RefCell<Option<Arc<ManaxApi>>>,
    pub series: RefCell<SeriesState>,
    pub chapters: RefCell<ChaptersState>,
    pub reader: RefCell<ReaderState>,
}

impl App {
    pub fn new(window: &AppWindow) -> Rc<Self> {
        let app = Rc::new(Self {
            window: window.as_weak(),
            api: RefCell::default(),
            series: RefCell::new(SeriesState::default()),
            chapters: RefCell::new(ChaptersState::default()),
            reader: RefCell::new(ReaderState::default()),
        });
        series::attach(&app, window);
        chapters::attach(&app, window);
        reader::attach(&app, window);
        app
    }

    pub fn window(&self) -> AppWindow {
        self.window.unwrap()
    }

    pub fn api(&self) -> Option<Arc<ManaxApi>> {
        self.api.borrow().clone()
    }

    /// Runs a future on the UI thread, so it can touch the state between its awaits.
    pub fn spawn(future: impl Future<Output = ()> + 'static) {
        slint::spawn_local(future).expect("the Slint event loop is not running");
    }

    /// Reports a failed call; a lost session goes back to the sign-in screen. Returns the text to show.
    pub fn failed(&self, error: &ApiError) -> String {
        if error.is_authentication_lost() {
            self.sign_out("Your session expired: sign in again.");
        }
        tracing::warn!(error = %error.key(), "call failed");
        error_text(error)
    }

    fn sign_out(&self, reason: &str) {
        if let Some(api) = self.api.borrow_mut().take() {
            api.sign_out();
        }
        let window = self.window();
        window.set_login_error(reason.into());
        window.set_password(Default::default());
        window.set_screen(Screen::Login);
    }
}

pub fn wire(app: &Rc<App>, window: &AppWindow) {
    let app = app.clone();
    window.on_login(move || login(&app));
}

fn login(app: &Rc<App>) {
    let window = app.window();
    if window.get_login_busy() {
        return;
    }
    let api = match ManaxApi::new(&window.get_address()) {
        Ok(api) => Arc::new(api),
        Err(error) => {
            window.set_login_error(error_text(&error).into());
            return;
        }
    };
    let username = window.get_username().to_string();
    let password = window.get_password().to_string();
    window.set_login_busy(true);
    window.set_login_error(Default::default());

    let app = app.clone();
    App::spawn(async move {
        let result = background({
            let api = api.clone();
            async move { api.login(&username, &password).await }
        })
        .await;
        let window = app.window();
        window.set_login_busy(false);
        match result {
            Ok(user) => {
                tracing::info!(user = user.id, "signed in");
                *app.api.borrow_mut() = Some(api);
                window.set_password(Default::default());
                window.set_screen(Screen::Series);
                series::load(&app);
            }
            Err(error) => window.set_login_error(error_text(&error).into()),
        }
    });
}

pub fn error_text(error: &ApiError) -> String {
    use manax_library::ErrorCode;
    match error {
        ApiError::InvalidAddress => "Invalid server address.".into(),
        ApiError::Unreachable => "The server cannot be reached.".into(),
        ApiError::Timeout => "The server did not answer in time.".into(),
        ApiError::Refused {
            code: ErrorCode::BadCredentials,
            ..
        } => "Wrong username or password.".into(),
        ApiError::Refused {
            code: ErrorCode::TooManyLoginAttempts,
            ..
        } => "Too many attempts: try again later.".into(),
        other => format!("Failed: {}", other.key()),
    }
}
