use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::user::{UserDto, UserRole};
use slint::ComponentHandle;

use crate::auto_upload::{self, UploadJob};
use crate::backup;
use crate::browse::BrowsePage;
use crate::bulk;
use crate::filter_memory::FilterMemory;
use crate::folders;
use crate::history::History;
use crate::import_run::ImportRun;
use crate::limits;
use crate::local_settings::LocalSettings;
use crate::login_store::{self, LoginValues};
use crate::migration;
use crate::navigation::Page;
use crate::notices::{self, Notices};
use crate::onboarding;
use crate::popup::OpenPopup;
use crate::processing::{CleanupJob, FetchJob, Folder};
use crate::runtime::background;
use crate::session::{Current, Session};
use crate::sources;
use crate::store::{self, LoadedForm, Store};
use crate::upload::UploadPage;
use crate::upload_trash::UploadTrash;
use crate::{
    AppWindow, Screen, about, account, browse, categories, home_rating, issues, language, new_serie, person, persons,
    popup, ranks, reader, reading_history, serie_edit, serie_page, series, server_settings, sidebar, stats, tags,
    upload, users,
};

/// Wires a Slint callback to the app without owning it: `data.on_x(bind!(app, |app, index| ...))`. The closure
/// holds a `Weak` and does nothing (returns `Default::default()`) once the app is gone.
macro_rules! bind {
    ($app:expr, |$upgraded:ident $(, $argument:tt $(: $type:ty)?)*| $body:expr) => {{
        let weak = std::rc::Rc::downgrade($app);
        move |$($argument $(: $type)?),*| match weak.upgrade() {
            Some($upgraded) => $body,
            None => Default::default(),
        }
    }};
}
pub(crate) use bind;

/// The state of the client. Lives on the UI thread only; work started from it comes back to it.
pub struct App {
    window: slint::Weak<AppWindow>,
    pub(crate) current: Current,
    pub(crate) history: RefCell<History<Page>>,
    store: Store,
    /// The signed-in user, as it was at sign-in.
    user: RefCell<Option<UserDto>>,
    /// The popup on screen.
    pub(crate) popup: RefCell<Option<Rc<OpenPopup>>>,
    pub serie_edit: serie_edit::Slot,
    pub(crate) notices: RefCell<Notices>,
    pub trash: Arc<UploadTrash>,
    pub(crate) migration: migration::Migration,
    pub(crate) sources: sources::Sources,
    /// Who works on the processing folder, and the runs that do.
    pub(crate) processing: Folder<UploadPage>,
    pub(crate) fetch: ImportRun<FetchJob>,
    pub(crate) cleanup: ImportRun<CleanupJob>,
    pub(crate) auto_upload: ImportRun<UploadJob>,
    pub(crate) backup: backup::Watch,
    /// The server limits form, the owner's.
    pub(crate) limits: Rc<LoadedForm<ServerLimitsDto>>,
    /// The settings files of the data folder, read once.
    pub(crate) local: LocalSettings,
    /// The filters of the libraries and categories.
    pub(crate) filters: FilterMemory,
}

impl App {
    pub fn new(window: &AppWindow) -> Rc<Self> {
        let app = Rc::new(Self {
            window: window.as_weak(),
            current: Current::default(),
            history: RefCell::default(),
            store: Store::default(),
            user: RefCell::default(),
            popup: RefCell::default(),
            serie_edit: Default::default(),
            notices: RefCell::default(),
            trash: Arc::default(),
            migration: Default::default(),
            sources: Default::default(),
            processing: Default::default(),
            fetch: Default::default(),
            cleanup: Default::default(),
            auto_upload: Default::default(),
            backup: Default::default(),
            limits: Default::default(),
            local: LocalSettings::open(),
            filters: FilterMemory::default(),
        });
        language::attach(window, &app.local.appearance);
        sidebar::attach(&app, window);
        browse::attach(&app, window);
        new_serie::attach(&app, window);
        series::attach(&app, window);
        bulk::attach(&app, window);
        serie_page::attach(&app, window);
        reader::attach(&app, window);
        tags::attach(&app, window);
        ranks::attach(&app, window);
        reading_history::attach(&app, window);
        categories::attach(&app, window);
        stats::attach(&app, window);
        issues::attach(&app, window);
        persons::attach(&app, window);
        person::attach(&app, window);
        popup::attach(&app, window);
        serie_edit::attach(&app, window);
        users::attach(&app, window);
        account::attach(&app, window);
        home_rating::attach(&app, window);
        about::attach(window);
        upload::attach(&app, window);
        server_settings::attach(&app, window);
        migration::attach(&app, window);
        sources::attach(&app, window);
        backup::attach(&app, window);
        limits::attach(&app, window);
        onboarding::attach(&app, window);
        folders::attach(&app, window);
        notices::attach(&app, window);
        app
    }

