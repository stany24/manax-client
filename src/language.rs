//! The language of the texts. They are written in English with `@tr` in `ui/`, translated in
//! `translations/<lang>/LC_MESSAGES/manax-client-ui.po` and compiled in by `ui/build.rs`. Slint starts on the OS language
//! when it has it, else English; the language the user picked is saved in the appearance and selected at start. Texts
//! set from Rust are keys of `Texts` (`ui/texts.slint`), translated in the views.

use slint::ComponentHandle;

use crate::local_settings::Stored;
use crate::theme::Appearance;
use crate::{AppWindow, Languages};

/// Selects the saved language, if any, and saves it each time the user picks one.
pub fn attach(window: &AppWindow, appearance: &Stored<Appearance>) {
    if let Some(code) = appearance.read(|appearance| appearance.language.clone()) {
        select(&code);
    }
    let stored = appearance.clone();
    window.global::<Languages>().on_chosen(move |code| {
        if select(&code) {
            stored.change(|appearance| appearance.language = Some(code.into()));
        }
    });
}

/// Whether the language is bundled; else the texts stay as they are.
fn select(code: &str) -> bool {
    match slint::select_bundled_translation(code) {
        Ok(()) => {
            tracing::info!(%code, "language selected");
            true
        }
        Err(error) => {
            tracing::warn!(%code, %error, "language not selected");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use manax_library::ErrorCode;

    /// A text to translate: its context (empty if none), its English text and, if plural, its English plural.
    type Msg = (String, String, Option<String>);

    const ROOT: &str = env!("CARGO_MANIFEST_DIR");

    fn read(path: impl AsRef<Path>) -> String {
        std::fs::read_to_string(Path::new(ROOT).join(path)).unwrap()
    }

    /// Reads the string literal starting at `text`, returns its value and the rest.
    fn literal(text: &str) -> (String, &str) {
        let text = text.trim_start().strip_prefix('"').expect("a string literal");
        let mut value = String::new();
        let mut chars = text.char_indices();
        while let Some((index, c)) = chars.next() {
            match c {
                '"' => return (value, &text[index + 1..]),
                '\\' => match chars.next().unwrap().1 {
                    'n' => value.push('\n'),
                    other => value.push(other),
                },
                c => value.push(c),
            }
        }
        panic!("unterminated string literal");
    }

    /// Every `@tr` of the `.slint` files.
    fn ui_texts() -> HashSet<Msg> {
        let mut texts = HashSet::new();
        for entry in std::fs::read_dir(Path::new(ROOT).join("ui")).unwrap() {
            let path = entry.unwrap().path();
            // Fonts and icons are in folders of their own.
            if path.extension().is_none_or(|extension| extension != "slint") {
                continue;
            }
            let source = std::fs::read_to_string(path).unwrap();
            for (_, rest) in source
                .match_indices("@tr(")
                .map(|(index, _)| source.split_at(index + 4))
            {
                let (first, rest) = literal(rest);
                let (context, id, rest) = match rest.trim_start().strip_prefix("=>") {
                    Some(rest) => {
                        let (id, rest) = literal(rest);
                        (first, id, rest)
                    }
                    None => (String::new(), first, rest),
                };
                let plural = rest.trim_start().strip_prefix('|').map(|rest| literal(rest).0);
                texts.insert((context, id, plural));
            }
        }
        texts
    }

    /// The codes of the bundled languages, sorted.
    fn bundled() -> Vec<String> {
        let mut bundled: Vec<String> = std::fs::read_dir(Path::new(ROOT).join("translations"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        bundled.sort();
        bundled
    }

    /// The catalog of a language: each text with its translations (one per plural form).
    fn catalog(language: &str) -> HashMap<Msg, Vec<String>> {
        let po = read(format!("translations/{language}/LC_MESSAGES/manax-client-ui.po"));
        let mut catalog = HashMap::new();
        for block in po.split("\n\n") {
            let (mut context, mut id, mut plural, mut translations) = (String::new(), None, None, Vec::new());
            // Lines starting with a quote only continue the header.
            for line in block.lines().filter(|line| !line.starts_with(['#', '"'])) {
                let (keyword, rest) = line.split_once(' ').expect("one-line entries");
                let value = literal(rest).0;
                match keyword {
                    "msgctxt" => context = value,
                    "msgid" => id = Some(value),
                    "msgid_plural" => plural = Some(value),
                    _ if keyword.starts_with("msgstr") => translations.push(value),
                    _ => panic!("unknown po keyword {keyword}"),
                }
            }
            match id {
                // The header.
                Some(id) if id.is_empty() => {}
                Some(id) => assert!(
                    catalog.insert((context, id, plural), translations).is_none(),
                    "duplicate"
                ),
                None => {}
            }
        }
        catalog
    }

    /// The keys of `Texts.text` and their English text.
    fn keys() -> HashMap<String, String> {
        read("ui/texts.slint")
            .lines()
            .filter_map(|line| line.trim().strip_prefix("if key == "))
            .filter_map(|rest| {
                let (key, rest) = literal(rest);
                let rest = rest.trim_start().strip_prefix("{ return @tr(")?;
                Some((key, literal(rest).0))
            })
            .collect()
    }

    fn translated(catalog: &HashMap<Msg, Vec<String>>, text: &Msg) -> bool {
        catalog
            .get(text)
            .is_some_and(|translations| !translations.is_empty() && translations.iter().all(|t| !t.is_empty()))
    }

    #[test]
    fn every_error_code_has_a_text_in_every_language() {
        let keys = keys();
        // The codes are small numbers; `from_code` only knows the defined ones.
        let codes: Vec<ErrorCode> = (0..10_000).filter_map(ErrorCode::from_code).collect();
        assert!(codes.len() > 50);
        for language in bundled() {
            let catalog = catalog(&language);
            let missing: Vec<&str> = codes
                .iter()
                .map(|code| code.name())
                .filter(|name| {
                    keys.get(*name)
                        .is_none_or(|english| !translated(&catalog, &(String::new(), english.clone(), None)))
                })
                .collect();
            assert!(missing.is_empty(), "no text in {language} for {missing:?}");
        }
    }

    #[test]
    fn every_text_is_translated() {
        for language in bundled() {
            let catalog = catalog(&language);
            let mut missing: Vec<Msg> = ui_texts()
                .into_iter()
                .filter(|text| !translated(&catalog, text))
                .collect();
            missing.sort();
            assert!(missing.is_empty(), "not translated in {language}: {missing:?}");
        }
    }

    #[test]
    fn every_translation_is_used() {
        let texts = ui_texts();
        for language in bundled() {
            let mut unused: Vec<Msg> = catalog(&language)
                .into_keys()
                .filter(|text| !texts.contains(text))
                .collect();
            unused.sort();
            assert!(
                unused.is_empty(),
                "translated in {language} but not in the UI: {unused:?}"
            );
        }
    }

    #[test]
    fn an_unknown_key_is_an_unexpected_error() {
        let texts = read("ui/texts.slint");
        let function = texts.split("export global Languages").next().unwrap();
        let last = function
            .lines()
            .rfind(|line| line.trim().starts_with("return "))
            .unwrap();
        assert_eq!(last.trim(), r#"return @tr("Unexpected error: {}", key);"#);
    }

    #[test]
    fn the_languages_are_english_and_the_bundled_ones() {
        let texts = read("ui/texts.slint");
        let line = texts
            .lines()
            .find(|line| line.contains("property <[string]> codes:"))
            .unwrap();
        let codes = line.split_once(':').unwrap().1.trim().trim_end_matches(';');
        let expected = std::iter::once("en".to_string())
            .chain(bundled())
            .map(|code| format!("\"{code}\""));
        assert_eq!(codes, format!("[{}]", expected.collect::<Vec<_>>().join(", ")));
    }
}
