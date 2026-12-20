//! Posters and banners as shown: the one fetch of them, a few at a time, and where each load stands.

use std::cell::RefMut;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::api::ManaxApi;
use slint::ComponentHandle;

use crate::app::App;
use crate::images::{Pixels, decode_to_cover, decode_to_width};
use crate::runtime::{compute, poster_permits};
use crate::store::Change;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Picture {
    /// Of a serie.
    Poster(i64),
    /// Of a serie.
    Banner(i64),
    PersonPoster(i64),
}

/// The size a picture is decoded at, in physical pixels.
#[derive(Debug, Clone, Copy)]
pub enum Decode {
    Cover(u32, u32),
    Width(u32),
}

impl Decode {
    /// Covering `size` logical pixels.
    pub fn cover(app: &App, size: (f32, f32)) -> Self {
        let scale = app.window().window().scale_factor();
        Self::Cover((size.0 * scale) as u32, (size.1 * scale) as u32)
    }
}

/// How a fetch ended.
pub enum Fetched<V> {
    Loaded(V),
    Missing,
    /// The request failed, or the image cannot be read.
    Failed,
    Canceled,
}

impl<V> Fetched<V> {
    pub fn map<W>(self, work: impl FnOnce(V) -> W) -> Fetched<W> {
        match self {
            Self::Loaded(value) => Fetched::Loaded(work(value)),
            Self::Missing => Fetched::Missing,
            Self::Failed => Fetched::Failed,
            Self::Canceled => Fetched::Canceled,
        }
    }
}

/// Fetches a picture; `done` runs on the UI thread. Nothing is asked once `canceled` is set.
pub fn fetch(
    app: &Rc<App>,
    picture: Picture,
    decode: Decode,
    canceled: Arc<AtomicBool>,
    done: impl FnOnce(Fetched<slint::Image>) + 'static,
) {
    let Some(session) = app.session() else { return };
    App::spawn(async move {
        let call = |api: Arc<ManaxApi>| async move {
            let _permit = poster_permits().acquire_owned().await;
            if canceled.load(Ordering::Relaxed) {
                return Ok(Fetched::Canceled);
            }
            let bytes = match picture {
                Picture::Poster(id) => api.serie_poster(id).await?,
                Picture::Banner(id) => api.serie_banner(id).await?,
                Picture::PersonPoster(id) => api.person_poster(id).await?,
            };
            let Some(bytes) = bytes else {
                return Ok(Fetched::Missing);
            };
            let decoded = compute(move || match decode {
                Decode::Cover(width, height) => decode_to_cover(&bytes, width, height),
                Decode::Width(width) => decode_to_width(&bytes, width),
            });
            Ok(match decoded.await {
                Ok(pixels) => Fetched::Loaded(pixels),
                Err(error) => {
                    tracing::warn!(?picture, error = error.0, "unreadable image");
                    Fetched::Failed
                }
            })
        };
        done(match session.ask(call).await {
            None => Fetched::Canceled,
            Some(Ok(fetched)) => fetched.map(Pixels::into_image),
            Some(Err(error)) => {
                session.failed(&error);
                Fetched::Failed
            }
        });
    });
}

/// Fetches `picture` into the page's slots unless it is there or loading; `arrived` runs on the UI thread only when
/// the picture is loaded and still wanted, with the page still alive. `slots` must not be borrowed by the caller.
pub fn want<P: 'static, V: 'static>(
    app: &Rc<App>,
    page: &Rc<P>,
    slots: fn(&P) -> RefMut<'_, Slots<V>>,
    picture: Picture,
    decode: Decode,
    store: fn(&P, slint::Image) -> V,
    arrived: fn(&Rc<App>, &Rc<P>, Picture),
) {
    let Some(load) = slots(page).ask(picture) else { return };
    let app_ref = Rc::downgrade(app);
    let page = Rc::downgrade(page);
    fetch(app, picture, decode, load.clone(), move |fetched| {
        let (Some(app), Some(page)) = (app_ref.upgrade(), page.upgrade()) else {
            return;
        };
        // Before the slots are borrowed: `store` may read the page.
        let fetched = fetched.map(|image| store(&page, image));
        let wanted = settle(&mut slots(&page), picture, &load, fetched);
        if wanted {
            arrived(&app, &page, picture);
        }
    });
}

/// Finishes the load; whether its picture is there to be shown.
fn settle<V>(slots: &mut Slots<V>, picture: Picture, load: &Arc<AtomicBool>, fetched: Fetched<V>) -> bool {
    slots.finish(picture, load, fetched) && slots.get(picture).is_some()
}

pub enum Slot<V> {
    /// Set to cancel it.
    Loading(Arc<AtomicBool>),
    Loaded(V),
    Missing,
    Failed,
}

/// The pictures a page holds. A load is only asked once, until its slot is forgotten.
pub struct Slots<V> {
    slots: HashMap<Picture, Slot<V>>,
}

impl<V> Default for Slots<V> {
    fn default() -> Self {
        Self { slots: HashMap::new() }
    }
}

impl<V> Slots<V> {
    /// The flag of the load to start, if one must.
    pub fn ask(&mut self, picture: Picture) -> Option<Arc<AtomicBool>> {
        if self.slots.contains_key(&picture) {
            return None;
        }
        let load = Arc::new(AtomicBool::new(false));
        self.slots.insert(picture, Slot::Loading(load.clone()));
        Some(load)
    }

