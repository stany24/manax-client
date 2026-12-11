//! The uploaded chapters, kept until the server has made them chapters: a 200 only means the upload was queued. As C#
//! `UploadTrash`, laid out as server/serie id/number/serie folder/file, so a chapter is found from what the server
//! tells of it and goes back to the folder it was uploaded from if the server fails to process it.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use manax_library::api::ManaxApi;

use crate::files::move_file;
use crate::{storage, upload_settings};

pub struct UploadTrash {
    root: PathBuf,
    /// Failures told before the upload was moved here, which must then not be. Locked while the folders change.
    failed_early: Mutex<HashSet<(String, i64, u32)>>,
}

impl Default for UploadTrash {
    fn default() -> Self {
        Self::new(storage::data_folder().join("trash"))
    }
}

/// The `host:port` of a server as a folder name.
pub fn server_folder_name(server: &str) -> String {
    server.replace([':', '/', '\\', '<', '>', '"', '|', '?', '*'], "_")
}

impl UploadTrash {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            failed_early: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<(String, i64, u32)>> {
        self.failed_early
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Serie ids and chapter numbers are those of one server.
    fn server_folder(&self, server: &str) -> PathBuf {
        self.root.join(server_folder_name(server))
    }

    fn number_folder(&self, server: &str, serie_id: i64, number: u32) -> PathBuf {
        self.server_folder(server)
            .join(serie_id.to_string())
            .join(number.to_string())
    }

    /// Moves the uploaded chapter here, unless the server already told it failed.
    #[cfg_attr(not(test), expect(dead_code, reason = "called by the auto upload, manax-client#16"))]
    pub fn keep(
        &self,
        server: &str,
        chapter_file: &Path,
        serie_folder_name: &str,
        serie_id: i64,
        number: u32,
    ) -> io::Result<()> {
        let mut failed_early = self.lock();
        if failed_early.remove(&(server.to_owned(), serie_id, number)) {
            return Ok(());
        }
        let Some(name) = chapter_file.file_name() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let folder = self.number_folder(server, serie_id, number).join(serie_folder_name);
        std::fs::create_dir_all(&folder)?;
        move_file(chapter_file, &free_name(folder.join(name)))
    }

    /// The server has made the chapter: its upload is no longer needed.
    pub fn forget(&self, server: &str, serie_id: i64, number: u32) {
        let _lock = self.lock();
        let folder = self.number_folder(server, serie_id, number);
        if !folder.is_dir() {
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&folder) {
            tracing::warn!(%error, serie_id, number, "could not delete the processed upload");
        }
        remove_if_empty(folder.parent());
    }

    /// Forgets the uploads of `api`'s server that it now has as chapters: what was told while disconnected, or never,
    /// to an uploader not allowed to read chapters.
    pub async fn forget_uploaded(self: Arc<Self>, api: Arc<ManaxApi>) {
        let server = api.authority();
        let Ok(entries) = std::fs::read_dir(self.server_folder(&server)) else {
            return;
        };
        let series: Vec<i64> = entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        for serie_id in series {
            // Kept while the server cannot tell: a serie gone or hidden may still be what the upload was meant for.
            let Ok(numbers) = api.serie_chapter_numbers(serie_id).await else {
                continue;
            };
            for number in numbers {
                self.forget(&server, serie_id, number);
            }
        }
    }

    /// The server could not process the upload: back to the processing folder, to be uploaded again.
    pub fn restore(&self, server: &str, serie_id: i64, number: u32) {
        let processing = upload_settings::load(&upload_settings::file()).processing_folder;
        self.restore_to(&processing, server, serie_id, number);
    }

    fn restore_to(&self, processing: &Path, server: &str, serie_id: i64, number: u32) {
        let mut failed_early = self.lock();
        let folder = self.number_folder(server, serie_id, number);
        if !folder.is_dir() {
            failed_early.insert((server.to_owned(), serie_id, number));
            return;
        }
        // A relative path would restore into wherever the client was started from.
        if !processing.is_absolute() {
            tracing::error!(
                serie_id,
                number,
                "no processing folder to move the failed upload back to"
            );
            return;
        }
        let restore = || -> io::Result<()> {
            for serie_folder in std::fs::read_dir(&folder)? {
                let serie_folder = serie_folder?;
                let destination = processing.join(serie_folder.file_name());
                std::fs::create_dir_all(&destination)?;
                for file in std::fs::read_dir(serie_folder.path())? {
                    let file = file?;
                    move_file(&file.path(), &free_name(destination.join(file.file_name())))?;
                }
                std::fs::remove_dir(serie_folder.path())?;
            }
            std::fs::remove_dir(&folder)
        };
        if let Err(error) = restore() {
            tracing::error!(%error, serie_id, number, "could not move the failed upload back to processing");
        }
        remove_if_empty(folder.parent());
    }
}

/// Never over another file: it may be the only copy of another upload.
fn free_name(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    (1..)
        .map(|index| path.with_file_name(format!("{stem} ({index}){extension}")))
        .find(|candidate| !candidate.exists())
        .expect("a free name")
}

/// Fails, and so does nothing, when the folder still holds something.
fn remove_if_empty(folder: Option<&Path>) {
    if let Some(folder) = folder {
        let _ = std::fs::remove_dir(folder);
    }
}

#[cfg(test)]
mod tests {
    use crate::storage::TestFolder;
    use std::fs;
    use std::path::Path;

    use super::UploadTrash;

    const SERVER: &str = "localhost:5246";

    fn keep(trash: &UploadTrash, processing: &Path, content: &str) {
        let file = processing.join("Serie/4.cbz");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, content).unwrap();
        trash.keep(SERVER, &file, "Serie", 7, 4).unwrap();
    }

    #[test]
    fn a_kept_upload_goes_back_when_it_fails_without_replacing_anything() {
        let folder = TestFolder::new();
        let (trash, processing) = (UploadTrash::new(folder.path().join("trash")), folder.path().join("p"));
        keep(&trash, &processing, "first");
        assert!(!processing.join("Serie/4.cbz").exists());
        fs::write(processing.join("Serie/4.cbz"), "newer").unwrap();

        trash.restore_to(&processing, SERVER, 7, 4);

        assert_eq!(fs::read_to_string(processing.join("Serie/4.cbz")).unwrap(), "newer");
        assert_eq!(fs::read_to_string(processing.join("Serie/4 (1).cbz")).unwrap(), "first");
        assert!(!folder.path().join("trash/localhost_5246/7").exists());
    }

    #[test]
    fn a_forgotten_upload_is_deleted() {
        let folder = TestFolder::new();
        let (trash, processing) = (UploadTrash::new(folder.path().join("trash")), folder.path().join("p"));
        keep(&trash, &processing, "first");

        trash.forget("other:1", 7, 4);
        assert!(folder.path().join("trash/localhost_5246/7/4/Serie/4.cbz").is_file());
        trash.forget(SERVER, 7, 4);
        assert!(!folder.path().join("trash/localhost_5246/7").exists());
    }

    #[test]
    fn a_failure_told_before_the_upload_is_kept_leaves_it_in_place() {
        let folder = TestFolder::new();
        let (trash, processing) = (UploadTrash::new(folder.path().join("trash")), folder.path().join("p"));

        trash.restore_to(&processing, SERVER, 7, 4);
        keep(&trash, &processing, "first");

        assert!(processing.join("Serie/4.cbz").is_file());
    }
}
