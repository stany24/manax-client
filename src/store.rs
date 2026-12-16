//! The data of the server the client keeps, one cache per domain: series, the chapters of each
//! serie, the reads and volumes of each serie, the optional features, and the catalogs (libraries, tags, persons and
//! person roles). Each is loaded
//! lazily, once, and then follows the push channel's events; the pages subscribe and patch their own view models on
//! each [`Change`].
//!
//! Loads report back as changes too, so a page asks for what it needs (`ensure_*`) and builds itself when the change
//! comes, whether this page started the load or another one did.
//!
//! What was pushed while the channel was down is lost: on every `Connected` but the first of the session, everything
//! is forgotten and [`Change::Resync`] tells the pages to load again.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::issue::{
    IssueChapterAutomaticDto, IssueChapterReportedDto, IssueReportedTypeDto, IssueSerieAutomaticDto,
    IssueSerieReportedDto,
};
use manax_library::dto::library::LibraryDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonDto;
use manax_library::dto::person_role::PersonRoleDto;
use manax_library::dto::rank::RankDto;
use manax_library::dto::read::{ReadDto, SerieProgressDto};
use manax_library::dto::serie::SerieDto;
use manax_library::dto::tag::TagDto;
use manax_library::dto::user::UserDto;
use manax_library::dto::volume::VolumeDto;
use manax_library::notification::Notification;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

use crate::app::App;
use crate::notices;
use crate::runtime::{background, detach};
use crate::upload;

/// Events waiting for the UI thread; the server drops a connection that reads too slowly.
const EVENT_QUEUE: usize = 1024;
/// Entries of a catalog fetched at once, when the server only gives them one by one.
const FETCHES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    Libraries,
    Tags,
    Persons,
    PersonRoles,
    Users,
    Ranks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The channel came back: everything was forgotten, load again what is shown.
    Resync,
    /// The series are in [`Store::series`].
    SeriesLoaded,
    /// The key of the error.
    SeriesFailed(String),
    /// Created or updated.
    Serie(i64),
    SerieRemoved(i64),
    Poster(i64),
    Banner(i64),
    PersonPoster(i64),
    /// The volumes of this serie are loaded or changed.
    Volumes(i64),
    /// The features are loaded or changed.
    Features,
    /// The chapters of this serie are loaded or changed.
    Chapters(i64),
    /// The serie and the key of the error.
    ChaptersFailed(i64, String),
    /// The reads of this serie are loaded, or could not be.
    ReadsLoaded(i64),
    /// The read of this chapter is created or deleted.
    Read(i64),
    /// A chapter of a serie whose chapters are not loaded is gone.
    UnknownChapterRemoved,
    /// The catalog is loaded or changed.
    Catalog(Domain),
    /// The catalog and the key of the error.
    CatalogFailed(Domain, String),
    /// An age rating was created, changed or deleted.
    AgeRatings,
    /// A save point was deleted.
    SavePoints,
    /// What the user may do changed.
    Permissions,
    /// The issues, their problems or the chapters they are about are loaded or changed.
    Issues,
    /// The key of the error.
    IssuesFailed(String),
    /// How far the user is in each serie is loaded or changed.
    Progress,
}

/// A list of issues or problems of the server: loaded as a whole, then patched.
pub struct IssueList<T> {
    items: Option<Vec<T>>,
    loading: bool,
    /// Told to reload while loading: the load in flight may predate the change.
    stale: bool,
}

