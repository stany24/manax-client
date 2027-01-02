//! The catalogs of the store: libraries, tags, persons and their roles, users, age ratings, ranks and the ranks given.

use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::age_rating::AgeRatingDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::library::LibraryDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonDto;
use manax_library::dto::person_role::PersonRoleDto;
use manax_library::dto::rank::{RankDto, UserRankCreateDto, UserRankDto};
use manax_library::dto::tag::TagDto;
use manax_library::dto::user::UserDto;
use reqwest::StatusCode;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::Store;
use super::caches::{Caches, Catalog};
use super::changes::{Change, Domain};
use super::ordered::{Entry, Ordered};
use super::resource::Stage;
use crate::app::App;
use crate::notices;

/// Entries of a catalog fetched at once, when the server only gives them one by one.
const FETCHES: usize = 8;

impl Store {
    /// The visible libraries, once loaded. This list, as the others here, comes in the order of [`super::ordered`].
    pub fn libraries(&self) -> Option<Vec<Rc<LibraryDto>>> {
        self.caches.borrow().libraries.values()
    }

    pub fn library(&self, id: i64) -> Option<Rc<LibraryDto>> {
        self.caches.borrow().libraries.get(id)
    }

    pub fn library_stage(&self) -> Stage<Vec<Rc<LibraryDto>>> {
        self.caches.borrow().libraries.list()
    }

    pub fn tag_stage(&self) -> Stage<Vec<Rc<TagDto>>> {
        self.caches.borrow().tags.list()
    }

    pub fn person_stage(&self) -> Stage<Vec<Rc<PersonDto>>> {
        self.caches.borrow().persons.list()
    }

    pub fn user_stage(&self) -> Stage<Vec<Rc<UserDto>>> {
        self.caches.borrow().users.list()
    }

    pub fn rank_stage(&self) -> Stage<Vec<Rc<RankDto>>> {
        self.caches.borrow().ranks.list()
    }

    /// The age ratings, lowest first.
    pub fn age_ratings(&self) -> Stage<Rc<[AgeRatingDto]>> {
        self.caches.borrow().age_ratings.stage().map(Rc::clone)
    }

    /// Loads the age ratings unless they are loaded or loading, when the user may read them; `AgeRatings` or
    /// `AgeRatingsFailed` follows.
    pub fn ensure_age_ratings(&self, app: &Rc<App>) {
        self.load_age_ratings(app, false);
    }

    /// Fetches the age ratings once more, if they are loaded or loading.
    pub fn reload_age_ratings(&self, app: &Rc<App>) {
        self.load_age_ratings(app, true);
    }

    pub(super) fn load_age_ratings(&self, app: &Rc<App>, reload: bool) {
        if !self.allows(Permission::ReadAgeRatings) {
            return;
        }
        self.load(
            app,
            move |c| c.age_ratings.start(reload),
            |api| async move { api.age_ratings().await },
            |c, result| {
                let sorted = |mut ratings: Vec<AgeRatingDto>| {
                    ratings.sort_by_key(|rating| (rating.value, rating.id));
                    Rc::from(ratings)
                };
                c.age_ratings.finish(result.map(sorted))
            },
            |app, failure| {
                let change = failure.map_or(Change::AgeRatings, Change::AgeRatingsFailed);
                app.store().dispatch(app, &[change]);
            },
        );
    }

    pub fn tags(&self) -> Option<Vec<Rc<TagDto>>> {
        self.caches.borrow().tags.values()
    }

    pub fn tag(&self, id: i64) -> Option<Rc<TagDto>> {
        self.caches.borrow().tags.get(id)
    }

    pub fn persons(&self) -> Option<Vec<Rc<PersonDto>>> {
        self.caches.borrow().persons.values()
    }

    pub fn person(&self, id: i64) -> Option<Rc<PersonDto>> {
        self.caches.borrow().persons.get(id)
    }

    pub fn person_roles(&self) -> Option<Vec<Rc<PersonRoleDto>>> {
        self.caches.borrow().person_roles.values()
    }

