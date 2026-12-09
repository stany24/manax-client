//! Back/forward history of the pages, like a browser: opening a page drops the forward entries.

/// Entries kept behind the current page; older ones are dropped with their state.
pub const MAX_BACK: usize = 50;

pub struct History<T> {
    back: Vec<T>,
    current: Option<T>,
    forward: Vec<T>,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            back: Vec::new(),
            current: None,
            forward: Vec::new(),
        }
    }
}

impl<T> History<T> {
    pub fn current(&self) -> Option<&T> {
        self.current.as_ref()
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// Makes `entry` the current one; the previous one goes behind it.
    pub fn open(&mut self, entry: T) {
        if let Some(previous) = self.current.replace(entry) {
            self.back.push(previous);
            if self.back.len() > MAX_BACK {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }

    /// Returns whether it moved.
    pub fn go_back(&mut self) -> bool {
        let Some(previous) = self.back.pop() else {
            return false;
        };
        if let Some(current) = self.current.replace(previous) {
            self.forward.push(current);
        }
        true
    }

    /// Returns whether it moved.
    pub fn go_forward(&mut self) -> bool {
        let Some(next) = self.forward.pop() else {
            return false;
        };
        if let Some(current) = self.current.replace(next) {
            self.back.push(current);
        }
        true
    }

    /// Forgets every entry, as when the session ends: its pages must not be reachable from the next one.
    pub fn clear(&mut self) {
        self.back.clear();
        self.current = None;
        self.forward.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{History, MAX_BACK};

    #[test]
    fn back_and_forward_return_the_same_entries() {
        let mut history = History::default();
        history.open("series");
        history.open("chapters");
        history.open("reader");

        assert!(history.go_back());
        assert_eq!(history.current(), Some(&"chapters"));
        assert!(history.go_back());
        assert_eq!(history.current(), Some(&"series"));
        assert!(!history.can_go_back());
        assert!(!history.go_back());

        assert!(history.go_forward());
        assert!(history.go_forward());
        assert_eq!(history.current(), Some(&"reader"));
        assert!(!history.go_forward());
    }

    #[test]
    fn opening_a_page_drops_the_forward_entries() {
        let mut history = History::default();
        history.open(1);
        history.open(2);
        history.go_back();
        history.open(3);

        assert!(!history.can_go_forward());
        history.go_back();
        assert_eq!(history.current(), Some(&1));
    }

    #[test]
    fn the_oldest_entries_are_dropped_past_the_limit() {
        let mut history = History::default();
        for entry in 0..MAX_BACK + 10 {
            history.open(entry);
        }
        // The current entry and the `MAX_BACK` ones before it.
        while history.go_back() {}
        assert_eq!(history.current(), Some(&9));
    }

    #[test]
    fn clear_forgets_everything() {
        let mut history = History::default();
        history.open(1);
        history.open(2);
        history.clear();

        assert_eq!(history.current(), None);
        assert!(!history.can_go_back());
        assert!(!history.can_go_forward());
    }
}