    pub fn window(&self) -> AppWindow {
        self.window.unwrap()
    }

    /// The server data of the session.
    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn api(&self) -> Option<Arc<ManaxApi>> {
        self.current.get()
    }

    /// The session signed in, to make calls from.
    pub fn session(self: &Rc<Self>) -> Option<Session> {
        self.api().map(|api| Session::new(self, api))
    }

    /// The role of the signed-in user; the one in the users once loaded, as it follows the changes.
    pub fn role(&self) -> UserRole {
        let user = self.user.borrow();
        let Some(user) = user.as_ref() else {
            return UserRole::User;
        };
        let users = self.store.users().unwrap_or_default();
        users
            .iter()
            .find(|other| other.id == user.id)
            .map_or(user.role, |other| other.role)
    }

    /// The age rating of the signed-in user, by id; the one in the users once loaded, as for the role.
    pub fn age_rating(&self) -> Option<i64> {
        let user = self.user.borrow();
        let user = user.as_ref()?;
        let users = self.store.users().unwrap_or_default();
        let current = users.iter().find(|other| other.id == user.id);
        Some(current.map_or(user.age_rating_id, |other| other.age_rating_id))
    }

    /// The name of the signed-in user; empty when there is none.
    pub fn username(&self) -> String {
        let user = self.user.borrow();
        user.as_ref().map(|user| user.username.clone()).unwrap_or_default()
    }

    /// Runs a future on the UI thread, so it can touch the state between its awaits.
    pub fn spawn(future: impl Future<Output = ()> + 'static) {
        slint::spawn_local(future).expect("the Slint event loop is not running");
    }

    /// The server refused the session signed in: back to the sign-in screen (see `Session::failed`).
    pub(crate) fn session_refused(self: &Rc<Self>) {
        if let Some(api) = self.end_session(SESSION_EXPIRED) {
            tracing::warn!("the server refused the session; back to sign-in");
            // The remembered session follows: it is forgotten by `remember_session`.
            api.sign_out();
        }
    }

    /// Back to the sign-in screen showing `reason`. Returns the session left, if there was one.
    fn end_session(self: &Rc<Self>, reason: &str) -> Option<Arc<ManaxApi>> {
        let api = self.current.take()?;
        self.clear_history();
        self.store.clear();
        self.filters.clear();
        notices::clear(self);
        migration::reset(self);
        sources::reset(self);
        upload::reset(self);
        auto_upload::tab::reset(self);
        backup::reset(self);
        self.limits.reset();
        onboarding::clear(self);
        let window = self.window();
        window.set_sidebar_access(Default::default());
        window.set_login_error(reason.into());
        window.set_password(Default::default());
        window.set_screen(Screen::Login);
        Some(api)
    }
}

/// Keys of `Texts` in `ui/texts.slint`.
const SESSION_EXPIRED: &str = "SessionExpired";

pub fn wire(app: &Rc<App>, window: &AppWindow) {
    window.on_login(bind!(app, |app| {
        login(&app, false);
    }));
    window.on_claim(bind!(app, |app| {
        login(&app, true);
    }));
    window.on_connect(bind!(app, |app| {
        connect(&app, "");
    }));
    window.on_sign_out(bind!(app, |app| {
        sign_out(&app, false);
    }));
    window.on_sign_out_everywhere(bind!(app, |app| {
        sign_out(&app, true);
    }));
}

/// Fills the sign-in screen with what was remembered, and resumes the remembered session.
pub fn start(app: &Rc<App>) {
    let values = app.local.login.get();
    if values.is_empty() {
        return;
    }
    let window = app.window();
    if !values.address.is_empty() {
        window.set_address(values.address.as_str().into());
    }
    window.set_username(values.username.as_str().into());
    window.set_remember(!values.refresh_token.is_empty());
    if values.refresh_token.is_empty() {
        if !values.address.is_empty() {
            connect(app, "");
        }
        return;
    }
    let api = match ManaxApi::new(&values.address) {
        Ok(api) => Arc::new(api),
        Err(error) => {
            window.set_login_error(error_key(&error).into());
            return;
        }
    };
    window.set_login_busy(true);
    let app = app.clone();
    App::spawn(async move {
        let token = values.refresh_token.clone();
        let result = background({
            let api = api.clone();
            async move { api.resume(&token).await }
        })
        .await;
        let window = app.window();
        window.set_login_busy(false);
        match result {
            Ok(user) => {
                tracing::info!(user = user.id, "session resumed");
                signed_in(&app, api, &values.address, user, true);
            }
            Err(error) => {
                if error.is_authentication_lost() {
                    // Resuming it on the next start would fail too.
                    login_store::forget_session(&app.local.login, Some(&values.refresh_token));
                    connect(&app, SESSION_EXPIRED);
                } else {
                    // Kept: the server may be back on the next start.
                    window.set_login_error(error_key(&error).into());
                }
            }
        }
    });
}

