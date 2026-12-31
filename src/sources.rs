//! The sources tab of the server settings, the owner's alone: the source plugins (added from a file, replaced,
//! deleted) and the import from one of them ([the importer](crate::source_import)). The state lives in `App`, so an
//! import keeps running when the tab or the page is left; the window's `SourcesData` global keeps what is shown.

use std::cell::{RefCell, RefMut};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::api::ManaxApi;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::source::{SourceDefinition, SourcePluginDto};
use manax_library::dto::user::UserRole;
use manax_library::dto::user_category::UserCategoryDto;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Fetched, Picture};
use crate::import_run::{ImportRun, Update};
use crate::navigation::Page;
use crate::runtime::{background, compute};
use crate::server_settings::ServerSettingsPage;
use crate::source_engine::Engine;
use crate::source_import::{Answer, Event, Failure, Fields, Matching, Outcome, Overwrite, Plan, Question, SourceJob};
use crate::store::{self, Change, Load};
use crate::ui_int::to_ui;
use crate::{
    AppWindow, ServerSettingsTab, SourceCandidateRow, SourceFields, SourcePluginRow, SourceResultRow, SourceSerieRow,
    SourcesData, collate, notices,
};

/// The most series listed for picking at once: the filter finds the others.
const MAX_SHOWN: usize = 300;
/// The value of `SourcesData.scope` for the series picked by hand.
const PICKED: i32 = 3;
/// Of the covers of a question, in logical pixels: as `PickRow` shows them.
const COVER_SIZE: (f32, f32) = (40.0, 56.0);
/// Of the poster of the serie asked about, in logical pixels: as `SourceQuestion` shows it.
const POSTER_SIZE: (f32, f32) = (80.0, 112.0);
/// The largest plugin file read.
const MAX_FILE: usize = 1 << 20;

#[derive(Default)]
pub struct Sources {
    run: ImportRun<SourceJob>,
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    /// By name.
    plugins: Load<Vec<SourcePluginDto>>,
    /// A plugin read from a file, and the one it replaces.
    pending: Option<(SourceDefinition, Option<i64>)>,
    confirm_delete: Option<i64>,
    /// The ids behind the names of the combo boxes.
    library_ids: Vec<i64>,
    categories: Load<Vec<UserCategoryDto>>,
    picked: HashSet<i64>,
    plugin_rows: Rc<VecModel<SourcePluginRow>>,
    serie_rows: Rc<VecModel<SourceSerieRow>>,
    candidate_rows: Rc<VecModel<SourceCandidateRow>>,
    result_rows: Rc<VecModel<SourceResultRow>>,
    /// The plugin of the import running, for the covers of its questions.
    engine: Option<Arc<Engine>>,
    /// Stops the covers of the question before.
    covers: Arc<AtomicBool>,
}

impl State {
    fn plugins(&self) -> &[SourcePluginDto] {
        self.plugins.value().map_or(&[], Vec::as_slice)
    }

    fn categories(&self) -> &[UserCategoryDto] {
        self.categories.value().map_or(&[], Vec::as_slice)
    }
}

