//! The page of one serie: its details, then the tabs (chapters under their volume headers,
//! persons, related and similar series). Everything is rows of one virtualized list, built from the store and patched
//! in place when it changes.

use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::action::Action;
use manax_library::dto::chapter::{ChapterDto, ChapterPlace};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ChapterProgress, ReadCreateDto, ReadDto, is_finished, last_page, reading_position};
use manax_library::dto::serie::SerieDto;
use manax_library::dto::volume::{VolumeDto, volume_range};
use slint::{Color, ComponentHandle, ModelRc, Timer, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Picture, Pictured, Slots};
use crate::browse::full_name;
use crate::models::patch;
use crate::navigation::Page;
use crate::popup::{self, Form, Popup};
use crate::reader::ReaderPage;
use crate::store::{Change, Stage, Store};
use crate::ui_int::{chapter_to_ui, to_ui};
use crate::view::{self, View};
use crate::{
    AppWindow, ChapterOrder, LinkedCard, OtherTitle, PersonChip, PopupData, PopupKind, SerieData, SeriePageRow,
    SerieRowKind, TagChip, categories, collate, ranks, replace, report, serie_edit, special,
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
    rows: Rc<VecModel<SeriePageRow>>,
    other_titles: Rc<VecModel<OtherTitle>>,
    tags: Rc<VecModel<TagChip>>,
    persons: Rc<VecModel<PersonChip>>,
    relations: Rc<VecModel<LinkedCard>>,
    similar: Rc<VecModel<LinkedCard>>,
    /// The banner, and the posters of this serie and of the linked ones.
    pictures: Slots<slint::Image>,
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
        view::subscribe(app, &page);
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

    let order = window.global::<ChapterOrder>();
    order.set_newest_first(app.local.appearance.read(|appearance| appearance.chapters_newest_first));
    order.on_chosen(bind!(app, |app, newest_first| {
        app.window().global::<ChapterOrder>().set_newest_first(newest_first);
        app.local
            .appearance
            .change(|appearance| appearance.chapters_newest_first = newest_first);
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
            ranks::choose(&app, page.serie_id);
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

/// The chapter a popup asks about before it is deleted.
struct ChapterDeletion {
    /// -1 for a special one.
    number: i32,
    title: String,
}

impl Form for ChapterDeletion {
    type Value = ();

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_chapter_number(self.number);
        data.set_name(self.title.as_str().into());
    }

    fn read(&self, _: &Rc<App>) -> Option<()> {
        Some(())
    }
}

/// Asks, then deletes the chapter; the server's event takes it off the page.
fn delete_chapter(app: &Rc<App>, chapter: &ChapterDto) {
    let id = chapter.id;
    let form = ChapterDeletion {
        number: chapter_to_ui(chapter.number),
        title: chapter.title.clone().unwrap_or_default(),
    };
    let popup = Popup::new(PopupKind::DeleteChapter, form, move |api, ()| async move {
        api.delete_chapter(id).await
    });
    popup::open(app, popup);
}

/// The chapters: opening, replacing, reporting, deleting and the read marks.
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

    data.on_edit_special(bind!(app, |app, id| {
        let Some(page) = app.current_serie() else { return };
        let chapters = app.store().chapters(page.serie_id).unwrap_or_default();
        if let Some(chapter) = chapters.iter().find(|chapter| chapter.id == i64::from(id)) {
            special::edit(&app, chapter);
        }
    }));

    data.on_report_chapter(bind!(app, |app, id| {
        report::chapter(&app, i64::from(id));
    }));

    data.on_delete_chapter(bind!(app, |app, id| {
        let Some(page) = app.current_serie() else { return };
        let chapters = app.store().chapters(page.serie_id).unwrap_or_default();
        if let Some(chapter) = chapters.iter().find(|chapter| chapter.id == i64::from(id)) {
            delete_chapter(&app, chapter);
        }
    }));

    data.on_mark_read(bind!(app, |app, id| {
        let Some(page) = app.current_serie() else { return };
        let chapters = app.store().chapters(page.serie_id).unwrap_or_default();
        let Some(chapter) = chapters.iter().find(|chapter| chapter.id == i64::from(id)) else {
            return;
        };
        let read = ReadCreateDto {
            chapter_id: chapter.id,
            page: last_page(chapter.number_of_pages),
            date: None,
            seconds: 0,
            mark: true,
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
    let Some(session) = app.session() else { return };
    let change = change(session.api());
    App::spawn(async move {
        if let Some(Err(error)) = session.ask(|_| change).await {
            session.failed(&error);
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
    view::open(app, page);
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
    // Released; the response cache gives them back.
    state.pictures.release(|_, _| false);
}

/// Asks the store for what the page shows; it does nothing for what it already has.
fn load(app: &Rc<App>, page: &Rc<SeriePage>) {
    let store = app.store();
    store.ensure_series(app);
    store.ensure_catalogs(app);
    store.ensure_features(app);
    store.ensure_chapters(app, page.serie_id);
    store.ensure_reads(app, page.serie_id);
    store.ensure_volumes(app, page.serie_id);
    if ranks_allowed(app) {
        store.ensure_ranks(app);
        store.ensure_my_ranks(app);
    }
}

/// Whether ranks are offered: the feature is on and the user may read them.
fn ranks_allowed(app: &App) -> bool {
    app.store().allows(Permission::ReadRanks)
}

fn row(kind: SerieRowKind, id: i64) -> SeriePageRow {
    SeriePageRow {
        kind,
        id: to_ui(id),
        ..SeriePageRow::default()
    }
}

/// The chapters in the order they are read, from the last one when `newest_first`, a header starting each run of chapters of one
/// volume, or of none, when the serie has volumes (the library's `volume_range::runs`). `chapters` are in
/// that order, `volumes` by first chapter and do not overlap.
fn chapter_rows(
    chapters: &[ChapterDto],
    volumes: &[VolumeDto],
    newest_first: bool,
    read: impl Fn(i64) -> Option<ReadDto>,
) -> Vec<SeriePageRow> {
    let mut rows = Vec::with_capacity(chapters.len() + volumes.len());
    let places: Vec<ChapterPlace> = chapters.iter().map(ChapterDto::place).collect();
    let numbers = ChapterPlace::volume_numbers(&places);
    let ranges: Vec<(u32, u32)> = volumes
        .iter()
        .map(|volume| (volume.start_index, volume.end_index))
        .collect();
    let mut runs = volume_range::runs(&numbers, &ranges);
    if newest_first {
        runs.reverse();
    }
    for run in runs {
        let chapters = &chapters[run.chapters];
        let header = rows.len();
        if !volumes.is_empty() {
            rows.push(match run.volume.map(|place| &volumes[place]) {
                Some(volume) => SeriePageRow {
                    title: volume.title.trim().into(),
                    first: to_ui(volume.start_index),
                    last: to_ui(volume.end_index),
                    ..row(SerieRowKind::Volume, volume.id)
                },
                None => row(SerieRowKind::NoVolume, chapters[0].id),
            });
            rows[header].count = to_ui(chapters.len());
        }
        let mut ordered: Vec<&ChapterDto> = chapters.iter().collect();
        if newest_first {
            ordered.reverse();
        }
        for chapter in ordered {
            let read = read(chapter.id);
            let finished = read
                .as_ref()
                .is_some_and(|read| is_finished(read.page, chapter.number_of_pages));
            if !volumes.is_empty() {
                rows[header].finished += i32::from(finished);
            }
            rows.push(SeriePageRow {
                number: chapter_to_ui(chapter.number),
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
    }
    rows
}

/// The chapter to go on with (the library's `read::reading_position`), and whether the user started reading the
/// serie. None when all are read. `chapters` are in the order they are read.
fn next_chapter(chapters: &[ChapterDto], read: impl Fn(i64) -> Option<ReadDto>) -> Option<(&ChapterDto, bool)> {
    let progress: Vec<ChapterProgress> = chapters
        .iter()
        .map(|chapter| ChapterProgress {
            chapter_id: chapter.id,
            number_of_pages: chapter.number_of_pages,
            read: read(chapter.id).map(|read| (read.page, read.date)),
        })
        .collect();
    let position = reading_position(&progress);
    let next = position.next?;
    let chapter = chapters.iter().find(|chapter| chapter.id == next)?;
    Some((chapter, position.last_read.is_some()))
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
            poster: state
                .pictures
                .get(Picture::Poster(serie.id))
                .cloned()
                .unwrap_or_default(),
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

    let banner = serie
        .as_ref()
        .filter(|_| store.feature(FeatureType::Banners))
        .map(|serie| Picture::Banner(serie.id));
    let loads: Vec<_> = serie
        .iter()
        .map(|serie| serie.id)
        .chain(relations.iter().chain(&similar).map(|(serie, _)| serie.id))
        .map(Picture::Poster)
        .chain(banner)
        .collect();

    if let Some(serie) = &serie {
        state.title = serie.title.clone();
    }
    let poster = |id: i64| state.pictures.get(Picture::Poster(id)).cloned().unwrap_or_default();
    patch(&state.relations, linked_cards(&state, &relations), |card| card.id);
    patch(&state.similar, linked_cards(&state, &similar), |card| card.id);
    patch(&state.persons, persons, |chip| (chip.name.clone(), chip.role.clone()));

    data.set_known(serie.is_some());
    data.set_can_edit(serie.is_some() && store.can(Permission::WriteSeries));
    if let Some(serie) = &serie {
        set_details(app, &data, &state, serie, poster(serie.id));
    }
    data.set_banner(
        state
            .pictures
            .get(Picture::Banner(page.serie_id))
            .cloned()
            .unwrap_or_default(),
    );
    set_permissions(app, &data);
    data.set_rank(
        store
            .my_rank(page.serie_id)
            .and_then(|id| store.ranks()?.into_iter().find(|rank| rank.id == id))
            .map_or_else(Default::default, |rank| rank.name.as_str().into()),
    );
    data.set_tab(state.tab);
    data.set_volume_count(store.volumes(page.serie_id).map_or(0, |volumes| to_ui(volumes.len())));
    set_continue(store, &data, page.serie_id, chapters.as_deref());

    let newest_first = app.local.appearance.read(|appearance| appearance.chapters_newest_first);
    let rows = page_rows(store, page.serie_id, &state, removed, newest_first);
    patch(&state.rows, rows, |row| (row.kind, row.id));
    drop(state);

    // The banner is as wide as the window, already in physical pixels.
    let banner = Decode::Width(app.window().window().size().width);
    let (own, linked) = (Decode::cover(app, POSTER), Decode::cover(app, LINKED_POSTER));
    let loads = loads.into_iter().map(|picture| match picture {
        Picture::Banner(_) => (picture, banner),
        _ if picture == Picture::Poster(page.serie_id) => (picture, own),
        _ => (picture, linked),
    });
    artwork::want(app, page, loads);
}

impl Pictured for SeriePage {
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
    data.set_can_write_reads(store.allows_action(Action::WriteReads));
    data.set_can_report(report::allowed(app));
    data.set_can_rank(ranks_allowed(app) && store.allows(Permission::SetMyRank));
    data.set_can_categories(store.allows(Permission::ReadMyCategories) && store.allows(Permission::WriteMyCategories));
    // The file is downloaded first, which needs `ReadChapters`.
    data.set_can_replace(store.allows_action(Action::ReplaceChapter));
    data.set_can_delete_chapters(store.allows(Permission::DeleteChapters));
}

/// The "Continue" button and the chapter count.
fn set_continue(store: &Store, data: &SerieData, serie_id: i64, chapters: Option<&[ChapterDto]>) {
    // Not offered before the reads are known: it would jump from the first chapter to another.
    let next = chapters
        .filter(|_| store.reads_settled(serie_id))
        .and_then(|chapters| next_chapter(chapters, |id| store.read(id)));
    data.set_continue_chapter(next.map_or(0, |(chapter, _)| to_ui(chapter.id)));
    data.set_continue_number(next.map_or(0, |(chapter, _)| chapter_to_ui(chapter.number)));
    data.set_continue_title(
        next.and_then(|(chapter, _)| chapter.title.as_deref())
            .unwrap_or_default()
            .into(),
    );
    data.set_continue_started(next.is_some_and(|(_, started)| started));
    data.set_chapter_count(chapters.map_or(0, |chapters| to_ui(chapters.len())));
}

/// The rows of the list: the hero and the tabs, then what the tab shows.
fn page_rows(store: &Store, serie_id: i64, state: &SerieState, removed: bool, newest_first: bool) -> Vec<SeriePageRow> {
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
        _ => match store.chapters_stage(serie_id) {
            Stage::Ready(chapters) if !chapters.is_empty() => {
                let volumes = store.volumes(serie_id).unwrap_or_default();
                rows.extend(chapter_rows(&chapters, &volumes, newest_first, |id| store.read(id)));
            }
            stage => rows.push(status(&stage.status(|_| "NoChapters"))),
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

impl View for SeriePage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, page: &Rc<Self>) {
        load(app, page);
    }

    fn shows(&self, change: &Change) -> bool {
        match change {
            // Only one of the page's own pictures changes it: see `react`.
            Change::Poster(_) => false,
            Change::Chapters(id) | Change::ReadsLoaded(id) | Change::ReadsFailed(id, _) | Change::Volumes(id) => {
                *id == self.serie_id
            }
            _ => true,
        }
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        artwork::changed(app, page, change);
        match change {
            Change::Permissions | Change::Features if !app.store().feature(FeatureType::Banners) => {
                page.state.borrow_mut().pictures.forget(Picture::Banner(page.serie_id));
            }
            // A chapter added to a serie not loaded yet.
            Change::Chapters(id) if *id == page.serie_id && page.shown() => {
                app.store().ensure_chapters(app, page.serie_id);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::store::Change;
    use crate::view::View;
    use manax_library::dto::chapter::{ChapterDto, SpecialPlaceDto};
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
        let rows = chapter_rows(&chapters, &[volume(1, 2, 3), volume(2, 5, 5)], false, |_| None);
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
    fn newest_first_reverses_the_runs_and_their_chapters() {
        let chapters: Vec<ChapterDto> = (1..=4).map(chapter).collect();
        let rows = chapter_rows(&chapters, &[volume(1, 2, 3)], true, |_| None);
        let rows: Vec<_> = rows.iter().map(|row| (row.kind, row.id)).collect();
        assert_eq!(
            rows,
            [
                (NoVolume, 104),
                (Chapter, 104),
                (Volume, 1),
                (Chapter, 103),
                (Chapter, 102),
                (NoVolume, 101),
                (Chapter, 101),
            ]
        );
    }

    #[test]
    fn a_special_chapter_is_in_the_volume_of_the_chapter_it_follows() {
        let special = ChapterDto {
            id: 1 << 30,
            number: None,
            special: Some(SpecialPlaceDto {
                after: Some(2),
                position: 0,
            }),
            title: Some("Bonus".into()),
            ..chapter(1)
        };
        let chapters = [chapter(1), chapter(2), special, chapter(3)];
        let rows = chapter_rows(&chapters, &[volume(1, 1, 2)], false, |_| None);
        let rows: Vec<_> = rows.iter().map(|row| (row.kind, row.number, row.count)).collect();
        assert_eq!(
            rows,
            [
                (Volume, 0, 3),
                (Chapter, 1, 0),
                (Chapter, 2, 0),
                (Chapter, -1, 0),
                (NoVolume, 0, 1),
                (Chapter, 3, 0),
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
        let rows = chapter_rows(&chapters, &[volume(1, 1, 3)], false, read);
        let headers: Vec<_> = rows
            .iter()
            .filter(|row| row.kind != Chapter)
            .map(|row| (row.kind, row.count, row.finished))
            .collect();
        assert_eq!(headers, [(Volume, 3, 2), (NoVolume, 1, 0)]);
    }

    #[test]
    fn a_serie_without_volumes_has_no_header() {
        let rows = chapter_rows(&[chapter(1), chapter(2)], &[], false, |_| None);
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
        let rows = chapter_rows(&[chapter(1), chapter(2), chapter(3)], &[], false, read);
        let states: Vec<_> = rows.iter().map(|row| (row.read, row.page)).collect();
        assert_eq!(states, [(1, 4), (2, 10), (0, 0)]);
    }

    #[test]
    fn continue_names_the_chapter_and_whether_the_serie_was_started() {
        // The rule itself is the library's `reading_position`, tested there.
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
            next_chapter(&chapters, read).map(|(chapter, started)| (chapter.number.unwrap(), started))
        };
        assert_eq!(next(&[]), Some((1, false)));
        assert_eq!(next(&[(104, 9, 2)]), Some((1, true)));
        assert_eq!(next(&[(101, 9, 1), (102, 9, 1), (103, 9, 1), (104, 9, 1)]), None);
    }

    #[test]
    fn the_page_skips_what_is_about_other_series() {
        let page = super::SeriePage {
            serie_id: 1,
            state: Default::default(),
        };
        assert!(page.shows(&Change::Chapters(1)));
        assert!(!page.shows(&Change::Chapters(2)));
        assert!(!page.shows(&Change::Volumes(2)));
        // Left to `react`, which knows whether it was one of the page's.
        assert!(!page.shows(&Change::Poster(1)));
        assert!(page.shows(&Change::Banner(1)));
    }
}
