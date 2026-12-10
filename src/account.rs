//! The account of the signed-in user on the UI settings page, as C# `AccountSettings`: changing the password.

use std::rc::Rc;
use std::sync::Arc;

use slint::ComponentHandle;

use crate::app::App;
use crate::navigation::Page;
use crate::runtime::background;
use crate::{AccountData, AppWindow};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let weak = Rc::downgrade(app);
    window.global::<AccountData>().on_change(move || {
        if let Some(app) = weak.upgrade() {
            change(&app);
        }
    });
}

/// Empties the form, when the page opens or closes.
pub fn clear(app: &App) {
    let window = app.window();
    let data = window.global::<AccountData>();
    data.set_current(Default::default());
    data.set_password(Default::default());
    data.set_confirmation(Default::default());
    data.set_status(Default::default());
}

fn change(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<AccountData>();
    let (current, password) = (data.get_current().to_string(), data.get_password().to_string());
    // Enter in a field asks too, whatever the button's state.
    if data.get_busy() || current.is_empty() || password.is_empty() || data.get_confirmation() != password.as_str() {
        return;
    }
    let Some(api) = app.api() else { return };
    data.set_busy(true);
    data.set_status(Default::default());
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.change_password(&current, &password).await }).await;
        let window = app.window();
        let data = window.global::<AccountData>();
        data.set_busy(false);
        let status = match result {
            Ok(_) => {
                tracing::info!("password changed");
                None
            }
            Err(error) => Some(app.failed(&error)),
        };
        // The page may be left, or the session over.
        if !matches!(app.current_page(), Some(Page::Settings))
            || !app.api().is_some_and(|api| Arc::ptr_eq(&api, &session))
        {
            return;
        }
        if status.is_none() {
            clear(&app);
        }
        data.set_failed(status.is_some());
        data.set_status(status.as_deref().unwrap_or("PasswordChanged").into());
    });
}