fn int(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<SourcesData>();
    {
        let state = app.sources.state.borrow();
        data.set_plugins(ModelRc::from(state.plugin_rows.clone()));
        data.set_series(ModelRc::from(state.serie_rows.clone()));
        data.set_candidates(ModelRc::from(state.candidate_rows.clone()));
        data.set_results(ModelRc::from(state.result_rows.clone()));
    }
    let on = |work: fn(&Rc<App>)| bind!(app, |app| work(&app));
    data.on_import_file(on(import_file));
    data.on_confirm_import(on(confirm_import));
    data.on_cancel_import(on(|app| {
        app.sources.state.borrow_mut().pending = None;
        app.window().global::<SourcesData>().set_pending(false);
    }));
    data.on_start(on(start));
    data.on_plugin_selected(on(show_supported));
    data.on_cancel(on(cancel));
    data.on_skip(on(|app| answer(app, Answer::Skip)));
    data.on_delete_plugin(bind!(app, |app, id| {
        delete_plugin(&app, id.into());
    }));
    data.on_filter_series(bind!(app, |app, _| {
        show_series(&app);
    }));
    data.on_toggle_serie(bind!(app, |app, id, selected| {
        let rows = {
            let mut state = app.sources.state.borrow_mut();
            if selected {
                state.picked.insert(id.into());
            } else {
                state.picked.remove(&i64::from(id));
            }
            state.serie_rows.clone()
        };
        if let Some(index) = rows.iter().position(|row| row.id == id) {
            rows.set_row_data(
                index,
                SourceSerieRow {
                    selected,
                    ..rows.row_data(index).unwrap_or_default()
                },
            );
        }
        app.window()
            .global::<SourcesData>()
            .set_picked_count(int(app.sources.state.borrow().picked.len()));
    }));
    data.on_select_shown(bind!(app, |app, selected| {
        {
            let mut state = app.sources.state.borrow_mut();
            let shown: Vec<i64> = state.serie_rows.iter().map(|row| row.id.into()).collect();
            for id in shown {
                if selected {
                    state.picked.insert(id);
                } else {
                    state.picked.remove(&id);
                }
            }
        }
        show_series(&app);
    }));
    data.on_use_candidate(bind!(app, |app, id| {
        answer(&app, Answer::Use(id.to_string()));
    }));
    data.on_search(bind!(app, |app, query| {
        if !query.trim().is_empty() {
            answer(&app, Answer::Search(query.trim().to_owned()));
        }
    }));
}

/// Whether the tab is there: the owner's, with the `SourcePlugins` feature.
pub fn allowed(app: &Rc<App>) -> bool {
    app.role() == UserRole::Owner && app.store().feature(FeatureType::SourcePlugins)
}

/// Opens the tab with `series` picked for the import, in place of those picked before; the user starts it there.
pub fn open_with(app: &Rc<App>, series: HashSet<i64>) {
    app.sources.state.borrow_mut().picked = series;
    let window = app.window();
    let data = window.global::<SourcesData>();
    data.set_scope(PICKED);
    data.set_serie_filter(SharedString::default());
    app.open_page(Page::ServerSettings(ServerSettingsPage::on_tab(
        app,
        ServerSettingsTab::Sources,
    )));
}

/// Loads what the tab lists, when it is there. Called when the server settings page is shown.
pub fn opened(app: &Rc<App>) {
    if !allowed(app) {
        return;
    }
    app.store().ensure_series(app);
    app.store().ensure_libraries(app);
    load_plugins(app);
    load_categories(app);
    show_options(app);
}

/// Follows the store while the server settings page is shown.
pub fn changed(app: &Rc<App>, change: &Change) {
    if app.role() != UserRole::Owner {
        return;
    }
    let picking = app.window().global::<SourcesData>().get_scope() == PICKED;
    match change {
        Change::Resync | Change::Features => opened(app),
        Change::Catalog(_) => show_options(app),
        // The list of series to pick, only while shown.
        Change::SeriesLoaded | Change::SerieRemoved(_) | Change::Serie(_) if picking => show_series(app),
        _ => {}
    }
}

/// Stops a running import and forgets what was loaded: the session is over.
pub fn reset(app: &Rc<App>) {
    app.sources.run.reset();
    stop_covers(app);
    let mut state = app.sources.state.borrow_mut();
    *state = State {
        plugin_rows: state.plugin_rows.clone(),
        serie_rows: state.serie_rows.clone(),
        candidate_rows: state.candidate_rows.clone(),
        result_rows: state.result_rows.clone(),
        ..State::default()
    };
    state.plugin_rows.set_vec(Vec::new());
    state.serie_rows.set_vec(Vec::new());
    state.candidate_rows.set_vec(Vec::new());
    state.result_rows.set_vec(Vec::new());
    drop(state);
    let window = app.window();
    let data = window.global::<SourcesData>();
    data.set_pending(false);
    data.set_file_error(SharedString::default());
    data.set_running(false);
    data.set_started(false);
    data.set_asking(false);
    data.set_unsure(0);
    data.set_searching(false);
    data.set_question_poster(slint::Image::default());
    data.set_run_status(SharedString::default());
    data.set_serie_filter(SharedString::default());
    data.set_picked_count(0);
}

