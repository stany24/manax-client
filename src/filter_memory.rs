//! The filters of the browse pages, kept until the client closes or the user signs out: one shared by every library,
//! or one per library, as the user picked in the settings (`Appearance::shared_filters`). The categories have theirs
//! apart from those of the libraries.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::filter::{Choice, Filter};

/// A filter as the grids showing it hold it: a change shows in each of them.
pub type SharedFilter = Rc<RefCell<Filter>>;

/// The filters of the tabs of a page.
#[derive(Default)]
pub struct TabFilters {
    /// The one of every tab when shared, else what a tab without its own starts from.
    base: SharedFilter,
    /// By library or category; empty when shared.
    own: HashMap<i64, SharedFilter>,
    /// The tab shown last.
    last: Option<i64>,
}

impl TabFilters {
    /// The filter of the tab, which is being shown.
    pub fn show(&mut self, tab: i64, shared: bool) -> SharedFilter {
        self.last = Some(tab);
        if shared {
            return self.base.clone();
        }
        let base = &self.base;
        self.own
            .entry(tab)
            .or_insert_with(|| Rc::new(RefCell::new(base.borrow().clone())))
            .clone()
    }

    /// Every tab takes the filter of the one shown last. Nothing is to be done the other way: without their own, the
    /// tabs start from the one they shared.
    fn share(&mut self) {
        if let Some(filter) = self.last.and_then(|tab| self.own.remove(&tab)) {
            self.base = filter;
        }
        self.own.clear();
    }

    /// Changes every filter.
    pub fn for_each(&self, mut change: impl FnMut(&mut Filter)) {
        for filter in self.own.values().chain([&self.base]) {
            change(&mut filter.borrow_mut());
        }
    }

    /// Forgets the filters of the tabs that are gone.
    pub fn keep_tabs(&mut self, kept: impl Fn(i64) -> bool) {
        self.own.retain(|&tab, _| kept(tab));
    }
}

#[derive(Default)]
pub struct FilterMemory {
    pub libraries: RefCell<TabFilters>,
    pub categories: RefCell<TabFilters>,
}

impl FilterMemory {
    /// The user now wants one filter for all.
    pub fn share(&self) {
        self.libraries.borrow_mut().share();
        self.categories.borrow_mut().share();
    }

    /// Filters every library on this tag alone, in the order it had.
    pub fn only_tag(&self, tag: i64) {
        self.libraries.borrow().for_each(|filter| {
            filter.clear();
            filter.tags.insert(tag, Choice::Included);
        });
    }

    /// Changes every filter, of the libraries and the categories.
    pub fn for_each(&self, mut change: impl FnMut(&mut Filter)) {
        self.libraries.borrow().for_each(&mut change);
        self.categories.borrow().for_each(&mut change);
    }

    /// Forgets everything, as when the session ends.
    pub fn clear(&self) {
        self.libraries.take();
        self.categories.take();
    }
}

#[cfg(test)]
mod tests {
    use super::{FilterMemory, TabFilters};
    use crate::filter::{Choice, SortMode};

    fn search(tabs: &mut TabFilters, tab: i64, shared: bool) -> String {
        tabs.show(tab, shared).borrow().search.clone()
    }

    #[test]
    fn a_shared_filter_is_the_one_of_every_tab() {
        let mut tabs = TabFilters::default();
        tabs.show(1, true).borrow_mut().search = "salt".into();
        assert_eq!(search(&mut tabs, 2, true), "salt");
    }

    #[test]
    fn an_individual_filter_is_found_again_by_its_tab_alone() {
        let mut tabs = TabFilters::default();
        tabs.show(1, false).borrow_mut().search = "salt".into();
        assert_eq!(search(&mut tabs, 2, false), "");
        assert_eq!(search(&mut tabs, 1, false), "salt");
        tabs.keep_tabs(|tab| tab != 1);
        assert_eq!(search(&mut tabs, 1, false), "");
    }

    #[test]
    fn the_filters_carry_over_when_the_setting_changes() {
        let memory = FilterMemory::default();
        {
            let mut tabs = memory.libraries.borrow_mut();
            tabs.show(1, false).borrow_mut().search = "salt".into();
            tabs.show(2, false).borrow_mut().search = "iron".into();
            tabs.show(1, false);
        }
        memory.share();
        let mut tabs = memory.libraries.borrow_mut();
        assert_eq!(search(&mut tabs, 2, true), "salt", "the one of the last library shown");

        // Back to individual: each starts from the shared one, then goes its own way.
        tabs.show(2, false).borrow_mut().search = "gold".into();
        assert_eq!(search(&mut tabs, 1, false), "salt");
        assert_eq!(search(&mut tabs, 3, false), "salt");
    }

    #[test]
    fn a_tag_replaces_the_filters_of_every_library_but_their_order() {
        let memory = FilterMemory::default();
        {
            let mut tabs = memory.libraries.borrow_mut();
            let filter = tabs.show(1, false);
            filter.borrow_mut().search = "salt".into();
            filter.borrow_mut().cycle_tag(4);
            filter.borrow_mut().sort_by(SortMode::ChapterCount);
        }
        memory.categories.borrow_mut().show(1, false).borrow_mut().search = "iron".into();
        memory.only_tag(9);
        let mut tabs = memory.libraries.borrow_mut();
        for tab in [1, 2] {
            let filter = tabs.show(tab, false);
            let filter = filter.borrow();
            assert_eq!(filter.search, "");
            assert_eq!((filter.tag(4), filter.tag(9)), (Choice::Off, Choice::Included));
        }
        assert_eq!(tabs.show(1, false).borrow().sort, SortMode::ChapterCount);
        assert_eq!(search(&mut memory.categories.borrow_mut(), 1, false), "iron");
    }

    #[test]
    fn signing_out_forgets_the_filters() {
        let memory = FilterMemory::default();
        memory.libraries.borrow_mut().show(1, true).borrow_mut().search = "salt".into();
        memory.clear();
        assert_eq!(search(&mut memory.libraries.borrow_mut(), 1, true), "");
    }
}
