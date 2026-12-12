//! The sidebar: history arrows and the C# entries, each shown when the user's permissions open its page.

use std::rc::Rc;
use std::sync::Arc;

use manax_library::dto::permission::Permission;

use crate::app::App;
use crate::browse::BrowsePage;
use crate::categories::CategoriesPage;
use crate::issues::IssuesPage;
use crate::navigation::Page;
use crate::persons::PersonsPage;
use crate::ranks::RanksPage;
use crate::runtime::background;
use crate::server_settings::ServerSettingsPage;
use crate::stats::{ServerStatsPage, UserStatsPage};
use crate::tags::TagsPage;
use crate::upload::UploadPage;
use crate::users::UsersPage;
use crate::{AppWindow, Section, SidebarAccess};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let weak = Rc::downgrade(app);
    window.on_go_back(move || {
        if let Some(app) = weak.upgrade() {
            app.go_back();
        }
    });

    let weak = Rc::downgrade(app);
    window.on_go_forward(move || {
        if let Some(app) = weak.upgrade() {
            app.go_forward();
        }
    });

    let weak = Rc::downgrade(app);
    window.on_open_section(move |section| {
        let Some(app) = weak.upgrade() else { return };
        // As in C#, an entry opens a new page each time, even the one already shown.
        let page = match section {
            Section::None => return,
            Section::Home => Page::Browse(BrowsePage::new(&app)),
            Section::Tags => Page::Tags(TagsPage::new(&app)),
            Section::Issues => Page::Issues(IssuesPage::new(&app)),
            Section::Persons => Page::Persons(PersonsPage::new(&app)),
            Section::Users => Page::Users(UsersPage::new(&app)),
            Section::Ranks => Page::Ranks(RanksPage::new(&app)),
            Section::Categories => Page::Categories(CategoriesPage::new(&app)),
            Section::UserStats => Page::UserStats(UserStatsPage::new(&app)),
            Section::ServerStats => Page::ServerStats(ServerStatsPage::new(&app)),
            Section::ServerSettings => Page::ServerSettings(ServerSettingsPage::new(&app)),
            Section::AppSettings => Page::Settings,
            Section::Upload => Page::Upload(UploadPage::new(&app)),
        };
        app.open_page(page);
    });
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
    window.set_sidebar_access(access(permissions));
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

/// The issues and ranks entries also hang on server features in C#; they count as enabled until features are read.
pub fn access(permissions: &[Permission]) -> SidebarAccess {
    let has = |permission| permissions.contains(&permission);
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
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::permission::Permission;

    use super::access;

    #[test]
    fn no_permission_shows_no_gated_entry() {
        assert_eq!(access(&[]), Default::default());
    }

    #[test]
    fn each_entry_follows_its_permission() {
        let shown = access(&[
            Permission::ReadUsers,
            Permission::ReadServerStats,
            Permission::WriteTags,
        ]);
        assert!(shown.users);
        assert!(shown.server_stats);
        assert!(!shown.tags, "writing tags is not reading them");
        assert!(!shown.issues);

        assert!(access(Permission::ALL).issues);
        assert!(access(Permission::ALL).server_settings);
    }
}
