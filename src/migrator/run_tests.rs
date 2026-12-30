//! Whole migrations, against stand-ins for the Komga and Manax servers on the loopback.

use serde_json::{Value, json};

use super::*;
use crate::test_server::{Reply, Request, Stub, done, ok, refused};

const DATE: &str = "2026-12-09T10:20:30Z";

/// Two Komga series titled "One", told apart only by their folder, and one titled "Two".
fn komga() -> Stub {
    Stub::start(|request| {
        let serie = |id: &str, title: &str, metadata: Value, authors: Value| {
            let mut metadata = metadata;
            metadata["title"] = json!(title);
            json!({"id": id, "libraryId": "l1", "name": id, "metadata": metadata,
                   "booksMetadata": {"authors": authors}})
        };
        let book = |id: &str, serie: &str, number: i64, created: &str, progress: Value| {
            json!({"id": id, "seriesId": serie, "number": number, "name": format!("{id}.cbz"),
                   "metadata": {"title": id}, "sizeBytes": 10, "created": created,
                   "lastModified": created, "readProgress": progress})
        };
        let read = |page: i64| json!({"page": page, "completed": false, "readDate": DATE});
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v2/users/me") => ok(json!({"email": "me", "roles": ["ADMIN", "USER"]})),
            ("POST", "/api/v1/series/list?unpaged=true") => ok(json!({"content": [
                serie(
                    "s1",
                    "One",
                    json!({"summary": "First", "status": "ENDED", "tags": ["Action", " action ", "New", " "],
                           "alternateTitles": [{"label": "ja", "title": "Ichi"}]}),
                    json!([{"name": "Ann Writer", "role": "writer"}, {"name": "Old Hand", "role": "writer"}]),
                ),
                serie("s2", "One", json!({"summary": "Second"}), json!([])),
                serie("s3", "Two", json!({"status": "HIATUS"}), json!([])),
            ]})),
            ("POST", "/api/v1/books/list?unpaged=true") => ok(json!({"content": [
                book("b1", "s1", 1, "2020-01-02T00:00:00Z", read(3)),
                book("b2", "s1", 2, "2021-03-04T00:00:00Z", read(5)),
                book("b0", "s1", -1, "2019-01-01T00:00:00Z", Value::Null),
                book("again", "s2", 1, "2022-01-01T00:00:00Z", read(9)),
                book("b7", "s3", 1, "2023-01-01T00:00:00Z", Value::Null),
            ]})),
            ("GET", "/api/v1/series/s1/thumbnail") => (200, b"poster".to_vec()),
            ("GET", path) if path.ends_with("/thumbnail") => (404, Vec::new()),
            ("GET", path) if path.starts_with("/api/v1/books/") => (200, b"archive".to_vec()),
            _ => (500, Vec::new()),
        }
    })
}