impl<T> Default for IssueList<T> {
    fn default() -> Self {
        Self {
            items: None,
            loading: false,
            stale: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Load {
    /// Unless loaded or loading.
    Ensure,
    /// Again, if it was loaded: what the server holds changed.
    Reload,
}

/// A whole list of the server, kept by id.
pub struct Catalog<T> {
    items: Option<HashMap<i64, Rc<T>>>,
    loading: bool,
}

impl<T> Default for Catalog<T> {
    fn default() -> Self {
        Self {
            items: None,
            loading: false,
        }
    }
}

impl<T> Catalog<T> {
    fn upsert(&mut self, id: i64, item: T) {
        if let Some(items) = &mut self.items {
            items.insert(id, Rc::new(item));
        }
    }

    fn remove(&mut self, id: i64) {
        if let Some(items) = &mut self.items {
            items.remove(&id);
        }
    }

    fn values(&self) -> Option<Vec<Rc<T>>> {
        self.items.as_ref().map(|items| items.values().cloned().collect())
    }
}

#[derive(Default)]
enum Series {
    #[default]
    NotLoaded,
    Loading,
    Loaded(HashMap<i64, Rc<SerieDto>>),
}

/// The caches, without the loading and the subscribers, so the events can be tested alone.
#[derive(Default)]
pub struct Caches {
    series: Series,
    /// By serie, by number.
    chapters: HashMap<i64, Rc<[ChapterDto]>>,
    chapters_loading: HashSet<i64>,
    /// The serie of each chapter in `chapters`.
    chapter_series: HashMap<i64, i64>,
    /// By serie, by first chapter.
    volumes: HashMap<i64, Rc<[VolumeDto]>>,
    volumes_loading: HashSet<i64>,
    /// None until loaded.
    features: Option<HashMap<FeatureType, bool>>,
    features_loading: bool,
    libraries: Catalog<LibraryDto>,
    tags: Catalog<TagDto>,
    persons: Catalog<PersonDto>,
    person_roles: Catalog<PersonRoleDto>,
    users: Catalog<UserDto>,
    ranks: Catalog<RankDto>,
    automatic_chapter_issues: IssueList<IssueChapterAutomaticDto>,
    automatic_serie_issues: IssueList<IssueSerieAutomaticDto>,
    reported_chapter_issues: IssueList<IssueChapterReportedDto>,
    reported_serie_issues: IssueList<IssueSerieReportedDto>,
    chapter_problems: IssueList<IssueReportedTypeDto>,
    serie_problems: IssueList<IssueReportedTypeDto>,
    /// The chapters the chapter issues are about, whatever their serie.
    issue_chapters: HashMap<i64, Rc<ChapterDto>>,
    issue_chapters_loading: HashSet<i64>,
    /// By chapter.
    reads: HashMap<i64, ReadDto>,
    /// Series whose reads are loaded or loading.
    reads_loaded: HashSet<i64>,
    /// Series whose reads arrived or failed to.
    reads_settled: HashSet<i64>,
    /// By serie, the series the user started; None until loaded.
    progress: Option<Rc<HashMap<i64, SerieProgressDto>>>,
    progress_loading: bool,
    /// Told to reload while loading: the load in flight may predate the change.
    progress_stale: bool,
    /// Moves when everything is forgotten, so loads started before are dropped.
    generation: u64,
    /// The first `Connected` of a session follows the first loads: nothing was missed yet.
    connected_before: bool,
    /// A page asked for the catalogs: the persons and their roles load once the `Persons` feature is known to be on.
    catalogs_wanted: bool,
}

impl Caches {
    /// Applies an event; returns what changed. One method per family of events.
    pub fn apply(&mut self, event: Notification) -> Vec<Change> {
        match event {
            Notification::Connected => self.connected(),
            Notification::SerieCreated(serie) | Notification::SerieUpdated(serie) => self.serie_changed(*serie),
            Notification::SerieDeleted(id) => self.serie_deleted(id),
            Notification::PosterUpdated(id) => vec![Change::Poster(id)],
            Notification::BannerUpdated(id) => vec![Change::Banner(id)],
            Notification::VolumeCreated(volume) | Notification::VolumeUpdated(volume) => self.volume_changed(volume),
            Notification::VolumeDeleted(id) => self.volume_deleted(id),
            Notification::FeatureModified(feature) => self.feature_modified(feature),
            Notification::ChapterAdded(chapter) | Notification::ChapterUpdated(chapter) => {
                self.chapter_changed(chapter)
            }
            Notification::ChapterRemoved(id) => self.chapter_removed(id),
            Notification::ReadCreated(read) => {
                let chapter_id = read.chapter_id;
                self.reads.insert(chapter_id, read);
                vec![Change::Read(chapter_id)]
            }
            Notification::ReadDeleted(chapter_id) => {
                self.reads.remove(&chapter_id);
                vec![Change::Read(chapter_id)]
            }
            Notification::AgeRatingCreated(_)
            | Notification::AgeRatingUpdated(_)
            | Notification::AgeRatingDeleted(_) => vec![Change::AgeRatings],
            Notification::SavePointDeleted(_) => vec![Change::SavePoints],
            Notification::LibraryCreated(_)
            | Notification::LibraryUpdated(_)
            | Notification::LibraryDeleted(_)
            | Notification::TagCreated(_)
            | Notification::TagUpdated(_)
            | Notification::TagDeleted(_)
            | Notification::PersonCreated(_)
            | Notification::PersonUpdated(_)
            | Notification::PersonDeleted(_)
            | Notification::PersonRoleCreated(_)
            | Notification::PersonRoleUpdated(_)
            | Notification::PersonRoleDeleted(_)
            | Notification::UserCreated(_)
            | Notification::UserUpdated(_)
            | Notification::UserDeleted(_)
            | Notification::RankCreated(_)
            | Notification::RankUpdated(_)
            | Notification::RankDeleted(_) => self.catalog_changed(event),
            Notification::ReportedChapterIssueCreated(_)
            | Notification::ReportedChapterIssueDeleted(_)
            | Notification::ReportedSerieIssueCreated(_)
            | Notification::ReportedSerieIssueDeleted(_) => self.reported_issue_changed(event),
            Notification::PersonPosterUpdated(id) => vec![Change::PersonPoster(id)],
            // Nothing cached: `Store::apply` handles these.
            Notification::PermissionModified(_)
            | Notification::AutomaticChapterIssuesChanged(_)
            | Notification::AutomaticSerieIssuesChanged(_)
            | Notification::SavePointDeletionProgress(_)
            | Notification::SavePointDeletionFailed(_) => Vec::new(),
        }
    }

    /// The first `Connected` of a session follows the first loads; each later one forgets everything.
    fn connected(&mut self) -> Vec<Change> {
        if !std::mem::replace(&mut self.connected_before, true) {
            return Vec::new();
        }
        *self = Caches {
            generation: self.generation + 1,
            connected_before: true,
            ..Caches::default()
        };
        vec![Change::Resync]
    }

    fn serie_changed(&mut self, serie: SerieDto) -> Vec<Change> {
        let id = serie.id;
        // An unknown serie may have just become visible (its age rating was lowered): it is added too.
        if let Series::Loaded(series) = &mut self.series {
            series.insert(id, Rc::from(serie));
        }
        vec![Change::Serie(id)]
    }

    fn serie_deleted(&mut self, id: i64) -> Vec<Change> {
        if let Series::Loaded(series) = &mut self.series {
            series.remove(&id);
        }
        if let Some(chapters) = self.chapters.remove(&id) {
            for chapter in chapters.iter() {
                self.chapter_series.remove(&chapter.id);
                self.reads.remove(&chapter.id);
            }
        }
        self.reads_loaded.remove(&id);
        self.reads_settled.remove(&id);
        self.volumes.remove(&id);
        vec![Change::SerieRemoved(id)]
    }

    fn volume_changed(&mut self, volume: VolumeDto) -> Vec<Change> {
        let serie_id = volume.serie_id;
        // Not loaded: it comes with the load.
        let Some(volumes) = self.volumes.get(&serie_id) else {
            return Vec::new();
        };
        let mut volumes: Vec<VolumeDto> = volumes.iter().filter(|v| v.id != volume.id).cloned().collect();
        volumes.push(volume);
        self.volumes_loaded(serie_id, volumes);
        vec![Change::Volumes(serie_id)]
    }

    fn volume_deleted(&mut self, id: i64) -> Vec<Change> {
        let Some((&serie_id, volumes)) = self.volumes.iter().find(|(_, v)| v.iter().any(|v| v.id == id)) else {
            return Vec::new();
        };
        let volumes = volumes.iter().filter(|v| v.id != id).cloned().collect();
        self.volumes_loaded(serie_id, volumes);
        vec![Change::Volumes(serie_id)]
    }

    fn feature_modified(&mut self, feature: Feature) -> Vec<Change> {
        if let Some(features) = &mut self.features {
            features.insert(feature.key, feature.value);
        }
        match (feature.key, feature.value) {
            // The series come with their credits or without: everything is loaded again, the features kept.
            (FeatureType::Persons, _) => {
                *self = Caches {
                    generation: self.generation + 1,
                    connected_before: self.connected_before,
                    features: self.features.take(),
                    ..Caches::default()
                };
                vec![Change::Features, Change::Resync]
            }
            (FeatureType::Volumes, false) => {
                self.volumes_loading.clear();
                let mut changes = vec![Change::Features];
                changes.extend(self.volumes.drain().map(|(serie_id, _)| Change::Volumes(serie_id)));
                changes
            }
            (FeatureType::AutomaticIssues, false) => {
                self.automatic_chapter_issues.items = None;
                self.automatic_serie_issues.items = None;
                vec![Change::Features, Change::Issues]
            }
            (FeatureType::ReportedIssues, false) => {
                self.reported_chapter_issues.items = None;
                self.reported_serie_issues.items = None;
                self.chapter_problems.items = None;
                self.serie_problems.items = None;
                vec![Change::Features, Change::Issues]
            }
            _ => vec![Change::Features],
        }
    }

    fn chapter_changed(&mut self, chapter: ChapterDto) -> Vec<Change> {
        let serie_id = chapter.serie_id;
        if let Some(known) = self.issue_chapters.get_mut(&chapter.id) {
            *known = Rc::new(chapter.clone());
        }
        let Some(chapters) = self.chapters.get(&serie_id) else {
            // Not loaded: it comes with the load.
            return vec![Change::Chapters(serie_id)];
        };
        let mut chapters: Vec<ChapterDto> = chapters.iter().filter(|c| c.id != chapter.id).cloned().collect();
        self.chapter_series.insert(chapter.id, serie_id);
        chapters.push(chapter);
        chapters.sort_by_key(|chapter| chapter.number);
        self.chapters.insert(serie_id, chapters.into());
        vec![Change::Chapters(serie_id)]
    }

    fn chapter_removed(&mut self, id: i64) -> Vec<Change> {
        self.reads.remove(&id);
        self.issue_chapters.remove(&id);
        let Some(serie_id) = self.chapter_series.remove(&id) else {
            return vec![Change::UnknownChapterRemoved];
        };
        if let Some(chapters) = self.chapters.get(&serie_id) {
            let chapters: Vec<ChapterDto> = chapters.iter().filter(|c| c.id != id).cloned().collect();
            self.chapters.insert(serie_id, chapters.into());
        }
        vec![Change::Chapters(serie_id)]
    }

    /// A catalog event: created or updated entries replace the cached one, deleted ones go.
    fn catalog_changed(&mut self, event: Notification) -> Vec<Change> {
        let domain = match event {
            Notification::LibraryCreated(library) | Notification::LibraryUpdated(library) => {
                self.libraries.upsert(library.id, library);
                Domain::Libraries
            }
            Notification::LibraryDeleted(id) => {
                self.libraries.remove(id);
                Domain::Libraries
            }
            Notification::TagCreated(tag) | Notification::TagUpdated(tag) => {
                self.tags.upsert(tag.id, tag);
                Domain::Tags
            }
            Notification::TagDeleted(id) => {
                self.tags.remove(id);
                Domain::Tags
            }
            Notification::PersonCreated(person) | Notification::PersonUpdated(person) => {
                self.persons.upsert(person.id, person);
                Domain::Persons
            }
            Notification::PersonDeleted(id) => {
                self.persons.remove(id);
                Domain::Persons
            }
            Notification::PersonRoleCreated(role) | Notification::PersonRoleUpdated(role) => {
                self.person_roles.upsert(role.id, role);
                Domain::PersonRoles
            }
            Notification::PersonRoleDeleted(id) => {
                self.person_roles.remove(id);
                Domain::PersonRoles
            }
            Notification::UserCreated(user) | Notification::UserUpdated(user) => {
                self.users.upsert(user.id, user);
                Domain::Users
            }
            Notification::UserDeleted(id) => {
                self.users.remove(id);
                Domain::Users
            }
            Notification::RankCreated(rank) | Notification::RankUpdated(rank) => {
                self.ranks.upsert(rank.id, rank);
                Domain::Ranks
            }
            Notification::RankDeleted(id) => {
                self.ranks.remove(id);
                Domain::Ranks
            }
            _ => return Vec::new(),
        };
        vec![Change::Catalog(domain)]
    }

    /// A reported issue created replaces the known one of its id; deleted ones go. Not loaded: it comes with the load.
    fn reported_issue_changed(&mut self, event: Notification) -> Vec<Change> {
        match event {
            Notification::ReportedChapterIssueCreated(issue) => {
                if let Some(items) = &mut self.reported_chapter_issues.items {
                    items.retain(|known| known.id != issue.id);
                    items.push(issue);
                }
            }
            Notification::ReportedChapterIssueDeleted(id) => {
                if let Some(items) = &mut self.reported_chapter_issues.items {
                    items.retain(|known| known.id != id);
                }
            }
            Notification::ReportedSerieIssueCreated(issue) => {
                if let Some(items) = &mut self.reported_serie_issues.items {
                    items.retain(|known| known.id != issue.id);
                    items.push(issue);
                }
            }
            Notification::ReportedSerieIssueDeleted(id) => {
                if let Some(items) = &mut self.reported_serie_issues.items {
                    items.retain(|known| known.id != id);
                }
            }
            _ => return Vec::new(),
        }
        vec![Change::Issues]
    }

    fn series_loaded(&mut self, series: Vec<SerieDto>) {
        self.series = Series::Loaded(series.into_iter().map(|serie| (serie.id, Rc::new(serie))).collect());
    }

    fn chapters_loaded(&mut self, serie_id: i64, mut chapters: Vec<ChapterDto>) {
        self.chapters_loading.remove(&serie_id);
        chapters.sort_by_key(|chapter| chapter.number);
        for chapter in &chapters {
            self.chapter_series.insert(chapter.id, serie_id);
        }
        self.chapters.insert(serie_id, chapters.into());
    }

    fn volumes_loaded(&mut self, serie_id: i64, mut volumes: Vec<VolumeDto>) {
        self.volumes_loading.remove(&serie_id);
        volumes.sort_by_key(|volume| volume.start_index);
        self.volumes.insert(serie_id, volumes.into());
    }

    fn features_loaded(&mut self, features: Vec<Feature>) {
        self.features_loading = false;
        self.features = Some(
            features
                .into_iter()
                .map(|feature| (feature.key, feature.value))
                .collect(),
        );
    }

    fn reads_loaded(&mut self, reads: Vec<ReadDto>) {
        // A read pushed meanwhile is as new as the loaded one, or newer.
        for read in reads {
            self.reads.entry(read.chapter_id).or_insert(read);
        }
    }
}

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

    /// The visible libraries, once loaded.
    pub fn libraries(&self) -> Option<Vec<Rc<LibraryDto>>> {
        self.caches.borrow().libraries.values()
    }

    pub fn tags(&self) -> Option<Vec<Rc<TagDto>>> {
        self.caches.borrow().tags.values()
    }

    pub fn persons(&self) -> Option<Vec<Rc<PersonDto>>> {
        self.caches.borrow().persons.values()
    }

    pub fn person_roles(&self) -> Option<Vec<Rc<PersonRoleDto>>> {
        self.caches.borrow().person_roles.values()
    }

    pub fn users(&self) -> Option<Vec<Rc<UserDto>>> {
        self.caches.borrow().users.values()
    }

    pub fn ranks(&self) -> Option<Vec<Rc<RankDto>>> {
        self.caches.borrow().ranks.values()
    }

    /// Loads the ranks unless they are loaded or loading, when the user may read them and the feature is on.
    pub fn ensure_ranks(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadRanks) {
            return;
        }
        self.ensure_catalog(
            app,
            Domain::Ranks,
            |c| &mut c.ranks,
            |rank| rank.id,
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
            |user| user.id,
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
            |library| library.id,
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
            |tag| tag.id,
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
            |person| person.id,
            |api| async move { api.persons().await },
        );
        self.ensure_catalog(
            app,
            Domain::PersonRoles,
            |c| &mut c.person_roles,
            |role| role.id,
            |api| async move { api.person_roles().await },
        );
    }

    fn ensure_catalog<T, F>(
        &self,
        app: &Rc<App>,
        domain: Domain,
        catalog: fn(&mut Caches) -> &mut Catalog<T>,
        id: fn(&T) -> i64,
        load: impl FnOnce(Arc<ManaxApi>) -> F,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<Vec<T>, ApiError>> + Send + 'static,
    {
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            let generation = caches.generation;
            let catalog = catalog(&mut caches);
            if catalog.items.is_some() || std::mem::replace(&mut catalog.loading, true) {
                return;
            }
            generation
        };
        let load = load(api);
        let app = app.clone();
        App::spawn(async move {
            let result = background(load).await;
            let store = app.store();
            if store.caches.borrow().generation != generation {
                return;
            }
            let change = {
                let mut caches = store.caches.borrow_mut();
                let catalog = catalog(&mut caches);
                catalog.loading = false;
                match result {
                    Ok(items) => {
                        catalog.items = Some(items.into_iter().map(|item| (id(&item), Rc::new(item))).collect());
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            };
            let change = match change {
                Ok(()) => Change::Catalog(domain),
                Err(error) => Change::CatalogFailed(domain, app.failed(&error)),
            };
            store.dispatch(&app, &[change]);
        });
    }

    pub fn automatic_chapter_issues(&self) -> Option<Vec<IssueChapterAutomaticDto>> {
        self.caches.borrow().automatic_chapter_issues.items.clone()
    }

    pub fn automatic_serie_issues(&self) -> Option<Vec<IssueSerieAutomaticDto>> {
        self.caches.borrow().automatic_serie_issues.items.clone()
    }

    pub fn reported_chapter_issues(&self) -> Option<Vec<IssueChapterReportedDto>> {
        self.caches.borrow().reported_chapter_issues.items.clone()
    }

    pub fn reported_serie_issues(&self) -> Option<Vec<IssueSerieReportedDto>> {
        self.caches.borrow().reported_serie_issues.items.clone()
    }

    /// The problems a chapter can be reported for, by id, once loaded.
    pub fn chapter_problems(&self) -> Option<Vec<IssueReportedTypeDto>> {
        self.caches.borrow().chapter_problems.items.clone()
    }

    /// The problems a serie can be reported for, by id, once loaded.
    pub fn serie_problems(&self) -> Option<Vec<IssueReportedTypeDto>> {
        self.caches.borrow().serie_problems.items.clone()
    }

    /// The issues of the loaded lists.
    pub fn issue_count(&self) -> usize {
        let caches = self.caches.borrow();
        caches.automatic_chapter_issues.items.as_ref().map_or(0, Vec::len)
            + caches.automatic_serie_issues.items.as_ref().map_or(0, Vec::len)
            + caches.reported_chapter_issues.items.as_ref().map_or(0, Vec::len)
            + caches.reported_serie_issues.items.as_ref().map_or(0, Vec::len)
    }

    /// A chapter some chapter issue is about, once fetched.
    pub fn issue_chapter(&self, id: i64) -> Option<Rc<ChapterDto>> {
        self.caches.borrow().issue_chapters.get(&id).cloned()
    }

    /// Loads the issues the user may read, as the features allow, and the chapters they are about; `Issues` or
    /// `IssuesFailed` follows each. The features must be loaded first.
    pub fn ensure_issues(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadAllIssues) {
            return;
        }
        if self.feature(FeatureType::AutomaticIssues) {
            self.load_issues(
                app,
                Load::Ensure,
                |c| &mut c.automatic_chapter_issues,
                |api| async move { api.automatic_chapter_issues().await },
            );
            self.load_issues(
                app,
                Load::Ensure,
                |c| &mut c.automatic_serie_issues,
                |api| async move { api.automatic_serie_issues().await },
            );
        }
        if self.feature(FeatureType::ReportedIssues) {
            self.load_issues(
                app,
                Load::Ensure,
                |c| &mut c.reported_chapter_issues,
                |api| async move { api.reported_chapter_issues().await },
            );
            self.load_issues(
                app,
                Load::Ensure,
                |c| &mut c.reported_serie_issues,
                |api| async move { api.reported_serie_issues().await },
            );
            self.ensure_problems(app);
        }
    }

    /// Loads the problems a chapter or a serie can be reported for, when the user may read them and the feature is
    /// on; `Issues` follows each.
    pub fn ensure_problems(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadAllIssues) || !self.feature(FeatureType::ReportedIssues) {
            return;
        }
        self.load_issues(
            app,
            Load::Ensure,
            |c| &mut c.chapter_problems,
            |api| async move { api.reported_chapter_issue_types().await },
        );
        self.load_issues(
            app,
            Load::Ensure,
            |c| &mut c.serie_problems,
            |api| async move { api.reported_serie_issue_types().await },
        );
    }

    fn load_issues<T, F>(
        &self,
        app: &Rc<App>,
        mode: Load,
        list: fn(&mut Caches) -> &mut IssueList<T>,
        load: impl Fn(Arc<ManaxApi>) -> F + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<Vec<T>, ApiError>> + Send + 'static,
    {
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            let generation = caches.generation;
            let list = list(&mut caches);
            if list.loading {
                list.stale |= mode == Load::Reload;
                return;
            }
            if (list.items.is_some()) == (mode == Load::Ensure) {
                return;
            }
            list.loading = true;
            generation
        };
        let app = app.clone();
        App::spawn(async move {
            loop {
                let result = background(load(api.clone())).await;
                let store = app.store();
                if store.caches.borrow().generation != generation {
                    return;
                }
                let change = {
                    let mut caches = store.caches.borrow_mut();
                    let list = list(&mut caches);
                    match result {
                        Ok(items) => {
                            list.items = Some(items);
                            if std::mem::take(&mut list.stale) {
                                continue;
                            }
                            list.loading = false;
                            Change::Issues
                        }
                        Err(error) => {
                            list.loading = false;
                            list.stale = false;
                            drop(caches);
                            Change::IssuesFailed(app.failed(&error))
                        }
                    }
                };
                store.dispatch(&app, &[change]);
                store.fetch_issue_chapters(&app);
                return;
            }
        });
    }

    /// Fetches the chapters the chapter issues are about that are not known yet; `Issues` follows.
    fn fetch_issue_chapters(&self, app: &Rc<App>) {
        let Some(api) = app.api() else { return };
        let (generation, ids) = {
            let mut caches = self.caches.borrow_mut();
            let caches = &mut *caches;
            let automatic = caches
                .automatic_chapter_issues
                .items
                .iter()
                .flatten()
                .map(|i| i.chapter_id);
            let reported = caches
                .reported_chapter_issues
                .items
                .iter()
                .flatten()
                .map(|i| i.chapter_id);
            let ids: Vec<i64> = automatic
                .chain(reported)
                .filter(|id| !caches.issue_chapters.contains_key(id) && caches.issue_chapters_loading.insert(*id))
                .collect();
            (caches.generation, ids)
        };
        if ids.is_empty() {
            return;
        }
        let app = app.clone();
        App::spawn(async move {
            let asked = ids.clone();
            let result = background(async move { api.chapters(&ids).await }).await;
            let store = app.store();
            if store.caches.borrow().generation != generation {
                return;
            }
            let change = {
                let mut caches = store.caches.borrow_mut();
                for id in &asked {
                    caches.issue_chapters_loading.remove(id);
                }
                match result {
                    Ok(chapters) => {
                        for chapter in chapters {
                            caches.issue_chapters.insert(chapter.id, Rc::new(chapter));
                        }
                        Change::Issues
                    }
                    Err(error) => {
                        drop(caches);
                        Change::IssuesFailed(app.failed(&error))
                    }
                }
            };
            store.dispatch(&app, &[change]);
        });
    }

    /// The visible series, once loaded.
    pub fn series(&self) -> Option<Vec<Rc<SerieDto>>> {
        match &self.caches.borrow().series {
            Series::Loaded(series) => Some(series.values().cloned().collect()),
            _ => None,
        }
    }

    pub fn serie(&self, id: i64) -> Option<Rc<SerieDto>> {
        match &self.caches.borrow().series {
            Series::Loaded(series) => series.get(&id).cloned(),
            _ => None,
        }
    }

    /// The chapters of a serie by number, once loaded.
    pub fn chapters(&self, serie_id: i64) -> Option<Rc<[ChapterDto]>> {
        self.caches.borrow().chapters.get(&serie_id).cloned()
    }

    pub fn read(&self, chapter_id: i64) -> Option<ReadDto> {
        self.caches.borrow().reads.get(&chapter_id).cloned()
    }

    /// Whether `read` can be trusted for the chapters of a serie: its reads arrived, failed to, or may not be seen.
    pub fn reads_settled(&self, serie_id: i64) -> bool {
        !self.can(Permission::ReadChapterRead) || self.caches.borrow().reads_settled.contains(&serie_id)
    }

    /// The volumes of a serie by first chapter, once loaded.
    pub fn volumes(&self, serie_id: i64) -> Option<Rc<[VolumeDto]>> {
        self.caches.borrow().volumes.get(&serie_id).cloned()
    }

    pub fn features_loaded(&self) -> bool {
        self.caches.borrow().features.is_some()
    }

    /// Off until the features are loaded.
    pub fn feature(&self, feature: FeatureType) -> bool {
        let caches = self.caches.borrow();
        caches
            .features
            .as_ref()
            .is_some_and(|features| features.get(&feature) == Some(&true))
    }

    /// Loads the volumes of a serie unless they are loaded or loading, when the user may read them; `Volumes` follows.
    /// A failure is logged; asking again tries again.
    pub fn ensure_volumes(&self, app: &Rc<App>, serie_id: i64) {
        if !self.can(Permission::ReadVolumes) || !self.feature(FeatureType::Volumes) {
            return;
        }
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            if caches.volumes.contains_key(&serie_id) || !caches.volumes_loading.insert(serie_id) {
                return;
            }
            caches.generation
        };
        let app = app.clone();
        App::spawn(async move {
            let result = background(async move { api.serie_volumes(serie_id).await }).await;
            let store = app.store();
            if store.caches.borrow().generation != generation {
                return;
            }
            match result {
                Ok(volumes) => {
                    store.caches.borrow_mut().volumes_loaded(serie_id, volumes);
                    store.dispatch(&app, &[Change::Volumes(serie_id)]);
                }
                Err(error) => {
                    store.caches.borrow_mut().volumes_loading.remove(&serie_id);
                    app.failed(&error);
                }
            }
        });
    }

