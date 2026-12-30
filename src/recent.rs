//! The recent tab: the series added last, one at a time over their banner, then the ones that got
//! a chapter last, with the number of their chapters left to read, and the ones the user is reading.

use std::cell::{Cell, RefCell, RefMut};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use manax_library::dto::action::Action;
use manax_library::dto::chapter::LatestChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ContinueReadingDto, SerieProgressDto};
use manax_library::dto::serie::SerieDto;
use slint::{ComponentHandle, ModelRc, Timer, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Pictured, Slot, Slots};
use crate::browse::full_name;
use crate::home_rating::{self, HomeLimit};
use crate::models::patch;
use crate::open_chapter::OpenChapter;
use crate::serie_page::tag_chips;
use crate::store::{self, Change, Load};
use crate::ui_int::{chapter_to_ui, from_ui, to_ui};
use crate::{AppWindow, BrowseData, CardMetrics, ContinueCard, FeaturedCard, PersonChip, RecentCard};

const CONTINUE_COUNT: u32 = 30;
const REFRESH_DELAY: Duration = Duration::from_secs(1);
/// The series added last that take turns at the top.
const FEATURED_COUNT: usize = 10;
/// The poster of a featured serie, in logical pixels, at its widest; a serie preview can be wider.
const POSTER_WIDTH: f32 = 200.0;

#[derive(Default)]
pub struct Recent {
    state: RefCell<RecentState>,
    open: Rc<OpenChapter>,
}

#[derive(Default)]
struct RecentState {
    shown: bool,
    featured: Rc<VecModel<FeaturedCard>>,
    continuing: Rc<VecModel<ContinueCard>>,
    updated: Rc<VecModel<RecentCard>>,
    /// What the user is reading.
    items: Load<Vec<ContinueReadingDto>>,
    /// The series that got a chapter last, as far as the row was scrolled.
    latest: Load<Vec<LatestChapterDto>>,
    /// How many of them are asked for: it only grows, so that a refresh keeps the place in the row.
    asked: Rc<Cell<u32>>,
    /// The maximum age rating both rows are asked with.
    maximum: Rc<Cell<Option<i32>>>,
    /// The posters of the series shown, and the banners of the featured ones.
    pictures: Slots<slint::Image>,
    /// The width the posters are decoded at, in logical pixels.
    poster_width: f32,
    timer: Rc<Timer>,
    latest_timer: Rc<Timer>,
}

impl Recent {
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        Rc::new(Self {
            open: OpenChapter::new(app),
            ..Self::default()
        })
    }
}