/// A Manax server which already has the serie "Two" (id 20), its chapter 7, the tag "action" and the person
/// "Old Hand", and where chapter 2 of "One" is read to the end once uploaded. It keeps its settings to itself.
fn manax(mut refuse: impl FnMut(&Request) -> Option<Reply> + Send + 'static) -> Stub {
    // (serie, number); the id of a chapter is its place plus one.
    let mut chapters: Vec<(i64, u32)> = vec![(20, 7)];
    let mut series: Vec<(i64, String)> = vec![(20, "Two".to_owned())];
    let mut roles: Vec<String> = Vec::new();
    let mut persons: Vec<(String, String)> = vec![("Old".to_owned(), "Hand".to_owned())];
    let mut libraries: Vec<String> = Vec::new();
    let mut tags: Vec<String> = vec!["action".to_owned()];
    Stub::start(move |request| {
        if let Some(reply) = refuse(request) {
            return reply;
        }
        let ids = |count: usize| ok(json!((1..=count as i64).collect::<Vec<_>>()));
        let of_serie = |chapters: &[(i64, u32)], path: &str| -> Vec<(usize, u32)> {
            let serie: i64 = path.split('/').nth(3).unwrap().parse().unwrap();
            let all = chapters.iter().enumerate().filter(|(_, chapter)| chapter.0 == serie);
            all.map(|(index, chapter)| (index + 1, chapter.1)).collect()
        };
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/auth/login") => ok(json!({
                "accessToken": "access", "refreshToken": "refresh",
                "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": DATE}
            })),
            ("POST", "/api/libraries") => {
                libraries.push(request.json()["name"].as_str().unwrap().to_owned());
                ok(json!(libraries.len()))
            }
            ("GET", "/api/libraries") => ids(libraries.len()),
            ("GET", path) if path.starts_with("/api/libraries/") => {
                let id: usize = path.rsplit('/').next().unwrap().parse().unwrap();
                ok(json!({"id": id, "name": libraries[id - 1], "creation": DATE, "ageRatingId": null}))
            }
            ("GET", "/api/age-ratings") => ok(json!([
                {"id": 4, "name": "Adult", "value": 18}, {"id": 9, "name": "All", "value": 0}
            ])),
            ("POST", "/api/users") if request.json()["username"] == "there@x" => refused(ErrorCode::UserAlreadyExists),
            ("POST", "/api/users") => ok(json!(2)),
            ("POST", "/api/person-roles") => {
                roles.push(request.json()["name"].as_str().unwrap().to_owned());
                ok(json!(roles.len()))
            }
            ("GET", "/api/person-roles") => {
                let roles = roles.iter().enumerate();
                ok(roles.map(|(i, name)| json!({"id": i + 1, "name": name})).collect())
            }
            ("POST", "/api/persons") => {
                let person = request.json();
                let part = |key: &str| person[key].as_str().unwrap().to_owned();
                persons.push((part("firstName"), part("lastName")));
                ok(json!(persons.len()))
            }
            ("GET", "/api/persons") => {
                let persons = persons.iter().enumerate();
                ok(persons
                    .map(|(i, (first, last))| {
                        json!({"id": i + 1, "firstName": first, "lastName": last, "pseudonym": "", "description": ""})
                    })
                    .collect())
            }
            ("POST", "/api/tags") => {
                tags.push(request.json()["name"].as_str().unwrap().to_owned());
                ok(json!(tags.len()))
            }
            ("GET", "/api/tags") => ids(tags.len()),
            ("GET", path) if path.starts_with("/api/tags/") => {
                let id: usize = path.rsplit('/').next().unwrap().parse().unwrap();
                ok(json!({"id": id, "name": tags[id - 1], "colorArgb": -1, "ageRatingId": null}))
            }
            ("GET", "/api/series") => ok(json!(series.iter().map(|serie| serie.0).collect::<Vec<_>>())),
            ("POST", "/api/series/lookup") => ok(series
                .iter()
                .map(|(id, title)| {
                    json!({"id": id, "libraryId": null, "title": title, "description": "", "status": 0,
                           "creation": DATE, "lastModification": DATE, "ageRatingId": null,
                           "isAgeRatingManual": false, "relations": [], "similarSerieIds": [], "chapterCount": 0})
                })
                .collect()),
            ("POST", "/api/series") => {
                let id = 30 + series.len() as i64;
                series.push((id, request.json()["title"].as_str().unwrap().to_owned()));
                ok(json!(id))
            }
            ("PUT", path) if path.ends_with("/poster") => done(),
            ("PUT", path) if path.starts_with("/api/series/") => done(),
            ("GET", path) if path.ends_with("/chapter-numbers") => {
                let numbers: Vec<u32> = of_serie(&chapters, path).into_iter().map(|c| c.1).collect();
                ok(json!(numbers))
            }
            ("POST", "/api/chapters" | "/api/chapters/replacements") => {
                let chapter = (
                    request.field("SerieId").parse().unwrap(),
                    request.field("Number").parse().unwrap(),
                );
                if !chapters.contains(&chapter) {
                    chapters.push(chapter);
                }
                done()
            }
            ("PUT", "/api/chapters/titles") => done(),
            ("GET", "/api/chapters") => ids(chapters.len()),
            ("GET", path) if path.ends_with("/chapters") => {
                let ids: Vec<usize> = of_serie(&chapters, path).into_iter().map(|c| c.0).collect();
                ok(json!(ids))
            }
            ("POST", "/api/chapters/lookup") => ok(request
                .json()
                .as_array()
                .unwrap()
                .iter()
                .map(|id| {
                    let id = id.as_u64().unwrap() as usize;
                    let (serie_id, number) = chapters[id - 1];
                    json!({"id": id, "serieId": serie_id, "number": number, "title": null, "numberOfPages": 10,
                           "creation": DATE, "lastModification": DATE})
                })
                .collect()),
            ("GET", path) if path.ends_with("/reads") => ok(of_serie(&chapters, path)
                .into_iter()
                .filter(|(_, number)| *number == 2)
                .map(|(id, _)| json!({"chapterId": id, "page": 9, "date": DATE, "userId": 1}))
                .collect()),
            ("POST", "/api/me/reads") => done(),
            // The settings among others.
            _ => (403, Vec::new()),
        }
    })
}

fn user(email: &str, roles: &[&str]) -> UserMapping {
    UserMapping {
        user: User {
            id: email.to_owned(),
            email: email.to_owned(),
            roles: roles.iter().map(|role| (*role).to_owned()).collect(),
        },
        target: None,
    }
}

