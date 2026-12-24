//! The uploaded chapters, kept until the server tells they are chapters. Laid out as server/serie id/number/serie folder/file, so a chapter is
//! found from what the server tells of it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use manax_library::api::ManaxApi;

use crate::files::move_file;
use crate::storage;

pub struct UploadTrash {
    root: PathBuf,
    /// Locked while the folders change.
    lock: Mutex<()>,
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
            lock: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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

    /// Moves the uploaded chapter here.
    pub fn keep(
        &self,
        server: &str,
        chapter_file: &Path,
        serie_folder_name: &str,
        serie_id: i64,
        number: u32,
    ) -> io::Result<()> {
        let _lock = self.lock();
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
    use crate::test_server::{Stub, ok, refused};
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use manax_library::ErrorCode;
    use manax_library::api::ManaxApi;
    use serde_json::json;

    use super::UploadTrash;

    const SERVER: &str = "localhost:5246";

    fn keep(trash: &UploadTrash, processing: &Path, content: &str) {
        let file = processing.join("Serie/4.cbz");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, content).unwrap();
        trash.keep(SERVER, &file, "Serie", 7, 4).unwrap();
    }

    #[test]
    fn a_kept_upload_replaces_nothing() {
        let folder = TestFolder::new();
        let (trash, processing) = (UploadTrash::new(folder.path().join("trash")), folder.path().join("p"));
        keep(&trash, &processing, "first");
        keep(&trash, &processing, "second");

        let kept = folder.path().join("trash/localhost_5246/7/4/Serie");
        assert_eq!(fs::read_to_string(kept.join("4.cbz")).unwrap(), "first");
        assert_eq!(fs::read_to_string(kept.join("4 (1).cbz")).unwrap(), "second");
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

    /// Serie 7 has chapters 4 and 9; the server cannot tell those of any other.
    #[test]
    fn only_the_uploads_the_server_tells_are_chapters_are_forgotten() {
        let folder = TestFolder::new();
        let stub = Stub::start(|request| match request.path.as_str() {
            "/api/auth/login" => ok(json!({
                "accessToken": "access", "refreshToken": "refresh",
                "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": "2026-01-01T00:00:00Z"}
            })),
            "/api/series/7/chapter-numbers" => ok(json!([4, 9])),
            "/api/series/8/chapter-numbers" => refused(ErrorCode::SerieDoesNotExist),
            _ => (500, Vec::new()),
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let api = Arc::new(ManaxApi::new(&stub.address).unwrap());
        runtime.block_on(api.login("owner", "password")).unwrap();
        let trash = Arc::new(UploadTrash::new(folder.path().join("trash")));
        for (serie, number) in [(7, 4), (7, 5), (8, 4), (9, 4)] {
            let file = folder.path().join("4.cbz");
            fs::write(&file, "chapter").unwrap();
            trash.keep(&api.authority(), &file, "Serie", serie, number).unwrap();
        }

        runtime.block_on(trash.clone().forget_uploaded(api.clone()));

        let left = |serie, number| trash.number_folder(&api.authority(), serie, number).exists();
        assert!(!left(7, 4));
        for (serie, number) in [(7, 5), (8, 4), (9, 4)] {
            assert!(left(serie, number), "{serie}/{number}");
        }
    }
}
