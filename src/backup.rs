//! The backup server, the owner's alone: its tab of the server settings and the notices of its problems. The status is
//! asked every five minutes, and every ten seconds while the tab is shown.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeDelta, Utc};
use manax_library::dto::backup::{BackupError, BackupSettingsUpdateDto, BackupStatusDto, DEFAULT_RETENTION_DAYS};
use manax_library::dto::user::UserRole;
use slint::{ComponentHandle, Timer, TimerMode};

use crate::app::{App, bind};
use crate::reading_history::day_and_time;
use crate::runtime::background;
use crate::ui_int::to_ui;
use crate::{AppWindow, BackupData, ServerSettingsData, ServerSettingsTab, notices};

const TICK: Duration = Duration::from_secs(10);
const WATCHED_EVERY: Duration = Duration::from_secs(5 * 60);
/// How long the backup server is unreachable before it is told.
const UNREACHABLE_FOR: TimeDelta = TimeDelta::hours(24);

const UNREACHABLE: &str = "BackupUnreachable";
const SKIPPED: &str = "BackupSavePointSkipped";

#[derive(Default)]
pub struct Watch {
    timer: Timer,
    /// When the status was last asked.
    asked: Cell<Option<Instant>>,
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.global::<BackupData>().on_apply(bind!(app, |app| apply(&app)));
    let weak = Rc::downgrade(app);
    app.backup.timer.start(TimerMode::Repeated, TICK, move || {
        if let Some(app) = weak.upgrade() {
            tick(&app);
        }
    });
}

fn owner(app: &App) -> bool {
    app.role() == UserRole::Owner
}

fn tick(app: &Rc<App>) {
    if app.api().is_none() {
        return;
    }
    if !owner(app) {
        notices::stand(app, UNREACHABLE, false);
        notices::stand(app, SKIPPED, false);
        return;
    }
    let shown = app.current_server_settings().is_some()
        && app.window().global::<ServerSettingsData>().get_tab() == ServerSettingsTab::Backup;
    if shown || app.backup.asked.get().is_none_or(|at| at.elapsed() >= WATCHED_EVERY) {
        check(app);
    }
}

fn check(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    app.backup.asked.set(Some(Instant::now()));
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.backup_status().await }).await;
        if !app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
            return;
        }
        match result {
            Ok(status) => {
                tell(&app, &status);
                show_status(&app.window().global::<BackupData>(), &status);
            }
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}

fn overdue(status: &BackupStatusDto, now: DateTime<Utc>) -> bool {
    !status.reachable
        && status
            .unreachable_since
            .is_some_and(|since| now - since >= UNREACHABLE_FOR)
}

fn tell(app: &App, status: &BackupStatusDto) {
    notices::stand(app, UNREACHABLE, overdue(status, Utc::now()));
    // While the server is away, nothing tells whether the save point is back.
    if status.reachable || status.last_error.is_none() {
        let skipped = status.last_error == Some(BackupError::SavePointMissing);
        notices::stand(app, SKIPPED, skipped);
    }
}

fn show_status(data: &BackupData, status: &BackupStatusDto) {
    let last_copy = status.last_complete_copy.map(|date| {
        let (day, time) = day_and_time(date, &Local);
        format!("{day} {time}")
    });
    data.set_reachable(status.reachable);
    data.set_last_copy(last_copy.unwrap_or_default().into());
    data.set_pending_changes(i32::try_from(status.pending_changes).unwrap_or(i32::MAX));
    data.set_last_error(status.last_error.map_or(-1, |error| error as i32));
    data.set_has_status(true);
}

/// The server settings page is shown: fills the form, once a session so what is typed stays.
pub fn opened(app: &Rc<App>) {
    if !owner(app) {
        return;
    }
    check(app);
    let Some(api) = app.api() else { return };
    if app.window().global::<BackupData>().get_loaded() {
        return;
    }
    app.window().global::<BackupData>().set_status("Loading".into());
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.backup_settings().await }).await;
        if !app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
            return;
        }
        let window = app.window();
        let data = window.global::<BackupData>();
        match result {
            Ok(settings) => {
                data.set_status("".into());
                // Loaded by an earlier opening: what was typed since stays.
                if data.get_loaded() {
                    return;
                }
                data.set_configured(settings.is_some());
                if let Some(settings) = settings {
                    data.set_address(settings.address.into());
                    data.set_fingerprint(settings.fingerprint.into());
                    data.set_retention_days(to_ui(settings.retention_days));
                }
                data.set_loaded(true);
            }
            Err(error) => data.set_status(app.failed(&error).into()),
        }
    });
}

/// The page is left: a key typed and not applied is not kept.
pub fn closed(app: &App) {
    app.window().global::<BackupData>().set_key(Default::default());
}

fn apply(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    let window = app.window();
    let data = window.global::<BackupData>();
    let key = data.get_key();
    let update = BackupSettingsUpdateDto {
        address: data.get_address().into(),
        key: (!key.is_empty()).then(|| key.into()),
        fingerprint: data.get_fingerprint().into(),
        retention_days: u32::try_from(data.get_retention_days()).unwrap_or(0),
    };
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.set_backup_settings(&update).await }).await;
        if !app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
            return;
        }
        match result {
            Ok(()) => {
                let window = app.window();
                let data = window.global::<BackupData>();
                data.set_key(Default::default());
                data.set_configured(true);
                notices::show(&app, "SettingsUpdated");
                check(&app);
            }
            Err(error) => {
                let key = app.failed(&error);
                notices::show(&app, &key);
            }
        }
    });
}

/// Forgets everything, when the session ends.
pub fn reset(app: &App) {
    app.backup.asked.set(None);
    let window = app.window();
    let data = window.global::<BackupData>();
    data.set_address(Default::default());
    data.set_key(Default::default());
    data.set_fingerprint(Default::default());
    data.set_retention_days(to_ui(DEFAULT_RETENTION_DAYS));
    data.set_configured(false);
    data.set_loaded(false);
    data.set_status(Default::default());
    data.set_has_status(false);
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};
    use manax_library::dto::backup::BackupStatusDto;

    use super::overdue;

    #[test]
    fn unreachable_is_told_after_a_day() {
        let now = Utc::now();
        let since = |hours| BackupStatusDto {
            unreachable_since: Some(now - TimeDelta::hours(hours)),
            ..BackupStatusDto::default()
        };
        assert!(!overdue(&since(23), now));
        assert!(overdue(&since(24), now));
        assert!(!overdue(&BackupStatusDto::default(), now));
        let back = BackupStatusDto {
            reachable: true,
            ..since(48)
        };
        assert!(!overdue(&back, now));
    }
}
