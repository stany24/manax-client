//! The auto upload tab: the chapter folders of the processing folder
//! are compressed, then each serie folder is uploaded to the serie it is linked to, asking for the missing links.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::{NewChapterDto, NewSpecialChapterDto};
use slint::{Model, SharedString};
use tokio::sync::mpsc;

use crate::app::App;
use crate::chapters::{self, name_of};
use crate::conflict::{self, Answer};
use crate::navigation::Page;
use crate::runtime::{background, compute, detach};
use crate::serie_pick::{self, About};
use crate::session::Session;
use crate::ui_int::to_ui;
use crate::upload::{self, UploadPage};
use crate::upload_trash::UploadTrash;
use crate::{AutoSerie, ConflictChoice, UploadError, archives, cleanup, cleanup_stats, fetch, prepare, special, split};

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
        self.chapters
            .iter()
            .filter(|file| !special::is_marked(file))
            .filter_map(|file| number_of(file))
    }
}

/// A chapter the server has already, or whose name gives no number.
struct Conflict {
    file: PathBuf,
    number: Option<u32>,
    /// Told when no choice is made.
    error: UploadError,
}

/// A serie whose conflicts are asked about once everything else is uploaded.
struct Conflicts<'a> {
    row: usize,
    serie: &'a SerieFolder,
    serie_id: i64,
    /// Another of its chapters failed.
    failed: bool,
    chapters: Vec<Conflict>,
}

