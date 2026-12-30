//! Whole migrations from a stand-in for Komga into a real server (see [`crate::real_server`]).

use manax_library::dto::feature::FeatureType;
use manax_library::dto::setting::ImageFormat;
use serde_json::{Value, json};

use super::*;
use crate::real_server::{assert_shades, chapters, pages, picture, run, shown, start, zip_of};
use crate::test_server::{Stub, ok};

/// Its three pages, a shade for each book.
fn cbz(shade: u8) -> Vec<u8> {
    let page = |shade| picture(ImageFormat::Jpeg, (40, 60), shade);
    zip_of(&[
        ("1.jpg", page(shade)),
        ("2.jpg", page(shade + 10)),
        ("3.jpg", page(shade + 20)),
    ])
}

/// Two series titled "One" and one titled "Two". The answer to a request whose path ends with `at` cancels the run.
fn komga(at: &'static str, cancelled: Arc<AtomicBool>) -> Stub {
    Stub::start(move |request| {
        let serie = |id: &str, metadata: Value, authors: Value| {
            json!({"id": id, "libraryId": "l1", "name": id, "metadata": metadata,
                   "booksMetadata": {"authors": authors}})
        };
        let book = |id: &str, serie: &str, position: i64, name: &str, title: &str, year: i64, progress: Value| {
            let created = format!("{year}-01-02T03:04:05Z");
            json!({"id": id, "seriesId": serie, "number": position, "name": name, "metadata": {"title": title},
                   "media": {"pagesCount": 3}, "sizeBytes": 10, "created": created, "lastModified": created,
                   "readProgress": progress})
        };
        let date = "2024-05-06T07:08:09Z";
        let read = |page: i64, completed: bool| json!({"page": page, "completed": completed, "readDate": date});
        if request.path.ends_with(at) {
            cancelled.store(true, Ordering::Relaxed);
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v2/users/me") => ok(json!({"email": "me", "roles": ["ADMIN", "USER"]})),
            ("POST", "/api/v1/series/list?unpaged=true") => ok(json!({"content": [
                serie(
                    "s1",
                    json!({"title": "One", "summary": "First", "status": "ENDED", "tags": ["Action", " action ", "New"],
                           "alternateTitles": [{"label": "ja", "title": "Ichi"}]}),
                    json!([{"name": "Ann Writer", "role": "writer"}, {"name": "Old Hand", "role": "penciller"}]),
                ),
                serie("s2", json!({"title": "One", "summary": "Second", "tags": ["new"]}), json!([])),
                serie(
                    "s3",
                    json!({"title": "Two", "status": "HIATUS"}),
                    json!([{"name": "Ann Writer", "role": "writer"}]),
                ),
            ]})),
            ("POST", "/api/v1/books/list?unpaged=true") => ok(json!({"content": [
                book("b1", "s1", 1, "One 1", "Start", 2019, read(2, false)),
                book("b2", "s1", 2, "One 2", "", 2020, read(3, true)),
                book("b3", "s1", 3, "One 2.5", "Bonus", 2021, Value::Null),
                book("b4", "s2", 1, "One 7", "", 2022, Value::Null),
                book("b5", "s3", 1, "Two 1.1", "", 2022, Value::Null),
                book("b6", "s3", 2, "Two 1.2", "", 2023, Value::Null),
            ]})),
            ("GET", "/api/v1/series/s1/thumbnail") => (200, picture(ImageFormat::Jpeg, (1000, 1500), 80)),
            ("GET", path) if path.ends_with("/thumbnail") => (404, Vec::new()),
            ("GET", "/api/v1/books/b1/file") => (200, cbz(10)),
            ("GET", "/api/v1/books/b2/file") => (200, cbz(50)),
            ("GET", "/api/v1/books/b3/file") => (200, cbz(90)),
            ("GET", "/api/v1/books/b4/file") => (200, cbz(130)),
            ("GET", "/api/v1/books/b5/file") => (200, cbz(170)),
            ("GET", "/api/v1/books/b6/file") => (200, cbz(210)),
            _ => (500, Vec::new()),
        }
    })
}

