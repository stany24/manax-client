//! The upload page and its tabs, and the upload settings of the settings page.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use manax_library::dto::setting::SettingsDataDto;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc;

use crate::app::{App, bind};
use crate::cleanup::{self, CleanupError, Event};
use crate::cleanup_stats::{self, Stats};
use crate::conflict::{self, ConflictState};
use crate::editor::{self, Editor};
use crate::manual::{self, ManualState};
use crate::navigation::Page;
use crate::runtime::{background, compute, detach};
use crate::store::Uploads;
use crate::ui_int::{from_ui, to_ui, ui_index};
use crate::upload_settings::{Button, Shortcut, UploadSettings, ZoomMode, key_name};
use crate::{
    AppWindow, AutoSerie, ConflictData, EditorData, ManualData, ShortcutRow, UploadData, UploadError,
    UploadSettingsData, UploadSource, UploadTab, auto_upload, fetch, serie_pick,
};

/// The progress of the auto upload.
#[derive(Default)]
pub struct AutoState {
    pub series: Rc<VecModel<AutoSerie>>,
    pub errors: Rc<VecModel<UploadError>>,
    /// How many of how many chapters are compressed, then uploaded.
    pub compressed: Cell<(usize, usize)>,
    pub processed: Cell<(usize, usize)>,
}

pub struct UploadPage {
    tab: Cell<UploadTab>,
    /// The folders of the rows of `sources`.
    folders: RefCell<Vec<PathBuf>>,
    sources: Rc<VecModel<UploadSource>>,
    pub busy: Cell<bool>,
    failed: Cell<bool>,
    pub auto: AutoState,
    /// How many of how many the cleanup has processed.
    archives: Cell<(usize, usize)>,
    images: Cell<(usize, usize)>,
    errors: Rc<VecModel<UploadError>>,
    pub stats: Stats,
    pub manual: ManualState,
    pub editor: RefCell<Option<Editor>>,
    pub conflict: ConflictState,
}

impl UploadPage {
    /// Starts at fetching, or at the auto cleanup without a source folder. Also clears the trash of the uploads the
    /// server has made chapters.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        if let Some(api) = app.api() {
            detach(app.trash.clone().forget_uploaded(api));
        }
        // The titles of the series linked to the upload folders.
        app.store().ensure_series(app);
        let settings = app.local.upload.get();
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
            auto: AutoState::default(),
            archives: Cell::default(),
            images: Cell::default(),
            errors: Rc::default(),
            stats: Stats::default(),
            manual: ManualState::new(settings.zoom_columns),
            editor: RefCell::default(),
            conflict: ConflictState::default(),
        })
    }

    pub fn tab(&self) -> UploadTab {
        self.tab.get()
    }

    pub fn set_tab(&self, tab: UploadTab) {
        self.tab.set(tab);
    }

    /// Follows the settings, which may have changed since the page was last shown.
    fn load_sources(&self, app: &App) {
        let folders = app.local.upload.read(|settings| settings.source_folders.clone());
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
    attach_tabs(app, window.global::<UploadData>());
    manual::attach(app, window.global::<ManualData>());
    editor::attach(app, window.global::<EditorData>());
    conflict::attach(app, window.global::<ConflictData>());
    serie_pick::attach_links(app, window.global::<UploadSettingsData>());
    attach_shortcuts(app, &window.global::<UploadSettingsData>());
    attach_settings(app, &window.global::<UploadSettingsData>());
}

/// The buttons of the tabs of the upload page.
fn attach_tabs(app: &Rc<App>, data: UploadData) {
    data.on_fetch(bind!(app, |app| {
        if let Some(Page::Upload(page)) = app.current_page() {
            fetch_all(&app, &page);
        }
    }));
    data.on_clean(bind!(app, |app| {
        if let Some(Page::Upload(page)) = app.current_page() {
            clean(&app, &page);
        }
    }));
    data.on_skip(bind!(app, |app| {
        if let Some(Page::Upload(page)) = app.current_page() {
            page.tab.set(match page.tab.get() {
                UploadTab::Fetch => UploadTab::AutoCleanup,
                UploadTab::ManualCleanup => {
                    cleanup_stats::weigh_end(&app, &page);
                    UploadTab::AutoUpload
                }
                _ => {
                    cleanup_stats::weigh_start(&app, &page);
                    UploadTab::ManualCleanup
                }
            });
            show(&app, &page);
        }
    }));

    data.on_upload(bind!(app, |app| {
        if let Some(Page::Upload(page)) = app.current_page() {
            auto_upload::tab::start(&app, &page);
        }
    }));
}

/// The shortcuts of the upload settings: a key or a mouse button.
fn attach_shortcuts(app: &Rc<App>, settings: &UploadSettingsData) {
    settings.on_bind_key(bind!(app, |app, index, text| {
        let Some(key) = key_name(&text) else {
            return false;
        };
        bind_shortcut(&app, index, Shortcut::Key(key));
        true
    }));
    settings.on_bind_button(bind!(app, |app, index, button| {
        let button = match button {
            0 => Button::Left,
            1 => Button::Right,
            2 => Button::Middle,
            _ => return,
        };
        bind_shortcut(&app, index, Shortcut::Button(button));
    }));
}

