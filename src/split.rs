//! Chapters split in several folders of the processing folder ("12.1" and "12.2"), merged before an upload, as C#
//! `AutoUploader` and `ChapterNumberParser`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use manax_library::api::ApiError;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::App;
use crate::chapters::{self, name_of};
use crate::popup::{self, Form, Popup};
use crate::runtime::compute;
use crate::upload::{self, UploadPage};
use crate::{PopupData, PopupKind, SplitRow, upload_settings};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    pub serie: String,
    pub number: u32,
    pub parts: Vec<PathBuf>,
}

const KEYWORDS: [&str; 6] = ["chapter", "chap", "ch", "episode", "ep", "flight"];

/// The number after "chapter" and the like, else the last one outside brackets.
pub fn chapter_number(name: &str) -> Option<u32> {
    keyword_number(name).unwrap_or_else(|| {
        let outside = without_brackets(name);
        let last = outside
            .split(|c: char| !c.is_ascii_digit())
            .rfind(|run| !run.is_empty())?;
        last.parse().ok()
    })
}

/// `None` without a keyword followed by a number; `Some(None)` when that number is too big.
fn keyword_number(name: &str) -> Option<Option<u32>> {
    let lower = name.to_ascii_lowercase();
    lower.char_indices().find_map(|(start, _)| {
        if lower[..start].chars().next_back().is_some_and(char::is_alphabetic) {
            return None;
        }
        KEYWORDS.iter().find_map(|keyword| {
            let rest = lower[start..].strip_prefix(keyword)?;
            let rest = rest
                .strip_prefix('.')
                .unwrap_or(rest)
                .trim_start_matches(['-', '_', ' ']);
            let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
            (end > 0).then(|| rest[..end].parse().ok())
        })
    })
}

/// `name` with each `[…]` and `(…)` replaced by a space; a bracket never closed stays.
fn without_brackets(name: &str) -> String {
    let mut kept = String::new();
    let mut rest = name;
    while let Some(open) = rest.find(['[', '(']) {
        let close = if rest[open..].starts_with('[') { ']' } else { ')' };
        kept.push_str(&rest[..open]);
        match rest[open + 1..].find(close) {
            Some(end) => {
                kept.push(' ');
                rest = &rest[open + end + 2..];
            }
            None => {
                kept.push_str(&rest[open..open + 1]);
                rest = &rest[open + 1..];
            }
        }
    }
    kept + rest
}

pub fn find(processing: &Path) -> io::Result<Vec<Split>> {
    let mut splits = Vec::new();
    for serie in chapters::series(processing)? {
        let first = splits.len();
        for part in serie.chapters {
            let Some(number) = chapter_number(&name_of(&part)) else {
                continue;
            };
            match splits[first..]
                .iter_mut()
                .find(|split: &&mut Split| split.number == number)
            {
                Some(split) => split.parts.push(part),
                None => splits.push(Split {
                    serie: serie.name.clone(),
                    number,
                    parts: vec![part],
                }),
            }
        }
    }
    splits.retain(|split| split.parts.len() > 1);
    Ok(splits)
}

/// Moves every page into the first folder, prefixed by the position of its part so that the order holds. A folder
/// holding another one is kept, and nothing is overwritten.
pub fn merge(parts: &[PathBuf]) -> io::Result<()> {
    let Some(first) = parts.first() else { return Ok(()) };
    for (index, part) in parts.iter().enumerate() {
        for file in chapters::images(part)? {
            let target = first.join(format!("{index:03}_{}", name_of(&file)));
            if target.exists() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            fs::rename(&file, target)?;
        }
    }
    parts[1..].iter().try_for_each(fs::remove_dir)
}

/// Looks for split chapters and asks which to merge.
pub fn offer(app: &Rc<App>, page: &Rc<UploadPage>) {
    page.no_split.set(false);
    upload::show(app, page);
    let processing = upload_settings::load(&upload_settings::file()).processing_folder;
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let found = compute(move || find(&processing)).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not look for split chapters");
            Vec::new()
        });
        // The user may have left meanwhile.
        if !matches!(app.current_page(), Some(crate::navigation::Page::Upload(current)) if Rc::ptr_eq(&current, &page))
        {
            return;
        }
        if found.is_empty() {
            page.no_split.set(true);
            upload::show(&app, &page);
        } else {
            ask(&app, found);
        }
    });
}

fn ask(app: &Rc<App>, found: Vec<Split>) {
    let rows: Vec<SplitRow> = found
        .iter()
        .map(|split| SplitRow {
            serie: split.serie.as_str().into(),
            number: split.number as i32,
            parts: split
                .parts
                .iter()
                .map(|part| name_of(part))
                .collect::<Vec<_>>()
                .join(" + ")
                .into(),
            checked: true,
        })
        .collect();
    let popup = Popup::new(PopupKind::MergeChapters, move |_, form: Form| {
        let selected: Vec<Split> = form
            .splits
            .iter()
            .filter_map(|&index| found.get(index).cloned())
            .collect();
        async move {
            let mut failure = None;
            // The others are merged even when one cannot be.
            for split in selected {
                if let Err(error) = merge(&split.parts) {
                    tracing::warn!(%error, number = split.number, "could not merge a split chapter");
                    failure = Some(ApiError::Decode(error.to_string()));
                }
            }
            failure.map_or(Ok(()), Err)
        }
    });
    popup::open(app, popup, Form::default());
    app.window()
        .global::<PopupData>()
        .set_splits(ModelRc::from(Rc::new(VecModel::from(rows))));
    popup::revalidate(app);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{chapter_number, find, merge};
    use crate::storage::TestFolder;

    #[test]
    fn a_chapter_number_follows_a_keyword_or_is_the_last_outside_brackets() {
        for (name, number) in [
            ("Chapter 12.1", Some(12)),
            ("Vol.2 Ch.012 part 3", Some(12)),
            ("EP_7", Some(7)),
            ("Serie 3 - 45", Some(45)),
            ("45 [v2] (2020)", Some(45)),
            ("Epoch 2 - 9", Some(9)),
            ("batch 4 [12", Some(12)),
            ("Extra", None),
        ] {
            assert_eq!(chapter_number(name), number, "{name}");
        }
    }

    #[test]
    fn the_parts_of_a_chapter_are_merged_in_order() {
        let test = TestFolder::new();
        let serie = test.path().join("Serie");
        for (folder, page) in [("Chapter 1.2", "a"), ("Chapter 1.10", "b"), ("Chapter 2", "c")] {
            fs::create_dir_all(serie.join(folder)).unwrap();
            fs::write(serie.join(folder).join("1.png"), page).unwrap();
        }

        let splits = find(test.path()).unwrap();
        assert_eq!(splits.len(), 1);
        assert_eq!((splits[0].serie.as_str(), splits[0].number), ("Serie", 1));
        merge(&splits[0].parts).unwrap();

        let first = serie.join("Chapter 1.2");
        assert_eq!(fs::read(first.join("000_1.png")).unwrap(), b"a");
        assert_eq!(fs::read(first.join("001_1.png")).unwrap(), b"b");
        assert!(!serie.join("Chapter 1.10").exists());
        assert!(find(test.path()).unwrap().is_empty());
    }
}
