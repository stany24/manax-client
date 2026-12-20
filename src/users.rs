//! The users page: every user with its role, created, edited, deleted, their password reset and
//! their permissions set from there.

use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::action::Action;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::{UserCreateDto, UserDto, UserRole, UserUpdateDto};
use manax_library::password::PasswordCheck;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::store::{Change, Domain, Stage};
use crate::ui_int::to_ui;
use crate::view::{self, View};
use crate::{
    AppWindow, PermissionRow, PermissionsFormData, PopupData, PopupKind, UserFormData, UserRow, UsersData, collate,
    password,
};

pub struct UsersPage {
    state: RefCell<UsersState>,
}

#[derive(Default)]
struct UsersState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    rows: Rc<VecModel<UserRow>>,
}

impl UsersPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
        });
        view::subscribe(app, &page);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<UsersData>();

    data.on_create(bind!(app, |app| {
        create(&app);
    }));

    data.on_edit(bind!(app, |app, id| {
        if let Some(user) = user(&app, i64::from(id)) {
            edit(&app, &user);
        }
    }));

    data.on_delete(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(user) = user(&app, id) else { return };
        let popup = Popup::confirmation(PopupKind::DeleteUser, &user.username, move |api| async move {
            api.delete_user(id).await
        });
        popup::open(&app, popup);
    }));

    let form = window.global::<UserFormData>();
    form.on_reset_password(bind!(app, |app| {
        reset_password(&app);
    }));

    // What was changed is saved first.
    form.on_edit_permissions(bind!(app, |app| {
        let id = i64::from(app.window().global::<UserFormData>().get_id());
        popup::confirm_then(&app, move |app| edit_permissions(app, id));
    }));
}

fn user(app: &App, id: i64) -> Option<Rc<UserDto>> {
    app.store().users()?.into_iter().find(|user| user.id == id)
}

fn role_of(number: i32) -> UserRole {
    match number {
        3 => UserRole::Owner,
        2 => UserRole::Admin,
        _ => UserRole::User,
    }
}

/// The roles a new user can be given: those below one's own.
fn roles_below(own: UserRole) -> Vec<i32> {
    [UserRole::User, UserRole::Admin]
        .into_iter()
        .filter(|role| *role < own)
        .map(|role| role as i32)
        .collect()
}

fn set_roles(data: &UserFormData, roles: &[i32]) {
    data.set_roles(ModelRc::from(Rc::new(VecModel::from(roles.to_vec()))));
}

/// The fields of a new user, given one of these roles.
struct CreationForm {
    roles: Vec<i32>,
}

impl Form for CreationForm {
    type Value = UserCreateDto;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<UserFormData>();
        data.set_name(Default::default());
        data.set_password(Default::default());
        data.set_role(UserRole::User as i32);
        set_roles(&data, &self.roles);
        popup::fill_age_rating(app, None);
    }

    fn changed(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<UserFormData>();
        data.set_password_checks(password::shown(password_check(&data)));
    }

    fn read(&self, app: &Rc<App>) -> Option<UserCreateDto> {
        let window = app.window();
        let data = window.global::<UserFormData>();
        let username = popup::trimmed(data.get_name());
        let age_rating_id = popup::age_rating(app);
        // A new user gets a rating when one can be chosen.
        let rated = age_rating_id.is_some() || !window.global::<PopupData>().get_show_age_rating();
        (rated && !username.is_empty() && password_check(&data).passes()).then(|| UserCreateDto {
            role: role_of(data.get_role()),
            username,
            password: popup::trimmed(data.get_password()),
            // Ignored by the server when no rating can be chosen.
            age_rating_id: age_rating_id.unwrap_or(0),
        })
    }
}

fn password_check(data: &UserFormData) -> PasswordCheck {
    password::check(data.get_password().trim(), data.get_min_password_length())
}

fn create(app: &Rc<App>) {
    let form = CreationForm {
        roles: roles_below(app.role()),
    };
    let popup = Popup::new(PopupKind::NewUser, form, |api, user| async move {
        api.create_user(&user).await.map(drop)
    });
    let popup = popup::open(app, popup);
    show_password_rules(app);
    if popup::offer_age_ratings(app, &popup, true) {
        popup.update(app, |window| window.global::<PopupData>().set_show_age_rating(true));
    }
}

