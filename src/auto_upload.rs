//! The auto upload: the chapter folders of the processing folder are compressed, then each serie folder is uploaded to
//! the serie it is linked to, asking for the missing links, then for the chapters the server refused or that have no
//! number. Runs on tokio and knows nothing of the window: it reports and asks through [`crate::import_run`]; the tab that
//! shows it is in [tab.rs](auto_upload/tab.rs).

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::{NewChapterDto, NewSpecialChapterDto};
use tokio::sync::Mutex;

use crate::chapters::{self, name_of};
use crate::conflict;
use crate::import_run::{Link, Runner};
use crate::runtime::{background, compute};
use crate::split::{self, Split};
use crate::upload_trash::UploadTrash;
use crate::{ConflictChoice, archives, cleanup, fetch, prepare, special};

pub mod tab;

/// Held by the run going on: one cancelled, by the end of its session, still sends the chapter it was at, and two would
/// upload the same chapters.
static ALONE: Mutex<()> = Mutex::const_new(());

/// The auto upload as a run of [`crate::import_run`].
pub struct UploadJob {
    pub api: Arc<ManaxApi>,
    pub trash: Arc<UploadTrash>,
    pub processing: PathBuf,
}

/// Something that went wrong; the run goes on.
#[derive(Debug)]
pub struct Problem {
    /// Which step failed.
    pub key: &'static str,
    pub file: String,
    pub cause: Cause,
}

#[derive(Debug)]
pub enum Cause {
    Unknown,
    Local(String),
    Server(ApiError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    WaitingForUser,
    Uploading,
    Uploaded,
    Failed,
    Skipped,
}

/// `row` is the place of the serie folder in [`Event::Found`].
#[derive(Debug)]
pub enum Event {
    /// How many chapter folders are to be compressed.
    Compressing(usize),
    /// One more is, or could not be.
    Compressed(Option<Problem>),
    /// The serie folders to upload.
    Found(Vec<Found>),
    /// The serie the folder goes to.
    Linked {
        row: usize,
        serie_id: i64,
    },
    Status {
        row: usize,
        status: Status,
    },
    /// The server took one more chapter of the folder.
    Sent {
        row: usize,
    },
    /// How many chapters are dealt with, of how many.
    Processed {
        done: usize,
        total: usize,
    },
    Problem(Problem),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub chapters: usize,
}

/// What the user is asked, one at a time. Nothing is done for a question left [unanswered](Answer::None).
#[derive(Debug, PartialEq, Eq)]
pub enum Question {
    /// Which split chapters to merge: whoever answers merges them.
    Splits(Vec<Split>),
    /// The serie a folder goes to: whoever answers saves the link.
    Serie {
        folder: String,
        chapters: usize,
        /// The first and last of their numbers.
        first: Option<u32>,
        last: Option<u32>,
    },
    /// What to do with a chapter the server has already, or that has no number.
    Conflict {
        /// The serie folder and the file.
        name: String,
        file: PathBuf,
        serie_id: i64,
        number: Option<u32>,
    },
}

pub enum Answer {
    /// The splits are merged, those the user wanted.
    Settled,
    Serie(i64),
    Conflict(conflict::Answer),
    /// Skipped, or nobody is there to answer.
    None,
}

#[derive(Debug)]
pub enum Failure {
    Cancelled,
    Problem(Problem),
}

impl From<Problem> for Failure {
    fn from(problem: Problem) -> Self {
        Self::Problem(problem)
    }
}

impl Runner for UploadJob {
    type Event = Event;
    type Question = Question;
    type Answer = Answer;
    type Failure = Failure;

    async fn run(self, events: Link<Self>, cancelled: Arc<AtomicBool>) -> Result<(), Failure> {
        let _alone = ALONE.lock().await;
        let uploader = Uploader {
            job: self,
            events,
            cancelled,
            done: 0,
            total: 0,
        };
        uploader.run().await
    }
}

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
    problem: Problem,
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
    Failed(Problem),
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
fn compress_all(folders: &[PathBuf], done: impl Fn(Option<Problem>) + Sync) {
    let _busy = fetch::lock();
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers.min(folders.len()) {
            scope.spawn(|| {
                while let Some(folder) = folders.get(next.fetch_add(1, Ordering::Relaxed)) {
                    done(compress_chapter(folder).err().map(|(key, error)| {
                        tracing::warn!(%error, "could not compress a chapter");
                        Problem {
                            key,
                            file: name_of(folder),
                            cause: Cause::Unknown,
                        }
                    }));
                }
            });
        }
    });
}

fn unexpected(error: io::Error) -> Problem {
    tracing::error!(%error, "auto upload failed");
    Problem {
        key: "Unexpected",
        file: String::new(),
        cause: Cause::Local(error.to_string()),
    }
}

/// The name a file is told by.
fn told(serie: &SerieFolder, file: &Path) -> String {
    format!("{}/{}", serie.name, name_of(file))
}