fn load_plugins(app: &Rc<App>) {
    store::load_own(
        app,
        app,
        |app| RefMut::map(app.sources.state.borrow_mut(), |state| &mut state.plugins),
        Load::refresh,
        |api| async move {
            let mut plugins = api.source_plugins().await?;
            plugins.sort_by(|a, b| collate::compare(&a.definition.name, &b.definition.name).then(a.id.cmp(&b.id)));
            Ok(plugins)
        },
        |app, _| {
            show_plugins_status(app);
            show_plugins(app);
        },
    );
    show_plugins_status(app);
}

fn show_plugins_status(app: &App) {
    let state = app.sources.state.borrow();
    let status = state
        .plugins
        .stage()
        .status(|plugins| if plugins.is_empty() { "NoSourcePlugins" } else { "" });
    app.window().global::<SourcesData>().set_plugins_status(status.into());
}

/// Without the permission, or when they cannot be loaded, no category is offered.
fn load_categories(app: &Rc<App>) {
    if !app.store().feature(FeatureType::UserCategories) {
        app.sources.state.borrow_mut().categories = Load::default();
        return;
    }
    store::load_own(
        app,
        app,
        |app| RefMut::map(app.sources.state.borrow_mut(), |state| &mut state.categories),
        Load::refresh,
        |api| async move { api.my_categories().await },
        |app, _| show_options(app),
    );
}

fn show_plugins(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<SourcesData>();
    let state = app.sources.state.borrow();
    let rows: Vec<SourcePluginRow> = state
        .plugins()
        .iter()
        .map(|plugin| SourcePluginRow {
            id: to_ui(plugin.id),
            name: plugin.definition.name.as_str().into(),
            version: i32::try_from(plugin.definition.version).unwrap_or(i32::MAX),
            description: plugin.definition.description.as_str().into(),
            hosts: plugin.definition.hosts.join(", ").into(),
            confirm_delete: state.confirm_delete == Some(plugin.id),
        })
        .collect();
    state.plugin_rows.set_vec(rows);
    let names: Vec<SharedString> = state
        .plugins()
        .iter()
        .map(|plugin| plugin.definition.name.as_str().into())
        .collect();
    let count = names.len();
    data.set_plugin_names(ModelRc::from(Rc::new(VecModel::from(names))));
    if usize::try_from(data.get_plugin_index()).map_or(true, |index| index >= count) {
        data.set_plugin_index(0);
    }
    drop(state);
    show_supported(app);
}

/// The fields the plugin can import that the server takes: no persons, banners, related nor similar series while
/// their feature is off.
fn supported(app: &Rc<App>, definition: &SourceDefinition) -> Fields {
    let store = app.store();
    let persons = store.feature(FeatureType::Persons);
    let related = store.feature(FeatureType::RelatedSeries);
    let mut fields = Fields::supported(definition);
    fields.persons &= persons;
    fields.person_details &= persons;
    fields.banner &= store.feature(FeatureType::Banners);
    fields.relations &= related;
    fields.similar &= related;
    fields
}

fn selected_plugin(app: &Rc<App>, data: &SourcesData) -> Option<SourcePluginDto> {
    let state = app.sources.state.borrow();
    usize::try_from(data.get_plugin_index())
        .ok()
        .and_then(|index| state.plugins().get(index).cloned())
}

