//! What an import writes, against a stand-in for the Manax server. The source's answers are given as read: nothing
//! here reaches a source.

use manax_library::dto::serie::{SerieRelationType, Status};
use serde_json::{Value, json};

use super::*;
use crate::source_engine::{Credit, TEST_PLUGIN};
use crate::test_server::{Request, Stub, done, ok, refused};

const DATE: &str = "2026-12-09T10:20:30Z";

/// Serie 1 has a description and the tag "action"; series 2 and 3 are matched to the entries "two" and "three".
fn serie_json(id: i64) -> Value {
    let (description, tags) = if id == 1 { ("Mine", json!([1])) } else { ("", json!([])) };
    json!({"id": id, "libraryId": null, "title": "Title", "description": description, "status": 0,
           "creation": DATE, "lastModification": DATE, "ageRatingId": null, "isAgeRatingManual": false,
           "tagIds": tags, "persons": [], "alternativeTitles": [], "relations": [], "similarSerieIds": [],
           "chapterCount": 0})
}

/// The server has the tag "action", the person Eiichiro Oda and the role "writer"; serie 1 has a poster and no banner.
fn manax() -> Stub {
    Stub::start(|request| match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/auth/login") => ok(json!({
            "accessToken": "access", "refreshToken": "refresh",
            "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": DATE}
        })),
        ("GET", "/api/tags") => ok(json!([1])),
        ("GET", "/api/tags/1") => ok(json!({"id": 1, "name": "action", "colorArgb": -1, "ageRatingId": null})),
        ("GET", "/api/persons") => ok(json!([
            {"id": 1, "firstName": "Eiichiro", "lastName": "Oda", "pseudonym": "", "description": ""}
        ])),
        ("GET", "/api/person-roles") => ok(json!([{"id": 1, "name": "writer"}])),
        ("GET", "/api/source-plugins/4/links") => ok(json!([
            {"serieId": 2, "externalId": "two"}, {"serieId": 3, "externalId": "three"}
        ])),
        ("GET", "/api/series/1") => ok(serie_json(1)),
        ("GET", "/api/series/1/poster") => (200, b"stored".to_vec()),
        ("GET", "/api/series/1/banner") => refused(ErrorCode::SerieHasNoBanner),
        ("POST", "/api/tags") => ok(json!(2)),
        ("POST", "/api/persons") => ok(json!(2)),
        ("POST", "/api/person-roles") => ok(json!(2)),
        ("PUT", _) => done(),
        _ => (500, Vec::new()),
    })
}

fn every_field() -> Fields {
    Fields {
        description: true,
        status: true,
        alternative_titles: true,
        tags: true,
        persons: true,
        poster: true,
        banner: true,
        relations: true,
        similar: true,
        person_details: true,
    }
}

fn source() -> SourceSerie {
    let credit = |name: &str, role: &str| Credit {
        id: Some(name.to_owned()),
        name: name.to_owned(),
        role: role.to_owned(),
    };
    SourceSerie {
        description: Some("Theirs".to_owned()),
        status: Some(Status::Completed),
        alternative_titles: vec![
            ("TITLE!".to_owned(), String::new()),
            ("Autre".to_owned(), "fr".to_owned()),
        ],
        tags: vec!["Action".to_owned(), "New".to_owned(), "new".to_owned()],
        persons: vec![
            credit("Oda Eiichiro", "Writer"),
            credit("Ann Other", "artist"),
            credit("Ann Other", "artist"),
            credit("  ", "writer"),
        ],
        relations: vec![
            ("two".to_owned(), SerieRelationType::Sequel),
            ("two".to_owned(), SerieRelationType::Prequel),
            ("unknown".to_owned(), SerieRelationType::SpinOff),
        ],
        similar: vec!["three".to_owned(), "three".to_owned()],
        ..SourceSerie::default()
    }
}

struct Run {
    runtime: tokio::runtime::Runtime,
    importer: Importer,
    catalog: Catalog,
}

fn run(manax: &Stub, overwrite: Overwrite, create_missing: bool) -> Run {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let api = Arc::new(ManaxApi::new(&manax.address).unwrap());
    runtime.block_on(api.login("owner", "password")).unwrap();
    let definition = SourceDefinition::parse(TEST_PLUGIN).unwrap();
    let plan = Plan {
        plugin_id: 4,
        engine: Arc::new(Engine::new(definition).unwrap()),
        serie_ids: vec![1],
        fields: every_field(),
        matching: Matching::Automatic,
        reuse_links: true,
        only_missing: false,
        overwrite,
        create_missing,
    };
    let (events, _) = Link::collecting();
    let importer = Importer::new(api, plan, events, Arc::new(AtomicBool::new(false)));
    let catalog = runtime.block_on(importer.load()).unwrap();
    Run {
        runtime,
        importer,
        catalog,
    }
}

