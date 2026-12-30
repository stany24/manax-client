//! Sessions that end, or whose access token does, while the client works.

use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::NewChapterDto;
use manax_library::dto::setting::ImageFormat;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::{chapter_of, chapters, in_time, padded, run, serie, start, uploader, zip_of};
use crate::prepare;

/// Prepares and sends the chapter as a run does.
async fn send(api: Arc<ManaxApi>, serie_id: i64, number: u32) -> Result<(), ApiError> {
    let archive = prepare::chapter(&api, chapter_of(&[80])).await?;
    let chapter = NewChapterDto {
        number,
        serie_id,
        ..NewChapterDto::default()
    };
    api.upload_chapter(&chapter, archive).await
}

async fn numbers(api: &ManaxApi, serie_id: i64) -> Vec<Option<u32>> {
    let chapters = chapters(api, serie_id).await;
    chapters.iter().map(|chapter| chapter.number).collect()
}

/// The server drops the access tokens of a user whose permissions are set, not their sessions. The refresh token works
/// once: uploads refused together must renew it together, or the second would end the session.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn uploads_go_on_when_the_access_token_is_dropped_under_them() {
    run(async {
        let (server, owner) = start(&[]).await;
        let serie_id = serie(&owner, "Serie").await;
        let (user_id, api) = uploader(&server, &owner).await;
        send(api.clone(), serie_id, 1).await.unwrap();
        let before = api.refresh_token();

        let permissions = owner.user_permissions(user_id).await.unwrap();
        owner.set_user_permissions(user_id, &permissions).await.unwrap();
        let mut uploads = JoinSet::new();
        for number in 2..=6 {
            uploads.spawn(send(api.clone(), serie_id, number));
        }
        for sent in in_time("the uploads", uploads.join_all()).await {
            sent.unwrap();
        }

        assert!(api.is_signed_in());
        assert_ne!(api.refresh_token(), before);
        assert_eq!(numbers(&owner, serie_id).await, [1, 2, 3, 4, 5, 6].map(Some));
    });
}

/// A token may end while a chapter is converted. The server refuses it before it reads the chapter, then closes the
/// connection: the client is to renew the token, not to tell the connection it lost while it was still sending.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_large_chapter_refused_for_its_access_token_is_sent_again() {
    run(async {
        let (server, owner) = start(&[]).await;
        let serie_id = serie(&owner, "Serie").await;
        let (user_id, api) = uploader(&server, &owner).await;
        let permissions = owner.user_permissions(user_id).await.unwrap();
        owner.set_user_permissions(user_id, &permissions).await.unwrap();

        let archive = zip_of(&[("0.webp", padded(ImageFormat::Webp, 30 << 20))]);
        let chapter = NewChapterDto {
            number: 1,
            serie_id,
            ..NewChapterDto::default()
        };
        in_time("the upload", api.upload_chapter(&chapter, archive))
            .await
            .unwrap();
        assert_eq!(numbers(&owner, serie_id).await, [Some(1)]);
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_run_goes_on_after_the_server_restarted() {
    run(async {
        let (mut server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        send(api.clone(), serie_id, 1).await.unwrap();
        server.stop();
        assert!(send(api.clone(), serie_id, 2).await.is_err());
        assert!(api.is_signed_in(), "a server that is away ends no session");

        server.restart().await;
        send(api.clone(), serie_id, 2).await.unwrap();
        assert_eq!(numbers(&api, serie_id).await, [Some(1), Some(2)]);

        // The client is started again with the token it stored last.
        let stored = api.refresh_token().unwrap();
        server.restart().await;
        let resumed = Arc::new(server.visitor());
        assert_eq!(resumed.resume(&stored).await.unwrap().username, "owner");
        send(resumed, serie_id, 3).await.unwrap();
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_session_ended_elsewhere_stops_the_uploads_and_the_events() {
    run(async {
        let (server, owner) = start(&[]).await;
        let serie_id = serie(&owner, "Serie").await;
        let (_, api) = uploader(&server, &owner).await;
        send(api.clone(), serie_id, 1).await.unwrap();
        let (events, mut received) = mpsc::channel(16);
        let listener = api.clone();
        let channel = tokio::spawn(async move { listener.receive_notifications(events).await });
        in_time("the channel", received.recv()).await.unwrap();

        let elsewhere = server.sign_in("uploader").await;
        elsewhere.logout_everywhere().await.unwrap();

        let refused = send(api.clone(), serie_id, 2).await.unwrap_err();
        assert!(refused.is_authentication_lost(), "{refused:?}");
        assert!(!api.is_signed_in());
        in_time("the end of the channel", channel).await.unwrap();
        assert_eq!(numbers(&owner, serie_id).await, [Some(1)]);
    });
}
