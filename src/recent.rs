//! The recent tab: the series added last, one at a time over their banner, then the ones the
//! user is reading and the ones that got a chapter last, with the number of their chapters left to read.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::Duration;

use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ContinueReadingDto, ReadDto};
use manax_library::dto::serie::SerieDto;
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::app::{App, bind};
use crate::browse::full_name;
use crate::images::{decode_to_cover, decode_to_width};
use crate::models::patch;
use crate::navigation::Page;
use crate::reader::ReaderPage;
use crate::runtime::{background, compute, poster_permits};
use crate::serie_page::tag_chips;
use crate::store::Change;
use crate::ui_int::{from_ui, to_ui};
use crate::{AppWindow, BrowseData, CardMetrics, ContinueCard, FeaturedCard, RecentCard};

const CONTINUE_COUNT: u32 = 30;
const REFRESH_DELAY: Duration = Duration::from_secs(1);
/// The series added last that take turns at the top.
const FEATURED_COUNT: usize = 10;
/// The poster of a featured serie, in logical pixels, at its widest; a serie preview can be wider.
const POSTER_WIDTH: f32 = 200.0;

#[derive(Default)]
pub struct Recent {
    state: RefCell<RecentState>,
}

#[derive(Default)]
struct RecentState {
    shown: bool,
    featured: Rc<VecModel<FeaturedCard>>,
    continuing: Rc<VecModel<ContinueCard>>,
    updated: Rc<VecModel<RecentCard>>,
    /// What the server last said the user is reading.
    items: Vec<ContinueReadingDto>,
    /// Moves when the list asked for would be out of date.
    version: u64,
    /// By serie; `None` while loading and when there is none.
    posters: HashMap<i64, Option<slint::Image>>,
    /// The width the posters are decoded at, in logical pixels.
    poster_width: f32,
    /// Of the featured series, as `posters`.
    banners: HashMap<i64, Option<slint::Image>>,
    timer: Rc<Timer>,
    /// The serie and chapter to open once the chapters of the serie are loaded.
    opening: Option<(i64, i64)>,
}

impl Recent {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let recent = Rc::new(Self::default());
        app.store().subscribe(&recent, changed);
        recent
    }
}

/// `current` gives the recent tab on screen.
pub fn attach(app: &Rc<App>, window: &AppWindow, current: fn(&Rc<App>) -> Option<Rc<Recent>>) {
    window
        .global::<BrowseData>()
        .on_recent_columns_changed(bind!(app, |app| {
            let Some(recent) = current(&app) else { return };
            render(&app, &recent);
        }));
    window
        .global::<BrowseData>()
        .on_continue_reading(bind!(app, |app, chapter_id| {
            let Some(recent) = current(&app) else { return };
            let item = recent
                .state
                .borrow()
                .items
                .iter()
                .find(|item| item.chapter.id == i64::from(chapter_id))
                .map(|item| (item.chapter.serie_id, item.chapter.id));
            if let Some((serie_id, chapter_id)) = item {
                recent.state.borrow_mut().opening = Some((serie_id, chapter_id));
                app.store().ensure_reads(&app, serie_id);
                app.store().ensure_chapters(&app, serie_id);
                open_pending(&app, &recent);
            }
        }));
}

pub fn opened(app: &Rc<App>, recent: &Rc<Recent>) {
    {
        let mut state = recent.state.borrow_mut();
        state.shown = true;
        let window = app.window();
        let data = window.global::<BrowseData>();
        data.set_featured(ModelRc::from(state.featured.clone()));
        data.set_continuing(ModelRc::from(state.continuing.clone()));
        data.set_updated(ModelRc::from(state.updated.clone()));
    }
    render(app, recent);
    refresh(app, recent);
}

pub fn closed(recent: &Rc<Recent>) {
    let mut state = recent.state.borrow_mut();
    state.shown = false;
    state.version += 1;
    state.opening = None;
    state.timer.stop();
    // Loads in flight are dropped with their entry.
    state.posters.retain(|_, poster| poster.is_some());
    state.banners.retain(|_, banner| banner.is_some());
}

/// Opens the reader on the chapter asked for, once the serie's chapters are there.
fn open_pending(app: &Rc<App>, recent: &Rc<Recent>) {
    let Some((serie_id, chapter_id)) = recent.state.borrow().opening else {
        return;
    };
    let Some(chapters) = app.store().chapters(serie_id) else {
        return;
    };
    recent.state.borrow_mut().opening = None;
    let Some(index) = chapters.iter().position(|chapter| chapter.id == chapter_id) else {
        return;
    };
    let title = app
        .store()
        .serie(serie_id)
        .map(|serie| serie.title.clone())
        .unwrap_or_default();
    app.open_page(Page::Reader(ReaderPage::new(app, title, chapters, index)));
}

