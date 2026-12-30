//! What [`prepare`](crate::prepare) makes of the images a user has, taken by the server and given back to a reader.

use manax_library::ErrorCode;
use manax_library::dto::chapter::NewChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};

use super::{assert_shades, chapters, pages, picture, run, serie, shown, start, zip_of};
use crate::prepare::{self, Kind};

fn first(serie_id: i64) -> NewChapterDto {
    NewChapterDto {
        number: 1,
        serie_id,
        ..NewChapterDto::default()
    }
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn pages_of_any_format_come_back_in_order_converted_and_shrunk() {
    run(async {
        let (_server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        let archive = zip_of(&[
            ("10.webp", picture(ImageFormat::Webp, (1600, 2400), 160)),
            ("2.png", picture(ImageFormat::Png, (800, 1200), 80)),
            ("1.jpg", picture(ImageFormat::Jpeg, (1000, 1500), 30)),
            ("11.heic", include_bytes!("../../tests/pictures/page.heic").to_vec()),
            ("12.avif", include_bytes!("../../tests/pictures/page.avif").to_vec()),
        ]);

        let prepared = prepare::chapter(&api, archive).await.unwrap();
        api.upload_chapter(&first(serie_id), prepared.clone()).await.unwrap();

        let stored = chapters(&api, serie_id).await;
        assert_eq!(stored.len(), 1);
        assert_eq!((stored[0].number, stored[0].number_of_pages), (Some(1), 5));
        let pages = pages(&api, &stored[0]).await;
        assert!(
            pages.iter().all(|page| page.format == image::ImageFormat::WebP),
            "{pages:?}"
        );
        let sizes: Vec<(u32, u32)> = pages.iter().map(|page| page.size).collect();
        assert_eq!(sizes, [(800, 1200), (800, 1200), (800, 1200), (48, 32), (48, 32)]);
        assert_shades(&pages[..3], &[30, 80, 160]);
        // Red on the left, blue on the right.
        for page in &pages[3..] {
            assert!(page.shades.0 > 200 && page.shades.1 < 50, "{page:?}");
        }
        assert_eq!(api.chapter_archive(stored[0].id).await.unwrap(), prepared);
    });
}

/// The server converts nothing: what it says of an archive sent as it is shows that the client has to.
#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn what_is_not_prepared_or_cannot_be_is_refused_alike() {
    run(async {
        let (_server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;

        let png = zip_of(&[("1.png", picture(ImageFormat::Png, (40, 60), 80))]);
        let wide = zip_of(&[("1.webp", picture(ImageFormat::Webp, (801, 60), 80))]);
        for archive in [png, wide] {
            let refused = api.upload_chapter(&first(serie_id), archive).await.unwrap_err();
            assert_eq!(refused.code(), Some(ErrorCode::InvalidChapterData));
        }
        let broken = zip_of(&[("1.png", b"no image".to_vec())]);
        let failed = prepare::chapter(&api, broken).await.unwrap_err();
        assert_eq!(failed.code(), Some(ErrorCode::InvalidChapterData));

        assert!(chapters(&api, serie_id).await.is_empty());
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn chapters_follow_the_settings_the_owner_changes() {
    run(async {
        let (_server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        let archive = zip_of(&[("1.webp", picture(ImageFormat::Webp, (1500, 1000), 80))]);
        for (number, format, expected) in [
            (1, ImageFormat::Jpeg, image::ImageFormat::Jpeg),
            (2, ImageFormat::Png, image::ImageFormat::Png),
        ] {
            let settings = SettingsDataDto {
                image_format: format,
                max_chapter_width: 750,
                ..SettingsDataDto::default()
            };
            api.set_server_settings(&settings).await.unwrap();
            let chapter = NewChapterDto {
                number,
                ..first(serie_id)
            };
            let prepared = prepare::chapter(&api, archive.clone()).await.unwrap();
            api.upload_chapter(&chapter, prepared).await.unwrap();

            let stored = chapters(&api, serie_id).await;
            let pages = pages(&api, stored.last().unwrap()).await;
            assert_eq!((pages[0].format, pages[0].size), (expected, (750, 500)));
            assert_shades(&pages, &[80]);
        }
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn posters_and_banners_are_taken_once_then_replaced() {
    run(async {
        let (_server, api) = start(&[FeatureType::Banners]).await;
        let id = serie(&api, "Serie").await;
        assert!(api.serie_poster(id).await.unwrap().is_none());
        assert!(api.serie_banner(id).await.unwrap().is_none());

        let source = |shade| picture(ImageFormat::Png, (1600, 400), shade);
        let poster = prepare::image(&api, source(80), Kind::Poster).await.unwrap();
        api.upload_serie_poster(id, &poster, "poster.jpg").await.unwrap();
        let banner = prepare::image(&api, source(80), Kind::Banner).await.unwrap();
        api.upload_serie_banner(id, &banner, "banner.jpg").await.unwrap();
        assert_eq!(shown(&api.serie_poster(id).await.unwrap().unwrap()).size, (800, 200));
        assert_eq!(shown(&api.serie_banner(id).await.unwrap().unwrap()).size, (1600, 400));

        let other = prepare::image(&api, source(160), Kind::Poster).await.unwrap();
        let again = api.upload_serie_poster(id, &other, "poster.jpg").await.unwrap_err();
        assert_eq!(again.code(), Some(ErrorCode::PosterAlreadyExists));
        let again = api.upload_serie_banner(id, &banner, "banner.jpg").await.unwrap_err();
        assert_eq!(again.code(), Some(ErrorCode::BannerAlreadyExists));
        assert_shades(&[shown(&api.serie_poster(id).await.unwrap().unwrap())], &[80]);

        api.replace_serie_poster(id, &other, "poster.jpg").await.unwrap();
        assert_shades(&[shown(&api.serie_poster(id).await.unwrap().unwrap())], &[160]);
    });
}
