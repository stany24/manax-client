mod app;
mod chapters;
mod images;
mod reader;
mod runtime;
mod series;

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
    window.run()
}
