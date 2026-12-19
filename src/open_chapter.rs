//! Opening the reader at a chapter of a serie whose chapters may not be in the store yet. A page holds one
//! `OpenChapter`, asks it with ids and cancels it when it closes. The state machine (`Pending`) knows nothing of the
//! window: it is told the chapters the store has.

use std::cell::Cell;
use std::rc::Rc;

use manax_library::dto::chapter::ChapterDto;

use crate::app::App;
use crate::navigation::Page;
use crate::reader::ReaderPage;
use crate::store::Change;

/// What a request or a change leaves of the request.
enum Step {
    /// Nothing to do: no request, or a change that is not its.
    Idle,
    /// Chapters asked for, not there yet.
    Waiting,
    /// The chapters are there and list the chapter.
    Open {
        serie_id: i64,
        chapters: Rc<[ChapterDto]>,
        index: usize,
    },
    /// The chapters are there and do not list the chapter; the request ends.
    Gone,
    /// The chapters could not be loaded; the request ends.
    GaveUp,
}

/// The serie and the chapter asked for, if any: one at a time, a newer one replaces the older.
#[derive(Default)]
struct Pending(Cell<Option<(i64, i64)>>);

impl Pending {
    fn ask(&self, serie_id: i64, chapter_id: i64, chapters: &dyn Fn(i64) -> Option<Rc<[ChapterDto]>>) -> Step {
        self.0.set(Some((serie_id, chapter_id)));
        self.resolve(chapters)
    }

    fn cancel(&self) {
        self.0.set(None);
    }

    fn follow(&self, change: &Change, chapters: &dyn Fn(i64) -> Option<Rc<[ChapterDto]>>) -> Step {
        match (self.0.get(), change) {
            (Some((serie_id, _)), Change::Chapters(changed)) if serie_id == *changed => self.resolve(chapters),
            (Some((serie_id, _)), Change::ChaptersFailed(failed, _)) if serie_id == *failed => {
                self.cancel();
                Step::GaveUp
            }
            _ => Step::Idle,
        }
    }

    fn resolve(&self, chapters: &dyn Fn(i64) -> Option<Rc<[ChapterDto]>>) -> Step {
        let Some((serie_id, chapter_id)) = self.0.get() else {
            return Step::Idle;
        };
        let Some(chapters) = chapters(serie_id) else {
            return Step::Waiting;
        };
        self.cancel();
        match chapters.iter().position(|chapter| chapter.id == chapter_id) {
            Some(index) => Step::Open {
                serie_id,
                chapters,
                index,
            },
            None => Step::Gone,
        }
    }
}

/// One page's request to open the reader.
#[derive(Default)]
pub struct OpenChapter {
    pending: Pending,
}

impl OpenChapter {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let open = Rc::new(Self::default());
        app.store().subscribe(&open, Self::changed);
        open
    }

    /// Opens the reader at the chapter at once if the store has the chapters of the serie, else loads them and opens
    /// when they arrive. Replaces the request before it.
    pub fn ask(&self, app: &Rc<App>, serie_id: i64, chapter_id: i64) {
        app.store().ensure_reads(app, serie_id);
        app.store().ensure_chapters(app, serie_id);
        let step = self
            .pending
            .ask(serie_id, chapter_id, &|serie_id| app.store().chapters(serie_id));
        act(app, step);
    }

    /// Forgets the request: for a page that closes, since the reader must not open over another page.
    pub fn cancel(&self) {
        self.pending.cancel();
    }

    fn changed(app: &Rc<App>, open: &Rc<Self>, change: &Change) {
        let step = open.pending.follow(change, &|serie_id| app.store().chapters(serie_id));
        act(app, step);
    }
}