/// Asks for the series in progress again.
fn refresh(app: &Rc<App>, recent: &Rc<Recent>) {
    let version = {
        let mut state = recent.state.borrow_mut();
        state.version += 1;
        state.version
    };
    let allowed = app.store().can(Permission::ReadChapterRead) && app.store().can(Permission::ReadChapters);
    let Some(api) = app.api().filter(|_| allowed) else {
        recent.state.borrow_mut().items.clear();
        render(app, recent);
        return;
    };
    let app = app.clone();
    let recent = Rc::downgrade(recent);
    App::spawn(async move {
        let result = background(async move { api.continue_reading(CONTINUE_COUNT).await }).await;
        let Some(recent) = recent.upgrade() else { return };
        if recent.state.borrow().version != version {
            return;
        }
        match result {
            Ok(items) => {
                recent.state.borrow_mut().items = items;
                render(&app, &recent);
            }
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}

/// Refreshes once the changes stop for a moment.
fn refresh_later(app: &Rc<App>, recent: &Rc<Recent>) {
    let timer = {
        let mut state = recent.state.borrow_mut();
        // A list asked for before the change would bring back the previous read.
        state.version += 1;
        if !state.shown {
            return;
        }
        state.timer.clone()
    };
    let app = Rc::downgrade(app);
    let recent = Rc::downgrade(recent);
    timer.start(TimerMode::SingleShot, REFRESH_DELAY, move || {
        if let (Some(app), Some(recent)) = (app.upgrade(), recent.upgrade()) {
            refresh(&app, &recent);
        }
    });
}

/// The series added last, newest first.
fn newest(mut series: Vec<Rc<SerieDto>>, count: usize) -> Vec<Rc<SerieDto>> {
    series.sort_by_key(|serie| Reverse((serie.creation, serie.id)));
    series.truncate(count);
    series
}

/// The series modified last, newest first: twice `count`, since an edit of a serie moves that date as a new chapter does.
fn last_modified(mut series: Vec<Rc<SerieDto>>, count: usize) -> Vec<Rc<SerieDto>> {
    series.sort_by_key(|serie| Reverse((serie.last_modification, serie.id)));
    series.truncate(2 * count);
    series
}

/// The chapter added last; of chapters added together, the furthest.
fn latest(chapters: &[ChapterDto]) -> Option<&ChapterDto> {
    chapters.iter().max_by_key(|chapter| (chapter.creation, chapter.number))
}

/// How many chapters are not read to their last page.
fn unread(chapters: &[ChapterDto], read: impl Fn(i64) -> Option<ReadDto>) -> usize {
    chapters
        .iter()
        .filter(|chapter| read(chapter.id).is_none_or(|read| read.page + 1 < chapter.number_of_pages))
        .count()
}

fn render(app: &Rc<App>, recent: &Rc<Recent>) {
    if !recent.state.borrow().shown {
        return;
    }
    let store = app.store();
    let series = store.series().unwrap_or_default();
    // One full row of each.
    let columns = from_ui::<usize>(app.window().global::<BrowseData>().get_recent_columns().max(1));
    let featured = newest(series.clone(), FEATURED_COUNT);
    let updated = updated_series(app, series, columns);
    let updated_unread: Vec<usize> = updated.iter().map(|(serie, _)| unread_of(app, serie.id)).collect();

    let width = poster_width(app);
    let mut state = recent.state.borrow_mut();
    // The previews were made wider or narrower.
    if state.poster_width != width {
        state.posters.clear();
        state.poster_width = width;
    }
    let continuing: Vec<(Rc<SerieDto>, &ContinueReadingDto)> = state
        .items
        .iter()
        .filter_map(|item| Some((store.serie(item.chapter.serie_id)?, item)))
        .collect();
    let wanted: HashSet<i64> = featured
        .iter()
        .map(|serie| serie.id)
        .chain(continuing.iter().map(|(serie, _)| serie.id))
        .chain(updated.iter().map(|(serie, _)| serie.id))
        .collect();
    let featured_cards = featured_cards(app, &state, &featured);
    let updated_cards: Vec<RecentCard> = updated
        .iter()
        .zip(updated_unread)
        .map(|((serie, chapter), unread)| RecentCard {
            id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            chapter_count: serie.chapter_count,
            chapter: to_ui(*chapter),
            poster: poster_of(&state, serie.id),
            unread: to_ui(unread),
        })
        .collect();
    let continue_cards = continue_cards(&state, &continuing);
    patch(&state.featured, featured_cards, |card| card.id);
    patch(&state.updated, updated_cards, |card| card.id);
    patch(&state.continuing, continue_cards, |card| card.serie_id);

    let missing: Vec<i64> = wanted
        .into_iter()
        .filter(|id| !state.posters.contains_key(id))
        .collect();
    for &id in &missing {
        state.posters.insert(id, None);
    }
    let banners = app.store().feature(FeatureType::Banners);
    let missing_banners: Vec<i64> = featured
        .iter()
        .map(|serie| serie.id)
        .filter(|id| banners && !state.banners.contains_key(id))
        .collect();
    for &id in &missing_banners {
        state.banners.insert(id, None);
    }
    drop(state);
    for id in missing {
        load_image(app, Rc::downgrade(recent), Picture::Poster(id));
    }
    for id in missing_banners {
        load_image(app, Rc::downgrade(recent), Picture::Banner(id));
    }
}

fn poster_of(state: &RecentState, id: i64) -> slint::Image {
    state.posters.get(&id).cloned().flatten().unwrap_or_default()
}

/// The series that got a chapter last, the newest first, with the number of that chapter. Asks for the chapters of the
/// ones it looks at; `Chapters` renders again.
fn updated_series(app: &Rc<App>, series: Vec<Rc<SerieDto>>, count: usize) -> Vec<(Rc<SerieDto>, u32)> {
    let store = app.store();
    let mut updated = Vec::new();
    if store.can(Permission::ReadChapters) {
        for serie in last_modified(series, count) {
            store.ensure_chapters(app, serie.id);
            let chapters = store.chapters(serie.id);
            if let Some(chapter) = chapters.as_deref().and_then(latest) {
                updated.push((serie, chapter.creation, chapter.number));
            }
        }
    }
    updated.sort_by_key(|(serie, date, _)| Reverse((*date, serie.id)));
    updated.truncate(count);
    updated.into_iter().map(|(serie, _, number)| (serie, number)).collect()
}

/// The chapters of a serie not finished: the badge of its poster. The badges need the chapters and reads of each;
/// `Chapters` and `ReadsLoaded` render again.
fn unread_of(app: &Rc<App>, serie_id: i64) -> usize {
    let store = app.store();
    if !(store.can(Permission::ReadChapterRead) && store.can(Permission::ReadChapters)) {
        return 0;
    }
    store.ensure_chapters(app, serie_id);
    store.ensure_reads(app, serie_id);
    match store.chapters(serie_id) {
        Some(chapters) if store.reads_settled(serie_id) => unread(&chapters, |id| store.read(id)),
        _ => 0,
    }
}

/// The cards of the newest series: their credits once each, joined.
fn featured_cards(app: &Rc<App>, state: &RecentState, featured: &[Rc<SerieDto>]) -> Vec<FeaturedCard> {
    let persons: HashMap<i64, String> = app
        .store()
        .persons()
        .unwrap_or_default()
        .iter()
        .map(|person| (person.id, full_name(person)))
        .collect();
    featured
        .iter()
        .map(|serie| {
            let mut names: Vec<&str> = Vec::new();
            for credit in &serie.persons {
                if let Some(name) = persons.get(&credit.person_id)
                    && !names.contains(&name.as_str())
                {
                    names.push(name);
                }
            }
            FeaturedCard {
                id: to_ui(serie.id),
                title: serie.title.as_str().into(),
                description: serie.description.as_str().into(),
                tags: ModelRc::new(VecModel::from(tag_chips(app, serie))),
                persons: names.join(", ").into(),
                poster: poster_of(state, serie.id),
                banner: state.banners.get(&serie.id).cloned().flatten().unwrap_or_default(),
            }
        })
        .collect()
}

fn continue_cards(state: &RecentState, continuing: &[(Rc<SerieDto>, &ContinueReadingDto)]) -> Vec<ContinueCard> {
    continuing
        .iter()
        .map(|(serie, item)| ContinueCard {
            chapter_id: to_ui(item.chapter.id),
            serie_id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            number: to_ui(item.chapter.number),
            page: item.read.as_ref().map_or(0, |read| to_ui(read.page).saturating_add(1)),
            poster: poster_of(state, serie.id),
            started: item.read.is_some(),
            progress: item.read.as_ref().map_or(0.0, |read| {
                (read.page + 1) as f32 / item.chapter.number_of_pages.max(1) as f32
            }),
        })
        .collect()
}

/// Wide enough for the featured poster and for a serie preview.
fn poster_width(app: &App) -> f32 {
    POSTER_WIDTH.max(app.window().global::<CardMetrics>().get_max_width())
}

#[derive(Clone, Copy)]
enum Picture {
    Poster(i64),
    Banner(i64),
}

/// Fetches a poster at the size of the featured one, or a banner as wide as the window.
fn load_image(app: &Rc<App>, recent: Weak<Recent>, picture: Picture) {
    let Some(api) = app.api() else { return };
    let window = app.window();
    let scale = window.window().scale_factor();
    let width = (poster_width(app) * scale).round() as u32;
    let height = width * 3 / 2;
    // Already in physical pixels.
    let banner_width = window.window().size().width;
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move {
            let _permit = poster_permits().acquire_owned().await;
            let (bytes, id) = match picture {
                Picture::Poster(id) => (api.serie_poster(id).await?, id),
                Picture::Banner(id) => (api.serie_banner(id).await?, id),
            };
            let Some(bytes) = bytes else {
                return Ok(None);
            };
            let decoded = compute(move || match picture {
                Picture::Poster(_) => decode_to_cover(&bytes, width, height),
                Picture::Banner(_) => decode_to_width(&bytes, banner_width),
            });
            Ok(match decoded.await {
                Ok(pixels) => Some(pixels),
                Err(error) => {
                    tracing::warn!(serie = id, error = error.0, "unreadable image");
                    None
                }
            })
        })
        .await;
        match result {
            Ok(Some(pixels)) => {
                let Some(recent) = recent.upgrade() else { return };
                let mut state = recent.state.borrow_mut();
                let slot = match picture {
                    Picture::Poster(id) => state.posters.get_mut(&id),
                    Picture::Banner(id) => state.banners.get_mut(&id),
                };
                match slot {
                    Some(slot) => *slot = Some(pixels.into_image()),
                    // Closed or changed meanwhile.
                    None => return,
                }
                drop(state);
                render(&app, &recent);
            }
            Ok(None) => {}
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}

/// Follows the store: the series and what their cards show, and what changes the series in progress.
fn changed(app: &Rc<App>, recent: &Rc<Recent>, change: &Change) {
    match change {
        Change::SeriesLoaded | Change::Serie(_) | Change::SerieRemoved(_) | Change::Catalog(_) => render(app, recent),
        Change::Poster(id) => {
            recent.state.borrow_mut().posters.remove(id);
            render(app, recent);
        }
        Change::Banner(id) => {
            recent.state.borrow_mut().banners.remove(id);
            render(app, recent);
        }
        Change::Read(_) | Change::UnknownChapterRemoved => {
            refresh_later(app, recent);
            render(app, recent);
        }
        Change::ReadsLoaded(_) => render(app, recent),
        // A new chapter, or a new page count, can finish a serie or open it again.
        Change::Chapters(_) => {
            refresh_later(app, recent);
            open_pending(app, recent);
            render(app, recent);
        }
        Change::ChaptersFailed(serie_id, _) => {
            let mut state = recent.state.borrow_mut();
            if state.opening.is_some_and(|(serie, _)| serie == *serie_id) {
                state.opening = None;
            }
        }
        Change::Resync => {
            let mut state = recent.state.borrow_mut();
            state.posters.clear();
            state.banners.clear();
            drop(state);
            if recent.state.borrow().shown {
                refresh(app, recent);
            }
        }
        Change::Permissions if recent.state.borrow().shown => refresh(app, recent),
        // Off, the featured series show their poster.
        Change::Features => {
            if !app.store().feature(FeatureType::Banners) {
                recent.state.borrow_mut().banners.clear();
            }
            render(app, recent);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::chapter::ChapterDto;
    use manax_library::dto::read::ReadDto;

    use super::{latest, unread};

    #[test]
    fn a_chapter_is_unread_until_its_last_page() {
        let chapters: Vec<ChapterDto> = (1..=3)
            .map(|id| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "serieId": 1, "number": id, "title": null, "numberOfPages": 10,
                    "creation": "2026-12-09T10:20:30Z", "lastModification": "2026-12-09T10:20:30Z"
                }))
                .unwrap()
            })
            .collect();
        let read = |chapter_id: i64| {
            let page = match chapter_id {
                1 => 9,
                2 => 3,
                _ => return None,
            };
            Some(ReadDto {
                chapter_id,
                page,
                date: Default::default(),
                user_id: 1,
            })
        };
        assert_eq!(unread(&chapters, read), 2);
        // Added together, the furthest is the latest.
        assert_eq!(latest(&chapters).map(|chapter| chapter.number), Some(3));
    }
}