/// The folders, the formats to delete and the sizes of the upload settings.
fn attach_settings(app: &Rc<App>, settings: &UploadSettingsData) {
    settings.on_add_sources(bind!(app, |app| {
        add_sources(&app);
    }));
    settings.on_pick_processing_folder(bind!(app, |app| {
        pick_processing_folder(&app);
    }));
    settings.on_remove_source(bind!(app, |app, index| {
        change_settings(&app, |settings| {
            if let Some(index) = ui_index(index)
                && index < settings.source_folders.len()
            {
                settings.source_folders.remove(index);
            }
        });
    }));
    settings.on_add_format(bind!(app, |app, format| {
        let format = format.trim().trim_start_matches(['*', '.']).to_lowercase();
        if !format.is_empty() {
            change_settings(&app, |settings| {
                if !settings.formats_to_delete.contains(&format) {
                    settings.formats_to_delete.push(format);
                }
            });
        }
    }));
    settings.on_remove_format(bind!(app, |app, index| {
        change_settings(&app, |settings| {
            if let Some(index) = ui_index(index)
                && index < settings.formats_to_delete.len()
            {
                settings.formats_to_delete.remove(index);
            }
        });
    }));
    settings.on_save(bind!(app, |app| {
        let window = app.window();
        let data = window.global::<UploadSettingsData>();
        change_settings(&app, |settings| {
            settings.small_image_height = from_ui(data.get_small_image_height());
            settings.zoom_mode = if data.get_zoom_mode() == 1 {
                ZoomMode::Width
            } else {
                ZoomMode::Count
            };
            settings.zoom_columns = from_ui(data.get_zoom_columns().max(1));
            settings.zoom_image_width = from_ui(data.get_zoom_width().max(1));
            settings.scroll_step = from_ui(data.get_scroll_step().max(1));
            settings.show_merge_button = data.get_show_merge_button();
        });
    }));
}

pub fn opened(app: &Rc<App>, page: &Rc<UploadPage>) {
    if !page.busy.get() {
        page.load_sources(app);
    }
    let window = app.window();
    let data = window.global::<UploadData>();
    data.set_sources(ModelRc::from(page.sources.clone()));
    data.set_errors(ModelRc::from(page.errors.clone()));
    data.set_series(ModelRc::from(page.auto.series.clone()));
    data.set_upload_errors(ModelRc::from(page.auto.errors.clone()));
    cleanup_stats::show(app, page);
    if page.tab.get() == UploadTab::AutoUpload {
        cleanup_stats::weigh_end(app, page);
    }
    show(app, page);
}

fn bind_shortcut(app: &App, index: i32, shortcut: Shortcut) {
    change_settings(app, |settings| {
        if let Some(slot) = usize::try_from(index).ok().and_then(|i| settings.shortcuts.get_mut(i)) {
            *slot = shortcut;
        }
    });
}

/// Writes the page's state to the window, if it is the page on screen.
pub(crate) fn show(app: &Rc<App>, page: &Rc<UploadPage>) {
    if !matches!(app.current_page(), Some(Page::Upload(current)) if Rc::ptr_eq(&current, page)) {
        return;
    }
    let window = app.window();
    let data = window.global::<UploadData>();
    data.set_tab(page.tab.get());
    data.set_busy(page.busy.get());
    let (done, total) = page.auto.compressed.get();
    data.set_compressed(to_ui(done));
    data.set_to_compress(to_ui(total));
    let (done, total) = page.auto.processed.get();
    data.set_processed(to_ui(done));
    data.set_to_upload(to_ui(total));
    data.set_status(if page.failed.get() { "FetchFailed" } else { "" }.into());
    let (done, total) = page.archives.get();
    data.set_archives_done(to_ui(done));
    data.set_archives(to_ui(total));
    let (done, total) = page.images.get();
    data.set_images_done(to_ui(done));
    data.set_images(to_ui(total));
    match page.tab.get() {
        UploadTab::ManualCleanup => manual::show(app, page),
        UploadTab::ImageEditor => editor::show(app, page),
        UploadTab::AutoUpload => conflict::show(app, page),
        _ => {}
    }
}

/// Where an error goes in the list: by step, then by file, digits as numbers.
fn error_row(errors: &VecModel<UploadError>, error: &CleanupError) -> usize {
    errors
        .iter()
        .take_while(|shown| {
            shown
                .key
                .as_str()
                .cmp(error.key)
                .then_with(|| cleanup::natural_compare(shown.file.as_str().as_ref(), error.file.as_ref()))
                .is_le()
        })
        .count()
}

fn add_error(page: &UploadPage, error: CleanupError) {
    page.errors.insert(
        error_row(&page.errors, &error),
        UploadError {
            key: error.key.into(),
            file: error.file.into(),
            detail: error.detail.into(),
        },
    );
}

