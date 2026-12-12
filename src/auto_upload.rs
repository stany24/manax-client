//! The auto upload tab (C# `AutoUploadTabViewModel` and `AutoUploader`): the chapter folders of the processing folder
//! are compressed, then each serie folder is uploaded to the serie it is linked to, asking for the missing links.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use manax_library::api::ManaxApi;
use manax_library::dto::chapter::NewChapterDto;
use slint::{Model, SharedString};
use tokio::sync::mpsc;

use crate::app::App;
use crate::chapters::{self, name_of};
use crate::navigation::Page;
use crate::runtime::{background, compute, detach};
use crate::serie_pick::{self, About};
use crate::upload::{self, UploadPage};
use crate::{AutoSerie, UploadError, archives, cleanup, fetch, prepare, split, upload_settings};

/// One run at a time, whatever the page: two would upload the same chapters.
static RUNNING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, PartialEq, Eq)]
struct SerieFolder {
    name: String,
    folder: PathBuf,
    /// The cbz files, in order.
    chapters: Vec<PathBuf>,
}

impl SerieFolder {
    fn numbers(&self) -> impl Iterator<Item = u32> {
        self.chapters.iter().filter_map(|file| number_of(file))
    }
}

fn number_of(file: &Path) -> Option<u32> {
    split::chapter_number(&file.file_stem()?.to_string_lossy())
}

fn chapter_folders(processing: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(chapters::series(processing)?
        .into_iter()
        .flat_map(|serie| serie.chapters)
        .collect())
}

/// The serie folders holding a cbz.
fn find_series(processing: &Path) -> io::Result<Vec<SerieFolder>> {
    let mut series = Vec::new();
    for serie in chapters::series(processing)? {
        let folder = processing.join(&serie.name);
        let mut files = Vec::new();
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cbz")) {
                files.push(path);
            }
        }
        files.sort_by(|a, b| {
            cleanup::natural_compare(a.file_name().unwrap_or_default(), b.file_name().unwrap_or_default())
        });
        if !files.is_empty() {
            series.push(SerieFolder {
                name: serie.name,
                folder,
                chapters: files,
            });
        }
    }
    Ok(series)
}

/// Replaces a chapter folder with its cbz; never over one already there.
fn compress_chapter(folder: &Path) -> Result<(), (&'static str, Box<dyn Error + Send + Sync>)> {
    let name = name_of(folder);
    let archive = folder.with_file_name(format!("{name}.cbz"));
    if archive.exists() {
        return Err(("ArchiveExists", io::Error::from(io::ErrorKind::AlreadyExists).into()));
    }
    let partial = folder.with_file_name(format!("{name}.cbz.part"));
    let write = || -> Result<(), Box<dyn Error + Send + Sync>> {
        fs::write(&partial, archives::compress(folder)?)?;
        Ok(fs::rename(&partial, &archive)?)
    };
    if let Err(error) = write() {
        let _ = fs::remove_file(&partial);
        return Err(("Compress", error));
    }
    // The cbz is there: the folder left behind does not stop the upload.
    if let Err(error) = fs::remove_dir_all(folder) {
        tracing::warn!(%error, "could not delete a compressed chapter folder");
    }
    Ok(())
}

/// Compresses the folders, several at once; `done` is told of each one.
fn compress_all(folders: &[PathBuf], done: impl Fn(Option<UploadError>) + Sync) {
    let _busy = fetch::lock();
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers.min(folders.len()) {
            scope.spawn(|| {
                while let Some(folder) = folders.get(next.fetch_add(1, Ordering::Relaxed)) {
                    done(compress_chapter(folder).err().map(|(key, error)| {
                        tracing::warn!(%error, "could not compress a chapter");
                        error_of(key, name_of(folder), String::new())
                    }));
                }
            });
        }
    });
}

fn error_of(key: &str, file: String, detail: String) -> UploadError {
    UploadError {
        key: key.into(),
        file: file.into(),
        detail: detail.into(),
    }
}

fn is_current(app: &App, page: &Rc<UploadPage>) -> bool {
    matches!(app.current_page(), Some(Page::Upload(current)) if Rc::ptr_eq(&current, page))
}

