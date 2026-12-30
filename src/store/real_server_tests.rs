//! The events of a real server (see [`crate::real_server`]) applied to what the store keeps. The store itself loads
//! through the window's session: here the loads it would start are made by hand.

use std::sync::Arc;

use manax_library::api::ManaxApi;
use manax_library::dto::chapter::NewChapterDto;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::read::ReadCreateDto;
use manax_library::dto::tag::TagCreateDto;
use manax_library::notification::Notification;
use tokio::sync::mpsc;

use super::caches::Caches;
use super::changes::{Change, Effect, Uploads};
use crate::real_server::{chapter_of, chapters, in_time, run, serie, start};

/// A session of the client: its caches, and the push channel that keeps them right.
struct Client {
    api: Arc<ManaxApi>,
    events: mpsc::Receiver<Notification>,
    caches: Caches,
}

impl Client {
    /// Connected, with nothing loaded.
    async fn new(api: Arc<ManaxApi>) -> Self {
        let (sender, events) = mpsc::channel(64);
        let listener = api.clone();
        tokio::spawn(async move { listener.receive_notifications(sender).await });
        let mut client = Self {
            api,
            events,
            caches: Caches::default(),
        };
        client
            .until("the first connection", |_, caches| caches.connected_before)
            .await;
        client
    }

    /// Loads the series, and the chapters of one.
    async fn load(&mut self, serie_id: i64) {
        assert!(self.caches.series.start(false));
        let ids = self.api.serie_ids().await.unwrap();
        let series = self.api.series(&ids).await.unwrap();
        self.caches
            .series
            .finish(Ok(series.into_iter().map(|serie| (serie.id, serie.into())).collect()));
        assert!(self.caches.chapters.entry(serie_id).or_default().start(false));
        let loaded = chapters(&self.api, serie_id).await;
        self.caches.finish_chapters(serie_id, Ok(loaded));
    }

    /// Applies the events until `done`, asked after each of them with what it changed. What they left to do.
    async fn until(&mut self, what: &str, done: impl Fn(&[Change], &Caches) -> bool) -> Vec<Effect> {
        let mut effects = Vec::new();
        let applied = async {
            loop {
                let event = self.events.recv().await.expect("the channel ended");
                let (changes, more) = self.caches.apply(event);
                effects.extend(more);
                if done(&changes, &self.caches) {
                    return;
                }
            }
        };
        in_time(what, applied).await;
        effects
    }
}

fn numbers(caches: &Caches, serie_id: i64) -> Vec<Option<u32>> {
    let loaded = caches.chapters.get(&serie_id).and_then(|load| load.value());
    loaded
        .into_iter()
        .flat_map(|chapters| chapters.iter())
        .map(|chapter| chapter.number)
        .collect()
}

fn title(caches: &Caches, serie_id: i64) -> Option<&str> {
    Some(caches.series.value()?.get(&serie_id)?.title.as_str())
}

async fn upload(api: &ManaxApi, serie_id: i64, number: u32) {
    let chapter = NewChapterDto {
        number,
        serie_id,
        ..NewChapterDto::default()
    };
    api.upload_chapter(&chapter, chapter_of(&[80, 90])).await.unwrap();
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn what_another_session_changes_shows_without_loading_again() {
    run(async {
        let (server, api) = start(&[]).await;
        let first = serie(&api, "First").await;
        upload(&api, first, 2).await;
        let mut client = Client::new(api).await;
        client.load(first).await;
        client.caches.tags.start(false);
        client.caches.tags.finish(Ok(Default::default()));
        let other = server.sign_in("owner").await;

        let second = serie(&other, "Second").await;
        client
            .until("the serie", |_, caches| title(caches, second) == Some("Second"))
            .await;

        upload(&other, first, 1).await;
        let effects = client
            .until("the chapter", |_, caches| {
                let counted = caches.series.value().unwrap()[&first].chapter_count == 2;
                counted && numbers(caches, first) == [Some(1), Some(2)]
            })
            .await;
        let added = Uploads::Added {
            serie_id: first,
            number: 1,
        };
        assert!(effects.contains(&Effect::Uploads(added)), "{effects:?}");

        let chapter_id = chapters(&other, first).await[0].id;
        let read = ReadCreateDto {
            chapter_id,
            page: 1,
            date: None,
            seconds: 0,
            mark: true,
        };
        other.mark_as_read(&read).await.unwrap();
        client
            .until("the read", |_, caches| {
                let read = caches.reads.get(&chapter_id).and_then(Option::as_ref);
                read.is_some_and(|read| read.page == 1)
            })
            .await;

        let tag = TagCreateDto {
            name: "Action".to_owned(),
            color_argb: -1,
        };
        let tag_id = other.create_tag(&tag).await.unwrap();
        client
            .until("the tag", |_, caches| {
                caches.tags.value().is_some_and(|tags| tags.contains_key(&tag_id))
            })
            .await;

        other.delete_chapter(chapter_id).await.unwrap();
        client
            .until("the end of the chapter", |_, caches| {
                numbers(caches, first) == [Some(2)]
            })
            .await;
        other.delete_serie(second).await.unwrap();
        client
            .until("the end of the serie", |_, caches| title(caches, second).is_none())
            .await;
    });
}

/// The features change what the series come with: turned on, everything is loaded again.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_feature_turned_on_elsewhere_is_known() {
    run(async {
        let (server, api) = start(&[]).await;
        let mut client = Client::new(api).await;
        let other = server.sign_in("owner").await;
        for (key, resynced) in [(FeatureType::Volumes, false), (FeatureType::Persons, true)] {
            other.set_features(&[Feature { key, value: true }]).await.unwrap();
            client
                .until("the feature", |changes, _| {
                    changes.contains(&Change::Features) && changes.contains(&Change::Resync) == resynced
                })
                .await;
        }
    });
}

/// The server forgets the access tokens as it stops: the channel comes back with a new one, and what was missed is
/// loaded again.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn what_changed_while_the_server_restarted_is_loaded_again() {
    run(async {
        let (mut server, api) = start(&[]).await;
        let first = serie(&api, "First").await;
        upload(&api, first, 1).await;
        let mut client = Client::new(api.clone()).await;
        client.load(first).await;
        let session = api.refresh_token();

        server.restart().await;
        let other = server.sign_in("owner").await;
        let second = serie(&other, "Second").await;
        upload(&other, first, 2).await;
        other.delete_chapter(chapters(&other, first).await[0].id).await.unwrap();

        let effects = client
            .until("the channel", |changes, _| changes.contains(&Change::Resync))
            .await;
        assert!(
            effects.contains(&Effect::Uploads(Uploads::ForgetUploaded)),
            "{effects:?}"
        );
        assert!(client.caches.series.value().is_none(), "what was held may be stale");
        assert_ne!(api.refresh_token(), session);
        client.load(first).await;
        assert_eq!(title(&client.caches, second), Some("Second"));
        assert_eq!(numbers(&client.caches, first), [Some(2)]);

        upload(&other, first, 3).await;
        client
            .until("a new event", |_, caches| numbers(caches, first) == [Some(2), Some(3)])
            .await;
    });
}
