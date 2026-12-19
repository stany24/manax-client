//! The four settings files of the data folder (`reader.json`, `upload.json`, `appearance.json`, `login.json`), each
//! read once and then held in memory. A change goes through [`Stored::change`], which writes the whole file
//! atomically. What another running client writes to the same folder is not seen: the last write wins.
//!
//! Failing to read or write only costs the settings, so both log and carry on with what is held.

use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::login_store::LoginValues;
use crate::reader_settings::ReaderSettings;
use crate::storage;
use crate::theme::Appearance;
use crate::upload_settings::UploadSettings;

/// A settings type: which file it lives in, and what the logs call it.
pub trait Settings: Serialize + DeserializeOwned + Default + Clone {
    /// The file name in the data folder.
    const FILE: &'static str;
    /// For the log lines.
    const WHAT: &'static str;
    /// Readable by the user only (a secret is inside).
    const PRIVATE: bool = false;
}

impl Settings for ReaderSettings {
    const FILE: &'static str = "reader.json";
    const WHAT: &'static str = "the reader settings";
}

impl Settings for UploadSettings {
    const FILE: &'static str = "upload.json";
    const WHAT: &'static str = "the upload settings";
}

impl Settings for Appearance {
    const FILE: &'static str = "appearance.json";
    const WHAT: &'static str = "the appearance";
}

impl Settings for LoginValues {
    const FILE: &'static str = "login.json";
    const WHAT: &'static str = "the remembered sign-in";
    const PRIVATE: bool = true;
}

/// One settings file and its value. A handle: a clone is the same value. Lives on the UI thread.
pub struct Stored<T>(Rc<Inner<T>>);

struct Inner<T> {
    file: PathBuf,
    value: RefCell<T>,
}

impl<T> Clone for Stored<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Settings> Stored<T> {
    /// Reads the file in `folder`. Nothing saved, or a file that cannot be read, gives the defaults; a broken file
    /// is left as it is until the first change.
    pub fn open(folder: &Path) -> Self {
        let file = folder.join(T::FILE);
        let value = read::<T>(&file);
        Self(Rc::new(Inner {
            file,
            value: RefCell::new(value),
        }))
    }

    /// A copy of the value.
    pub fn get(&self) -> T {
        self.0.value.borrow().clone()
    }

    /// Reads the value without copying it.
    pub fn read<R>(&self, read: impl FnOnce(&T) -> R) -> R {
        read(&self.0.value.borrow())
    }

    /// Changes the value and writes the file. A failed write is logged; the change stays in memory.
    pub fn change(&self, change: impl FnOnce(&mut T)) {
        let mut value = self.0.value.borrow_mut();
        change(&mut value);
        if let Err(error) = write(&self.0.file, &*value, T::PRIVATE) {
            tracing::warn!(%error, "could not save {}", T::WHAT);
        }
    }
}

fn read<T: Settings>(file: &Path) -> T {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "could not read {}", T::WHAT);
            }
            return T::default();
        }
    };
    serde_json::from_str(&text)
        .inspect_err(|error| tracing::warn!(%error, "could not read {}", T::WHAT))
        .unwrap_or_default()
}

/// Written beside the file, synced, then moved over it, so a crash leaves the old file or the new one, never an empty
/// one.
fn write<T: Serialize>(file: &Path, value: &T, private: bool) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let partial = file.with_extension("json.part");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut output = options.open(&partial)?;
    output.write_all(&serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?)?;
    output.sync_all()?;
    drop(output);
    std::fs::rename(&partial, file)
}

/// The four files of the client, read once at start.
#[derive(Clone)]
pub struct LocalSettings {
    pub reader: Stored<ReaderSettings>,
    pub upload: Stored<UploadSettings>,
    pub appearance: Stored<Appearance>,
    pub login: Stored<LoginValues>,
}

impl LocalSettings {
    pub fn open() -> Self {
        Self::open_in(&storage::data_folder())
    }

    fn open_in(folder: &Path) -> Self {
        Self {
            reader: Stored::open(folder),
            upload: Stored::open(folder),
            appearance: Stored::open(folder),
            login: Stored::open(folder),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::TestFolder;

    #[test]
    fn a_missing_file_gives_the_default() {
        let folder = TestFolder::new();
        let upload = Stored::<UploadSettings>::open(folder.path());
        assert_eq!(upload.get().scroll_step, UploadSettings::default().scroll_step);
        // Reading writes nothing.
        assert!(!folder.path().join("upload.json").exists());
    }

    #[test]
    fn a_broken_file_gives_the_default_and_is_kept_until_a_change() {
        let folder = TestFolder::new();
        let file = folder.path().join("appearance.json");
        std::fs::write(&file, "not json").unwrap();
        let appearance = Stored::<Appearance>::open(folder.path());
        assert_eq!(appearance.get(), Appearance::default());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not json");

        appearance.change(|appearance| appearance.preview_width = 321);
        assert_eq!(Stored::<Appearance>::open(folder.path()).get().preview_width, 321);
    }

    #[test]
    fn a_change_survives_a_reload_and_creates_the_folder() {
        let folder = TestFolder::new();
        let nested = folder.path().join("nested");
        let reader = Stored::<ReaderSettings>::open(&nested);
        reader.change(|settings| settings.default_double = true);
        assert!(Stored::<ReaderSettings>::open(&nested).get().default_double);
        assert!(!nested.join("reader.json.part").exists());
    }

    #[test]
    fn a_second_read_does_not_touch_the_disk() {
        let folder = TestFolder::new();
        Stored::<UploadSettings>::open(folder.path()).change(|settings| settings.scroll_step = 77);
        let upload = Stored::<UploadSettings>::open(folder.path());
        std::fs::remove_file(folder.path().join("upload.json")).unwrap();
        assert_eq!(upload.get().scroll_step, 77);
        assert_eq!(upload.read(|settings| settings.scroll_step), 77);
        assert_eq!(upload.clone().get().scroll_step, 77);
    }

    #[test]
    fn a_failed_write_keeps_the_change_in_memory() {
        let folder = TestFolder::new();
        // A file where the data folder should be.
        let blocked = folder.path().join("blocked");
        std::fs::write(&blocked, "").unwrap();
        let upload = Stored::<UploadSettings>::open(&blocked);
        upload.change(|settings| settings.scroll_step = 12);
        assert_eq!(upload.get().scroll_step, 12);
    }

    #[test]
    fn the_four_files_have_their_names() {
        let folder = TestFolder::new();
        let local = LocalSettings::open_in(folder.path());
        local.reader.change(|_| {});
        local.upload.change(|_| {});
        local.appearance.change(|_| {});
        local.login.change(|_| {});
        for name in ["reader.json", "upload.json", "appearance.json", "login.json"] {
            assert!(folder.path().join(name).is_file(), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_the_login_file() {
        use std::os::unix::fs::PermissionsExt;
        let folder = TestFolder::new();
        Stored::<LoginValues>::open(folder.path()).change(|values| values.refresh_token = "token".into());
        let mode = |name: &str| {
            std::fs::metadata(folder.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("login.json"), 0o600);
        Stored::<UploadSettings>::open(folder.path()).change(|_| {});
        assert_ne!(mode("upload.json"), 0o600);
    }
}
