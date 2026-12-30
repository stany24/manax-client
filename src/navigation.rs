//! The pages of the history. Each page owns its state, so going back finds it as it was left; it binds that state to
//! the view of its kind when opened, and saves its scroll position (and releases what it can) when closed.

use std::rc::Rc;

use crate::app::App;
use crate::browse::BrowsePage;
use crate::issues::IssuesPage;
use crate::person::PersonPage;
use crate::persons::PersonsPage;
use crate::ranks::RanksPage;
use crate::reader::ReaderPage;
use crate::reading_history::HistoryPage;
use crate::serie_page::SeriePage;
use crate::series::SeriesPage;
use crate::server_settings::ServerSettingsPage;
use crate::stats::{ServerStatsPage, UserStatsPage};
use crate::tags::TagsPage;
use crate::upload::UploadPage;
use crate::users::UsersPage;
use crate::{
    Screen, Section, about, account, browse, conflict, home_rating, issues, person, persons, popup, ranks, reader,
    reading_history, serie_page, server_settings, stats, tags, upload, users,
};

#[derive(Clone)]
pub enum Page {
    /// The home page: the recent tab and one tab per library.
    Browse(Rc<BrowsePage>),
    Serie(Rc<SeriePage>),
    Reader(Rc<ReaderPage>),
    Tags(Rc<TagsPage>),
    Ranks(Rc<RanksPage>),
    History(Rc<HistoryPage>),
    /// The browse page with one tab per category of the user.
    Categories(Rc<BrowsePage>),
    UserStats(Rc<UserStatsPage>),
    ServerStats(Rc<ServerStatsPage>),
    Issues(Rc<IssuesPage>),
    Persons(Rc<PersonsPage>),
    Person(Rc<PersonPage>),
    Users(Rc<UsersPage>),
    ServerSettings(Rc<ServerSettingsPage>),
    Upload(Rc<UploadPage>),
    /// The settings: only the account's and the upload's for now.
    Settings,
    About,
}

impl Page {
    pub fn screen(&self) -> Screen {
        match self {
            Page::Browse(_) => Screen::Browse,
            Page::Serie(_) => Screen::Serie,
            Page::Reader(_) => Screen::Reader,
            Page::Tags(_) => Screen::Tags,
            Page::Ranks(_) => Screen::Ranks,
            Page::History(_) => Screen::History,
            Page::Categories(_) => Screen::Browse,
            Page::UserStats(_) => Screen::UserStats,
            Page::ServerStats(_) => Screen::ServerStats,
            Page::Issues(_) => Screen::Issues,
            Page::Persons(_) => Screen::Persons,
            Page::Person(_) => Screen::Person,
            Page::Users(_) => Screen::Users,
            Page::ServerSettings(_) => Screen::ServerSettings,
            Page::Upload(_) => Screen::Upload,
            Page::Settings => Screen::Settings,
            Page::About => Screen::About,
        }
    }

    /// The sidebar entry shown as selected.
    pub fn section(&self) -> Section {
        match self {
            Page::Browse(_) => Section::Home,
            Page::Serie(_) | Page::Reader(_) | Page::Person(_) => Section::None,
            Page::Tags(_) => Section::Tags,
            Page::Ranks(_) => Section::Ranks,
            Page::History(_) => Section::History,
            Page::Categories(_) => Section::Categories,
            Page::UserStats(_) => Section::UserStats,
            Page::ServerStats(_) => Section::ServerStats,
            Page::Issues(_) => Section::Issues,
            Page::Persons(_) => Section::Persons,
            Page::Users(_) => Section::Users,
            Page::ServerSettings(_) => Section::ServerSettings,
            Page::Upload(_) => Section::Upload,
            Page::Settings => Section::Settings,
            Page::About => Section::About,
        }
    }