    /// Loads the features unless they are loaded or loading, when the user may read them; `Features` follows.
    pub fn ensure_features(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadFeatures) {
            return;
        }
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            if caches.features.is_some() || std::mem::replace(&mut caches.features_loading, true) {
                return;
            }
            caches.generation
        };
        let app = app.clone();
        App::spawn(async move {
            let result = background(async move { api.features().await }).await;
            let store = app.store();
            if store.caches.borrow().generation != generation {
                return;
            }
            match result {
                Ok(features) => {
                    store.caches.borrow_mut().features_loaded(features);
                    store.dispatch(&app, &[Change::Features]);
                }
                Err(error) => {
                    store.caches.borrow_mut().features_loading = false;
                    app.failed(&error);
                }
            }
        });
    }

    /// How far the user is in each serie they started, by serie, once loaded.
    pub fn progress(&self) -> Option<Rc<HashMap<i64, SerieProgressDto>>> {
        self.caches.borrow().progress.clone()
    }

    /// Loads how far the user is in each serie unless loaded or loading, when they may read their reads and the
    /// chapters; `Progress` follows.
    pub fn ensure_progress(&self, app: &Rc<App>) {
        self.load_progress(app, Load::Ensure);
    }

    fn load_progress(&self, app: &Rc<App>, mode: Load) {
        if !self.can(Permission::ReadChapterRead) || !self.can(Permission::ReadChapters) {
            return;
        }
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            if caches.progress_loading {
                caches.progress_stale |= mode == Load::Reload;
                return;
            }
            if caches.progress.is_some() == (mode == Load::Ensure) {
                return;
            }
            caches.progress_loading = true;
            caches.generation
        };
        let app = app.clone();
        App::spawn(async move {
            loop {
                let result = background({
                    let api = api.clone();
                    async move { api.my_progress().await }
                })
                .await;
                let store = app.store();
                let mut caches = store.caches.borrow_mut();
                if caches.generation != generation {
                    return;
                }
                if std::mem::take(&mut caches.progress_stale) {
                    continue;
                }
                caches.progress_loading = false;
                match result {
                    Ok(items) => {
                        caches.progress = Some(Rc::new(items.into_iter().map(|item| (item.serie_id, item)).collect()));
                        drop(caches);
                        store.dispatch(&app, &[Change::Progress]);
                    }
                    // Without it the covers show no progress.
                    Err(error) => {
                        drop(caches);
                        app.failed(&error);
                    }
                }
                return;
            }
        });
    }

    /// Loads the series unless they are loaded or loading; `SeriesLoaded` or `SeriesFailed` follows.
    pub fn ensure_series(&self, app: &Rc<App>) {
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            if !matches!(caches.series, Series::NotLoaded) {
                return;
            }
            caches.series = Series::Loading;
            caches.generation
        };
        let app = app.clone();
        App::spawn(async move {
            let result = background(async move {
                let ids = api.serie_ids().await?;
                api.series(&ids).await
            })
            .await;
            let store = app.store();
            if store.caches.borrow().generation != generation {
                return;
            }
            let change = match result {
                Ok(series) => {
                    store.caches.borrow_mut().series_loaded(series);
                    Change::SeriesLoaded
                }
                Err(error) => {
                    store.caches.borrow_mut().series = Series::NotLoaded;
                    Change::SeriesFailed(app.failed(&error))
                }
            };
            store.dispatch(&app, &[change]);
        });
    }

    /// Loads the chapters of a serie unless they are loaded or loading; `Chapters` or `ChaptersFailed` follows.
    pub fn ensure_chapters(&self, app: &Rc<App>, serie_id: i64) {
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            if caches.chapters.contains_key(&serie_id) || !caches.chapters_loading.insert(serie_id) {
                return;
            }
            caches.generation
        };
        let app = app.clone();
        App::spawn(async move {
            let result = background(async move {
                let ids = api.serie_chapter_ids(serie_id).await?;
                api.chapters(&ids).await
            })
            .await;
            let store = app.store();
            if store.caches.borrow().generation != generation {
                return;
            }
            let change = match result {
                Ok(chapters) => {
                    store.caches.borrow_mut().chapters_loaded(serie_id, chapters);
                    Change::Chapters(serie_id)
                }
                Err(error) => {
                    store.caches.borrow_mut().chapters_loading.remove(&serie_id);
                    Change::ChaptersFailed(serie_id, app.failed(&error))
                }
            };
            store.dispatch(&app, &[change]);
        });
    }

    /// Loads the reads of a serie unless they are loaded or loading, when the user may read them; `ReadsLoaded`
    /// follows. A failure is logged and leaves them empty until the next resync.
    pub fn ensure_reads(&self, app: &Rc<App>, serie_id: i64) {
        if !self.can(Permission::ReadChapterRead) {
            return;
        }
        let Some(api) = app.api() else { return };
        let generation = {
            let mut caches = self.caches.borrow_mut();
            if !caches.reads_loaded.insert(serie_id) {
                return;
            }
            caches.generation
        };
        let app = app.clone();
        App::spawn(async move {
            let result = background(async move { api.serie_reads(serie_id).await }).await;
            let store = app.store();
            if store.caches.borrow().generation != generation {
                return;
            }
            match result {
                Ok(reads) => store.caches.borrow_mut().reads_loaded(reads),
                Err(error) => {
                    app.failed(&error);
                }
            }
            store.caches.borrow_mut().reads_settled.insert(serie_id);
            store.dispatch(&app, &[Change::ReadsLoaded(serie_id)]);
        });
    }

    fn apply(&self, app: &Rc<App>, event: Notification) {
        if let Notification::PermissionModified(permissions) = &event {
            crate::sidebar::permissions_changed(app, permissions);
            return;
        }
        match &event {
            // Their progress is a notice, whatever page is shown.
            Notification::Connected => notices::catch_up(app),
            Notification::SavePointDeletionProgress(deletion) => notices::deletion_progressed(app, deletion),
            Notification::SavePointDeleted(deletion) => notices::deletion_ended(app, deletion, false),
            Notification::SavePointDeletionFailed(deletion) => notices::deletion_ended(app, deletion, true),
            _ => {}
        }
        upload::follow_uploads(app, &event);
        // The server counts the chapters finished: asked again when reads or chapters change.
        if matches!(
            event,
            Notification::ReadCreated(_)
                | Notification::ReadDeleted(_)
                | Notification::ChapterAdded(_)
                | Notification::ChapterUpdated(_)
                | Notification::ChapterRemoved(_)
        ) {
            self.load_progress(app, Load::Reload);
        }
        // The server does not say which issues: the list replaces what was known.
        match &event {
            Notification::AutomaticChapterIssuesChanged(_) => {
                self.load_issues(
                    app,
                    Load::Reload,
                    |c| &mut c.automatic_chapter_issues,
                    |api| async move { api.automatic_chapter_issues().await },
                );
            }
            Notification::AutomaticSerieIssuesChanged(_) => {
                self.load_issues(
                    app,
                    Load::Reload,
                    |c| &mut c.automatic_serie_issues,
                    |api| async move { api.automatic_serie_issues().await },
                );
            }
            _ => {}
        }
        let fetch_chapter = matches!(event, Notification::ReportedChapterIssueCreated(_));
        let kind = event.kind();
        let changes = self.caches.borrow_mut().apply(event);
        if changes.contains(&Change::Resync) {
            tracing::info!("push channel back; reloading");
        } else {
            tracing::debug!(?kind, "event");
        }
        self.dispatch(app, &changes);
        if fetch_chapter {
            self.fetch_issue_chapters(app);
        }
    }

    /// Hands the changes to the subscribers, dropping those whose page is gone. A subscriber may subscribe or load.
    fn dispatch(&self, app: &Rc<App>, changes: &[Change]) {
        if changes.is_empty() {
            return;
        }
        // The sidebar outlives the pages, so it is told directly rather than subscribed.
        if changes
            .iter()
            .any(|change| matches!(change, Change::Features | Change::Resync))
        {
            crate::sidebar::refresh(app);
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

/// Fetches entries the server only gives one by one, a few at a time; the order is not kept.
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
        items.push(item.expect("fetch task panicked")?);
    }
    Ok(items)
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
            if !app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
                return;
            }
            app.store().apply(&app, event);
        }
    });
}