    pub fn person_role(&self, id: i64) -> Option<Rc<PersonRoleDto>> {
        self.caches.borrow().person_roles.get(id)
    }

    pub fn users(&self) -> Option<Vec<Rc<UserDto>>> {
        self.caches.borrow().users.values()
    }

    pub fn user(&self, id: i64) -> Option<Rc<UserDto>> {
        self.caches.borrow().users.get(id)
    }

    pub fn ranks(&self) -> Option<Vec<Rc<RankDto>>> {
        self.caches.borrow().ranks.values()
    }

    pub fn rank(&self, id: i64) -> Option<Rc<RankDto>> {
        self.caches.borrow().ranks.get(id)
    }

    /// The rank the user gave the serie, once the ranks they gave are loaded.
    pub fn my_rank(&self, serie_id: i64) -> Option<i64> {
        self.caches.borrow().my_ranks.value()?.get(&serie_id).copied()
    }

    /// The rank the user gave each serie, by serie.
    pub fn my_rank_stage(&self) -> Stage<HashMap<i64, i64>> {
        self.caches.borrow().my_ranks.stage().map(Clone::clone)
    }

    /// Loads the ranks the user gave unless they are loaded or loading, when they may read ranks; `MyRanks` or
    /// `MyRanksFailed` follows.
    pub fn ensure_my_ranks(&self, app: &Rc<App>) {
        self.load_my_ranks(app, false);
    }

    /// Loads the ranks the user gave again, as several changed at once: the server pushes no event for them.
    pub fn reload_my_ranks(&self, app: &Rc<App>) {
        self.load_my_ranks(app, true);
    }

    pub(super) fn load_my_ranks(&self, app: &Rc<App>, reload: bool) {
        if !self.allows(Permission::ReadRanks) {
            return;
        }
        self.load(
            app,
            move |c| c.my_ranks.start(reload),
            |api| async move { api.my_ranks().await },
            |c, result| {
                let by_serie = |items: Vec<UserRankDto>| items.into_iter().map(|r| (r.serie_id, r.rank_id)).collect();
                c.my_ranks.finish(result.map(by_serie))
            },
            |app, failure| {
                let change = failure.map_or(Change::MyRanks, Change::MyRanksFailed);
                app.store().dispatch(app, &[change]);
            },
        );
    }

    /// Tells the store the server took this rank (or none) for the serie.
    pub fn rank_given(&self, app: &Rc<App>, serie_id: i64, rank: Option<i64>) {
        let changed = {
            let mut caches = self.caches.borrow_mut();
            let before = caches.my_ranks.value().map(|given| given.get(&serie_id).copied());
            caches.set_rank(serie_id, rank);
            before.is_some_and(|before| before != rank)
        };
        if changed {
            self.dispatch(app, &[Change::MyRanks]);
        }
    }

    /// Gives the serie the rank, or none, at once, and asks the server; put back as it was, with a notice, when the
    /// server refuses.
    pub fn give_rank(&self, app: &Rc<App>, serie_id: i64, rank: Option<i64>) {
        let Some(session) = app.session() else { return };
        let (before, generation) = {
            let mut caches = self.caches.borrow_mut();
            let Some(before) = caches.give_rank(serie_id, rank) else {
                return;
            };
            (before, caches.generation)
        };
        self.dispatch(app, &[Change::MyRanks]);
        let app = app.clone();
        App::spawn(async move {
            let call = |api: Arc<ManaxApi>| async move {
                match rank {
                    Some(rank_id) => api.set_my_rank(&UserRankCreateDto { serie_id, rank_id }).await,
                    None => api.remove_my_rank(serie_id).await,
                }
            };
            let Some(Err(error)) = session.ask(call).await else {
                return;
            };
            let key = session.failed(&error);
            notices::show(&app, &key);
            let store = app.store();
            let restored = {
                let mut caches = store.caches.borrow_mut();
                caches.generation == generation && caches.restore_rank(serie_id, rank, before)
            };
            if restored {
                store.dispatch(&app, &[Change::MyRanks]);
            }
        });
    }

