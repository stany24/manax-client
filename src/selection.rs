//! The series selected in a grid, to act on them together.

use std::collections::HashSet;

#[derive(Default)]
pub struct Selection {
    active: bool,
    ids: HashSet<i64>,
    /// Where a range starts: the serie last picked on its own.
    anchor: Option<i64>,
}

impl Selection {
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn contains(&self, id: i64) -> bool {
        self.ids.contains(&id)
    }

    pub fn count(&self) -> usize {
        self.ids.len()
    }

    pub fn start(&mut self) {
        self.active = true;
    }

    /// Selects nothing and ends the selection mode.
    pub fn leave(&mut self) {
        *self = Self::default();
    }

    /// Picks a serie among those `shown`, in selection mode from now on. With `range`, every serie from the one last
    /// picked to it is selected; else it is selected, or no longer. Unselecting the last one ends the mode.
    pub fn pick(&mut self, shown: &[i64], id: i64, range: bool) {
        self.active = true;
        let position = |id: i64| shown.iter().position(|shown| *shown == id);
        let ends = self.anchor.filter(|_| range).and_then(position).zip(position(id));
        if let Some((one, other)) = ends {
            self.ids.extend(&shown[one.min(other)..=one.max(other)]);
            return;
        }
        self.anchor = Some(id);
        if !self.ids.remove(&id) {
            self.ids.insert(id);
        } else if self.ids.is_empty() {
            self.leave();
        }
    }

    pub fn select_all(&mut self, shown: &[i64]) {
        self.ids.extend(shown);
    }

    /// Drops the series no longer shown: nothing acts on a serie the user does not see. Losing the last one selected
    /// ends the mode.
    pub fn retain(&mut self, shown: impl Fn(i64) -> bool) {
        let before = self.ids.len();
        self.ids.retain(|id| shown(*id));
        if before > 0 && self.ids.is_empty() {
            self.leave();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Selection;

    const SHOWN: [i64; 5] = [5, 3, 8, 1, 9];

    fn selected(selection: &Selection) -> Vec<i64> {
        SHOWN.into_iter().filter(|id| selection.contains(*id)).collect()
    }

    #[test]
    fn unselecting_the_last_serie_ends_the_mode() {
        let mut selection = Selection::default();
        selection.pick(&SHOWN, 3, false);
        assert!(selection.is_active());
        assert_eq!(selected(&selection), [3]);
        selection.pick(&SHOWN, 8, false);
        selection.pick(&SHOWN, 3, false);
        assert!(selection.is_active());
        selection.pick(&SHOWN, 8, false);
        assert_eq!((selection.count(), selection.is_active()), (0, false));
    }

    #[test]
    fn losing_every_serie_to_the_filter_ends_the_mode() {
        let mut selection = Selection::default();
        selection.start();
        // Started with none selected: a change of the grid leaves it running.
        selection.retain(|_| false);
        assert!(selection.is_active());
        selection.pick(&SHOWN, 3, false);
        selection.retain(|id| id != 3);
        assert_eq!((selection.count(), selection.is_active()), (0, false));
    }

    #[test]
    fn a_range_goes_from_the_serie_last_picked_either_way() {
        let mut selection = Selection::default();
        selection.pick(&SHOWN, 8, false);
        selection.pick(&SHOWN, 9, true);
        assert_eq!(selected(&selection), [8, 1, 9]);
        selection.pick(&SHOWN, 5, true);
        assert_eq!(selected(&selection), SHOWN);
    }

    #[test]
    fn a_range_without_a_start_picks_one_serie() {
        let mut selection = Selection::default();
        selection.pick(&SHOWN, 1, true);
        assert_eq!(selected(&selection), [1]);
        // The start is gone from the grid.
        selection.pick(&[5, 3], 3, true);
        assert_eq!(selection.count(), 2);
    }

    #[test]
    fn hidden_series_are_dropped_and_leaving_forgets_everything() {
        let mut selection = Selection::default();
        selection.select_all(&SHOWN);
        selection.retain(|id| id > 4);
        assert_eq!(selected(&selection), [5, 8, 9]);
        selection.start();
        selection.leave();
        assert_eq!((selection.count(), selection.is_active()), (0, false));
    }
}
