//! What an import writes to a real server (see [`crate::real_server`]). As in [`super::write_tests`], the source's
//! answers are given as read: nothing here reaches a source.

use manax_library::dto::feature::FeatureType;
use manax_library::dto::person::PersonCreateDto;
use manax_library::dto::serie::SerieRelationType::{Prequel, Sequel};
use manax_library::dto::serie::Status;
use manax_library::dto::setting::ImageFormat;
use manax_library::dto::tag::TagCreateDto;
use serde_json::{Value, json};

use super::*;
use crate::real_server::{RealServer, picture, run, serie, shown, start};
use crate::source_engine::{Credit, TEST_PLUGIN};

/// A server with the features an import writes to, and the plugin.
async fn server() -> (RealServer, Arc<ManaxApi>, i64) {
    let (server, api) = start(&[
        FeatureType::SourcePlugins,
        FeatureType::Persons,
        FeatureType::RelatedSeries,
        FeatureType::Banners,
    ])
    .await;
    let definition = SourceDefinition::parse(TEST_PLUGIN).unwrap();
    let plugin_id = api.create_source_plugin(&definition).await.unwrap();
    (server, api, plugin_id)
}

/// An import as it starts: what the server holds is loaded.
async fn importer(api: &Arc<ManaxApi>, plugin_id: i64, overwrite: Overwrite) -> (Importer, Catalog) {
    let plan = Plan {
        plugin_id,
        engine: Arc::new(Engine::new(SourceDefinition::parse(TEST_PLUGIN).unwrap()).unwrap()),
        serie_ids: Vec::new(),
        fields: Fields {
            description: true,
            status: true,
            alternative_titles: true,
            tags: true,
            persons: true,
            poster: true,
            banner: true,
            relations: true,
            similar: true,
            person_details: false,
        },
        matching: Matching::Automatic,
        reuse_links: true,
        only_missing: false,
        overwrite,
        create_missing: true,
    };
    let (events, _) = Link::collecting();
    let importer = Importer::new(api.clone(), plan, events, Arc::default());
    let catalog = importer.load().await.unwrap();
    (importer, catalog)
}

fn source() -> SourceSerie {
    let credit = |name: &str, role: &str| Credit {
        id: None,
        name: name.to_owned(),
        role: role.to_owned(),
    };
    SourceSerie {
        description: Some("Theirs".to_owned()),
        status: Some(Status::Completed),
        alternative_titles: vec![
            ("Autre".to_owned(), "fr".to_owned()),
            ("Other".to_owned(), String::new()),
        ],
        tags: vec!["Action".to_owned(), "New".to_owned(), "new".to_owned()],
        persons: vec![
            credit("Oda Eiichiro", "Writer"),
            credit("Ann Other", "letterer"),
            credit("Ann Other", "letterer"),
        ],
        relations: vec![("two".to_owned(), Sequel), ("unknown".to_owned(), Sequel)],
        similar: vec!["three".to_owned()],
        ..SourceSerie::default()
    }
}

