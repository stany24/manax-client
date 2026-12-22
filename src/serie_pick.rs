//! The popup picking the serie of an upload folder, which saves the link, and the links of the upload settings.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use manax_library::dto::permission::Permission;
use manax_library::dto::serie::{SerieCreateDto, SerieDto};
use manax_library::dto::serie_link::{SerieLinkCandidateDto, SerieLinkDto};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::sync::mpsc;

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Fetched, Picture};
use crate::popup::{self, Form, Popup};
use crate::ui_int::to_ui;
use crate::{PopupKind, SerieLinkRow, SerieOption, SeriePickData, UploadSettingsData, cleanup, collate, notices};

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

/// What `SeriePickData.picked` is for a new serie.
const NEW_SERIE: i32 = -2;

/// The serie picked: one that exists, or a new one of this title.
enum Choice {
    Existing(i64),
    New(String),
}

/// The serie an upload folder goes to.
struct PickForm {
    directory: String,
    about: About,
    candidates: Vec<SerieLinkCandidateDto>,
    /// Stops the posters of the search before.
    loading: RefCell<Arc<AtomicBool>>,
}

impl PickForm {
    /// The last part of the folder's path.
    fn folder_name(&self) -> String {
        Path::new(&self.directory)
            .file_name()
            .map(|name| name.to_string_lossy().trim().to_owned())
            .unwrap_or_default()
    }

    fn search(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<SeriePickData>();
        let typed = data.get_search().trim().to_owned();
        let title = if typed.is_empty() { self.folder_name() } else { typed };
        data.set_new_title(title.into());
        let canceled = Arc::new(AtomicBool::new(false));
        self.loading.replace(canceled.clone()).store(true, Ordering::Relaxed);
        show_options(app, &self.candidates, canceled);
    }
}

impl Form for Rc<PickForm> {
    type Value = Choice;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<SeriePickData>();
        data.set_folder(self.directory.as_str().into());
        data.set_can_create(app.store().can(Permission::WriteSeries));
        data.set_current(Default::default());
        match &self.about {
            About::Folder { chapters, first, last } => {
                let number = |number: &Option<u32>| number.map_or_else(|| "?".into(), |n| n.to_string());
                data.set_chapters(to_ui(*chapters));
                data.set_first_chapter(number(first).into());
                data.set_last_chapter(number(last).into());
            }
            About::Link(title) => data.set_current(title.as_str().into()),
        }
        data.set_search(Default::default());
        self.search(app);
        // The first candidate is picked at first.
        let first = data.get_options().row_data(0).map(|option| option.id);
        data.set_picked(first.unwrap_or(-1));

        let form = Rc::downgrade(self);
        data.on_search_edited(bind!(app, |app| {
            if let Some(form) = form.upgrade() {
                form.search(&app);
                popup::revalidate(&app);
            }
        }));
    }

    fn read(&self, app: &Rc<App>) -> Option<Choice> {
        let window = app.window();
        let data = window.global::<SeriePickData>();
        match data.get_picked() {
            NEW_SERIE => {
                let title = data.get_new_title().to_string();
                let offered = data.get_can_create() && matches!(self.about, About::Folder { .. });
                (offered && !title.is_empty()).then_some(Choice::New(title))
            }
            id if id >= 0 => Some(Choice::Existing(i64::from(id))),
            _ => None,
        }
    }
}

/// Asks which serie `directory` goes to and links it. `None` when skipped, or closed with the page.
pub async fn pick(app: &Rc<App>, directory: &str, about: About, candidates: Vec<SerieLinkCandidateDto>) -> Option<i64> {
    app.store().ensure_series(app);
    let (sender, mut picked) = mpsc::unbounded_channel();
    let form = Rc::new(PickForm {
        directory: directory.to_owned(),
        about,
        candidates,
        loading: RefCell::default(),
    });
    let linked = directory.to_owned();
    // The serie created by a try whose link failed: the next try links it rather than creating another.
    let created: Arc<Mutex<Option<(String, i64)>>> = Arc::default();
    // Cancelling drops the popup, and the sender with it.
    let popup = Popup::new(PopupKind::PickSerie, form, move |api, choice| {
        let (sender, directory, created) = (sender.clone(), linked.clone(), created.clone());
        async move {
            let serie_id = match choice {
                Choice::Existing(id) => id,
                Choice::New(title) => {
                    let earlier = created.lock().unwrap().clone();
                    match earlier {
                        Some((earlier, id)) if earlier == title => id,
                        _ => {
                            let id = api.create_serie(&SerieCreateDto { title: title.clone() }).await?;
                            *created.lock().unwrap() = Some((title, id));
                            id
                        }
                    }
                }
            };
            api.set_serie_link(&SerieLinkDto { directory, serie_id }).await?;
            let _ = sender.send(serie_id);
            Ok(())
        }
    });
    popup::open(app, popup);
    picked.recv().await
}