#[cfg(test)]
mod tests {
    use manax_library::dto::chapter::ChapterDto;
    use manax_library::dto::read::ReadDto;
    use manax_library::dto::serie::SerieDto;
    use manax_library::dto::volume::VolumeDto;
    use manax_library::notification::Notification;

    use super::{Caches, Change, Domain, Series};

    fn serie(id: i64, title: &str) -> SerieDto {
        serde_json::from_value(serde_json::json!({
            "id": id, "persons": [], "tagIds": [], "libraryId": null, "title": title, "description": "",
            "status": 0, "creation": "2026-12-09T10:20:30Z", "lastModification": "2026-12-09T10:20:30Z",
            "ageRatingId": 1, "isAgeRatingManual": false, "alternativeTitles": [], "relations": [],
            "similarSerieIds": [], "chapterCount": 0
        }))
        .unwrap()
    }

    fn chapter(id: i64, serie_id: i64, number: i32) -> ChapterDto {
        serde_json::from_value(serde_json::json!({
            "id": id, "serieId": serie_id, "number": number, "title": null, "numberOfPages": 10,
            "creation": "2026-12-09T10:20:30Z", "lastModification": "2026-12-09T10:20:30Z"
        }))
        .unwrap()
    }

    fn loaded() -> Caches {
        let mut caches = Caches::default();
        caches.series_loaded(vec![serie(1, "A"), serie(2, "B")]);
        caches.chapters_loaded(1, vec![chapter(12, 1, 2), chapter(11, 1, 1)]);
        caches
    }

