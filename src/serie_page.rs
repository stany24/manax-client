//! The page of one serie: its details, then the tabs (chapters under their volume headers,
//! persons, related and similar series). Everything is rows of one virtualized list, built from the store and patched
//! in place when it changes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ReadCreateDto, ReadDto};
use manax_library::dto::serie::SerieDto;
use manax_library::dto::volume::VolumeDto;
use slint::{Color, ComponentHandle, ModelRc, Timer, VecModel};

use crate::app::{App, bind};
use crate::browse::full_name;
use crate::images::{Pixels, decode_to_cover, decode_to_width};
use crate::models::patch;
use crate::navigation::Page;
use crate::reader::ReaderPage;
use crate::runtime::{background, compute, poster_permits};
use crate::store::{Change, Domain, Store};
use crate::ui_int::to_ui;
use crate::{
    AppWindow, LinkedCard, OtherTitle, PersonChip, SerieData, SeriePageRow, SerieRowKind, TagChip, categories, collate,
    ranks, replace, report, serie_edit,
};

/// The sizes of the images, in logical pixels.
const POSTER: (f32, f32) = (170.0, 255.0);
const LINKED_POSTER: (f32, f32) = (160.0, 240.0);

/// Long enough for a frame to be laid out.
const LAYOUT_DELAY: Duration = Duration::from_millis(50);

const CHAPTERS: i32 = 0;
const PERSONS: i32 = 1;
const RELATIONS: i32 = 2;
const SIMILAR: i32 = 3;

pub struct SeriePage {
    serie_id: i64,
    state: RefCell<SerieState>,
}

#[derive(Default)]
struct SerieState {
    shown: bool,
    tab: i32,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    /// Kept for the reader when the serie is not in the store.
    title: String,
    /// The key of the error when the chapters could not be loaded.
    error: Option<String>,
    /// The rank the user gave the serie, once known.
    my_rank: Option<i64>,
    rows: Rc<VecModel<SeriePageRow>>,
    other_titles: Rc<VecModel<OtherTitle>>,
    tags: Rc<VecModel<TagChip>>,
    persons: Rc<VecModel<PersonChip>>,
    relations: Rc<VecModel<LinkedCard>>,
    similar: Rc<VecModel<LinkedCard>>,
    /// `None` while loading and when there is none.
    banner: Option<Option<slint::Image>>,
    /// By serie, this one included; `None` while loading and when there is none.
    posters: HashMap<i64, Option<slint::Image>>,
}

impl SeriePage {
    pub fn serie_id(&self) -> i64 {
        self.serie_id
    }

    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>, serie_id: i64, title: String) -> Rc<Self> {
        let page = Rc::new(Self {
            serie_id,
            state: RefCell::new(SerieState {
                title,
                ..SerieState::default()
            }),
        });
        app.store().subscribe(&page, changed);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.on_open_serie(bind!(app, |app, id| {
        // From the grids, the recent tab and the linked series of a serie.
        let id = i64::from(id);
        let Some(title) = app.store().serie(id).map(|serie| serie.title.clone()) else {
            return;
        };
        app.open_page(Page::Serie(SeriePage::new(&app, id, title)));
    }));

    let data = window.global::<SerieData>();
    attach_page(app, &data);
    attach_chapters(app, &data);
}

/// The tabs and the buttons of the serie.
fn attach_page(app: &Rc<App>, data: &SerieData) {
    data.on_select_tab(bind!(app, |app, tab| {
        let Some(page) = app.current_serie() else { return };
        page.state.borrow_mut().tab = tab;
        render(&app, &page);
    }));

    data.on_edit(bind!(app, |app| {
        let Some(page) = app.current_serie() else { return };
        serie_edit::open(&app, page.serie_id);
    }));

    data.on_choose_rank(bind!(app, |app| {
        if let Some(page) = app.current_serie() {
            let current = page.state.borrow().my_rank;
            ranks::choose(&app, page.serie_id, current);
        }
    }));

    data.on_edit_categories(bind!(app, |app| {
        if let Some(page) = app.current_serie() {
            categories::edit_serie(&app, page.serie_id);
        }
    }));

    data.on_report_serie(bind!(app, |app| {
        if let Some(page) = app.current_serie() {
            report::serie(&app, page.serie_id);
        }
    }));
}

