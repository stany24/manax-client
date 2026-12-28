//! Named conversions between Slint's `i32` and Rust's indexes, counts and ids.

/// An index coming from the UI, `None` when negative (Slint's "nothing selected" is -1).
pub fn ui_index(index: i32) -> Option<usize> {
    usize::try_from(index).ok()
}

/// A count or setting coming from the UI as a `usize`, `u32` or `u64`; a negative one becomes zero.
pub fn from_ui<T: From<u16> + TryFrom<i32>>(value: i32) -> T {
    T::try_from(value).unwrap_or_else(|_| T::from(0))
}

/// An index, count, id or number for the UI, saturated to `i32`'s range rather than wrapped. An id out of range
/// becomes `i32::MAX`, which matches no row instead of a wrong one.
pub fn to_ui<T: TryInto<i32> + PartialOrd + Default + Copy>(value: T) -> i32 {
    value
        .try_into()
        .unwrap_or(if value < T::default() { i32::MIN } else { i32::MAX })
}

/// The number of a chapter for the UI: -1 for a special one, which goes by its title.
pub fn chapter_to_ui(number: Option<u32>) -> i32 {
    number.map_or(-1, to_ui)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_index_refuses_a_negative_index() {
        assert_eq!(ui_index(-1), None);
        assert_eq!(ui_index(0), Some(0));
        assert_eq!(ui_index(7), Some(7));
    }

    #[test]
    fn to_ui_saturates_instead_of_wrapping() {
        assert_eq!(to_ui(12_usize), 12);
        assert_eq!(to_ui(usize::MAX), i32::MAX);
        assert_eq!(to_ui(3_000_000_000_u32), i32::MAX);
        assert_eq!(to_ui(-5_i64), -5);
        assert_eq!(to_ui(5_000_000_000_i64), i32::MAX);
        assert_eq!(to_ui(-5_000_000_000_i64), i32::MIN);
    }

    #[test]
    fn from_ui_turns_a_negative_count_into_zero() {
        assert_eq!(from_ui::<usize>(4), 4);
        assert_eq!(from_ui::<usize>(-3), 0);
        assert_eq!(from_ui::<u32>(-1), 0);
    }
}