fn plan() -> Plan {
    Plan {
        libraries: vec![Library {
            id: "l1".to_owned(),
            name: "Manga".to_owned(),
        }],
        users: Vec::new(),
        concurrent_uploads: Some(2),
        override_existing_chapters: false,
        chapter_names: true,
        persons: true,
        specials: false,
        database: None,
    }
}

fn migrate(komga: &Stub, manax: &Stub, plan: Plan, cancelled: bool) -> (Outcome<()>, Vec<Event>) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let api = Arc::new(ManaxApi::new(&manax.address).unwrap());
        api.login("owner", "password").await.unwrap();
        let komga = Komga::connect(&komga.address, "me", "secret").await.unwrap();
        let (link, mut collected) = Link::collecting();
        let cancelled = Arc::new(AtomicBool::new(cancelled));
        let outcome = Migrator::new(api, komga, plan, link, cancelled).run().await;
        (outcome, collected.events())
    })
}

fn completed(events: &[Event]) -> Vec<(Step, usize)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Completed { step, total } => Some((*step, *total)),
            _ => None,
        })
        .collect()
}

fn failure_key(outcome: Outcome<()>) -> (&'static str, String, String) {
    match outcome {
        Err(Failure::Step(error)) => (error.key, error.first, error.second),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_komga_account_which_is_not_admin_is_refused() {
    let komga = Stub::start(|_| ok(json!({"email": "me", "roles": ["FILE_DOWNLOAD", "USER"]})));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let result = runtime.block_on(Komga::connect(&komga.address, "me", "secret"));
    assert!(result.err().unwrap().not_admin);
}

#[test]
fn a_migration_brings_over_what_the_server_lacks() {
    let komga = komga();
    let manax = manax(|_| None);
    let mut mapped = user("mapped@x", &[]);
    mapped.target = Some((5, "bob".to_owned()));
    let plan = Plan {
        users: vec![user("admin@x", &["ADMIN"]), user("there@x", &[]), mapped],
        ..plan()
    };

    let (outcome, events) = migrate(&komga, &manax, plan, false);
    outcome.unwrap();

    assert_eq!(
        completed(&events),
        [
            (Step::Libraries, 1),
            (Step::Users, 3),
            (Step::FetchingSeries, 3),
            (Step::FetchingChapters, 5),
            (Step::PersonRoles, 1),
            (Step::Persons, 2),
            (Step::Tags, 2),
            (Step::Series, 3),
            (Step::Chapters, 3),
            (Step::ChapterNames, 1),
            (Step::Reads, 3),
        ]
    );

    // Only the user the server took gets a password to hand out, the lowest age rating.
    let created: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            Event::UserCreated { username, .. } => Some(username.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(created, ["admin@x"]);
    let users: Vec<Value> = manax.requests("POST", "/api/users").iter().map(Request::json).collect();
    assert_eq!(users.len(), 2, "a mapped user is not created");
    assert_eq!((&users[0]["role"], &users[0]["ageRatingId"]), (&json!(2), &json!(9)));
    assert_eq!(users[1]["role"], json!(1));

    assert_eq!(manax.requests("POST", "/api/persons").len(), 1);
    assert_eq!(manax.requests("POST", "/api/persons")[0].json()["firstName"], "Ann");
    let tags = manax.requests("POST", "/api/tags");
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].json()["name"], "New");

    // "Two" was there; each Komga serie titled "One" becomes its own.
    let created = manax.requests("POST", "/api/series");
    assert_eq!(created.len(), 2);
    let updates: Vec<Value> = manax
        .requests("PUT", "/api/series/31")
        .iter()
        .map(Request::json)
        .collect();
    assert_eq!(updates.len(), 1);
    let first = &updates[0];
    assert_eq!(first["description"], "First");
    let second = manax.requests("PUT", "/api/series/32");
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].json()["description"], "Second", "in order");
    assert_eq!(first["libraryId"], 1);
    assert_eq!(first["status"], 1);
    assert_eq!(first["tagIds"], json!([1, 2]));
    assert_eq!(first["persons"].as_array().unwrap().len(), 2);
    assert_eq!(first["alternativeTitles"][0]["name"], "Ichi");
    assert!(first["creation"].as_str().unwrap().starts_with("2019-01-01"), "{first}");
    assert!(
        first["lastModification"].as_str().unwrap().starts_with("2021-03-04"),
        "{first}"
    );
    assert_eq!(manax.requests("PUT", "/api/series/20").len(), 1);
    assert_eq!(manax.requests("PUT", "/api/series/31/poster").len(), 1);

    let sizes: Vec<(&str, u64)> = events
        .iter()
        .filter_map(|event| match event {
            Event::Uploading { bytes } => Some(("all", *bytes)),
            Event::Uploaded { bytes } => Some(("one", *bytes)),
            _ => None,
        })
        .collect();
    assert_eq!(sizes, [("all", 30), ("one", 10), ("one", 10), ("one", 10)]);

    // Chapter 7 was there, and -1 is no number.
    let mut uploads: Vec<(String, String, String)> = manax
        .requests("POST", "/api/chapters")
        .iter()
        .map(|upload| (upload.field("SerieId"), upload.field("Number"), upload.field("Title")))
        .collect();
    uploads.sort();
    let sent = |serie: &str, number: &str, title: &str| (serie.to_owned(), number.to_owned(), title.to_owned());
    assert_eq!(
        uploads,
        [sent("31", "1", "b1"), sent("31", "2", "b2"), sent("32", "1", "again")]
    );
    assert!(komga.requests("GET", "/api/v1/books/b7/file").is_empty());

    // Chapter 2 is already read further in Manax; pages count from 0 there.
    let reads = manax.requests("POST", "/api/me/reads");
    let mut pages: Vec<Value> = reads.iter().map(|read| read.json()["page"].clone()).collect();
    pages.sort_by_key(Value::as_i64);
    assert_eq!(pages, [2, 8]);
}

