//! The upload page (C# `UploadPageViewModel` and its tabs; only the fetching tab is built) and the upload settings of
//! the UI settings page.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use manax_library::notification::Notification;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc;

use crate::app::App;
use crate::navigation::Page;
use crate::runtime::{compute, detach};
use crate::upload_settings::{self, UploadSettings, ZoomMode};
use crate::{AppWindow, UploadData, UploadSettingsData, UploadSource, UploadTab, fetch};

pub struct UploadPage {
    tab: Cell<UploadTab>,
    /// The folders of the rows of `sources`.
    folders: RefCell<Vec<PathBuf>>,
    sources: Rc<VecModel<UploadSource>>,
    busy: Cell<bool>,
    failed: Cell<bool>,
}

impl UploadPage {
    /// Starts at fetching, or at the auto cleanup without a source folder. Also clears the trash of the uploads the
    /// server has made chapters.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        if let Some(api) = app.api() {
            detach(app.trash.clone().forget_uploaded(api));
        }
        let settings = upload_settings::load(&upload_settings::file());
        let tab = if settings.source_folders.is_empty() {
            UploadTab::AutoCleanup
        } else {
            UploadTab::Fetch
        };
        Rc::new(Self {
            tab: Cell::new(tab),
            folders: RefCell::default(),
            sources: Rc::default(),
            busy: Cell::new(false),
            failed: Cell::new(false),
        })
    }

    /// Follows the settings, which may have changed since the page was last shown.
    fn load_sources(&self) {
        let folders = upload_settings::load(&upload_settings::file()).source_folders;
        if *self.folders.borrow() == folders {
            return;
        }
        self.sources.set_vec(
            folders
                .iter()
                .map(|folder| UploadSource {
                    path: folder.display().to_string().into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        );
        self.folders.replace(folders);
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<UploadData>();
    let weak = Rc::downgrade(app);
    data.on_fetch(move || {
        if let Some(app) = weak.upgrade()
            && let Some(Page::Upload(page)) = app.current_page()
        {
            fetch_all(&app, &page);
        }
    });
    let weak = Rc::downgrade(app);
    data.on_skip(move || {
        if let Some(app) = weak.upgrade()
            && let Some(Page::Upload(page)) = app.current_page()
        {
            page.tab.set(UploadTab::AutoCleanup);
            show(&app, &page);
        }
    });

    let settings = window.global::<UploadSettingsData>();
    let weak = Rc::downgrade(app);
    settings.on_add_sources(move || {
        if let Some(app) = weak.upgrade() {
            add_sources(&app);
        }
    });
    let weak = Rc::downgrade(app);
    settings.on_pick_processing_folder(move || {
        if let Some(app) = weak.upgrade() {
            pick_processing_folder(&app);
        }
    });
    let weak = Rc::downgrade(app);
    settings.on_remove_source(move |index| {
        if let Some(app) = weak.upgrade() {
            change_settings(&app, |settings| {
                let index = index as usize;
                if index < settings.source_folders.len() {
                    settings.source_folders.remove(index);
                }
            });
        }
    });
    let weak = Rc::downgrade(app);
    settings.on_save(move || {
        let Some(app) = weak.upgrade() else { return };
        let window = app.window();
        let data = window.global::<UploadSettingsData>();
        change_settings(&app, |settings| {
            settings.small_image_height = data.get_small_image_height().max(0) as u32;
            settings.zoom_mode = if data.get_zoom_mode() == 1 {
                ZoomMode::Width
            } else {
                ZoomMode::Count
            };
            settings.zoom_columns = data.get_zoom_columns().max(1) as u32;
            settings.zoom_image_width = data.get_zoom_width().max(1) as u32;
            settings.scroll_step = data.get_scroll_step().max(1) as u32;
        });
    });
}

pub fn opened(app: &Rc<App>, page: &Rc<UploadPage>) {
    if !page.busy.get() {
        page.load_sources();
    }
    let window = app.window();
    window
        .global::<UploadData>()
        .set_sources(ModelRc::from(page.sources.clone()));
    show(app, page);
}

/// Writes the page's state to the window, if it is the page on screen.
fn show(app: &App, page: &Rc<UploadPage>) {
    if !matches!(app.current_page(), Some(Page::Upload(current)) if Rc::ptr_eq(&current, page)) {
        return;
    }
    let window = app.window();
    let data = window.global::<UploadData>();
    data.set_tab(page.tab.get());
    data.set_busy(page.busy.get());
    data.set_status(if page.failed.get() { "FetchFailed" } else { "" }.into());
}

fn fetch_all(app: &Rc<App>, page: &Rc<UploadPage>) {
    if page.busy.replace(true) {
        return;
    }
    page.failed.set(false);
    show(app, page);
    let folders = page.folders.borrow().clone();
    let processing = upload_settings::load(&upload_settings::file()).processing_folder;
    // The source's row, then the series moved and their number.
    let (sender, mut progress) = mpsc::unbounded_channel();
    let (done, result) = tokio::sync::oneshot::channel();
    detach(compute(move || {
        let mut failed = false;
        for (row, folder) in folders.iter().enumerate() {
            let outcome = fetch::fetch(folder, &processing, |moved, count| {
                let _ = sender.send((row, moved, count));
            });
            if let Err(error) = outcome {
                tracing::warn!(%error, "fetching a source failed");
                failed = true;
            }
        }
        let _ = done.send(failed);
    }));
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        while let Some((row, moved, count)) = progress.recv().await {
            if let Some(mut source) = page.sources.row_data(row) {
                source.moved = moved as i32;
                source.count = count as i32;
                page.sources.set_row_data(row, source);
            }
        }
        page.busy.set(false);
        // Dropped without an answer when the work panicked.
        page.failed.set(result.await.unwrap_or(true));
        if !page.failed.get() {
            page.tab.set(UploadTab::AutoCleanup);
        }
        show(&app, &page);
    });
}

