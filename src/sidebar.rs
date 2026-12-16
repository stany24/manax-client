//! The sidebar: history arrows and the page entries, each shown when the user's permissions open its page.

use std::rc::Rc;
use std::sync::Arc;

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
use crate::runtime::background;
use crate::server_settings::ServerSettingsPage;
use crate::stats::{ServerStatsPage, UserStatsPage};
use crate::tags::TagsPage;
use crate::ui_int::to_ui;
use crate::upload::UploadPage;
use crate::users::UsersPage;
use crate::{AppWindow, Section, SidebarAccess};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.on_go_back(bind!(app, |app| {
        app.go_back();
    }));

    window.on_go_forward(bind!(app, |app| {
        app.go_forward();
    }));

    window.on_open_section(bind!(app, |app, section| {
        // An entry opens a new page each time, even the one already shown.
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
            Section::AppSettings => Page::Settings,
            Section::Upload => Page::Upload(UploadPage::new(&app)),
        };
        app.open_page(page);
    }));
}

/// Loads the permissions of the signed-in user. Until they come, or when they cannot be read, only the entries that
/// need none are shown.
pub fn load_permissions(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.my_permissions().await }).await;
        if !app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
            return;
        }
        match result {
            Ok(permissions) => permissions_changed(&app, &permissions),
            Err(error) => {
                app.failed(&error);
            }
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