#[test]
fn series_are_updated_as_they_are_created() {
    const SERIES: usize = 30;
    let komga = Stub::start(|request| match request.path.as_str() {
        "/api/v2/users/me" => ok(json!({"roles": ["ADMIN"]})),
        "/api/v1/series/list?unpaged=true" => {
            let series =
                (0..SERIES).map(|id| json!({"id": format!("s{id}"), "libraryId": "l1", "name": format!("{id}")}));
            ok(json!({"content": series.collect::<Vec<_>>()}))
        }
        "/api/v1/books/list?unpaged=true" => ok(json!({"content": []})),
        _ => (404, Vec::new()),
    });
    // How many series are created but not updated yet, at most.
    let ahead = Arc::new(std::sync::Mutex::new((0_usize, 0_usize)));
    let counted = ahead.clone();
    let manax = manax(move |request| {
        let mut ahead = counted.lock().unwrap();
        if request.method == "POST" && request.path == "/api/series" {
            ahead.0 += 1;
            ahead.1 = ahead.1.max(ahead.0);
        } else if request.method == "PUT" && request.path.starts_with("/api/series/") {
            ahead.0 -= 1;
        }
        None
    });

    let (outcome, events) = migrate(&komga, &manax, plan(), false);

    outcome.unwrap();
    assert!(completed(&events).contains(&(Step::Series, SERIES)));
    assert_eq!(manax.requests("POST", "/api/series").len(), SERIES);
    let (pending, most) = *ahead.lock().unwrap();
    assert_eq!(pending, 0);
    assert!(most <= MAX_CONCURRENT_SERIE_UPDATES, "{most} series created ahead");
}

#[test]
fn chapters_already_there_are_replaced_on_demand() {
    let manax = manax(|_| None);
    let plan = Plan {
        override_existing_chapters: true,
        persons: false,
        ..plan()
    };

    migrate(&komga(), &manax, plan, false).0.unwrap();

    let replaced = manax.requests("POST", "/api/chapters/replacements");
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].field("SerieId"), "20");
    assert_eq!(manax.requests("POST", "/api/chapters").len(), 3);
    // Without the feature, no person is read, created or credited.
    assert!(manax.requests("GET", "/api/persons").is_empty());
    assert!(manax.requests("POST", "/api/person-roles").is_empty());
    assert_eq!(manax.requests("PUT", "/api/series/31")[0].json()["persons"], json!([]));
}

/// Refuses nothing but answers that chapter 7 of "Two" has this title.
fn titled(title: Value) -> impl FnMut(&Request) -> Option<Reply> + Send + 'static {
    move |request| {
        let two = request.path == "/api/chapters/lookup" && request.json() == json!([1]);
        two.then(|| {
            ok(
                json!([{"id": 1, "serieId": 20, "number": 7, "title": title, "numberOfPages": 10,
                       "creation": DATE, "lastModification": DATE}]),
            )
        })
    }
}

/// The titles a migration changes on the chapter already there.
fn titles_set(title: Value, chapter_names: bool) -> Vec<Value> {
    let manax = manax(titled(title));
    let plan = Plan {
        chapter_names,
        ..plan()
    };
    migrate(&komga(), &manax, plan, false).0.unwrap();
    let sent = manax.requests("PUT", "/api/chapters/titles");
    sent.iter().map(Request::json).collect()
}

