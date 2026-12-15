//! The users page: every user with its role, created, edited, deleted, their password reset and
//! their permissions set from there.

use std::cell::RefCell;
use std::rc::Rc;

use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::{UserCreateDto, UserDto, UserRole, UserUpdateDto};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::App;
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::runtime::background;
use crate::store::{Change, Domain};
use crate::{AppWindow, PopupData, PopupKind, UserRow, UsersData, collate};

pub struct UsersPage {
    state: RefCell<UsersState>,
}

#[derive(Default)]
struct UsersState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    /// The key of the error when the users could not be loaded.
    error: Option<String>,
    rows: Rc<VecModel<UserRow>>,
}

impl UsersPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
        });
        app.store().subscribe(&page, changed);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<UsersData>();

    let weak = Rc::downgrade(app);
    data.on_create(move || {
        if let Some(app) = weak.upgrade() {
            create(&app);
        }
    });

    let weak = Rc::downgrade(app);
    data.on_edit(move |id| {
        let Some(app) = weak.upgrade() else { return };
        if let Some(user) = user(&app, id as i64) {
            edit(&app, &user);
        }
    });

    let weak = Rc::downgrade(app);
    data.on_delete(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let id = id as i64;
        let Some(user) = user(&app, id) else { return };
        let popup = Popup::new(
            PopupKind::DeleteUser,
            move |api, _| async move { api.delete_user(id).await },
        );
        let form = Form {
            name: user.username.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    });

    let popup_data = window.global::<PopupData>();
    let weak = Rc::downgrade(app);
    popup_data.on_reset_password(move || {
        if let Some(app) = weak.upgrade() {
            reset_password(&app);
        }
    });

    // What was changed is saved first.
    let weak = Rc::downgrade(app);
    popup_data.on_edit_permissions(move || {
        if let Some(app) = weak.upgrade() {
            popup::confirm(&app, Some(edit_permissions));
        }
    });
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

fn set_roles(app: &App, roles: Vec<i32>) {
    let window = app.window();
    window
        .global::<PopupData>()
        .set_roles(ModelRc::from(Rc::new(VecModel::from(roles))));
}

fn create(app: &Rc<App>) {
    let popup = Popup::new(PopupKind::NewUser, |api, form| async move {
        let user = UserCreateDto {
            role: role_of(form.role),
            username: form.name,
            password: form.password,
            // Ignored by the server when no rating can be chosen.
            age_rating_id: form.age_rating_id.unwrap_or(0),
        };
        api.create_user(&user).await.map(drop)
    });
    let form = Form {
        role: UserRole::User as i32,
        ..Form::default()
    };
    let popup = popup::open(app, popup, form);
    set_roles(app, roles_below(app.role()));
    if popup::offer_age_ratings(app, &popup, true) {
        app.window().global::<PopupData>().set_show_age_rating(true);
        popup::revalidate(app);
    }
}

fn edit(app: &Rc<App>, user: &UserDto) {
    let id = user.id;
    let (name, role, rating) = (user.username.clone(), user.role, user.age_rating_id);
    let can_rate = app.store().can(Permission::WriteUsers);
    let popup = Popup::new(PopupKind::User, move |api, form| {
        let rating_chosen = form.age_rating_id.filter(|chosen| can_rate && *chosen != rating);
        let changed = form.name != name || role_of(form.role) != role || rating_chosen.is_some();
        let update = UserUpdateDto {
            username: form.name,
            role: role_of(form.role),
            age_rating_id: rating_chosen,
        };
        // Nothing is sent for an unchanged user, so that one's own permissions button does not fail.
        async move {
            if changed {
                api.update_user(id, &update).await?;
            }
            Ok(())
        }
    })
    .for_user(id);
    let form = Form {
        name: user.username.clone(),
        role: user.role as i32,
        age_rating_id: Some(rating),
        ..Form::default()
    };
    let popup = popup::open(app, popup, form);
    set_roles(app, vec![1, 2, 3]);
    let window = app.window();
    let data = window.global::<PopupData>();
    let store = app.store();
    data.set_can_reset(store.can(Permission::ResetPasswords));
    data.set_can_edit_permissions(store.can(Permission::ReadPermissions) && store.can(Permission::WritePermissions));
    if can_rate {
        popup::offer_age_ratings(app, &popup, false);
    }
}

fn reset_password(app: &Rc<App>) {
    let Some(popup) = app.popup.borrow().clone() else {
        return;
    };
    let (Some(id), Some(api)) = (popup.user(), app.api()) else {
        return;
    };
    let window = app.window();
    let data = window.global::<PopupData>();
    if data.get_busy() {
        return;
    }
    data.set_busy(true);
    data.set_error(Default::default());
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.reset_password(id).await }).await;
        let result = result.map_err(|error| app.failed(&error));
        if !popup::is_open(&app, &popup) {
            return;
        }
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_busy(false);
        match result {
            Ok(password) => data.set_new_password(password.into()),
            Err(key) => data.set_error(key.into()),
        }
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

