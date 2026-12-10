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

/// An empty folder of a test, removed with it.
#[cfg(test)]
pub struct TestFolder(PathBuf);

#[cfg(test)]
impl TestFolder {
    pub fn new() -> Self {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("manax-client-test-{}-{count}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TestFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
