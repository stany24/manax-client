//! Where the client keeps its files.

use std::path::PathBuf;

/// Lets tests and a second instance keep their files away from the user's.
pub const DATA_FOLDER_VARIABLE: &str = "MANAX_CLIENT_DATA_DIR";

/// The client's own folder in the user's configuration folder (`~/.config/manax-client`, `%APPDATA%\manax-client`,
/// `~/Library/Application Support/manax-client`), apart from the C# client's `ManaxClient`. Relative to the working
/// folder when the system names none.
pub fn data_folder() -> PathBuf {
    match std::env::var_os(DATA_FOLDER_VARIABLE) {
        Some(folder) if !folder.is_empty() => PathBuf::from(folder),
        _ => dirs::config_dir().unwrap_or_default().join("manax-client"),
    }
}

pub fn log_folder() -> PathBuf {
    data_folder().join("logs")
}
