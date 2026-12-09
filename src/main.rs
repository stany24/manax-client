mod app;
mod chapters;
mod history;
mod images;
mod navigation;
mod reader;
mod runtime;
mod series;
mod sidebar;

use std::rc::Rc;

use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
use slint::winit_030::{EventResult, WinitWindowAccessor};

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let window = AppWindow::new()?;
    let app = app::App::new(&window);
    app::wire(&app, &window);
    mouse_history_buttons(&app, &window);
    window.run()
}

/// The mouse back and forward buttons move in the history wherever the pointer is. Slint's own items would take
/// these presses (any TouchArea or list grabs every button), so they are caught from winit before Slint sees them.
fn mouse_history_buttons(app: &Rc<app::App>, window: &AppWindow) {
    let app = Rc::downgrade(app);
    window.window().on_winit_window_event(move |_, event| {
        let WindowEvent::MouseInput {
            state: ElementState::Pressed,
            button,
            ..
        } = event
        else {
            return EventResult::Propagate;
        };
        let Some(app) = app.upgrade() else {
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
