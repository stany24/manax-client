//! Replacing the file of a chapter: its pages are extracted to a folder, changed there by
//! the user, then sent back. The folder stays until the server takes them, so a cancelled popup loses no change.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::{ChapterDto, NewChapterDto};
use slint::ComponentHandle;

use crate::app::App;
use crate::popup::{self, Form, Popup};
use crate::runtime::compute;
use crate::ui_int::chapter_to_ui;
use crate::upload_trash::server_folder_name;
use crate::{ChapterReplacementData, PopupData, PopupKind, archives, notices, prepare, storage};

/// One folder per version of a chapter: a file changed on the server since is downloaded again.
fn folder_of(root: &Path, server: &str, chapter: &ChapterDto) -> PathBuf {
    root.join(server_folder_name(server)).join(format!(
        "{}-{}",
        chapter.id,
        chapter.last_modification.timestamp_millis()
    ))
}

struct ReplacementForm {
    number: i32,
    title: String,
}

/// The chapter whose file is replaced.
#[derive(Clone)]
enum Replaced {
    Numbered(NewChapterDto),
    Special(i64),
}

impl Form for ReplacementForm {
    type Value = ();

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<ChapterReplacementData>();
        data.set_number(self.number);
        data.set_title(self.title.as_str().into());
        data.set_folder(Default::default());
        data.set_preview(0);
    }

    /// Ready once the chapter is in its folder.
    fn read(&self, app: &Rc<App>) -> Option<()> {
        (app.window().global::<ChapterReplacementData>().get_preview() == 1).then_some(())
    }
}

pub fn open(app: &Rc<App>, chapter: &ChapterDto) {
    let Some(session) = app.session() else { return };
    let folder = folder_of(
        &storage::data_folder().join("replacements"),
        &session.api().authority(),
        chapter,
    );
    let sent = match chapter.number {
        Some(number) => Replaced::Numbered(NewChapterDto {
            number,
            serie_id: chapter.serie_id,
            title: chapter.title.clone(),
            ..NewChapterDto::default()
        }),
        None => Replaced::Special(chapter.id),
    };
    let source = folder.clone();
    let form = ReplacementForm {
        number: chapter_to_ui(chapter.number),
        title: chapter.title.clone().unwrap_or_default(),
    };
    let popup = Popup::new(PopupKind::ReplaceChapter, form, move |api, ()| {
        send(api, source.clone(), sent.clone())
    })
    .then(|app, (), _| notices::show(app, "ReplacementQueued"));
    let popup = popup::open(app, popup);

    let chapter_id = chapter.id;
    let app = app.clone();
    App::spawn(async move {
        let destination = folder.clone();
        let Some(outcome) = session.ask(|api| prepare(api, chapter_id, destination)).await else {
            return;
        };
        let outcome = outcome.map_err(|error| match error {
            Unprepared::Server(error) => session.failed(&error),
            Unprepared::Extraction => "ExtractZip".to_owned(),
        });
        popup.update(&app, |window| {
            let data = window.global::<ChapterReplacementData>();
            match outcome {
                Ok(()) => {
                    data.set_folder(folder.display().to_string().into());
                    data.set_preview(1);
                }
                Err(key) => {
                    window.global::<PopupData>().set_error(key.into());
                    data.set_preview(2);
                }
            }
        });
    });
}

/// Why a chapter is not in its folder.
#[derive(Debug)]
enum Unprepared {
    Server(ApiError),
    Extraction,
}

/// Downloads and extracts the chapter, unless its folder is there already.
async fn prepare(api: Arc<ManaxApi>, chapter_id: i64, folder: PathBuf) -> Result<(), Unprepared> {
    if folder.is_dir() {
        return Ok(());
    }
    let archive = api.chapter_archive(chapter_id).await.map_err(Unprepared::Server)?;
    compute(move || extract(&archive, &folder)).await.map_err(|error| {
        tracing::warn!(%error, chapter_id, "could not extract the chapter");
        Unprepared::Extraction
    })
}

/// Extracted aside, then renamed: a folder there is a whole chapter.
fn extract(archive: &[u8], folder: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let part = folder.with_extension("part");
    let file = folder.with_extension("part.cbz");
    if part.exists() {
        fs::remove_dir_all(&part)?;
    }
    if let Some(parent) = folder.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&file, archive)?;
    archives::extract_in_place(&file).map_err(|error| error.source)?;
    Ok(fs::rename(part, folder)?)
}

async fn send(api: Arc<ManaxApi>, folder: PathBuf, chapter: Replaced) -> Result<(), ApiError> {
    let failed = |error: String| {
        tracing::warn!(%error, "could not compress the chapter");
        ApiError::Decode(error)
    };
    let source = folder.clone();
    let archive = tokio::task::spawn_blocking(move || archives::compress(&source))
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| failed(error.to_string()))?;
    let archive = prepare::chapter(&api, archive).await?;
    match chapter {
        Replaced::Numbered(chapter) => api.replace_chapter(&chapter, archive).await?,
        Replaced::Special(id) => api.replace_special_chapter(id, archive).await?,
    };
    if let Err(error) = fs::remove_dir_all(&folder) {
        tracing::warn!(%error, "could not delete the folder of the replaced chapter");
    }
    Ok(())
}

#[cfg(test)]
mod real_server_tests;
#[cfg(test)]
mod tests {
    use std::fs;

    use super::extract;
    use crate::archives::compress;
    use crate::storage::TestFolder;

    #[test]
    fn a_chapter_extracted_then_compressed_keeps_its_pages() {
        let test = TestFolder::new();
        let source = test.path().join("source");
        fs::create_dir_all(source.join("extra")).unwrap();
        fs::write(source.join("1.webp"), b"one").unwrap();
        fs::write(source.join("extra/2.webp"), b"two").unwrap();
        let folder = test.path().join("12-5");

        extract(&compress(&source).unwrap(), &folder).unwrap();

        assert_eq!(fs::read(folder.join("1.webp")).unwrap(), b"one");
        assert_eq!(fs::read(folder.join("extra/2.webp")).unwrap(), b"two");
        assert!(!test.path().join("12-5.part").exists());
        assert!(!test.path().join("12-5.part.cbz").exists());
    }
}
