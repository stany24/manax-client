//! The popup picking the serie of an upload folder (C# `SerieLinkPickViewModel`), which saves the link, and the links
//! of the upload settings (C# `UploadSettingsViewModel`).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use manax_library::api::ApiError;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::serie_link::{SerieLinkCandidateDto, SerieLinkDto};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::sync::mpsc;

use crate::app::App;
use crate::popup::{self, Form, Popup};
use crate::posters::{self, Owner};
use crate::runtime::background;
use crate::{PopupData, PopupKind, SerieLinkRow, SerieOption, UploadSettingsData, cleanup, collate, notices};

const MAX_SEARCH_RESULTS: usize = 50;
const POSTER_SIZE: (f32, f32) = (40.0, 56.0);

/// What the popup says of the folder.
pub enum About {
    /// A folder to upload: its chapters and the first and last of their numbers.
    Folder {
        chapters: usize,
        first: Option<u32>,
        last: Option<u32>,
    },
    /// A link to re-point: the title of its serie.
    Link(String),
}

/// Asks which serie `directory` goes to and links it. `None` when skipped, or closed with the page.
pub async fn pick(app: &Rc<App>, directory: &str, about: About, candidates: Vec<SerieLinkCandidateDto>) -> Option<i64> {
    app.store().ensure_series(app);
    let (sender, mut picked) = mpsc::unbounded_channel();
    let linked = directory.to_owned();
    // Cancelling drops the popup, and the sender with it.
    let popup = Popup::new(PopupKind::PickSerie, move |api, form: Form| {
        let (sender, directory) = (sender.clone(), linked.clone());
        async move {
            let serie_id = form.serie.ok_or_else(|| ApiError::Decode("no serie picked".into()))?;
            api.set_serie_link(&SerieLinkDto { directory, serie_id }).await?;
            let _ = sender.send(serie_id);
            Ok(())
        }
    });

    let loading: RefCell<Arc<AtomicBool>> = RefCell::default();
    let candidates = Rc::new(candidates);
    let search = move |app: &Rc<App>| {
        loading.borrow().store(true, Ordering::Relaxed);
        let canceled = Arc::new(AtomicBool::new(false));
        loading.replace(canceled.clone());
        show_options(app, &candidates, canceled);
    };
    let popup = popup.on_search(search);
    popup::open(
        app,
        popup,
        Form {
            name: directory.to_owned(),
            ..Form::default()
        },
    );
    let window = app.window();
    let data = window.global::<PopupData>();
    match about {
        About::Folder { chapters, first, last } => {
            let number = |number: Option<u32>| number.map_or_else(|| "?".into(), |n| n.to_string());
            data.set_chapters(chapters as i32);
            data.set_first_chapter(number(first).into());
            data.set_last_chapter(number(last).into());
        }
        About::Link(title) => data.set_current(title.into()),
    }
    popup::search(app);
    // The first candidate is picked at first.
    let first = data.get_options().row_data(0).map(|option| option.id);
    data.set_picked(first.unwrap_or(-1));
    popup::revalidate(app);
    picked.recv().await
}

