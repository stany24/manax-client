//! The About page: the version, Slint's attribution (its royalty-free license asks for `AboutSlint`) and the licenses
//! of the dependencies, from `packaging/third-party-licenses.json` (written by `packaging/licenses.sh`) and of the
//! fonts.

use std::rc::Rc;

use serde::Deserialize;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::App;
use crate::ui_int::to_ui;
use crate::{AboutData, AppWindow, LicenseGroup, LicenseText};

const DEPENDENCIES: &str = include_str!("../packaging/third-party-licenses.json");
const FONT_LICENSE: &str = "SIL Open Font License 1.1";
const FONTS: [(&str, &str); 2] = [
    ("Inter", include_str!("../ui/fonts/Inter-OFL.txt")),
    ("Space Grotesk", include_str!("../ui/fonts/SpaceGrotesk-OFL.txt")),
];

/// One license text and the crates under it, as `licenses.sh` writes them.
#[derive(Deserialize)]
struct Entry {
    name: String,
    crates: Vec<String>,
    text: String,
}

pub fn attach(window: &AppWindow) {
    window
        .global::<AboutData>()
        .set_version(env!("CARGO_PKG_VERSION").into());
}

/// Fills the licenses the first time the page opens: they are large, and most sessions never show them.
pub fn opened(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<AboutData>();
    if data.get_licenses().row_count() == 0 {
        data.set_licenses(ModelRc::new(VecModel::from(groups(entries()))));
    }
}

/// The licenses of the dependencies, then of the fonts.
fn entries() -> Vec<Entry> {
    let mut entries: Vec<Entry> = serde_json::from_str(DEPENDENCIES).expect("third-party-licenses.json is valid");
    entries.extend(FONTS.map(|(font, text)| Entry {
        name: FONT_LICENSE.into(),
        crates: vec![font.into()],
        text: text.into(),
    }));
    entries
}

/// One group per license, in the order of the entries, which are sorted by license.
fn groups(entries: Vec<Entry>) -> Vec<LicenseGroup> {
    let mut groups: Vec<(String, usize, Vec<LicenseText>)> = Vec::new();
    for entry in entries {
        let text = LicenseText {
            crates: entry.crates.join(", ").into(),
            text: entry.text.into(),
        };
        match groups.last_mut() {
            Some((name, count, texts)) if *name == entry.name => {
                *count += entry.crates.len();
                texts.push(text);
            }
            _ => groups.push((entry.name, entry.crates.len(), vec![text])),
        }
    }
    groups
        .into_iter()
        .map(|(name, count, texts)| LicenseGroup {
            name: name.into(),
            count: to_ui(count),
            texts: ModelRc::new(VecModel::from(texts)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// The `name version` of each package of the lock file.
    fn locked() -> HashSet<String> {
        let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock")).unwrap();
        let mut packages = HashSet::new();
        let mut name = None;
        for line in lock.lines() {
            if let Some(value) = line.strip_prefix("name = ") {
                name = Some(value.trim_matches('"').to_owned());
            } else if let (Some(value), Some(name)) = (line.strip_prefix("version = "), name.take()) {
                packages.insert(format!("{name} {}", value.trim_matches('"')));
            }
        }
        packages
    }

    #[test]
    fn the_licenses_follow_the_lock_file() {
        let locked = locked();
        let stale: Vec<String> = entries()
            .into_iter()
            .filter(|entry| entry.name != FONT_LICENSE)
            .flat_map(|entry| entry.crates)
            .filter(|krate| !locked.contains(krate))
            .collect();
        assert!(
            stale.is_empty(),
            "run packaging/licenses.sh: {stale:?} are no longer locked"
        );
    }

    #[test]
    fn slint_is_listed_under_its_royalty_free_license() {
        let entries = entries();
        let slint = entries
            .iter()
            .find(|entry| entry.crates.iter().any(|krate| krate.starts_with("slint ")))
            .expect("slint is listed");
        assert_eq!(slint.name, "Slint Royalty-free License 2.0");
        assert!(slint.text.contains("Royalty-free"));
    }

    #[test]
    fn each_license_is_one_group_with_its_texts() {
        let groups = groups(entries());
        let names: Vec<String> = groups.iter().map(|group| group.name.to_string()).collect();
        let unique: HashSet<&String> = names.iter().collect();
        assert_eq!(names.len(), unique.len(), "{names:?}");
        assert!(names.iter().any(|name| name == FONT_LICENSE));
        assert!(
            groups
                .iter()
                .all(|group| group.count > 0 && group.texts.row_count() > 0)
        );
    }
}
