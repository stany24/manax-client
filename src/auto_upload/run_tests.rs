//! The whole run against a stand-in for the Manax server, its questions answered by a script in place of the tab.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{Cursor, Write};
use std::rc::Rc;

use image::{DynamicImage, RgbImage};
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
use serde_json::{Value, json};
use zip::write::SimpleFileOptions;

use super::*;
use crate::import_run::{ImportRun, Update};
use crate::pictures::encode;
use crate::storage::TestFolder;
use crate::test_server::{Stub, done, ok, refused};

/// Runs the job to its end, `answer` standing for the user.
pub(super) async fn drive(
    job: UploadJob,
    mut answer: impl FnMut(Question) -> Answer,
) -> (Vec<Event>, Result<(), Failure>) {
    let run: Rc<ImportRun<UploadJob>> = Rc::default();
    let seen = Rc::new(RefCell::new((Vec::new(), None)));
    let sink = {
        let (run, seen) = (run.clone(), seen.clone());
        move |update| match update {
            Update::Event(event) => seen.borrow_mut().0.push(event),
            Update::Question(question) => assert!(run.answer(answer(question))),
            Update::Finished(result) => seen.borrow_mut().1 = Some(result),
        }
    };
    run.start(job, sink).expect("not running").await;
    let (events, result) = seen.take();
    (events, result.expect("the run ended"))
}

/// A chapter of one page.
fn cbz() -> Vec<u8> {
    let page = DynamicImage::ImageRgb8(RgbImage::from_pixel(40, 200, [10; 3].into()));
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("1.webp", stored).unwrap();
    writer
        .write_all(&encode(&page, ImageFormat::Webp, 80).unwrap())
        .unwrap();
    writer.finish().unwrap().into_inner()
}

/// Links the folder "Linked" to serie 7, and has the chapters 4 and 5 of every serie. `sent` is told of each new chapter.
fn manax(mut sent: impl FnMut() + Send + 'static) -> Stub {
    let mut held = HashSet::from(["4".to_owned(), "5".to_owned()]);
    Stub::start(move |request| match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/auth/login") => ok(json!({
            "accessToken": "access", "refreshToken": "refresh",
            "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": "2026-01-01T00:00:00Z"}
        })),
        ("GET", "/api/settings") => ok(serde_json::to_value(SettingsDataDto::default()).unwrap()),
        ("GET", "/api/serie-links") => ok(json!([{"directory": "Linked", "serieId": 7}])),
        ("POST", "/api/chapters") if !held.insert(request.field("Number")) => refused(ErrorCode::ChapterAlreadyExists),
        ("POST", "/api/chapters") => {
            sent();
            done()
        }
        _ => (500, Value::Null.to_string().into_bytes()),
    })
}

struct Setup {
    runtime: tokio::runtime::Runtime,
    test: TestFolder,
    stub: Stub,
}

impl Setup {
    /// A processing folder with these files.
    fn new(stub: Stub, files: &[&str]) -> Self {
        let test = TestFolder::new();
        for file in files {
            let file = test.path().join("processing").join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, cbz()).unwrap();
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        Self { runtime, test, stub }
    }

    fn job(&self) -> UploadJob {
        let api = Arc::new(ManaxApi::new(&self.stub.address).unwrap());
        self.runtime.block_on(api.login("owner", "password")).unwrap();
        UploadJob {
            api,
            trash: Arc::new(UploadTrash::new(self.test.path().join("trash"))),
            processing: self.test.path().join("processing"),
            folder: Held::alone(),
        }
    }

    fn run(&self, answer: impl FnMut(Question) -> Answer) -> (Vec<Event>, Result<(), Failure>) {
        self.runtime.block_on(drive(self.job(), answer))
    }

    /// The serie and number of each chapter the server was sent, in order.
    fn sent(&self) -> Vec<(String, String)> {
        let requests = self.stub.requests("POST", "/api/chapters");
        let fields = requests
            .iter()
            .map(|sent| (sent.field("SerieId"), sent.field("Number")));
        fields.collect()
    }

    fn has(&self, file: &str) -> bool {
        self.test.path().join("processing").join(file).exists()
    }
}

fn sent(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(serie, number): &(&str, &str)| ((*serie).to_owned(), (*number).to_owned());
    expected.iter().map(owned).collect()
}

/// The status each row ended with.
fn statuses(events: &[Event], rows: usize) -> Vec<Option<Status>> {
    let mut last = vec![None; rows];
    for event in events {
        if let Event::Status { row, status } = event {
            last[*row] = Some(*status);
        }
    }
    last
}

/// The last count told.
fn progress(events: &[Event]) -> Option<(usize, usize)> {
    events.iter().rev().find_map(|event| match event {
        Event::Processed { done, total } => Some((*done, *total)),
        _ => None,
    })
}