/// Fills the upload section of the UI settings.
pub fn show_settings(app: &App) {
    bind_settings(app, &upload_settings::load(&upload_settings::file()));
}

fn bind_settings(app: &App, settings: &UploadSettings) {
    let window = app.window();
    let data = window.global::<UploadSettingsData>();
    let sources: Vec<SharedString> = settings
        .source_folders
        .iter()
        .map(|folder| folder.display().to_string().into())
        .collect();
    data.set_sources(ModelRc::new(VecModel::from(sources)));
    data.set_processing_folder(settings.processing_folder.display().to_string().into());
    data.set_small_image_height(settings.small_image_height as i32);
    data.set_zoom_mode(i32::from(settings.zoom_mode == ZoomMode::Width));
    data.set_zoom_columns(settings.zoom_columns as i32);
    data.set_zoom_width(settings.zoom_image_width as i32);
    data.set_scroll_step(settings.scroll_step as i32);
}

fn change_settings(app: &App, change: impl FnOnce(&mut UploadSettings)) {
    let file = upload_settings::file();
    let mut settings = upload_settings::load(&file);
    change(&mut settings);
    upload_settings::save(&file, &settings);
    bind_settings(app, &settings);
}

fn add_sources(app: &Rc<App>) {
    let app = app.clone();
    App::spawn(async move {
        let Some(picked) = rfd::AsyncFileDialog::new().pick_folders().await else {
            return;
        };
        change_settings(&app, |settings| {
            for folder in picked {
                let folder = folder.path().to_path_buf();
                if !settings.source_folders.contains(&folder) {
                    settings.source_folders.push(folder);
                }
            }
        });
    });
}

fn pick_processing_folder(app: &Rc<App>) {
    let app = app.clone();
    App::spawn(async move {
        let Some(picked) = rfd::AsyncFileDialog::new().pick_folder().await else {
            return;
        };
        change_settings(&app, |settings| {
            settings.processing_folder = picked.path().to_path_buf();
        });
    });
}

/// Keeps the trash up to date with what the server tells of the uploads.
pub fn follow_uploads(app: &App, event: &Notification) {
    let Some(api) = app.api() else { return };
    let trash = app.trash.clone();
    match event {
        Notification::Connected => detach(trash.forget_uploaded(api)),
        Notification::ChapterAdded(chapter) => {
            let (serie_id, number) = (chapter.serie_id, chapter.number);
            detach(compute(move || trash.forget(&api.authority(), serie_id, number)));
        }
        Notification::ChapterUploadFailed(failure) => {
            let (serie_id, number) = (failure.serie_id, failure.number);
            detach(compute(move || trash.restore(&api.authority(), serie_id, number)));
        }
        _ => {}
    }
}