/// The series matching the search, else the candidates.
fn show_options(app: &Rc<App>, candidates: &[SerieLinkCandidateDto], canceled: Arc<AtomicBool>) {
    let window = app.window();
    let data = window.global::<SeriePickData>();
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
            id: to_ui(serie.id),
            title: serie.title.as_str().into(),
            matches_name: candidate.is_some_and(|c| c.matches_name),
            matches_chapter: candidate.is_some_and(|c| c.matches_chapter),
            last_chapter: candidate.and_then(|c| c.last_chapter).map_or(-1, to_ui),
            ..Default::default()
        })
        .collect();
    let picked = data.get_picked();
    if picked != NEW_SERIE && !options.iter().any(|option| option.id == picked) {
        data.set_picked(-1);
    }
    let options = Rc::new(VecModel::from(options));
    data.set_options(ModelRc::from(options.clone()));
    for (row, (serie, _)) in found.iter().enumerate() {
        let options = options.clone();
        artwork::fetch(
            app,
            Picture::Poster(serie.id),
            Decode::cover(app, POSTER_SIZE),
            canceled.clone(),
            move |fetched| {
                if let Fetched::Loaded(poster) = fetched
                    && let Some(mut option) = options.row_data(row)
                {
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
    data.on_change_link(bind!(app, |app, directory, serie_id| {
        change_link(&app, directory.into(), i64::from(serie_id));
    }));
    data.on_remove_link(bind!(app, |app, directory| {
        let Some(session) = app.session() else { return };
        let directory = String::from(directory);
        App::spawn(async move {
            let Some(result) = session
                .ask(|api| async move { api.delete_serie_link(&directory).await })
                .await
            else {
                return;
            };
            match result {
                Ok(()) => load_links(&app),
                Err(error) => notices::show(&app, &session.failed(&error)),
            }
        });
    }));
}

/// Fills the links of the upload settings.
pub fn load_links(app: &Rc<App>) {
    let window = app.window();
    window.global::<UploadSettingsData>().set_links(ModelRc::default());
    if !app.store().can(Permission::UploadChapter) {
        return;
    }
    let Some(session) = app.session() else { return };
    app.store().ensure_series(app);
    let app = app.clone();
    App::spawn(async move {
        let Some(result) = session.ask(|api| async move { api.serie_links().await }).await else {
            return;
        };
        match result {
            Ok(mut links) => {
                links.sort_by(|a, b| cleanup::natural_compare(a.directory.as_ref(), b.directory.as_ref()));
                let rows: Vec<SerieLinkRow> = links
                    .into_iter()
                    .map(|link| SerieLinkRow {
                        title: title_of(&app, link.serie_id).into(),
                        directory: link.directory.into(),
                        serie_id: to_ui(link.serie_id),
                    })
                    .collect();
                let window = app.window();
                window
                    .global::<UploadSettingsData>()
                    .set_links(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
            Err(error) => notices::show(&app, &session.failed(&error)),
        }
    });
}

fn change_link(app: &Rc<App>, directory: String, current: i64) {
    let Some(session) = app.session() else { return };
    let app = app.clone();
    App::spawn(async move {
        let asked = directory.clone();
        let answer = session.ask(|api| async move { api.serie_link_candidates(&asked, None).await });
        let Some(result) = answer.await else { return };
        let candidates = result.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not load the serie candidates");
            Vec::new()
        });
        let about = About::Link(title_of(&app, current));
        if pick(&app, &directory, about, candidates).await.is_some() {
            load_links(&app);
        }
    });
}
