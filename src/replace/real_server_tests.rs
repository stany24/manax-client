//! A chapter edited on the disk, against a real server (see [`crate::real_server`]).

use manax_library::dto::setting::ImageFormat;

use super::*;
use crate::real_server::{assert_shades, chapter_of, chapters, pages, picture, run, serie, start};

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_chapter_edited_in_its_folder_replaces_the_one_it_was() {
    run(async {
        let (server, api) = start(&[]).await;
        let serie_id = serie(&api, "Serie").await;
        let chapter = NewChapterDto {
            number: 1,
            serie_id,
            title: Some("Kept".to_owned()),
            ..NewChapterDto::default()
        };
        api.upload_chapter(&chapter, chapter_of(&[30, 60, 90])).await.unwrap();
        let before = chapters(&api, serie_id).await.remove(0);
        let folder = folder_of(&server.folder().join("replacements"), &api.authority(), &before);
        prepare(api.clone(), before.id, folder.clone()).await.unwrap();

        fs::remove_file(folder.join("1.webp")).unwrap();
        fs::write(folder.join("3.png"), b"no image").unwrap();
        let sent = Replaced::Numbered(chapter);
        let refused = send(api.clone(), folder.clone(), sent.clone()).await.unwrap_err();
        assert_eq!(refused.key(), "InvalidChapterData");
        assert!(folder.is_dir(), "the user's work is kept");
        assert_eq!(chapters(&api, serie_id).await[0].number_of_pages, 3);

        fs::write(folder.join("3.png"), picture(ImageFormat::Png, (1000, 1500), 120)).unwrap();
        send(api.clone(), folder.clone(), sent).await.unwrap();

        assert!(!folder.exists());
        let after = chapters(&api, serie_id).await;
        assert_eq!(after.len(), 1);
        assert_eq!((after[0].id, after[0].title.as_deref()), (before.id, Some("Kept")));
        assert_eq!(after[0].creation, before.creation);
        assert_shades(&pages(&api, &after[0]).await, &[30, 90, 120]);
    });
}
