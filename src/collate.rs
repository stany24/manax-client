//! Names compared as the C# client does (`CurrentCultureIgnoreCase`): by the Unicode collation, ignoring case but
//! not accents.

use std::cmp::Ordering;
use std::sync::OnceLock;

use icu_collator::options::{CollatorOptions, Strength};
use icu_collator::{Collator, CollatorBorrowed};

/// The order of two names.
pub fn compare(a: &str, b: &str) -> Ordering {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR
        .get_or_init(|| {
            let mut options = CollatorOptions::default();
            options.strength = Some(Strength::Secondary);
            Collator::try_new(Default::default(), options).expect("the collation data is compiled in")
        })
        .compare(a, b)
}

/// Whether `text` holds `part`, which is already lowercase, ignoring case.
pub fn contains(text: &str, part: &str) -> bool {
    text.to_lowercase().contains(part)
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::{compare, contains};

    #[test]
    fn accents_stay_with_their_letter_and_case_is_ignored() {
        let mut names = vec!["Zorro", "élan", "Eden", "fable", "Elan"];
        names.sort_by(|a, b| compare(a, b));
        assert_eq!(names, ["Eden", "Elan", "élan", "fable", "Zorro"]);
        assert_eq!(compare("ALPHA", "alpha"), Ordering::Equal);
        assert!(contains("Élan Vital", "élan"));
        assert!(!contains("Élan", "elan"));
    }
}