impl Run {
    fn write(&mut self, source: &SourceSerie) -> (Vec<(i64, String)>, Outcome) {
        let serie: SerieDto = serde_json::from_value(serie_json(1)).unwrap();
        let mut report = Report::default();
        let write = self
            .importer
            .write_serie(&mut self.catalog, &serie, source, &mut report);
        let credited = self.runtime.block_on(write);
        (credited, report.outcome())
    }
}

fn updates(manax: &Stub) -> Vec<Value> {
    manax
        .requests("PUT", "/api/series/1")
        .iter()
        .map(Request::json)
        .collect()
}

#[test]
fn filling_leaves_what_is_there() {
    let manax = manax();
    let (credited, outcome) = run(&manax, Overwrite::FillEmpty, true).write(&source());

    assert_eq!(outcome, Outcome::Updated);
    assert_eq!(credited, [(1, "Oda Eiichiro".to_owned()), (2, "Ann Other".to_owned())]);
    let update = &updates(&manax)[0];
    assert_eq!(update["description"], "Mine");
    assert_eq!(update["status"], 1, "Ongoing counts as empty");
    assert_eq!(update["tagIds"], json!([1]));
    let titles = update["alternativeTitles"].as_array().unwrap();
    assert_eq!(titles.len(), 1, "its own title is no alternative");
    assert_eq!(titles[0]["name"], "Autre");
    assert_eq!(
        update["persons"],
        json!([{"personId": 1, "personRoleId": 1}, {"personId": 2, "personRoleId": 2}])
    );
    assert_eq!(update["relations"], json!([{"relatedSerieId": 2, "relationType": 1}]));
    assert_eq!(update["similarSerieIds"], json!([3]));
    assert!(update["lastModification"].as_str().unwrap().starts_with("2026-12-09"));
}

#[test]
fn merging_adds_to_the_lists_and_replacing_writes_over() {
    let manax = manax();
    run(&manax, Overwrite::Merge, true).write(&source());
    run(&manax, Overwrite::Replace, true).write(&source());

    let updates = updates(&manax);
    assert_eq!(
        (&updates[0]["description"], &updates[0]["tagIds"]),
        (&json!("Mine"), &json!([1, 2]))
    );
    assert_eq!(
        (&updates[1]["description"], &updates[1]["tagIds"]),
        (&json!("Theirs"), &json!([1, 2]))
    );
}

#[test]
fn what_the_server_lacks_is_dropped_when_it_is_not_to_be_created() {
    let manax = manax();
    let (credited, _) = run(&manax, Overwrite::Replace, false).write(&source());

    assert_eq!(credited, [(1, "Oda Eiichiro".to_owned())]);
    assert_eq!(updates(&manax)[0]["tagIds"], json!([1]));
    assert!(
        manax.writes().iter().all(|write| write.starts_with("PUT ")),
        "{:?}",
        manax.writes()
    );
}

#[test]
fn a_source_with_nothing_new_writes_nothing() {
    let manax = manax();
    let (_, outcome) = run(&manax, Overwrite::Replace, true).write(&SourceSerie::default());

    assert_eq!(outcome, Outcome::Unchanged);
    assert!(manax.writes().is_empty());
}

#[test]
fn an_image_already_there_is_kept_and_one_off_the_hosts_is_refused() {
    let manax = manax();
    let run = run(&manax, Overwrite::FillEmpty, true);
    let url = Some("https://elsewhere.invalid/picture.jpg");
    let write = |kind| {
        let mut report = Report::default();
        run.runtime
            .block_on(run.importer.write_image(1, url, None, kind, &mut report));
        report.outcome()
    };

    assert_eq!(write(Kind::Poster), Outcome::Unchanged);
    assert_eq!(write(Kind::Banner), Outcome::Failed("SourceHostNotAllowed".to_owned()));
    assert!(manax.writes().is_empty());
}