fn problems(events: &[Event]) -> Vec<(&'static str, &str)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Problem(problem) => Some((problem.key, problem.file.as_str())),
            _ => None,
        })
        .collect()
}

#[test]
fn linked_folders_are_sent_before_anything_is_asked_and_a_skipped_one_is_not_counted() {
    let setup = Setup::new(
        manax(|| {}),
        &[
            "Another/1.cbz",
            "Linked/2.cbz",
            "Linked/3.cbz",
            "Unknown/6.cbz",
            "Unknown/8.cbz",
        ],
    );
    let (events, result) = setup.run(|question| match question {
        Question::Serie { folder, .. } if folder == "Another" => {
            assert_eq!(setup.sent(), sent(&[("7", "2"), ("7", "3")]));
            Answer::Serie(9)
        }
        question => {
            let expected = Question::Serie {
                folder: "Unknown".to_owned(),
                chapters: 2,
                first: Some(6),
                last: Some(8),
            };
            assert_eq!(question, expected);
            Answer::None
        }
    });

    assert!(result.is_ok());
    assert_eq!(setup.sent(), sent(&[("7", "2"), ("7", "3"), ("9", "1")]));
    assert_eq!(
        statuses(&events, 3),
        [Status::Uploaded, Status::Uploaded, Status::Skipped].map(Some)
    );
    assert_eq!(progress(&events), Some((3, 3)));
    assert!(!setup.has("Linked") && !setup.has("Another"));
    assert!(setup.has("Unknown/6.cbz") && setup.has("Unknown/8.cbz"));
}

#[test]
fn a_taken_number_is_asked_about_last_and_again_while_the_one_given_is_taken_too() {
    let setup = Setup::new(manax(|| {}), &["Linked/4.cbz", "Linked/6.cbz"]);
    let mut asked = Vec::new();
    let (events, result) = setup.run(|question| {
        let Question::Conflict { name, number, .. } = question else {
            panic!("asked {question:?}");
        };
        assert_eq!(name, "Linked/4.cbz");
        asked.push(number);
        // 5 is taken as well.
        Answer::Conflict(conflict::Answer::Number(if asked.len() == 1 { 5 } else { 9 }))
    });

    assert!(result.is_ok());
    assert_eq!(asked, [Some(4), Some(5)]);
    assert_eq!(setup.sent(), sent(&[("7", "4"), ("7", "6"), ("7", "5"), ("7", "9")]));
    assert_eq!(statuses(&events, 1), [Some(Status::Uploaded)]);
    assert_eq!((progress(&events), problems(&events)), (Some((2, 2)), vec![]));
    assert!(!setup.has("Linked"));
}

#[test]
fn a_chapter_left_undecided_stays_in_its_folder_with_its_problem() {
    let setup = Setup::new(manax(|| {}), &["Linked/4.cbz", "Linked/6.cbz", "Linked/Extra.cbz"]);
    let (events, result) = setup.run(|_| Answer::None);

    assert!(result.is_ok());
    assert_eq!(
        problems(&events),
        [("Upload", "Linked/4.cbz"), ("NoChapterNumber", "Linked/Extra.cbz")]
    );
    assert_eq!(statuses(&events, 1), [Some(Status::Failed)]);
    assert_eq!(progress(&events), Some((3, 3)));
    assert!(setup.has("Linked/4.cbz") && setup.has("Linked/Extra.cbz") && !setup.has("Linked/6.cbz"));
}

#[test]
fn nothing_is_uploaded_while_the_splits_are_unanswered() {
    let setup = Setup::new(manax(|| {}), &["Linked/1.cbz"]);
    for part in ["Linked/Chapter 2.1", "Linked/Chapter 2.2"] {
        fs::create_dir_all(setup.test.path().join("processing").join(part)).unwrap();
    }
    let (events, result) = setup.run(|question| {
        assert!(matches!(question, Question::Splits(splits) if splits.len() == 1));
        Answer::None
    });

    assert!(result.is_ok() && events.is_empty());
    assert!(setup.sent().is_empty());
    assert!(setup.has("Linked/1.cbz") && setup.has("Linked/Chapter 2.1"));
}

#[test]
fn a_cancelled_run_ends_after_the_chapter_it_is_at() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel = cancelled.clone();
    let stub = manax(move || cancel.store(true, Ordering::Relaxed));
    let setup = Setup::new(stub, &["Linked/1.cbz", "Linked/2.cbz", "Linked/3.cbz"]);
    let (events, _tab) = Link::collecting();
    let result = setup.runtime.block_on(setup.job().run(events, cancelled));

    assert!(matches!(result, Err(Failure::Cancelled)));
    assert_eq!(setup.sent(), sent(&[("7", "1")]));
    assert!(!setup.has("Linked/1.cbz"));
    assert!(setup.has("Linked/2.cbz") && setup.has("Linked/3.cbz"));
}