/// `current` gives the recent tab on screen.
pub fn attach(app: &Rc<App>, window: &AppWindow, current: fn(&Rc<App>) -> Option<Rc<Recent>>) {
    window
        .global::<BrowseData>()
        .on_updated_wanted_changed(bind!(app, |app| {
            let Some(recent) = current(&app) else { return };
            // Wider previews, or a row scrolled further.
            render(&app, &recent);
            if wanted(&app) > recent.state.borrow().asked.get() {
                refresh_latest(&app, &recent);
            }
        }));
    window
        .global::<BrowseData>()
        .on_continue_reading(bind!(app, |app, chapter_id| {
            let Some(recent) = current(&app) else { return };
            let item = recent
                .state
                .borrow()
                .items
                .value()
                .into_iter()
                .flatten()
                .find(|item| item.chapter.id == i64::from(chapter_id))
                .map(|item| (item.chapter.serie_id, item.chapter.id));
            if let Some((serie_id, chapter_id)) = item {
                recent.open.ask(&app, serie_id, chapter_id);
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
    load(app, recent);
}

/// Asks for what the tab shows again.
pub fn load(app: &Rc<App>, recent: &Rc<Recent>) {
    refresh(app, recent);
    refresh_latest(app, recent);
}

pub fn closed(recent: &Rc<Recent>) {
    recent.open.cancel();
    let mut state = recent.state.borrow_mut();
    state.shown = false;
    state.timer.stop();
    state.latest_timer.stop();
    // Loads in flight are dropped with their entry.
    state.pictures.release(|_, slot| matches!(slot, Slot::Loaded(_)));
}

fn items(recent: &Recent) -> RefMut<'_, Load<Vec<ContinueReadingDto>>> {
    RefMut::map(recent.state.borrow_mut(), |state| &mut state.items)
}

/// The maximum age rating to ask the rows with, read on each fetch: another may be picked during the one before.
fn asked_maximum(app: &App, recent: &Recent) -> Rc<Cell<Option<i32>>> {
    let maximum = recent.state.borrow().maximum.clone();
    maximum.set(home_rating::maximum(app));
    maximum
}

/// Asks for the series in progress again.
fn refresh(app: &Rc<App>, recent: &Rc<Recent>) {
    if !app.store().allows_action(Action::ReadProgress) {
        *items(recent) = Load::default();
        render(app, recent);
        return;
    }
    let maximum = asked_maximum(app, recent);
    store::load_own(
        app,
        recent,
        items,
        Load::refresh,
        move |api| {
            let maximum = maximum.get();
            async move { api.continue_reading(CONTINUE_COUNT, maximum).await }
        },
        render,
    );
}

/// Refreshes once the changes stop for a moment. Hidden, the tab asks again when it is opened.
fn refresh_later(app: &Rc<App>, recent: &Rc<Recent>) {
    let timer = {
        let state = recent.state.borrow();
        if !state.shown {
            return;
        }
        state.timer.clone()
    };
    store::refresh_later(app, recent, items, (&timer, REFRESH_DELAY), refresh);
}

fn latest(recent: &Recent) -> RefMut<'_, Load<Vec<LatestChapterDto>>> {
    RefMut::map(recent.state.borrow_mut(), |state| &mut state.latest)
}

/// The cards the row of new chapters asks for.
fn wanted(app: &App) -> u32 {
    app.window()
        .global::<BrowseData>()
        .get_updated_wanted()
        .max(1)
        .unsigned_abs()
}

/// Asks for the series that got a chapter last.
fn refresh_latest(app: &Rc<App>, recent: &Rc<Recent>) {
    if !app.store().can(Permission::ReadChapters) {
        *latest(recent) = Load::default();
        render(app, recent);
        return;
    }
    let asked = recent.state.borrow().asked.clone();
    asked.set(asked.get().max(wanted(app)));
    let maximum = asked_maximum(app, recent);
    store::load_own(
        app,
        recent,
        latest,
        Load::refresh,
        move |api| {
            // Read on each fetch: the row may have been scrolled during the one before.
            let (count, maximum) = (asked.get(), maximum.get());
            async move { api.latest_chapters(count, maximum).await }
        },
        render,
    );
}

fn refresh_latest_later(app: &Rc<App>, recent: &Rc<Recent>) {
    let timer = {
        let state = recent.state.borrow();
        if !state.shown {
            return;
        }
        state.latest_timer.clone()
    };
    store::refresh_later(app, recent, latest, (&timer, REFRESH_DELAY), refresh_latest);
}

/// The series added last, newest first.
fn newest(mut series: Vec<Rc<SerieDto>>, count: usize) -> Vec<Rc<SerieDto>> {
    series.sort_by_key(|serie| Reverse((serie.creation, serie.id)));
    series.truncate(count);
    series
}

/// How many chapters of a serie are not finished; all of them for a serie not started.
fn unread_badge(progress: Option<&SerieProgressDto>, chapter_count: i32) -> usize {
    match progress {
        Some(progress) => from_ui(to_ui(progress.chapters.saturating_sub(progress.finished))),
        None => from_ui(chapter_count),
    }
}

fn render(app: &Rc<App>, recent: &Rc<Recent>) {
    if !recent.state.borrow().shown {
        return;
    }
    let store = app.store();
    let mut series = store.series().unwrap_or_default();
    // An older server does not filter the rows: they are here too.
    let limit = HomeLimit::of(app);
    series.retain(|serie| limit.shows(serie));
    let featured = newest(series, FEATURED_COUNT);
    let updated: Vec<(Rc<SerieDto>, u32)> = recent
        .state
        .borrow()
        .latest
        .value()
        .into_iter()
        .flatten()
        .filter_map(|latest| Some((store.serie(latest.serie_id)?, latest.number)))
        .filter(|(serie, _)| limit.shows(serie))
        .collect();
    store.ensure_progress(app);
    let updated_unread: Vec<usize> = updated.iter().map(|(serie, _)| unread_of(app, serie)).collect();

    let width = poster_width(app);
    let mut state = recent.state.borrow_mut();
    // The previews were made wider or narrower.
    if state.poster_width != width {
        state
            .pictures
            .retain(|picture, _| !matches!(picture, Picture::Poster(_)));
        state.poster_width = width;
    }
    let continuing: Vec<(Rc<SerieDto>, &ContinueReadingDto)> = state
        .items
        .value()
        .into_iter()
        .flatten()
        .filter_map(|item| Some((store.serie(item.chapter.serie_id)?, item)))
        .filter(|(serie, _)| limit.shows(serie))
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

    let banners = app.store().feature(FeatureType::Banners);
    let loads: Vec<_> = wanted
        .into_iter()
        .map(Picture::Poster)
        .chain(
            featured
                .iter()
                .filter(|_| banners)
                .map(|serie| Picture::Banner(serie.id)),
        )
        .collect();
    drop(state);
    // Posters at the size of the featured one; a banner as wide as the window, already in physical pixels.
    let window = app.window();
    let window = window.window();
    let width = (poster_width(app) * window.scale_factor()).round() as u32;
    let banner = Decode::Width(window.size().width);
    let loads = loads.into_iter().map(|picture| match picture {
        Picture::Banner(_) => (picture, banner),
        _ => (picture, Decode::Cover(width, width * 3 / 2)),
    });
    artwork::want(app, recent, loads);
}

impl Pictured for Recent {
    type Kept = slint::Image;

    fn slots(&self) -> RefMut<'_, Slots<slint::Image>> {
        RefMut::map(self.state.borrow_mut(), |state| &mut state.pictures)
    }

    fn keep(&self, image: slint::Image) -> slint::Image {
        image
    }

    fn show(app: &Rc<App>, page: &Rc<Self>, _: Picture) {
        render(app, page);
    }
}

fn poster_of(state: &RecentState, id: i64) -> slint::Image {
    state.pictures.get(Picture::Poster(id)).cloned().unwrap_or_default()
}

/// The badge of a serie's poster: nothing until the progress is loaded; `Progress` renders again.
fn unread_of(app: &App, serie: &SerieDto) -> usize {
    let store = app.store();
    if !store.allows_action(Action::ReadProgress) {
        return 0;
    }
    store
        .progress()
        .map_or(0, |progress| unread_badge(progress.get(&serie.id), serie.chapter_count))
}

/// The cards of the newest series, each person credited once.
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
            let mut seen = HashSet::new();
            let credited: Vec<PersonChip> = serie
                .persons
                .iter()
                .filter(|credit| seen.insert(credit.person_id))
                .filter_map(|credit| {
                    Some(PersonChip {
                        id: to_ui(credit.person_id),
                        name: persons.get(&credit.person_id)?.as_str().into(),
                        role: Default::default(),
                    })
                })
                .collect();
            FeaturedCard {
                id: to_ui(serie.id),
                title: serie.title.as_str().into(),
                description: serie.description.as_str().into(),
                tags: ModelRc::new(VecModel::from(tag_chips(app, serie))),
                persons: ModelRc::new(VecModel::from(credited)),
                poster: poster_of(state, serie.id),
                banner: state
                    .pictures
                    .get(Picture::Banner(serie.id))
                    .cloned()
                    .unwrap_or_default(),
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
            number: chapter_to_ui(item.chapter.number),
            chapter_title: item.chapter.title.as_deref().unwrap_or_default().into(),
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

/// Told of every change by the page: the series and what their cards show, and what changes the series in progress.
/// The page loads the tab again itself ([`load`]).
pub fn changed(app: &Rc<App>, recent: &Rc<Recent>, change: &Change) {
    artwork::changed(app, recent, change);
    match change {
        Change::SeriesLoaded | Change::Serie(_) | Change::SerieRemoved(_) | Change::Catalog(_) => render(app, recent),
        Change::Read(_) | Change::Reads => {
            refresh_later(app, recent);
            render(app, recent);
        }
        Change::Progress => render(app, recent),
        // The server filters the rows by the ratings too.
        Change::HomeLimit | Change::AgeRatings
            if *change == Change::HomeLimit || home_rating::maximum(app).is_some() =>
        {
            refresh_later(app, recent);
            refresh_latest_later(app, recent);
            render(app, recent);
        }
        // A new chapter, or a new page count, can finish a serie or open it again, and reorders the new chapters.
        Change::Chapters(_) | Change::UnknownChapterRemoved => {
            refresh_later(app, recent);
            refresh_latest_later(app, recent);
            render(app, recent);
        }
        // Off, the featured series show their poster.
        Change::Features => {
            if !app.store().feature(FeatureType::Banners) {
                recent
                    .state
                    .borrow_mut()
                    .pictures
                    .retain(|picture, _| !matches!(picture, Picture::Banner(_)));
            }
            render(app, recent);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::read::SerieProgressDto;

    use super::unread_badge;

    #[test]
    fn a_badge_counts_the_chapters_not_finished() {
        let progress = |finished| SerieProgressDto {
            serie_id: 1,
            chapters: 5,
            finished,
        };
        assert_eq!(unread_badge(None, 4), 4);
        assert_eq!(unread_badge(Some(&progress(3)), 5), 2);
        assert_eq!(unread_badge(Some(&progress(5)), 5), 0);
    }
}
