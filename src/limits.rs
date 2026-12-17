//! The server's limits, the owner's alone: their tab of the server settings.

use std::rc::Rc;
use std::sync::Arc;

use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::user::UserRole;
use slint::ComponentHandle;

use crate::app::{App, bind};
use crate::runtime::background;
use crate::ui_int::{from_ui, to_ui};
use crate::{AppWindow, ServerSettingsData, notices};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window
        .global::<ServerSettingsData>()
        .on_apply_limits(bind!(app, |app| apply(&app)));
}

/// The server settings page is shown: fills the form, once a session so what is typed stays.
pub fn opened(app: &Rc<App>) {
    if app.role() != UserRole::Owner {
        return;
    }
    let Some(api) = app.api() else { return };
    let window = app.window();
    let data = window.global::<ServerSettingsData>();
    if data.get_limits_loaded() {
        return;
    }
    data.set_limits_status("Loading".into());
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.server_limits().await }).await;
        if !app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
            return;
        }
        let window = app.window();
        let data = window.global::<ServerSettingsData>();
        match result {
            Ok(limits) => {
                data.set_limits_status("".into());
                // Loaded by an earlier opening: what was typed since stays.
                if !data.get_limits_loaded() {
                    show_form(&data, &limits);
                    data.set_limits_loaded(true);
                }
            }
            Err(error) => data.set_limits_status(app.failed(&error).into()),
        }
    });
}

fn show_form(data: &ServerSettingsData, limits: &ServerLimitsDto) {
    data.set_session_lifetime_days(to_ui(limits.session_lifetime_days));
    data.set_refresh_idle_days(to_ui(limits.refresh_idle_days));
    data.set_min_password_length(to_ui(limits.min_password_length));
    data.set_max_chapter_upload_mb(to_ui(limits.max_chapter_upload_mb));
    data.set_max_chapter_pages(to_ui(limits.max_chapter_pages));
    data.set_pages_per_minute(to_ui(limits.pages_per_minute));
    data.set_log_retention_days(to_ui(limits.log_retention_days));
    data.set_disk_headroom_mb(to_ui(limits.disk_headroom_mb));
    data.set_login_history_days(to_ui(limits.login_history_days));
    data.set_max_image_upload_mb(to_ui(limits.max_image_upload_mb));
}

fn read_form(data: &ServerSettingsData) -> ServerLimitsDto {
    let session_lifetime_days = from_ui(data.get_session_lifetime_days());
    ServerLimitsDto {
        session_lifetime_days,
        // The lifetime may have been lowered under it since it was typed.
        refresh_idle_days: from_ui::<u32>(data.get_refresh_idle_days()).min(session_lifetime_days),
        min_password_length: from_ui(data.get_min_password_length()),
        max_chapter_upload_mb: from_ui(data.get_max_chapter_upload_mb()),
        max_chapter_pages: from_ui(data.get_max_chapter_pages()),
        pages_per_minute: from_ui(data.get_pages_per_minute()),
        log_retention_days: from_ui(data.get_log_retention_days()),
        disk_headroom_mb: from_ui(data.get_disk_headroom_mb()),
        login_history_days: from_ui(data.get_login_history_days()),
        max_image_upload_mb: from_ui(data.get_max_image_upload_mb()),
    }
}

fn apply(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    let window = app.window();
    let data = window.global::<ServerSettingsData>();
    let limits = read_form(&data);
    show_form(&data, &limits);
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.set_server_limits(&limits).await }).await;
        if !app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
            return;
        }
        match result {
            Ok(()) => notices::show(&app, "SettingsUpdated"),
            Err(error) => {
                let key = app.failed(&error);
                notices::show(&app, &key);
            }
        }
    });
}

/// Forgets the form, when the session ends.
pub fn reset(app: &App) {
    let window = app.window();
    let data = window.global::<ServerSettingsData>();
    data.set_limits_loaded(false);
    data.set_limits_status(Default::default());
}
