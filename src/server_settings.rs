//! The server settings page: features, libraries, age ratings and save points, then the
//! settings of `settings.json`, each tab applying its own.

use std::cell::{RefCell, RefMut};
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::age_rating::{AgeRatingCreateDto, AgeRatingDto, AgeRatingUpdateDto};
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::library::{LibraryCreateDto, LibraryDto, LibraryUpdateDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::save_point::{SavePointCreateDto, SavePointDto};
use manax_library::dto::setting::{ArchiveFormat, ImageFormat, SettingsDataDto};
use manax_library::dto::user::UserRole;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::form_bounds::{self, Slot};
use crate::models::patch;
use crate::popup::{self, Form, LevelForm, NameForm, Popup};
use crate::session::Session;
use crate::store::{self, Change, Domain, Load, Stage};
use crate::ui_int::to_ui;
use crate::view::{self, View};
use crate::{
    AgeRatingRow, AppWindow, FeatureRow, NamedRow, PopupData, PopupKind, SavePointDeletionData, ServerSettingsData,
    ServerSettingsTab, collate, notices,
};
use crate::{backup, limits, migration, sources};

/// From there, moving the series of a save point takes long enough to warn about it.
const LARGE_SIZE: i64 = 1 << 30;

pub struct ServerSettingsPage {
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    shown: bool,
    tab: ServerSettingsTab,
    /// The fields of the form, kept while the page is closed; `None` until loaded.
    settings: Load<SettingsDataDto>,
    /// The switches as shown, and what the server has.
    features: Rc<VecModel<FeatureRow>>,
    stored_features: Vec<bool>,
    libraries: Rc<VecModel<NamedRow>>,
    save_points: Load<Vec<SavePointDto>>,
}

impl ServerSettingsPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        Self::on_tab(app, ServerSettingsTab::default())
    }

    /// The page, opening on `tab`.
    pub fn on_tab(app: &Rc<App>, tab: ServerSettingsTab) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::new(State {
                tab,
                ..State::default()
            }),
        });
        view::subscribe(app, &page);
        page
    }
}

fn format_code(format: ImageFormat) -> i32 {
    format as i32
}

fn image_format(code: i32) -> ImageFormat {
    match code {
        0 => ImageFormat::Jpeg,
        1 => ImageFormat::Png,
        _ => ImageFormat::Webp,
    }
}

fn number(value: i32) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

/// The fields of the form that have bounds, by their name in the library's table; the image quality has no field.
const SLOTS: &[(&str, Slot)] = &[
    ("MaxPosterWidth", |data, bounds| {
        data.set_max_poster_width_bounds(bounds)
    }),
    ("MaxChapterWidth", |data, bounds| {
        data.set_max_chapter_width_bounds(bounds)
    }),
    ("MaxDescriptionLength", |data, bounds| {
        data.set_max_description_length_bounds(bounds)
    }),
    ("MaxBannerWidth", |data, bounds| {
        data.set_max_banner_width_bounds(bounds)
    }),
    ("PosterQuality", |data, bounds| data.set_poster_quality_bounds(bounds)),
    ("BannerQuality", |data, bounds| data.set_banner_quality_bounds(bounds)),
];

/// The bounds of the fields, over the values the form holds.
fn show_bounds(data: &ServerSettingsData) {
    let form = issue_fields(data, storage_fields(data, SettingsDataDto::default()));
    form_bounds::show(data, &form, SLOTS);
}

fn show_form(data: &ServerSettingsData, settings: &SettingsDataDto) {
    let int = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
    data.set_poster_format(format_code(settings.poster_format));
    data.set_poster_quality(int(settings.poster_quality));
    data.set_max_poster_width(int(settings.max_poster_width));
    data.set_min_poster_width(int(settings.min_poster_width));
    data.set_banner_format(format_code(settings.banner_format));
    data.set_banner_quality(int(settings.banner_quality));
    data.set_max_banner_width(int(settings.max_banner_width));
    data.set_image_format(format_code(settings.image_format));
    data.set_archive_format(settings.archive_format as i32);
    data.set_max_chapter_width(int(settings.max_chapter_width));
    data.set_min_chapter_width(int(settings.min_chapter_width));
    data.set_max_description_length(int(settings.max_description_length));
    data.set_min_description_length(int(settings.min_description_length));
    show_bounds(data);
}