async fn migrate(
    api: &Arc<ManaxApi>,
    komga: &Stub,
    database: &std::path::Path,
    cancelled: Arc<AtomicBool>,
) -> (Outcome<()>, Vec<Event>) {
    let reader = User {
        id: "reader".to_owned(),
        email: "reader@x".to_owned(),
        roles: vec!["USER".to_owned()],
    };
    let plan = Plan {
        libraries: vec![Library {
            id: "l1".to_owned(),
            name: "Manga".to_owned(),
        }],
        users: vec![UserMapping {
            user: reader,
            target: None,
        }],
        // One after the other, so that the run stops where it is told to.
        concurrent_uploads: Some(1),
        override_existing_chapters: false,
        chapter_names: true,
        persons: true,
        specials: true,
        database: Some(database.to_owned()),
    };
    let komga = Komga::connect(&komga.address, "me", "secret").await.unwrap();
    let (link, mut collected) = Link::collecting();
    let outcome = Migrator::new(api.clone(), komga, plan, link, cancelled).run().await;
    (outcome, collected.events())
}

/// Everything a migration writes, by name: the series by their descriptions, as two share a title.
async fn held(api: &ManaxApi) -> Value {
    let mut tags = HashMap::new();
    for id in api.tag_ids().await.unwrap() {
        tags.insert(id, api.tag(id).await.unwrap().name.to_lowercase());
    }
    let mut libraries = HashMap::new();
    for id in api.library_ids().await.unwrap() {
        libraries.insert(id, api.library(id).await.unwrap().name);
    }
    let persons: HashMap<i64, String> = api
        .persons()
        .await
        .unwrap()
        .into_iter()
        .map(|person| (person.id, format!("{} {}", person.first_name, person.last_name)))
        .collect();
    let roles: HashMap<i64, String> = api
        .person_roles()
        .await
        .unwrap()
        .into_iter()
        .map(|role| (role.id, role.name))
        .collect();
    let mut users = Vec::new();
    for id in api.user_ids().await.unwrap() {
        users.push(api.user(id).await.unwrap().username);
    }

    let mut series = Vec::new();
    for id in api.serie_ids().await.unwrap() {
        let serie = api.serie(id).await.unwrap();
        let reads = api.serie_reads(id).await.unwrap();
        let mut held = Vec::new();
        for chapter in chapters(api, id).await {
            let read = reads.iter().find(|read| read.chapter_id == chapter.id);
            held.push(json!({
                "number": chapter.number, "after": chapter.special.map(|place| place.after), "title": chapter.title,
                "pages": chapter.number_of_pages, "creation": chapter.creation.to_rfc3339(),
                "read": read.map(|read| read.page),
            }));
        }
        let mut credits: Vec<String> = serie
            .persons
            .iter()
            .map(|credit| format!("{}, {}", persons[&credit.person_id], roles[&credit.person_role_id]))
            .collect();
        credits.sort();
        let mut serie_tags: Vec<&String> = serie.tag_ids.iter().map(|id| &tags[id]).collect();
        serie_tags.sort();
        let titles: Vec<&String> = serie.alternative_titles.iter().map(|title| &title.name).collect();
        series.push(json!({
            "title": serie.title, "description": serie.description, "status": serie.status, "titles": titles,
            "library": serie.library_id.map(|id| &libraries[&id]), "creation": serie.creation.to_rfc3339(),
            "tags": serie_tags, "persons": credits, "chapters": held,
        }));
    }
    series.sort_by_key(|serie| serie["description"].to_string());

    let sorted = |names: HashMap<i64, String>| {
        let mut names: Vec<String> = names.into_values().collect();
        names.sort();
        names
    };
    users.sort();
    json!({"series": series, "users": users, "tags": sorted(tags), "libraries": sorted(libraries),
           "persons": sorted(persons), "roles": sorted(roles)})
}