/// The chapters: opening, replacing, reporting and the read marks.
fn attach_chapters(app: &Rc<App>, data: &SerieData) {
    data.on_open_chapter(bind!(app, |app, id| {
        let Some(page) = app.current_serie() else { return };
        let Some(chapters) = app.store().chapters(page.serie_id) else {
            return;
        };
        if let Some(index) = chapters.iter().position(|chapter| chapter.id == i64::from(id)) {
            let title = page.state.borrow().title.clone();
            app.open_page(Page::Reader(ReaderPage::new(&app, title, chapters, index)));
        }
    }));

    data.on_replace(bind!(app, |app, id| {
        let Some(page) = app.current_serie() else { return };
        let chapters = app.store().chapters(page.serie_id).unwrap_or_default();
        if let Some(chapter) = chapters.iter().find(|chapter| chapter.id == i64::from(id)) {
            replace::open(&app, chapter);
        }
    }));

    data.on_report_chapter(bind!(app, |app, id| {
        report::chapter(&app, i64::from(id));
    }));

    data.on_mark_read(bind!(app, |app, id| {
        let Some(page) = app.current_serie() else { return };
        let chapters = app.store().chapters(page.serie_id).unwrap_or_default();
        let Some(chapter) = chapters.iter().find(|chapter| chapter.id == i64::from(id)) else {
            return;
        };
        let read = ReadCreateDto {
            chapter_id: chapter.id,
            page: last_page(chapter),
            date: None,
        };
        tracing::info!(chapter = read.chapter_id, "mark as read");
        send(&app, |api| async move { api.mark_as_read(&read).await });
    }));

    data.on_mark_unread(bind!(app, |app, id| {
        tracing::info!(chapter = id, "mark as unread");
        send(&app, |api| async move { api.mark_as_unread(i64::from(id)).await });
    }));

    data.on_mark_previous_read(bind!(app, |app, id| {
        tracing::info!(chapter = id, "mark previous as read");
        send(
            &app,
            |api| async move { api.mark_previous_as_read(i64::from(id)).await },
        );
    }));
}

/// Changes read marks; the rows follow the events the server sends back.
fn send<F>(app: &Rc<App>, change: impl FnOnce(Arc<ManaxApi>) -> F)
where
    F: Future<Output = Result<(), ApiError>> + Send + 'static,
{
    let Some(api) = app.api() else { return };
    let change = change(api);
    let app = app.clone();
    App::spawn(async move {
        if let Err(error) = background(change).await {
            app.failed(&error);
        }
    });
}

/// Binds the page to the serie view, loads what is missing and puts the scroll position back.
pub fn opened(app: &Rc<App>, page: &Rc<SeriePage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        let window = app.window();
        let data = window.global::<SerieData>();
        data.set_rows(ModelRc::from(state.rows.clone()));
        data.set_other_titles(ModelRc::from(state.other_titles.clone()));
        data.set_tags(ModelRc::from(state.tags.clone()));
        data.set_persons(ModelRc::from(state.persons.clone()));
        data.set_relations(ModelRc::from(state.relations.clone()));
        data.set_similar(ModelRc::from(state.similar.clone()));
        state.scroll
    };
    load(app, page);
    render(app, page);
    app.window().global::<SerieData>().set_content_y(scroll);
    if scroll < 0.0 {
        restore_scroll_later(app, page, scroll);
    }
}

/// A list given new rows only estimates their heights, and clamps the position by that estimate: it is set again once
/// the rows are laid out.
fn restore_scroll_later(app: &Rc<App>, page: &Rc<SeriePage>, scroll: f32) {
    let app = Rc::downgrade(app);
    let page = Rc::downgrade(page);
    Timer::single_shot(LAYOUT_DELAY, move || {
        let (Some(app), Some(page)) = (app.upgrade(), page.upgrade()) else {
            return;
        };
        if app.current_serie().is_some_and(|current| Rc::ptr_eq(&current, &page)) {
            app.window().global::<SerieData>().set_content_y(scroll);
        }
    });
}

pub fn closed(app: &Rc<App>, page: &Rc<SeriePage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<SerieData>().get_content_y();
    // Released; the response cache gives them back. Loads in flight are dropped with their entry.
    state.banner = None;
    state.posters.clear();
}