    fn numbers(caches: &Caches, serie_id: i64) -> Vec<i64> {
        caches.chapters[&serie_id].iter().map(|chapter| chapter.id).collect()
    }

    #[test]
    fn a_renamed_serie_replaces_the_cached_one() {
        let mut caches = loaded();
        let changes = caches.apply(Notification::SerieUpdated(Box::new(serie(2, "Renamed"))));
        assert_eq!(changes, [Change::Serie(2)]);
        let Series::Loaded(series) = &caches.series else {
            panic!()
        };
        assert_eq!(series[&2].title, "Renamed");
    }

    #[test]
    fn an_unknown_serie_becomes_visible() {
        let mut caches = loaded();
        caches.apply(Notification::SerieUpdated(Box::new(serie(3, "C"))));
        let Series::Loaded(series) = &caches.series else {
            panic!()
        };
        assert!(series.contains_key(&3));
    }

    #[test]
    fn series_not_loaded_stay_unloaded() {
        let mut caches = Caches::default();
        assert_eq!(
            caches.apply(Notification::SerieCreated(Box::new(serie(3, "C")))),
            [Change::Serie(3)]
        );
        assert!(matches!(caches.series, Series::NotLoaded));
    }

    #[test]
    fn a_deleted_serie_takes_its_chapters() {
        let mut caches = loaded();
        assert_eq!(caches.apply(Notification::SerieDeleted(1)), [Change::SerieRemoved(1)]);
        assert!(!caches.chapters.contains_key(&1));
        assert!(caches.chapter_series.is_empty());
    }

