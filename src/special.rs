//! Special chapters, the bonus scenes of a volume or a season: the chapter folders marked as such before an upload, and
//! the form of their title and place. A mark is a file beside the folder, `<folder>.special`: it stays with the cbz the
//! folder becomes. A decimal in a name never makes a chapter special: 12.1 and 12.2 are chapter 12 split.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use manax_library::api::ApiError;
use manax_library::dto::chapter::{ChapterDto, SpecialChapterUpdateDto};
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

use crate::app::App;
use crate::archives::ARCHIVE_EXTENSIONS;
use crate::chapters::{self, name_of};
use crate::popup::{self, Form, Popup};
use crate::{PopupData, PopupKind};

const EXTENSION: &str = "special";

/// What a special chapter has instead of a number.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub title: String,
    /// The number of the chapter it comes after, `None` before the first one.
    pub after: Option<u32>,
}

/// The mark of a chapter, folder or cbz.
fn file_of(chapter: &Path) -> PathBuf {
    let name = name_of(chapter);
    let cbz = name.len().checked_sub(4).filter(|&end| {
        name.get(end..)
            .is_some_and(|extension| extension.eq_ignore_ascii_case(".cbz"))
    });
    let stem = cbz.map_or(name.as_str(), |end| &name[..end]);
    chapter.with_file_name(format!("{stem}.{EXTENSION}"))
}

/// Whether the chapter is marked, even by a file that cannot be read: it is not a numbered one then.
pub fn is_marked(chapter: &Path) -> bool {
    file_of(chapter).exists()
}

/// The mark of the chapter, `None` for a numbered one.
pub fn read(chapter: &Path) -> io::Result<Option<Mark>> {
    match fs::read(file_of(chapter)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn write(chapter: &Path, mark: &Mark) -> io::Result<()> {
    fs::write(file_of(chapter), serde_json::to_vec(mark)?)
}

pub fn remove(chapter: &Path) -> io::Result<()> {
    match fs::remove_file(file_of(chapter)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes the marks whose chapter is gone: they would mark another one that takes its name.
pub fn forget_missing(processing: &Path) -> io::Result<()> {
    for serie in chapters::series(processing)? {
        for entry in fs::read_dir(processing.join(&serie.name))? {
            let mark = entry?.path();
            if !mark.is_file() || mark.extension().is_none_or(|extension| extension != EXTENSION) {
                continue;
            }
            let chapter = mark.with_extension("");
            let archived = ARCHIVE_EXTENSIONS.iter().any(|extension| {
                mark.with_file_name(format!("{}.{extension}", name_of(&chapter)))
                    .exists()
            });
            if !chapter.exists() && !archived {
                fs::remove_file(mark)?;
            }
        }
    }
    Ok(())
}

/// The title and the place of a special chapter.
struct SpecialForm(Mark);

impl Form for SpecialForm {
    type Value = Mark;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_name(self.0.title.as_str().into());
        data.set_value(self.0.after.map(|after| after.to_string()).unwrap_or_default().into());
    }

    fn read(&self, app: &Rc<App>) -> Option<Mark> {
        let window = app.window();
        let data = window.global::<PopupData>();
        mark_of(&data.get_name(), &data.get_value())
    }
}

/// `None` without a title, or for a place that is no chapter number; an empty place is before the first chapter.
fn mark_of(title: &str, after: &str) -> Option<Mark> {
    let (title, after) = (title.trim(), after.trim());
    if title.is_empty() {
        return None;
    }
    let after = match after {
        "" => None,
        after => Some(after.parse().ok()?),
    };
    Some(Mark {
        title: title.to_owned(),
        after,
    })
}

/// Asks the title and the place of the chapter folder, then marks it; `done` follows.
pub fn mark(app: &Rc<App>, chapter: PathBuf, current: Mark, done: impl Fn(&Rc<App>) + 'static) {
    let popup = Popup::new(PopupKind::SpecialChapter, SpecialForm(current), move |_, mark: Mark| {
        let written = write(&chapter, &mark);
        async move {
            written.map_err(|error| {
                tracing::warn!(%error, "could not mark a special chapter");
                ApiError::Decode(error.to_string())
            })
        }
    });
    popup::open(app, popup.then(move |app, (), _| done(app)));
}

/// Changes the title and the place of a special chapter of the server.
pub fn edit(app: &Rc<App>, chapter: &ChapterDto) {
    let Some(place) = chapter.special else { return };
    let current = Mark {
        title: chapter.title.clone().unwrap_or_default(),
        after: place.after,
    };
    let id = chapter.id;
    let popup = Popup::new(
        PopupKind::SpecialChapter,
        SpecialForm(current),
        move |api, mark: Mark| async move {
            let update = SpecialChapterUpdateDto {
                title: mark.title,
                after: mark.after,
            };
            api.update_special_chapter(id, &update).await.map(drop)
        },
    );
    popup::open(app, popup);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{Mark, forget_missing, is_marked, mark_of, read, remove, write};
    use crate::storage::TestFolder;

    fn bonus() -> Mark {
        Mark {
            title: "Bonus".into(),
            after: Some(12),
        }
    }

    #[test]
    fn a_mark_stays_with_the_cbz_the_folder_becomes() {
        let test = TestFolder::new();
        let folder = test.path().join("Chapter 12.5");
        assert_eq!(read(&folder).unwrap(), None);
        write(&folder, &bonus()).unwrap();
        assert_eq!(read(&folder).unwrap(), Some(bonus()));
        assert_eq!(read(&test.path().join("Chapter 12.5.cbz")).unwrap(), Some(bonus()));
        assert!(!is_marked(&test.path().join("Chapter 12")));
        assert!(!is_marked(&test.path().join("Chapter 12.6.cbz")));
        remove(&folder).unwrap();
        remove(&folder).unwrap();
        assert!(!is_marked(&folder));
    }

    #[test]
    fn a_mark_that_cannot_be_read_is_no_numbered_chapter() {
        let test = TestFolder::new();
        fs::write(test.path().join("1.special"), "{").unwrap();
        let folder = test.path().join("1");
        assert!(is_marked(&folder) && read(&folder).is_err());
    }

    #[test]
    fn the_marks_of_chapters_gone_are_removed() {
        let test = TestFolder::new();
        let serie = test.path().join("Serie");
        fs::create_dir_all(serie.join("1")).unwrap();
        fs::write(serie.join("2.5.cbz"), "").unwrap();
        for name in ["1", "2.5", "3"] {
            write(&serie.join(name), &bonus()).unwrap();
        }
        forget_missing(test.path()).unwrap();
        let marked = ["1", "2.5", "3"].map(|name| is_marked(&serie.join(name)));
        assert_eq!(marked, [true, true, false]);
    }

    #[test]
    fn a_special_chapter_needs_a_title_and_a_place_that_is_a_number_or_none() {
        assert_eq!(mark_of(" Bonus ", "12"), Some(bonus()));
        assert_eq!(mark_of("Bonus", " ").unwrap().after, None);
        assert_eq!(mark_of(" ", "12"), None);
        assert_eq!(mark_of("Bonus", "12.5"), None);
    }
}