/// The fields of the storage tab over `settings`.
fn storage_fields(data: &ServerSettingsData, settings: SettingsDataDto) -> SettingsDataDto {
    SettingsDataDto {
        poster_format: image_format(data.get_poster_format()),
        poster_quality: number(data.get_poster_quality()),
        max_poster_width: number(data.get_max_poster_width()),
        banner_format: image_format(data.get_banner_format()),
        banner_quality: number(data.get_banner_quality()),
        max_banner_width: number(data.get_max_banner_width()),
        image_format: image_format(data.get_image_format()),
        archive_format: ArchiveFormat::Cbz,
        max_chapter_width: number(data.get_max_chapter_width()),
        ..settings
    }
}

/// The fields of the issue detection tab over `settings`.
fn issue_fields(data: &ServerSettingsData, settings: SettingsDataDto) -> SettingsDataDto {
    SettingsDataDto {
        min_poster_width: number(data.get_min_poster_width()),
        min_chapter_width: number(data.get_min_chapter_width()),
        max_description_length: number(data.get_max_description_length()),
        min_description_length: number(data.get_min_description_length()),
        ..settings
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<ServerSettingsData>();
    let on = |work: fn(&Rc<App>, &Rc<ServerSettingsPage>)| {
        bind!(app, |app| {
            if let Some(page) = app.current_server_settings() {
                work(&app, &page);
            }
        })
    };
    let on_id = |work: fn(&Rc<App>, &Rc<ServerSettingsPage>, i64)| {
        bind!(app, |app, id: i32| {
            if let Some(page) = app.current_server_settings() {
                work(&app, &page, id.into());
            }
        })
    };
    data.set_unbounded(form_bounds::unbounded());
    data.on_values_edited(bind!(app, |app| {
        let window = app.window();
        let data = window.global::<ServerSettingsData>();
        if data.get_loaded() {
            show_bounds(&data);
        }
        if app.limits.is_loaded() {
            limits::show_bounds(&data);
        }
    }));
    data.on_apply_features(on(apply_features));
    data.on_apply_storage(on(|app, _| apply(app, Tab::Storage)));
    data.on_apply_issues(on(|app, _| apply(app, Tab::Issues)));
    data.on_create_library(on(|app, _| edit_library(app, None)));
    data.on_edit_library(on_id(|app, _, id| {
        if let Some(library) = library(app, id) {
            edit_library(app, Some(library));
        }
    }));
    data.on_delete_library(on_id(|app, _, id| delete_library(app, id)));
    data.on_create_age_rating(on(|app, _| edit_age_rating(app, None)));
    data.on_edit_age_rating(on_id(|app, _, id| {
        if let Some(rating) = age_rating(app, id) {
            edit_age_rating(app, Some(rating));
        }
    }));
    data.on_delete_age_rating(on_id(|app, _, id| delete_age_rating(app, id)));
    data.on_create_save_point(on(create_save_point));
    data.on_delete_save_point(on_id(delete_save_point));
}

/// Sends the settings of one tab over the ones stored now: what is edited in the other is left out.
fn apply(app: &Rc<App>, tab: Tab) {
    let Some(session) = app.session() else { return };
    // Read now: the page may be left before the stored ones arrive.
    let window = app.window();
    let data = window.global::<ServerSettingsData>();
    // Over the defaults, only to carry the fields of the form.
    let edited = issue_fields(&data, storage_fields(&data, SettingsDataDto::default()));
    let app = app.clone();
    App::spawn(async move {
        let call = |api: Arc<ManaxApi>| async move {
            let stored = api.server_settings().await?;
            api.set_server_settings(&merge(tab, stored, edited)).await
        };
        let Some(result) = session.ask(call).await else { return };
        outcome(&app, &session, result, "SettingsUpdated");
    });
}

#[derive(Debug, Clone, Copy)]
enum Tab {
    Storage,
    Issues,
}

/// `stored` with the fields of one tab taken from `edited`.
fn merge(tab: Tab, stored: SettingsDataDto, edited: SettingsDataDto) -> SettingsDataDto {
    match tab {
        Tab::Storage => SettingsDataDto {
            min_poster_width: stored.min_poster_width,
            min_chapter_width: stored.min_chapter_width,
            max_description_length: stored.max_description_length,
            min_description_length: stored.min_description_length,
            image_quality: stored.image_quality,
            ..edited
        },
        Tab::Issues => SettingsDataDto {
            min_poster_width: edited.min_poster_width,
            min_chapter_width: edited.min_chapter_width,
            max_description_length: edited.max_description_length,
            min_description_length: edited.min_description_length,
            ..stored
        },
    }
}

fn outcome(app: &Rc<App>, session: &Session, result: Result<(), ApiError>, success: &str) {
    match result {
        Ok(()) => notices::show(app, success),
        Err(error) => {
            let key = session.failed(&error);
            notices::show(app, &key);
        }
    }
}

/// Sends only the features switched here, so that the ones switched elsewhere meanwhile are kept.
fn apply_features(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    let Some(session) = app.session() else { return };
    let switched: Vec<Feature> = {
        let state = page.state.borrow();
        state
            .features
            .iter()
            .zip(&state.stored_features)
            .filter(|(row, stored)| row.on != **stored)
            .filter_map(|(row, _)| {
                Some(Feature {
                    key: FeatureType::from_code(row.key)?,
                    value: row.on,
                })
            })
            .collect()
    };
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session
            .ask(|api| async move { api.set_features(&switched).await })
            .await
        else {
            return;
        };
        outcome(&app, &session, result, "FeaturesUpdated");
    });
}

