//! Slint models kept up to date in place, so the items already shown stay as they are.

use slint::{Model, VecModel};

/// Makes the model hold `items`, moving the rows of the same `key` rather than rebuilding the list.
pub fn patch<T: Clone + PartialEq + 'static, K: PartialEq>(model: &VecModel<T>, items: Vec<T>, key: impl Fn(&T) -> K) {
    let count = items.len();
    for (index, item) in items.into_iter().enumerate() {
        let wanted = key(&item);
        let found = (index..model.row_count()).find(|&row| model.row_data(row).is_some_and(|old| key(&old) == wanted));
        match found {
            Some(row) => {
                if row != index {
                    let old = model.remove(row);
                    model.insert(index, old);
                }
                if model.row_data(index).as_ref() != Some(&item) {
                    model.set_row_data(index, item);
                }
            }
            None => model.insert(index, item),
        }
    }
    while model.row_count() > count {
        model.remove(count);
    }
}

#[cfg(test)]
mod tests {
    use slint::{Model, VecModel};

    use super::patch;

    #[test]
    fn rows_are_moved_added_changed_and_dropped() {
        let model = VecModel::from(vec![(1, "a"), (2, "b"), (3, "c")]);
        patch(&model, vec![(3, "c"), (4, "d"), (1, "A")], |item| item.0);
        assert_eq!(model.iter().collect::<Vec<_>>(), [(3, "c"), (4, "d"), (1, "A")]);
        patch(&model, Vec::new(), |item| item.0);
        assert_eq!(model.row_count(), 0);
    }
}
