//! The data of the server the client keeps, one cache per domain: series, the chapters of each
//! serie, the reads and volumes of each serie, the optional features, and the catalogs (libraries, tags, persons and
//! person roles). Each is loaded
//! lazily, once, and then follows the push channel's events; the pages subscribe and patch their own view models on
//! each [`Change`].
//!
//! Loads report back as changes too, so a page asks for what it needs (`ensure_*`) and builds itself when the change
//! comes, whether this page started the load or another one did.
//! Where each one stands is a [`Load`]. Every load that fails ends in a `…Failed` change and is tried again when asked
//! again.
//!
//! What was pushed while the channel was down is lost: on every `Connected` but the first of the session, everything
//! is forgotten and [`Change::Resync`] tells the pages to load again.

use std::cell::{RefCell, RefMut};
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::action::Action;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use slint::{Timer, TimerMode};
use tokio::sync::mpsc;

use crate::app::App;
use crate::runtime::{background, detach};
use crate::{notices, upload};

mod caches;
mod catalogs;
mod changes;
mod fetch;
mod issues;
mod loaded_form;
mod ordered;
#[cfg(test)]
mod real_server_tests;
mod resource;
mod series;

use caches::Caches;
pub use changes::{Change, Domain, Uploads};
use changes::{Effect, IssueKind, Notice};
use fetch::{Outcome, drive};
pub use loaded_form::LoadedForm;
pub use ordered::full_name;
use resource::Finish;
pub use resource::{Load, Stage};

/// Events waiting for the UI thread; the server drops a connection that reads too slowly.
const EVENT_QUEUE: usize = 1024;

type Subscriber = Box<dyn Fn(&Rc<App>, &Change) -> bool>;

/// The caches of the session and the pages following them. Lives on the UI thread, in `App`.
#[derive(Default)]
pub struct Store {
    caches: RefCell<Caches>,
    subscribers: RefCell<Vec<Subscriber>>,
    permissions: RefCell<Vec<Permission>>,
}