/// The fields the plugin picked can import.
fn show_supported(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<SourcesData>();
    // The fields of a feature that is off are not shown at all.
    let store = app.store();
    let (persons, related) = (
        store.feature(FeatureType::Persons),
        store.feature(FeatureType::RelatedSeries),
    );
    data.set_shown(SourceFields {
        description: true,
        status: true,
        alternative_titles: true,
        tags: true,
        persons,
        person_details: persons,
        poster: true,
        banner: store.feature(FeatureType::Banners),
        relations: related,
        similar: related,
    });
    let fields = selected_plugin(app, &data).map_or_else(Fields::default, |plugin| supported(app, &plugin.definition));
    data.set_supported(SourceFields {
        description: fields.description,
        status: fields.status,
        alternative_titles: fields.alternative_titles,
        tags: fields.tags,
        persons: fields.persons,
        person_details: fields.person_details,
        poster: fields.poster,
        banner: fields.banner,
        relations: fields.relations,
        similar: fields.similar,
    });
}

/// The libraries and categories offered, and the series to pick.
fn show_options(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<SourcesData>();
    let mut libraries = app.store().libraries().unwrap_or_default();
    libraries.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    let names: Vec<SharedString> = libraries.iter().map(|library| library.name.as_str().into()).collect();
    data.set_library_names(ModelRc::from(Rc::new(VecModel::from(names))));
    let mut state = app.sources.state.borrow_mut();
    state.library_ids = libraries.iter().map(|library| library.id).collect();
    let names: Vec<SharedString> = state
        .categories()
        .iter()
        .map(|category| category.name.as_str().into())
        .collect();
    data.set_category_names(ModelRc::from(Rc::new(VecModel::from(names))));
    drop(state);
    let categories = app.store().feature(FeatureType::UserCategories);
    data.set_show_categories(categories);
    if !categories && data.get_scope() == 2 {
        data.set_scope(0);
    }
    show_series(app);
}

/// The series matching the filter, the picked ones first.
fn show_series(app: &Rc<App>) {
    let window = app.window();
    let data = window.global::<SourcesData>();
    let filter = data.get_serie_filter().to_lowercase();
    let mut series = app.store().series().unwrap_or_default();
    let state = app.sources.state.borrow();
    series.retain(|serie| filter.is_empty() || serie.title.to_lowercase().contains(filter.trim()));
    series.sort_by(|a, b| {
        let picked = |id| !state.picked.contains(id);
        picked(&a.id)
            .cmp(&picked(&b.id))
            .then_with(|| collate::compare(&a.title, &b.title))
            .then(a.id.cmp(&b.id))
    });
    data.set_series_matching(int(series.len()));
    let rows: Vec<SourceSerieRow> = series
        .iter()
        .take(MAX_SHOWN)
        .map(|serie| SourceSerieRow {
            id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            selected: state.picked.contains(&serie.id),
        })
        .collect();
    state.serie_rows.set_vec(rows);
    data.set_picked_count(int(state.picked.len()));
}

fn import_file(app: &Rc<App>) {
    let app = app.clone();
    App::spawn(async move {
        let file = rfd::AsyncFileDialog::new()
            .add_filter("JSON", &["json"])
            .pick_file()
            .await;
        let Some(file) = file else { return };
        let bytes = file.read().await;
        let window = app.window();
        let data = window.global::<SourcesData>();
        let read = if bytes.len() > MAX_FILE {
            Err(String::new())
        } else {
            String::from_utf8(bytes)
                .map_err(|_| String::new())
                .and_then(|text| SourceDefinition::parse(&text))
                // What the server cannot check.
                .and_then(|definition| Engine::new(definition.clone()).map(|_| definition))
        };
        match read {
            Ok(definition) => {
                let replaces = app
                    .sources
                    .state
                    .borrow()
                    .plugins()
                    .iter()
                    .find(|plugin| plugin.definition.key == definition.key)
                    .map(|plugin| plugin.id);
                data.set_file_error(SharedString::default());
                data.set_pending_name(definition.name.as_str().into());
                data.set_pending_description(definition.description.as_str().into());
                data.set_pending_hosts(definition.hosts.join(", ").into());
                data.set_pending_replaces(replaces.is_some());
                data.set_pending(true);
                app.sources.state.borrow_mut().pending = Some((definition, replaces));
            }
            Err(detail) => {
                tracing::warn!("a source plugin file was refused: {detail}");
                data.set_pending(false);
                data.set_file_error("SourcePluginUnreadable".into());
                data.set_file_error_detail(detail.into());
            }
        }
    });
}

