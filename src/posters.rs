//! Posters of the pages that load all of theirs at once, a few at a time.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use slint::ComponentHandle;

use crate::app::App;
use crate::images::decode_to_cover;
use crate::runtime::{background, compute, poster_permits};

#[derive(Debug, Clone, Copy)]
pub enum Owner {
    Serie(i64),
    Person(i64),
}

/// Fetches a poster covering `size` logical pixels; `loaded` runs on the UI thread when there is one. Nothing is
/// fetched once `canceled` is set.
pub fn fetch(
    app: &Rc<App>,
    owner: Owner,
    size: (f32, f32),
    canceled: Arc<AtomicBool>,
    loaded: impl FnOnce(slint::Image) + 'static,
) {
    let Some(api) = app.api() else { return };
    let scale = app.window().window().scale_factor();
    let (width, height) = ((size.0 * scale) as u32, (size.1 * scale) as u32);
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move {
            let _permit = poster_permits().acquire_owned().await;
            if canceled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let bytes = match owner {
                Owner::Serie(id) => api.serie_poster(id).await?,
                Owner::Person(id) => api.person_poster(id).await?,
            };
            let Some(bytes) = bytes else { return Ok(None) };
            Ok(compute(move || decode_to_cover(&bytes, width, height))
                .await
                .inspect_err(|error| tracing::warn!(?owner, error = error.0, "unreadable poster"))
                .ok())
        })
        .await;
        match result {
            Ok(Some(pixels)) => loaded(pixels.into_image()),
            Ok(None) => {}
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}
