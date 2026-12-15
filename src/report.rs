//! Reporting an issue of a chapter or a serie: one problem is picked among the
//! ones the server offers. The server refuses the same problem twice from one user.

use std::cell::RefCell;
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::issue::{IssueChapterReportedCreateDto, IssueReportedTypeDto, IssueSerieReportedCreateDto};
use manax_library::dto::permission::Permission;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::App;
use crate::popup::{self, Form, Popup};
use crate::store::Change;
use crate::ui_int::{to_ui, ui_index};
use crate::{PopupData, PopupKind, notices};

/// Whether the user may report issues: the problems are listed with `ReadAllIssues`.
pub fn allowed(app: &App) -> bool {
    let store = app.store();
    store.feature(FeatureType::ReportedIssues)
        && store.can(Permission::WriteIssues)
        && store.can(Permission::ReadAllIssues)
}

/// What the open report popup offers.
struct Report {
    chapter: bool,
    popup: RefCell<Weak<Popup>>,
    /// The id of each problem offered, in the order shown.
    problems: RefCell<Vec<i64>>,
}

pub fn chapter(app: &Rc<App>, chapter_id: i64) {
    open(app, true, move |api, problem| async move {
        let issue = IssueChapterReportedCreateDto {
            chapter_id,
            problem_id: problem,
        };
        api.report_chapter_issue(&issue).await.map(drop)
    });
}

pub fn serie(app: &Rc<App>, serie_id: i64) {
    open(app, false, move |api, problem| async move {
        let issue = IssueSerieReportedCreateDto {
            serie_id,
            problem_id: problem,
        };
        api.report_serie_issue(&issue).await.map(drop)
    });
}

fn open<F>(app: &Rc<App>, chapter: bool, send: impl Fn(Arc<ManaxApi>, i64) -> F + 'static)
where
    F: Future<Output = Result<(), ApiError>> + Send + 'static,
{
    let report = Rc::new(Report {
        chapter,
        popup: RefCell::default(),
        problems: RefCell::default(),
    });
    let kind = if chapter {
        PopupKind::ReportChapterIssue
    } else {
        PopupKind::ReportSerieIssue
    };
    let ids = report.clone();
    let popup = Popup::new(kind, move |api, form| {
        let problem = form.problem.and_then(|index| ids.problems.borrow().get(index).copied());
        let sent = problem.map(|problem| send(api, problem));
        async move {
            match sent {
                Some(sent) => sent.await,
                None => Ok(()),
            }
        }
    })
    .then(|app| notices::show(app, "IssueReported"));
    let popup = popup::open(app, popup, Form::default());
    *report.popup.borrow_mut() = Rc::downgrade(&popup);
    app.store().ensure_problems(app);
    app.store().subscribe(&report, changed);
    offer(app, &report);
}

fn changed(app: &Rc<App>, report: &Rc<Report>, change: &Change) {
    if matches!(change, Change::Issues | Change::Resync) {
        app.store().ensure_problems(app);
        offer(app, report);
    }
}

/// Shows the problems the store has, choosing the first when none is chosen.
fn offer(app: &Rc<App>, report: &Rc<Report>) {
    let Some(popup) = report.popup.borrow().upgrade() else {
        return;
    };
    if !popup::is_open(app, &popup) {
        return;
    }
    let store = app.store();
    let problems: Option<Vec<IssueReportedTypeDto>> = if report.chapter {
        store.chapter_problems()
    } else {
        store.serie_problems()
    };
    let Some(mut problems) = problems else { return };
    problems.sort_by_key(|problem| problem.id);
    let window = app.window();
    let data = window.global::<PopupData>();
    let chosen = report
        .problems
        .borrow()
        .get(ui_index(data.get_problem()).unwrap_or(usize::MAX))
        .copied();
    let names: Vec<slint::SharedString> = problems.iter().map(|problem| problem.name.as_str().into()).collect();
    *report.problems.borrow_mut() = problems.iter().map(|problem| problem.id).collect();
    let index = chosen
        .and_then(|id| problems.iter().position(|problem| problem.id == id))
        .or(if problems.is_empty() { None } else { Some(0) });
    data.set_problems(ModelRc::from(Rc::new(VecModel::from(names))));
    data.set_problem(index.map_or(-1, to_ui));
    popup::revalidate(app);
}