/// The features a permission is about, any of them turning it on; empty for one about no feature.
fn features_of(permission: Permission) -> &'static [FeatureType] {
    use Permission::*;
    match permission {
        ReadAllIssues | WriteIssues | DeleteIssues => &[FeatureType::AutomaticIssues, FeatureType::ReportedIssues],
        ReadRanks | WriteRanks | DeleteRanks | SetMyRank => &[FeatureType::Ranks],
        ReadPersons | WritePersons | DeletePersons | WritePersonRoles | DeletePersonRoles => &[FeatureType::Persons],
        ReadAgeRatings | WriteAgeRatings | DeleteAgeRatings => &[FeatureType::AgeRating],
        ReadVolumes | WriteVolumes | DeleteVolumes => &[FeatureType::Volumes],
        ReadMyCategories | WriteMyCategories => &[FeatureType::UserCategories],
        _ => &[],
    }
}

/// Whether the permission editor shows a permission: the permissions of features that are off are hidden.
fn permission_shown(permission: Permission, enabled: impl Fn(FeatureType) -> bool) -> bool {
    let features = features_of(permission);
    features.is_empty() || features.iter().any(|feature| enabled(*feature))
}

fn edit_permissions(app: &Rc<App>, id: i64) {
    // The permissions hidden with their feature, kept as they are.
    let hidden: Rc<RefCell<Vec<Permission>>> = Rc::default();
    let kept = hidden.clone();
    let popup = Popup::new(PopupKind::Permissions, move |api, form| {
        let mut permissions: Vec<Permission> = form
            .permissions
            .iter()
            .filter_map(|code| Permission::from_code(*code))
            .collect();
        permissions.extend(kept.borrow().iter().copied());
        async move { api.set_user_permissions(id, &permissions).await }
    });
    let popup = popup::open(app, popup, Form::default());
    let Some(api) = app.api() else { return };
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.user_permissions(id).await }).await;
        let result = result.map_err(|error| app.failed(&error));
        if !popup::is_open(&app, &popup) {
            return;
        }
        let window = app.window();
        let data = window.global::<PopupData>();
        match result {
            Ok(granted) => {
                let store = app.store();
                let shown = |permission: Permission| permission_shown(permission, |feature| store.feature(feature));
                *hidden.borrow_mut() = granted
                    .iter()
                    .copied()
                    .filter(|permission| !shown(*permission))
                    .collect();
                let rows = |wanted| {
                    popup::permission_rows(
                        Permission::ALL
                            .iter()
                            .filter(|permission| column(**permission) == wanted && shown(**permission))
                            .map(|permission| (*permission, granted.contains(permission))),
                    )
                };
                data.set_read_permissions(rows(0));
                data.set_write_permissions(rows(1));
                data.set_delete_permissions(rows(2));
                data.set_other_permissions(rows(3));
                data.set_permissions_loaded(true);
                popup::revalidate(&app);
            }
            Err(key) => data.set_error(key.into()),
        }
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
    load(app, page);
    render(app, page);
    app.window().global::<UsersData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<UsersPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<UsersData>().get_content_y();
}

fn load(app: &Rc<App>, page: &Rc<UsersPage>) {
    page.state.borrow_mut().error = None;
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
    let users = store.users().filter(|_| store.can(Permission::ReadUsers));
    let status = match users {
        Some(mut users) => {
            // Descending.
            users.sort_by(|a, b| collate::compare(&b.username, &a.username).then(a.id.cmp(&b.id)));
            let rows = users
                .iter()
                .map(|user| UserRow {
                    id: user.id as i32,
                    name: user.username.as_str().into(),
                    role: user.role as i32,
                })
                .collect();
            patch(&state.rows, rows, |row| row.id);
            if users.is_empty() { "NoUsers" } else { "" }
        }
        None => {
            patch(&state.rows, Vec::new(), |row| row.id);
            state.error.as_deref().unwrap_or("Loading")
        }
    };
    data.set_status(status.into());
}

/// Follows the store.
fn changed(app: &Rc<App>, page: &Rc<UsersPage>, change: &Change) {
    if !page.state.borrow().shown {
        return;
    }
    match change {
        Change::Resync => load(app, page),
        Change::Permissions => load(app, page),
        Change::CatalogFailed(Domain::Users, key) => page.state.borrow_mut().error = Some(key.clone()),
        Change::Catalog(Domain::Users) => {}
        _ => return,
    }
    render(app, page);
}

#[cfg(test)]
mod tests {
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
}