#[test]
fn a_serie_with_every_field_imported_is_left_when_only_the_missing_are_asked_for() {
    let manax = manax();
    let mut run = run(&manax, Overwrite::Replace, true);
    run.importer.plan.only_missing = true;
    let held = Fields {
        description: true,
        tags: true,
        poster: true,
        ..Fields::default()
    };
    let serie: SerieDto = serde_json::from_value(serie_json(1)).unwrap();
    let mut lacks = |fields| {
        run.importer.plan.fields = fields;
        run.runtime
            .block_on(run.importer.lacks_a_field(&run.catalog, &serie))
            .unwrap()
    };
    assert!(lacks(Fields { banner: true, ..held }));
    assert!(lacks(Fields { status: true, ..held }));
    assert!(lacks(Fields { persons: true, ..held }));
    assert!(!lacks(held));

    // Left before it is matched: the serie has no saved match, and the source is not reached.
    let mut pending = Vec::new();
    let import = run.importer.import(&mut run.catalog, &serie, &mut pending);
    let imported = run.runtime.block_on(import).unwrap();
    assert!(matches!(imported, Imported::Done(Outcome::Unchanged)));
    assert!(manax.writes().is_empty());
}

#[test]
fn series_matched_later_in_the_run_are_linked_at_its_end() {
    let manax = manax();
    let mut run = run(&manax, Overwrite::FillEmpty, true);
    run.catalog.links.clear();
    assert!(run.importer.unresolved(&run.catalog, &source()));
    run.catalog.links.insert(2, "two".to_owned());

    let pending = vec![(1, source())];
    run.runtime
        .block_on(run.importer.link_later(&mut run.catalog, pending))
        .unwrap();

    let update = &updates(&manax)[0];
    assert_eq!(update["relations"], json!([{"relatedSerieId": 2, "relationType": 1}]));
    assert_eq!(update["similarSerieIds"], json!([]));
    assert_eq!(update["description"], "Mine", "only the links are written");
}

/// A server that keeps what is written to serie 1, whose relations and similar series are these at first.
fn keeping(relations: Value, similar: Value) -> Stub {
    let mut stored = serie_json(1);
    stored["relations"] = relations;
    stored["similarSerieIds"] = similar;
    Stub::start(move |request| match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/auth/login") => ok(json!({
            "accessToken": "access", "refreshToken": "refresh",
            "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": DATE}
        })),
        ("GET", "/api/tags" | "/api/persons" | "/api/person-roles" | "/api/source-plugins/4/links") => ok(json!([])),
        ("GET", "/api/series/1") => ok(stored.clone()),
        ("PUT", "/api/series/1") => {
            for field in ["relations", "similarSerieIds"] {
                stored[field] = request.json()[field].clone();
            }
            done()
        }
        _ => (500, Vec::new()),
    })
}

/// Entries "two" and "three" are both related and similar to serie 1. Only "two" is matched when it is written.
#[test]
fn a_serie_gets_the_entries_matched_before_it_and_those_matched_after() {
    let source = SourceSerie {
        relations: vec![
            ("two".to_owned(), SerieRelationType::Sequel),
            ("three".to_owned(), SerieRelationType::Sequel),
        ],
        similar: vec!["two".to_owned(), "three".to_owned()],
        ..SourceSerie::default()
    };
    let related = |id: i64| json!({"relatedSerieId": id, "relationType": 1});
    // Nothing at first, then a relation and a similar serie of the user's own.
    for (relations, similar, expected, expected_similar) in [
        (json!([]), json!([]), json!([related(2), related(3)]), json!([2, 3])),
        (json!([related(9)]), json!([9]), json!([related(9)]), json!([9])),
    ] {
        let manax = keeping(relations, similar);
        let mut run = run(&manax, Overwrite::FillEmpty, true);
        run.catalog.links.insert(2, "two".to_owned());
        let serie = run.runtime.block_on(run.importer.api.serie(1)).unwrap();
        let mut report = Report::default();
        let write = run.importer.write_serie(&mut run.catalog, &serie, &source, &mut report);
        run.runtime.block_on(write);
        assert!(run.importer.unresolved(&run.catalog, &source));

        run.catalog.links.insert(3, "three".to_owned());
        let linking = run.importer.link_later(&mut run.catalog, vec![(1, source.clone())]);
        run.runtime.block_on(linking).unwrap();

        let stored = run.runtime.block_on(run.importer.api.serie(1)).unwrap();
        assert_eq!(serde_json::to_value(stored.relations).unwrap(), expected);
        assert_eq!(
            serde_json::to_value(stored.similar_serie_ids).unwrap(),
            expected_similar
        );
    }
}