fn library(app: &App, id: i64) -> Option<Rc<LibraryDto>> {
    app.store().libraries()?.into_iter().find(|library| library.id == id)
}

/// The fields of a library.
struct LibraryForm {
    name: String,
    age_rating_id: Option<i64>,
}

impl Form for LibraryForm {
    type Value = LibraryForm;

    fn fill(&self, app: &Rc<App>) {
        app.window().global::<PopupData>().set_name(self.name.as_str().into());
        popup::fill_age_rating(app, self.age_rating_id);
    }

    fn read(&self, app: &Rc<App>) -> Option<LibraryForm> {
        Some(LibraryForm {
            name: popup::trimmed(app.window().global::<PopupData>().get_name()),
            age_rating_id: popup::age_rating(app),
        })
        .filter(|library| !library.name.is_empty())
    }
}

fn edit_library(app: &Rc<App>, library: Option<Rc<LibraryDto>>) {
    let id = library.as_ref().map(|library| library.id);
    let form = LibraryForm {
        name: library.as_ref().map(|library| library.name.clone()).unwrap_or_default(),
        age_rating_id: library.and_then(|library| library.age_rating_id),
    };
    let popup = Popup::new(PopupKind::Library, form, move |api, form| async move {
        let LibraryForm { name, age_rating_id } = form;
        match id {
            Some(id) => api.update_library(id, &LibraryUpdateDto { name, age_rating_id }).await,
            None => api
                .create_library(&LibraryCreateDto { name, age_rating_id })
                .await
                .map(drop),
        }
    });
    let popup = popup::open(app, popup);
    popup::offer_age_ratings(app, &popup, false);
}

fn delete_library(app: &Rc<App>, id: i64) {
    let Some(library) = library(app, id) else { return };
    let popup = Popup::confirmation(PopupKind::DeleteLibrary, &library.name, move |api| async move {
        api.delete_library(id).await
    });
    popup::open(app, popup);
}

fn age_rating(app: &App, id: i64) -> Option<AgeRatingDto> {
    match app.store().age_ratings() {
        Stage::Ready(ratings) => ratings.iter().find(|r| r.id == id).cloned(),
        _ => None,
    }
}

fn edit_age_rating(app: &Rc<App>, rating: Option<AgeRatingDto>) {
    let id = rating.as_ref().map(|rating| rating.id);
    let form = LevelForm {
        name: rating.as_ref().map(|rating| rating.name.clone()).unwrap_or_default(),
        value: rating.map(|rating| rating.value.to_string()).unwrap_or_default(),
    };
    let popup = Popup::checked(
        PopupKind::AgeRating,
        form,
        age_rating_of,
        move |api, rating| async move {
            match id {
                Some(id) => {
                    let AgeRatingCreateDto { name, value } = rating;
                    api.update_age_rating(id, &AgeRatingUpdateDto { name, value }).await
                }
                None => api.create_age_rating(&rating).await.map(drop),
            }
        },
    )
    // Without waiting for the event.
    .then(|app, (), _| app.store().reload_age_ratings(app));
    popup::open(app, popup);
}

