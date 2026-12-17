//! The bounds of the numeric fields of the server's forms: the library's tables, handed to the window.

use manax_library::dto::bounds::Bounded;

use crate::ui_int::to_ui;
use crate::{Bounds, ServerSettingsData};

/// Sets the bounds of one field of the form.
pub type Slot = for<'a> fn(&ServerSettingsData<'a>, Bounds);

/// The bounds of a field that has none: every number.
pub fn unbounded() -> Bounds {
    Bounds {
        minimum: 0,
        maximum: i32::MAX,
    }
}

/// Hands the bounds of every field of `T` that has a slot to the window, the ones following another field being
/// worked out over the values of `values`.
pub fn show<T: Bounded>(data: &ServerSettingsData, values: &T, slots: &[(&str, Slot)]) {
    for field in T::FIELDS {
        if let Some((_, set)) = slots.iter().find(|(name, _)| *name == field.name) {
            let range = field.range(values);
            set(
                data,
                Bounds {
                    minimum: to_ui(*range.start()),
                    maximum: to_ui(*range.end()),
                },
            );
        }
    }
}

/// `values` with each field brought inside its bound, in the order of the table: one that follows another is held
/// to the other's value as it is left.
pub fn clamp<T: Bounded>(values: &mut T) {
    for field in T::FIELDS {
        let range = field.range(values);
        let value = (field.get)(values);
        (field.set)(values, value.clamp(*range.start(), *range.end()));
    }
}

/// Every field of `T` has a slot, but those in `not_shown`, and every slot a field.
#[cfg(test)]
pub fn assert_covered<T: Bounded>(slots: &[(&str, Slot)], not_shown: &[&str]) {
    for field in T::FIELDS {
        let shown = slots.iter().any(|(name, _)| *name == field.name);
        assert_ne!(
            shown,
            not_shown.contains(&field.name),
            "{} has no slot, or has one it should not",
            field.name
        );
    }
    for (name, _) in slots {
        assert!(T::field(name).is_some(), "{name} is not a field");
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::limits::ServerLimitsDto;

    use super::*;

    #[test]
    fn a_value_is_brought_inside_its_bound() {
        let mut limits = ServerLimitsDto {
            session_lifetime_days: 10,
            refresh_idle_days: 30,
            min_password_length: 1,
            max_image_upload_mb: 500,
            ..ServerLimitsDto::default()
        };
        clamp(&mut limits);
        assert_eq!(limits.refresh_idle_days, 10);
        assert_eq!(limits.min_password_length, 8);
        assert_eq!(limits.max_image_upload_mb, 50);
        assert_eq!(limits.validate(), Ok(()));
    }
}
