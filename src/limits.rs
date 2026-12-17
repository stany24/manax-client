//! The server's limits, the owner's alone: their tab of the server settings.

use std::rc::Rc;
use std::sync::Arc;

use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::user::UserRole;
use slint::ComponentHandle;

use crate::app::{App, bind};
use crate::form_bounds::{self, Slot};
use crate::runtime::background;
use crate::ui_int::{from_ui, to_ui};
use crate::{AppWindow, ServerSettingsData, notices};

/// The fields of the form, by their name in the library's table.
const SLOTS: &[(&str, Slot)] = &[
    ("SessionLifetimeDays", |data, bounds| {
        data.set_session_lifetime_days_bounds(bounds)
    }),
    ("RefreshIdleDays", |data, bounds| {
        data.set_refresh_idle_days_bounds(bounds)
    }),
    ("MinPasswordLength", |data, bounds| {
        data.set_min_password_length_bounds(bounds)
    }),
    ("MaxChapterUploadMb", |data, bounds| {
        data.set_max_chapter_upload_mb_bounds(bounds)
    }),
    ("MaxChapterPages", |data, bounds| {
        data.set_max_chapter_pages_bounds(bounds)
    }),
    ("PagesPerMinute", |data, bounds| {
        data.set_pages_per_minute_bounds(bounds)
    }),
    ("LogRetentionDays", |data, bounds| {
        data.set_log_retention_days_bounds(bounds)
    }),
    ("DiskHeadroomMb", |data, bounds| {
        data.set_disk_headroom_mb_bounds(bounds)
    }),
    ("LoginHistoryDays", |data, bounds| {
        data.set_login_history_days_bounds(bounds)
    }),
    ("MaxImageUploadMb", |data, bounds| {
        data.set_max_image_upload_mb_bounds(bounds)
    }),
];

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
    show_bounds(data);
}

/// The bounds of the fields, over the values the form holds.
pub fn show_bounds(data: &ServerSettingsData) {
    form_bounds::show(data, &read_form(data), SLOTS);
}

fn read_form(data: &ServerSettingsData) -> ServerLimitsDto {
    let mut limits = ServerLimitsDto {
        session_lifetime_days: from_ui(data.get_session_lifetime_days()),
        refresh_idle_days: from_ui(data.get_refresh_idle_days()),
        min_password_length: from_ui(data.get_min_password_length()),
        max_chapter_upload_mb: from_ui(data.get_max_chapter_upload_mb()),
        max_chapter_pages: from_ui(data.get_max_chapter_pages()),
        pages_per_minute: from_ui(data.get_pages_per_minute()),
        log_retention_days: from_ui(data.get_log_retention_days()),
        disk_headroom_mb: from_ui(data.get_disk_headroom_mb()),
        login_history_days: from_ui(data.get_login_history_days()),
        max_image_upload_mb: from_ui(data.get_max_image_upload_mb()),
    };
    // The lifetime may have been lowered under the idle time since it was typed.
    form_bounds::clamp(&mut limits);
    limits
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_limit_has_its_bounds_on_the_form() {
        form_bounds::assert_covered::<ServerLimitsDto>(SLOTS, &[]);
    }
}