/// Asks the store for what the page shows; it does nothing for what it already has.
fn load(app: &Rc<App>, page: &Rc<SeriePage>) {
    page.state.borrow_mut().error = None;
    let store = app.store();
    store.ensure_series(app);
    store.ensure_catalogs(app);
    store.ensure_features(app);
    store.ensure_chapters(app, page.serie_id);
    store.ensure_reads(app, page.serie_id);
    store.ensure_volumes(app, page.serie_id);
    if ranks_allowed(app) {
        store.ensure_ranks(app);
        load_my_rank(app, page);
    }
}

/// Whether ranks are offered: the feature is on and the user may read them.
fn ranks_allowed(app: &App) -> bool {
    app.store().feature(FeatureType::Ranks) && app.store().can(Permission::ReadRanks)
}

/// Asks which rank the user gave the serie.
fn load_my_rank(app: &Rc<App>, page: &Rc<SeriePage>) {
    let Some(api) = app.api() else { return };
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        match background(async move { api.my_ranks().await }).await {
            Ok(ranked) => {
                page.state.borrow_mut().my_rank = ranked
                    .iter()
                    .find(|rank| rank.serie_id == page.serie_id)
                    .map(|rank| rank.rank_id);
                render(&app, &page);
            }
            // Without it the serie shows no rank.
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}

fn row(kind: SerieRowKind, id: i64) -> SeriePageRow {
    SeriePageRow {
        kind,
        id: to_ui(id),
        ..SeriePageRow::default()
    }
}

fn last_page(chapter: &ChapterDto) -> u32 {
    chapter.number_of_pages.saturating_sub(1)
}

/// The chapters by number, a header starting each run of chapters of one volume, or of none, when the serie has
/// volumes. `volumes` are by first chapter and do not overlap.
fn chapter_rows(
    chapters: &[ChapterDto],
    volumes: &[VolumeDto],
    read: impl Fn(i64) -> Option<ReadDto>,
) -> Vec<SeriePageRow> {
    let mut rows = Vec::with_capacity(chapters.len() + volumes.len());
    let mut previous = None;
    // The header of the chapters being added.
    let mut header: Option<usize> = None;
    for (index, chapter) in chapters.iter().enumerate() {
        if !volumes.is_empty() {
            let before = volumes.partition_point(|volume| volume.start_index <= chapter.number);
            let volume = volumes[..before]
                .last()
                .filter(|volume| chapter.number <= volume.end_index);
            let id = volume.map(|volume| volume.id);
            if index == 0 || id != previous {
                rows.push(match volume {
                    Some(volume) => SeriePageRow {
                        title: volume.title.trim().into(),
                        first: to_ui(volume.start_index),
                        last: to_ui(volume.end_index),
                        ..row(SerieRowKind::Volume, volume.id)
                    },
                    None => row(SerieRowKind::NoVolume, chapter.id),
                });
                header = Some(rows.len() - 1);
            }
            previous = id;
        }
        let read = read(chapter.id);
        let finished = read.as_ref().is_some_and(|read| read.page >= last_page(chapter));
        if let Some(header) = header {
            rows[header].count += 1;
            rows[header].finished += i32::from(finished);
        }
        rows.push(SeriePageRow {
            number: to_ui(chapter.number),
            title: chapter.title.as_deref().unwrap_or_default().into(),
            pages: to_ui(chapter.number_of_pages),
            read: match &read {
                None => 0,
                Some(_) if !finished => 1,
                Some(_) => 2,
            },
            page: read.map_or(0, |read| to_ui(read.page).saturating_add(1)),
            date: chapter.creation.format("%Y-%m-%d").to_string().into(),
            ..row(SerieRowKind::Chapter, chapter.id)
        });
    }
    rows
}

/// The chapter to go on with, and whether the user started reading the serie: the one read last when it is not
/// finished, else the first unfinished one after it, or before it. None when all are read. `chapters` are by number.
fn next_chapter(chapters: &[ChapterDto], read: impl Fn(i64) -> Option<ReadDto>) -> Option<(&ChapterDto, bool)> {
    let unfinished = |chapter: &&ChapterDto| read(chapter.id).is_none_or(|read| read.page < last_page(chapter));
    let latest = chapters
        .iter()
        .enumerate()
        .filter_map(|(index, chapter)| Some((read(chapter.id)?.date, index)))
        .max();
    let Some((_, latest)) = latest else {
        return chapters.first().map(|chapter| (chapter, false));
    };
    let (before, from) = chapters.split_at(latest);
    from.iter()
        .chain(before)
        .find(unfinished)
        .map(|chapter| (chapter, true))
}

/// A serie linked to this one, with the relation it has (-1 for a similar one).
type Linked = Vec<(Rc<SerieDto>, i32)>;

/// The related series and the similar ones, with the `RelatedSeries` feature.
fn linked_series(store: &Store, serie: Option<&SerieDto>) -> (Linked, Linked) {
    match serie {
        Some(serie) if store.feature(FeatureType::RelatedSeries) => (
            serie
                .relations
                .iter()
                .filter_map(|relation| Some((store.serie(relation.related_serie_id)?, relation.relation_type as i32)))
                .collect(),
            serie
                .similar_serie_ids
                .iter()
                .filter_map(|id| Some((store.serie(*id)?, -1)))
                .collect(),
        ),
        _ => (Vec::new(), Vec::new()),
    }
}

fn linked_cards(state: &SerieState, linked: &[(Rc<SerieDto>, i32)]) -> Vec<LinkedCard> {
    linked
        .iter()
        .map(|(serie, relation)| LinkedCard {
            id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            poster: state.posters.get(&serie.id).cloned().flatten().unwrap_or_default(),
            relation: *relation,
        })
        .collect()
}

/// Brings the view in step with the store.
fn render(app: &Rc<App>, page: &Rc<SeriePage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<SerieData>();
    let serie = store.serie(page.serie_id);
    let removed = serie.is_none() && store.series().is_some();
    let persons = serie
        .as_deref()
        .map(|serie| person_chips(app, serie))
        .unwrap_or_default();
    let (relations, similar) = linked_series(store, serie.as_deref());
    let chapters = store.chapters(page.serie_id);

    let mut state = page.state.borrow_mut();
    // A tab emptied is hidden: back to the chapters.
    let empty = match state.tab {
        PERSONS => persons.is_empty(),
        RELATIONS => relations.is_empty(),
        SIMILAR => similar.is_empty(),
        _ => false,
    };
    if empty {
        state.tab = CHAPTERS;
    }

    let missing: Vec<i64> = serie
        .iter()
        .map(|serie| serie.id)
        .chain(relations.iter().chain(&similar).map(|(serie, _)| serie.id))
        .filter(|id| !state.posters.contains_key(id))
        .collect();
    for &id in &missing {
        state.posters.entry(id).or_insert(None);
    }
    let banner_missing = serie.is_some() && state.banner.is_none() && store.feature(FeatureType::Banners);
    if banner_missing {
        state.banner = Some(None);
    }

    if let Some(serie) = &serie {
        state.title = serie.title.clone();
    }
    let poster = |id: i64| state.posters.get(&id).cloned().flatten().unwrap_or_default();
    patch(&state.relations, linked_cards(&state, &relations), |card| card.id);
    patch(&state.similar, linked_cards(&state, &similar), |card| card.id);
    patch(&state.persons, persons, |chip| (chip.name.clone(), chip.role.clone()));

    data.set_known(serie.is_some());
    data.set_can_edit(serie.is_some() && store.can(Permission::WriteSeries));
    if let Some(serie) = &serie {
        set_details(app, &data, &state, serie, poster(serie.id));
    }
    data.set_banner(state.banner.clone().flatten().unwrap_or_default());
    set_permissions(app, &data);
    data.set_rank(
        state
            .my_rank
            .and_then(|id| store.ranks()?.into_iter().find(|rank| rank.id == id))
            .map_or_else(Default::default, |rank| rank.name.as_str().into()),
    );
    data.set_tab(state.tab);
    data.set_volume_count(store.volumes(page.serie_id).map_or(0, |volumes| to_ui(volumes.len())));
    set_continue(store, &data, page.serie_id, chapters.as_deref());

    let rows = page_rows(store, page.serie_id, &state, removed, chapters.as_deref());
    patch(&state.rows, rows, |row| (row.kind, row.id));
    drop(state);

    for id in missing {
        let (width, height) = if id == page.serie_id { POSTER } else { LINKED_POSTER };
        load_image(app, page, Picture::Poster(id), width, height);
    }
    if banner_missing {
        load_image(app, page, Picture::Banner, window.window().size().width as f32, 0.0);
    }
}

/// The texts, the status, the other titles and the tags of the serie.
fn set_details(app: &Rc<App>, data: &SerieData, state: &SerieState, serie: &SerieDto, poster: slint::Image) {
    data.set_title(serie.title.as_str().into());
    data.set_description(serie.description.as_str().into());
    data.set_status(serie.status as i32);
    data.set_poster(poster);
    patch(
        &state.other_titles,
        serie
            .alternative_titles
            .iter()
            .map(|title| OtherTitle {
                name: title.name.as_str().into(),
                language: title.language.as_str().into(),
            })
            .collect(),
        |title| (title.name.clone(), title.language.clone()),
    );
    patch(&state.tags, tag_chips(app, serie), |tag| tag.name.clone());
}

/// What the user may do on the page, except editing it.
fn set_permissions(app: &Rc<App>, data: &SerieData) {
    let store = app.store();
    let can_read = store.can(Permission::ReadChapterRead);
    data.set_can_read_reads(can_read);
    data.set_can_write_reads(can_read && store.can(Permission::WriteChapterRead));
    // The file is downloaded first, which needs the second.
    data.set_can_report(report::allowed(app));
    data.set_can_rank(ranks_allowed(app) && store.can(Permission::SetMyRank));
    data.set_can_categories(
        store.feature(FeatureType::UserCategories)
            && store.can(Permission::ReadMyCategories)
            && store.can(Permission::WriteMyCategories),
    );
    data.set_can_replace(store.can(Permission::UploadChapter) && store.can(Permission::ReadChapters));
}

/// The "Continue" button and the chapter count.
fn set_continue(store: &Store, data: &SerieData, serie_id: i64, chapters: Option<&[ChapterDto]>) {
    // Not offered before the reads are known: it would jump from the first chapter to another.
    let next = chapters
        .filter(|_| store.reads_settled(serie_id))
        .and_then(|chapters| next_chapter(chapters, |id| store.read(id)));
    data.set_continue_chapter(next.map_or(0, |(chapter, _)| to_ui(chapter.id)));
    data.set_continue_number(next.map_or(0, |(chapter, _)| to_ui(chapter.number)));
    data.set_continue_started(next.is_some_and(|(_, started)| started));
    data.set_chapter_count(chapters.map_or(0, |chapters| to_ui(chapters.len())));
}

/// The rows of the list: the hero and the tabs, then what the tab shows.
fn page_rows(
    store: &Store,
    serie_id: i64,
    state: &SerieState,
    removed: bool,
    chapters: Option<&[ChapterDto]>,
) -> Vec<SeriePageRow> {
    let status = |key: &str| SeriePageRow {
        title: key.into(),
        ..row(SerieRowKind::Status, 0)
    };
    if removed {
        return vec![status("SerieDoesNotExist")];
    }
    let mut rows = vec![row(SerieRowKind::Hero, 0), row(SerieRowKind::Tabs, 0)];
    match state.tab {
        PERSONS => rows.push(row(SerieRowKind::Persons, 0)),
        RELATIONS => rows.push(row(SerieRowKind::Relations, 0)),
        SIMILAR => rows.push(row(SerieRowKind::Similar, 0)),
        _ => match chapters {
            Some([]) => rows.push(status("NoChapters")),
            Some(chapters) => {
                let volumes = store.volumes(serie_id).unwrap_or_default();
                rows.extend(chapter_rows(chapters, &volumes, |id| store.read(id)));
            }
            None => rows.push(status(state.error.as_deref().unwrap_or("Loading"))),
        },
    }
    rows
}

fn person_chips(app: &Rc<App>, serie: &SerieDto) -> Vec<PersonChip> {
    let store = app.store();
    let persons: HashMap<i64, String> = store
        .persons()
        .unwrap_or_default()
        .iter()
        .map(|person| (person.id, full_name(person)))
        .collect();
    let roles: HashMap<i64, String> = store
        .person_roles()
        .unwrap_or_default()
        .iter()
        .map(|role| (role.id, role.name.clone()))
        .collect();
    serie
        .persons
        .iter()
        .filter_map(|credit| {
            Some(PersonChip {
                id: to_ui(credit.person_id),
                name: persons.get(&credit.person_id)?.as_str().into(),
                role: roles.get(&credit.person_role_id)?.as_str().into(),
            })
        })
        .collect()
}

pub fn tag_chips(app: &Rc<App>, serie: &SerieDto) -> Vec<TagChip> {
    let mut tags = app.store().tags().unwrap_or_default();
    tags.retain(|tag| serie.tag_ids.contains(&tag.id));
    tags.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    tags.iter()
        .map(|tag| TagChip {
            name: tag.name.as_str().into(),
            color: Color::from_argb_encoded(tag.color_argb.cast_unsigned()),
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Picture {
    Poster(i64),
    Banner,
}

/// Fetches a poster, covering `width`×`height` logical pixels, or the banner, `width` pixels wide.
fn load_image(app: &Rc<App>, page: &Rc<SeriePage>, picture: Picture, width: f32, height: f32) {
    let Some(api) = app.api() else { return };
    let scale = app.window().window().scale_factor();
    let serie_id = page.serie_id;
    let app = app.clone();
    let page: Weak<SeriePage> = Rc::downgrade(page);
    App::spawn(async move {
        let result: Result<Option<Pixels>, ApiError> = background(async move {
            let _permit = poster_permits().acquire_owned().await;
            let (bytes, id) = match picture {
                Picture::Poster(id) => (api.serie_poster(id).await?, id),
                Picture::Banner => (api.serie_banner(serie_id).await?, serie_id),
            };
            let Some(bytes) = bytes else { return Ok(None) };
            let decoded = compute(move || match picture {
                Picture::Poster(_) => decode_to_cover(&bytes, (width * scale) as u32, (height * scale) as u32),
                // Already in physical pixels.
                Picture::Banner => decode_to_width(&bytes, width as u32),
            })
            .await;
            Ok(decoded
                .inspect_err(|error| tracing::warn!(serie = id, error = error.0, "unreadable image"))
                .ok())
        })
        .await;
        match result {
            Ok(Some(pixels)) => {
                let Some(page) = page.upgrade() else { return };
                {
                    let mut state = page.state.borrow_mut();
                    let slot = match picture {
                        Picture::Poster(id) => state.posters.get_mut(&id),
                        Picture::Banner => state.banner.as_mut(),
                    };
                    // Closed or changed meanwhile.
                    let Some(slot) = slot else { return };
                    *slot = Some(pixels.into_image());
                }
                render(&app, &page);
            }
            Ok(None) => {}
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}

/// Follows the store.
fn changed(app: &Rc<App>, page: &Rc<SeriePage>, change: &Change) {
    if !page.state.borrow().shown {
        return;
    }
    match change {
        Change::Resync => {
            {
                let mut state = page.state.borrow_mut();
                state.banner = None;
                state.posters.clear();
            }
            load(app, page);
        }
        // Reads, volumes and features need a permission to be loaded.
        Change::Permissions | Change::Features => {
            if !app.store().feature(FeatureType::Banners) {
                page.state.borrow_mut().banner = None;
            }
            load(app, page);
        }
        // A deleted rank may have moved the serie to another.
        Change::Catalog(Domain::Ranks) => load_my_rank(app, page),
        Change::Poster(id) => {
            if page.state.borrow_mut().posters.remove(id).is_none() {
                return;
            }
        }
        Change::Banner(id) if *id == page.serie_id => page.state.borrow_mut().banner = None,
        Change::ChaptersFailed(id, key) if *id == page.serie_id => page.state.borrow_mut().error = Some(key.clone()),
        Change::Chapters(id) | Change::ReadsLoaded(id) | Change::ReadsFailed(id, _) | Change::Volumes(id)
            if *id != page.serie_id =>
        {
            return;
        }
        // A chapter added to a serie not loaded yet.
        Change::Chapters(_) => app.store().ensure_chapters(app, page.serie_id),
        _ => {}
    }
    render(app, page);
}

#[cfg(test)]
mod tests {
    use manax_library::dto::chapter::ChapterDto;
    use manax_library::dto::read::ReadDto;
    use manax_library::dto::volume::VolumeDto;

    use super::{chapter_rows, next_chapter};
    use crate::SerieRowKind::{Chapter, NoVolume, Volume};

    fn chapter(number: u32) -> ChapterDto {
        serde_json::from_value(serde_json::json!({
            "id": number + 100, "serieId": 1, "number": number, "title": null, "numberOfPages": 10,
            "creation": "2026-12-09T10:20:30Z", "lastModification": "2026-12-09T10:20:30Z"
        }))
        .unwrap()
    }

    fn volume(id: i64, start_index: u32, end_index: u32) -> VolumeDto {
        VolumeDto {
            id,
            serie_id: 1,
            start_index,
            end_index,
            title: String::new(),
        }
    }

    #[test]
    fn a_header_starts_each_run_of_a_volume_or_of_none() {
        let chapters: Vec<ChapterDto> = (1..=6).map(chapter).collect();
        let rows = chapter_rows(&chapters, &[volume(1, 2, 3), volume(2, 5, 5)], |_| None);
        let rows: Vec<_> = rows.iter().map(|row| (row.kind, row.id)).collect();
        assert_eq!(
            rows,
            [
                (NoVolume, 101),
                (Chapter, 101),
                (Volume, 1),
                (Chapter, 102),
                (Chapter, 103),
                (NoVolume, 104),
                (Chapter, 104),
                (Volume, 2),
                (Chapter, 105),
                (NoVolume, 106),
                (Chapter, 106),
            ]
        );
    }

    #[test]
    fn a_header_counts_its_chapters_and_the_finished_ones() {
        let chapters: Vec<ChapterDto> = (1..=4).map(chapter).collect();
        let read = |chapter_id: i64| {
            let page = match chapter_id {
                101 => 9,
                102 => 3,
                103 => 9,
                _ => return None,
            };
            Some(ReadDto {
                chapter_id,
                page,
                date: Default::default(),
                user_id: 1,
            })
        };
        let rows = chapter_rows(&chapters, &[volume(1, 1, 3)], read);
        let headers: Vec<_> = rows
            .iter()
            .filter(|row| row.kind != Chapter)
            .map(|row| (row.kind, row.count, row.finished))
            .collect();
        assert_eq!(headers, [(Volume, 3, 2), (NoVolume, 1, 0)]);
    }

    #[test]
    fn a_serie_without_volumes_has_no_header() {
        let rows = chapter_rows(&[chapter(1), chapter(2)], &[], |_| None);
        assert!(rows.iter().all(|row| row.kind == Chapter));
    }

    #[test]
    fn a_chapter_is_finished_on_its_last_page() {
        let read = |chapter_id: i64| {
            let page = match chapter_id {
                101 => 3,
                102 => 9,
                _ => return None,
            };
            Some(ReadDto {
                chapter_id,
                page,
                date: Default::default(),
                user_id: 1,
            })
        };
        let rows = chapter_rows(&[chapter(1), chapter(2), chapter(3)], &[], read);
        let states: Vec<_> = rows.iter().map(|row| (row.read, row.page)).collect();
        assert_eq!(states, [(1, 4), (2, 10), (0, 0)]);
    }

    #[test]
    fn reading_goes_on_from_the_chapter_read_last() {
        let chapters: Vec<ChapterDto> = (1..=4).map(chapter).collect();
        // Chapters 101 to 104 of ten pages; `reads` are (chapter, page, day).
        let next = |reads: &[(i64, u32, u32)]| {
            let read = |id: i64| {
                let &(chapter_id, page, day) = reads.iter().find(|read| read.0 == id)?;
                Some(ReadDto {
                    chapter_id,
                    page,
                    date: format!("2026-12-{day:02}T00:00:00Z").parse().unwrap(),
                    user_id: 1,
                })
            };
            next_chapter(&chapters, read).map(|(chapter, started)| (chapter.number, started))
        };
        assert_eq!(next(&[]), Some((1, false)));
        assert_eq!(next(&[(102, 3, 1)]), Some((2, true)));
        assert_eq!(next(&[(101, 3, 1), (102, 9, 2)]), Some((3, true)));
        assert_eq!(next(&[(104, 9, 2)]), Some((1, true)));
        assert_eq!(next(&[(101, 9, 1), (102, 9, 1), (103, 9, 1), (104, 9, 1)]), None);
    }
}
