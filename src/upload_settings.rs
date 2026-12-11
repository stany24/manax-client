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

/// A mouse button a shortcut can be bound to; back and forward move in the history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// What triggers an action of the manual cleanup, as C# `Shortcut`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Shortcut {
    Button(Button),
    /// A key name, as `key_name` gives it.
    Key(String),
}

/// The name of the key of a Slint key event; `None` for the modifiers and the keys that cannot be bound.
pub fn key_name(text: &str) -> Option<String> {
    use slint::platform::Key;
    let named = [
        (Key::LeftArrow, "Left"),
        (Key::RightArrow, "Right"),
        (Key::UpArrow, "Up"),
        (Key::DownArrow, "Down"),
        (Key::Delete, "Delete"),
        (Key::Backspace, "Backspace"),
        (Key::Return, "Enter"),
        (Key::Tab, "Tab"),
        (Key::Home, "Home"),
        (Key::End, "End"),
        (Key::PageUp, "PageUp"),
        (Key::PageDown, "PageDown"),
    ];
    for (key, name) in named {
        if text.chars().eq([char::from(key)]) {
            return Some(name.into());
        }
    }
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(' '), None) => Some("Space".into()),
        (Some(c), None) if !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(&c) => {
            Some(c.to_uppercase().collect())
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrushShape {
    #[default]
    Circle,
    Rectangle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Shortcuts {
    pub merge: Shortcut,
    pub delete: Shortcut,
    pub delete_up_to: Shortcut,
    pub edit: Shortcut,
    pub next_chapter: Shortcut,
    pub previous_chapter: Shortcut,
    pub move_up: Shortcut,
    pub move_down: Shortcut,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            merge: Shortcut::Key("M".into()),
            delete: Shortcut::Button(Button::Right),
            delete_up_to: Shortcut::Button(Button::Middle),
            edit: Shortcut::Button(Button::Left),
            next_chapter: Shortcut::Key("Right".into()),
            previous_chapter: Shortcut::Key("Left".into()),
            move_up: Shortcut::Key("Up".into()),
            move_down: Shortcut::Key("Down".into()),
        }
    }
}

impl Shortcuts {
    /// In the order the settings list them.
    pub fn all(&self) -> [&Shortcut; 8] {
        [
            &self.merge,
            &self.delete,
            &self.delete_up_to,
            &self.edit,
            &self.next_chapter,
            &self.previous_chapter,
            &self.move_up,
            &self.move_down,
        ]
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut Shortcut> {
        [
            &mut self.merge,
            &mut self.delete,
            &mut self.delete_up_to,
            &mut self.edit,
            &mut self.next_chapter,
            &mut self.previous_chapter,
            &mut self.move_up,
            &mut self.move_down,
        ]
        .into_iter()
        .nth(index)
    }
}

/// The pencil of the image editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Pencil {
    /// The diameter of the circle, the width of the rectangle.
    pub size: u32,
    /// The height of the rectangle.
    pub height: u32,
    pub shape: BrushShape,
    /// Red, green and blue.
    pub color: [u8; 3],
}

impl Default for Pencil {
    fn default() -> Self {
        Self {
            size: 5,
            height: 5,
            shape: BrushShape::Circle,
            color: [255; 3],
        }
    }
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
    pub shortcuts: Shortcuts,
    pub show_merge_button: bool,
    pub pencil: Pencil,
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
            shortcuts: Shortcuts::default(),
            show_merge_button: true,
            pencil: Pencil::default(),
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
    use super::{UploadSettings, ZoomMode, key_name, load, save};
    use crate::storage::TestFolder;

    #[test]
    fn keys_are_named_and_modifiers_are_not() {
        assert_eq!(key_name("m").as_deref(), Some("M"));
        let left = slint::SharedString::from(slint::platform::Key::LeftArrow);
        assert_eq!(key_name(&left).as_deref(), Some("Left"));
        let control = slint::SharedString::from(slint::platform::Key::Control);
        assert_eq!(key_name(&control), None);
    }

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
