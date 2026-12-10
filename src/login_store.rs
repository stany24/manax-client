//! The remembered sign-in, `login.json` in the data folder: like the C# `LoginValues`, the server address and the
//! username always, and the refresh token only when the user asked to be remembered. Never the password: a session
//! can be revoked on its own.
//!
//! Failing to remember only costs typing the password again, so these functions log their failures and never stop
//! signing in or out.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::storage;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LoginValues {
    pub address: String,
    pub username: String,
    /// Empty unless the session is to be resumed on the next start.
    pub refresh_token: String,
}

pub fn login_file() -> PathBuf {
    storage::data_folder().join("login.json")
}

/// `None` when nothing was saved, or the file cannot be read.
pub fn load(file: &Path) -> Option<LoginValues> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%error, "could not read the remembered sign-in");
            return None;
        }
    };
    serde_json::from_str(&text)
        .inspect_err(|error| tracing::warn!(%error, "could not read the remembered sign-in"))
        .ok()
}

pub fn save(file: &Path, values: &LoginValues) {
    if let Err(error) = write(file, values) {
        tracing::warn!(%error, "could not save the remembered sign-in");
    }
}

/// Forgets the saved session, keeping the address and username. With `only`, the session is forgotten only if it is
/// still that one: another instance of the client may have saved a newer one over it.
pub fn forget_session(file: &Path, only: Option<&str>) {
    let Some(values) = load(file) else { return };
    if values.refresh_token.is_empty() || only.is_some_and(|only| only != values.refresh_token) {
        return;
    }
    save(
        file,
        &LoginValues {
            refresh_token: String::new(),
            ..values
        },
    );
}

/// Written beside the file then moved over it, so a crash leaves the old file or the new one. Readable by the user
/// only: the refresh token signs in.
fn write(file: &Path, values: &LoginValues) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let partial = file.with_extension("json.partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut output = options.open(&partial)?;
    output.write_all(&serde_json::to_vec_pretty(values).map_err(std::io::Error::other)?)?;
    output.sync_all()?;
    drop(output);
    std::fs::rename(&partial, file)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{LoginValues, forget_session, load, save};

    /// A folder of its own per test, removed when dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("manax-client-login-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn values(token: &str) -> LoginValues {
        LoginValues {
            address: "http://localhost:5246".into(),
            username: "bob".into(),
            refresh_token: token.into(),
        }
    }

    #[test]
    fn saved_values_load_back() {
        let folder = Folder::new("saved");
        let file = folder.path().join("nested").join("login.json");
        assert_eq!(load(&file), None);

        save(&file, &values("token"));
        assert_eq!(load(&file), Some(values("token")));
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"refreshToken\": \"token\""), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("mode");
        let file = folder.path().join("login.json");
        save(&file, &values("token"));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn an_unreadable_file_is_nothing_saved() {
        let folder = Folder::new("unreadable");
        std::fs::create_dir_all(folder.path()).unwrap();
        let file = folder.path().join("login.json");
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(load(&file), None);
    }

    #[test]
    fn forgetting_keeps_the_address_and_username() {
        let folder = Folder::new("forget");
        let file = folder.path().join("login.json");
        save(&file, &values("token"));
        forget_session(&file, None);
        assert_eq!(load(&file), Some(values("")));
    }

    #[test]
    fn a_newer_session_is_not_forgotten() {
        let folder = Folder::new("newer");
        let file = folder.path().join("login.json");
        save(&file, &values("newer"));
        forget_session(&file, Some("older"));
        assert_eq!(load(&file), Some(values("newer")));
        forget_session(&file, Some("newer"));
        assert_eq!(load(&file), Some(values("")));
    }
}