fn not_sent(name: String, unsent: Unsent) -> Problem {
    Problem {
        key: "Upload",
        file: name,
        cause: match unsent {
            Unsent::File(error) => Cause::Local(error.to_string()),
            Unsent::Refused(error) => Cause::Server(error),
        },
    }
}

/// The run going on.
struct Uploader {
    job: UploadJob,
    events: Link<UploadJob>,
    cancelled: Arc<AtomicBool>,
    /// The chapters dealt with, and all those to upload.
    done: usize,
    total: usize,
}

impl Uploader {
    async fn run(mut self) -> Result<(), Failure> {
        let processing = self.job.processing.clone();
        // A relative path would be wherever the client was started from.
        if !processing.is_absolute() || !processing.is_dir() {
            return Err(Failure::Problem(Problem {
                key: "ProcessingFolder",
                file: String::new(),
                cause: Cause::Unknown,
            }));
        }
        self.check()?;

        let folder = processing.clone();
        let splits = compute(move || {
            special::forget_missing(&folder)?;
            split::find(&folder)
        })
        .await
        .map_err(unexpected)?;
        // Nothing is uploaded unasked.
        if !splits.is_empty() && !matches!(self.ask(Question::Splits(splits)).await?, Answer::Settled) {
            return Ok(());
        }

        self.compress(&processing).await?;
        self.check()?;

        let series = compute(move || find_series(&processing)).await.map_err(unexpected)?;
        self.total = series.iter().map(|serie| serie.chapters.len()).sum();
        let found = series.iter().map(|serie| Found {
            name: serie.name.clone(),
            chapters: serie.chapters.len(),
        });
        self.events.send(Event::Found(found.collect()));
        self.tell_progress();

        let links = self.job.api.serie_links().await.map_err(|error| Problem {
            key: "LoadLinks",
            file: String::new(),
            cause: Cause::Server(error),
        })?;
        let links: HashMap<String, i64> = links.into_iter().map(|link| (link.directory, link.serie_id)).collect();

        // The user is asked nothing until what needs no answer is uploaded.
        let mut conflicts = Vec::new();
        for (row, serie) in series.iter().enumerate() {
            if let Some(&serie_id) = links.get(&serie.name) {
                conflicts.extend(self.upload_serie(row, serie, serie_id).await?);
            }
        }
        for (row, serie) in series.iter().enumerate() {
            if !links.contains_key(&serie.name) {
                conflicts.extend(self.link_and_upload(row, serie).await?);
            }
        }
        for conflicts in conflicts {
            self.resolve(conflicts).await?;
        }
        Ok(())
    }