/// A cbz of one page.
fn cbz(page: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("1.webp", stored).unwrap();
    writer.write_all(page).unwrap();
    writer.finish().unwrap().into_inner()
}

#[test]
fn a_split_chapter_is_sent_as_one_with_its_reads() {
    let komga = Stub::start(|request| {
        let book = |id: &str, number: i64, progress: Value| {
            json!({"id": id, "seriesId": "s1", "number": number, "name": id, "metadata": {"title": id},
                   "media": {"pagesCount": 1}, "readProgress": progress})
        };
        let read = json!({"page": 1, "completed": true, "readDate": DATE});
        match request.path.as_str() {
            "/api/v2/users/me" => ok(json!({"roles": ["ADMIN"]})),
            "/api/v1/series/list?unpaged=true" => {
                ok(json!({"content": [{"id": "s1", "libraryId": "l1", "name": "Solo"}]}))
            }
            "/api/v1/books/list?unpaged=true" => ok(json!({"content": [
                book("0", 1, Value::Null), book("1.1", 2, read.clone()), book("1.2", 3, read)
            ]})),
            "/api/v1/books/1.1/file" => (200, cbz(b"first part")),
            "/api/v1/books/1.2/file" => (200, cbz(b"second part")),
            "/api/v1/books/0/file" => (200, cbz(b"zero")),
            _ => (404, Vec::new()),
        }
    });
    let manax = manax(|_| None);

    migrate(&komga, &manax, plan(), false).0.unwrap();

    let mut uploads = manax.requests("POST", "/api/chapters");
    uploads.sort_by_key(|upload| upload.field("Number"));
    let numbers: Vec<String> = uploads.iter().map(|upload| upload.field("Number")).collect();
    assert_eq!(numbers, ["0", "1"]);
    assert!(!uploads[1].has_field("Title"), "the file name of a part is no title");
    let at = |page: &[u8]| uploads[1].body.windows(page.len()).position(|bytes| bytes == page);
    assert!(at(b"first part").unwrap() < at(b"second part").unwrap());
    let reads = manax.requests("POST", "/api/me/reads");
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].json()["page"], 9, "finished");
}

/// The requests made for the special chapters of a serie with 1, 1.3 and 1.5, 1.5 being read, when the server has the
/// special chapters of these titles.
fn with_specials(there: &[&str], override_existing_chapters: bool) -> Stub {
    use manax_library::dto::chapter::FIRST_SPECIAL_ID;
    let komga = Stub::start(|request| {
        let book = |id: &str, number: i64, progress: Value| {
            json!({"id": id, "seriesId": "s1", "number": number, "name": id, "metadata": {"title": id},
                   "media": {"pagesCount": 1}, "created": DATE, "lastModified": DATE, "readProgress": progress})
        };
        let read = json!({"page": 1, "completed": true, "readDate": DATE});
        match request.path.as_str() {
            "/api/v2/users/me" => ok(json!({"roles": ["ADMIN"]})),
            "/api/v1/series/list?unpaged=true" => {
                ok(json!({"content": [{"id": "s1", "libraryId": "l1", "name": "Solo"}]}))
            }
            "/api/v1/books/list?unpaged=true" => ok(json!({"content": [
                book("1", 1, Value::Null), book("1.3", 2, Value::Null), book("1.5", 3, read)
            ]})),
            path if path.ends_with("/file") => (200, b"archive".to_vec()),
            _ => (404, Vec::new()),
        }
    });
    let mut specials: Vec<String> = there.iter().map(|title| (*title).to_owned()).collect();
    let manax = manax(move |request| match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/chapters/specials") => {
            specials.push(request.field("Title"));
            Some(done())
        }
        ("POST", path) if path.starts_with("/api/chapters/specials/") => Some(done()),
        ("GET", "/api/series/31/chapters") => {
            let ids: Vec<i64> = (FIRST_SPECIAL_ID..).take(specials.len()).collect();
            Some(ok(json!(ids)))
        }
        ("POST", "/api/chapters/lookup") => {
            let chapters = specials.iter().enumerate().map(|(position, title)| {
                json!({"id": FIRST_SPECIAL_ID + position as i64, "serieId": 31, "title": title, "numberOfPages": 10,
                       "special": {"after": 1, "position": position}, "creation": DATE, "lastModification": DATE})
            });
            Some(ok(chapters.collect()))
        }
        _ => None,
    });
    let plan = Plan {
        specials: true,
        override_existing_chapters,
        ..plan()
    };
    migrate(&komga, &manax, plan, false).0.unwrap();
    let reads = manax.requests("POST", "/api/me/reads");
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].json()["chapterId"], json!(FIRST_SPECIAL_ID + 1));
    manax
}

