use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::chapter::ChapterDto;
use slint::{ModelRc, VecModel};

use crate::app::App;
use crate::navigation::Page;
use crate::reader::ReaderPage;
use crate::store::Change;
use crate::{AppWindow, ChapterItem};

/// The chapters of one serie.
pub struct ChaptersPage {
    serie_id: i64,
    serie_title: RefCell<String>,
    state: RefCell<ChaptersState>,
}

#[derive(Default)]
struct ChaptersState {
    loaded: bool,
    status: String,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    /// By number; shared with the readers opened from here.
    chapters: Rc<[ChapterDto]>,
    model: Rc<VecModel<ChapterItem>>,
}

impl ChaptersPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>, serie_id: i64, serie_title: String) -> Rc<Self> {
        let page = Rc::new(Self {
            serie_id,
            serie_title: RefCell::new(serie_title),
            state: RefCell::default(),
        });
        app.store().subscribe(&page, changed);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let weak = Rc::downgrade(app);
    window.on_chapters_back(move || {
        if let Some(app) = weak.upgrade() {
            app.go_back();
        }
    });

    let weak = Rc::downgrade(app);
    window.on_open_chapter(move |index| {
        let Some(app) = weak.upgrade() else { return };
        let Some(page) = app.current_chapters() else { return };
        let chapters = page.state.borrow().chapters.clone();
        let index = index as usize;
        if index < chapters.len() {
            let reader = ReaderPage::new(page.serie_title.borrow().clone(), chapters, index);
            app.open_page(Page::Reader(reader));
        }
    });
}

/// Binds the page to the chapters view and puts its scroll position back; loads the chapters the first time.
pub fn opened(app: &Rc<App>, page: &Rc<ChaptersPage>) {
    let window = app.window();
    let first = {
        let mut state = page.state.borrow_mut();
        window.set_serie_title(page.serie_title.borrow().as_str().into());
        window.set_chapters_status(state.status.as_str().into());
        window.set_chapters(ModelRc::from(state.model.clone()));
        window.set_chapters_viewport_y(state.scroll);
        !std::mem::replace(&mut state.loaded, true)
    };
    if first {
        load(app, page);
    }
}

pub fn closed(app: &Rc<App>, page: &Rc<ChaptersPage>) {
    page.state.borrow_mut().scroll = app.window().get_chapters_viewport_y();
}

fn is_current(app: &Rc<App>, page: &Rc<ChaptersPage>) -> bool {
    app.current_chapters().is_some_and(|current| Rc::ptr_eq(&current, page))
}

fn set_status(app: &Rc<App>, page: &Rc<ChaptersPage>, status: String) {
    if is_current(app, page) {
        app.window().set_chapters_status(status.as_str().into());
    }
    page.state.borrow_mut().status = status;
}

/// Builds the list from the store, or asks it for the chapters; `Chapters` builds it then. Loads the reads too.
fn load(app: &Rc<App>, page: &Rc<ChaptersPage>) {
    app.store().ensure_reads(app, page.serie_id);
    if app.store().chapters(page.serie_id).is_some() {
        build(app, page);
    } else {
        if page.state.borrow().chapters.is_empty() {
            set_status(app, page, "Loading".into());
        }
        app.store().ensure_chapters(app, page.serie_id);
    }
}

fn build(app: &Rc<App>, page: &Rc<ChaptersPage>) {
    let Some(chapters) = app.store().chapters(page.serie_id) else {
        return;
    };
    set_status(
        app,
        page,
        if chapters.is_empty() {
            "NoChapters".into()
        } else {
            String::new()
        },
    );
    let mut state = page.state.borrow_mut();
    state.model.set_vec(
        chapters
            .iter()
            .map(|chapter| ChapterItem {
                number: chapter.number as i32,
                title: chapter.title.as_deref().unwrap_or_default().into(),
                pages: chapter.number_of_pages as i32,
            })
            .collect::<Vec<_>>(),
    );
    state.chapters = chapters;
}

/// Follows the store: the chapters of the serie as they are loaded and changed, and the title of the serie.
fn changed(app: &Rc<App>, page: &Rc<ChaptersPage>, change: &Change) {
    let loaded = page.state.borrow().loaded;
    match change {
        Change::Resync => {
            page.state.borrow_mut().loaded = false;
            if is_current(app, page) {
                page.state.borrow_mut().loaded = true;
                load(app, page);
            }
        }
        Change::Chapters(serie_id) if loaded && *serie_id == page.serie_id => build(app, page),
        Change::ChaptersFailed(serie_id, key) if loaded && *serie_id == page.serie_id => {
            // Opening the page again tries again.
            page.state.borrow_mut().loaded = false;
            set_status(app, page, key.clone());
        }
        Change::Serie(serie_id) if *serie_id == page.serie_id => {
            let Some(serie) = app.store().serie(*serie_id) else {
                return;
            };
            *page.serie_title.borrow_mut() = serie.title.clone();
            if is_current(app, page) {
                app.window().set_serie_title(serie.title.as_str().into());
            }
        }
        _ => {}
    }
}