fn confirm_import(app: &Rc<App>) {
    let Some(session) = app.session() else { return };
    let Some((definition, replaces)) = app.sources.state.borrow_mut().pending.take() else {
        return;
    };
    app.window().global::<SourcesData>().set_pending(false);
    let app = app.clone();
    App::spawn(async move {
        let call = |api: Arc<ManaxApi>| async move {
            match replaces {
                Some(id) => api.update_source_plugin(id, &definition).await,
                None => api.create_source_plugin(&definition).await.map(drop),
            }
        };
        let Some(result) = session.ask(call).await else { return };
        match result {
            Ok(()) => notices::show(
                &app,
                if replaces.is_some() {
                    "SourcePluginReplaced"
                } else {
                    "SourcePluginAdded"
                },
            ),
            Err(error) => {
                let key = session.failed(&error);
                notices::show(&app, &key);
            }
        }
        load_plugins(&app);
    });
}

/// Asks once, deletes on the second click.
fn delete_plugin(app: &Rc<App>, id: i64) {
    let confirmed = {
        let mut state = app.sources.state.borrow_mut();
        let confirmed = state.confirm_delete == Some(id);
        state.confirm_delete = (!confirmed).then_some(id);
        confirmed
    };
    show_plugins(app);
    if !confirmed {
        return;
    }
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session
            .ask(|api| async move { api.delete_source_plugin(id).await })
            .await
        else {
            return;
        };
        match result {
            Ok(()) => notices::show(&app, "SourcePluginDeleted"),
            Err(error) => {
                let key = session.failed(&error);
                notices::show(&app, &key);
            }
        }
        load_plugins(&app);
    });
}

/// The ids of the series the import covers, in the order of their titles.
fn chosen_series(app: &Rc<App>, data: &SourcesData) -> Vec<i64> {
    let mut series = app.store().series().unwrap_or_default();
    let state = app.sources.state.borrow();
    let index = |value: i32| usize::try_from(value).ok();
    match data.get_scope() {
        1 => {
            let library = index(data.get_library_index()).and_then(|index| state.library_ids.get(index));
            series.retain(|serie| library.is_some() && serie.library_id == library.copied());
        }
        2 => {
            let category = index(data.get_category_index()).and_then(|index| state.categories().get(index));
            series.retain(|serie| category.is_some_and(|category| category.serie_ids.contains(&serie.id)));
        }
        PICKED => series.retain(|serie| state.picked.contains(&serie.id)),
        _ => {}
    }
    series.sort_by(|a, b| collate::compare(&a.title, &b.title).then(a.id.cmp(&b.id)));
    series.iter().map(|serie| serie.id).collect()
}

