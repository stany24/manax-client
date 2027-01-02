//! What the store keeps of the server, and how the events patch it: no loading here, so that it is tested alone.

use std::collections::HashMap;
use std::rc::Rc;

use manax_library::api::ApiError;
use manax_library::dto::age_rating::AgeRatingDto;
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::issue::{
    IssueChapterAutomaticDto, IssueChapterReportedDto, IssueReportedTypeDto, IssueSerieAutomaticDto,
    IssueSerieReportedDto,
};
use manax_library::dto::library::LibraryDto;
use manax_library::dto::person::PersonDto;
use manax_library::dto::person_role::PersonRoleDto;
use manax_library::dto::rank::RankDto;
use manax_library::dto::read::{ReadDto, SerieProgressDto};
use manax_library::dto::serie::SerieDto;
use manax_library::dto::tag::TagDto;
use manax_library::dto::user::UserDto;
use manax_library::dto::volume::VolumeDto;
use manax_library::notification::Notification;

use super::changes::{Change, Domain, Effect, IssueKind, Notice, Uploads};
use super::ordered::{Entry, Ordered};
use super::resource::{Finish, Load, Stage};

/// A list of issues or problems of the server: loaded as a whole, then patched.
pub(super) type IssueList<T> = Load<Vec<T>>;
/// A whole list of the server, in its order.
pub(super) type Catalog<T> = Load<Ordered<T>>;

impl<T: Entry + 'static> Load<Ordered<T>> {
    pub(super) fn upsert(&mut self, item: T) {
        let item = Rc::new(item);
        self.patch(move |items| items.insert(item.clone()));
    }

    pub(super) fn remove(&mut self, id: i64) {
        self.patch(move |items| items.remove(id));
    }

    pub(super) fn get(&self, id: i64) -> Option<Rc<T>> {
        self.value()?.get(id).cloned()
    }

    pub(super) fn values(&self) -> Option<Vec<Rc<T>>> {
        self.value().map(Ordered::to_vec)
    }

    pub(super) fn list(&self) -> Stage<Vec<Rc<T>>> {
        self.stage().map(Ordered::to_vec)
    }
}