#[test]
fn a_decimal_chapter_is_sent_as_a_special_one() {
    let manax = with_specials(&[], false);

    let chapters = manax.requests("POST", "/api/chapters");
    assert_eq!(chapters.len(), 1);
    assert_eq!(chapters[0].field("Number"), "1");
    let specials = manax.requests("POST", "/api/chapters/specials");
    let sent: Vec<(String, String)> = specials.iter().map(|s| (s.field("After"), s.field("Title"))).collect();
    assert_eq!(
        sent,
        [("1".into(), "1.3".into()), ("1".into(), "1.5".into())],
        "in order"
    );
    let date = "2026-12-09T10:20:30+00:00";
    assert_eq!(specials[0].field("Creation"), date);
    assert_eq!(specials[0].field("LastModification"), date);
}

#[test]
fn a_special_chapter_already_there_is_not_sent_twice() {
    let kept = with_specials(&["1.3", "1.5"], false);
    assert!(kept.requests("POST", "/api/chapters/specials").is_empty());

    let replaced = with_specials(&["1.3", "1.5"], true);
    assert!(replaced.requests("POST", "/api/chapters/specials").is_empty());
    let id = manax_library::dto::chapter::FIRST_SPECIAL_ID;
    for id in [id, id + 1] {
        let path = format!("/api/chapters/specials/{id}/replacement");
        assert_eq!(replaced.requests("POST", &path).len(), 1);
    }
}

#[test]
fn chapters_already_there_get_or_lose_their_komga_name() {
    let none: [Value; 0] = [];
    assert_eq!(titles_set(Value::Null, true), [json!([{"id": 1, "title": "b7"}])]);
    assert_eq!(titles_set(json!("Mine"), true), none);
    assert_eq!(titles_set(json!("b7"), false), [json!([{"id": 1, "title": null}])]);
    assert_eq!(titles_set(json!("b7.cbz"), false), [json!([{"id": 1, "title": null}])]);
    assert_eq!(titles_set(json!("Mine"), false), none);
    assert_eq!(titles_set(Value::Null, false), none);
}

#[test]
fn without_names_the_chapters_are_sent_without_a_title() {
    let manax = manax(|_| None);
    let plan = Plan {
        chapter_names: false,
        override_existing_chapters: true,
        ..plan()
    };

    migrate(&komga(), &manax, plan, false).0.unwrap();

    let mut sent = manax.requests("POST", "/api/chapters");
    sent.extend(manax.requests("POST", "/api/chapters/replacements"));
    assert_eq!(sent.len(), 4);
    assert!(sent.iter().all(|upload| !upload.has_field("Title")));
    assert!(manax.requests("PUT", "/api/chapters/titles").is_empty());
}

#[test]
fn a_server_which_cannot_rename_still_gets_the_reads() {
    let manax = manax(|request| (request.path == "/api/chapters/titles").then(|| (405, Vec::new())));

    let (outcome, events) = migrate(&komga(), &manax, plan(), false);

    outcome.unwrap();
    let failed = events.iter().find_map(|event| match event {
        Event::Failed { step, error } => Some((*step, error.key)),
        _ => None,
    });
    assert_eq!(failed, Some((Step::ChapterNames, "ChapterNamesUnsupported")));
    assert!(completed(&events).contains(&(Step::Reads, 3)));
}

#[test]
fn a_chapter_refused_twice_fails_the_step_before_the_reads() {
    let manax = manax(|request| {
        let second = request.path == "/api/chapters" && request.field("Number") == "2";
        second.then(|| refused(ErrorCode::InvalidChapterData))
    });

    let (outcome, events) = migrate(&komga(), &manax, plan(), false);

    assert_eq!(failure_key(outcome), ("ChaptersFailed", "1".into(), "3".into()));
    // Once for chapter 1 of each serie, twice for chapter 2.
    assert_eq!(manax.requests("POST", "/api/chapters").len(), 4);
    assert!(manax.requests("POST", "/api/me/reads").is_empty());
    assert!(!completed(&events).iter().any(|(step, _)| *step == Step::Chapters));
}