    /// Records how the load of `load` ended; false when that load was canceled or superseded.
    pub fn finish(&mut self, picture: Picture, load: &Arc<AtomicBool>, fetched: Fetched<V>) -> bool {
        if !matches!(self.slots.get(&picture), Some(Slot::Loading(current)) if Arc::ptr_eq(current, load)) {
            return false;
        }
        let slot = match fetched {
            Fetched::Loaded(value) => Slot::Loaded(value),
            Fetched::Missing => Slot::Missing,
            Fetched::Failed => Slot::Failed,
            Fetched::Canceled => {
                self.slots.remove(&picture);
                return true;
            }
        };
        self.slots.insert(picture, slot);
        true
    }

    pub fn get(&self, picture: Picture) -> Option<&V> {
        match self.slots.get(&picture) {
            Some(Slot::Loaded(value)) => Some(value),
            _ => None,
        }
    }

    pub fn get_mut(&mut self, picture: Picture) -> Option<&mut V> {
        match self.slots.get_mut(&picture) {
            Some(Slot::Loaded(value)) => Some(value),
            _ => None,
        }
    }

    pub fn loaded(&self) -> impl Iterator<Item = (Picture, &V)> {
        self.slots.iter().filter_map(|(picture, slot)| match slot {
            Slot::Loaded(value) => Some((*picture, value)),
            _ => None,
        })
    }

    /// Forgets the slots `keep` refuses, canceling their loads.
    pub fn retain(&mut self, mut keep: impl FnMut(Picture, &Slot<V>) -> bool) {
        self.slots.retain(|picture, slot| {
            let kept = keep(*picture, slot);
            if let (false, Slot::Loading(load)) = (kept, slot) {
                load.store(true, Ordering::Relaxed);
            }
            kept
        });
    }

    /// Whether there was something to forget.
    pub fn forget(&mut self, picture: Picture) -> bool {
        let slot = self.slots.remove(&picture);
        if let Some(Slot::Loading(load)) = &slot {
            load.store(true, Ordering::Relaxed);
        }
        slot.is_some()
    }

    pub fn clear(&mut self) {
        self.retain(|_, _| false);
    }

    /// Forgets what `change` puts out of date; whether there was something.
    pub fn invalidate(&mut self, change: &Change) -> bool {
        match change {
            Change::Poster(id) => self.forget(Picture::Poster(*id)),
            Change::Banner(id) => self.forget(Picture::Banner(*id)),
            Change::PersonPoster(id) => self.forget(Picture::PersonPoster(*id)),
            Change::Resync => {
                let any = !self.slots.is_empty();
                self.clear();
                any
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{Fetched, Picture, Slots, settle};
    use crate::store::Change;

    const POSTER: Picture = Picture::Poster(1);

    #[test]
    fn asking_twice_starts_one_load() {
        let mut slots = Slots::<u8>::default();
        let load = slots.ask(POSTER).unwrap();
        assert!(slots.ask(POSTER).is_none());
        assert!(slots.finish(POSTER, &load, Fetched::Loaded(7)));
        assert!(slots.ask(POSTER).is_none());
        assert_eq!(slots.get(POSTER), Some(&7));
    }

    #[test]
    fn a_result_arriving_after_forget_is_ignored() {
        let mut slots = Slots::<u8>::default();
        let load = slots.ask(POSTER).unwrap();
        assert!(slots.forget(POSTER));
        assert!(load.load(Ordering::Relaxed));
        assert!(!slots.finish(POSTER, &load, Fetched::Loaded(7)));
        assert_eq!(slots.get(POSTER), None);
    }

    #[test]
    fn an_old_load_does_not_fill_the_slot_asked_again() {
        let mut slots = Slots::<u8>::default();
        let old = slots.ask(POSTER).unwrap();
        slots.forget(POSTER);
        let new = slots.ask(POSTER).unwrap();
        assert!(!slots.finish(POSTER, &old, Fetched::Loaded(1)));
        assert!(slots.finish(POSTER, &new, Fetched::Loaded(2)));
        assert_eq!(slots.get(POSTER), Some(&2));
    }

    #[test]
    fn only_a_loaded_picture_still_wanted_arrives() {
        let mut slots = Slots::<u8>::default();
        let old = slots.ask(POSTER).unwrap();
        slots.forget(POSTER);
        let new = slots.ask(POSTER).unwrap();
        assert!(!settle(&mut slots, POSTER, &old, Fetched::Loaded(1)));
        assert!(!settle(&mut slots, POSTER, &new, Fetched::Missing));
        assert!(slots.ask(POSTER).is_none());
    }

    #[test]
    fn a_canceled_load_frees_the_slot() {
        let mut slots = Slots::<u8>::default();
        let load = slots.ask(POSTER).unwrap();
        assert!(!settle(&mut slots, POSTER, &load, Fetched::Canceled));
        assert!(slots.ask(POSTER).is_some());
    }

    #[test]
    fn a_resync_empties_everything() {
        let mut slots = Slots::<u8>::default();
        let loading = slots.ask(POSTER).unwrap();
        let banner = Picture::Banner(1);
        let load = slots.ask(banner).unwrap();
        slots.finish(banner, &load, Fetched::Missing);
        assert!(slots.invalidate(&Change::Resync));
        assert!(loading.load(Ordering::Relaxed));
        assert!(slots.ask(POSTER).is_some());
        assert!(slots.ask(banner).is_some());
    }

    #[test]
    fn a_new_poster_leaves_the_other_pictures() {
        let mut slots = Slots::<u8>::default();
        let others = [Picture::Poster(2), Picture::Banner(1), Picture::PersonPoster(1)];
        for picture in others.into_iter().chain([POSTER]) {
            let load = slots.ask(picture).unwrap();
            slots.finish(picture, &load, Fetched::Loaded(7));
        }
        assert!(slots.invalidate(&Change::Poster(1)));
        assert_eq!(slots.get(POSTER), None);
        assert!(others.into_iter().all(|picture| slots.get(picture) == Some(&7)));
    }
}