enum Refusal {
    /// The user is asked once everything else is uploaded.
    Undecided(Conflict),
    Failed(UploadError),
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
    let Some(session) = app.session() else { return };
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
    page.stats.close();
    cleanup_stats::show(app, page);
    upload::show(app, page);
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        if let Err(error) = run(&app, &page, &session).await {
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

async fn run(app: &Rc<App>, page: &Rc<UploadPage>, session: &Session) -> Result<(), UploadError> {
    let processing = app.local.upload.read(|settings| settings.processing_folder.clone());
    // A relative path would be wherever the client was started from.
    if !processing.is_absolute() || !processing.is_dir() {
        return Err(error_of("ProcessingFolder", String::new(), String::new()));
    }

    let folder = processing.clone();
    let splits = compute(move || {
        special::forget_missing(&folder)?;
        split::find(&folder)
    })
    .await
    .map_err(unexpected)?;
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
                total: to_ui(serie.chapters.len()),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    );
    upload::show(app, page);

    let links_api = session.api();
    let links: HashMap<String, i64> = background(async move { links_api.serie_links().await })
        .await
        .map_err(|error| error_of("LoadLinks", String::new(), session.failed(&error)))?
        .into_iter()
        .map(|link| (link.directory, link.serie_id))
        .collect();

    let mut conflicts = Vec::new();
    for (row, serie) in series.iter().enumerate() {
        if let Some(&serie_id) = links.get(&serie.name) {
            conflicts.extend(upload_serie(app, page, session, row, serie, serie_id).await);
        }
    }
    for (row, serie) in series.iter().enumerate() {
        if !links.contains_key(&serie.name) {
            conflicts.extend(link_and_upload(app, page, session, row, serie).await);
        }
    }
    for conflicts in conflicts {
        resolve(app, page, session, conflicts).await;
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

async fn link_and_upload<'a>(
    app: &Rc<App>,
    page: &Rc<UploadPage>,
    session: &Session,
    row: usize,
    serie: &'a SerieFolder,
) -> Option<Conflicts<'a>> {
    let first = serie.numbers().min();
    let mut serie_id = None;
    if is_current(app, page) {
        set_status(page, row, "WaitingForUser");
        let (asked, name) = (session.api(), serie.name.clone());
        let candidates = background(async move { asked.serie_link_candidates(&name, first).await })
            .await
            .unwrap_or_else(|error| {
                let key = session.failed(&error);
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
        Some(serie_id) => upload_serie(app, page, session, row, serie, serie_id).await,
        None => {
            set_status(page, row, "Skipped");
            let (done, total) = page.auto.processed.get();
            page.auto
                .processed
                .set((done, total.saturating_sub(serie.chapters.len())));
            upload::show(app, page);
            None
        }
    }
}

/// Returns the chapters the server has already or without a number, if any: the serie is not finished before a choice
/// is made for them.
async fn upload_serie<'a>(
    app: &Rc<App>,
    page: &Rc<UploadPage>,
    session: &Session,
    row: usize,
    serie: &'a SerieFolder,
    serie_id: i64,
) -> Option<Conflicts<'a>> {
    let title = serie_pick::title_of(app, serie_id);
    update(page, row, |shown| {
        shown.title = title.into();
        shown.status = "Uploading".into();
    });
    let mut failed = false;
    let mut chapters = Vec::new();
    for file in &serie.chapters {
        match upload_chapter(app, session, serie, file, serie_id).await {
            Ok(()) => update(page, row, |shown| shown.uploaded += 1),
            // Counted once a choice is made.
            Err(Refusal::Undecided(conflict)) => {
                chapters.push(conflict);
                continue;
            }
            Err(Refusal::Failed(error)) => {
                failed = true;
                page.auto.errors.push(error);
            }
        }
        processed(app, page);
    }
    if chapters.is_empty() {
        finish(page, row, serie, failed);
        return None;
    }
    set_status(page, row, "WaitingForUser");
    Some(Conflicts {
        row,
        serie,
        serie_id,
        failed,
        chapters,
    })
}

fn processed(app: &Rc<App>, page: &Rc<UploadPage>) {
    let (done, total) = page.auto.processed.get();
    page.auto.processed.set((done + 1, total));
    upload::show(app, page);
}

/// Asks what to do with each chapter the server has already or without a number. Not over another page: the files stay
/// then.
async fn resolve(app: &Rc<App>, page: &Rc<UploadPage>, session: &Session, conflicts: Conflicts<'_>) {
    let Conflicts {
        row,
        serie,
        serie_id,
        mut failed,
        chapters,
    } = conflicts;
    for mut conflict in chapters {
        // Asked again when the number given instead is taken too.
        let outcome = loop {
            set_status(page, row, "WaitingForUser");
            let answer = if is_current(app, page) {
                let name = format!("{}/{}", serie.name, name_of(&conflict.file));
                conflict::ask(app, page, session, name, &conflict.file, (serie_id, conflict.number)).await
            } else {
                None
            };
            let (number, sending) = match (answer, conflict.number) {
                (Some(Answer::Number(number)), _) => (number, Sending::New),
                (Some(Answer::Choice(ConflictChoice::Replace)), Some(number)) => (number, Sending::Replace),
                (Some(Answer::Choice(ConflictChoice::Append)), Some(number)) => (number, Sending::Append),
                // The new one is not needed any more.
                (Some(Answer::Choice(ConflictChoice::Keep)), Some(number)) => {
                    break discard(app, session, serie, &conflict.file, (serie_id, number)).await;
                }
                _ => break Err(conflict.error),
            };
            set_status(page, row, "Uploading");
            match send(app, session, serie, &conflict.file, (serie_id, number), sending).await {
                Ok(()) => {
                    update(page, row, |shown| shown.uploaded += 1);
                    break Ok(());
                }
                Err(Refusal::Undecided(again)) => conflict = again,
                Err(Refusal::Failed(error)) => break Err(error),
            }
        };
        if let Err(error) = outcome {
            failed = true;
            page.auto.errors.push(error);
        }
        processed(app, page);
    }
    finish(page, row, serie, failed);
    upload::show(app, page);
}

fn finish(page: &UploadPage, row: usize, serie: &SerieFolder, failed: bool) {
    set_status(page, row, if failed { "Failed" } else { "Uploaded" });
    if !failed {
        // Only removed when nothing is left in it.
        let _ = fs::remove_dir(&serie.folder);
    }
}

async fn upload_chapter(
    app: &Rc<App>,
    session: &Session,
    serie: &SerieFolder,
    file: &Path,
    serie_id: i64,
) -> Result<(), Refusal> {
    if special::is_marked(file) {
        return send_special(session, serie, file, serie_id).await;
    }
    let Some(number) = number_of(file) else {
        let name = format!("{}/{}", serie.name, name_of(file));
        return Err(Refusal::Undecided(Conflict {
            file: file.to_path_buf(),
            number: None,
            error: error_of("NoChapterNumber", name, String::new()),
        }));
    };
    send(app, session, serie, file, (serie_id, number), Sending::New).await
}

/// Uploads a chapter marked as special, with the title and the place of its mark.
async fn send_special(session: &Session, serie: &SerieFolder, file: &Path, serie_id: i64) -> Result<(), Refusal> {
    let name = format!("{}/{}", serie.name, name_of(file));
    transfer_special(session.api(), file, serie_id).await.map_err(|unsent| {
        let detail = match unsent {
            Unsent::File(error) => error.to_string(),
            Unsent::Refused(error) => session.failed(&error),
        };
        Refusal::Failed(error_of("Upload", name, detail))
    })
}

/// Sends the file, then deletes it with its mark. Not kept in the trash as a numbered one: the server answers once the
/// chapter is made, and no event would tell which file it was.
async fn transfer_special(api: Arc<ManaxApi>, file: &Path, serie_id: i64) -> Result<(), Unsent> {
    let path = file.to_path_buf();
    let (mark, archive) = compute(move || {
        let mark = special::read(&path)?.ok_or(io::ErrorKind::NotFound)?;
        Ok((mark, fs::read(path)?))
    })
    .await
    .map_err(|error: io::Error| {
        tracing::warn!(%error, "could not read a special chapter to upload");
        Unsent::File(error)
    })?;
    background(async move {
        let archive = prepare::chapter(&api, archive).await?;
        let chapter = NewSpecialChapterDto {
            serie_id,
            after: mark.after,
            title: mark.title,
            ..Default::default()
        };
        api.upload_special_chapter(&chapter, archive).await
    })
    .await
    .map_err(Unsent::Refused)?;
    let path = file.to_path_buf();
    compute(move || {
        fs::remove_file(&path)?;
        special::remove(&path)
    })
    .await
    .map_err(|error| {
        tracing::warn!(%error, "could not delete an uploaded special chapter");
        Unsent::File(error)
    })
}

/// What a file becomes on the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sending {
    New,
    /// Takes the place of the chapter of this number.
    Replace,
    /// Its pages are added to the end of the chapter of this number.
    Append,
}

