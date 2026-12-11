//! Fetching: what is in each source folder moves to the processing folder, as C# `Source.Fetch`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::files::{move_file, move_folder};

/// One fetch or cleanup at a time: a second page's would work on the same files.
static FILES: Mutex<()> = Mutex::new(());

pub fn lock() -> MutexGuard<'static, ()> {
    FILES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Moves the files of `source`, then its folders (the series), telling `progress` how many series are moved of how
/// many. A source or processing folder that does not exist is left alone. What cannot be moved stays in the source,
/// the rest still moves; the last failure is returned.
pub fn fetch(source: &Path, processing: &Path, mut progress: impl FnMut(usize, usize)) -> io::Result<()> {
    let _busy = lock();
    if !source.is_dir() || !processing.is_dir() {
        return Ok(());
    }
    // A folder cannot be moved into itself.
    let (real_source, real_processing) = (source.canonicalize()?, processing.canonicalize()?);
    if real_processing.starts_with(&real_source) {
        return Err(io::Error::other("the processing folder is inside a source folder"));
    }

    let (folders, files): (Vec<PathBuf>, Vec<PathBuf>) = std::fs::read_dir(source)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .partition(|path| path.is_dir());
    let mut result = Ok(());
    let mut moved = |path: &Path, outcome: io::Result<()>| {
        if let Err(error) = outcome {
            tracing::warn!(%error, name = ?path.file_name(), "could not fetch");
            result = Err(error);
        }
    };
    for file in files {
        if let Some(name) = file.file_name() {
            moved(&file, move_file(&file, &processing.join(name)));
        }
    }
    progress(0, folders.len());
    for (index, folder) in folders.iter().enumerate() {
        if let Some(name) = folder.file_name() {
            moved(folder, move_folder(folder, &processing.join(name)));
        }
        progress(index + 1, folders.len());
    }
    result
}

#[cfg(test)]
mod tests {
    use crate::storage::TestFolder;
    use std::fs;

    use super::fetch;

    #[test]
    fn files_and_series_move_to_the_processing_folder() {
        let folder = TestFolder::new();
        let (source, processing) = (folder.path().join("source"), folder.path().join("processing"));
        fs::create_dir_all(source.join("serie/chapter")).unwrap();
        fs::create_dir_all(source.join("other")).unwrap();
        fs::create_dir_all(&processing).unwrap();
        fs::write(source.join("serie/chapter/1.png"), "page").unwrap();
        fs::write(source.join("loose.cbz"), "cbz").unwrap();

        let mut progress = Vec::new();
        fetch(&source, &processing, |moved, count| progress.push((moved, count))).unwrap();

        assert_eq!(progress, [(0, 2), (1, 2), (2, 2)]);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0);
        assert!(processing.join("serie/chapter/1.png").is_file());
        assert!(processing.join("other").is_dir());
        assert!(processing.join("loose.cbz").is_file());
    }

    #[test]
    fn nothing_moves_without_a_processing_folder_or_into_the_source() {
        let folder = TestFolder::new();
        let source = folder.path().join("source");
        fs::create_dir_all(source.join("serie")).unwrap();

        fetch(&source, &folder.path().join("missing"), |_, _| {}).unwrap();
        fetch(&source, "".as_ref(), |_, _| {}).unwrap();
        assert!(fetch(&source, &source.join("serie"), |_, _| {}).is_err());
        assert!(source.join("serie").is_dir());
    }
}