/// The quality the server wants pages in, for a page whose own is unknown; the setting's default when the server does
/// not tell.
pub async fn page_quality(app: &App) -> u32 {
    let default = SettingsDataDto::default().image_quality;
    let Some(api) = app.api() else { return default };
    match background(async move { api.server_settings().await }).await {
        Ok(settings) => settings.image_quality,
        Err(error) => {
            tracing::warn!(%error, "could not load the server's page quality, the default is used");
            default
        }
    }
}

/// Cleans the processing folder with the server's settings; goes on to the manual cleanup without an error.
fn clean(app: &Rc<App>, page: &Rc<UploadPage>) {
    let Some(api) = app.api() else { return };
    if page.busy.replace(true) {
        return;
    }
    page.failed.set(false);
    page.archives.set((0, 0));
    page.images.set((0, 0));
    page.errors.set_vec(Vec::new());
    show(app, page);
    let settings = app.local.upload.get();
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        match background(async move { api.server_settings().await }).await {
            Ok(server) => {
                let options = cleanup::Options {
                    processing: settings.processing_folder,
                    settings: server,
                    small_image_height: settings.small_image_height,
                    formats_to_delete: settings.formats_to_delete,
                };
                page.stats.restarted();
                let started = Instant::now();
                run_cleanup(&app, &page, options).await;
                page.stats.lasted(started.elapsed());
            }
            Err(error) => {
                tracing::warn!(%error, "could not load the server settings");
                add_error(
                    &page,
                    CleanupError {
                        key: "LoadSettings",
                        file: String::new(),
                        detail: error.key(),
                    },
                );
            }
        }
        page.busy.set(false);
        if page.errors.row_count() == 0 {
            page.tab.set(UploadTab::ManualCleanup);
        }
        show(&app, &page);
    });
}

async fn run_cleanup(app: &Rc<App>, page: &Rc<UploadPage>, options: cleanup::Options) {
    let (sender, mut events) = mpsc::unbounded_channel();
    let (done, result) = tokio::sync::oneshot::channel();
    detach(compute(move || {
        cleanup::clean(&options, |event| {
            let _ = sender.send(event);
        });
        let _ = done.send(());
    }));
    // Images end in any order: the highest count is the one reached.
    let advance = |counts: &Cell<(usize, usize)>, done: usize, total: usize| {
        counts.set((counts.get().0.max(done), total));
    };
    while let Some(event) = events.recv().await {
        match event {
            Event::Archives { done, total } => advance(&page.archives, done, total),
            Event::Images { done, total } => advance(&page.images, done, total),
            Event::Weighed(step, weight) => page.stats.weighed(step, weight),
            Event::Error(error) => add_error(page, error),
        }
        show(app, page);
    }
    // Dropped without an answer when the work panicked.
    if result.await.is_err() {
        add_error(
            page,
            CleanupError {
                key: "CleanupStopped",
                file: String::new(),
                detail: String::new(),
            },
        );
    }
}

fn fetch_all(app: &Rc<App>, page: &Rc<UploadPage>) {
    if page.busy.replace(true) {
        return;
    }
    page.failed.set(false);
    page.stats.reset();
    show(app, page);
    let folders = page.folders.borrow().clone();
    let processing = app.local.upload.read(|settings| settings.processing_folder.clone());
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
                source.moved = to_ui(moved);
                source.count = to_ui(count);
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

/// Fills the upload section of the settings.
pub fn show_settings(app: &Rc<App>) {
    serie_pick::load_links(app);
    bind_settings(app, &app.local.upload.get());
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
    data.set_small_image_height(to_ui(settings.small_image_height));
    data.set_zoom_mode(i32::from(settings.zoom_mode == ZoomMode::Width));
    data.set_zoom_columns(to_ui(settings.zoom_columns));
    data.set_zoom_width(to_ui(settings.zoom_image_width));
    data.set_scroll_step(to_ui(settings.scroll_step));
    let formats: Vec<SharedString> = settings.formats_to_delete.iter().map(Into::into).collect();
    data.set_formats(ModelRc::new(VecModel::from(formats)));
    data.set_show_merge_button(settings.show_merge_button);
    let shortcuts: Vec<ShortcutRow> = settings
        .shortcuts
        .all()
        .into_iter()
        .map(|shortcut| match shortcut {
            Shortcut::Button(button) => ShortcutRow {
                button: format!("Mouse{button:?}").into(),
                key: SharedString::new(),
            },
            Shortcut::Key(key) => ShortcutRow {
                button: SharedString::new(),
                key: key.into(),
            },
        })
        .collect();
    data.set_shortcuts(ModelRc::new(VecModel::from(shortcuts)));
}

fn change_settings(app: &App, change: impl FnOnce(&mut UploadSettings)) {
    app.local.upload.change(change);
    bind_settings(app, &app.local.upload.get());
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
pub fn follow_uploads(app: &App, uploads: Uploads) {
    let Some(api) = app.api() else { return };
    let trash = app.trash.clone();
    match uploads {
        Uploads::ForgetUploaded => detach(trash.forget_uploaded(api)),
        Uploads::Added { serie_id, number } => {
            detach(compute(move || trash.forget(&api.authority(), serie_id, number)));
        }
    }
}