    fn check(&self) -> Result<(), Failure> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(Failure::Cancelled)
        } else {
            Ok(())
        }
    }

    async fn ask(&self, question: Question) -> Result<Answer, Failure> {
        self.check()?;
        self.events.ask(question).await.ok_or(Failure::Cancelled)
    }

    fn set_status(&self, row: usize, status: Status) {
        self.events.send(Event::Status { row, status });
    }

    fn tell_progress(&self) {
        self.events.send(Event::Processed {
            done: self.done,
            total: self.total,
        });
    }

    fn processed(&mut self) {
        self.done += 1;
        self.tell_progress();
    }

    async fn compress(&self, processing: &Path) -> Result<(), Failure> {
        let folder = processing.to_path_buf();
        let folders = compute(move || chapter_folders(&folder)).await.map_err(unexpected)?;
        self.events.send(Event::Compressing(folders.len()));
        let events = self.events.clone();
        let compressed = compute(move || {
            // A panic must not take the run, which would never end, along.
            catch_unwind(AssertUnwindSafe(|| {
                compress_all(&folders, |problem| events.send(Event::Compressed(problem)));
            }))
        });
        compressed.await.map_err(|_| {
            Failure::Problem(Problem {
                key: "Unexpected",
                file: String::new(),
                cause: Cause::Unknown,
            })
        })
    }

    async fn link_and_upload<'a>(
        &mut self,
        row: usize,
        serie: &'a SerieFolder,
    ) -> Result<Option<Conflicts<'a>>, Failure> {
        self.set_status(row, Status::WaitingForUser);
        let question = Question::Serie {
            folder: serie.name.clone(),
            chapters: serie.chapters.len(),
            first: serie.numbers().min(),
            last: serie.numbers().max(),
        };
        if let Answer::Serie(serie_id) = self.ask(question).await? {
            return self.upload_serie(row, serie, serie_id).await;
        }
        self.set_status(row, Status::Skipped);
        self.total -= serie.chapters.len();
        self.tell_progress();
        Ok(None)
    }

    /// Returns the chapters the server has already or without a number, if any: the serie is not finished before a
    /// choice is made for them.
    async fn upload_serie<'a>(
        &mut self,
        row: usize,
        serie: &'a SerieFolder,
        serie_id: i64,
    ) -> Result<Option<Conflicts<'a>>, Failure> {
        self.events.send(Event::Linked { row, serie_id });
        self.set_status(row, Status::Uploading);
        let mut failed = false;
        let mut chapters = Vec::new();
        for file in &serie.chapters {
            self.check()?;
            match self.upload_chapter(serie, file, serie_id).await {
                Ok(()) => self.events.send(Event::Sent { row }),
                // Counted once a choice is made.
                Err(Refusal::Undecided(conflict)) => {
                    chapters.push(conflict);
                    continue;
                }
                Err(Refusal::Failed(problem)) => {
                    failed = true;
                    self.events.send(Event::Problem(problem));
                }
            }
            self.processed();
        }
        if chapters.is_empty() {
            self.finish(row, serie, failed);
            return Ok(None);
        }
        self.set_status(row, Status::WaitingForUser);
        Ok(Some(Conflicts {
            row,
            serie,
            serie_id,
            failed,
            chapters,
        }))
    }

    /// Asks what to do with each chapter the server has already or without a number. The files left unanswered stay.
    async fn resolve(&mut self, conflicts: Conflicts<'_>) -> Result<(), Failure> {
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
                self.set_status(row, Status::WaitingForUser);
                let question = Question::Conflict {
                    name: told(serie, &conflict.file),
                    file: conflict.file.clone(),
                    serie_id,
                    number: conflict.number,
                };
                let Answer::Conflict(answer) = self.ask(question).await? else {
                    break Err(conflict.problem);
                };
                let (number, sending) = match (answer, conflict.number) {
                    (conflict::Answer::Number(number), _) => (number, Sending::New),
                    (conflict::Answer::Choice(ConflictChoice::Replace), Some(number)) => (number, Sending::Replace),
                    (conflict::Answer::Choice(ConflictChoice::Append), Some(number)) => (number, Sending::Append),
                    // The new one is not needed any more.
                    (conflict::Answer::Choice(ConflictChoice::Keep), Some(number)) => {
                        break self.discard(serie, &conflict.file, (serie_id, number)).await;
                    }
                    (conflict::Answer::Choice(_), None) => break Err(conflict.problem),
                };
                self.set_status(row, Status::Uploading);
                match self.send(serie, &conflict.file, (serie_id, number), sending).await {
                    Ok(()) => {
                        self.events.send(Event::Sent { row });
                        break Ok(());
                    }
                    Err(Refusal::Undecided(again)) => conflict = again,
                    Err(Refusal::Failed(problem)) => break Err(problem),
                }
            };
            if let Err(problem) = outcome {
                failed = true;
                self.events.send(Event::Problem(problem));
            }
            self.processed();
        }
        self.finish(row, serie, failed);
        Ok(())
    }

    fn finish(&self, row: usize, serie: &SerieFolder, failed: bool) {
        if !failed {
            // Only removed when nothing is left in it.
            let _ = fs::remove_dir(&serie.folder);
        }
        self.set_status(row, if failed { Status::Failed } else { Status::Uploaded });
    }

    async fn upload_chapter(&self, serie: &SerieFolder, file: &Path, serie_id: i64) -> Result<(), Refusal> {
        if special::is_marked(file) {
            return transfer_special(self.job.api.clone(), file, serie_id)
                .await
                .map_err(|unsent| Refusal::Failed(not_sent(told(serie, file), unsent)));
        }
        let Some(number) = number_of(file) else {
            return Err(Refusal::Undecided(Conflict {
                file: file.to_path_buf(),
                number: None,
                problem: Problem {
                    key: "NoChapterNumber",
                    file: told(serie, file),
                    cause: Cause::Unknown,
                },
            }));
        };
        self.send(serie, file, (serie_id, number), Sending::New).await
    }

    /// Uploads the chapter as `sending` tells.
    async fn send(
        &self,
        serie: &SerieFolder,
        file: &Path,
        (serie_id, number): (i64, u32),
        sending: Sending,
    ) -> Result<(), Refusal> {
        let (api, trash) = (self.job.api.clone(), self.job.trash.clone());
        let sent = transfer(api, trash, &serie.name, file, (serie_id, number), sending).await;
        sent.map_err(|unsent| {
            let exists =
                matches!(&unsent, Unsent::Refused(error) if error.code() == Some(ErrorCode::ChapterAlreadyExists));
            let problem = not_sent(told(serie, file), unsent);
            if exists {
                Refusal::Undecided(Conflict {
                    file: file.to_path_buf(),
                    number: Some(number),
                    problem,
                })
            } else {
                Refusal::Failed(problem)
            }
        })
    }

    /// Moves the file, not wanted, to the upload trash.
    async fn discard(&self, serie: &SerieFolder, file: &Path, chapter: (i64, u32)) -> Result<(), Problem> {
        let (api, trash) = (self.job.api.clone(), self.job.trash.clone());
        throw_away(api, trash, &serie.name, file, chapter)
            .await
            .map_err(|error| not_sent(told(serie, file), Unsent::File(error)))
    }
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
mod run_tests;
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
