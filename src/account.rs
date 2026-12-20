//! The account of the signed-in user on the UI settings page: changing the password.

use std::rc::Rc;

use slint::ComponentHandle;

use crate::app::{App, bind};
use crate::navigation::Page;
use crate::password;
use crate::ui_int::to_ui;
use crate::{AccountData, AppWindow};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<AccountData>();
    data.on_change(bind!(app, |app| {
        change(&app);
    }));
    data.on_edited(bind!(app, |app| {
        edited(&app);
    }));
}

/// Empties the form, when the page opens or closes.
pub fn clear(app: &App) {
    let window = app.window();
    let data = window.global::<AccountData>();
    data.set_current(Default::default());
    data.set_password(Default::default());
    data.set_confirmation(Default::default());
    data.set_status(Default::default());
    edited(app);
}

/// Checks the new password again, for the checklist and the button.
fn edited(app: &App) {
    let window = app.window();
    let data = window.global::<AccountData>();
    let check = password::check(&data.get_password(), data.get_min_password_length());
    data.set_checks(password::shown(check));
    data.set_password_ok(check.passes());
}

/// Asks the server for the length of a new password. Kept when it does not answer: it checks the password anyway.
pub fn load_rules(app: &Rc<App>) {
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        if let Some(Ok(rules)) = session.ask(|api| async move { api.password_rules().await }).await {
            app.window()
                .global::<AccountData>()
                .set_min_password_length(to_ui(rules.min_length));
            edited(&app);
        }
    });
}

fn change(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<AccountData>();
    let (current, password) = (data.get_current().to_string(), data.get_password().to_string());
    // Enter in a field asks too, whatever the button's state.
    if data.get_busy()
        || current.is_empty()
        || !password::check(&password, data.get_min_password_length()).passes()
        || data.get_confirmation() != password.as_str()
    {
        return;
    }
    let Some(session) = app.session() else { return };
    data.set_busy(true);
    data.set_status(Default::default());
    let app = app.clone();
    App::spawn(async move {
        let answer = session
            .ask(|api| async move { api.change_password(&current, &password).await })
            .await;
        let window = app.window();
        let data = window.global::<AccountData>();
        data.set_busy(false);
        let Some(result) = answer else { return };
        let status = match result {
            Ok(_) => {
                tracing::info!("password changed");
                None
            }
            Err(error) => Some(session.failed(&error)),
        };
        // The page may be left, as it is when the session was refused.
        if !matches!(app.current_page(), Some(Page::Settings)) {
            return;
        }
        if status.is_none() {
            clear(&app);
        }
        data.set_failed(status.is_some());
        data.set_status(status.as_deref().unwrap_or("PasswordChanged").into());
    });
}