/// Why a file was not sent. It is still where it was.
enum Unsent {
    File(io::Error),
    Refused(ApiError),
}

/// Uploads the chapter as `sending` tells.
async fn send(
    app: &Rc<App>,
    session: &Session,
    serie: &SerieFolder,
    file: &Path,
    (serie_id, number): (i64, u32),
    sending: Sending,
) -> Result<(), Refusal> {
    let name = format!("{}/{}", serie.name, name_of(file));
    let sent = transfer(
        session.api(),
        app.trash.clone(),
        &serie.name,
        file,
        (serie_id, number),
        sending,
    );
    sent.await.map_err(|unsent| match unsent {
        Unsent::File(error) => Refusal::Failed(error_of("Upload", name, error.to_string())),
        Unsent::Refused(error) => {
            let exists = error.code() == Some(ErrorCode::ChapterAlreadyExists);
            let error = error_of("Upload", name, session.failed(&error));
            if exists {
                Refusal::Undecided(Conflict {
                    file: file.to_path_buf(),
                    number: Some(number),
                    error,
                })
            } else {
                Refusal::Failed(error)
            }
        }
    })
}

/// Sends the file, then moves it to the trash: only once the server took it.
async fn transfer(
    api: Arc<ManaxApi>,
    trash: Arc<UploadTrash>,
    serie_folder: &str,
    file: &Path,
    (serie_id, number): (i64, u32),
    sending: Sending,
) -> Result<(), Unsent> {
    let path = file.to_path_buf();
    let archive = compute(move || fs::read(path)).await.map_err(|error| {
        tracing::warn!(%error, "could not read a chapter to upload");
        Unsent::File(error)
    })?;
    let mut chapter = NewChapterDto {
        number,
        serie_id,
        ..Default::default()
    };
    let uploader = api.clone();
    background(async move {
        if sending == Sending::New {
            let archive = prepare::chapter(&uploader, archive).await?;
            return uploader.upload_chapter(&chapter, archive).await;
        }
        let existing = conflict::existing(&uploader, serie_id, number).await?;
        let archive = if sending == Sending::Append {
            // Not the one shown: an earlier file of this run may have been added to it since.
            prepare::joined(uploader.chapter_archive(existing.id).await?, archive).await?
        } else {
            archive
        };
        let archive = prepare::chapter(&uploader, archive).await?;
        // A replacement without a title would erase the one it has.
        chapter.title = existing.title;
        uploader.replace_chapter(&chapter, archive).await
    })
    .await
    .map_err(Unsent::Refused)?;
    throw_away(api, trash, serie_folder, file, (serie_id, number))
        .await
        .map_err(Unsent::File)
}

/// Moves the file, sent or not wanted, to the upload trash.
async fn discard(
    app: &Rc<App>,
    session: &Session,
    serie: &SerieFolder,
    file: &Path,
    chapter: (i64, u32),
) -> Result<(), UploadError> {
    throw_away(session.api(), app.trash.clone(), &serie.name, file, chapter)
        .await
        .map_err(|error| {
            let name = format!("{}/{}", serie.name, name_of(file));
            error_of("Upload", name, error.to_string())
        })
}

