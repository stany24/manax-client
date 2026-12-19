//! The remembered sign-in, `login.json` in the data folder (held by [`crate::local_settings`], mode 0600): the server
//! address and the username always, and the refresh token only when the user asked to be remembered. Never the
//! password: a session can be revoked on its own.
//!
//! Failing to remember only costs typing the password again, so a failed write is logged and never stops signing in
//! or out.

use serde::{Deserialize, Serialize};

use crate::local_settings::Stored;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LoginValues {
    pub address: String,
    pub username: String,
    /// Empty unless the session is to be resumed on the next start.
    pub refresh_token: String,
}

impl LoginValues {
    /// Nothing was saved.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Forgets the saved session, keeping the address and username. With `only`, the session is forgotten only if it is
/// still that one, so a newer one saved by this client is not lost.
pub fn forget_session(login: &Stored<LoginValues>, only: Option<&str>) {
    let keep =
        login.read(|values| values.refresh_token.is_empty() || only.is_some_and(|only| only != values.refresh_token));
    if !keep {
        login.change(|values| values.refresh_token.clear());
    }
}

#[cfg(test)]
mod tests {
    use super::{LoginValues, forget_session};
    use crate::local_settings::Stored;
    use crate::storage::TestFolder;

    fn values(token: &str) -> LoginValues {
        LoginValues {
            address: "http://localhost:5246".into(),
            username: "bob".into(),
            refresh_token: token.into(),
        }
    }

    fn saved(folder: &TestFolder, token: &str) -> Stored<LoginValues> {
        let login = Stored::<LoginValues>::open(folder.path());
        login.change(|stored| *stored = values(token));
        login
    }

    #[test]
    fn nothing_saved_is_empty() {
        let folder = TestFolder::new();
        let login = Stored::<LoginValues>::open(folder.path());
        assert!(login.get().is_empty());
        assert!(!values("").is_empty());
    }

    #[test]
    fn saved_values_load_back() {
        let folder = TestFolder::new();
        saved(&folder, "token");
        assert_eq!(Stored::<LoginValues>::open(folder.path()).get(), values("token"));
        let text = std::fs::read_to_string(folder.path().join("login.json")).unwrap();
        assert!(text.contains("\"refreshToken\": \"token\""), "{text}");
    }

    #[test]
    fn an_unreadable_file_is_nothing_saved() {
        let folder = TestFolder::new();
        std::fs::write(folder.path().join("login.json"), "not json").unwrap();
        assert!(Stored::<LoginValues>::open(folder.path()).get().is_empty());
    }

    #[test]
    fn forgetting_keeps_the_address_and_username() {
        let folder = TestFolder::new();
        let login = saved(&folder, "token");
        forget_session(&login, None);
        assert_eq!(login.get(), values(""));
        assert_eq!(Stored::<LoginValues>::open(folder.path()).get(), values(""));
    }

    #[test]
    fn a_newer_session_is_not_forgotten() {
        let folder = TestFolder::new();
        let login = saved(&folder, "newer");
        forget_session(&login, Some("older"));
        assert_eq!(login.get(), values("newer"));
        forget_session(&login, Some("newer"));
        assert_eq!(login.get(), values(""));
    }
}