/// An update sends the same fields, under the same rule.
fn age_rating_of((name, value): (String, i32)) -> Option<AgeRatingCreateDto> {
    Some(AgeRatingCreateDto { name, value }).filter(AgeRatingCreateDto::is_valid)
}

fn delete_age_rating(app: &Rc<App>, id: i64) {
    let Some(rating) = age_rating(app, id) else { return };
    let popup = Popup::confirmation(PopupKind::DeleteAgeRating, rating.name, move |api| async move {
        api.delete_age_rating(id).await
    })
    .then(|app, (), _| app.store().reload_age_ratings(app));
    popup::open(app, popup);
}

fn create_save_point(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    let weak = Rc::downgrade(page);
    let popup = Popup::checked(
        PopupKind::SavePoint,
        NameForm(String::new()),
        |path| Some(SavePointCreateDto { path }).filter(|save_point| !save_point.path.is_empty()),
        |api, save_point| async move { api.create_save_point(&save_point).await.map(drop) },
    )
    // No event tells of a new save point.
    .then(move |app, (), _| {
        notices::show(app, "SavePointAdded");
        if let Some(page) = weak.upgrade() {
            load_save_points(app, &page);
        }
    });
    popup::open(app, popup);
}

/// The size in the largest unit it fills, to one decimal, and that unit (0 bytes to 4 terabytes).
pub(crate) fn human_size(bytes: i64) -> (f32, i32) {
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < 4 {
        size /= 1024.0;
        unit += 1;
    }
    (((size * 10.0).round() / 10.0) as f32, unit)
}

/// The deletion of a save point, with what it moves once the server told.
struct DeletionForm {
    path: String,
}

impl Form for DeletionForm {
    type Value = ();

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<SavePointDeletionData>();
        data.set_path(self.path.as_str().into());
        data.set_preview(0);
        data.set_refusal(Default::default());
    }

    /// A refused deletion is not asked for; one that could not be checked is.
    fn read(&self, app: &Rc<App>) -> Option<()> {
        let window = app.window();
        let data = window.global::<SavePointDeletionData>();
        let ready = match data.get_preview() {
            1 => data.get_refusal().is_empty(),
            preview => preview == 2,
        };
        ready.then_some(())
    }
}

fn delete_save_point(app: &Rc<App>, page: &Rc<ServerSettingsPage>, id: i64) {
    let Some(path) = page
        .state
        .borrow()
        .save_points
        .value()
        .and_then(|items| items.iter().find(|s| s.id == id).map(|s| s.path.clone()))
    else {
        return;
    };
    let popup = Popup::new(
        PopupKind::DeleteSavePoint,
        DeletionForm { path },
        move |api, ()| async move { api.delete_save_point(id).await },
    );
    let popup = popup::open(app, popup);
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session
            .ask(|api| async move { api.save_point_deletion_preview(id).await })
            .await
        else {
            return;
        };
        let preview = result.map_err(|error| session.failed(&error));
        popup.update(&app, |window| {
            let data = window.global::<SavePointDeletionData>();
            match preview {
                Ok(preview) => {
                    let (size, unit) = human_size(preview.size);
                    data.set_series_count(preview.series_count);
                    data.set_size(size);
                    data.set_size_unit(unit);
                    data.set_large(preview.size >= LARGE_SIZE);
                    data.set_refusal(preview.refusal.map_or("", |code| code.name()).into());
                    data.set_preview(1);
                }
                // The deletion is checked again when asked for, so failing to look ahead does not stop it.
                Err(_) => data.set_preview(2),
            }
        });
    });
}

/// Binds the page to its view and loads what is missing.
pub fn opened(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        let window = app.window();
        let data = window.global::<ServerSettingsData>();
        data.set_tab(state.tab);
        data.set_features(ModelRc::from(state.features.clone()));
        data.set_libraries(ModelRc::from(state.libraries.clone()));
        if let Some(settings) = state.settings.value() {
            show_form(&data, settings);
        }
    }
    view::open(app, page);
    sources::opened(app);
    backup::opened(app);
    limits::opened(app);
}

pub fn closed(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    backup::closed(app);
    let mut state = page.state.borrow_mut();
    state.shown = false;
    let window = app.window();
    let data = window.global::<ServerSettingsData>();
    state.tab = data.get_tab();
    // Both tabs.
    state
        .settings
        .draft(|settings| issue_fields(&data, storage_fields(&data, *settings)));
}