/// The series matching the search, else the candidates.
fn show_options(app: &Rc<App>, candidates: &[SerieLinkCandidateDto], canceled: Arc<AtomicBool>) {
    let window = app.window();
    let data = window.global::<PopupData>();
    let query = data.get_search().trim().to_owned();
    let found: Vec<(Rc<SerieDto>, Option<&SerieLinkCandidateDto>)> = if query.is_empty() {
        candidates
            .iter()
            .filter_map(|candidate| Some((app.store().serie(candidate.serie_id)?, Some(candidate))))
            .collect()
    } else {
        let mut series = app.store().series().unwrap_or_default();
        series.retain(|serie| matches(serie, &query));
        series.sort_by(|a, b| collate::compare(&a.title, &b.title));
        series
            .into_iter()
            .take(MAX_SEARCH_RESULTS)
            .map(|serie| (serie, None))
            .collect()
    };
    let options: Vec<SerieOption> = found
        .iter()
        .map(|(serie, candidate)| SerieOption {
            id: serie.id as i32,
            title: serie.title.as_str().into(),
            matches_name: candidate.is_some_and(|c| c.matches_name),
            matches_chapter: candidate.is_some_and(|c| c.matches_chapter),
            last_chapter: candidate.and_then(|c| c.last_chapter).map_or(-1, |n| n as i32),
            ..Default::default()
        })
        .collect();
    if !options.iter().any(|option| option.id == data.get_picked()) {
        data.set_picked(-1);
    }
    let options = Rc::new(VecModel::from(options));
    data.set_options(ModelRc::from(options.clone()));
    for (row, (serie, _)) in found.iter().enumerate() {
        let options = options.clone();
        posters::fetch(
            app,
            Owner::Serie(serie.id),
            POSTER_SIZE,
            canceled.clone(),
            move |poster| {
                if let Some(mut option) = options.row_data(row) {
                    option.poster = poster;
                    options.set_row_data(row, option);
                }
            },
        );
    }
}

fn matches(serie: &SerieDto, query: &str) -> bool {
    collate::contains(&serie.title, query)
        || serie
            .alternative_titles
            .iter()
            .any(|title| collate::contains(&title.name, query))
}

/// The title of a serie, its id while it is not loaded or visible.
pub fn title_of(app: &App, serie_id: i64) -> String {
    app.store()
        .serie(serie_id)
        .map_or_else(|| format!("#{serie_id}"), |serie| serie.title.clone())
}

pub fn attach_links(app: &Rc<App>, data: UploadSettingsData) {
    let weak = Rc::downgrade(app);
    data.on_change_link(move |directory, serie_id| {
        let Some(app) = weak.upgrade() else { return };
        change_link(&app, directory.into(), i64::from(serie_id));
    });
    let weak = Rc::downgrade(app);
    data.on_remove_link(move |directory| {
        let Some(app) = weak.upgrade() else { return };
        let Some(api) = app.api() else { return };
        let directory = String::from(directory);
        App::spawn(async move {
            match background(async move { api.delete_serie_link(&directory).await }).await {
                Ok(()) => load_links(&app),
                Err(error) => notices::show(&app, &app.failed(&error)),
            }
        });
    });
}

/// Fills the links of the upload settings.
pub fn load_links(app: &Rc<App>) {
    let window = app.window();
    window.global::<UploadSettingsData>().set_links(ModelRc::default());
    if !app.store().can(Permission::UploadChapter) {
        return;
    }
    let Some(api) = app.api() else { return };
    app.store().ensure_series(app);
    let app = app.clone();
    App::spawn(async move {
        match background(async move { api.serie_links().await }).await {
            Ok(mut links) => {
                links.sort_by(|a, b| cleanup::natural_compare(a.directory.as_ref(), b.directory.as_ref()));
                let rows: Vec<SerieLinkRow> = links
                    .into_iter()
                    .map(|link| SerieLinkRow {
                        title: title_of(&app, link.serie_id).into(),
                        directory: link.directory.into(),
                        serie_id: link.serie_id as i32,
                    })
                    .collect();
                let window = app.window();
                window
                    .global::<UploadSettingsData>()
                    .set_links(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
            Err(error) => notices::show(&app, &app.failed(&error)),
        }
    });
}

fn change_link(app: &Rc<App>, directory: String, current: i64) {
    let Some(api) = app.api() else { return };
    let app = app.clone();
    App::spawn(async move {
        let asked = directory.clone();
        let candidates = background(async move { api.serie_link_candidates(&asked, None).await })
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not load the serie candidates");
                Vec::new()
            });
        let about = About::Link(title_of(&app, current));
        if pick(&app, &directory, about, candidates).await.is_some() {
            load_links(&app);
        }
    });
}
