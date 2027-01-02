//! Posters and banners as shown: the one fetch of them, a few at a time, and where each load stands.

use std::cell::RefMut;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::api::ManaxApi;
use slint::ComponentHandle;

use crate::app::App;
use crate::images::{DecodeError, Pixels, decode_to_cover, decode_to_width};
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

impl Picture {
    /// The one `change` is about.
    fn of(change: &Change) -> Option<Self> {
        match change {
            Change::Poster(id) => Some(Self::Poster(*id)),
            Change::Banner(id) => Some(Self::Banner(*id)),
            Change::PersonPoster(id) => Some(Self::PersonPoster(*id)),
            _ => None,
        }
    }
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

    /// Slow: off the UI thread.
    pub fn read(self, bytes: &[u8]) -> Result<Pixels, DecodeError> {
        match self {
            Self::Cover(width, height) => decode_to_cover(bytes, width, height),
            Self::Width(width) => decode_to_width(bytes, width),
        }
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
            Ok(match compute(move || decode.read(&bytes)).await {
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
                session.failed_quietly(&error);
                Fetched::Failed
            }
        });
    });
}

/// A page showing pictures: [`want`] gives it those it asks for, [`changed`] the ones that changed since.
pub trait Pictured: 'static {
    /// What is kept of a picture.
    type Kept: 'static;

    fn slots(&self) -> RefMut<'_, Slots<Self::Kept>>;

    /// The slots are not borrowed: it may read the page.
    fn keep(&self, image: slint::Image) -> Self::Kept;

    /// Shows the picture as the slots now hold it: arrived, or forgotten.
    fn show(app: &Rc<App>, page: &Rc<Self>, picture: Picture);
}

/// The pictures the page shows from now on, all of them: fetches the ones it lacks. The slots must not be borrowed by
/// the caller.
pub fn want<P: Pictured>(app: &Rc<App>, page: &Rc<P>, wanted: impl IntoIterator<Item = (Picture, Decode)>) {
    let missing = page.slots().want(wanted);
    for load in missing {
        start(app, page, load);
    }
}

/// Forgets what `change` puts out of date, and fetches again the picture changed if the page shows it. To be told of
/// every change, even hidden. After a `Resync` the page asks again itself, as it renders.
pub fn changed<P: Pictured>(app: &Rc<App>, page: &Rc<P>, change: &Change) {
    let forgotten = page.slots().invalidate(change);
    let Some(picture) = Picture::of(change) else { return };
    if forgotten {
        P::show(app, page, picture);
    }
    let missing = page.slots().want_again(picture);
    if let Some(load) = missing {
        start(app, page, load);
    }
}

/// Fetches into the slots; the page shows the picture only when it is loaded and its slot not forgotten meanwhile.
fn start<P: Pictured>(app: &Rc<App>, page: &Rc<P>, (picture, decode, load): Load) {
    let app_ref = Rc::downgrade(app);
    let page = Rc::downgrade(page);
    fetch(app, picture, decode, load.clone(), move |fetched| {
        let (Some(app), Some(page)) = (app_ref.upgrade(), page.upgrade()) else {
            return;
        };
        let fetched = fetched.map(|image| page.keep(image));
        let arrived = settle(&mut page.slots(), picture, &load, fetched);
        if arrived {
            P::show(&app, &page, picture);
        }
    });
}

/// A load to start; the flag cancels it.
type Load = (Picture, Decode, Arc<AtomicBool>);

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
    /// Those the page shows, to fetch again when they change.
    wanted: HashMap<Picture, Decode>,
}

impl<V> Default for Slots<V> {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            wanted: HashMap::new(),
        }
    }
}

impl<V> Slots<V> {
    /// Wants these pictures and no other; the loads to start for the ones not there, in this order. What is not wanted
    /// any more stays until it is forgotten.
    fn want(&mut self, wanted: impl IntoIterator<Item = (Picture, Decode)>) -> Vec<Load> {
        let wanted: Vec<_> = wanted.into_iter().collect();
        self.wanted = wanted.iter().copied().collect();
        wanted
            .into_iter()
            .filter_map(|(picture, decode)| Some((picture, decode, self.ask(picture)?)))
            .collect()
    }

    /// The load to start if the picture is wanted and not there.
    fn want_again(&mut self, picture: Picture) -> Option<Load> {
        let decode = *self.wanted.get(&picture)?;
        Some((picture, decode, self.ask(picture)?))
    }

    /// Wants no picture any more, as the page closes, and forgets the slots `keep` refuses.
    pub fn release(&mut self, keep: impl FnMut(Picture, &Slot<V>) -> bool) {
        self.wanted.clear();
        self.retain(keep);
    }

    /// The flag of the load to start, if one must.
    fn ask(&mut self, picture: Picture) -> Option<Arc<AtomicBool>> {
        if self.slots.contains_key(&picture) {
            return None;
        }
        let load = Arc::new(AtomicBool::new(false));
        self.slots.insert(picture, Slot::Loading(load.clone()));
        Some(load)
    }

    /// Records how the load of `load` ended; false when that load was canceled or superseded.
    fn finish(&mut self, picture: Picture, load: &Arc<AtomicBool>, fetched: Fetched<V>) -> bool {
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
    fn invalidate(&mut self, change: &Change) -> bool {
        match change {
            Change::Resync => {
                let any = !self.slots.is_empty();
                self.clear();
                any
            }
            _ => Picture::of(change).is_some_and(|picture| self.forget(picture)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{Decode, Fetched, Picture, Slots, settle};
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
    fn the_pictures_wanted_are_fetched_in_their_order() {
        let mut slots = Slots::<u8>::default();
        let all: Vec<_> = (0..50).map(|id| (Picture::Poster(id), Decode::Width(1))).collect();
        slots.want(all[10..12].iter().copied());
        let loads: Vec<_> = slots.want(all.iter().copied()).into_iter().map(|load| load.0).collect();
        let missing = all[..10].iter().chain(&all[12..]).map(|(picture, _)| *picture);
        assert!(loads.into_iter().eq(missing));
    }

    #[test]
    fn a_picture_wanted_is_fetched_again_once_forgotten_until_released() {
        let mut slots = Slots::<u8>::default();
        let banner = Picture::Banner(1);
        let all = [(POSTER, Decode::Width(1)), (banner, Decode::Width(2))];
        assert_eq!(slots.want(all).len(), 2);
        assert!(slots.want(all).is_empty());
        assert!(slots.want_again(POSTER).is_none());
        assert!(slots.invalidate(&Change::Poster(1)));
        let (picture, decode, _) = slots.want_again(POSTER).unwrap();
        assert!(picture == POSTER && matches!(decode, Decode::Width(1)));

        // Only the last pictures wanted are.
        slots.want([(POSTER, Decode::Width(1))]);
        slots.invalidate(&Change::Banner(1));
        assert!(slots.want_again(banner).is_none());

        slots.release(|_, _| false);
        assert!(slots.want_again(POSTER).is_none());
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
