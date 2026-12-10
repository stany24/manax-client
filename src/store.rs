//! The data of the server the client keeps, one cache per domain, like the C# sources: series, the chapters of each
//! serie, and the reads of each serie. Each is loaded lazily, once, and then follows the push channel's events; the
//! pages subscribe and patch their own view models on each [`Change`].
//!
//! Loads report back as changes too, so a page asks for what it needs (`ensure_*`) and builds itself when the change
//! comes, whether this page started the load or another one did.
//!
//! What was pushed while the channel was down is lost: on every `Connected` but the first of the session, everything
//! is forgotten and [`Change::Resync`] tells the pages to load again.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use manax_library::api::ManaxApi;
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::ReadDto;
use manax_library::dto::serie::SerieDto;
use manax_library::notification::Notification;
use tokio::sync::mpsc;

use crate::app::App;
use crate::runtime::{background, detach};

/// Events waiting for the UI thread; the server drops a connection that reads too slowly.
const EVENT_QUEUE: usize = 1024;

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
    /// The chapters of this serie are loaded or changed.
    Chapters(i64),
    /// The serie and the key of the error.
    ChaptersFailed(i64, String),
    /// The reads of this serie are loaded.
    ReadsLoaded(i64),
    /// The read of this chapter is created or deleted.
    Read(i64),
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
    /// By chapter.
    reads: HashMap<i64, ReadDto>,
    /// Series whose reads are loaded or loading.
    reads_loaded: HashSet<i64>,
    /// Moves when everything is forgotten, so loads started before are dropped.
    generation: u64,
    /// The first `Connected` of a session follows the first loads: nothing was missed yet.
    connected_before: bool,
}

impl Caches {
    /// Applies an event; returns what changed.
    pub fn apply(&mut self, event: Notification) -> Vec<Change> {
        match event {
            Notification::Connected => {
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
            Notification::SerieCreated(serie) | Notification::SerieUpdated(serie) => {
                let id = serie.id;
                // An unknown serie may have just become visible (its age rating was lowered): it is added too.
                if let Series::Loaded(series) = &mut self.series {
                    series.insert(id, Rc::from(serie));
                }
                vec![Change::Serie(id)]
            }
            Notification::SerieDeleted(id) => {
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
                vec![Change::SerieRemoved(id)]
            }
            Notification::PosterUpdated(id) => vec![Change::Poster(id)],
            Notification::ChapterAdded(chapter) | Notification::ChapterUpdated(chapter) => {
                let serie_id = chapter.serie_id;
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
            Notification::ChapterRemoved(id) => {
                self.reads.remove(&id);
                let Some(serie_id) = self.chapter_series.remove(&id) else {
                    return Vec::new();
                };
                if let Some(chapters) = self.chapters.get(&serie_id) {
                    let chapters: Vec<ChapterDto> = chapters.iter().filter(|c| c.id != id).cloned().collect();
                    self.chapters.insert(serie_id, chapters.into());
                }
                vec![Change::Chapters(serie_id)]
            }
            Notification::ReadCreated(read) => {
                let chapter_id = read.chapter_id;
                self.reads.insert(chapter_id, read);
                vec![Change::Read(chapter_id)]
            }
            Notification::ReadDeleted(chapter_id) => {
                self.reads.remove(&chapter_id);
                vec![Change::Read(chapter_id)]
            }
            _ => Vec::new(),
        }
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
    can_read_reads: Cell<bool>,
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
        self.can_read_reads.set(false);
    }

    pub fn set_permissions(&self, permissions: &[Permission]) {
        self.can_read_reads
            .set(permissions.contains(&Permission::ReadChapterRead));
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

    #[allow(dead_code, reason = "no page shows reads yet")]
    pub fn read(&self, chapter_id: i64) -> Option<ReadDto> {
        self.caches.borrow().reads.get(&chapter_id).cloned()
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
        if !self.can_read_reads.get() {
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
                Ok(reads) => {
                    store.caches.borrow_mut().reads_loaded(reads);
                    store.dispatch(&app, &[Change::ReadsLoaded(serie_id)]);
                }
                Err(error) => {
                    app.failed(&error);
                }
            }
        });
    }

    fn apply(&self, app: &Rc<App>, event: Notification) {
        if let Notification::PermissionModified(permissions) = &event {
            crate::sidebar::permissions_changed(app, permissions);
            return;
        }
        let kind = event.kind();
        let changes = self.caches.borrow_mut().apply(event);
        if changes.contains(&Change::Resync) {
            tracing::info!("push channel back; reloading");
        } else {
            tracing::debug!(?kind, "event");
        }
        self.dispatch(app, &changes);
    }

    /// Hands the changes to the subscribers, dropping those whose page is gone. A subscriber may subscribe or load.
    fn dispatch(&self, app: &Rc<App>, changes: &[Change]) {
        if changes.is_empty() {
            return;
        }
        let mut subscribers = std::mem::take(&mut *self.subscribers.borrow_mut());
        subscribers.retain(|subscriber| changes.iter().all(|change| subscriber(app, change)));
        let mut current = self.subscribers.borrow_mut();
        let added = std::mem::take(&mut *current);
        *current = subscribers;
        current.extend(added);
    }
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
    use manax_library::notification::Notification;

    use super::{Caches, Change, Series};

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