    /// Runs each time the page becomes the current one, including when Back or Forward returns to it.
    pub fn opened(&self, app: &Rc<App>) {
        match self {
            Page::Browse(page) => browse::opened(app, page),
            Page::Serie(page) => serie_page::opened(app, page),
            Page::Reader(page) => reader::opened(app, page),
            Page::Tags(page) => tags::opened(app, page),
            Page::Ranks(page) => ranks::opened(app, page),
            Page::History(page) => reading_history::opened(app, page),
            Page::Categories(page) => browse::opened(app, page),
            Page::UserStats(page) => stats::user_opened(app, page),
            Page::ServerStats(page) => stats::server_opened(app, page),
            Page::Issues(page) => issues::opened(app, page),
            Page::Persons(page) => persons::opened(app, page),
            Page::Person(page) => person::opened(app, page),
            Page::Users(page) => users::opened(app, page),
            Page::ServerSettings(page) => server_settings::opened(app, page),
            Page::Upload(page) => upload::opened(app, page),
            Page::Settings => {
                account::clear(app);
                account::load_rules(app);
                home_rating::opened(app);
                upload::show_settings(app);
            }
            Page::About => about::opened(app),
        }
    }

    /// Runs each time the page stops being the current one; it stays in the history.
    pub fn closed(&self, app: &Rc<App>) {
        match self {
            Page::Browse(page) => browse::closed(app, page),
            Page::Serie(page) => serie_page::closed(app, page),
            Page::Reader(page) => reader::closed(app, page),
            Page::Tags(page) => tags::closed(app, page),
            Page::Ranks(page) => ranks::closed(app, page),
            Page::History(page) => reading_history::closed(app, page),
            Page::Categories(page) => browse::closed(app, page),
            Page::UserStats(page) => stats::user_closed(page),
            Page::ServerStats(page) => stats::server_closed(page),
            Page::Issues(page) => issues::closed(app, page),
            Page::Persons(page) => persons::closed(app, page),
            Page::Person(page) => person::closed(app, page),
            Page::Users(page) => users::closed(app, page),
            Page::ServerSettings(page) => server_settings::closed(app, page),
            // A fetch goes on, into the page's own models; a chapter waiting for a choice is left.
            Page::Upload(page) => conflict::cancel(page),
            // No typed password stays behind.
            Page::Settings => account::clear(app),
            Page::About => {}
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Page::Browse(_) => "browse",
            Page::Serie(_) => "serie",
            Page::Reader(_) => "reader",
            Page::Tags(_) => "tags",
            Page::Ranks(_) => "ranks",
            Page::History(_) => "history",
            Page::Categories(_) => "categories",
            Page::UserStats(_) => "user-stats",
            Page::ServerStats(_) => "server-stats",
            Page::Issues(_) => "issues",
            Page::Persons(_) => "persons",
            Page::Person(_) => "person",
            Page::Users(_) => "users",
            Page::ServerSettings(_) => "server-settings",
            Page::Upload(_) => "upload",
            Page::Settings => "settings",
            Page::About => "about",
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
            Some(Page::Browse(page) | Page::Categories(page)) => Some(page),
            _ => None,
        }
    }

    /// The grid on screen: the one of the library or category tab shown.
    pub fn current_series(&self) -> Option<Rc<SeriesPage>> {
        self.current_browse().and_then(|page| page.grid())
    }

    pub fn current_serie(&self) -> Option<Rc<SeriePage>> {
        match self.current_page() {
            Some(Page::Serie(page)) => Some(page),
            _ => None,
        }
    }

    pub fn current_reader(&self) -> Option<Rc<ReaderPage>> {
        match self.current_page() {
            Some(Page::Reader(page)) => Some(page),
            _ => None,
        }
    }

    pub fn current_history(&self) -> Option<Rc<HistoryPage>> {
        match self.current_page() {
            Some(Page::History(page)) => Some(page),
            _ => None,
        }
    }

    pub fn current_issues(&self) -> Option<Rc<IssuesPage>> {
        match self.current_page() {
            Some(Page::Issues(page)) => Some(page),
            _ => None,
        }
    }

    pub fn current_persons(&self) -> Option<Rc<PersonsPage>> {
        match self.current_page() {
            Some(Page::Persons(page)) => Some(page),
            _ => None,
        }
    }

    pub fn current_person(&self) -> Option<Rc<PersonPage>> {
        match self.current_page() {
            Some(Page::Person(page)) => Some(page),
            _ => None,
        }
    }

    pub fn current_server_settings(&self) -> Option<Rc<ServerSettingsPage>> {
        match self.current_page() {
            Some(Page::ServerSettings(page)) => Some(page),
            _ => None,
        }
    }

    fn close_current(self: &Rc<Self>) {
        // A popup belongs to the page it was opened from.
        popup::close(self);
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
