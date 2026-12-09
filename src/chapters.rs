use std::rc::Rc;

use manax_library::dto::chapter::ChapterDto;
use slint::{ModelRc, VecModel};

use crate::app::App;
use crate::runtime::background;
use crate::{AppWindow, ChapterItem, Screen, reader};

pub struct ChaptersState {
    generation: u64,
    pub serie_title: String,
    /// By number.
    pub chapters: Vec<ChapterDto>,
    model: Rc<VecModel<ChapterItem>>,
}

impl Default for ChaptersState {
    fn default() -> Self {
        Self {
            generation: 0,
            serie_title: String::new(),
            chapters: Vec::new(),
            model: Rc::new(VecModel::default()),
        }
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.set_chapters(ModelRc::from(app.chapters.borrow().model.clone()));

    let weak = Rc::downgrade(app);
    window.on_chapters_back(move || {
        if let Some(app) = weak.upgrade() {
            app.window().set_screen(Screen::Series);
        }
    });

    let weak = Rc::downgrade(app);
    window.on_open_chapter(move |index| {
        if let Some(app) = weak.upgrade() {
            reader::open(&app, index as usize);
        }
    });
}

pub fn open(app: &Rc<App>, serie_id: i64) {
    let Some(api) = app.api() else { return };
    let title = app
        .series
        .borrow()
        .get(serie_id)
        .map(|serie| serie.title.clone())
        .unwrap_or_default();
    let window = app.window();
    window.set_serie_title(title.as_str().into());
    window.set_chapters_status("Loading…".into());
    window.set_screen(Screen::Chapters);
    let generation = {
        let mut state = app.chapters.borrow_mut();
        state.generation += 1;
        state.serie_title = title;
        state.chapters.clear();
        state.model.set_vec(Vec::new());
        state.generation
    };

    let app = app.clone();
    App::spawn(async move {
        let result = background(async move {
            let ids = api.serie_chapter_ids(serie_id).await?;
            api.chapters(&ids).await
        })
        .await;
        if app.chapters.borrow().generation != generation {
            return;
        }
        let window = app.window();
        let mut chapters = match result {
            Ok(chapters) => chapters,
            Err(error) => {
                window.set_chapters_status(app.failed(&error).into());
                return;
            }
        };
        chapters.sort_by_key(|chapter| chapter.number);
        window.set_chapters_status(if chapters.is_empty() {
            "No chapters yet.".into()
        } else {
            Default::default()
        });
        let mut state = app.chapters.borrow_mut();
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
    });
}