fn act(app: &Rc<App>, step: Step) {
    if let Step::Open {
        serie_id,
        chapters,
        index,
    } = step
    {
        let title = app
            .store()
            .serie(serie_id)
            .map(|serie| serie.title.clone())
            .unwrap_or_default();
        // The request is over before the page closes, which would cancel it.
        app.open_page(Page::Reader(ReaderPage::new(app, title, chapters, index)));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn chapter(id: i64, serie_id: i64) -> ChapterDto {
        serde_json::from_value(serde_json::json!({
            "id": id, "serieId": serie_id, "number": id, "title": null, "numberOfPages": 10,
            "creation": "2026-12-09T10:20:30Z", "lastModification": "2026-12-09T10:20:30Z"
        }))
        .unwrap()
    }

    /// The chapters the store has, by serie.
    #[derive(Default)]
    struct Chapters(HashMap<i64, Rc<[ChapterDto]>>);

    impl Chapters {
        fn load(&mut self, serie_id: i64, ids: &[i64]) {
            self.0
                .insert(serie_id, ids.iter().map(|id| chapter(*id, serie_id)).collect());
        }

        fn get(&self) -> impl Fn(i64) -> Option<Rc<[ChapterDto]>> + '_ {
            |serie_id| self.0.get(&serie_id).cloned()
        }
    }

    fn opens_at(step: &Step, expected_serie: i64, expected_index: usize) -> bool {
        matches!(step, Step::Open { serie_id, index, .. } if *serie_id == expected_serie && *index == expected_index)
    }

    #[test]
    fn opens_at_once_with_the_chapters_loaded() {
        let mut store = Chapters::default();
        store.load(1, &[10, 11, 12]);
        let pending = Pending::default();
        assert!(opens_at(&pending.ask(1, 11, &store.get()), 1, 1));
        assert!(matches!(pending.follow(&Change::Chapters(1), &store.get()), Step::Idle));
    }

    #[test]
    fn waits_then_opens_when_the_chapters_arrive() {
        let mut store = Chapters::default();
        let pending = Pending::default();
        assert!(matches!(pending.ask(1, 12, &store.get()), Step::Waiting));
        // Another serie's chapters are not its.
        store.load(2, &[12]);
        assert!(matches!(pending.follow(&Change::Chapters(2), &store.get()), Step::Idle));
        store.load(1, &[10, 11, 12]);
        assert!(opens_at(&pending.follow(&Change::Chapters(1), &store.get()), 1, 2));
        assert!(matches!(pending.follow(&Change::Chapters(1), &store.get()), Step::Idle));
    }

    #[test]
    fn gives_up_when_the_chapters_fail() {
        let mut store = Chapters::default();
        let pending = Pending::default();
        pending.ask(1, 12, &store.get());
        let other = Change::ChaptersFailed(2, "Network".into());
        assert!(matches!(pending.follow(&other, &store.get()), Step::Idle));
        let failed = Change::ChaptersFailed(1, "Network".into());
        assert!(matches!(pending.follow(&failed, &store.get()), Step::GaveUp));
        // Chapters arriving later open nothing.
        store.load(1, &[12]);
        assert!(matches!(pending.follow(&Change::Chapters(1), &store.get()), Step::Idle));
    }

    #[test]
    fn a_newer_request_replaces_the_older() {
        let mut store = Chapters::default();
        let pending = Pending::default();
        pending.ask(1, 10, &store.get());
        assert!(matches!(pending.ask(2, 20, &store.get()), Step::Waiting));
        store.load(1, &[10]);
        assert!(matches!(pending.follow(&Change::Chapters(1), &store.get()), Step::Idle));
        store.load(2, &[20]);
        assert!(opens_at(&pending.follow(&Change::Chapters(2), &store.get()), 2, 0));
    }

    #[test]
    fn a_cancelled_request_opens_nothing() {
        let mut store = Chapters::default();
        let pending = Pending::default();
        pending.ask(1, 10, &store.get());
        pending.cancel();
        store.load(1, &[10]);
        assert!(matches!(pending.follow(&Change::Chapters(1), &store.get()), Step::Idle));
    }

    #[test]
    fn a_chapter_no_longer_listed_ends_the_request() {
        let mut store = Chapters::default();
        store.load(1, &[10, 11]);
        let pending = Pending::default();
        assert!(matches!(pending.ask(1, 99, &store.get()), Step::Gone));
        assert!(matches!(pending.follow(&Change::Chapters(1), &store.get()), Step::Idle));

        let empty = Chapters::default();
        pending.ask(1, 99, &empty.get());
        store.load(1, &[10]);
        assert!(matches!(pending.follow(&Change::Chapters(1), &store.get()), Step::Gone));
    }
}