impl Store {
    /// Calls `on_change` with each change while `target` lives.
    pub fn subscribe<T: 'static>(&self, target: &Rc<T>, on_change: fn(&Rc<App>, &Rc<T>, &Change)) {
        let target = Rc::downgrade(target);
        self.subscribers.borrow_mut().push(Box::new(move |app, change| {
            let Some(target) = Weak::upgrade(&target) else {
                return false;
            };
            on_change(app, &target, change);
            true
        }));
    }

    /// Forgets the session's data, when it ends.
    pub fn clear(&self) {
        let generation = self.caches.borrow().generation + 1;
        *self.caches.borrow_mut() = Caches {
            generation,
            ..Caches::default()
        };
        self.subscribers.borrow_mut().clear();
        self.permissions.borrow_mut().clear();
    }

    /// `Permissions` follows.
    pub fn set_permissions(&self, app: &Rc<App>, permissions: &[Permission]) {
        *self.permissions.borrow_mut() = permissions.to_vec();
        self.dispatch(app, &[Change::Permissions]);
    }

    pub fn can(&self, permission: Permission) -> bool {
        self.permissions.borrow().contains(&permission)
    }

    pub fn permissions(&self) -> Vec<Permission> {
        self.permissions.borrow().clone()
    }

    /// Fetches on the runtime what `start` says is wanted and hands it to `finish`, again while it says so; then calls
    /// `done` with the key of the error, if any. Nothing is done with what was asked before the caches were forgotten.
    fn load<V, F>(
        &self,
        app: &Rc<App>,
        start: impl FnOnce(&mut Caches) -> bool,
        fetch: impl Fn(Arc<ManaxApi>) -> F + 'static,
        finish: impl Fn(&mut Caches, Result<V, ApiError>) -> Finish + 'static,
        done: impl FnOnce(&Rc<App>, Option<String>) + 'static,
    ) where
        V: Send + 'static,
        F: Future<Output = Result<V, ApiError>> + Send + 'static,
    {
        let Some(session) = app.session() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            if !start(&mut caches) {
                return;
            }
            caches.generation
        };
        let app = app.clone();
        App::spawn(async move {
            let outcome = drive(
                || background(fetch(session.api())),
                |result| {
                    let mut caches = app.store().caches.borrow_mut();
                    (caches.generation == generation).then(|| finish(&mut caches, result))
                },
            )
            .await;
            match outcome {
                Outcome::Done => done(&app, None),
                Outcome::Failed(error) => {
                    let key = session.failed(&error);
                    done(&app, Some(key));
                }
                Outcome::Dropped => {}
            }
        });
    }

    /// Off until the features are loaded.
    pub fn feature(&self, feature: FeatureType) -> bool {
        let caches = self.caches.borrow();
        caches
            .features
            .value()
            .is_some_and(|features| features.get(&feature) == Some(&true))
    }

    /// Whether the user holds the permission and its feature, if it has one, is on.
    pub fn allows(&self, permission: Permission) -> bool {
        self.can(permission) && permission.allowed(|feature| self.feature(feature))
    }

    /// Whether the user holds every permission of the action and its features are on.
    pub fn allows_action(&self, action: Action) -> bool {
        action.allowed(|permission| self.can(permission), |feature| self.feature(feature))
    }

    /// Loads the features unless they are loaded or loading, when the user may read them; `Features` or
    /// `FeaturesFailed` follows.
    pub fn ensure_features(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadFeatures) {
            return;
        }
        self.load(
            app,
            |c| c.features.start(false),
            |api| async move { api.features().await },
            |c, result| {
                let by_key = |features: Vec<Feature>| features.into_iter().map(|f| (f.key, f.value)).collect();
                c.features.finish(result.map(by_key))
            },
            |app, failure| {
                let change = failure.map_or(Change::Features, Change::FeaturesFailed);
                app.store().dispatch(app, &[change]);
            },
        );
    }

    fn apply(&self, app: &Rc<App>, event: Notification) {
        let kind = event.kind();
        let (changes, effects) = self.caches.borrow_mut().apply(event);
        if changes.contains(&Change::Resync) {
            tracing::info!("push channel back; reloading");
            crate::sidebar::reload_permissions(app);
        } else {
            tracing::debug!(?kind, "event");
        }
        for effect in effects {
            self.run(app, effect);
        }
        self.dispatch(app, &changes);
    }

    fn run(&self, app: &Rc<App>, effect: Effect) {
        match effect {
            Effect::ReloadProgress => self.load_progress(app, true),
            Effect::ReloadReads(serie_id) => self.reload_reads(app, serie_id),
            Effect::ReloadMyRanks => self.load_my_ranks(app, true),
            Effect::ReloadAgeRatings => self.reload_age_ratings(app),
            Effect::ReloadIssues(IssueKind::Chapter) => self.load_issues(
                app,
                true,
                |c| &mut c.automatic_chapter_issues,
                |api| async move { api.automatic_chapter_issues().await },
            ),
            Effect::ReloadIssues(IssueKind::Serie) => self.load_issues(
                app,
                true,
                |c| &mut c.automatic_serie_issues,
                |api| async move { api.automatic_serie_issues().await },
            ),
            Effect::FetchIssueChapters => self.fetch_issue_chapters(app),
            Effect::Notice(Notice::CatchUp) => notices::catch_up(app),
            Effect::Notice(Notice::DeletionProgressed(deletion)) => notices::deletion_progressed(app, &deletion),
            Effect::Notice(Notice::DeletionEnded { deletion, failed }) => {
                notices::deletion_ended(app, &deletion, failed);
            }
            Effect::Uploads(uploads) => upload::follow_uploads(app, uploads),
            Effect::Permissions(permissions) => crate::sidebar::permissions_changed(app, &permissions),
        }
    }

    /// The reader's report reached the server.
    pub fn history_reported(&self, app: &Rc<App>) {
        self.dispatch(app, &[Change::History]);
    }

    /// The user picked another maximum age rating for the home page.
    pub fn home_limit_chosen(&self, app: &Rc<App>) {
        self.dispatch(app, &[Change::HomeLimit]);
    }

    /// Hands the changes to the subscribers, dropping those whose page is gone. A subscriber may subscribe or load.
    fn dispatch(&self, app: &Rc<App>, changes: &[Change]) {
        if changes.is_empty() {
            return;
        }
        // The sidebar outlives the pages, so it is told directly rather than subscribed.
        if changes
            .iter()
            .any(|change| matches!(change, Change::Features | Change::Resync | Change::Permissions))
        {
            // The features open its entries, and the issues are counted beside theirs; each gates itself.
            self.ensure_features(app);
            self.ensure_issues(app);
            crate::sidebar::show(app);
        }
        if changes.contains(&Change::Issues) {
            crate::sidebar::show_issue_count(app);
        }
        if changes.contains(&Change::Features) && self.caches.borrow().catalogs_wanted {
            self.ensure_catalogs(app);
        }
        let mut subscribers = std::mem::take(&mut *self.subscribers.borrow_mut());
        subscribers.retain(|subscriber| changes.iter().all(|change| subscriber(app, change)));
        let mut current = self.subscribers.borrow_mut();
        let added = std::mem::take(&mut *current);
        *current = subscribers;
        current.extend(added);
    }
}

