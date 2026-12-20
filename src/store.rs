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
use std::collections::HashMap;
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::action::Action;
use manax_library::dto::age_rating::AgeRatingDto;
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
use manax_library::dto::rank::{RankDto, UserRankCreateDto, UserRankDto};
use manax_library::dto::read::{ReadDto, SerieProgressDto};
use manax_library::dto::save_point::SavePointDeletionDto;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::tag::TagDto;
use manax_library::dto::user::UserDto;
use manax_library::dto::volume::VolumeDto;
use manax_library::notification::Notification;
use reqwest::StatusCode;
use slint::{Timer, TimerMode};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

use crate::app::App;
use crate::notices;
use crate::runtime::{background, detach};
use crate::upload;

mod fetch;
mod loaded_form;
mod resource;

use fetch::{Outcome, drive};
pub use loaded_form::LoadedForm;
use resource::Finish;
pub use resource::{Load, Stage};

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
    /// The serie and the key of the error.
    VolumesFailed(i64, String),
    /// The features are loaded or changed.
    Features,
    /// The key of the error.
    FeaturesFailed(String),
    /// The chapters of this serie are loaded or changed.
    Chapters(i64),
    /// The serie and the key of the error.
    ChaptersFailed(i64, String),
    /// The reads of this serie are loaded.
    ReadsLoaded(i64),
    /// The serie and the key of the error. A page must not ask for the reads again on it: it would never stop.
    ReadsFailed(i64, String),
    /// The read of this chapter is created or deleted.
    Read(i64),
    /// A chapter of a serie whose chapters are not loaded is gone.
    UnknownChapterRemoved,
    /// The catalog is loaded or changed.
    Catalog(Domain),
    /// The catalog and the key of the error.
    CatalogFailed(Domain, String),
    /// The age ratings are loaded or changed.
    AgeRatings,
    /// The key of the error.
    AgeRatingsFailed(String),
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
    /// This client reported a read: the history, which the server pushes no event for, changed.
    History,
    /// The key of the error.
    ProgressFailed(String),
    /// The ranks the user gave the series are loaded or changed.
    MyRanks,
    /// The key of the error.
    MyRanksFailed(String),
}

/// What an event asks of the client beyond the caches; `Store::apply` runs them.
#[derive(Debug, PartialEq)]
pub enum Effect {
    /// The server counts the chapters finished: asked again when reads or chapters change.
    ReloadProgress,
    /// A deleted rank may have moved the series given it to another: the server says which.
    ReloadMyRanks,
    ReloadAgeRatings,
    /// The server does not say which issues: the list replaces what was known.
    ReloadIssues(IssueKind),
    FetchIssueChapters,
    Notice(Notice),
    Uploads(Uploads),
    Permissions(Vec<Permission>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    Chapter,
    Serie,
}

/// Told to the user whatever page is shown.
#[derive(Debug, PartialEq)]
pub enum Notice {
    /// What was not heard while the channel was down.
    CatchUp,
    DeletionProgressed(SavePointDeletionDto),
    DeletionEnded {
        deletion: SavePointDeletionDto,
        failed: bool,
    },
}

/// What the upload trash follows.
#[derive(Debug, PartialEq, Eq)]
pub enum Uploads {
    /// What was uploaded while the channel was down is looked up.
    ForgetUploaded,
    /// The chapter is on the server.
    Added { serie_id: i64, number: u32 },
}

/// A list of issues or problems of the server: loaded as a whole, then patched.
type IssueList<T> = Load<Vec<T>>;
/// A whole list of the server, kept by id.
type Catalog<T> = Load<HashMap<i64, Rc<T>>>;

impl<T: 'static> Load<HashMap<i64, Rc<T>>> {
    fn upsert(&mut self, id: i64, item: T) {
        let item = Rc::new(item);
        self.patch(move |items| {
            items.insert(id, item.clone());
        });
    }

    fn remove(&mut self, id: i64) {
        self.patch(move |items| {
            items.remove(&id);
        });
    }

    fn values(&self) -> Option<Vec<Rc<T>>> {
        self.value().map(|items| items.values().cloned().collect())
    }

    fn list(&self) -> Stage<Vec<Rc<T>>> {
        self.stage().map(|items| items.values().cloned().collect())
    }
}

/// The caches, without the loading and the subscribers, so the events can be tested alone.
#[derive(Default)]
pub struct Caches {
    series: Catalog<SerieDto>,
    /// By serie, by number.
    chapters: HashMap<i64, Load<Rc<[ChapterDto]>>>,
    /// The serie of each chapter in `chapters`.
    chapter_series: HashMap<i64, i64>,
    /// By serie, by first chapter.
    volumes: HashMap<i64, Load<Rc<[VolumeDto]>>>,
    features: Load<HashMap<FeatureType, bool>>,
    libraries: Catalog<LibraryDto>,
    tags: Catalog<TagDto>,
    persons: Catalog<PersonDto>,
    person_roles: Catalog<PersonRoleDto>,
    users: Catalog<UserDto>,
    ranks: Catalog<RankDto>,
    /// The rank the user gave each serie, by serie.
    my_ranks: Load<HashMap<i64, i64>>,
    /// Lowest first.
    age_ratings: Load<Rc<[AgeRatingDto]>>,
    automatic_chapter_issues: IssueList<IssueChapterAutomaticDto>,
    automatic_serie_issues: IssueList<IssueSerieAutomaticDto>,
    reported_chapter_issues: IssueList<IssueChapterReportedDto>,
    reported_serie_issues: IssueList<IssueSerieReportedDto>,
    chapter_problems: IssueList<IssueReportedTypeDto>,
    serie_problems: IssueList<IssueReportedTypeDto>,
    /// The chapters the chapter issues are about, whatever their serie.
    issue_chapters: HashMap<i64, Load<Rc<ChapterDto>>>,
    /// By chapter. `None` for a read deleted: the loads in flight may still bring it.
    reads: HashMap<i64, Option<ReadDto>>,
    /// The loads of `reads`, by serie.
    serie_reads: HashMap<i64, Load<()>>,
    /// By serie, the series the user started.
    progress: Load<Rc<HashMap<i64, SerieProgressDto>>>,
    /// Moves when everything is forgotten, so loads started before are dropped.
    generation: u64,
    /// The first `Connected` of a session follows the first loads: nothing was missed yet.
    connected_before: bool,
    /// A page asked for the catalogs: the persons and their roles load once the `Persons` feature is known to be on.
    catalogs_wanted: bool,
}