/// Keeps the last length told when the server does not answer: it checks the password anyway.
fn show_password_rules(app: &Rc<App>) {
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        if let Some(Ok(rules)) = session.ask(|api| async move { api.password_rules().await }).await {
            let window = app.window();
            window
                .global::<UserFormData>()
                .set_min_password_length(to_ui(rules.min_length));
            popup::revalidate(&app);
        }
    });
}

/// The fields of a user, as they were.
struct EditForm {
    id: i64,
    name: String,
    role: UserRole,
    age_rating_id: i64,
    can_rate: bool,
}

impl EditForm {
    /// What to send, `None` for an unchanged user.
    fn changes(&self, username: String, role: UserRole, age_rating_id: Option<i64>) -> Option<UserUpdateDto> {
        let age_rating_id = age_rating_id.filter(|chosen| self.can_rate && *chosen != self.age_rating_id);
        let changed = username != self.name || role != self.role || age_rating_id.is_some();
        changed.then_some(UserUpdateDto {
            username,
            role,
            age_rating_id,
        })
    }
}

impl Form for EditForm {
    type Value = Option<UserUpdateDto>;

    fn fill(&self, app: &Rc<App>) {
        let store = app.store();
        let window = app.window();
        let data = window.global::<UserFormData>();
        data.set_id(to_ui(self.id));
        data.set_name(self.name.as_str().into());
        data.set_role(self.role as i32);
        set_roles(&data, &[1, 2, 3]);
        data.set_new_password(Default::default());
        data.set_can_reset(store.can(Permission::ResetPasswords));
        data.set_can_edit_permissions(store.allows_action(Action::EditPermissions));
        popup::fill_age_rating(app, Some(self.age_rating_id));
    }

    fn read(&self, app: &Rc<App>) -> Option<Option<UserUpdateDto>> {
        let window = app.window();
        let data = window.global::<UserFormData>();
        let username = popup::trimmed(data.get_name());
        (!username.is_empty()).then(|| self.changes(username, role_of(data.get_role()), popup::age_rating(app)))
    }
}

fn edit(app: &Rc<App>, user: &UserDto) {
    let id = user.id;
    let can_rate = app.store().can(Permission::WriteUsers);
    let form = EditForm {
        id,
        name: user.username.clone(),
        role: user.role,
        age_rating_id: user.age_rating_id,
        can_rate,
    };
    // Nothing is sent for an unchanged user, so that one's own permissions button does not fail.
    let popup = Popup::new(PopupKind::User, form, move |api, update| async move {
        if let Some(update) = update {
            api.update_user(id, &update).await?;
        }
        Ok(())
    });
    let popup = popup::open(app, popup);
    if can_rate {
        popup::offer_age_ratings(app, &popup, false);
    }
}

fn reset_password(app: &Rc<App>) {
    let Some(popup) = app.popup.borrow().clone() else {
        return;
    };
    let Some(session) = app.session() else { return };
    let window = app.window();
    let id = i64::from(window.global::<UserFormData>().get_id());
    let data = window.global::<PopupData>();
    if data.get_busy() {
        return;
    }
    data.set_busy(true);
    data.set_error(Default::default());
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|api| async move { api.reset_password(id).await }).await else {
            return;
        };
        let result = result.map_err(|error| session.failed(&error));
        popup.update(&app, |window| {
            let data = window.global::<PopupData>();
            data.set_busy(false);
            match result {
                Ok(password) => window.global::<UserFormData>().set_new_password(password.into()),
                Err(key) => data.set_error(key.into()),
            }
        });
    });
}

/// The columns of the permission editor: read, write, delete, others.
fn column(permission: Permission) -> usize {
    let name = format!("{permission:?}");
    let starts = |prefix| name.starts_with(prefix);
    if starts("Read") {
        0
    } else if starts("Write") || starts("Upload") || starts("Set") || starts("Mark") {
        1
    } else if starts("Delete") {
        2
    } else {
        3
    }
}

