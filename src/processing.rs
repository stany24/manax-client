//! Work on the processing folder: one at a time, from any page. What changes the folder takes it first
//! ([`Folder::take`], through `upload::hold`) and keeps the [`Held`] with the work itself, so the folder is free again
//! only when nothing touches it any more: after a panic, and after the end of the session that started it, too.
//!
//! The fetch and the auto cleanup are here as runs of [`crate::import_run`]; the auto upload, the merges and the saves
//! of the editor hold the folder as well.

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use manax_library::api::{ApiError, ManaxApi};
use tokio::sync::oneshot;

use crate::import_run::{Link, Runner};
use crate::runtime::try_compute;
use crate::{cleanup, fetch};

/// Who works on the processing folder, on the UI thread. `P` is the page that started the work.
pub struct Folder<P> {
    held: Rc<Cell<bool>>,
    holder: Rc<RefCell<Option<Rc<P>>>>,
}

impl<P> Default for Folder<P> {
    fn default() -> Self {
        Self {
            held: Rc::default(),
            holder: Rc::default(),
        }
    }
}

/// The folder is taken until this is dropped.
pub struct Held {
    _released: oneshot::Sender<()>,
}

#[cfg(test)]
impl Held {
    /// For work tested without a [`Folder`].
    pub fn alone() -> Self {
        Self {
            _released: oneshot::channel().0,
        }
    }
}

impl<P: 'static> Folder<P> {
    /// Takes the folder for work started from `page`; `None` while other work has it. The future ends once the folder is
    /// free again: it is what frees it, so it must be spawned.
    pub fn take(&self, page: &Rc<P>) -> Option<(Held, impl Future<Output = ()> + use<P>)> {
        if self.held.replace(true) {
            return None;
        }
        self.holder.replace(Some(page.clone()));
        let (released, free) = oneshot::channel();
        let (held, holder) = (self.held.clone(), self.holder.clone());
        let freed = async move {
            // Nothing is ever sent: the drop ends it.
            let _ = free.await;
            holder.take();
            held.set(false);
        };
        Some((Held { _released: released }, freed))
    }

    pub fn is_held(&self) -> bool {
        self.held.get()
    }

    /// The page whose work has the folder.
    pub fn holder(&self) -> Option<Rc<P>> {
        self.holder.borrow().clone()
    }

    /// The session ends: its page is not to be shown again. The folder stays taken until the work is over.
    pub fn forget_holder(&self) {
        self.holder.take();
    }
}

/// Moves what is in the source folders to the processing folder.
pub struct FetchJob {
    pub sources: Vec<PathBuf>,
    pub processing: PathBuf,
    pub folder: Held,
}

/// How many series of the source `row` are moved, of how many.
#[derive(Debug, PartialEq, Eq)]
pub struct Moved {
    pub row: usize,
    pub moved: usize,
    pub count: usize,
}

/// A source could not be moved whole; the others are.
#[derive(Debug, PartialEq, Eq)]
pub struct FetchFailed;

impl Runner for FetchJob {
    type Event = Moved;
    type Question = Infallible;
    type Answer = Infallible;
    type Failure = FetchFailed;

    async fn run(self, events: Link<Self>, _cancelled: Arc<AtomicBool>) -> Result<(), FetchFailed> {
        let work = move || {
            let _folder = self.folder;
            let mut result = Ok(());
            for (row, source) in self.sources.iter().enumerate() {
                let outcome = fetch::fetch(source, &self.processing, |moved, count| {
                    events.send(Moved { row, moved, count });
                });
                if let Err(error) = outcome {
                    tracing::warn!(%error, "fetching a source failed");
                    result = Err(FetchFailed);
                }
            }
            result
        };
        try_compute(work).await.unwrap_or(Err(FetchFailed))
    }
}

/// Cleans the processing folder with the settings of the server.
pub struct CleanupJob {
    pub api: Arc<ManaxApi>,
    pub processing: PathBuf,
    pub small_image_height: u32,
    pub formats_to_delete: Vec<String>,
    pub folder: Held,
}

#[derive(Debug)]
pub enum Cleaning {
    /// The settings are there: the files change from now on.
    Started,
    Step(cleanup::Event),
    Lasted(Duration),
}

#[derive(Debug)]
pub enum CleanupFailure {
    /// The settings could not be loaded: nothing was changed.
    Settings(ApiError),
    /// The work panicked.
    Stopped,
}

impl Runner for CleanupJob {
    type Event = Cleaning;
    type Question = Infallible;
    type Answer = Infallible;
    type Failure = CleanupFailure;

