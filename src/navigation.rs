//! The pages of the history. Each page owns its state, so going back finds it as it was left; it binds that state to
//! the view of its kind when opened, and saves its scroll position (and releases what it can) when closed.

use std::rc::Rc;

use crate::app::App;
use crate::browse::BrowsePage;
use crate::chapters::ChaptersPage;
use crate::reader::ReaderPage;
use crate::series::SeriesPage;
use crate::{Screen, Section, browse, chapters, reader};

#[derive(Clone)]
pub enum Page {
    /// The home page: the recent tab and one tab per library.
    Browse(Rc<BrowsePage>),
    Chapters(Rc<ChaptersPage>),
    Reader(Rc<ReaderPage>),
    /// A sidebar page that is not built yet.
    Placeholder(Section),
}

impl Page {
    pub fn screen(&self) -> Screen {
        match self {
            Page::Browse(_) => Screen::Browse,
            Page::Chapters(_) => Screen::Chapters,
            Page::Reader(_) => Screen::Reader,
            Page::Placeholder(_) => Screen::Placeholder,
        }
    }

    /// The sidebar entry shown as selected.
    pub fn section(&self) -> Section {
        match self {
            Page::Browse(_) => Section::Home,
            Page::Chapters(_) | Page::Reader(_) => Section::None,
            Page::Placeholder(section) => *section,
        }
    }

    /// Runs each time the page becomes the current one, including when Back or Forward returns to it.
    pub fn opened(&self, app: &Rc<App>) {
        match self {
            Page::Browse(page) => browse::opened(app, page),
            Page::Chapters(page) => chapters::opened(app, page),
            Page::Reader(page) => reader::opened(app, page),
            Page::Placeholder(_) => {}
        }
    }

    /// Runs each time the page stops being the current one; it stays in the history.
    pub fn closed(&self, app: &Rc<App>) {
        match self {
            Page::Browse(page) => browse::closed(app, page),
            Page::Chapters(page) => chapters::closed(app, page),
            Page::Reader(page) => reader::closed(app, page),
            Page::Placeholder(_) => {}
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Page::Browse(_) => "browse",
            Page::Chapters(_) => "chapters",
            Page::Reader(_) => "reader",
            Page::Placeholder(_) => "placeholder",
        }
    }
}

impl App {
    /// Opens a new page after the current one; the pages ahead of it are dropped.
    pub fn open_page(self: &Rc<Self>, page: Page) {
        self.close_current();
        self.history.borrow_mut().open(page);
        self.open_current();
    }

    pub fn go_back(self: &Rc<Self>) {
        if !self.history.borrow().can_go_back() {
            return;
        }
        self.close_current();
        self.history.borrow_mut().go_back();
        self.open_current();
    }

    pub fn go_forward(self: &Rc<Self>) {
        if !self.history.borrow().can_go_forward() {
            return;
        }
        self.close_current();
        self.history.borrow_mut().go_forward();
        self.open_current();
    }

    /// Closes the current page and forgets the history, as when the session ends.
    pub fn clear_history(self: &Rc<Self>) {
        self.close_current();
        self.history.borrow_mut().clear();
        self.update_navigation();
    }

    pub fn current_page(&self) -> Option<Page> {
        self.history.borrow().current().cloned()
    }

    pub fn current_browse(&self) -> Option<Rc<BrowsePage>> {
        match self.current_page() {
            Some(Page::Browse(page)) => Some(page),
            _ => None,
        }
    }

    /// The grid on screen: the one of the library tab shown.
    pub fn current_series(&self) -> Option<Rc<SeriesPage>> {
        self.current_browse().and_then(|page| page.grid())
    }

    pub fn current_chapters(&self) -> Option<Rc<ChaptersPage>> {
        match self.current_page() {
            Some(Page::Chapters(page)) => Some(page),
            _ => None,
        }
    }

    pub fn current_reader(&self) -> Option<Rc<ReaderPage>> {
        match self.current_page() {
            Some(Page::Reader(page)) => Some(page),
            _ => None,
        }
    }

    fn close_current(self: &Rc<Self>) {
        if let Some(page) = self.current_page() {
            tracing::info!(page = page.name(), "closed");
            page.closed(self);
        }
    }

    fn open_current(self: &Rc<Self>) {
        let Some(page) = self.current_page() else {
            return;
        };
        // What the user was doing, for the log of a bug report.
        tracing::info!(page = page.name(), "opened");
        self.update_navigation();
        page.opened(self);
    }

    fn update_navigation(&self) {
        let window = self.window();
        let history = self.history.borrow();
        window.set_can_go_back(history.can_go_back());
        window.set_can_go_forward(history.can_go_forward());
        if let Some(page) = history.current() {
            window.set_section(page.section());
            window.set_screen(page.screen());
        }
    }
}
