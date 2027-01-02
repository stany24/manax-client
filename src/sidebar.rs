//! The sidebar: history arrows and the page entries, each shown when the user's permissions open its page.

use std::rc::Rc;
use std::time::Duration;

use manax_library::dto::action::Action;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;

use crate::app::{App, bind};
use crate::browse::BrowsePage;
use crate::issues::IssuesPage;
use crate::navigation::Page;
use crate::persons::PersonsPage;
use crate::ranks::RanksPage;
use crate::reading_history::HistoryPage;
use crate::server_settings::ServerSettingsPage;
use crate::stats::{ServerStatsPage, UserStatsPage};
use crate::tags::TagsPage;
use crate::ui_int::to_ui;
use crate::upload::{self, UploadPage};
use crate::users::UsersPage;
use crate::{AppWindow, Section, SidebarAccess, new_serie};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.on_go_back(bind!(app, |app| {
        app.go_back();
    }));

    window.on_go_forward(bind!(app, |app| {
        app.go_forward();
    }));

    window.on_open_section(bind!(app, |app, section| {
        // An entry opens a new page each time, even the one already shown (but the upload's).
        let page = match section {
            Section::None => return,
            Section::Home => Page::Browse(BrowsePage::new(&app)),
            Section::Tags => Page::Tags(TagsPage::new(&app)),
            Section::Issues => Page::Issues(IssuesPage::new(&app)),
            Section::Persons => Page::Persons(PersonsPage::new(&app)),
            Section::Users => Page::Users(UsersPage::new(&app)),
            Section::Ranks => Page::Ranks(RanksPage::new(&app)),
            Section::History => Page::History(HistoryPage::new(&app)),
            Section::Categories => Page::Categories(BrowsePage::categories(&app)),
            Section::UserStats => Page::UserStats(UserStatsPage::new(&app)),
            Section::ServerStats => Page::ServerStats(ServerStatsPage::new(&app)),
            Section::ServerSettings => Page::ServerSettings(ServerSettingsPage::new(&app)),
            Section::Settings => Page::Settings,
            Section::About => Page::About,
            // The one page kept: the work it started on the processing folder goes on, and no other can start.
            Section::Upload => match app.processing.holder() {
                Some(page) if upload::is_current(&app, &page) => return,
                Some(page) => Page::Upload(page),
                None => Page::Upload(UploadPage::new(&app)),
            },
        };
        app.open_page(page);
    }));
}

/// Between two requests for permissions that did not come.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// Loads the permissions of the signed-in user, asked for again until they come. Meanwhile, only the entries that need
/// none are shown.
pub fn load_permissions(app: &Rc<App>) {
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        while let Some(result) = session.ask(|api| async move { api.my_permissions().await }).await {
            match result {
                Ok(permissions) => return permissions_changed(&app, &permissions),
                Err(error) => {
                    session.failed_quietly(&error);
                }
            }
            // Nothing more once the session is over.
            if session
                .ask(|_| async { tokio::time::sleep(RETRY_DELAY).await })
                .await
                .is_none()
            {
                return;
            }
        }
    });
}

/// Once the push channel is back: a change of the permissions pushed while it was away is lost.
pub fn reload_permissions(app: &Rc<App>) {
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        match session.ask(|api| async move { api.my_permissions().await }).await {
            // The same ones would make the page load once more for nothing.
            Some(Ok(permissions)) if permissions != app.store().permissions() => {
                permissions_changed(&app, &permissions);
            }
            Some(Err(error)) => {
                session.failed_quietly(&error);
            }
            _ => {}
        }
    });
}

/// Shows the entries the user's permissions open, and tells the store.
pub fn permissions_changed(app: &Rc<App>, permissions: &[Permission]) {
    app.store().set_permissions(app, permissions);
    let window = app.window();
    let name = app.username();
    window.set_account_initial(
        name.chars()
            .take(1)
            .flat_map(char::to_uppercase)
            .collect::<String>()
            .into(),
    );
    window.set_account_name(name.into());
    window.set_account_role(app.role() as i32);
}

/// Shows the entries the permissions and features open. The store loads what they need.
pub fn show(app: &Rc<App>) {
    let store = app.store();
    let access = access(&store.permissions(), |feature| store.feature(feature));
    app.window().set_sidebar_access(access);
    show_issue_count(app);
    new_serie::show(app);
}

/// The issues open on the server, beside the issues entry.
pub fn show_issue_count(app: &Rc<App>) {
    app.window().set_issue_count(to_ui(app.store().issue_count()));
}

/// The issues, ranks, categories and persons entries also hang on server features, which count as off until they are
/// read.
pub fn access(permissions: &[Permission], enabled: impl Fn(FeatureType) -> bool) -> SidebarAccess {
    let has = |permission: Permission| permissions.contains(&permission) && permission.allowed(&enabled);
    SidebarAccess {
        issues: has(Permission::ReadAllIssues),
        users: has(Permission::ReadUsers),
        ranks: has(Permission::ReadRanks),
        categories: has(Permission::ReadMyCategories),
        tags: has(Permission::ReadTags),
        upload: has(Permission::UploadChapter),
        persons: has(Permission::ReadPersons),
        server_settings: has(Permission::ReadServerSettings),
        server_stats: has(Permission::ReadServerStats),
        history: Action::ReadProgress.allowed(|permission| permissions.contains(&permission), &enabled),
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::feature::FeatureType;
    use manax_library::dto::permission::Permission;

    use super::access;

    #[test]
    fn no_permission_shows_no_gated_entry() {
        assert_eq!(access(&[], |_| true), Default::default());
    }

    #[test]
    fn each_entry_follows_its_permission() {
        let shown = access(
            &[
                Permission::ReadUsers,
                Permission::ReadServerStats,
                Permission::WriteTags,
            ],
            |_| true,
        );
        assert!(shown.users);
        assert!(shown.server_stats);
        assert!(!shown.tags, "writing tags is not reading them");
        assert!(!shown.issues);

        assert!(access(Permission::ALL, |_| true).issues);
        assert!(access(Permission::ALL, |_| true).server_settings);
    }

    #[test]
    fn the_history_needs_what_reading_progress_does() {
        let both = [Permission::ReadChapterRead, Permission::ReadChapters];
        assert!(access(&both, |_| true).history);
        assert!(!access(&both[..1], |_| true).history);
        assert!(!access(&both[1..], |_| true).history);
    }

    #[test]
    fn ranks_issues_categories_and_persons_also_need_their_features() {
        let none = access(Permission::ALL, |_| false);
        assert!(!none.ranks);
        assert!(!none.issues);
        assert!(!none.categories);
        assert!(!none.persons);
        assert!(none.users, "the other entries need no feature");

        assert!(access(Permission::ALL, |feature| feature == FeatureType::UserCategories).categories);
        assert!(access(Permission::ALL, |feature| feature == FeatureType::Persons).persons);

        assert!(access(Permission::ALL, |feature| feature == FeatureType::Ranks).ranks);
        assert!(access(Permission::ALL, |feature| feature == FeatureType::ReportedIssues).issues);
        assert!(access(Permission::ALL, |feature| feature == FeatureType::AutomaticIssues).issues);
    }
}