fn start(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    let window = app.window();
    let data = window.global::<SourcesData>();
    if app.sources.run.running() {
        return;
    }
    let Some(plugin) = selected_plugin(app, &data) else {
        return;
    };
    let supported = supported(app, &plugin.definition);
    let engine = match Engine::new(plugin.definition) {
        Ok(engine) => Arc::new(engine),
        Err(error) => {
            tracing::warn!("source plugin {} cannot run: {error}", plugin.id);
            data.set_run_status("SourcePluginUnreadable".into());
            return;
        }
    };
    let fields = Fields {
        description: data.get_description(),
        status: data.get_status(),
        alternative_titles: data.get_alternative_titles(),
        tags: data.get_tags(),
        persons: data.get_persons(),
        poster: data.get_poster(),
        banner: data.get_banner(),
        relations: data.get_relations(),
        similar: data.get_similar(),
        person_details: data.get_persons() && data.get_person_details(),
    }
    .and(supported);
    if fields == Fields::default() {
        data.set_run_status("SourceNoFields".into());
        return;
    }
    let serie_ids = chosen_series(app, &data);
    if serie_ids.is_empty() {
        data.set_run_status("SourceNoSeries".into());
        return;
    }
    let plan = Plan {
        plugin_id: plugin.id,
        engine,
        serie_ids,
        fields,
        matching: match data.get_matching() {
            1 => Matching::AlwaysAsk,
            2 => Matching::Automatic,
            _ => Matching::AskWhenUnsure,
        },
        reuse_links: data.get_reuse_links(),
        only_missing: data.get_only_missing(),
        overwrite: match data.get_overwrite() {
            1 => Overwrite::Merge,
            2 => Overwrite::Replace,
            _ => Overwrite::FillEmpty,
        },
        create_missing: data.get_create_missing(),
    };
    data.set_run_status(SharedString::default());
    data.set_running(true);
    data.set_started(true);
    data.set_asking(false);
    data.set_unsure(0);
    data.set_done(0);
    data.set_total(int(plan.serie_ids.len()));
    data.set_updated(0);
    data.set_unchanged(0);
    data.set_not_found(0);
    data.set_skipped(0);
    data.set_failed(0);
    {
        let mut state = app.sources.state.borrow_mut();
        state.result_rows.set_vec(Vec::new());
        state.engine = Some(plan.engine.clone());
    }
    tracing::info!("starting an import from source plugin {}", plugin.id);
    let handler = app.clone();
    let Ok(pump) = app
        .sources
        .run
        .start(SourceJob { api, plan }, move |update| handle(&handler, update))
    else {
        return;
    };
    App::spawn(pump);
}

fn cancel(app: &Rc<App>) {
    // A question waiting is dropped: the import stops.
    app.sources.run.cancel();
    close_question(app);
}

fn answer(app: &Rc<App>, answer: Answer) {
    // A search leads to the same question again: it stays open meanwhile.
    let searches = matches!(answer, Answer::Search(_));
    if !app.sources.run.answer(answer) {
        return;
    }
    if searches {
        stop_covers(app);
        app.window().global::<SourcesData>().set_searching(true);
    } else {
        let window = app.window();
        let data = window.global::<SourcesData>();
        data.set_unsure((data.get_unsure() - 1).max(0));
        close_question(app);
    }
}

fn close_question(app: &Rc<App>) {
    stop_covers(app);
    let window = app.window();
    let data = window.global::<SourcesData>();
    data.set_asking(false);
    data.set_searching(false);
    data.set_question_poster(slint::Image::default());
}

/// Loads no more covers of the question shown.
fn stop_covers(app: &Rc<App>) {
    let covers = std::mem::take(&mut app.sources.state.borrow_mut().covers);
    covers.store(true, Ordering::Relaxed);
}

/// Loads the poster the serie asked about has on the server. The one shown stays meanwhile: only a search asks about the
/// same serie again, any other answer clears it.
fn load_poster(app: &Rc<App>, serie_id: i64) {
    let stopped = app.sources.state.borrow().covers.clone();
    let window = app.window().as_weak();
    let decode = Decode::cover(app, POSTER_SIZE);
    artwork::fetch(
        app,
        Picture::Poster(serie_id),
        decode,
        stopped.clone(),
        move |fetched| {
            // The question may be another one now.
            if let Fetched::Loaded(poster) = fetched
                && !stopped.load(Ordering::Relaxed)
                && let Some(window) = window.upgrade()
            {
                window.global::<SourcesData>().set_question_poster(poster);
            }
        },
    );
}

/// Loads the covers of the question into its rows, one after the other at the pace of the source.
fn load_covers(app: &Rc<App>, urls: Vec<(usize, String)>) {
    let (rows, engine, stopped) = {
        let state = app.sources.state.borrow();
        let Some(engine) = state.engine.clone() else { return };
        (state.candidate_rows.clone(), engine, state.covers.clone())
    };
    let decode = Decode::cover(app, COVER_SIZE);
    App::spawn(async move {
        for (index, url) in urls {
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let engine = engine.clone();
            let bytes = match background(async move { engine.image(&url).await }).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!("a cover could not be loaded: {}", error.key());
                    continue;
                }
            };
            let Ok(pixels) = compute(move || decode.read(&bytes)).await else {
                continue;
            };
            // The rows may be those of another question now.
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            if let Some(row) = rows.row_data(index) {
                rows.set_row_data(
                    index,
                    SourceCandidateRow {
                        poster: pixels.into_image(),
                        ..row
                    },
                );
            }
        }
    });
}