/// The caches, without the loading and the subscribers, so the events can be tested alone.
#[derive(Default)]
pub struct Caches {
    pub(super) series: Catalog<SerieDto>,
    /// By serie, in the order they are read.
    pub(super) chapters: HashMap<i64, Load<Rc<[ChapterDto]>>>,
    /// The serie of each chapter in `chapters`.
    pub(super) chapter_series: HashMap<i64, i64>,
    /// By serie, by first chapter.
    pub(super) volumes: HashMap<i64, Load<Rc<[VolumeDto]>>>,
    pub(super) features: Load<HashMap<FeatureType, bool>>,
    pub(super) libraries: Catalog<LibraryDto>,
    pub(super) tags: Catalog<TagDto>,
    pub(super) persons: Catalog<PersonDto>,
    pub(super) person_roles: Catalog<PersonRoleDto>,
    pub(super) users: Catalog<UserDto>,
    pub(super) ranks: Catalog<RankDto>,
    /// The rank the user gave each serie, by serie.
    pub(super) my_ranks: Load<HashMap<i64, i64>>,
    /// Lowest first.
    pub(super) age_ratings: Load<Rc<[AgeRatingDto]>>,
    pub(super) automatic_chapter_issues: IssueList<IssueChapterAutomaticDto>,
    pub(super) automatic_serie_issues: IssueList<IssueSerieAutomaticDto>,
    pub(super) reported_chapter_issues: IssueList<IssueChapterReportedDto>,
    pub(super) reported_serie_issues: IssueList<IssueSerieReportedDto>,
    pub(super) chapter_problems: IssueList<IssueReportedTypeDto>,
    pub(super) serie_problems: IssueList<IssueReportedTypeDto>,
    /// The chapters the chapter issues are about, whatever their serie.
    pub(super) issue_chapters: HashMap<i64, Load<Rc<ChapterDto>>>,
    /// By chapter. `None` for a read deleted: the loads in flight may still bring it.
    pub(super) reads: HashMap<i64, Option<ReadDto>>,
    /// The loads of `reads`, by serie.
    pub(super) serie_reads: HashMap<i64, Load<()>>,
    /// By serie, the series the user started.
    pub(super) progress: Load<Rc<HashMap<i64, SerieProgressDto>>>,
    /// Moves when everything is forgotten, so loads started before are dropped.
    pub(super) generation: u64,
    /// The first `Connected` of a session follows the first loads: nothing was missed yet.
    pub(super) connected_before: bool,
    /// A page asked for the catalogs: the persons and their roles load once the `Persons` feature is known to be on.
    pub(super) catalogs_wanted: bool,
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
                effects.extend(chapter.number.map(|number| {
                    Effect::Uploads(Uploads::Added {
                        serie_id: chapter.serie_id,
                        number,
                    })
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
            Notification::ReadsChanged(series) => {
                effects.push(Effect::ReloadProgress);
                self.reads_changed(&series, &mut effects)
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
    pub(super) fn connected(&mut self) -> Vec<Change> {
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
    pub(super) fn give_rank(&mut self, serie_id: i64, rank: Option<i64>) -> Option<Option<i64>> {
        let before = self.my_ranks.value()?.get(&serie_id).copied();
        if before == rank {
            return None;
        }
        self.set_rank(serie_id, rank);
        Some(before)
    }

    pub(super) fn set_rank(&mut self, serie_id: i64, rank: Option<i64>) {
        self.my_ranks.patch(move |given| {
            match rank {
                Some(rank_id) => given.insert(serie_id, rank_id),
                None => given.remove(&serie_id),
            };
        });
    }

    /// Puts back what `give_rank` replaced, unless the serie was given another rank meanwhile. Whether it did.
    pub(super) fn restore_rank(&mut self, serie_id: i64, given: Option<i64>, before: Option<i64>) -> bool {
        let Some(ranks) = self.my_ranks.value() else {
            return false;
        };
        if ranks.get(&serie_id).copied() != given {
            return false;
        }
        self.give_rank(serie_id, before).is_some()
    }

    pub(super) fn serie_changed(&mut self, serie: SerieDto) -> Vec<Change> {
        let id = serie.id;
        // An unknown serie may have just become visible (its age rating was lowered): it is added too.
        self.series.upsert(serie);
        vec![Change::Serie(id)]
    }

    pub(super) fn serie_deleted(&mut self, id: i64) -> Vec<Change> {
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

    pub(super) fn volume_changed(&mut self, volume: VolumeDto) -> Vec<Change> {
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

    pub(super) fn volume_deleted(&mut self, id: i64) -> Vec<Change> {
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

    pub(super) fn feature_modified(&mut self, feature: Feature) -> Vec<Change> {
        let (key, value) = (feature.key, feature.value);
        self.features.patch(move |features| {
            features.insert(key, value);
        });
        match (feature.key, feature.value) {
            // The series come with their credits or without, and with their special chapters counted or not: everything is
            // loaded again, the features kept.
            (FeatureType::Persons | FeatureType::SpecialChapters, _) => {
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

    pub(super) fn chapter_changed(&mut self, chapter: ChapterDto) -> Vec<Change> {
        let serie_id = chapter.serie_id;
        if let Some(load) = self.issue_chapters.get_mut(&chapter.id) {
            let chapter = Rc::new(chapter.clone());
            load.patch(move |known| *known = chapter.clone());
        }
        // Not asked yet: it comes with the load.
        if let Some(load) = self.chapters.get_mut(&serie_id) {
            load.patch(move |chapters| {
                let others = chapters.iter().filter(|known| known.id != chapter.id);
                *chapters = by_place(others.chain([&chapter]).cloned().collect());
            });
            self.index_chapters(serie_id);
        }
        vec![Change::Chapters(serie_id)]
    }

    pub(super) fn chapter_removed(&mut self, id: i64) -> Vec<Change> {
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
    pub(super) fn catalog_changed(&mut self, event: Notification) -> Vec<Change> {
        let domain = match event {
            Notification::LibraryCreated(library) | Notification::LibraryUpdated(library) => {
                self.libraries.upsert(library);
                Domain::Libraries
            }
            Notification::LibraryDeleted(id) => {
                self.libraries.remove(id);
                Domain::Libraries
            }
            Notification::TagCreated(tag) | Notification::TagUpdated(tag) => {
                self.tags.upsert(tag);
                Domain::Tags
            }
            Notification::TagDeleted(id) => {
                self.tags.remove(id);
                Domain::Tags
            }
            Notification::PersonCreated(person) | Notification::PersonUpdated(person) => {
                self.persons.upsert(person);
                Domain::Persons
            }
            Notification::PersonDeleted(id) => {
                self.persons.remove(id);
                Domain::Persons
            }
            Notification::PersonRoleCreated(role) | Notification::PersonRoleUpdated(role) => {
                self.person_roles.upsert(role);
                Domain::PersonRoles
            }
            Notification::PersonRoleDeleted(id) => {
                self.person_roles.remove(id);
                Domain::PersonRoles
            }
            Notification::UserCreated(user) | Notification::UserUpdated(user) => {
                self.users.upsert(user);
                Domain::Users
            }
            Notification::UserDeleted(id) => {
                self.users.remove(id);
                Domain::Users
            }
            Notification::RankCreated(rank) | Notification::RankUpdated(rank) => {
                self.ranks.upsert(rank);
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
    pub(super) fn reported_issue_changed(&mut self, event: Notification) -> Vec<Change> {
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
    pub(super) fn finish_chapters(&mut self, serie_id: i64, result: Result<Vec<ChapterDto>, ApiError>) -> Finish {
        let Some(load) = self.chapters.get_mut(&serie_id) else {
            return Finish::Dropped;
        };
        let finish = load.finish(result.map(by_place));
        self.index_chapters(serie_id);
        finish
    }

    /// Remembers the serie of its loaded chapters.
    pub(super) fn index_chapters(&mut self, serie_id: i64) {
        let chapters = self
            .chapters
            .get(&serie_id)
            .and_then(Load::value)
            .into_iter()
            .flat_map(|c| c.iter());
        self.chapter_series
            .extend(chapters.map(|chapter| (chapter.id, serie_id)));
    }

    /// Forgets the reads of these series, and asks again for those asked before.
    fn reads_changed(&mut self, series: &[i64], effects: &mut Vec<Effect>) -> Vec<Change> {
        for serie_id in series {
            if let Some(chapters) = self.chapters.get(serie_id).and_then(Load::value) {
                for chapter in chapters.iter() {
                    self.reads.remove(&chapter.id);
                }
            }
            if self.serie_reads.contains_key(serie_id) {
                effects.push(Effect::ReloadReads(*serie_id));
            }
        }
        vec![Change::Reads]
    }

    /// Takes the reads of a serie as answered, unless they changed since they were asked: another answer follows.
    pub(super) fn serie_reads_answered(&mut self, serie_id: i64, result: Result<Vec<ReadDto>, ApiError>) -> Finish {
        let overtaken = self.serie_reads.get(&serie_id).is_some_and(Load::is_stale);
        let result = result.map(|reads| {
            if !overtaken {
                self.merge_reads(reads);
            }
        });
        self.serie_reads.entry(serie_id).or_default().finish(result)
    }

    pub(super) fn merge_reads(&mut self, reads: Vec<ReadDto>) {
        // A read pushed or deleted meanwhile is as new as the loaded one, or newer.
        for read in reads {
            self.reads.entry(read.chapter_id).or_insert(Some(read));
        }
    }

    /// Marks the chapters the chapter issues are about that are not known yet, and returns them.
    pub(super) fn start_issue_chapters(&mut self) -> Vec<i64> {
        let ids = self.chapters_with_issues();
        ids.into_iter()
            .filter(|id| self.issue_chapters.entry(*id).or_default().start(false))
            .collect()
    }

    pub(super) fn chapters_with_issues(&self) -> Vec<i64> {
        let automatic = self.automatic_chapter_issues.value().into_iter().flatten();
        let reported = self.reported_chapter_issues.value().into_iter().flatten();
        automatic
            .map(|issue| issue.chapter_id)
            .chain(reported.map(|issue| issue.chapter_id))
            .collect()
    }

    pub(super) fn finish_issue_chapters(&mut self, asked: &[i64], result: Result<Vec<ChapterDto>, ApiError>) -> Finish {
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
    pub(super) fn issues_stage(&self) -> Stage<()> {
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
pub(super) fn by_place(mut chapters: Vec<ChapterDto>) -> Rc<[ChapterDto]> {
    chapters.sort_by_key(ChapterDto::place);
    chapters.into()
}

/// As the volumes of a serie are cached.
pub(super) fn by_start(mut volumes: Vec<VolumeDto>) -> Rc<[VolumeDto]> {
    volumes.sort_by_key(|volume| volume.start_index);
    volumes.into()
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

    use super::super::ordered::Ordered;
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
            series: Load::loaded(Ordered::from_iter([serie(1, "A"), serie(2, "B")])),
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
        assert_eq!(series.get(2).unwrap().title, "Renamed");
    }

    #[test]
    fn an_unknown_serie_becomes_visible() {
        let mut caches = loaded();
        changes(&mut caches, Notification::SerieUpdated(Box::new(serie(3, "C"))));
        let series = caches.series.value().unwrap();
        assert!(series.get(3).is_some());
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
        assert!(series.get(1).is_none() && series.get(2).is_some());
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
        assert_eq!(caches.issue_chapters[&11].value().unwrap().number, Some(7));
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
        caches.ranks.finish(Ok(Ordered::default()));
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

        let series = Ordered::from_iter([serie(1, "A"), serie(2, "B")]);
        caches.series.finish(Ok(series));
        caches.tags.finish(Ok(Ordered::from_iter([tag(4, "Old")])));
        caches.finish_chapters(1, Ok(vec![chapter(11, 1, 1), chapter(12, 1, 2)]));
        let volumes = caches.volumes.get_mut(&1).unwrap();
        volumes.finish(Ok(vec![volume(5, 9)].into()));

        let series = caches.series.value().unwrap();
        assert_eq!(
            (series.to_vec().len(), series.get(1).unwrap().title.as_str()),
            (1, "Renamed")
        );
        assert_eq!(caches.tags.values().unwrap()[0].name, "New");
        assert_eq!(caches.tags.values().unwrap().len(), 1);
        assert_eq!(numbers(&caches, 1), [12, 13]);
        assert_eq!(caches.chapter_series, HashMap::from([(12, 1), (13, 1)]));
        let volumes = caches.volumes[&1].value().unwrap();
        assert_eq!(volumes.iter().map(|v| v.id).collect::<Vec<_>>(), [6]);
    }

    #[test]
    fn reads_changed_together_are_asked_again_and_an_older_answer_is_ignored() {
        let read = |chapter: i64| -> ReadDto {
            serde_json::from_value(serde_json::json!({
                "chapterId": chapter, "page": 3, "date": "2026-12-09T10:20:30Z", "userId": 1
            }))
            .unwrap()
        };
        let mut caches = Caches::default();
        caches.serie_reads.entry(1).or_default().start(false);

        let (changed, effects) = caches.apply(Notification::ReadsChanged(vec![1, 2]));
        assert_eq!(changed, [Change::Reads]);
        assert_eq!(effects, [Effect::ReloadProgress, Effect::ReloadReads(1)]);

        // The load in flight was asked before the change: it is followed by another.
        assert!(!caches.serie_reads.entry(1).or_default().refresh());
        assert!(matches!(
            caches.serie_reads_answered(1, Ok(vec![read(11)])),
            Finish::Again
        ));
        assert!(caches.reads.is_empty());
        assert!(matches!(
            caches.serie_reads_answered(1, Ok(vec![read(12)])),
            Finish::Done
        ));
        assert_eq!(caches.reads.keys().collect::<Vec<_>>(), [&12]);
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
        let store = crate::store::Store {
            caches: given(&[(1, 10)]).into(),
            ..Default::default()
        };
        assert_eq!(store.my_rank(1), Some(10));
        store.clear();
        assert_eq!(store.my_rank(1), None);
        assert_eq!(store.my_rank_stage(), Stage::Loading);
    }
}
