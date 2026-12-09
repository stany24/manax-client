use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::chapter::ChapterDto;
use slint::{ModelRc, VecModel};

use crate::app::App;
use crate::navigation::Page;
use crate::reader::ReaderPage;
use crate::runtime::background;
use crate::{AppWindow, ChapterItem};

/// The chapters of one serie.
pub struct ChaptersPage {
    serie_id: i64,
    serie_title: String,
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
    pub fn new(serie_id: i64, serie_title: String) -> Rc<Self> {
        Rc::new(Self {
            serie_id,
            serie_title,
            state: RefCell::default(),
        })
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
            let reader = ReaderPage::new(page.serie_title.clone(), chapters, index);
            app.open_page(Page::Reader(reader));
        }
    });
}

/// Binds the page to the chapters view and puts its scroll position back; loads the chapters the first time.
pub fn opened(app: &Rc<App>, page: &Rc<ChaptersPage>) {
    let window = app.window();
    let first = {
        let mut state = page.state.borrow_mut();
        window.set_serie_title(page.serie_title.as_str().into());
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

fn set_status(app: &Rc<App>, page: &Rc<ChaptersPage>, status: String) {
    if app.current_chapters().is_some_and(|current| Rc::ptr_eq(&current, page)) {
        app.window().set_chapters_status(status.as_str().into());
    }
    page.state.borrow_mut().status = status;
}

fn load(app: &Rc<App>, page: &Rc<ChaptersPage>) {
    let Some(api) = app.api() else { return };
    set_status(app, page, "Loading…".into());

    let serie_id = page.serie_id;
    let app = app.clone();
    let weak = Rc::downgrade(page);
    App::spawn(async move {
        let result = background(async move {
            let ids = api.serie_chapter_ids(serie_id).await?;
            api.chapters(&ids).await
        })
        .await;
        let Some(page) = weak.upgrade() else { return };
        let mut chapters = match result {
            Ok(chapters) => chapters,
            Err(error) => {
                // Opening the page again tries again.
                page.state.borrow_mut().loaded = false;
                let text = app.failed(&error);
                set_status(&app, &page, text);
                return;
            }
        };
        chapters.sort_by_key(|chapter| chapter.number);
        set_status(
            &app,
            &page,
            if chapters.is_empty() {
                "No chapters yet.".into()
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
        state.chapters = chapters.into();
    });
}