/// Whether the permission editor shows a permission: the permissions of features that are off are hidden.
fn permission_shown(permission: Permission, enabled: impl Fn(FeatureType) -> bool) -> bool {
    permission.allowed(enabled)
}

/// A column of the permission editor.
fn permission_rows(permissions: impl Iterator<Item = (Permission, bool)>) -> ModelRc<PermissionRow> {
    let rows: Vec<PermissionRow> = permissions
        .map(|(permission, checked)| PermissionRow {
            code: permission as i32,
            checked,
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

/// The permissions of a user. Those hidden with their feature are kept as they are; `None` until all are loaded, as
/// saving before would remove them.
struct PermissionsForm {
    hidden: Rc<RefCell<Option<Vec<Permission>>>>,
}

impl Form for PermissionsForm {
    type Value = Vec<Permission>;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PermissionsFormData>();
        data.set_read(ModelRc::default());
        data.set_write(ModelRc::default());
        data.set_delete(ModelRc::default());
        data.set_others(ModelRc::default());
    }

    fn read(&self, app: &Rc<App>) -> Option<Vec<Permission>> {
        let hidden = self.hidden.borrow().clone()?;
        let window = app.window();
        let data = window.global::<PermissionsFormData>();
        let columns = [data.get_read(), data.get_write(), data.get_delete(), data.get_others()];
        let checked = columns
            .iter()
            .flat_map(|rows| rows.iter())
            .filter(|row| row.checked)
            .filter_map(|row| Permission::from_code(row.code));
        Some(checked.chain(hidden).collect())
    }
}

fn edit_permissions(app: &Rc<App>, id: i64) {
    let hidden: Rc<RefCell<Option<Vec<Permission>>>> = Rc::default();
    let form = PermissionsForm { hidden: hidden.clone() };
    let popup = Popup::new(PopupKind::Permissions, form, move |api, permissions| async move {
        api.set_user_permissions(id, &permissions).await
    });
    let popup = popup::open(app, popup);
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|api| async move { api.user_permissions(id).await }).await else {
            return;
        };
        let result = result.map_err(|error| session.failed(&error));
        popup.update(&app, |window| match result {
            Ok(granted) => {
                let store = app.store();
                let shown = |permission: Permission| permission_shown(permission, |feature| store.feature(feature));
                let kept = granted.iter().copied().filter(|permission| !shown(*permission));
                *hidden.borrow_mut() = Some(kept.collect());
                let rows = |wanted| {
                    permission_rows(
                        Permission::ALL
                            .iter()
                            .filter(|permission| column(**permission) == wanted && shown(**permission))
                            .map(|permission| (*permission, granted.contains(permission))),
                    )
                };
                let data = window.global::<PermissionsFormData>();
                data.set_read(rows(0));
                data.set_write(rows(1));
                data.set_delete(rows(2));
                data.set_others(rows(3));
            }
            Err(key) => window.global::<PopupData>().set_error(key.into()),
        });
    });
}

/// Binds the page to the users view and loads what is missing.
pub fn opened(app: &Rc<App>, page: &Rc<UsersPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        app.window()
            .global::<UsersData>()
            .set_rows(ModelRc::from(state.rows.clone()));
        state.scroll
    };
    view::open(app, page);
    app.window().global::<UsersData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<UsersPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<UsersData>().get_content_y();
}

fn load(app: &Rc<App>) {
    app.store().ensure_users(app);
    app.store().ensure_features(app);
}

fn render(app: &Rc<App>, page: &Rc<UsersPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<UsersData>();
    data.set_can_write(store.can(Permission::WriteUsers));
    data.set_can_delete(store.can(Permission::DeleteUsers));

    let state = page.state.borrow();
    let users = match store.can(Permission::ReadUsers) {
        true => store.user_stage(),
        false => Stage::Loading,
    };
    // No rows are left without a list.
    if !matches!(users, Stage::Ready(_)) {
        patch(&state.rows, Vec::new(), |row| row.id);
    }
    let status = users.status(|mut users| {
        // Descending.
        users.sort_by(|a, b| collate::compare(&b.username, &a.username).then(a.id.cmp(&b.id)));
        let rows = users
            .iter()
            .map(|user| UserRow {
                id: to_ui(user.id),
                name: user.username.as_str().into(),
                role: user.role as i32,
            })
            .collect();
        patch(&state.rows, rows, |row| row.id);
        if users.is_empty() { "NoUsers" } else { "" }
    });
    data.set_status(status.into());
}