    #[test]
    fn chapters_stay_by_number() {
        let mut caches = loaded();
        assert_eq!(numbers(&caches, 1), [11, 12]);
        caches.apply(Notification::ChapterAdded(chapter(13, 1, 0)));
        assert_eq!(numbers(&caches, 1), [13, 11, 12]);
        caches.apply(Notification::ChapterUpdated(chapter(13, 1, 5)));
        assert_eq!(numbers(&caches, 1), [11, 12, 13]);
        assert_eq!(caches.apply(Notification::ChapterRemoved(11)), [Change::Chapters(1)]);
        assert_eq!(numbers(&caches, 1), [12, 13]);
    }

    #[test]
    fn chapters_of_a_serie_not_loaded_wait_for_the_load() {
        let mut caches = loaded();
        assert_eq!(
            caches.apply(Notification::ChapterAdded(chapter(21, 2, 1))),
            [Change::Chapters(2)]
        );
        assert!(!caches.chapters.contains_key(&2));
    }

    #[test]
    fn reads_follow_the_events() {
        let mut caches = loaded();
        let read: ReadDto = serde_json::from_value(serde_json::json!({
            "chapterId": 11, "page": 3, "date": "2026-12-09T10:20:30Z", "userId": 1
        }))
        .unwrap();
        assert_eq!(caches.apply(Notification::ReadCreated(read)), [Change::Read(11)]);
        assert_eq!(caches.reads[&11].page, 3);
        assert_eq!(caches.apply(Notification::ReadDeleted(11)), [Change::Read(11)]);
        assert!(caches.reads.is_empty());
    }

    #[test]
    fn volumes_follow_the_events() {
        let volume = |id: i64, start: u32| VolumeDto {
            id,
            serie_id: 1,
            start_index: start,
            end_index: start,
            title: String::new(),
        };
        let ids = |caches: &Caches| caches.volumes[&1].iter().map(|v| v.id).collect::<Vec<_>>();
        let mut caches = Caches::default();
        assert!(caches.apply(Notification::VolumeCreated(volume(1, 1))).is_empty());

        caches.volumes_loaded(1, vec![volume(2, 5)]);
        assert_eq!(
            caches.apply(Notification::VolumeCreated(volume(1, 1))),
            [Change::Volumes(1)]
        );
        assert_eq!(ids(&caches), [1, 2]);
        caches.apply(Notification::VolumeUpdated(volume(1, 9)));
        assert_eq!(ids(&caches), [2, 1]);
        assert_eq!(caches.apply(Notification::VolumeDeleted(2)), [Change::Volumes(1)]);
        assert_eq!(ids(&caches), [1]);
    }