#[test]
fn no_more_chapters_than_asked_for_are_on_their_way() {
    const CHAPTERS: usize = 12;
    // Adjusted, it starts at 4 and this is too short to try another.
    for (asked, allowed) in [(Some(2), 2), (None, 4)] {
        // How many chapters are downloaded but not sent yet, now and at most.
        let ahead = Arc::new(std::sync::Mutex::new((0_usize, 0_usize)));
        let downloaded = ahead.clone();
        let komga = Stub::start(move |request| match request.path.as_str() {
            "/api/v2/users/me" => ok(json!({"roles": ["ADMIN"]})),
            "/api/v1/series/list?unpaged=true" => {
                ok(json!({"content": [{"id": "s1", "libraryId": "l1", "name": "Solo"}]}))
            }
            "/api/v1/books/list?unpaged=true" => {
                let books = (1..=CHAPTERS)
                    .map(|n| json!({"id": format!("b{n}"), "seriesId": "s1", "number": n, "name": format!("{n}")}));
                ok(json!({"content": books.collect::<Vec<_>>()}))
            }
            "/api/v1/series/s1/thumbnail" => (404, Vec::new()),
            _ => {
                let mut ahead = downloaded.lock().unwrap();
                ahead.0 += 1;
                ahead.1 = ahead.1.max(ahead.0);
                (200, b"archive".to_vec())
            }
        });
        let sent = ahead.clone();
        let manax = manax(move |request| {
            if request.method == "POST" && request.path == "/api/chapters" {
                sent.lock().unwrap().0 -= 1;
            }
            None
        });
        let plan = Plan {
            concurrent_uploads: asked,
            ..plan()
        };

        let (outcome, events) = migrate(&komga, &manax, plan, false);

        outcome.unwrap();
        assert!(completed(&events).contains(&(Step::Chapters, CHAPTERS)));
        assert_eq!(manax.requests("POST", "/api/chapters").len(), CHAPTERS);
        let (pending, most) = *ahead.lock().unwrap();
        assert_eq!(pending, 0);
        assert!(most <= allowed, "{most} chapters at once, {asked:?} asked for");
    }
}

#[test]
fn a_chapter_already_there_counts_as_sent() {
    let manax = manax(|request| {
        let upload = request.method == "POST" && request.path == "/api/chapters";
        upload.then(|| refused(ErrorCode::ChapterAlreadyExists))
    });
    let plan = Plan {
        libraries: plan().libraries,
        concurrent_uploads: Some(0),
        ..plan()
    };
    let komga = Stub::start(|request| match request.path.as_str() {
        "/api/v2/users/me" => ok(json!({"roles": ["ADMIN"]})),
        "/api/v1/series/list?unpaged=true" => ok(json!({"content": [{"id": "s1", "libraryId": "l1", "name": "Solo"}]})),
        "/api/v1/books/list?unpaged=true" => ok(json!({"content": [{"id": "b1", "seriesId": "s1", "number": 1}]})),
        "/api/v1/series/s1/thumbnail" => (404, Vec::new()),
        _ => (200, b"archive".to_vec()),
    });

    let (outcome, events) = migrate(&komga, &manax, plan, false);

    outcome.unwrap();
    assert!(completed(&events).contains(&(Step::Chapters, 1)));
    assert_eq!(manax.requests("POST", "/api/chapters").len(), 1, "not sent again");
}

#[test]
fn a_server_without_a_save_point_says_so() {
    let manax = manax(|request| {
        let create = request.method == "POST" && request.path == "/api/series";
        create.then(|| refused(ErrorCode::NoSavePointAvailable))
    });

    let (outcome, _) = migrate(&komga(), &manax, plan(), false);

    assert_eq!(failure_key(outcome).0, "NoSavePoint");
}

#[test]
fn what_exists_is_not_a_failure_but_another_refusal_is() {
    let exists = manax(|request| {
        let create = request.method == "POST" && request.path == "/api/libraries";
        create.then(|| refused(ErrorCode::LibraryAlreadyExists))
    });
    let plan_of_libraries = plan();
    // The library the server says it has is not listed: the serie goes without one.
    migrate(&komga(), &exists, plan_of_libraries, false).0.unwrap();
    assert_eq!(
        exists.requests("PUT", "/api/series/31")[0].json()["libraryId"],
        Value::Null
    );

    let broken = manax(|request| {
        let create = request.method == "POST" && request.path == "/api/libraries";
        create.then(|| refused(ErrorCode::InvalidLibraryData))
    });
    let (outcome, _) = migrate(&komga(), &broken, plan(), false);
    assert_eq!(
        failure_key(outcome),
        ("LibraryFailed", "Manga".into(), "InvalidLibraryData".into())
    );
}

#[test]
fn a_cancelled_migration_changes_nothing() {
    let manax = manax(|_| None);

    let (outcome, _) = migrate(&komga(), &manax, plan(), true);

    assert!(matches!(outcome, Err(Failure::Cancelled)), "{outcome:?}");
    assert_eq!(manax.writes(), Vec::<String>::new());
}