impl Caches {
    /// Applies an event; returns what changed and what is left to do. One method per family of events.
    pub fn apply(&mut self, event: Notification) -> (Vec<Change>, Vec<Effect>) {
        let mut effects = Vec::new();
        let changes = match event {
            Notification::Connected => {
                effects.push(Effect::Notice(Notice::CatchUp));
                effects.push(Effect::Uploads(Uploads::ForgetUploaded));
                self.connected()
            }
            Notification::SerieCreated(serie) | Notification::SerieUpdated(serie) => self.serie_changed(*serie),
            Notification::SerieDeleted(id) => self.serie_deleted(id),
            Notification::PosterUpdated(id) => vec![Change::Poster(id)],
            Notification::BannerUpdated(id) => vec![Change::Banner(id)],
            Notification::VolumeCreated(volume) | Notification::VolumeUpdated(volume) => self.volume_changed(volume),
            Notification::VolumeDeleted(id) => self.volume_deleted(id),
            Notification::FeatureModified(feature) => self.feature_modified(feature),
            Notification::ChapterAdded(chapter) => {
                effects.push(Effect::Uploads(Uploads::Added {
                    serie_id: chapter.serie_id,
                    number: chapter.number,
                }));
                effects.push(Effect::ReloadProgress);
                self.chapter_changed(chapter)
            }
            Notification::ChapterUpdated(chapter) => {
                effects.push(Effect::ReloadProgress);
                self.chapter_changed(chapter)
            }
            Notification::ChapterRemoved(id) => {
                effects.push(Effect::ReloadProgress);
                self.chapter_removed(id)
            }
            Notification::ReadCreated(read) => {
                effects.push(Effect::ReloadProgress);
                let chapter_id = read.chapter_id;
                self.reads.insert(chapter_id, Some(read));
                vec![Change::Read(chapter_id)]
            }
            Notification::ReadDeleted(chapter_id) => {
                effects.push(Effect::ReloadProgress);
                self.reads.insert(chapter_id, None);
                vec![Change::Read(chapter_id)]
            }
            Notification::AgeRatingCreated(_)
            | Notification::AgeRatingUpdated(_)
            | Notification::AgeRatingDeleted(_) => {
                effects.push(Effect::ReloadAgeRatings);
                Vec::new()
            }
            Notification::SavePointDeletionProgress(deletion) => {
                effects.push(Effect::Notice(Notice::DeletionProgressed(deletion)));
                Vec::new()
            }
            Notification::SavePointDeleted(deletion) => {
                effects.push(Effect::Notice(Notice::DeletionEnded {
                    deletion,
                    failed: false,
                }));
                vec![Change::SavePoints]
            }
            Notification::SavePointDeletionFailed(deletion) => {
                effects.push(Effect::Notice(Notice::DeletionEnded { deletion, failed: true }));
                Vec::new()
            }
            Notification::PermissionModified(permissions) => {
                effects.push(Effect::Permissions(permissions));
                Vec::new()
            }
            Notification::AutomaticChapterIssuesChanged(_) => {
                effects.push(Effect::ReloadIssues(IssueKind::Chapter));
                Vec::new()
            }
            Notification::AutomaticSerieIssuesChanged(_) => {
                effects.push(Effect::ReloadIssues(IssueKind::Serie));
                Vec::new()
            }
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
            | Notification::RankUpdated(_) => self.catalog_changed(event),
            Notification::RankDeleted(_) => {
                effects.push(Effect::ReloadMyRanks);
                self.catalog_changed(event)
            }
            Notification::ReportedChapterIssueCreated(_) => {
                effects.push(Effect::FetchIssueChapters);
                self.reported_issue_changed(event)
            }
            Notification::ReportedChapterIssueDeleted(_)
            | Notification::ReportedSerieIssueCreated(_)
            | Notification::ReportedSerieIssueDeleted(_) => self.reported_issue_changed(event),
            Notification::PersonPosterUpdated(id) => vec![Change::PersonPoster(id)],
        };
        (changes, effects)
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

    /// Gives the serie the rank, or none, in the ranks of the user. Returns the rank it had, when the ranks are loaded
    /// and this changes them; nothing is done otherwise.
    fn give_rank(&mut self, serie_id: i64, rank: Option<i64>) -> Option<Option<i64>> {
        let before = self.my_ranks.value()?.get(&serie_id).copied();
        if before == rank {
            return None;
        }
        self.set_rank(serie_id, rank);
        Some(before)
    }

    fn set_rank(&mut self, serie_id: i64, rank: Option<i64>) {
        self.my_ranks.patch(move |given| {
            match rank {
                Some(rank_id) => given.insert(serie_id, rank_id),
                None => given.remove(&serie_id),
            };
        });
    }

    /// Puts back what `give_rank` replaced, unless the serie was given another rank meanwhile. Whether it did.
    fn restore_rank(&mut self, serie_id: i64, given: Option<i64>, before: Option<i64>) -> bool {
        let Some(ranks) = self.my_ranks.value() else {
            return false;
        };
        if ranks.get(&serie_id).copied() != given {
            return false;
        }
        self.give_rank(serie_id, before).is_some()
    }

    fn serie_changed(&mut self, serie: SerieDto) -> Vec<Change> {
        let id = serie.id;
        // An unknown serie may have just become visible (its age rating was lowered): it is added too.
        self.series.upsert(id, serie);
        vec![Change::Serie(id)]
    }

    fn serie_deleted(&mut self, id: i64) -> Vec<Change> {
        self.series.remove(id);
        if let Some(chapters) = self.chapters.remove(&id).and_then(|load| load.value().cloned()) {
            for chapter in chapters.iter() {
                self.chapter_series.remove(&chapter.id);
                self.reads.remove(&chapter.id);
            }
        }
        self.serie_reads.remove(&id);
        self.volumes.remove(&id);
        vec![Change::SerieRemoved(id)]
    }

    fn volume_changed(&mut self, volume: VolumeDto) -> Vec<Change> {
        let serie_id = volume.serie_id;
        // Not asked yet: it comes with the load.
        let Some(load) = self.volumes.get_mut(&serie_id) else {
            return Vec::new();
        };
        load.patch(move |volumes| {
            let others = volumes.iter().filter(|known| known.id != volume.id);
            *volumes = by_start(others.chain([&volume]).cloned().collect());
        });
        load.value().map(|_| Change::Volumes(serie_id)).into_iter().collect()
    }

    fn volume_deleted(&mut self, id: i64) -> Vec<Change> {
        let mut changes = Vec::new();
        for (&serie_id, load) in &mut self.volumes {
            let listed = |volumes: &[VolumeDto]| volumes.iter().any(|volume| volume.id == id);
            if load.value().is_some_and(|volumes| listed(volumes)) {
                changes.push(Change::Volumes(serie_id));
            }
            // The event does not say the serie: it may be one whose volumes are on their way.
            load.patch(move |volumes| *volumes = volumes.iter().filter(|volume| volume.id != id).cloned().collect());
        }
        changes
    }

    fn feature_modified(&mut self, feature: Feature) -> Vec<Change> {
        let (key, value) = (feature.key, feature.value);
        self.features.patch(move |features| {
            features.insert(key, value);
        });
        match (feature.key, feature.value) {
            // The series come with their credits or without: everything is loaded again, the features kept.
            (FeatureType::Persons, _) => {
                *self = Caches {
                    generation: self.generation + 1,
                    connected_before: self.connected_before,
                    features: self.features.take_value(),
                    ..Caches::default()
                };
                vec![Change::Features, Change::Resync]
            }
            (FeatureType::Volumes, false) => {
                let mut changes = vec![Change::Features];
                changes.extend(
                    self.volumes
                        .drain()
                        .filter(|(_, load)| load.value().is_some())
                        .map(|(serie_id, _)| Change::Volumes(serie_id)),
                );
                changes
            }
            (FeatureType::AutomaticIssues, false) => {
                self.automatic_chapter_issues.forget();
                self.automatic_serie_issues.forget();
                vec![Change::Features, Change::Issues]
            }
            (FeatureType::ReportedIssues, false) => {
                self.reported_chapter_issues.forget();
                self.reported_serie_issues.forget();
                self.chapter_problems.forget();
                self.serie_problems.forget();
                vec![Change::Features, Change::Issues]
            }
            _ => vec![Change::Features],
        }
    }

    fn chapter_changed(&mut self, chapter: ChapterDto) -> Vec<Change> {
        let serie_id = chapter.serie_id;
        if let Some(load) = self.issue_chapters.get_mut(&chapter.id) {
            let chapter = Rc::new(chapter.clone());
            load.patch(move |known| *known = chapter.clone());
        }
        // Not asked yet: it comes with the load.
        if let Some(load) = self.chapters.get_mut(&serie_id) {
            load.patch(move |chapters| {
                let others = chapters.iter().filter(|known| known.id != chapter.id);
                *chapters = by_number(others.chain([&chapter]).cloned().collect());
            });
            self.index_chapters(serie_id);
        }
        vec![Change::Chapters(serie_id)]
    }

    fn chapter_removed(&mut self, id: i64) -> Vec<Change> {
        self.reads.remove(&id);
        self.issue_chapters.remove(&id);
        let serie_id = self.chapter_series.remove(&id);
        // The event does not say the serie: it may be one whose chapters are on their way.
        for (listed, load) in &mut self.chapters {
            if load.is_loading() || Some(*listed) == serie_id {
                load.patch(move |chapters| {
                    *chapters = chapters.iter().filter(|chapter| chapter.id != id).cloned().collect();
                });
            }
        }
        vec![serie_id.map_or(Change::UnknownChapterRemoved, Change::Chapters)]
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

    /// A reported issue created replaces the known one of its id; deleted ones go.
    fn reported_issue_changed(&mut self, event: Notification) -> Vec<Change> {
        match event {
            Notification::ReportedChapterIssueCreated(issue) => self.reported_chapter_issues.patch(move |items| {
                items.retain(|known| known.id != issue.id);
                items.push(issue.clone());
            }),
            Notification::ReportedChapterIssueDeleted(id) => {
                self.reported_chapter_issues
                    .patch(move |items| items.retain(|known| known.id != id));
            }
            Notification::ReportedSerieIssueCreated(issue) => self.reported_serie_issues.patch(move |items| {
                items.retain(|known| known.id != issue.id);
                items.push(issue.clone());
            }),
            Notification::ReportedSerieIssueDeleted(id) => {
                self.reported_serie_issues
                    .patch(move |items| items.retain(|known| known.id != id));
            }
            _ => return Vec::new(),
        }
        vec![Change::Issues]
    }

    /// Takes the chapters of a serie fetched. Not awaited any more (the serie is gone), they are not indexed.
    fn finish_chapters(&mut self, serie_id: i64, result: Result<Vec<ChapterDto>, ApiError>) -> Finish {
        let Some(load) = self.chapters.get_mut(&serie_id) else {
            return Finish::Dropped;
        };
        let finish = load.finish(result.map(by_number));
        self.index_chapters(serie_id);
        finish
    }

    /// Remembers the serie of its loaded chapters.
    fn index_chapters(&mut self, serie_id: i64) {
        let chapters = self
            .chapters
            .get(&serie_id)
            .and_then(Load::value)
            .into_iter()
            .flat_map(|c| c.iter());
        self.chapter_series
            .extend(chapters.map(|chapter| (chapter.id, serie_id)));
    }

    fn merge_reads(&mut self, reads: Vec<ReadDto>) {
        // A read pushed or deleted meanwhile is as new as the loaded one, or newer.
        for read in reads {
            self.reads.entry(read.chapter_id).or_insert(Some(read));
        }
    }

    /// Marks the chapters the chapter issues are about that are not known yet, and returns them.
    fn start_issue_chapters(&mut self) -> Vec<i64> {
        let ids = self.chapters_with_issues();
        ids.into_iter()
            .filter(|id| self.issue_chapters.entry(*id).or_default().start(false))
            .collect()
    }

    fn chapters_with_issues(&self) -> Vec<i64> {
        let automatic = self.automatic_chapter_issues.value().into_iter().flatten();
        let reported = self.reported_chapter_issues.value().into_iter().flatten();
        automatic
            .map(|issue| issue.chapter_id)
            .chain(reported.map(|issue| issue.chapter_id))
            .collect()
    }

    fn finish_issue_chapters(&mut self, asked: &[i64], result: Result<Vec<ChapterDto>, ApiError>) -> Finish {
        match result {
            Ok(chapters) => {
                for chapter in chapters {
                    if let Some(load) = self.issue_chapters.get_mut(&chapter.id) {
                        load.finish(Ok(Rc::new(chapter)));
                    }
                }
                // Those the server did not give are asked again next time.
                for id in asked {
                    if self.issue_chapters.get(id).is_some_and(Load::is_loading) {
                        self.issue_chapters.remove(id);
                    }
                }
                Finish::Done
            }
            Err(error) => {
                let key = error.key();
                for id in asked {
                    if let Some(load) = self.issue_chapters.get_mut(id) {
                        load.fail(&key);
                    }
                }
                Finish::Failed(error)
            }
        }
    }

    /// The lists of issues and problems the features turn on, together, and the chapters they are about: these only
    /// tell when they could not be had, the issues are shown without them.
    fn issues_stage(&self) -> Stage<()> {
        let features = match self.features.stage() {
            Stage::Ready(features) => features,
            Stage::Failed(key) => return Stage::Failed(key),
            Stage::Loading => return Stage::Loading,
        };
        let on = |feature| features.get(&feature) == Some(&true);
        let mut stage = Stage::Ready(());
        if on(FeatureType::AutomaticIssues) {
            let lists = (self.automatic_chapter_issues.stage()).and(self.automatic_serie_issues.stage());
            stage = stage.and(lists).map(|_| ());
        }
        if on(FeatureType::ReportedIssues) {
            let lists = (self.reported_chapter_issues.stage()).and(self.reported_serie_issues.stage());
            let problems = self.chapter_problems.stage().and(self.serie_problems.stage());
            stage = stage.and(lists.and(problems)).map(|_| ());
        }
        let failed = self.chapters_with_issues().iter().find_map(|id| {
            let stage = self.issue_chapters.get(id)?.stage().map(|_| ());
            matches!(stage, Stage::Failed(_)).then_some(stage)
        });
        stage.and(failed.unwrap_or(Stage::Ready(()))).map(|_| ())
    }
}

/// As the chapters of a serie are cached.
fn by_number(mut chapters: Vec<ChapterDto>) -> Rc<[ChapterDto]> {
    chapters.sort_by_key(|chapter| chapter.number);
    chapters.into()
}

/// As the volumes of a serie are cached.
fn by_start(mut volumes: Vec<VolumeDto>) -> Rc<[VolumeDto]> {
    volumes.sort_by_key(|volume| volume.start_index);
    volumes.into()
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

    fn load_age_ratings(&self, app: &Rc<App>, reload: bool) {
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

    fn load_my_ranks(&self, app: &Rc<App>, reload: bool) {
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

    fn ensure_catalog<T, F>(
        &self,
        app: &Rc<App>,
        domain: Domain,
        catalog: fn(&mut Caches) -> &mut Catalog<T>,
        id: fn(&T) -> i64,
        fetch: impl Fn(Arc<ManaxApi>) -> F + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<Vec<T>, ApiError>> + Send + 'static,
    {
        self.load(
            app,
            move |c| catalog(c).start(false),
            fetch,
            move |c, result| {
                let by_id = |items: Vec<T>| items.into_iter().map(|item| (id(&item), Rc::new(item))).collect();
                catalog(c).finish(result.map(by_id))
            },
            move |app, failure| {
                let change = match failure {
                    None => Change::Catalog(domain),
                    Some(key) => Change::CatalogFailed(domain, key),
                };
                app.store().dispatch(app, &[change]);
            },
        );
    }

    pub fn automatic_chapter_issues(&self) -> Option<Vec<IssueChapterAutomaticDto>> {
        self.caches.borrow().automatic_chapter_issues.value().cloned()
    }

    pub fn automatic_serie_issues(&self) -> Option<Vec<IssueSerieAutomaticDto>> {
        self.caches.borrow().automatic_serie_issues.value().cloned()
    }

    pub fn reported_chapter_issues(&self) -> Option<Vec<IssueChapterReportedDto>> {
        self.caches.borrow().reported_chapter_issues.value().cloned()
    }

    pub fn reported_serie_issues(&self) -> Option<Vec<IssueSerieReportedDto>> {
        self.caches.borrow().reported_serie_issues.value().cloned()
    }

    /// The problems a chapter can be reported for, by id, once loaded.
    pub fn chapter_problems(&self) -> Option<Vec<IssueReportedTypeDto>> {
        self.caches.borrow().chapter_problems.value().cloned()
    }

    /// The problems a serie can be reported for, by id, once loaded.
    pub fn serie_problems(&self) -> Option<Vec<IssueReportedTypeDto>> {
        self.caches.borrow().serie_problems.value().cloned()
    }

    /// Where the issues and problems the features turn on stand, all together.
    pub fn issues_stage(&self) -> Stage<()> {
        self.caches.borrow().issues_stage()
    }

    /// The issues of the loaded lists.
    pub fn issue_count(&self) -> usize {
        let caches = self.caches.borrow();
        caches.automatic_chapter_issues.value().map_or(0, Vec::len)
            + caches.automatic_serie_issues.value().map_or(0, Vec::len)
            + caches.reported_chapter_issues.value().map_or(0, Vec::len)
            + caches.reported_serie_issues.value().map_or(0, Vec::len)
    }

    /// A chapter some chapter issue is about, once fetched.
    pub fn issue_chapter(&self, id: i64) -> Option<Rc<ChapterDto>> {
        self.caches.borrow().issue_chapters.get(&id)?.value().cloned()
    }

    /// Loads the issues the user may read, as the features allow, and the chapters they are about; `Issues` or
    /// `IssuesFailed` follows each. The features must be loaded first.
    pub fn ensure_issues(&self, app: &Rc<App>) {
        if !self.allows(Permission::ReadAllIssues) {
            return;
        }
        if self.feature(FeatureType::AutomaticIssues) {
            self.load_issues(
                app,
                false,
                |c| &mut c.automatic_chapter_issues,
                |api| async move { api.automatic_chapter_issues().await },
            );
            self.load_issues(
                app,
                false,
                |c| &mut c.automatic_serie_issues,
                |api| async move { api.automatic_serie_issues().await },
            );
        }
        if self.feature(FeatureType::ReportedIssues) {
            self.load_issues(
                app,
                false,
                |c| &mut c.reported_chapter_issues,
                |api| async move { api.reported_chapter_issues().await },
            );
            self.load_issues(
                app,
                false,
                |c| &mut c.reported_serie_issues,
                |api| async move { api.reported_serie_issues().await },
            );
            self.ensure_problems(app);
        }
        // Those that could not be had are asked again.
        self.fetch_issue_chapters(app);
    }

    /// Loads the problems a chapter or a serie can be reported for, when the user may read them and the feature is
    /// on; `Issues` follows each.
    pub fn ensure_problems(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadAllIssues) || !self.feature(FeatureType::ReportedIssues) {
            return;
        }
        self.load_issues(
            app,
            false,
            |c| &mut c.chapter_problems,
            |api| async move { api.reported_chapter_issue_types().await },
        );
        self.load_issues(
            app,
            false,
            |c| &mut c.serie_problems,
            |api| async move { api.reported_serie_issue_types().await },
        );
    }

    fn load_issues<T, F>(
        &self,
        app: &Rc<App>,
        reload: bool,
        list: fn(&mut Caches) -> &mut IssueList<T>,
        fetch: impl Fn(Arc<ManaxApi>) -> F + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<Vec<T>, ApiError>> + Send + 'static,
    {
        self.load(
            app,
            move |c| list(c).start(reload),
            fetch,
            move |c, result| list(c).finish(result),
            |app, failure| {
                let store = app.store();
                store.dispatch(app, &[failure.map_or(Change::Issues, Change::IssuesFailed)]);
                store.fetch_issue_chapters(app);
            },
        );
    }

    /// Fetches the chapters the chapter issues are about that are not known yet; `Issues` or `IssuesFailed` follows.
    fn fetch_issue_chapters(&self, app: &Rc<App>) {
        // Marked only if `load` will fetch them.
        if app.api().is_none() {
            return;
        }
        let ids = self.caches.borrow_mut().start_issue_chapters();
        if ids.is_empty() {
            return;
        }
        let asked = ids.clone();
        self.load(
            app,
            |_| true,
            move |api| {
                let ids = ids.clone();
                async move { api.chapters(&ids).await }
            },
            move |c, result| c.finish_issue_chapters(&asked, result),
            |app, failure| {
                app.store()
                    .dispatch(app, &[failure.map_or(Change::Issues, Change::IssuesFailed)]);
            },
        );
    }

    /// The visible series, once loaded.
    pub fn series(&self) -> Option<Vec<Rc<SerieDto>>> {
        let caches = self.caches.borrow();
        caches.series.values()
    }

    pub fn series_stage(&self) -> Stage<Vec<Rc<SerieDto>>> {
        self.caches.borrow().series.list()
    }

    pub fn serie(&self, id: i64) -> Option<Rc<SerieDto>> {
        self.caches.borrow().series.value()?.get(&id).cloned()
    }

    /// The chapters of a serie by number, once loaded.
    pub fn chapters(&self, serie_id: i64) -> Option<Rc<[ChapterDto]>> {
        self.caches.borrow().chapters.get(&serie_id)?.value().cloned()
    }

    pub fn chapters_stage(&self, serie_id: i64) -> Stage<Rc<[ChapterDto]>> {
        let caches = self.caches.borrow();
        let load = caches.chapters.get(&serie_id);
        load.map_or(Stage::Loading, |load| load.stage().map(Rc::clone))
    }

    pub fn read(&self, chapter_id: i64) -> Option<ReadDto> {
        self.caches.borrow().reads.get(&chapter_id).cloned().flatten()
    }

    /// Whether `read` can be trusted for the chapters of a serie: its reads arrived, failed to, or may not be seen.
    pub fn reads_settled(&self, serie_id: i64) -> bool {
        !self.can(Permission::ReadChapterRead)
            || self
                .caches
                .borrow()
                .serie_reads
                .get(&serie_id)
                .is_some_and(Load::is_settled)
    }

    /// The volumes of a serie by first chapter, once loaded.
    pub fn volumes(&self, serie_id: i64) -> Option<Rc<[VolumeDto]>> {
        self.caches.borrow().volumes.get(&serie_id)?.value().cloned()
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

    /// Loads the volumes of a serie unless they are loaded or loading, when the user may read them; `Volumes` or
    /// `VolumesFailed` follows.
    pub fn ensure_volumes(&self, app: &Rc<App>, serie_id: i64) {
        if !self.allows(Permission::ReadVolumes) {
            return;
        }
        self.load(
            app,
            move |c| c.volumes.entry(serie_id).or_default().start(false),
            move |api| async move { api.serie_volumes(serie_id).await },
            move |c, result| c.volumes.entry(serie_id).or_default().finish(result.map(by_start)),
            move |app, failure| {
                let change = match failure {
                    None => Change::Volumes(serie_id),
                    Some(key) => Change::VolumesFailed(serie_id, key),
                };
                app.store().dispatch(app, &[change]);
            },
        );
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

    /// How far the user is in each serie they started, by serie, once loaded.
    pub fn progress(&self) -> Option<Rc<HashMap<i64, SerieProgressDto>>> {
        self.caches.borrow().progress.value().cloned()
    }

    /// Loads how far the user is in each serie unless loaded or loading, when they may read their reads and the
    /// chapters; `Progress` or `ProgressFailed` follows.
    pub fn ensure_progress(&self, app: &Rc<App>) {
        self.load_progress(app, false);
    }

    fn load_progress(&self, app: &Rc<App>, reload: bool) {
        if !self.allows_action(Action::ReadProgress) {
            return;
        }
        self.load(
            app,
            move |c| c.progress.start(reload),
            |api| async move { api.my_progress().await },
            |c, result| {
                let by_serie = |items: Vec<SerieProgressDto>| {
                    Rc::new(items.into_iter().map(|item| (item.serie_id, item)).collect())
                };
                c.progress.finish(result.map(by_serie))
            },
            |app, failure| {
                let change = failure.map_or(Change::Progress, Change::ProgressFailed);
                app.store().dispatch(app, &[change]);
            },
        );
    }

    /// Loads the series unless they are loaded or loading; `SeriesLoaded` or `SeriesFailed` follows.
    pub fn ensure_series(&self, app: &Rc<App>) {
        self.load(
            app,
            |c| c.series.start(false),
            |api| async move {
                let ids = api.serie_ids().await?;
                api.series(&ids).await
            },
            |c, result| {
                let by_id = |series: Vec<SerieDto>| series.into_iter().map(|s| (s.id, Rc::new(s))).collect();
                c.series.finish(result.map(by_id))
            },
            |app, failure| {
                let change = failure.map_or(Change::SeriesLoaded, Change::SeriesFailed);
                app.store().dispatch(app, &[change]);
            },
        );
    }

    /// Loads the chapters of a serie unless they are loaded or loading; `Chapters` or `ChaptersFailed` follows.
    pub fn ensure_chapters(&self, app: &Rc<App>, serie_id: i64) {
        self.load(
            app,
            move |c| c.chapters.entry(serie_id).or_default().start(false),
            move |api| async move {
                let ids = api.serie_chapter_ids(serie_id).await?;
                api.chapters(&ids).await
            },
            move |c, result| c.finish_chapters(serie_id, result),
            move |app, failure| {
                let change = match failure {
                    None => Change::Chapters(serie_id),
                    Some(key) => Change::ChaptersFailed(serie_id, key),
                };
                app.store().dispatch(app, &[change]);
            },
        );
    }

    /// Loads the reads of a serie unless they are loaded or loading, when the user may read them; `ReadsLoaded` or
    /// `ReadsFailed` follows.
    pub fn ensure_reads(&self, app: &Rc<App>, serie_id: i64) {
        if !self.can(Permission::ReadChapterRead) {
            return;
        }
        self.load(
            app,
            move |c| c.serie_reads.entry(serie_id).or_default().start(false),
            move |api| async move { api.serie_reads(serie_id).await },
            move |c, result| {
                let result = result.map(|reads| c.merge_reads(reads));
                c.serie_reads.entry(serie_id).or_default().finish(result)
            },
            move |app, failure| {
                let change = match failure {
                    None => Change::ReadsLoaded(serie_id),
                    Some(key) => Change::ReadsFailed(serie_id, key),
                };
                app.store().dispatch(app, &[change]);
            },
        );
    }

    fn apply(&self, app: &Rc<App>, event: Notification) {
        let kind = event.kind();
        let (changes, effects) = self.caches.borrow_mut().apply(event);
        if changes.contains(&Change::Resync) {
            tracing::info!("push channel back; reloading");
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
                session.failed(&error);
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use manax_library::api::ApiError;
    use manax_library::dto::chapter::ChapterDto;
    use manax_library::dto::read::ReadDto;
    use manax_library::dto::serie::SerieDto;
    use manax_library::dto::volume::VolumeDto;
    use manax_library::notification::Notification;

    use super::{Caches, Change, Domain, Effect, Finish, IssueKind, Load, Notice, Stage, Uploads};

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

    fn changes(caches: &mut Caches, event: Notification) -> Vec<Change> {
        caches.apply(event).0
    }

    fn effects(event: Notification) -> Vec<Effect> {
        Caches::default().apply(event).1
    }

    fn loaded() -> Caches {
        let mut caches = Caches {
            series: Load::loaded([serie(1, "A"), serie(2, "B")].map(|s| (s.id, s.into())).into()),
            ..Caches::default()
        };
        caches.chapters.entry(1).or_default().start(false);
        caches.finish_chapters(1, Ok(vec![chapter(12, 1, 2), chapter(11, 1, 1)]));
        caches
    }

    fn numbers(caches: &Caches, serie_id: i64) -> Vec<i64> {
        caches.chapters[&serie_id]
            .value()
            .unwrap()
            .iter()
            .map(|chapter| chapter.id)
            .collect()
    }

    #[test]
    fn a_renamed_serie_replaces_the_cached_one() {
        let mut caches = loaded();
        let changes = changes(&mut caches, Notification::SerieUpdated(Box::new(serie(2, "Renamed"))));
        assert_eq!(changes, [Change::Serie(2)]);
        let series = caches.series.value().unwrap();
        assert_eq!(series[&2].title, "Renamed");
    }

    #[test]
    fn an_unknown_serie_becomes_visible() {
        let mut caches = loaded();
        changes(&mut caches, Notification::SerieUpdated(Box::new(serie(3, "C"))));
        let series = caches.series.value().unwrap();
        assert!(series.contains_key(&3));
    }

    #[test]
    fn series_not_loaded_stay_unloaded() {
        let mut caches = Caches::default();
        assert_eq!(
            changes(&mut caches, Notification::SerieCreated(Box::new(serie(3, "C")))),
            [Change::Serie(3)]
        );
        assert!(caches.series.value().is_none());
    }

    #[test]
    fn a_deleted_serie_takes_its_chapters() {
        let mut caches = loaded();
        assert_eq!(
            changes(&mut caches, Notification::SerieDeleted(1)),
            [Change::SerieRemoved(1)]
        );
        assert!(!caches.chapters.contains_key(&1));
        assert!(caches.chapter_series.is_empty());
    }

    #[test]
    fn chapters_stay_by_number() {
        let mut caches = loaded();
        assert_eq!(numbers(&caches, 1), [11, 12]);
        changes(&mut caches, Notification::ChapterAdded(chapter(13, 1, 0)));
        assert_eq!(numbers(&caches, 1), [13, 11, 12]);
        changes(&mut caches, Notification::ChapterUpdated(chapter(13, 1, 5)));
        assert_eq!(numbers(&caches, 1), [11, 12, 13]);
        assert_eq!(
            changes(&mut caches, Notification::ChapterRemoved(11)),
            [Change::Chapters(1)]
        );
        assert_eq!(numbers(&caches, 1), [12, 13]);
    }

    #[test]
    fn chapters_of_a_serie_not_loaded_wait_for_the_load() {
        let mut caches = loaded();
        assert_eq!(
            changes(&mut caches, Notification::ChapterAdded(chapter(21, 2, 1))),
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
        assert_eq!(
            changes(&mut caches, Notification::ReadCreated(read)),
            [Change::Read(11)]
        );
        assert_eq!(caches.reads[&11].as_ref().unwrap().page, 3);
        assert_eq!(changes(&mut caches, Notification::ReadDeleted(11)), [Change::Read(11)]);
        assert!(caches.reads[&11].is_none());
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
        let ids = |caches: &Caches| {
            caches.volumes[&1]
                .value()
                .unwrap()
                .iter()
                .map(|v| v.id)
                .collect::<Vec<_>>()
        };
        let mut caches = Caches::default();
        assert!(changes(&mut caches, Notification::VolumeCreated(volume(1, 1))).is_empty());

        caches.volumes.insert(1, Load::loaded(vec![volume(2, 5)].into()));
        assert_eq!(
            changes(&mut caches, Notification::VolumeCreated(volume(1, 1))),
            [Change::Volumes(1)]
        );
        assert_eq!(ids(&caches), [1, 2]);
        changes(&mut caches, Notification::VolumeUpdated(volume(1, 9)));
        assert_eq!(ids(&caches), [2, 1]);
        assert_eq!(
            changes(&mut caches, Notification::VolumeDeleted(2)),
            [Change::Volumes(1)]
        );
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
        changes(&mut caches, Notification::LibraryCreated(library(1, "Manga")));
        assert!(
            caches.libraries.values().is_none(),
            "not loaded: it comes with the load"
        );

        caches.libraries = Load::loaded(Default::default());
        assert_eq!(
            changes(&mut caches, Notification::LibraryCreated(library(1, "Manga"))),
            [Change::Catalog(Domain::Libraries)]
        );
        changes(&mut caches, Notification::LibraryUpdated(library(1, "Comics")));
        assert_eq!(caches.libraries.values().unwrap()[0].name, "Comics");
        changes(&mut caches, Notification::LibraryDeleted(1));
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
            changes(&mut caches, Notification::ReportedChapterIssueCreated(issue(1))),
            [Change::Issues]
        );
        assert!(
            caches.reported_chapter_issues.value().is_none(),
            "not loaded: it comes with the load"
        );

        caches.reported_chapter_issues = Load::loaded(Default::default());
        changes(&mut caches, Notification::ReportedChapterIssueCreated(issue(1)));
        changes(&mut caches, Notification::ReportedChapterIssueCreated(issue(1)));
        changes(&mut caches, Notification::ReportedChapterIssueCreated(issue(2)));
        assert_eq!(caches.reported_chapter_issues.value().unwrap().len(), 2);
        assert_eq!(
            changes(&mut caches, Notification::ReportedChapterIssueDeleted(1)),
            [Change::Issues]
        );
        assert_eq!(caches.reported_chapter_issues.value().unwrap()[0].id, 2);
    }

    #[test]
    fn turning_persons_on_or_off_reloads_everything_but_the_features() {
        use manax_library::dto::feature::{Feature, FeatureType};
        let mut caches = Caches {
            connected_before: true,
            features: Load::loaded(std::collections::HashMap::from([
                (FeatureType::Persons, true),
                (FeatureType::Ranks, true),
            ])),
            ..Caches::default()
        };
        caches.volumes.insert(1, Load::loaded(std::rc::Rc::from(Vec::new())));
        let generation = caches.generation;
        let off = Notification::FeatureModified(Feature {
            key: FeatureType::Persons,
            value: false,
        });
        assert_eq!(changes(&mut caches, off), [Change::Features, Change::Resync]);
        assert!(caches.volumes.is_empty());
        assert_eq!(caches.generation, generation + 1);
        assert!(caches.connected_before);
        let features = caches.features.value().unwrap();
        assert!(!features[&FeatureType::Persons]);
        assert!(features[&FeatureType::Ranks]);
    }

    #[test]
    fn turning_volumes_off_forgets_them() {
        use manax_library::dto::feature::{Feature, FeatureType};
        let mut caches = Caches::default();
        caches.volumes.insert(4, Load::loaded(std::rc::Rc::from(Vec::new())));
        caches.volumes.entry(5).or_default().start(false);
        let off = Notification::FeatureModified(Feature {
            key: FeatureType::Volumes,
            value: false,
        });
        assert_eq!(changes(&mut caches, off), [Change::Features, Change::Volumes(4)]);
        assert!(caches.volumes.is_empty());
    }

    #[test]
    fn a_feature_turned_off_forgets_its_issues() {
        let mut caches = Caches {
            automatic_serie_issues: Load::loaded(Default::default()),
            chapter_problems: Load::loaded(Default::default()),
            ..Caches::default()
        };
        let off = |key| Notification::FeatureModified(manax_library::dto::feature::Feature { key, value: false });
        use manax_library::dto::feature::FeatureType;
        assert_eq!(
            changes(&mut caches, off(FeatureType::AutomaticIssues)),
            [Change::Features, Change::Issues]
        );
        assert!(caches.automatic_serie_issues.value().is_none());
        assert!(caches.chapter_problems.value().is_some());
        changes(&mut caches, off(FeatureType::ReportedIssues));
        assert!(caches.chapter_problems.value().is_none());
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

        let mut caches = Caches {
            tags: Load::loaded(Default::default()),
            persons: Load::loaded(Default::default()),
            person_roles: Load::loaded(Default::default()),
            users: Load::loaded(Default::default()),
            ranks: Load::loaded(Default::default()),
            ..Caches::default()
        };

        let created = [
            (Notification::TagCreated(tag(1)), Domain::Tags),
            (Notification::PersonCreated(person(1)), Domain::Persons),
            (Notification::PersonRoleCreated(role(1)), Domain::PersonRoles),
            (Notification::UserCreated(user(1)), Domain::Users),
            (Notification::RankCreated(rank(1)), Domain::Ranks),
        ];
        for (event, domain) in created {
            assert_eq!(changes(&mut caches, event), [Change::Catalog(domain)]);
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
            assert_eq!(changes(&mut caches, event), [Change::Catalog(domain)]);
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
            assert_eq!(changes(&mut caches, event), [Change::Catalog(domain)]);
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
            changes(&mut caches, Notification::ReportedSerieIssueCreated(issue(1))),
            [Change::Issues]
        );
        assert!(caches.reported_serie_issues.value().is_none());

        caches.reported_serie_issues = Load::loaded(Default::default());
        changes(&mut caches, Notification::ReportedSerieIssueCreated(issue(1)));
        changes(&mut caches, Notification::ReportedSerieIssueCreated(issue(1)));
        changes(&mut caches, Notification::ReportedSerieIssueCreated(issue(2)));
        assert_eq!(caches.reported_serie_issues.value().unwrap().len(), 2);
        assert_eq!(
            changes(&mut caches, Notification::ReportedSerieIssueDeleted(1)),
            [Change::Issues]
        );
        assert_eq!(caches.reported_serie_issues.value().unwrap()[0].id, 2);
        assert!(caches.reported_chapter_issues.value().is_none());
    }

    #[test]
    fn images_age_ratings_and_save_points_only_report() {
        use manax_library::dto::save_point::SavePointDeletionDto;
        let mut caches = loaded();
        assert_eq!(
            changes(&mut caches, Notification::PosterUpdated(1)),
            [Change::Poster(1)]
        );
        assert_eq!(
            changes(&mut caches, Notification::BannerUpdated(2)),
            [Change::Banner(2)]
        );
        assert_eq!(
            changes(&mut caches, Notification::PersonPosterUpdated(3)),
            [Change::PersonPoster(3)]
        );
        assert_eq!(
            caches.apply(Notification::AgeRatingDeleted(1)),
            (Vec::new(), vec![Effect::ReloadAgeRatings])
        );
        let age_rating = || manax_library::dto::age_rating::AgeRatingDto {
            id: 1,
            name: "All".into(),
            value: 0,
        };
        assert_eq!(
            caches.apply(Notification::AgeRatingCreated(age_rating())),
            (Vec::new(), vec![Effect::ReloadAgeRatings])
        );
        assert_eq!(
            caches.apply(Notification::AgeRatingUpdated(age_rating())),
            (Vec::new(), vec![Effect::ReloadAgeRatings])
        );
        let deletion = || SavePointDeletionDto {
            save_point_id: 1,
            path: String::new(),
            moved_series: 0,
            total_series: 0,
        };
        assert_eq!(
            changes(&mut caches, Notification::SavePointDeleted(deletion())),
            [Change::SavePoints]
        );
        assert!(changes(&mut caches, Notification::SavePointDeletionProgress(deletion())).is_empty());
        assert!(changes(&mut caches, Notification::PermissionModified(Vec::new())).is_empty());
        assert!(caches.series.value().is_some());
        assert_eq!(numbers(&caches, 1), [11, 12]);
    }

    #[test]
    fn a_deleted_serie_forgets_what_hangs_on_it() {
        let mut caches = loaded();
        caches.reads.insert(
            11,
            serde_json::from_value::<Option<ReadDto>>(serde_json::json!({
                "chapterId": 11, "page": 1, "date": "2026-12-09T10:20:30Z", "userId": 1
            }))
            .unwrap(),
        );
        caches.serie_reads.insert(1, Load::loaded(()));
        caches.volumes.insert(1, Load::loaded(std::rc::Rc::from(Vec::new())));
        caches.volumes.insert(2, Load::loaded(std::rc::Rc::from(Vec::new())));
        changes(&mut caches, Notification::SerieDeleted(1));
        assert!(caches.reads.is_empty());
        assert!(!caches.serie_reads.contains_key(&1));
        assert!(!caches.volumes.contains_key(&1));
        assert!(caches.volumes.contains_key(&2));
        let series = caches.series.value().unwrap();
        assert!(!series.contains_key(&1) && series.contains_key(&2));
    }

    #[test]
    fn a_volume_deleted_but_unknown_changes_nothing() {
        let mut caches = Caches::default();
        assert!(changes(&mut caches, Notification::VolumeDeleted(9)).is_empty());
    }

    #[test]
    fn a_removed_chapter_leaves_the_issue_chapters_and_reads() {
        let mut caches = loaded();
        caches
            .issue_chapters
            .insert(11, Load::loaded(std::rc::Rc::new(chapter(11, 1, 1))));
        caches
            .issue_chapters
            .insert(99, Load::loaded(std::rc::Rc::new(chapter(99, 9, 1))));
        assert_eq!(
            changes(&mut caches, Notification::ChapterRemoved(11)),
            [Change::Chapters(1)]
        );
        assert!(!caches.issue_chapters.contains_key(&11));
        assert!(!caches.chapter_series.contains_key(&11));
        assert_eq!(
            changes(&mut caches, Notification::ChapterRemoved(99)),
            [Change::UnknownChapterRemoved]
        );
        assert!(caches.issue_chapters.is_empty());
    }

    #[test]
    fn an_updated_chapter_refreshes_the_issue_chapter() {
        let mut caches = loaded();
        caches
            .issue_chapters
            .insert(11, Load::loaded(std::rc::Rc::new(chapter(11, 1, 1))));
        changes(&mut caches, Notification::ChapterUpdated(chapter(11, 1, 7)));
        assert_eq!(caches.issue_chapters[&11].value().unwrap().number, 7);
        assert!(!caches.issue_chapters.contains_key(&12), "only the known ones");
    }

    #[test]
    fn a_feature_changed_is_kept_once_loaded() {
        use manax_library::dto::feature::{Feature, FeatureType};
        let event = |key, value| Notification::FeatureModified(Feature { key, value });
        let mut caches = Caches::default();
        assert_eq!(
            changes(&mut caches, event(FeatureType::Ranks, true)),
            [Change::Features]
        );
        assert!(caches.features.value().is_none(), "not loaded: it comes with the load");

        caches.features = Load::loaded(Default::default());
        assert_eq!(
            changes(&mut caches, event(FeatureType::Ranks, true)),
            [Change::Features]
        );
        assert!(caches.features.value().unwrap()[&FeatureType::Ranks]);
        assert_eq!(
            changes(&mut caches, event(FeatureType::Volumes, true)),
            [Change::Features]
        );
        assert_eq!(
            changes(&mut caches, event(FeatureType::AutomaticIssues, true)),
            [Change::Features]
        );
        assert_eq!(
            changes(&mut caches, event(FeatureType::ReportedIssues, true)),
            [Change::Features]
        );
    }

    #[test]
    fn a_catalog_is_loading_failed_or_ready() {
        let mut caches = Caches::default();
        assert_eq!(caches.tags.list(), Stage::Loading);
        caches.tags.start(false);
        caches.tags.finish(Err(ApiError::Unreachable));
        assert_eq!(caches.tags.list(), Stage::Failed("Unreachable".to_owned()));
        caches.ranks.start(false);
        caches.ranks.finish(Ok(HashMap::new()));
        assert_eq!(caches.ranks.list(), Stage::Ready(Vec::new()));
        assert!(matches!(caches.persons.list(), Stage::Loading));
        assert!(matches!(caches.users.list(), Stage::Loading));
    }

    #[test]
    fn only_a_reconnection_forgets_everything() {
        let mut caches = loaded();
        assert!(changes(&mut caches, Notification::Connected).is_empty());
        assert!(caches.series.value().is_some());
        let generation = caches.generation;

        assert_eq!(changes(&mut caches, Notification::Connected), [Change::Resync]);
        assert!(caches.series.value().is_none());
        assert!(caches.chapters.is_empty());
        assert!(caches.generation > generation);
        assert_eq!(changes(&mut caches, Notification::Connected), [Change::Resync]);
    }

    #[test]
    fn reads_and_chapters_reload_the_progress() {
        let read: ReadDto = serde_json::from_value(serde_json::json!({
            "chapterId": 11, "page": 3, "date": "2026-12-09T10:20:30Z", "userId": 1
        }))
        .unwrap();
        for event in [
            Notification::ReadCreated(read),
            Notification::ReadDeleted(11),
            Notification::ChapterUpdated(chapter(11, 1, 1)),
            Notification::ChapterRemoved(11),
        ] {
            assert_eq!(effects(event), [Effect::ReloadProgress]);
        }
        assert_eq!(
            effects(Notification::ChapterAdded(chapter(11, 1, 4))),
            [
                Effect::Uploads(Uploads::Added { serie_id: 1, number: 4 }),
                Effect::ReloadProgress
            ]
        );
    }

    #[test]
    fn issue_events_say_what_to_fetch() {
        use manax_library::dto::issue::{IssueChapterAutomaticType, IssueSerieAutomaticType};
        let automatic_serie = Notification::AutomaticSerieIssuesChanged(IssueSerieAutomaticType::PosterMissing);
        assert_eq!(effects(automatic_serie), [Effect::ReloadIssues(IssueKind::Serie)]);
        let automatic_chapter = Notification::AutomaticChapterIssuesChanged(IssueChapterAutomaticType::ImageTooSmall);
        assert_eq!(effects(automatic_chapter), [Effect::ReloadIssues(IssueKind::Chapter)]);
        let reported = serde_json::from_value(serde_json::json!({
            "id": 1, "createdAt": "2026-12-09T10:20:30Z", "userId": null, "chapterId": 5, "problemId": 1
        }))
        .unwrap();
        assert_eq!(
            effects(Notification::ReportedChapterIssueCreated(reported)),
            [Effect::FetchIssueChapters]
        );
        assert!(effects(Notification::ReportedChapterIssueDeleted(1)).is_empty());
    }

    #[test]
    fn permissions_connections_and_deletions_are_effects() {
        use manax_library::dto::save_point::SavePointDeletionDto;
        assert_eq!(
            effects(Notification::PermissionModified(Vec::new())),
            [Effect::Permissions(Vec::new())]
        );
        assert_eq!(
            effects(Notification::Connected),
            [
                Effect::Notice(Notice::CatchUp),
                Effect::Uploads(Uploads::ForgetUploaded)
            ]
        );
        let deletion = || SavePointDeletionDto {
            save_point_id: 1,
            path: String::new(),
            moved_series: 0,
            total_series: 0,
        };
        assert_eq!(
            effects(Notification::SavePointDeletionFailed(deletion())),
            [Effect::Notice(Notice::DeletionEnded {
                deletion: deletion(),
                failed: true
            })]
        );
    }

    fn given(ranks: &[(i64, i64)]) -> Caches {
        Caches {
            my_ranks: Load::loaded(ranks.iter().copied().collect()),
            ..Caches::default()
        }
    }

    #[test]
    fn a_rank_given_reaches_every_reader() {
        let mut caches = given(&[(1, 10)]);
        assert_eq!(caches.give_rank(1, Some(11)), Some(Some(10)));
        assert_eq!(caches.give_rank(2, Some(10)), Some(None));
        assert_eq!(caches.give_rank(1, None), Some(Some(11)));
        let ranks = caches.my_ranks.value().unwrap();
        assert_eq!(ranks.get(&1), None);
        assert_eq!(ranks.get(&2), Some(&10));
        assert_eq!(caches.my_ranks.stage(), Stage::Ready(&HashMap::from([(2, 10)])));
    }

    #[test]
    fn the_same_rank_changes_nothing() {
        let mut caches = given(&[(1, 10)]);
        assert_eq!(caches.give_rank(1, Some(10)), None);
        assert_eq!(caches.give_rank(2, None), None);
    }

    #[test]
    fn a_refused_move_is_put_back() {
        let mut caches = given(&[(1, 10)]);
        let before = caches.give_rank(1, Some(11)).unwrap();
        assert!(caches.restore_rank(1, Some(11), before));
        assert_eq!(caches.my_ranks.value().unwrap().get(&1), Some(&10));

        let before = caches.give_rank(2, Some(10)).unwrap();
        assert!(caches.restore_rank(2, Some(10), before));
        assert_eq!(caches.my_ranks.value().unwrap().get(&2), None);
    }

    #[test]
    fn a_refused_move_leaves_a_later_one() {
        let mut caches = given(&[(1, 10)]);
        let before = caches.give_rank(1, Some(11)).unwrap();
        caches.give_rank(1, Some(12));
        assert!(!caches.restore_rank(1, Some(11), before));
        assert_eq!(caches.my_ranks.value().unwrap().get(&1), Some(&12));
    }

    #[test]
    fn a_rank_given_before_the_load_ends_is_kept() {
        let mut caches = Caches::default();
        assert!(caches.my_ranks.start(false));
        caches.set_rank(1, Some(10));
        assert_eq!(
            caches.give_rank(2, Some(10)),
            None,
            "not sent before the ranks are known"
        );
        assert!(matches!(caches.my_ranks.finish(Ok(HashMap::new())), Finish::Done));
        assert_eq!(caches.my_ranks.value(), Some(&HashMap::from([(1, 10)])));
    }

    /// The server answers a load with what it read before the changes, which the events told meanwhile.
    #[test]
    fn events_during_a_first_load_are_not_lost() {
        let tag = |id: i64, name: &str| {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": name, "colorArgb": 0, "ageRatingId": null, "serieIds": []
            }))
            .unwrap()
        };
        let volume = |id: i64, start: u32| VolumeDto {
            id,
            serie_id: 1,
            start_index: start,
            end_index: start,
            title: String::new(),
        };
        let mut caches = Caches::default();
        caches.series.start(false);
        caches.tags.start(false);
        caches.chapters.entry(1).or_default().start(false);
        caches.volumes.entry(1).or_default().start(false);
        for event in [
            Notification::SerieUpdated(Box::new(serie(1, "Renamed"))),
            Notification::SerieDeleted(2),
            Notification::TagCreated(tag(3, "New")),
            Notification::TagDeleted(4),
            Notification::ChapterAdded(chapter(13, 1, 3)),
            Notification::ChapterRemoved(11),
            Notification::VolumeCreated(volume(6, 1)),
            Notification::VolumeDeleted(5),
        ] {
            caches.apply(event);
        }

        let series = [serie(1, "A"), serie(2, "B")].map(|s| (s.id, s.into())).into();
        caches.series.finish(Ok(series));
        caches.tags.finish(Ok([(4, std::rc::Rc::new(tag(4, "Old")))].into()));
        caches.finish_chapters(1, Ok(vec![chapter(11, 1, 1), chapter(12, 1, 2)]));
        let volumes = caches.volumes.get_mut(&1).unwrap();
        volumes.finish(Ok(vec![volume(5, 9)].into()));

        let series = caches.series.value().unwrap();
        assert_eq!((series.len(), series[&1].title.as_str()), (1, "Renamed"));
        assert_eq!(caches.tags.values().unwrap()[0].name, "New");
        assert_eq!(caches.tags.values().unwrap().len(), 1);
        assert_eq!(numbers(&caches, 1), [12, 13]);
        assert_eq!(caches.chapter_series, HashMap::from([(12, 1), (13, 1)]));
        let volumes = caches.volumes[&1].value().unwrap();
        assert_eq!(volumes.iter().map(|v| v.id).collect::<Vec<_>>(), [6]);
    }

    #[test]
    fn a_read_deleted_during_the_load_stays_deleted() {
        let read: ReadDto = serde_json::from_value(serde_json::json!({
            "chapterId": 11, "page": 3, "date": "2026-12-09T10:20:30Z", "userId": 1
        }))
        .unwrap();
        let mut caches = Caches::default();
        changes(&mut caches, Notification::ReadDeleted(11));
        caches.merge_reads(vec![read.clone()]);
        assert!(caches.reads[&11].is_none());
        changes(&mut caches, Notification::ReadCreated(read));
        assert!(caches.reads[&11].is_some());
    }

    #[test]
    fn the_issues_are_as_far_as_the_lists_turned_on() {
        use manax_library::dto::feature::FeatureType;
        let mut caches = Caches::default();
        assert_eq!(caches.issues_stage(), Stage::Loading);
        caches.features = Load::loaded(HashMap::from([(FeatureType::AutomaticIssues, true)]));
        caches.automatic_chapter_issues = Load::loaded(Vec::new());
        assert_eq!(caches.issues_stage(), Stage::Loading);

        caches.automatic_serie_issues.start(false);
        caches.automatic_serie_issues.finish(Err(ApiError::Timeout));
        assert_eq!(caches.issues_stage(), Stage::Failed("Timeout".to_owned()));
        caches.automatic_serie_issues.start(false);
        caches.automatic_serie_issues.finish(Ok(Vec::new()));
        assert_eq!(caches.issues_stage(), Stage::Ready(()), "the error goes with it");
    }

    #[test]
    fn chapters_of_issues_that_could_not_be_had_are_asked_again() {
        use manax_library::dto::feature::FeatureType;
        let issue = serde_json::from_value(serde_json::json!({
            "createdAt": "2026-12-09T10:20:30Z", "chapterId": 5, "problem": 0
        }))
        .unwrap();
        let mut caches = Caches {
            features: Load::loaded(HashMap::from([(FeatureType::AutomaticIssues, true)])),
            automatic_chapter_issues: Load::loaded(vec![issue]),
            automatic_serie_issues: Load::loaded(Vec::new()),
            ..Caches::default()
        };
        assert_eq!(caches.start_issue_chapters(), [5]);
        caches.finish_issue_chapters(&[5], Err(ApiError::Timeout));
        assert_eq!(caches.issues_stage(), Stage::Failed("Timeout".to_owned()));
        assert_eq!(caches.start_issue_chapters(), [5]);
        caches.finish_issue_chapters(&[5], Ok(vec![chapter(5, 1, 1)]));
        assert_eq!(caches.issues_stage(), Stage::Ready(()));
    }

    #[test]
    fn a_deleted_rank_loads_the_ranks_given_again() {
        assert_eq!(effects(Notification::RankDeleted(1)), [Effect::ReloadMyRanks]);
    }

    #[test]
    fn losing_the_channel_forgets_the_ranks_given() {
        let mut caches = given(&[(1, 10)]);
        caches.connected_before = true;
        assert_eq!(changes(&mut caches, Notification::Connected), [Change::Resync]);
        assert!(caches.my_ranks.value().is_none());
    }

    #[test]
    fn signing_out_forgets_the_ranks_given() {
        let store = super::Store {
            caches: given(&[(1, 10)]).into(),
            ..Default::default()
        };
        assert_eq!(store.my_rank(1), Some(10));
        store.clear();
        assert_eq!(store.my_rank(1), None);
        assert_eq!(store.my_rank_stage(), Stage::Loading);
    }
}