    #[test]
    fn catalogs_follow_the_events() {
        let library = |id: i64, name: &str| {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": name, "creation": "2026-12-09T10:20:30Z", "ageRatingId": null
            }))
            .unwrap()
        };
        let mut caches = Caches::default();
        caches.apply(Notification::LibraryCreated(library(1, "Manga")));
        assert!(
            caches.libraries.values().is_none(),
            "not loaded: it comes with the load"
        );

        caches.libraries.items = Some(Default::default());
        assert_eq!(
            caches.apply(Notification::LibraryCreated(library(1, "Manga"))),
            [Change::Catalog(Domain::Libraries)]
        );
        caches.apply(Notification::LibraryUpdated(library(1, "Comics")));
        assert_eq!(caches.libraries.values().unwrap()[0].name, "Comics");
        caches.apply(Notification::LibraryDeleted(1));
        assert!(caches.libraries.values().unwrap().is_empty());
    }

    #[test]
    fn reported_issues_follow_the_events() {
        let issue = |id: i64| {
            serde_json::from_value(serde_json::json!({
                "id": id, "createdAt": "2026-12-09T10:20:30Z", "userId": null, "chapterId": 5, "problemId": 1
            }))
            .unwrap()
        };
        let mut caches = Caches::default();
        assert_eq!(
            caches.apply(Notification::ReportedChapterIssueCreated(issue(1))),
            [Change::Issues]
        );
        assert!(
            caches.reported_chapter_issues.items.is_none(),
            "not loaded: it comes with the load"
        );

        caches.reported_chapter_issues.items = Some(Vec::new());
        caches.apply(Notification::ReportedChapterIssueCreated(issue(1)));
        caches.apply(Notification::ReportedChapterIssueCreated(issue(1)));
        caches.apply(Notification::ReportedChapterIssueCreated(issue(2)));
        assert_eq!(caches.reported_chapter_issues.items.as_ref().unwrap().len(), 2);
        assert_eq!(
            caches.apply(Notification::ReportedChapterIssueDeleted(1)),
            [Change::Issues]
        );
        assert_eq!(caches.reported_chapter_issues.items.as_ref().unwrap()[0].id, 2);
    }

    #[test]
    fn turning_persons_on_or_off_reloads_everything_but_the_features() {
        use manax_library::dto::feature::{Feature, FeatureType};
        let mut caches = Caches {
            connected_before: true,
            features: Some(std::collections::HashMap::from([
                (FeatureType::Persons, true),
                (FeatureType::Ranks, true),
            ])),
            ..Caches::default()
        };
        caches.volumes.insert(1, std::rc::Rc::from(Vec::new()));
        let generation = caches.generation;
        let off = Notification::FeatureModified(Feature {
            key: FeatureType::Persons,
            value: false,
        });
        assert_eq!(caches.apply(off), [Change::Features, Change::Resync]);
        assert!(caches.volumes.is_empty());
        assert_eq!(caches.generation, generation + 1);
        assert!(caches.connected_before);
        let features = caches.features.as_ref().unwrap();
        assert!(!features[&FeatureType::Persons]);
        assert!(features[&FeatureType::Ranks]);
    }

    #[test]
    fn turning_volumes_off_forgets_them() {
        use manax_library::dto::feature::{Feature, FeatureType};
        let mut caches = Caches::default();
        caches.volumes.insert(4, std::rc::Rc::from(Vec::new()));
        caches.volumes_loading.insert(5);
        let off = Notification::FeatureModified(Feature {
            key: FeatureType::Volumes,
            value: false,
        });
        assert_eq!(caches.apply(off), [Change::Features, Change::Volumes(4)]);
        assert!(caches.volumes.is_empty() && caches.volumes_loading.is_empty());
    }

    #[test]
    fn a_feature_turned_off_forgets_its_issues() {
        let mut caches = Caches::default();
        caches.automatic_serie_issues.items = Some(Vec::new());
        caches.chapter_problems.items = Some(Vec::new());
        let off = |key| Notification::FeatureModified(manax_library::dto::feature::Feature { key, value: false });
        use manax_library::dto::feature::FeatureType;
        assert_eq!(
            caches.apply(off(FeatureType::AutomaticIssues)),
            [Change::Features, Change::Issues]
        );
        assert!(caches.automatic_serie_issues.items.is_none());
        assert!(caches.chapter_problems.items.is_some());
        caches.apply(off(FeatureType::ReportedIssues));
        assert!(caches.chapter_problems.items.is_none());
    }

    #[test]
    fn every_catalog_follows_its_events() {
        use manax_library::dto::user::UserDto;
        let json = |value: serde_json::Value| value;
        let tag = |id: i64| {
            serde_json::from_value(json(serde_json::json!({
                "id": id, "name": "t", "colorArgb": 0, "ageRatingId": null
            })))
            .unwrap()
        };
        let person = |id: i64| {
            serde_json::from_value(json(serde_json::json!({
                "id": id, "firstName": "a", "lastName": "b", "pseudonym": "", "description": ""
            })))
            .unwrap()
        };
        let role = |id: i64| serde_json::from_value(json(serde_json::json!({ "id": id, "name": "r" }))).unwrap();
        let user = |id: i64| -> UserDto {
            serde_json::from_value(json(serde_json::json!({
                "id": id, "username": "u", "role": 1, "ageRatingId": 1, "creation": "2026-12-09T10:20:30Z"
            })))
            .unwrap()
        };
        let rank =
            |id: i64| serde_json::from_value(json(serde_json::json!({ "id": id, "value": 1, "name": "r" }))).unwrap();

        let mut caches = Caches::default();
        caches.tags.items = Some(Default::default());
        caches.persons.items = Some(Default::default());
        caches.person_roles.items = Some(Default::default());
        caches.users.items = Some(Default::default());
        caches.ranks.items = Some(Default::default());

        let created = [
            (Notification::TagCreated(tag(1)), Domain::Tags),
            (Notification::PersonCreated(person(1)), Domain::Persons),
            (Notification::PersonRoleCreated(role(1)), Domain::PersonRoles),
            (Notification::UserCreated(user(1)), Domain::Users),
            (Notification::RankCreated(rank(1)), Domain::Ranks),
        ];
        for (event, domain) in created {
            assert_eq!(caches.apply(event), [Change::Catalog(domain)]);
        }
        assert_eq!(caches.tags.values().unwrap().len(), 1);
        assert_eq!(caches.persons.values().unwrap().len(), 1);
        assert_eq!(caches.person_roles.values().unwrap().len(), 1);
        assert_eq!(caches.users.values().unwrap().len(), 1);
        assert_eq!(caches.ranks.values().unwrap().len(), 1);

        let updated = [
            (Notification::TagUpdated(tag(1)), Domain::Tags),
            (Notification::PersonUpdated(person(1)), Domain::Persons),
            (Notification::PersonRoleUpdated(role(1)), Domain::PersonRoles),
            (Notification::UserUpdated(user(1)), Domain::Users),
            (Notification::RankUpdated(rank(1)), Domain::Ranks),
        ];
        for (event, domain) in updated {
            assert_eq!(caches.apply(event), [Change::Catalog(domain)]);
        }
        assert_eq!(caches.tags.values().unwrap().len(), 1, "updated in place");

        let deleted = [
            (Notification::TagDeleted(1), Domain::Tags),
            (Notification::PersonDeleted(1), Domain::Persons),
            (Notification::PersonRoleDeleted(1), Domain::PersonRoles),
            (Notification::UserDeleted(1), Domain::Users),
            (Notification::RankDeleted(1), Domain::Ranks),
        ];
        for (event, domain) in deleted {
            assert_eq!(caches.apply(event), [Change::Catalog(domain)]);
        }
        assert!(caches.tags.values().unwrap().is_empty());
        assert!(caches.persons.values().unwrap().is_empty());
        assert!(caches.person_roles.values().unwrap().is_empty());
        assert!(caches.users.values().unwrap().is_empty());
        assert!(caches.ranks.values().unwrap().is_empty());
    }

    #[test]
    fn reported_serie_issues_follow_the_events() {
        let issue = |id: i64| {
            serde_json::from_value(serde_json::json!({
                "id": id, "createdAt": "2026-12-09T10:20:30Z", "userId": null, "serieId": 5, "problemId": 1
            }))
            .unwrap()
        };
        let mut caches = Caches::default();
        assert_eq!(
            caches.apply(Notification::ReportedSerieIssueCreated(issue(1))),
            [Change::Issues]
        );
        assert!(caches.reported_serie_issues.items.is_none());

        caches.reported_serie_issues.items = Some(Vec::new());
        caches.apply(Notification::ReportedSerieIssueCreated(issue(1)));
        caches.apply(Notification::ReportedSerieIssueCreated(issue(1)));
        caches.apply(Notification::ReportedSerieIssueCreated(issue(2)));
        assert_eq!(caches.reported_serie_issues.items.as_ref().unwrap().len(), 2);
        assert_eq!(
            caches.apply(Notification::ReportedSerieIssueDeleted(1)),
            [Change::Issues]
        );
        assert_eq!(caches.reported_serie_issues.items.as_ref().unwrap()[0].id, 2);
        assert!(caches.reported_chapter_issues.items.is_none());
    }

    #[test]
    fn images_age_ratings_and_save_points_only_report() {
        use manax_library::dto::save_point::SavePointDeletionDto;
        let mut caches = loaded();
        assert_eq!(caches.apply(Notification::PosterUpdated(1)), [Change::Poster(1)]);
        assert_eq!(caches.apply(Notification::BannerUpdated(2)), [Change::Banner(2)]);
        assert_eq!(
            caches.apply(Notification::PersonPosterUpdated(3)),
            [Change::PersonPoster(3)]
        );
        assert_eq!(caches.apply(Notification::AgeRatingDeleted(1)), [Change::AgeRatings]);
        let age_rating = || manax_library::dto::age_rating::AgeRatingDto {
            id: 1,
            name: "All".into(),
            value: 0,
        };
        assert_eq!(
            caches.apply(Notification::AgeRatingCreated(age_rating())),
            [Change::AgeRatings]
        );
        assert_eq!(
            caches.apply(Notification::AgeRatingUpdated(age_rating())),
            [Change::AgeRatings]
        );
        let deletion = || SavePointDeletionDto {
            save_point_id: 1,
            path: String::new(),
            moved_series: 0,
            total_series: 0,
        };
        assert_eq!(
            caches.apply(Notification::SavePointDeleted(deletion())),
            [Change::SavePoints]
        );
        assert!(
            caches
                .apply(Notification::SavePointDeletionProgress(deletion()))
                .is_empty()
        );
        assert!(caches.apply(Notification::PermissionModified(Vec::new())).is_empty());
        assert!(matches!(caches.series, Series::Loaded(_)));
        assert_eq!(numbers(&caches, 1), [11, 12]);
    }

    #[test]
    fn a_deleted_serie_forgets_what_hangs_on_it() {
        let mut caches = loaded();
        caches.reads.insert(
            11,
            serde_json::from_value(serde_json::json!({
                "chapterId": 11, "page": 1, "date": "2026-12-09T10:20:30Z", "userId": 1
            }))
            .unwrap(),
        );
        caches.reads_loaded.insert(1);
        caches.reads_settled.insert(1);
        caches.volumes.insert(1, std::rc::Rc::from(Vec::new()));
        caches.volumes.insert(2, std::rc::Rc::from(Vec::new()));
        caches.apply(Notification::SerieDeleted(1));
        assert!(caches.reads.is_empty());
        assert!(!caches.reads_loaded.contains(&1) && !caches.reads_settled.contains(&1));
        assert!(!caches.volumes.contains_key(&1));
        assert!(caches.volumes.contains_key(&2));
        let Series::Loaded(series) = &caches.series else {
            panic!()
        };
        assert!(!series.contains_key(&1) && series.contains_key(&2));
    }

    #[test]
    fn a_volume_deleted_but_unknown_changes_nothing() {
        let mut caches = Caches::default();
        assert!(caches.apply(Notification::VolumeDeleted(9)).is_empty());
    }

    #[test]
    fn a_removed_chapter_leaves_the_issue_chapters_and_reads() {
        let mut caches = loaded();
        caches.issue_chapters.insert(11, std::rc::Rc::new(chapter(11, 1, 1)));
        caches.issue_chapters.insert(99, std::rc::Rc::new(chapter(99, 9, 1)));
        assert_eq!(caches.apply(Notification::ChapterRemoved(11)), [Change::Chapters(1)]);
        assert!(!caches.issue_chapters.contains_key(&11));
        assert!(!caches.chapter_series.contains_key(&11));
        assert_eq!(
            caches.apply(Notification::ChapterRemoved(99)),
            [Change::UnknownChapterRemoved]
        );
        assert!(caches.issue_chapters.is_empty());
    }

    #[test]
    fn an_updated_chapter_refreshes_the_issue_chapter() {
        let mut caches = loaded();
        caches.issue_chapters.insert(11, std::rc::Rc::new(chapter(11, 1, 1)));
        caches.apply(Notification::ChapterUpdated(chapter(11, 1, 7)));
        assert_eq!(caches.issue_chapters[&11].number, 7);
        assert!(!caches.issue_chapters.contains_key(&12), "only the known ones");
    }

    #[test]
    fn a_feature_changed_is_kept_once_loaded() {
        use manax_library::dto::feature::{Feature, FeatureType};
        let event = |key, value| Notification::FeatureModified(Feature { key, value });
        let mut caches = Caches::default();
        assert_eq!(caches.apply(event(FeatureType::Ranks, true)), [Change::Features]);
        assert!(caches.features.is_none(), "not loaded: it comes with the load");

        caches.features = Some(Default::default());
        assert_eq!(caches.apply(event(FeatureType::Ranks, true)), [Change::Features]);
        assert!(caches.features.as_ref().unwrap()[&FeatureType::Ranks]);
        assert_eq!(caches.apply(event(FeatureType::Volumes, true)), [Change::Features]);
        assert_eq!(
            caches.apply(event(FeatureType::AutomaticIssues, true)),
            [Change::Features]
        );
        assert_eq!(
            caches.apply(event(FeatureType::ReportedIssues, true)),
            [Change::Features]
        );
    }

    #[test]
    fn only_a_reconnection_forgets_everything() {
        let mut caches = loaded();
        assert!(caches.apply(Notification::Connected).is_empty());
        assert!(matches!(caches.series, Series::Loaded(_)));
        let generation = caches.generation;

        assert_eq!(caches.apply(Notification::Connected), [Change::Resync]);
        assert!(matches!(caches.series, Series::NotLoaded));
        assert!(caches.chapters.is_empty());
        assert!(caches.generation > generation);
        assert_eq!(caches.apply(Notification::Connected), [Change::Resync]);
    }
}