async fn throw_away(
    api: Arc<ManaxApi>,
    trash: Arc<UploadTrash>,
    serie_folder: &str,
    file: &Path,
    (serie_id, number): (i64, u32),
) -> io::Result<()> {
    let (path, folder) = (file.to_path_buf(), serie_folder.to_owned());
    compute(move || trash.keep(&api.authority(), &path, &folder, serie_id, number))
        .await
        .inspect_err(|error| tracing::warn!(%error, "could not move a chapter to the trash"))
}

#[cfg(test)]
mod real_server_tests;
#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use image::{DynamicImage, RgbImage};
    use manax_library::ErrorCode;
    use manax_library::api::ManaxApi;
    use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
    use serde_json::json;
    use zip::write::SimpleFileOptions;

    use super::{Sending, Unsent, chapter_folders, compress_all, find_series, transfer};
    use crate::cleanup::{self, Event};
    use crate::pictures::encode;
    use crate::storage::TestFolder;
    use crate::test_server::{Reply, Stub, done, ok, refused};
    use crate::upload_trash::UploadTrash;

    fn page(shade: u8) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(40, 200, [shade; 3].into()));
        encode(&image, ImageFormat::Webp, 80).unwrap()
    }

    fn zip_of(pages: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in pages {
            writer.start_file(*name, stored).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    /// The pages before the damaged one are not a chapter: uploaded, the server would hold it as a whole one.
    #[test]
    fn a_damaged_zip_does_not_become_a_shorter_chapter() {
        let last = page(200);
        let archive = zip_of(&[("1.webp", page(10)), ("2.webp", last.clone())]);
        assert_not_uploaded(archive, &last, "Chapter 1.zip", "ExtractZip");
    }

    #[test]
    fn a_damaged_rar_does_not_become_a_shorter_chapter() {
        let last = page(200);
        let mut archive = rars::Builder::new(rars::ArchiveVersion::Rar50).store(true);
        for (name, bytes) in [("1.webp", page(10)), ("2.webp", last.clone())] {
            archive.add_bytes(name.into(), bytes, None, None).unwrap();
        }
        assert_not_uploaded(archive.to_bytes().unwrap(), &last, "Chapter 1.rar", "ExtractRar");
    }

    /// Damages the page `last` of the archive, then cleans up and compresses as the user does before an upload.
    fn assert_not_uploaded(mut archive: Vec<u8>, last: &[u8], name: &str, key: &str) {
        let test = TestFolder::new();
        let serie = test.path().join("Serie");
        fs::create_dir_all(&serie).unwrap();
        let at = archive.windows(last.len()).position(|bytes| bytes == last).unwrap();
        archive[at + last.len() / 2] ^= 0xff;
        fs::write(serie.join(name), archive).unwrap();

        let errors = Mutex::new(Vec::new());
        let options = cleanup::Options {
            processing: test.path().to_path_buf(),
            settings: SettingsDataDto::default(),
            small_image_height: 0,
            formats_to_delete: Vec::new(),
        };
        cleanup::clean(&options, |event| {
            if let Event::Error(error) = event {
                errors.lock().unwrap().push(error.key);
            }
        });
        assert_eq!(errors.into_inner().unwrap(), [key]);
        assert!(serie.join(name).is_file());

        compress_all(&chapter_folders(test.path()).unwrap(), |_| {});
        assert_eq!(
            find_series(test.path()).unwrap(),
            [],
            "an incomplete chapter would be uploaded"
        );
    }

    /// A server that has chapter 4 of serie 7, titled "Kept", and gives `upload` to what is sent.
    fn server(upload: fn() -> Reply) -> Stub {
        Stub::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/auth/login") => ok(json!({
                "accessToken": "access", "refreshToken": "refresh",
                "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": "2026-01-01T00:00:00Z"}
            })),
            ("GET", "/api/settings") => ok(serde_json::to_value(SettingsDataDto::default()).unwrap()),
            ("GET", "/api/series/7/chapters") => ok(json!([12])),
            ("POST", "/api/chapters/lookup") => ok(json!([{
                "id": 12, "serieId": 7, "number": 4, "title": "Kept", "numberOfPages": 1,
                "creation": "2026-01-01T00:00:00Z", "lastModification": "2026-01-01T00:00:00Z"
            }])),
            ("GET", "/api/chapters/12/archive") => (200, zip_of(&[("1.webp", page(200)), ("2.webp", page(100))])),
            ("POST", "/api/chapters" | "/api/chapters/replacements" | "/api/chapters/specials") => upload(),
            _ => (500, Vec::new()),
        })
    }

    /// Sends `Serie/4.cbz` as chapter 4 of serie 7.
    fn send(test: &Path, stub: &Stub, sending: Sending) -> (Result<(), Unsent>, PathBuf) {
        let file = test.join("Serie/4.cbz");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, zip_of(&[("1.webp", page(10))])).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let api = Arc::new(ManaxApi::new(&stub.address).unwrap());
        runtime.block_on(api.login("owner", "password")).unwrap();
        let trash = Arc::new(UploadTrash::new(test.join("trash")));
        let sent = runtime.block_on(transfer(api, trash, "Serie", &file, (7, 4), sending));
        (sent, file)
    }

    #[test]
    fn a_refused_upload_stays_in_its_folder() {
        for code in [ErrorCode::ChapterAlreadyExists, ErrorCode::InvalidChapterData] {
            let test = TestFolder::new();
            let stub = match code {
                ErrorCode::ChapterAlreadyExists => server(|| refused(ErrorCode::ChapterAlreadyExists)),
                _ => server(|| refused(ErrorCode::InvalidChapterData)),
            };
            let (sent, file) = send(test.path(), &stub, Sending::New);
            assert!(matches!(sent, Err(Unsent::Refused(error)) if error.code() == Some(code)));
            assert_eq!(stub.requests("POST", "/api/chapters").len(), 1);
            assert!(file.is_file());
            assert!(!test.path().join("trash").exists());
        }
    }

    #[test]
    fn an_upload_taken_goes_to_the_trash() {
        let test = TestFolder::new();
        let stub = server(done);
        let (sent, file) = send(test.path(), &stub, Sending::New);
        assert!(sent.is_ok());
        let sent = &stub.requests("POST", "/api/chapters")[0];
        assert_eq!((sent.field("SerieId"), sent.field("Number")), ("7".into(), "4".into()));
        assert!(!file.exists());
        let server = stub.address.trim_start_matches("http://").replace(':', "_");
        assert!(test.path().join("trash").join(server).join("7/4/Serie/4.cbz").is_file());
    }

    #[test]
    fn a_replacement_keeps_the_title_of_the_chapter() {
        let test = TestFolder::new();
        let stub = server(done);
        let (sent, file) = send(test.path(), &stub, Sending::Replace);
        assert!(sent.is_ok());
        assert_eq!(
            stub.requests("POST", "/api/chapters/replacements")[0].field("Title"),
            "Kept"
        );
        assert!(!file.exists());
    }

    #[test]
    fn an_addition_sends_the_current_pages_then_the_new_ones() {
        let test = TestFolder::new();
        let stub = server(done);
        let (sent, file) = send(test.path(), &stub, Sending::Append);
        assert!(sent.is_ok());
        let sent = &stub.requests("POST", "/api/chapters/replacements")[0];
        assert_eq!(sent.field("Title"), "Kept");
        // The pages fit already: they are sent as they are, uncompressed.
        let at = [page(200), page(100), page(10)].map(|page| {
            let found = sent.body.windows(page.len()).position(|bytes| bytes == page);
            found.expect("the page is sent")
        });
        assert!(at.is_sorted(), "{at:?}");
        assert!(!file.exists());
    }

    #[test]
    fn a_refused_addition_stays_in_its_folder() {
        let test = TestFolder::new();
        let stub = server(|| refused(ErrorCode::InvalidChapterData));
        let (sent, file) = send(test.path(), &stub, Sending::Append);
        assert!(matches!(sent, Err(Unsent::Refused(_))));
        assert!(file.is_file());
        assert!(!test.path().join("trash").exists());
    }

    #[test]
    fn a_marked_chapter_is_uploaded_with_its_title_and_place_instead_of_a_number() {
        let bonus = crate::special::Mark {
            title: "Bonus".into(),
            after: Some(4),
        };
        for answer in [done, || refused(ErrorCode::InvalidChapterData)] {
            let test = TestFolder::new();
            let stub = server(answer);
            let file = test.path().join("4.5.cbz");
            fs::write(&file, zip_of(&[("1.webp", page(10))])).unwrap();
            crate::special::write(&file, &bonus).unwrap();
            let api = Arc::new(ManaxApi::new(&stub.address).unwrap());
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(api.login("owner", "password")).unwrap();
            let sent = runtime.block_on(super::transfer_special(api, &file, 7));
            let request = &stub.requests("POST", "/api/chapters/specials")[0];
            let fields = ["SerieId", "Title", "After"].map(|name| request.field(name));
            assert_eq!(fields, ["7", "Bonus", "4"]);
            // Kept with its mark until the server takes it.
            assert_eq!(file.exists(), sent.is_err());
            assert_eq!(crate::special::is_marked(&file), sent.is_err());
        }
    }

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