fn load(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    app.store().ensure_features(app);
    app.store().ensure_libraries(app);
    load_settings(app, page);
    app.store().ensure_age_ratings(app);
    load_save_points(app, page);
}

/// Loads the form once: reloading would lose what is typed.
fn load_settings(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    store::load_own(
        app,
        page,
        |page| RefMut::map(page.state.borrow_mut(), |state| &mut state.settings),
        |settings| settings.start(false),
        |api| async move { api.server_settings().await },
        |app, page| {
            {
                let state = page.state.borrow();
                if let Some(settings) = state.settings.value().filter(|_| state.shown) {
                    show_form(&app.window().global::<ServerSettingsData>(), settings);
                }
            }
            render(app, page);
        },
    );
}

fn load_save_points(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    if app.role() != UserRole::Owner {
        return;
    }
    store::load_own(
        app,
        page,
        |page| RefMut::map(page.state.borrow_mut(), |state| &mut state.save_points),
        Load::refresh,
        |api| async move {
            let mut save_points = Vec::new();
            for id in api.save_point_ids().await? {
                // One deleted meanwhile is left out.
                if let Ok(save_point) = api.save_point(id).await {
                    save_points.push(save_point);
                }
            }
            Ok(save_points)
        },
        render,
    );
}

fn render(app: &Rc<App>, page: &Rc<ServerSettingsPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<ServerSettingsData>();
    let can = |permission| store.can(permission);
    data.set_show_issues(store.feature(FeatureType::AutomaticIssues));
    data.set_show_migration(migration::allowed(app));
    migration::follow_features(app);
    data.set_show_sources(sources::allowed(app));
    data.set_show_features(can(Permission::ReadFeatures));
    data.set_show_banners(store.feature(FeatureType::Banners));
    // A tab that is no longer shown leads back to the first one.
    let shown = match data.get_tab() {
        ServerSettingsTab::General | ServerSettingsTab::Storage => true,
        ServerSettingsTab::Features => data.get_show_features(),
        ServerSettingsTab::Issues => data.get_show_issues(),
        ServerSettingsTab::Migration => data.get_show_migration(),
        ServerSettingsTab::Sources => data.get_show_sources(),
        ServerSettingsTab::Backup | ServerSettingsTab::Limits => app.role() == UserRole::Owner,
    };
    if !shown {
        data.set_tab(ServerSettingsTab::General);
    }
    data.set_can_write_libraries(can(Permission::WriteLibraries));
    data.set_can_delete_libraries(can(Permission::DeleteLibraries));
    data.set_show_age_ratings(store.allows(Permission::ReadAgeRatings));
    data.set_can_write_age_ratings(can(Permission::WriteAgeRatings));
    data.set_can_delete_age_ratings(can(Permission::DeleteAgeRatings));
    let owner = app.role() == UserRole::Owner;
    // Turning features on and off is the owner's alone, as are the backup, the limits and the save points.
    data.set_can_write_features(owner);
    data.set_show_backup(owner);
    data.set_show_limits(owner);
    data.set_show_save_points(owner);
    data.set_can_write_save_points(owner);
    data.set_can_write_settings(can(Permission::WriteServerSettings));

    let mut state = page.state.borrow_mut();
    data.set_loaded(state.settings.value().is_some());
    data.set_status(state.settings.stage().status(|_| "").into());

    let libraries = store.library_stage();
    let mut libraries = match libraries {
        Stage::Ready(libraries) => {
            let empty = if libraries.is_empty() { "NoLibraries" } else { "" };
            data.set_libraries_status(empty.into());
            libraries
        }
        missing => {
            data.set_libraries_status(missing.status(|_| "").into());
            Vec::new()
        }
    };
    libraries.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    let rows = libraries
        .iter()
        .map(|library| NamedRow {
            id: to_ui(library.id),
            name: library.name.as_str().into(),
        })
        .collect();
    patch(&state.libraries, rows, |row| row.id);

    // A switch flipped here is kept unless the server's value changes.
    let on: Vec<bool> = FeatureType::ALL.iter().map(|&f| store.feature(f)).collect();
    if state.stored_features != on {
        let rows: Vec<FeatureRow> = FeatureType::ALL
            .iter()
            .enumerate()
            .map(|(index, &feature)| FeatureRow {
                key: feature as i32,
                on: match (state.stored_features.get(index), state.features.row_data(index)) {
                    (Some(&stored), Some(row)) if stored == on[index] => row.on,
                    _ => on[index],
                },
            })
            .collect();
        // New switches: one that was flipped no longer follows its row.
        state.features.set_vec(rows);
    }
    state.stored_features = on;

    let ratings = store.age_ratings();
    let rows: Vec<AgeRatingRow> = match &ratings {
        Stage::Ready(ratings) => ratings
            .iter()
            .map(|rating| AgeRatingRow {
                id: to_ui(rating.id),
                name: rating.name.as_str().into(),
                value: rating.value,
            })
            .collect(),
        _ => Vec::new(),
    };
    let status = ratings.status(|ratings| if ratings.is_empty() { "NoAgeRatings" } else { "" });
    data.set_age_ratings_status(status.into());
    data.set_age_ratings(ModelRc::from(Rc::new(VecModel::from(rows))));

    let status = state
        .save_points
        .stage()
        .status(|save_points| match save_points.is_empty() {
            true => "NoSavePoints",
            false => "",
        });
    data.set_save_points_status(status.into());
    let save_points: Vec<NamedRow> = state
        .save_points
        .value()
        .into_iter()
        .flatten()
        .map(|save_point| NamedRow {
            id: to_ui(save_point.id),
            name: save_point.path.as_str().into(),
        })
        .collect();
    data.set_save_points(ModelRc::from(Rc::new(VecModel::from(save_points))));
}

