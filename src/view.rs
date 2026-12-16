//! How a page follows the store: hidden, it ignores the changes; shown, it loads again and renders on `Resync`,
//! `Permissions` and `Features`, and renders on the changes it shows.

use std::rc::Rc;

use crate::app::App;
use crate::store::Change;

pub trait View: 'static {
    fn shown(&self) -> bool;
    /// Asks the store for what the page shows; asking again does nothing for what only has to be there.
    fn load(app: &Rc<App>, page: &Rc<Self>);
    /// Whether `change` alters what the page shows.
    fn shows(&self, change: &Change) -> bool;
    fn render(app: &Rc<App>, page: &Rc<Self>);
    /// Runs first on every change, shown or not: picture invalidation, error keys, page-only reloads.
    fn react(_app: &Rc<App>, _page: &Rc<Self>, _change: &Change) {}
}

/// What a change asks of a page.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Ignore,
    Render,
    LoadAndRender,
}

pub fn step(shown: bool, change: &Change, shows: bool) -> Step {
    match change {
        _ if !shown => Step::Ignore,
        Change::Resync | Change::Permissions | Change::Features => Step::LoadAndRender,
        _ if shows => Step::Render,
        _ => Step::Ignore,
    }
}

/// Has the page follow the store as long as it lives.
pub fn subscribe<V: View>(app: &Rc<App>, page: &Rc<V>) {
    app.store().subscribe(page, follow::<V>);
}

/// Loads and renders a page just opened.
pub fn open<V: View>(app: &Rc<App>, page: &Rc<V>) {
    V::load(app, page);
    V::render(app, page);
}

fn follow<V: View>(app: &Rc<App>, page: &Rc<V>, change: &Change) {
    V::react(app, page, change);
    match step(page.shown(), change, page.shows(change)) {
        Step::Ignore => {}
        Step::Render => V::render(app, page),
        Step::LoadAndRender => open(app, page),
    }
}

#[cfg(test)]
mod tests {
    use super::{Step, step};
    use crate::store::Change;

    const RELOADS: [Change; 3] = [Change::Resync, Change::Permissions, Change::Features];

    #[test]
    fn a_hidden_page_ignores_everything() {
        for change in RELOADS.iter().chain([&Change::SeriesLoaded]) {
            assert_eq!(step(false, change, true), Step::Ignore);
            assert_eq!(step(false, change, false), Step::Ignore);
        }
    }

    #[test]
    fn a_shown_page_loads_again_whether_it_shows_the_change_or_not() {
        for change in &RELOADS {
            assert_eq!(step(true, change, true), Step::LoadAndRender);
            assert_eq!(step(true, change, false), Step::LoadAndRender);
        }
    }

    #[test]
    fn a_shown_page_renders_only_what_it_shows() {
        assert_eq!(step(true, &Change::SeriesLoaded, true), Step::Render);
        assert_eq!(step(true, &Change::SeriesLoaded, false), Step::Ignore);
    }
}
