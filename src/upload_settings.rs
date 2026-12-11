//! The settings of the upload pipeline, `upload.json` in the data folder, as C# `UploadSettings`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::storage;

/// How the manual cleanup page picks its starting zoom.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ZoomMode {
    /// A number of images per row.
    #[default]
    Count,
    /// The width the images should be close to.
    Width,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UploadSettings {
    /// Empty until chosen.
    pub processing_folder: PathBuf,
    pub source_folders: Vec<PathBuf>,
    pub small_image_height: u32,
    /// Extensions of the files the auto cleanup deletes.
    pub formats_to_delete: Vec<String>,
    pub zoom_mode: ZoomMode,
    pub zoom_columns: u32,
    pub zoom_image_width: u32,
    pub scroll_step: u32,
}

impl Default for UploadSettings {
    fn default() -> Self {
        Self {
            processing_folder: PathBuf::new(),
            source_folders: Vec::new(),
            small_image_height: 150,
            formats_to_delete: ["xml", "bin", "js", "css", "html", "part"].map(String::from).into(),
            zoom_mode: ZoomMode::default(),
            zoom_columns: 4,
            zoom_image_width: 300,
            scroll_step: 50,
        }
    }
}

pub fn file() -> PathBuf {
    storage::data_folder().join("upload.json")
}

/// The defaults when nothing was saved, or the file cannot be read.
pub fn load(file: &Path) -> UploadSettings {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "could not read the upload settings");
            }
            return UploadSettings::default();
        }
    };
    serde_json::from_str(&text)
        .inspect_err(|error| tracing::warn!(%error, "could not read the upload settings"))
        .unwrap_or_default()
}

/// Written then renamed, so a crash does not leave half a file.
pub fn save(file: &Path, settings: &UploadSettings) {
    let write = || -> std::io::Result<()> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let partial = file.with_extension("json.part");
        std::fs::write(&partial, serde_json::to_string_pretty(settings)?)?;
        std::fs::rename(partial, file)
    };
    if let Err(error) = write() {
        tracing::warn!(%error, "could not save the upload settings");
    }
}

#[cfg(test)]
mod tests {
    use super::{UploadSettings, ZoomMode, load, save};
    use crate::storage::TestFolder;

    #[test]
    fn saved_settings_load_back_and_missing_ones_are_the_defaults() {
        let folder = TestFolder::new();
        let file = folder.path().join("data/upload.json");
        assert_eq!(load(&file), UploadSettings::default());

        let settings = UploadSettings {
            processing_folder: "/processing".into(),
            source_folders: vec!["/a".into(), "/b".into()],
            zoom_mode: ZoomMode::Width,
            ..Default::default()
        };
        save(&file, &settings);
        assert_eq!(load(&file), settings);

        std::fs::write(&file, r#"{"scrollStep": 10}"#).unwrap();
        assert_eq!(load(&file).scroll_step, 10);
        assert_eq!(load(&file).small_image_height, 150);
    }
}