pub fn start(app: &Rc<App>, page: &Rc<UploadPage>) {
    let Some(api) = app.api() else { return };
    if page.busy.get() {
        return;
    }
    page.auto.series.set_vec(Vec::new());
    page.auto.errors.set_vec(Vec::new());
    page.auto.compressed.set((0, 0));
    page.auto.processed.set((0, 0));
    if RUNNING.swap(true, Ordering::Relaxed) {
        page.auto
            .errors
            .push(error_of("AlreadyRunning", String::new(), String::new()));
        return;
    }
    page.busy.set(true);
    upload::show(app, page);
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        if let Err(error) = run(&app, &page, api).await {
            page.auto.errors.push(error);
        }
        RUNNING.store(false, Ordering::Relaxed);
        page.busy.set(false);
        upload::show(&app, &page);
    });
}

fn unexpected(error: io::Error) -> UploadError {
    tracing::error!(%error, "auto upload failed");
    error_of("Unexpected", String::new(), error.to_string())
}

async fn run(app: &Rc<App>, page: &Rc<UploadPage>, api: Arc<ManaxApi>) -> Result<(), UploadError> {
    let processing = upload_settings::load(&upload_settings::file()).processing_folder;
    // A relative path would be wherever the client was started from.
    if !processing.is_absolute() || !processing.is_dir() {
        return Err(error_of("ProcessingFolder", String::new(), String::new()));
    }

    let folder = processing.clone();
    let splits = compute(move || split::find(&folder)).await.map_err(unexpected)?;
    if !splits.is_empty() {
        // Not asked over another page, and nothing is uploaded unasked.
        if !is_current(app, page) {
            return Ok(());
        }
        split::ask(app, splits).await;
        if !is_current(app, page) {
            return Ok(());
        }
    }

    compress(app, page, &processing).await?;

    let folder = processing.clone();
    let series = compute(move || find_series(&folder)).await.map_err(unexpected)?;
    page.auto
        .processed
        .set((0, series.iter().map(|s| s.chapters.len()).sum()));
    page.auto.series.set_vec(
        series
            .iter()
            .map(|serie| AutoSerie {
                name: serie.name.as_str().into(),
                status: "Pending".into(),
                total: serie.chapters.len() as i32,
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    );
    upload::show(app, page);

    let links_api = api.clone();
    let links: HashMap<String, i64> = background(async move { links_api.serie_links().await })
        .await
        .map_err(|error| error_of("LoadLinks", String::new(), app.failed(&error)))?
        .into_iter()
        .map(|link| (link.directory, link.serie_id))
        .collect();

    for (row, serie) in series.iter().enumerate() {
        if let Some(&serie_id) = links.get(&serie.name) {
            upload_serie(app, page, &api, row, serie, serie_id).await;
        }
    }
    for (row, serie) in series.iter().enumerate() {
        if !links.contains_key(&serie.name) {
            link_and_upload(app, page, &api, row, serie).await;
        }
    }
    Ok(())
}

async fn compress(app: &Rc<App>, page: &Rc<UploadPage>, processing: &Path) -> Result<(), UploadError> {
    let folder = processing.to_path_buf();
    let folders = compute(move || chapter_folders(&folder)).await.map_err(unexpected)?;
    let total = folders.len();
    page.auto.compressed.set((0, total));
    upload::show(app, page);
    let (sender, mut events) = mpsc::unbounded_channel();
    let (done, result) = tokio::sync::oneshot::channel();
    detach(compute(move || {
        compress_all(&folders, |error| {
            let _ = sender.send(error);
        });
        let _ = done.send(());
    }));
    let mut compressed = 0;
    while let Some(error) = events.recv().await {
        compressed += 1;
        page.auto.compressed.set((compressed, total));
        if let Some(error) = error {
            page.auto.errors.push(error);
        }
        upload::show(app, page);
    }
    // Dropped without an answer when the work panicked.
    result
        .await
        .map_err(|_| error_of("Unexpected", String::new(), String::new()))
}

fn update(page: &UploadPage, row: usize, change: impl FnOnce(&mut AutoSerie)) {
    if let Some(mut serie) = page.auto.series.row_data(row) {
        change(&mut serie);
        page.auto.series.set_row_data(row, serie);
    }
}

fn set_status(page: &UploadPage, row: usize, status: &'static str) {
    update(page, row, |serie| serie.status = SharedString::from(status));
}

async fn link_and_upload(app: &Rc<App>, page: &Rc<UploadPage>, api: &Arc<ManaxApi>, row: usize, serie: &SerieFolder) {
    let first = serie.numbers().min();
    let mut serie_id = None;
    if is_current(app, page) {
        set_status(page, row, "WaitingForUser");
        let (asked, name) = (api.clone(), serie.name.clone());
        let candidates = background(async move { asked.serie_link_candidates(&name, first).await })
            .await
            .unwrap_or_else(|error| {
                let key = app.failed(&error);
                page.auto
                    .errors
                    .push(error_of("LoadCandidates", serie.name.clone(), key));
                Vec::new()
            });
        if is_current(app, page) {
            let about = About::Folder {
                chapters: serie.chapters.len(),
                first,
                last: serie.numbers().max(),
            };
            serie_id = serie_pick::pick(app, &serie.name, about, candidates).await;
        }
    }
    match serie_id {
        Some(serie_id) => upload_serie(app, page, api, row, serie, serie_id).await,
        None => {
            set_status(page, row, "Skipped");
            let (done, total) = page.auto.processed.get();
            page.auto
                .processed
                .set((done, total.saturating_sub(serie.chapters.len())));
            upload::show(app, page);
        }
    }
}

async fn upload_serie(
    app: &Rc<App>,
    page: &Rc<UploadPage>,
    api: &Arc<ManaxApi>,
    row: usize,
    serie: &SerieFolder,
    serie_id: i64,
) {
    let title = serie_pick::title_of(app, serie_id);
    update(page, row, |shown| {
        shown.title = title.into();
        shown.status = "Uploading".into();
    });
    let mut failed = false;
    for file in &serie.chapters {
        match upload_chapter(app, api, serie, file, serie_id).await {
            Ok(()) => update(page, row, |shown| shown.uploaded += 1),
            Err(error) => {
                failed = true;
                page.auto.errors.push(error);
            }
        }
        let (done, total) = page.auto.processed.get();
        page.auto.processed.set((done + 1, total));
        upload::show(app, page);
    }
    set_status(page, row, if failed { "Failed" } else { "Uploaded" });
    if !failed {
        // Only removed when nothing is left in it.
        let _ = fs::remove_dir(&serie.folder);
    }
}

async fn upload_chapter(
    app: &Rc<App>,
    api: &Arc<ManaxApi>,
    serie: &SerieFolder,
    file: &Path,
    serie_id: i64,
) -> Result<(), UploadError> {
    let name = format!("{}/{}", serie.name, name_of(file));
    let Some(number) = number_of(file) else {
        return Err(error_of("NoChapterNumber", name, String::new()));
    };
    let (api, path) = (api.clone(), file.to_path_buf());
    let archive = compute(move || fs::read(path)).await.map_err(|error| {
        tracing::warn!(%error, "could not read a chapter to upload");
        error_of("Upload", name.clone(), error.to_string())
    })?;
    let chapter = NewChapterDto {
        number,
        serie_id,
        ..Default::default()
    };
    let uploader = api.clone();
    background(async move {
        let archive = prepare::chapter(&uploader, archive).await?;
        uploader.upload_chapter(&chapter, &archive).await
    })
    .await
    .map_err(|error| error_of("Upload", name.clone(), app.failed(&error)))?;
    let (trash, path, folder) = (app.trash.clone(), file.to_path_buf(), serie.name.clone());
    compute(move || trash.keep(&api.authority(), &path, &folder, serie_id, number))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not move an uploaded chapter to the trash");
            error_of("Upload", name, error.to_string())
        })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;

    use super::{chapter_folders, compress_all, find_series};
    use crate::storage::TestFolder;

    #[test]
    fn chapter_folders_become_the_cbz_of_their_serie() {
        let test = TestFolder::new();
        for folder in ["A/Chapter 1.5", "A/Chapter 2", "B/Chapter 1", "Empty"] {
            fs::create_dir_all(test.path().join(folder)).unwrap();
        }
        fs::write(test.path().join("A/Chapter 1.5/1.png"), "a").unwrap();
        // Never overwritten.
        fs::write(test.path().join("B/Chapter 1.cbz"), "old").unwrap();

        let errors = Mutex::new(Vec::new());
        compress_all(&chapter_folders(test.path()).unwrap(), |error| {
            errors.lock().unwrap().extend(error);
        });

        let errors = errors.into_inner().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].key, "ArchiveExists");
        assert!(test.path().join("B/Chapter 1").is_dir());
        assert_eq!(fs::read(test.path().join("B/Chapter 1.cbz")).unwrap(), b"old");
        let series = find_series(test.path()).unwrap();
        assert_eq!(series.len(), 2);
        assert_eq!(
            series[0].chapters,
            [
                test.path().join("A/Chapter 1.5.cbz"),
                test.path().join("A/Chapter 2.cbz")
            ]
        );
        assert!(!test.path().join("A/Chapter 2").exists());
        assert_eq!(series[0].numbers().collect::<Vec<_>>(), [1, 2]);
    }
}