#[test]
fn users_alone_ask_komga_for_nothing_else() {
    let komga = komga();
    let plan = Plan {
        libraries: Vec::new(),
        users: vec![user("new@x", &[])],
        ..plan()
    };

    let (outcome, events) = migrate(&komga, &manax(|_| None), plan, false);

    outcome.unwrap();
    assert_eq!(completed(&events), [(Step::Users, 1)]);
    assert_eq!(komga.count(), 1, "the sign-in");
}

#[test]
fn each_library_is_listed_in_one_request_within_the_session() {
    let komga = Stub::start_with_header("X-Auth-Token: opened\r\n", |request| {
        let library = || {
            request.json()["condition"]["libraryId"]["value"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        match request.path.as_str() {
            "/api/v2/users/me" => ok(json!({"roles": ["ADMIN"]})),
            "/api/v1/series/list?unpaged=true" => {
                let library = library();
                ok(json!({"content": [{"id": format!("s-{library}"), "libraryId": library, "name": library}]}))
            }
            "/api/v1/books/list?unpaged=true" => ok(json!({"content": [
                {"id": "b", "seriesId": format!("s-{}", library()), "number": -1}
            ]})),
            path if path.ends_with("/thumbnail") => (404, Vec::new()),
            _ => ok(json!({})),
        }
    });
    let library = |id: &str| Library {
        id: id.to_owned(),
        name: id.to_owned(),
    };
    let plan = Plan {
        libraries: vec![library("l1"), library("l2")],
        ..plan()
    };

    let (outcome, events) = migrate(&komga, &manax(|_| None), plan, false);

    outcome.unwrap();
    for step in [Step::FetchingSeries, Step::FetchingChapters] {
        assert!(completed(&events).contains(&(step, 2)));
        let reported: Vec<(usize, usize)> = events
            .iter()
            .filter_map(|event| match event {
                Event::Progress {
                    step: of,
                    current,
                    total,
                } if *of == step => Some((*current, *total)),
                _ => None,
            })
            .collect();
        assert_eq!(reported, [(0, 2), (1, 2)]);
    }
    let sign_in = &komga.requests("GET", "/api/v2/users/me")[0];
    assert_eq!(sign_in.header("x-auth-token"), Some(""), "asks for a session");
    let lists = komga.requests("POST", "/api/v1/books/list?unpaged=true");
    assert_eq!(lists.len(), 2);
    for request in lists
        .iter()
        .chain(&komga.requests("GET", "/api/v1/series/s-l2/thumbnail"))
    {
        assert_eq!(request.header("x-auth-token"), Some("opened"));
        assert!(
            request.header("authorization").is_some(),
            "for when the session is gone"
        );
    }
}

#[test]
fn the_database_gives_each_selected_user_their_reads() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("database.sqlite");
    // "there@x" exists already; the user of book b2 is not selected.
    komga_db::stand_in(
        &path,
        &["mapped@x", "there@x", "left@x"],
        &[
            ("b1", "mapped@x", 3, false),
            ("b2", "mapped@x", 5, false),
            ("b1", "there@x", 1, true),
            ("b2", "left@x", 1, true),
        ],
    );
    let manax = manax(|request| match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/users") => Some(ok(json!([8]))),
        ("GET", "/api/users/8") => Some(ok(
            json!({"id": 8, "username": "there@x", "role": 1, "ageRatingId": 9, "creation": DATE}),
        )),
        ("POST", "/api/users/5/reads" | "/api/users/8/reads") => Some(done()),
        _ => None,
    });
    let mut mapped = user("mapped@x", &[]);
    mapped.target = Some((5, "bob".to_owned()));
    let plan = Plan {
        users: vec![mapped, user("there@x", &[])],
        database: Some(path),
        ..plan()
    };

    let (outcome, events) = migrate(&komga(), &manax, plan, false);

    outcome.unwrap();
    assert!(completed(&events).contains(&(Step::Database, 3)));
    // Sorted: the chapters are uploaded at once, so their ids come in either order.
    let pages = |user: i64| -> Vec<u64> {
        let reads = manax.requests("POST", &format!("/api/users/{user}/reads"));
        let mut pages: Vec<u64> = reads.iter().map(|read| read.json()["page"].as_u64().unwrap()).collect();
        pages.sort_unstable();
        pages
    };
    // The server, not the client, leaves alone a read as far.
    assert_eq!(pages(5), [2, 4]);
    assert_eq!(pages(8), [9]);
    assert_eq!(manax.requests("POST", "/api/me/reads").len(), 2);
}