impl View for ServerSettingsPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, page: &Rc<Self>) {
        load(app, page);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::SavePoints
                | Change::AgeRatings
                | Change::AgeRatingsFailed(_)
                | Change::Catalog(Domain::Libraries)
                | Change::CatalogFailed(Domain::Libraries, _)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }

    fn react(app: &Rc<App>, page: &Rc<Self>, change: &Change) {
        if page.shown() {
            sources::changed(app, change);
            if *change == Change::SavePoints {
                load_save_points(app, page);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::store::{Change, Domain};
    use crate::view::View;
    use manax_library::dto::setting::SettingsDataDto;

    use super::{Tab, age_rating_of, human_size, merge};

    #[test]
    fn every_setting_has_its_bounds_on_the_form() {
        // The image quality has no field.
        super::form_bounds::assert_covered::<SettingsDataDto>(super::SLOTS, &["ImageQuality"]);
    }

    #[test]
    fn a_tab_only_changes_its_own_settings() {
        let stored = SettingsDataDto::default();
        let edited = SettingsDataDto {
            poster_quality: 10,
            min_poster_width: 11,
            ..stored
        };
        let storage = merge(Tab::Storage, stored, edited);
        assert_eq!(
            (storage.poster_quality, storage.min_poster_width),
            (10, stored.min_poster_width)
        );
        let issues = merge(Tab::Issues, stored, edited);
        assert_eq!(
            (issues.poster_quality, issues.min_poster_width),
            (stored.poster_quality, 11)
        );
    }

    #[test]
    fn a_size_is_in_the_largest_unit_it_fills() {
        assert_eq!(human_size(0), (0.0, 0));
        assert_eq!(human_size(1023), (1023.0, 0));
        assert_eq!(human_size(1536), (1.5, 1));
        assert_eq!(human_size(1 << 30), (1.0, 3));
        assert_eq!(human_size(1 << 52), (4096.0, 4));
    }

    #[test]
    fn an_age_rating_needs_a_name_and_a_value_from_zero() {
        let valid = |name: &str, value| age_rating_of((name.into(), value)).is_some();
        assert!(valid("Teen", 0));
        assert!(!valid("  ", 0));
        assert!(!valid("Teen", -1));
    }

    #[test]
    fn the_page_shows_libraries_age_ratings_and_save_points() {
        let page = super::ServerSettingsPage {
            state: Default::default(),
        };
        assert!(page.shows(&Change::SavePoints));
        assert!(page.shows(&Change::AgeRatings));
        assert!(page.shows(&Change::Catalog(Domain::Libraries)));
        assert!(!page.shows(&Change::Catalog(Domain::Tags)));
        assert!(!page.shows(&Change::SeriesLoaded));
    }
}
