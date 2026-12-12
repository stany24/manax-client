//! The first steps of the owner: a server without save points cannot take a serie, so its owner is asked for one
//! after claiming it or signing in, until one exists. Not in the C# client.

use std::rc::Rc;
use std::sync::Arc;

use manax_library::dto::save_point::SavePointCreateDto;
use manax_library::dto::user::UserRole;
use slint::ComponentHandle;

use crate::app::App;
use crate::runtime::background;
use crate::{AppWindow, OnboardingData, Screen, notices};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<OnboardingData>();
    let weak = Rc::downgrade(app);
    data.on_create_save_point(move || {
        if let Some(app) = weak.upgrade() {
            create_save_point(&app);
        }
    });
    let weak = Rc::downgrade(app);
    data.on_skip(move || {
        if let Some(app) = weak.upgrade() {
            finish(&app);
        }
    });
}

/// Empties the form, when the session ends.
pub fn clear(app: &App) {
    let window = app.window();
    let data = window.global::<OnboardingData>();
    data.set_path(Default::default());
    data.set_error(Default::default());
    data.set_busy(false);
}

/// Shows the onboarding over the current page when the signed-in owner has no save point yet.
pub fn check(app: &Rc<App>) {
    if app.role() != UserRole::Owner {
        return;
    }
    let Some(api) = app.api() else { return };
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.save_point_ids().await }).await;
        if !app.api().is_some_and(|api| Arc::ptr_eq(&api, &session)) {
            return;
        }
        match result {
            Ok(ids) if ids.is_empty() => app.window().set_screen(Screen::Onboarding),
            Ok(_) => {}
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}

fn create_save_point(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<OnboardingData>();
    let path = data.get_path().trim().to_owned();
    // Enter in the field asks too, whatever the button's state.
    if data.get_busy() || path.is_empty() {
        return;
    }
    let Some(api) = app.api() else { return };
    data.set_busy(true);
    data.set_error(Default::default());
    let session = api.clone();
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move { api.create_save_point(&SavePointCreateDto { path }).await }).await;
        if !app.api().is_some_and(|api| Arc::ptr_eq(&api, &session)) {
            return;
        }
        let window = app.window();
        let data = window.global::<OnboardingData>();
        data.set_busy(false);
        match result {
            Ok(_) => {
                tracing::info!("first save point created");
                notices::show(&app, "SavePointAdded");
                finish(&app);
            }
            Err(error) => data.set_error(app.failed(&error).into()),
        }
    });
}

/// Back to the page under the onboarding.
fn finish(app: &Rc<App>) {
    if let Some(page) = app.current_page() {
        app.window().set_screen(page.screen());
    }
}