/// What the server holds of the serie, by name, and how many tags, persons and roles in all.
async fn held(api: &ManaxApi, id: i64) -> Value {
    let serie = api.serie(id).await.unwrap();
    let persons = api.persons().await.unwrap();
    let roles = api.person_roles().await.unwrap();
    let tag_ids = api.tag_ids().await.unwrap();
    let mut tags = Vec::new();
    for id in &serie.tag_ids {
        tags.push(api.tag(*id).await.unwrap().name);
    }
    tags.sort();
    let mut credits: Vec<String> = serie
        .persons
        .iter()
        .map(|credit| {
            let person = persons.iter().find(|person| person.id == credit.person_id).unwrap();
            let role = roles.iter().find(|role| role.id == credit.person_role_id).unwrap();
            format!("{} {}, {}", person.first_name, person.last_name, role.name)
        })
        .collect();
    credits.sort();
    let titles: Vec<(&str, &str)> = serie
        .alternative_titles
        .iter()
        .map(|title| (title.name.as_str(), title.language.as_str()))
        .collect();
    json!({
        "description": serie.description, "status": serie.status, "titles": titles, "tags": tags, "persons": credits,
        "relations": serie.relations, "similar": serie.similar_serie_ids,
        "known": [tag_ids.len(), persons.len(), roles.len()],
    })
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn an_import_lands_once_however_often_it_runs() {
    run(async {
        let (_server, api, plugin_id) = server().await;
        let tag = TagCreateDto {
            name: "action".to_owned(),
            color_argb: -1,
        };
        api.create_tag(&tag).await.unwrap();
        let person = PersonCreateDto {
            first_name: "Eiichiro".to_owned(),
            last_name: "Oda".to_owned(),
            ..PersonCreateDto::default()
        };
        api.create_person(&person).await.unwrap();
        let roles = api.person_roles().await.unwrap().len();
        let one = serie(&api, "One").await;
        let two = serie(&api, "Two").await;
        let three = serie(&api, "Three").await;
        let import = async |overwrite| {
            let (importer, mut catalog) = importer(&api, plugin_id, overwrite).await;
            importer.save_link(&mut catalog, two, "two").await;
            importer.save_link(&mut catalog, three, "three").await;
            let mut report = Report::default();
            let current = api.serie(one).await.unwrap();
            importer
                .write_serie(&mut catalog, &current, &source(), &mut report)
                .await;
            report.outcome()
        };

        assert_eq!(import(Overwrite::FillEmpty).await, Outcome::Updated);
        let expected = json!({
            "description": "Theirs", "status": 1, "titles": [["Autre", "fr"], ["Other", ""]],
            "tags": ["New", "action"], "persons": ["Ann Other, letterer", "Eiichiro Oda, writer"],
            "relations": [{"relatedSerieId": two, "relationType": Sequel}], "similar": [three],
            "known": [2, 2, roles + 1],
        });
        assert_eq!(held(&api, one).await, expected);
        // The server tells the other side.
        let related = api.serie(two).await.unwrap().relations;
        assert_eq!(related.len(), 1);
        assert_eq!((related[0].related_serie_id, related[0].relation_type), (one, Prequel));
        assert_eq!(api.serie(three).await.unwrap().similar_serie_ids, [one]);
        assert_eq!(api.source_links(plugin_id).await.unwrap().len(), 2);

        for overwrite in [Overwrite::FillEmpty, Overwrite::Merge] {
            assert_eq!(import(overwrite).await, Outcome::Unchanged, "{overwrite:?}");
        }
        // It writes the alternative titles again, which does not make them more.
        assert!(!matches!(import(Overwrite::Replace).await, Outcome::Failed(_)));
        assert_eq!(held(&api, one).await, expected);
        assert_eq!(api.source_links(plugin_id).await.unwrap().len(), 2);
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn series_matched_later_are_linked_at_the_end() {
    run(async {
        let (_server, api, plugin_id) = server().await;
        let one = serie(&api, "One").await;
        let two = serie(&api, "Two").await;
        let (importer, mut catalog) = importer(&api, plugin_id, Overwrite::FillEmpty).await;
        let source = SourceSerie {
            relations: vec![("two".to_owned(), Sequel)],
            similar: vec!["two".to_owned()],
            ..SourceSerie::default()
        };
        let mut report = Report::default();
        let current = api.serie(one).await.unwrap();
        importer.write_serie(&mut catalog, &current, &source, &mut report).await;
        assert_eq!(report.outcome(), Outcome::Unchanged);
        assert!(importer.unresolved(&catalog, &source));

        importer.save_link(&mut catalog, two, "two").await;
        for _ in 0..2 {
            let pending = vec![(one, source.clone())];
            importer.link_later(&mut catalog, pending).await.unwrap();
            for (id, other, relation) in [(one, two, Sequel), (two, one, Prequel)] {
                let serie = api.serie(id).await.unwrap();
                assert_eq!(serie.relations.len(), 1);
                assert_eq!(serie.relations[0].related_serie_id, other);
                assert_eq!(serie.relations[0].relation_type, relation);
                assert_eq!(serie.similar_serie_ids, [other]);
            }
        }
    });
}

/// The address is on no host of the plugin: asked for, it fails without leaving the computer.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn stored_images_are_not_asked_of_the_source_again() {
    run(async {
        let (_server, api, plugin_id) = server().await;
        let id = serie(&api, "One").await;
        let (importer, _) = importer(&api, plugin_id, Overwrite::FillEmpty).await;
        let write = async |kind| {
            let mut report = Report::default();
            let url = Some("http://127.0.0.1/image.jpg");
            importer.write_image(id, url, None, kind, &mut report).await;
            report.outcome()
        };
        for kind in [Kind::Poster, Kind::Banner] {
            assert!(matches!(write(kind).await, Outcome::Failed(_)), "there is none yet");
        }

        // As the import does with what the source gives.
        let image = async |kind| {
            let bytes = picture(ImageFormat::Jpeg, (1600, 400), 80);
            prepare::image(&api, bytes, kind).await.unwrap()
        };
        let poster = image(Kind::Poster).await;
        api.upload_serie_poster(id, &poster, "poster.jpg").await.unwrap();
        let banner = image(Kind::Banner).await;
        api.upload_serie_banner(id, &banner, "banner.jpg").await.unwrap();
        for kind in [Kind::Poster, Kind::Banner] {
            assert_eq!(write(kind).await, Outcome::Unchanged);
        }

        let person = PersonCreateDto {
            pseudonym: "Oda".to_owned(),
            ..PersonCreateDto::default()
        };
        let person = api.create_person(&person).await.unwrap();
        assert!(api.person_poster(person).await.unwrap().is_none());
        let poster = image(Kind::PersonPoster).await;
        api.set_person_poster(person, &poster, "poster.jpg").await.unwrap();
        let stored = shown(&api.person_poster(person).await.unwrap().unwrap());
        assert_eq!((stored.format, stored.size), (image::ImageFormat::WebP, (800, 200)));
    });
}
