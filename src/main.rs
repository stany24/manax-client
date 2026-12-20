// A release build opens no console beside the window on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod account;
mod app;
mod archives;
mod artwork;
mod auto_upload;
mod backup;
mod browse;
mod categories;
mod chapters;
mod cleanup;
mod collate;
mod creation;
mod editable;
mod editor;
mod fetch;
mod files;
mod filter;
mod folders;
mod form_bounds;
mod history;
mod images;
mod import_run;
mod issues;
mod komga;
mod language;
mod limits;
mod local_settings;
mod login_store;
mod logs;
mod manga_updates;
mod manual;
mod migration;
mod migrator;
mod models;
mod navigation;
mod notices;
mod onboarding;
mod open_chapter;
mod password;
mod person;
mod persons;
mod pictures;
mod popup;
mod prepare;
mod ranks;
mod reader;
mod reader_settings;
mod reading_history;
mod recent;
mod replace;
mod report;
mod runtime;
mod serie_edit;
mod serie_page;
mod serie_pick;
mod series;
mod server_settings;
mod session;
mod sidebar;
mod source_engine;
mod source_import;
mod sources;
mod split;
mod stats;
mod storage;
mod store;
mod tags;
#[cfg(test)]
mod test_server;
mod theme;
mod time_left;
mod ui_int;
mod upload;
mod upload_limit;
mod upload_settings;
mod upload_trash;
mod users;
mod view;
mod web;

use std::rc::Rc;

// The generated types, reachable as `crate::…` by every module.
use manax_client_ui::*;
use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
use slint::winit_030::{EventResult, WinitWindowAccessor};

fn main() -> Result<(), slint::PlatformError> {
    logs::init();

    let window = AppWindow::new()?;
    // Ties the window to `manax-client.desktop` on Linux, for its name and icon.
    slint::set_xdg_app_id("manax-client")?;
    let app = app::App::new(&window);
    theme::attach(&window, &app.local.appearance);
    app::wire(&app, &window);
    app::start(&app);
    watch_input(&app, &window);
    window.run()
}

/// Watches the input of the window before Slint sees it. The reader counts reading time only while there is some.
/// The mouse back and forward buttons move in the history wherever the pointer is: Slint's own items would take
/// these presses (any TouchArea or list grabs every button), so they are caught from winit.
fn watch_input(app: &Rc<app::App>, window: &AppWindow) {
    let app = Rc::downgrade(app);
    window.window().on_winit_window_event(move |_, event| {
        let Some(app) = app.upgrade() else {
            return EventResult::Propagate;
        };
        if matches!(
            event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::MouseInput { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::KeyboardInput { .. }
                | WindowEvent::Touch(_)
                | WindowEvent::PinchGesture { .. }
                | WindowEvent::PanGesture { .. }
        ) {
            reader::input(&app);
        }
        let WindowEvent::MouseInput {
            state: ElementState::Pressed,
            button,
            ..
        } = event
        else {
            return EventResult::Propagate;
        };
        match button {
            MouseButton::Back => app.go_back(),
            MouseButton::Forward => app.go_forward(),
            _ => return EventResult::Propagate,
        }
        EventResult::PreventDefault
    });
}
