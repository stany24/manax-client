//! The auto upload tab: starts [the run](super), shows what it tells and has the user answer what it asks. The run goes
//! on when the page is left, and is not asked about over another page: what it would have asked stays undone.

use std::rc::Rc;

use slint::{Model, SharedString};

use super::{Answer, Cause, Event, Failure, Problem, Question, Status, UploadJob};
use crate::app::App;
use crate::import_run::{Busy, Update};
use crate::navigation::Page;
use crate::serie_pick::{self, About};
use crate::session::Session;
use crate::ui_int::to_ui;
use crate::upload::{self, UploadPage};
use crate::{AutoSerie, UploadError, cleanup_stats, conflict, split};

fn is_current(app: &App, page: &Rc<UploadPage>) -> bool {
    matches!(app.current_page(), Some(Page::Upload(current)) if Rc::ptr_eq(&current, page))
}

pub fn start(app: &Rc<App>, page: &Rc<UploadPage>) {
    let Some(session) = app.session() else { return };
    if page.busy.get() {
        return;
    }
    page.auto.series.set_vec(Vec::new());
    page.auto.errors.set_vec(Vec::new());
    page.auto.compressed.set((0, 0));
    page.auto.processed.set((0, 0));
    let job = UploadJob {
        api: session.api(),
        trash: app.trash.clone(),
        processing: app.local.upload.read(|settings| settings.processing_folder.clone()),
    };
    let sink = {
        let (app, page) = (app.clone(), page.clone());
        move |update| handle(&app, &page, &session, update)
    };
    match app.auto_upload.start(job, sink) {
        Ok(updates) => {
            page.busy.set(true);
            page.stats.close();
            cleanup_stats::show(app, page);
            App::spawn(updates);
        }
        // Started from a page left since.
        Err(Busy) => page.auto.errors.push(UploadError {
            key: "AlreadyRunning".into(),
            ..Default::default()
        }),
    }
    upload::show(app, page);
}

/// The session ends: the run stops after the chapter it is at, the other files stay in their folders.
pub fn reset(app: &App) {
    app.auto_upload.reset();
}

fn handle(app: &Rc<App>, page: &Rc<UploadPage>, session: &Session, update: Update<UploadJob>) {
    match update {
        Update::Event(event) => handle_event(app, page, session, event),
        Update::Question(question) => {
            let (app, page, session) = (app.clone(), page.clone(), session.clone());
            App::spawn(async move {
                let answer = ask(&app, &page, &session, question).await;
                // Else the question is not that of the run going on.
                if session.is_current() {
                    app.auto_upload.answer(answer);
                }
            });
            return;
        }
        Update::Finished(result) => {
            page.busy.set(false);
            if let Err(Failure::Problem(problem)) = result {
                page.auto.errors.push(shown(session, problem));
            }
        }
    }
    upload::show(app, page);
}

fn handle_event(app: &App, page: &UploadPage, session: &Session, event: Event) {
    let auto = &page.auto;
    let change = |row: usize, change: &dyn Fn(&mut AutoSerie)| {
        if let Some(mut serie) = auto.series.row_data(row) {
            change(&mut serie);
            auto.series.set_row_data(row, serie);
        }
    };
    match event {
        Event::Compressing(total) => auto.compressed.set((0, total)),
        Event::Compressed(problem) => {
            let (done, total) = auto.compressed.get();
            auto.compressed.set((done + 1, total));
            if let Some(problem) = problem {
                auto.errors.push(shown(session, problem));
            }
        }
        Event::Found(series) => auto.series.set_vec(
            series
                .iter()
                .map(|serie| AutoSerie {
                    name: serie.name.as_str().into(),
                    status: "Pending".into(),
                    total: to_ui(serie.chapters),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        ),
        Event::Linked { row, serie_id } => {
            let title = SharedString::from(serie_pick::title_of(app, serie_id));
            change(row, &|serie| serie.title = title.clone());
        }
        Event::Status { row, status } => change(row, &|serie| serie.status = status_key(status).into()),
        Event::Sent { row } => change(row, &|serie| serie.uploaded += 1),
        Event::Processed { done, total } => auto.processed.set((done, total)),
        Event::Problem(problem) => auto.errors.push(shown(session, problem)),
    }
}

/// As `AutoSerie` in `ui/upload.slint` names it.
fn status_key(status: Status) -> &'static str {
    match status {
        Status::WaitingForUser => "WaitingForUser",
        Status::Uploading => "Uploading",
        Status::Uploaded => "Uploaded",
        Status::Failed => "Failed",
        Status::Skipped => "Skipped",
    }
}

fn shown(session: &Session, problem: Problem) -> UploadError {
    let detail = match problem.cause {
        Cause::Unknown => String::new(),
        Cause::Local(reason) => reason,
        Cause::Server(error) => session.failed(&error),
    };
    UploadError {
        key: problem.key.into(),
        file: problem.file.into(),
        detail: detail.into(),
    }
}

/// Has the user answer, on the page alone.
async fn ask(app: &Rc<App>, page: &Rc<UploadPage>, session: &Session, question: Question) -> Answer {
    if !is_current(app, page) {
        return Answer::None;
    }
    match question {
        Question::Splits(splits) => {
            split::ask(app, splits).await;
            // The page may have been left instead of the popup closed.
            if is_current(app, page) {
                Answer::Settled
            } else {
                Answer::None
            }
        }
        Question::Serie {
            folder,
            chapters,
            first,
            last,
        } => {
            let asked = folder.clone();
            let candidates = session
                .ask(move |api| async move { api.serie_link_candidates(&asked, first).await })
                .await;
            let candidates = match candidates {
                Some(Ok(candidates)) => candidates,
                Some(Err(error)) => {
                    let problem = Problem {
                        key: "LoadCandidates",
                        file: folder.clone(),
                        cause: Cause::Server(error),
                    };
                    page.auto.errors.push(shown(session, problem));
                    Vec::new()
                }
                None => return Answer::None,
            };
            if !is_current(app, page) {
                return Answer::None;
            }
            let about = About::Folder { chapters, first, last };
            serie_pick::pick(app, &folder, about, candidates)
                .await
                .map_or(Answer::None, Answer::Serie)
        }
        Question::Conflict {
            name,
            file,
            serie_id,
            number,
        } => conflict::ask(app, page, session, name, &file, (serie_id, number))
            .await
            .map_or(Answer::None, Answer::Conflict),
    }
}