impl View for UsersPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, _page: &Rc<Self>) {
        load(app);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::Catalog(Domain::Users) | Change::CatalogFailed(Domain::Users, _)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }
}

#[cfg(test)]
mod tests {
    use crate::store::{Change, Domain};
    use crate::view::View;
    use manax_library::dto::feature::FeatureType;
    use manax_library::dto::permission::Permission;
    use manax_library::dto::user::UserRole;

    use super::{column, permission_shown, roles_below};

    #[test]
    fn permissions_of_a_feature_that_is_off_are_hidden() {
        let none = |_| false;
        assert!(!permission_shown(Permission::ReadRanks, none));
        assert!(!permission_shown(Permission::WritePersonRoles, none));
        assert!(!permission_shown(Permission::ReadMyCategories, none));
        assert!(
            permission_shown(Permission::ReadSeries, none),
            "a permission of no feature is always shown"
        );
        let no_ranks = |feature| feature != FeatureType::Ranks;
        assert!(!permission_shown(Permission::SetMyRank, no_ranks));
        assert!(permission_shown(Permission::ReadPersons, no_ranks));
        assert!(permission_shown(Permission::ReadAllIssues, |feature| {
            feature == FeatureType::ReportedIssues
        }));
        assert!(
            Permission::ALL
                .iter()
                .all(|permission| permission_shown(*permission, |_| true))
        );
    }

    #[test]
    fn an_unchanged_user_sends_nothing() {
        let form = |can_rate| super::EditForm {
            id: 1,
            name: "reader".into(),
            role: UserRole::User,
            age_rating_id: 4,
            can_rate,
        };
        let same = |form: super::EditForm, rating| form.changes("reader".into(), UserRole::User, rating);
        assert!(same(form(true), Some(4)).is_none());
        // A rating that could not be chosen is not a change.
        assert!(same(form(false), Some(5)).is_none());
        assert!(same(form(true), Some(5)).is_some_and(|update| update.age_rating_id == Some(5)));
        let renamed = form(true).changes("other".into(), UserRole::User, Some(4));
        assert!(renamed.is_some_and(|update| update.username == "other" && update.age_rating_id.is_none()));
    }

    #[test]
    fn only_lower_roles_can_be_given() {
        assert_eq!(roles_below(UserRole::Owner), [1, 2]);
        assert_eq!(roles_below(UserRole::Admin), [1]);
        assert!(roles_below(UserRole::User).is_empty());
    }

    #[test]
    fn permissions_are_sorted_in_columns() {
        assert_eq!(column(Permission::ReadUsers), 0);
        assert_eq!(column(Permission::UploadChapter), 1);
        assert_eq!(column(Permission::SetMyRank), 1);
        assert_eq!(column(Permission::DeleteTags), 2);
        assert_eq!(column(Permission::ResetPasswords), 3);
    }

    #[test]
    fn every_permission_has_a_label() {
        let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/permissions.slint")).unwrap();
        for permission in Permission::ALL {
            let line = format!("if code == {} {{ return @tr(", *permission as i32);
            assert!(source.contains(&line), "{permission:?}");
        }
    }

    #[test]
    fn the_page_shows_its_catalog_alone() {
        let page = super::UsersPage {
            state: Default::default(),
        };
        assert!(page.shows(&Change::Catalog(Domain::Users)));
        assert!(page.shows(&Change::CatalogFailed(Domain::Users, String::new())));
        assert!(!page.shows(&Change::Catalog(Domain::Tags)));
        assert!(!page.shows(&Change::SeriesLoaded));
    }
}