fn expected() -> Value {
    let chapter = |number: Value, after: Value, title: Value, year: i32, read: Value, pages: i32| {
        json!({"number": number, "after": after, "title": title, "pages": pages,
               "creation": format!("{year}-01-02T03:04:05+00:00"), "read": read})
    };
    let null = Value::Null;
    json!({
        "series": [
            {"title": "Two", "description": "", "status": 2, "titles": [], "library": "Manga",
             "creation": "2022-01-02T03:04:05+00:00", "tags": [], "persons": ["Ann Writer, writer"],
             "chapters": [chapter(json!(1), null.clone(), null.clone(), 2022, null.clone(), 6)]},
            {"title": "One", "description": "First", "status": 1, "titles": ["Ichi"], "library": "Manga",
             "creation": "2019-01-02T03:04:05+00:00", "tags": ["action", "new"],
             "persons": ["Ann Writer, writer", "Old Hand, penciller"],
             "chapters": [
                chapter(json!(1), null.clone(), json!("Start"), 2019, json!(1), 3),
                chapter(json!(2), null.clone(), null.clone(), 2020, json!(2), 3),
                chapter(null.clone(), json!(2), json!("Bonus"), 2021, null.clone(), 3),
             ]},
            {"title": "One", "description": "Second", "status": 0, "titles": [], "library": "Manga",
             "creation": "2022-01-02T03:04:05+00:00", "tags": ["new"], "persons": [],
             "chapters": [chapter(json!(7), null.clone(), null.clone(), 2022, null.clone(), 3)]},
        ],
        "users": ["owner", "reader@x"],
        "tags": ["action", "new"],
        "libraries": ["Manga"],
        "persons": ["Ann Writer", "Old Hand"],
        // The first three are the server's own.
        "roles": ["artist", "author", "penciller", "writer"],
    })
}

/// Stops a migration on its way, runs it again to its end, then once more for nothing.
fn interrupted_at(at: &'static str) {
    run(async {
        let features = [FeatureType::Persons, FeatureType::SpecialChapters];
        let (server, api) = start(&features).await;
        let database = server.folder().join("database.sqlite");
        komga_db::stand_in(&database, &["reader"], &[("b1", "reader", 3, true)]);

        let cancelled = Arc::new(AtomicBool::new(false));
        let (outcome, mut events) = migrate(&api, &komga(at, cancelled.clone()), &database, cancelled).await;
        assert!(matches!(outcome, Err(Failure::Cancelled)), "{outcome:?}");
        assert_ne!(held(&api).await, expected(), "it was to stop on its way");

        let komga = komga("never", Arc::default());
        let (outcome, more) = migrate(&api, &komga, &database, Arc::default()).await;
        outcome.unwrap();
        events.extend(more);
        assert_eq!(held(&api).await, expected());

        let series = api.series(&api.serie_ids().await.unwrap()).await.unwrap();
        let of = |description: &str| series.iter().find(|serie| serie.description == description).unwrap().id;
        let poster = shown(&api.serie_poster(of("First")).await.unwrap().unwrap());
        assert_eq!((poster.format, poster.size), (image::ImageFormat::WebP, (800, 1200)));
        assert!(api.serie_poster(of("Second")).await.unwrap().is_none());
        let first = chapters(&api, of("First")).await;
        assert_shades(&pages(&api, &first[1]).await, &[50, 60, 70]);
        assert_shades(&pages(&api, &first[2]).await, &[90, 100, 110]);
        let split = chapters(&api, of("")).await;
        assert_shades(&pages(&api, &split[0]).await, &[170, 180, 190, 210, 220, 230]);

        // The password told is the one that signs in; the reads of the database are that user's.
        let passwords: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                Event::UserCreated { password, .. } => Some(password),
                _ => None,
            })
            .collect();
        assert_eq!(passwords.len(), 1);
        let reader = server.visitor();
        reader.login("reader@x", passwords[0]).await.unwrap();
        let reads = reader.serie_reads(of("First")).await.unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!((reads[0].chapter_id, reads[0].page), (first[0].id, 2));

        let (outcome, events) = migrate(&api, &komga, &database, Arc::default()).await;
        outcome.unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Uploading { bytes: 0 }))
        );
        assert_eq!(held(&api).await, expected());
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_migration_stopped_among_the_series_ends_as_a_whole_one() {
    interrupted_at("/series/s1/thumbnail");
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_migration_stopped_among_the_chapters_ends_as_a_whole_one() {
    interrupted_at("/books/b2/file");
}
