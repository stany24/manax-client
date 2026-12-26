//! The series of the store, with the chapters, volumes and reads of each, and how far the user is in them.

use std::collections::HashMap;
use std::rc::Rc;

use manax_library::dto::action::Action;
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ReadDto, SerieProgressDto};
use manax_library::dto::serie::SerieDto;
use manax_library::dto::volume::VolumeDto;

use super::Store;
use super::caches::by_start;
use super::changes::Change;
use super::resource::{Load, Stage};
use crate::app::App;

impl Store {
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

    /// How far the user is in each serie they started, by serie, once loaded.
    pub fn progress(&self) -> Option<Rc<HashMap<i64, SerieProgressDto>>> {
        self.caches.borrow().progress.value().cloned()
    }

    /// Loads how far the user is in each serie unless loaded or loading, when they may read their reads and the
    /// chapters; `Progress` or `ProgressFailed` follows.
    pub fn ensure_progress(&self, app: &Rc<App>) {
        self.load_progress(app, false);
    }

    pub(super) fn load_progress(&self, app: &Rc<App>, reload: bool) {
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
        self.load_reads(app, serie_id, |load| load.start(false));
    }

    /// Asks for the reads of a serie again, as they changed.
    pub(super) fn reload_reads(&self, app: &Rc<App>, serie_id: i64) {
        self.load_reads(app, serie_id, Load::refresh);
    }

    fn load_reads(&self, app: &Rc<App>, serie_id: i64, start: fn(&mut Load<()>) -> bool) {
        if !self.can(Permission::ReadChapterRead) {
            return;
        }
        self.load(
            app,
            move |c| start(c.serie_reads.entry(serie_id).or_default()),
            move |api| async move { api.serie_reads(serie_id).await },
            move |c, result| c.serie_reads_answered(serie_id, result),
            move |app, failure| {
                let change = match failure {
                    None => Change::ReadsLoaded(serie_id),
                    Some(key) => Change::ReadsFailed(serie_id, key),
                };
                app.store().dispatch(app, &[change]);
            },
        );
    }
}