/// Ends the session on the server (this device, or every one), forgetting the remembered one.
fn sign_out(app: &Rc<App>, everywhere: bool) {
    let Some(api) = app.end_session("") else { return };
    tracing::info!(everywhere, "signing out");
    login_store::forget_session(&app.local.login, None);
    App::spawn(async move {
        // A failure is logged by `ManaxApi`; the tokens are forgotten anyway.
        let _ = background(async move {
            if everywhere {
                api.logout_everywhere().await
            } else {
                api.logout().await
            }
        })
        .await;
    });
}

/// Opens the session: remembers the address and username, and the session itself when `remember`.
fn signed_in(app: &Rc<App>, api: Arc<ManaxApi>, address: &str, user: UserDto, remember: bool) {
    let refresh_token = match api.refresh_token() {
        Some(token) if remember => token,
        _ => String::new(),
    };
    app.local.login.change(|values| {
        *values = LoginValues {
            address: address.to_owned(),
            username: user.username.clone(),
            refresh_token,
        }
    });
    if remember {
        remember_session(app, &api);
    }
    app.current.set(api.clone());
    *app.user.borrow_mut() = Some(user);
    let window = app.window();
    window.set_password(Default::default());
    window.set_password_confirmation(Default::default());
    window.set_claiming(false);
    window.set_server_connected(true);
    sidebar::load_permissions(app);
    store::listen(app, &api);
    app.store().subscribe(app, home_rating::changed);
    app.open_page(Page::Browse(BrowsePage::new(app)));
    onboarding::check(app);
}

/// Saves each refresh token the server hands out, which replaces the remembered one, and forgets the remembered
/// session once this one is over. Stops when the session is dropped.
fn remember_session(app: &App, api: &ManaxApi) {
    let login = app.local.login.clone();
    let mut changes = api.refresh_token_changes();
    let mut saved = changes.borrow_and_update().clone();
    App::spawn(async move {
        while changes.changed().await.is_ok() {
            let token = changes.borrow_and_update().clone();
            match token {
                Some(token) => {
                    login.change(|values| values.refresh_token.clone_from(&token));
                    saved = Some(token);
                }
                None => {
                    if let Some(saved) = &saved {
                        login_store::forget_session(&login, Some(saved));
                    }
                    return;
                }
            }
        }
    });
}

/// Asks the server at the typed address whether it can be claimed, then shows the form that fits, with `reason`.
fn connect(app: &Rc<App>, reason: &'static str) {
    let window = app.window();
    if window.get_login_busy() {
        return;
    }
    let api = match ManaxApi::new(&window.get_address()) {
        Ok(api) => api,
        Err(error) => {
            window.set_login_error(error_key(&error).into());
            return;
        }
    };
    window.set_login_busy(true);
    window.set_login_error(Default::default());

    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.can_claim().await }).await;
        let window = app.window();
        window.set_login_busy(false);
        match result {
            Ok(claimable) => {
                // A server that does not tell: signing in claims it anyway.
                window.set_claiming(claimable.unwrap_or(false));
                window.set_server_connected(true);
                window.set_login_error(reason.into());
            }
            Err(error) => window.set_login_error(error_key(&error).into()),
        }
    });
}

/// Signs in, or with `claim` makes the owner of a new server.
fn login(app: &Rc<App>, claim: bool) {
    let window = app.window();
    if window.get_login_busy() {
        return;
    }
    let api = match ManaxApi::new(&window.get_address()) {
        Ok(api) => Arc::new(api),
        Err(error) => {
            window.set_login_error(error_key(&error).into());
            return;
        }
    };
    let address = window.get_address().to_string();
    let username = window.get_username().to_string();
    let password = window.get_password().to_string();
    window.set_login_busy(true);
    window.set_login_error(Default::default());

    let app = app.clone();
    App::spawn(async move {
        let result = background({
            let api = api.clone();
            let username = username.clone();
            async move {
                if claim {
                    api.claim(&username, &password).await
                } else {
                    api.login(&username, &password).await
                }
            }
        })
        .await;
        let window = app.window();
        window.set_login_busy(false);
        match result {
            Ok(user) => {
                tracing::info!(user = user.id, "signed in");
                signed_in(&app, api, &address, user, window.get_remember());
            }
            Err(error) => {
                // Someone else claimed it since it was asked.
                if error.code() == Some(ErrorCode::ServerAlreadyClaimed) {
                    window.set_claiming(false);
                }
                window.set_login_error(error_key(&error).into());
            }
        }
    });
}

/// The key of `Texts` (`ui/texts.slint`) for an error: its `ErrorCode` name, or the kind of failure. The views
/// translate it, so it follows the language; an unknown key shows as an unexpected error.
pub fn error_key(error: &ApiError) -> String {
    error.key()
}