/// Fetches into a `Load` a page keeps for itself, when `start` says so and again while it is asked to; `done` follows.
pub fn load_own<P, T, F>(
    app: &Rc<App>,
    page: &Rc<P>,
    slot: fn(&P) -> RefMut<'_, Load<T>>,
    start: fn(&mut Load<T>) -> bool,
    fetch: impl Fn(Arc<ManaxApi>) -> F + 'static,
    done: impl FnOnce(&Rc<App>, &Rc<P>) + 'static,
) where
    P: 'static,
    T: Send + 'static,
    F: Future<Output = Result<T, ApiError>> + Send + 'static,
{
    let Some(session) = app.session() else { return };
    if !start(&mut slot(page)) {
        return;
    }
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        // Released before `failed`: a lost session closes the page.
        let outcome = drive(
            || background(fetch(session.api())),
            // The page of a session that ended is closed, and its answer dropped.
            |result| session.is_current().then(|| slot(&page).finish(result)),
        )
        .await;
        match outcome {
            Outcome::Done => {}
            Outcome::Failed(error) => {
                session.failed_quietly(&error);
            }
            Outcome::Dropped => return,
        }
        done(&app, &page);
    });
}

/// Runs `refresh`, which loads a page's own `Load` again, once the changes stop for `delay`. During a load it is not
/// waited for: that load may predate the change, and is followed by another.
pub fn refresh_later<P: 'static, T>(
    app: &Rc<App>,
    page: &Rc<P>,
    slot: fn(&P) -> RefMut<'_, Load<T>>,
    (timer, delay): (&Timer, Duration),
    refresh: fn(&Rc<App>, &Rc<P>),
) {
    if slot(page).overtake() {
        return;
    }
    let (app, page) = (Rc::downgrade(app), Rc::downgrade(page));
    timer.start(TimerMode::SingleShot, delay, move || {
        if let (Some(app), Some(page)) = (app.upgrade(), page.upgrade()) {
            refresh(&app, &page);
        }
    });
}

/// Starts the push channel of a new session; its events are applied on the UI thread until the session ends.
pub fn listen(app: &Rc<App>, api: &Arc<ManaxApi>) {
    let (sender, mut events) = mpsc::channel(EVENT_QUEUE);
    detach({
        let api = api.clone();
        async move { api.receive_notifications(sender).await }
    });
    let session = api.clone();
    let app = Rc::downgrade(app);
    App::spawn(async move {
        while let Some(event) = events.recv().await {
            let Some(app) = app.upgrade() else { return };
            if !app.current.is(&session) {
                return;
            }
            app.store().apply(&app, event);
        }
    });
}
