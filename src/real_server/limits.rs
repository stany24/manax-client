//! The owner's limits, as the client meets them.

use std::time::{Duration, Instant};

use manax_library::ErrorCode;
use manax_library::api::ApiError;
use manax_library::dto::chapter::NewChapterDto;
use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
use reqwest::StatusCode;
use reqwest::header::RETRY_AFTER;
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::{PASSWORD, chapter_of, chapters, in_time, padded, run, serie, start, zip_of};
use crate::prepare::{self, Kind};

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_chapter_of_too_many_pages_is_refused() {
    run(async {
        let (_server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        let limits = ServerLimitsDto {
            max_chapter_pages: 100,
            ..ServerLimitsDto::default()
        };
        api.set_server_limits(&limits).await.unwrap();
        let send = async |number, count| {
            let archive = prepare::chapter(&api, chapter_of(&vec![80; count])).await?;
            let chapter = NewChapterDto {
                number,
                serie_id,
                ..NewChapterDto::default()
            };
            api.upload_chapter(&chapter, archive).await
        };

        let refused = send(1, 101).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::InvalidChapterData));
        send(2, 100).await.unwrap();

        let stored = chapters(&api, serie_id).await;
        assert_eq!(stored.len(), 1);
        assert_eq!((stored[0].number, stored[0].number_of_pages), (Some(2), 100));
    });
}

/// The server answers before it has read the whole form, then closes the connection: the client is to tell the answer,
/// not the connection it lost while it was still sending.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_chapter_over_the_size_limit_is_told_as_too_large() {
    run(async {
        let (_server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        let settings = SettingsDataDto {
            image_format: ImageFormat::Png,
            ..SettingsDataDto::default()
        };
        api.set_server_settings(&settings).await.unwrap();
        let limits = ServerLimitsDto {
            max_chapter_upload_mb: 50,
            ..ServerLimitsDto::default()
        };
        api.set_server_limits(&limits).await.unwrap();

        let page = padded(ImageFormat::Png, 25 << 20);
        let archive = zip_of(&[("1.png", page.clone()), ("2.png", page.clone()), ("3.png", page)]);
        let archive = prepare::chapter(&api, archive).await.unwrap();
        assert!(archive.len() > 75 << 20, "the pages fit as they are");
        let chapter = NewChapterDto {
            number: 1,
            serie_id,
            ..NewChapterDto::default()
        };
        let refused = in_time("the refusal", api.upload_chapter(&chapter, archive)).await;

        assert_eq!(refused.unwrap_err().key(), "RequestTooLarge");
        assert!(chapters(&api, serie_id).await.is_empty());
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_poster_over_the_size_limit_is_refused() {
    run(async {
        let (_server, api) = start(&[]).await;
        let id = serie(&api, "Serie").await;
        let settings = SettingsDataDto {
            poster_format: ImageFormat::Png,
            ..SettingsDataDto::default()
        };
        api.set_server_settings(&settings).await.unwrap();
        let limits = ServerLimitsDto {
            max_image_upload_mb: 1,
            ..ServerLimitsDto::default()
        };
        api.set_server_limits(&limits).await.unwrap();

        let poster = prepare::image(&api, padded(ImageFormat::Png, (1 << 20) + 1), Kind::Poster)
            .await
            .unwrap();
        let refused = api.upload_serie_poster(id, &poster, "poster.png").await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::InvalidPosterData));
        assert!(api.serie_poster(id).await.unwrap().is_none());

        let poster = prepare::image(&api, padded(ImageFormat::Png, 1 << 20), Kind::Poster)
            .await
            .unwrap();
        api.upload_serie_poster(id, &poster, "poster.png").await.unwrap();
    });
}

/// Past the pages of a minute the server makes the next ones wait.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn reading_faster_than_the_limit_only_waits() {
    run(async {
        let (_server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        let chapter = NewChapterDto {
            number: 1,
            serie_id,
            ..NewChapterDto::default()
        };
        api.upload_chapter(&chapter, chapter_of(&[80])).await.unwrap();
        let id = chapters(&api, serie_id).await[0].id;
        let limits = ServerLimitsDto {
            pages_per_minute: 60,
            ..ServerLimitsDto::default()
        };
        api.set_server_limits(&limits).await.unwrap();

        let started = Instant::now();
        for _ in 0..64 {
            api.chapter_page(id, 0).await.unwrap();
        }
        // 60 at once, then one each second.
        assert!(started.elapsed() >= Duration::from_secs(3), "the limit was not met");
    });
}

/// With too many waiting already the server refuses, and says when to come back: the client does.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_page_refused_for_the_rate_is_asked_again() {
    run(async {
        let (server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        let chapter = NewChapterDto {
            number: 1,
            serie_id,
            ..NewChapterDto::default()
        };
        api.upload_chapter(&chapter, chapter_of(&[80])).await.unwrap();
        let id = chapters(&api, serie_id).await[0].id;
        let limits = |pages_per_minute| ServerLimitsDto {
            pages_per_minute,
            ..ServerLimitsDto::default()
        };
        // An address keeps what it had left when the rate goes up: 60 at once, but a wait short enough for the client.
        api.set_server_limits(&limits(60)).await.unwrap();
        api.chapter_page(id, 0).await.unwrap();
        api.set_server_limits(&limits(1200)).await.unwrap();

        // Another reader at the same address, who does not wait.
        let client = reqwest::Client::new();
        let login = client
            .post(format!("{}/api/auth/login", server.address()))
            .json(&json!({"username": "owner", "password": PASSWORD}));
        let session: Value = login.send().await.unwrap().json().await.unwrap();
        let page = client
            .get(format!("{}/api/chapters/{id}/pages/0", server.address()))
            .bearer_auth(session["accessToken"].as_str().unwrap());
        let mut flood = JoinSet::new();
        for _ in 0..400 {
            flood.spawn(page.try_clone().unwrap().send());
        }
        let refused = async {
            while let Some(answer) = flood.join_next().await {
                let answer = answer.unwrap().unwrap();
                if answer.status() == StatusCode::TOO_MANY_REQUESTS {
                    return answer;
                }
            }
            panic!("the server took every request");
        };
        let refused = in_time("a refusal", refused).await;
        let wait: u64 = refused.headers()[RETRY_AFTER].to_str().unwrap().parse().unwrap();
        assert!((1..=10).contains(&wait), "the client waits 10 s at most, not {wait}");

        let mut reader = JoinSet::new();
        for _ in 0..20 {
            let api = api.clone();
            reader.spawn(async move { api.chapter_page(id, 0).await });
        }
        let pages: Vec<Result<Vec<u8>, ApiError>> = in_time("the pages", reader.join_all()).await;
        assert!(
            pages.iter().all(Result::is_ok),
            "{:?}",
            pages.iter().find(|page| page.is_err())
        );
    });
}
