//! The issues of the store, the problems that can be reported, and the chapters the issues are about.

use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::issue::{
    IssueChapterAutomaticDto, IssueChapterReportedDto, IssueReportedTypeDto, IssueSerieAutomaticDto,
    IssueSerieReportedDto,
};
use manax_library::dto::permission::Permission;

use super::Store;
use super::caches::{Caches, IssueList};
use super::changes::Change;
use super::resource::Stage;
use crate::app::App;

impl Store {
    pub fn automatic_chapter_issues(&self) -> Option<Vec<IssueChapterAutomaticDto>> {
        self.caches.borrow().automatic_chapter_issues.value().cloned()
    }

    pub fn automatic_serie_issues(&self) -> Option<Vec<IssueSerieAutomaticDto>> {
        self.caches.borrow().automatic_serie_issues.value().cloned()
    }

    pub fn reported_chapter_issues(&self) -> Option<Vec<IssueChapterReportedDto>> {
        self.caches.borrow().reported_chapter_issues.value().cloned()
    }

    pub fn reported_serie_issues(&self) -> Option<Vec<IssueSerieReportedDto>> {
        self.caches.borrow().reported_serie_issues.value().cloned()
    }

    /// The problems a chapter can be reported for, by id, once loaded.
    pub fn chapter_problems(&self) -> Option<Vec<IssueReportedTypeDto>> {
        self.caches.borrow().chapter_problems.value().cloned()
    }

    /// The problems a serie can be reported for, by id, once loaded.
    pub fn serie_problems(&self) -> Option<Vec<IssueReportedTypeDto>> {
        self.caches.borrow().serie_problems.value().cloned()
    }

    /// Where the issues and problems the features turn on stand, all together.
    pub fn issues_stage(&self) -> Stage<()> {
        self.caches.borrow().issues_stage()
    }

    /// The issues of the loaded lists.
    pub fn issue_count(&self) -> usize {
        let caches = self.caches.borrow();
        caches.automatic_chapter_issues.value().map_or(0, Vec::len)
            + caches.automatic_serie_issues.value().map_or(0, Vec::len)
            + caches.reported_chapter_issues.value().map_or(0, Vec::len)
            + caches.reported_serie_issues.value().map_or(0, Vec::len)
    }

    /// A chapter some chapter issue is about, once fetched.
    pub fn issue_chapter(&self, id: i64) -> Option<Rc<ChapterDto>> {
        self.caches.borrow().issue_chapters.get(&id)?.value().cloned()
    }

    /// Loads the issues the user may read, as the features allow, and the chapters they are about; `Issues` or
    /// `IssuesFailed` follows each. The features must be loaded first.
    pub fn ensure_issues(&self, app: &Rc<App>) {
        if !self.allows(Permission::ReadAllIssues) {
            return;
        }
        if self.feature(FeatureType::AutomaticIssues) {
            self.load_issues(
                app,
                false,
                |c| &mut c.automatic_chapter_issues,
                |api| async move { api.automatic_chapter_issues().await },
            );
            self.load_issues(
                app,
                false,
                |c| &mut c.automatic_serie_issues,
                |api| async move { api.automatic_serie_issues().await },
            );
        }
        if self.feature(FeatureType::ReportedIssues) {
            self.load_issues(
                app,
                false,
                |c| &mut c.reported_chapter_issues,
                |api| async move { api.reported_chapter_issues().await },
            );
            self.load_issues(
                app,
                false,
                |c| &mut c.reported_serie_issues,
                |api| async move { api.reported_serie_issues().await },
            );
            self.ensure_problems(app);
        }
        // Those that could not be had are asked again.
        self.fetch_issue_chapters(app);
    }

    /// Loads the problems a chapter or a serie can be reported for, when the user may read them and the feature is
    /// on; `Issues` follows each.
    pub fn ensure_problems(&self, app: &Rc<App>) {
        if !self.can(Permission::ReadAllIssues) || !self.feature(FeatureType::ReportedIssues) {
            return;
        }
        self.load_issues(
            app,
            false,
            |c| &mut c.chapter_problems,
            |api| async move { api.reported_chapter_issue_types().await },
        );
        self.load_issues(
            app,
            false,
            |c| &mut c.serie_problems,
            |api| async move { api.reported_serie_issue_types().await },
        );
    }

    pub(super) fn load_issues<T, F>(
        &self,
        app: &Rc<App>,
        reload: bool,
        list: fn(&mut Caches) -> &mut IssueList<T>,
        fetch: impl Fn(Arc<ManaxApi>) -> F + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<Vec<T>, ApiError>> + Send + 'static,
    {
        self.load(
            app,
            move |c| list(c).start(reload),
            fetch,
            move |c, result| list(c).finish(result),
            |app, failure| {
                let store = app.store();
                store.dispatch(app, &[failure.map_or(Change::Issues, Change::IssuesFailed)]);
                store.fetch_issue_chapters(app);
            },
        );
    }

    /// Fetches the chapters the chapter issues are about that are not known yet; `Issues` or `IssuesFailed` follows.
    pub(super) fn fetch_issue_chapters(&self, app: &Rc<App>) {
        // Marked only if `load` will fetch them.
        if app.api().is_none() {
            return;
        }
        let ids = self.caches.borrow_mut().start_issue_chapters();
        if ids.is_empty() {
            return;
        }
        let asked = ids.clone();
        self.load(
            app,
            |_| true,
            move |api| {
                let ids = ids.clone();
                async move { api.chapters(&ids).await }
            },
            move |c, result| c.finish_issue_chapters(&asked, result),
            |app, failure| {
                app.store()
                    .dispatch(app, &[failure.map_or(Change::Issues, Change::IssuesFailed)]);
            },
        );
    }
}