fn ask(app: &Rc<App>, question: Question) {
    stop_covers(app);
    let window = app.window();
    let data = window.global::<SourcesData>();
    let rows: Vec<SourceCandidateRow> = question
        .candidates
        .iter()
        .map(|candidate| {
            let details: Vec<&str> = std::iter::once(&candidate.year)
                .chain(&candidate.alternative_titles)
                .map(String::as_str)
                .filter(|detail| !detail.is_empty())
                .collect();
            SourceCandidateRow {
                id: candidate.id.as_str().into(),
                title: candidate.title.as_str().into(),
                details: details.join(" · ").into(),
                same_name: question.same_name.contains(&candidate.id),
                ..Default::default()
            }
        })
        .collect();
    // The first of the same name is picked at first, else the first.
    let picked = rows.iter().find(|row| row.same_name).or(rows.first());
    data.set_picked(picked.map(|row| row.id.clone()).unwrap_or_default());
    data.set_question_title(question.serie_title.as_str().into());
    data.set_question_query(question.query.as_str().into());
    data.set_question_error(question.error.unwrap_or_default().into());
    app.sources.state.borrow().candidate_rows.set_vec(rows);
    data.set_searching(false);
    data.set_asking(true);
    load_poster(app, question.serie_id);
    let urls = question.candidates.into_iter().enumerate();
    load_covers(
        app,
        urls.filter_map(|(index, found)| Some((index, found.poster?))).collect(),
    );
}

fn handle(app: &Rc<App>, update: Update<SourceJob>) {
    let window = app.window();
    let data = window.global::<SourcesData>();
    match update {
        Update::Question(question) => ask(app, question),
        Update::Event(event) => handle_event(app, &data, event),
        Update::Finished(result) => {
            data.set_running(false);
            close_question(app);
            app.sources.state.borrow_mut().engine = None;
            match result {
                Ok(()) => {
                    tracing::info!("the import finished");
                    notices::show(app, "SourceImportFinished");
                }
                Err(Failure::Cancelled) => tracing::info!("the import was cancelled"),
                Err(Failure::Load(key)) => {
                    tracing::warn!("the import could not start: {key}");
                    data.set_run_status(key.into());
                    notices::show(app, "SourceImportFailed");
                }
            }
        }
    }
}

fn handle_event(app: &Rc<App>, data: &SourcesData, event: Event) {
    match event {
        Event::Progress { done, total } => {
            data.set_done(int(done));
            data.set_total(int(total));
        }
        Event::Unsure => data.set_unsure(data.get_unsure() + 1),
        Event::Serie { title, outcome } => {
            let row = |outcome: &str, error: &str| SourceResultRow {
                title: title.as_str().into(),
                outcome: outcome.into(),
                error: error.into(),
            };
            let shown = match &outcome {
                Outcome::Updated => {
                    data.set_updated(data.get_updated() + 1);
                    None
                }
                Outcome::Unchanged => {
                    data.set_unchanged(data.get_unchanged() + 1);
                    None
                }
                Outcome::NotFound => {
                    data.set_not_found(data.get_not_found() + 1);
                    Some(row("NotFound", ""))
                }
                Outcome::Skipped => {
                    data.set_skipped(data.get_skipped() + 1);
                    Some(row("Skipped", ""))
                }
                Outcome::Failed(key) => {
                    data.set_failed(data.get_failed() + 1);
                    Some(row("Failed", key))
                }
            };
            data.set_done(data.get_done() + 1);
            if let Some(row) = shown {
                app.sources.state.borrow().result_rows.push(row);
            }
        }
    }
}
