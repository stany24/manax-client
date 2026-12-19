//! The password rule in the forms: the library's `check` with the length the server told.

use manax_library::dto::limits::PasswordRulesDto;
use manax_library::password::{self, PasswordCheck};

use crate::PasswordChecks;
use crate::ui_int::from_ui;

/// The parts of the rule `password` meets, with the server's `min_length` (0 while unknown: the server checks the
/// length anyway).
pub fn check(password: &str, min_length: i32) -> PasswordCheck {
    password::check(
        password,
        &PasswordRulesDto {
            min_length: from_ui(min_length),
        },
    )
}

/// What the checklist of the form shows.
pub fn shown(check: PasswordCheck) -> PasswordChecks {
    PasswordChecks {
        long_enough: check.long_enough,
        lowercase: check.lowercase,
        uppercase: check.uppercase,
        digit_or_special: check.digit_or_special,
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::limits::PasswordRulesDto;
    use manax_library::password::{generate, is_valid};

    use super::check;

    #[test]
    fn the_form_refuses_what_the_server_refuses() {
        let rules = PasswordRulesDto { min_length: 12 };
        let min_length = 12;
        for password in [
            "",
            "short",
            "alllowercaseletters",
            "NOLOWERCASE-1234",
            "NoDigitNorSymbol",
            "Aa1-Aa1-Aa1",
        ] {
            assert!(!check(password, min_length).passes(), "{password}");
            assert!(!is_valid(password, &rules), "{password}");
        }
        for password in ["Correct-horse-1", "Aa1-Aa1-Aa1-"] {
            assert!(check(password, min_length).passes(), "{password}");
            assert!(is_valid(password, &rules), "{password}");
        }
    }

    #[test]
    fn a_length_not_told_yet_is_not_checked() {
        assert!(check("Aa1", 0).passes());
        assert!(!check("Aa1", 8).passes());
    }

    #[test]
    fn a_generated_password_passes() {
        for min_length in [0, 14, 30] {
            let rules = PasswordRulesDto {
                min_length: min_length as u32,
            };
            assert!(check(&generate(&rules), min_length).passes(), "{min_length}");
        }
    }
}