    /// Loads the ranks unless they are loaded or loading, when the user may read them and the feature is on.
    pub fn ensure_ranks(&self, app: &Rc<App>) {
        if !self.allows(Permission::ReadRanks) {
            return;
        }
        self.ensure_catalog(
            app,
            Domain::Ranks,
            |c| &mut c.ranks,
            |api| async move { api.ranks().await },
        );
    }

    /// Loads the users unless they are loaded or loading, when the user may read them; as `ensure_catalogs`.
    pub fn ensure_users(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadUsers) {
            return;
        }
        self.ensure_catalog(
            app,
            Domain::Users,
            |c| &mut c.users,
            |api| async move {
                let ids = api.user_ids().await?;
                fetch_each(ids, move |id| {
                    let api = api.clone();
                    async move { api.user(id).await }
                })
                .await
            },
        );
    }

    /// Loads the libraries unless they are loaded or loading; `Catalog` or `CatalogFailed` follows.
    pub fn ensure_libraries(&self, app: &Rc<App>) {
        self.ensure_catalog(
            app,
            Domain::Libraries,
            |c| &mut c.libraries,
            |api| async move {
                let ids = api.library_ids().await?;
                fetch_each(ids, move |id| {
                    let api = api.clone();
                    async move { api.library(id).await }
                })
                .await
            },
        );
    }

    /// Loads each catalog unless it is loaded or loading; `Catalog` or `CatalogFailed` follows.
    /// The persons and their roles only with the `Persons` feature: they follow the features when these are not loaded
    /// yet.
    pub fn ensure_catalogs(&self, app: &Rc<App>) {
        self.caches.borrow_mut().catalogs_wanted = true;
        self.ensure_features(app);
        self.ensure_libraries(app);
        self.ensure_catalog(
            app,
            Domain::Tags,
            |c| &mut c.tags,
            |api| async move {
                let ids = api.tag_ids().await?;
                fetch_each(ids, move |id| {
                    let api = api.clone();
                    async move { api.tag(id).await }
                })
                .await
            },
        );
        if !self.feature(FeatureType::Persons) {
            return;
        }
        self.ensure_catalog(
            app,
            Domain::Persons,
            |c| &mut c.persons,
            |api| async move { api.persons().await },
        );
        self.ensure_catalog(
            app,
            Domain::PersonRoles,
            |c| &mut c.person_roles,
            |api| async move { api.person_roles().await },
        );
    }

    pub(super) fn ensure_catalog<T, F>(
        &self,
        app: &Rc<App>,
        domain: Domain,
        catalog: fn(&mut Caches) -> &mut Catalog<T>,
        fetch: impl Fn(Arc<ManaxApi>) -> F + 'static,
    ) where
        T: Entry + Send + 'static,
        F: Future<Output = Result<Vec<T>, ApiError>> + Send + 'static,
    {
        self.load(
            app,
            move |c| catalog(c).start(false),
            fetch,
            move |c, result| catalog(c).finish(result.map(Ordered::from_iter)),
            move |app, failure| {
                let change = match failure {
                    None => Change::Catalog(domain),
                    Some(key) => Change::CatalogFailed(domain, key),
                };
                app.store().dispatch(app, &[change]);
            },
        );
    }
}

/// Fetches entries the server only gives one by one, a few at a time; the order is not kept. One deleted since its id
/// was listed is left out.
async fn fetch_each<T, F>(ids: Vec<i64>, fetch: impl Fn(i64) -> F) -> Result<Vec<T>, ApiError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, ApiError>> + Send + 'static,
{
    let permits = Arc::new(Semaphore::new(FETCHES));
    let mut tasks = JoinSet::new();
    for id in ids {
        let fetch = fetch(id);
        let permits = permits.clone();
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await;
            fetch.await
        });
    }
    let mut items = Vec::with_capacity(tasks.len());
    while let Some(item) = tasks.join_next().await {
        match item.expect("fetch task panicked") {
            Ok(item) => items.push(item),
            Err(error) if error.status() == Some(StatusCode::NOT_FOUND) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(items)
}