    async fn run(self, events: Link<Self>, _cancelled: Arc<AtomicBool>) -> Result<(), CleanupFailure> {
        let settings = self.api.server_settings().await.map_err(CleanupFailure::Settings)?;
        events.send(Cleaning::Started);
        let started = Instant::now();
        let steps = events.clone();
        let done = try_compute(move || {
            let _folder = self.folder;
            let options = cleanup::Options {
                processing: self.processing,
                settings,
                small_image_height: self.small_image_height,
                formats_to_delete: self.formats_to_delete,
            };
            cleanup::clean(&options, |event| steps.send(Cleaning::Step(event)));
        })
        .await;
        events.send(Cleaning::Lasted(started.elapsed()));
        done.ok_or(CleanupFailure::Stopped)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::poll_fn;
    use std::io::{Cursor, Write};
    use std::pin::pin;
    use std::task::Poll;

    use manax_library::dto::setting::SettingsDataDto;
    use serde_json::json;
    use tokio::runtime::Runtime;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::import_run::{ImportRun, Update};
    use crate::storage::TestFolder;
    use crate::test_server::{Stub, ok};

    /// Runs the job to its end.
    fn drive<R: Runner>(runtime: &Runtime, job: R) -> (Vec<R::Event>, Result<(), R::Failure>) {
        let run = ImportRun::default();
        let seen = Rc::new(RefCell::new((Vec::new(), None)));
        let sink = {
            let seen = seen.clone();
            move |update| match update {
                Update::Event(event) => seen.borrow_mut().0.push(event),
                Update::Question(_) => panic!("nothing is asked"),
                Update::Finished(result) => seen.borrow_mut().1 = Some(result),
            }
        };
        runtime.block_on(run.start(job, sink).unwrap_or_else(|_| panic!("already running")));
        let (events, result) = seen.take();
        (events, result.expect("the run ended"))
    }

    #[test]
    fn the_folder_is_taken_by_one_work_until_it_ends() {
        let folder = Folder::default();
        let (first, second) = (Rc::new(1), Rc::new(2));
        let (held, freed) = folder.take(&first).expect("free");
        assert!(folder.is_held() && folder.take(&second).is_none());
        assert!(
            Rc::ptr_eq(&folder.holder().unwrap(), &first),
            "the refused one changes nothing"
        );

        Runtime::new().unwrap().block_on(async {
            let mut freed = pin!(freed);
            let waits = poll_fn(|context| Poll::Ready(freed.as_mut().poll(context).is_pending())).await;
            assert!(waits && folder.is_held());
            // As a panic of the work does.
            drop(held);
            freed.await;
        });
        assert!(!folder.is_held() && folder.holder().is_none());
        assert!(folder.take(&second).is_some());
    }

    #[test]
    fn the_end_of_a_session_forgets_the_page_but_not_the_work() {
        let folder = Folder::default();
        let page = Rc::new(());
        let _work = folder.take(&page).expect("free");
        folder.forget_holder();
        assert!(folder.holder().is_none());
        assert!(folder.is_held() && folder.take(&page).is_none());
    }

    #[test]
    fn a_source_that_fails_leaves_the_others_fetched() {
        let test = TestFolder::new();
        let processing = test.path().join("inside/processing");
        fs::create_dir_all(&processing).unwrap();
        fs::create_dir_all(test.path().join("source/Serie/1")).unwrap();
        let (events, result) = drive(
            &Runtime::new().unwrap(),
            FetchJob {
                // The first holds the processing folder itself.
                sources: vec![test.path().join("inside"), test.path().join("source")],
                processing: processing.clone(),
                folder: Held::alone(),
            },
        );
        assert_eq!(result, Err(FetchFailed));
        assert!(processing.join("Serie/1").is_dir());
        let last = Moved {
            row: 1,
            moved: 1,
            count: 1,
        };
        assert_eq!(events.last(), Some(&last));
    }

    /// A folder with one archive of one file, and the job cleaning it.
    fn cleanup(test: &TestFolder, runtime: &Runtime, stub: &Stub) -> CleanupJob {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("notes.txt", SimpleFileOptions::default()).unwrap();
        writer.write_all(b"text").unwrap();
        fs::create_dir_all(test.path().join("Serie")).unwrap();
        fs::write(test.path().join("Serie/1.cbz"), writer.finish().unwrap().into_inner()).unwrap();
        let api = Arc::new(ManaxApi::new(&stub.address).unwrap());
        runtime.block_on(api.login("owner", "password")).unwrap();
        CleanupJob {
            api,
            processing: test.path().to_path_buf(),
            small_image_height: 0,
            formats_to_delete: Vec::new(),
            folder: Held::alone(),
        }
    }

    /// Answers the sign-in, and the settings with `settings`.
    fn server(settings: impl Fn() -> crate::test_server::Reply + Send + 'static) -> Stub {
        Stub::start(move |request| match request.path.as_str() {
            "/api/auth/login" => ok(json!({
                "accessToken": "access", "refreshToken": "refresh",
                "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": "2026-01-01T00:00:00Z"}
            })),
            _ => settings(),
        })
    }

    #[test]
    fn a_cleanup_tells_its_steps_and_how_long_it_took() {
        let (test, runtime) = (TestFolder::new(), Runtime::new().unwrap());
        let stub = server(|| ok(serde_json::to_value(SettingsDataDto::default()).unwrap()));
        let (events, result) = drive(&runtime, cleanup(&test, &runtime, &stub));
        assert!(result.is_ok());
        assert!(matches!(events.first(), Some(Cleaning::Started)));
        assert!(matches!(events.last(), Some(Cleaning::Lasted(_))));
        let extracted =
            |event: &Cleaning| matches!(event, Cleaning::Step(cleanup::Event::Archives { done: 1, total: 1 }));
        assert!(events.iter().any(extracted), "{events:?}");
        assert!(!test.path().join("Serie/1.cbz").exists());
    }

    #[test]
    fn nothing_is_cleaned_without_the_settings() {
        let (test, runtime) = (TestFolder::new(), Runtime::new().unwrap());
        let stub = server(|| (500, b"null".to_vec()));
        let (events, result) = drive(&runtime, cleanup(&test, &runtime, &stub));
        assert!(matches!(result, Err(CleanupFailure::Settings(_))));
        assert!(events.is_empty());
        assert!(test.path().join("Serie/1.cbz").exists());
    }
}
