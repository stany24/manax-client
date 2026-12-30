//! The auto upload into a real server (see [`crate::real_server`]), from the folders a user has to the pages a reader
//! gets. The window asks for the links, the splits to merge and the conflicts: here they are answered beforehand.

use manax_library::dto::feature::FeatureType;
use manax_library::dto::serie_link::SerieLinkDto;
use manax_library::dto::setting::ImageFormat;

use super::*;
use crate::real_server::{assert_shades, chapter_of, chapters, pages, picture, run, serie, start, uploader, zip_of};
use crate::special::Mark;
use crate::upload_trash::server_folder_name;

/// The cleanup, then what [`super::run`] does: the number of each chapter sent, with the key of its refusal.
async fn auto_upload(
    api: &Arc<ManaxApi>,
    trash: &Arc<UploadTrash>,
    processing: &Path,
) -> Vec<(u32, Result<(), String>)> {
    let options = cleanup::Options {
        processing: processing.to_path_buf(),
        settings: api.server_settings().await.unwrap(),
        small_image_height: 0,
        formats_to_delete: vec!["txt".to_owned()],
    };
    cleanup::clean(&options, |event| {
        if let cleanup::Event::Error(error) = event {
            panic!("{error:?}");
        }
    });
    for split in split::find(processing).unwrap() {
        split::merge(&split.parts).unwrap();
    }
    compress_all(&chapter_folders(processing).unwrap(), |error| {
        assert!(error.is_none(), "a chapter was not compressed");
    });

    let links = api.serie_links().await.unwrap();
    let mut sent = Vec::new();
    for serie in find_series(processing).unwrap() {
        let link = links.iter().find(|link| link.directory == serie.name).unwrap();
        for file in &serie.chapters {
            let chapter = (link.serie_id, number_of(file).unwrap());
            let result = send_file(api, trash, file, chapter, Sending::New).await;
            sent.push((chapter.1, result));
        }
    }
    sent
}

/// The key of the refusal when the server refuses the file.
async fn send_file(
    api: &Arc<ManaxApi>,
    trash: &Arc<UploadTrash>,
    file: &Path,
    chapter: (i64, u32),
    sending: Sending,
) -> Result<(), String> {
    match transfer(api.clone(), trash.clone(), "Berserk", file, chapter, sending).await {
        Ok(()) => Ok(()),
        Err(Unsent::Refused(error)) => Err(error.key()),
        Err(Unsent::File(error)) => panic!("{error}"),
    }
}

/// The names of the files of a chapter kept in the trash.
fn kept(trash: &Path, api: &ManaxApi, (serie_id, number): (i64, u32)) -> Vec<String> {
    let folder = trash
        .join(server_folder_name(&api.authority()))
        .join(format!("{serie_id}/{number}/Berserk"));
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries.map(|entry| name_of(&entry.unwrap().path())).collect();
    names.sort();
    names
}

fn write(file: &Path, bytes: Vec<u8>) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, bytes).unwrap();
}

fn cbr_of(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut archive = rars::Builder::new(rars::ArchiveVersion::Rar50);
    for (name, bytes) in files {
        archive.add_bytes((*name).into(), bytes.clone(), None, None).unwrap();
    }
    archive.to_bytes().unwrap()
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn folders_and_archives_of_a_source_become_the_chapters_of_the_linked_serie() {
    run(async {
        let (server, owner) = start(&[]).await;
        let (_, api) = uploader(&server, &owner).await;
        let serie_id = serie(&api, "Berserk").await;
        let trash_folder = server.folder().join("trash");
        let trash = Arc::new(UploadTrash::new(trash_folder.clone()));
        let processing = server.folder().join("processing");
        let source = processing.join("Some Site (EN)/Berserk");
        let jpeg = |shade| picture(ImageFormat::Jpeg, (1000, 1500), shade);
        let png = |shade| picture(ImageFormat::Png, (800, 1200), shade);
        let cbr = cbr_of(&[
            ("2.jpg", jpeg(60)),
            ("1.jpg", jpeg(30)),
            ("credits.txt", b"thanks".to_vec()),
        ]);
        write(&source.join("Chapter 1.cbr"), cbr);
        write(
            &source.join("Chapter 2.cbz"),
            zip_of(&[("10.png", png(120)), ("9.png", png(90))]),
        );
        write(&source.join("Chapter 3.1/1.png"), png(30));
        write(&source.join("Chapter 3.2/1.png"), png(60));
        write(
            &source.join("Chapter 4/1.png"),
            picture(ImageFormat::Png, (600, 5200), 150),
        );
        write(
            &source.join("Chapter 4/2.heic"),
            include_bytes!("../../tests/pictures/page.heic").to_vec(),
        );

        // The server proposes the serie of the same name, then remembers the choice.
        let candidates = api.serie_link_candidates("Berserk", Some(1)).await.unwrap();
        assert!(candidates[0].serie_id == serie_id && candidates[0].matches_name);
        let link = SerieLinkDto {
            directory: "Berserk".to_owned(),
            serie_id,
        };
        api.set_serie_link(&link).await.unwrap();

        let sent = auto_upload(&api, &trash, &processing).await;
        assert_eq!(sent, [1, 2, 3, 4].map(|number| (number, Ok::<(), String>(()))));
        let stored = chapters(&api, serie_id).await;
        let numbers: Vec<_> = stored.iter().map(|chapter| chapter.number).collect();
        assert_eq!(numbers, [1, 2, 3, 4].map(Some));
        for (chapter, shades) in stored.iter().zip([[30, 60], [90, 120], [30, 60]]) {
            let pages = pages(&api, chapter).await;
            assert_shades(&pages, &shades);
            assert!(pages.iter().all(|page| page.size == (800, 1200)), "{pages:?}");
        }
        let tall = pages(&api, &stored[3]).await;
        assert_shades(&tall[..2], &[150, 150]);
        let sizes: Vec<_> = tall.iter().map(|page| page.size).collect();
        assert_eq!(sizes, [(600, 2600), (600, 2600), (48, 32)]);

        // Each file waits in the trash until the server tells it has the chapter.
        assert_eq!(kept(&trash_folder, &api, (serie_id, 1)), ["Chapter 1.cbz"]);
        owner.delete_chapter(stored[1].id).await.unwrap();
        trash.clone().forget_uploaded(api.clone()).await;
        for (number, left) in [(1, 0), (2, 1), (3, 0), (4, 0)] {
            assert_eq!(kept(&trash_folder, &api, (serie_id, number)).len(), left, "{number}");
        }

        assert_eq!(auto_upload(&api, &trash, &processing).await, []);
        assert_eq!(chapters(&api, serie_id).await.len(), 3);
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_chapter_the_server_has_changes_only_when_the_user_says_so() {
    run(async {
        let (server, api) = start(&[]).await;
        let serie_id = serie(&api, "Berserk").await;
        let titled = NewChapterDto {
            number: 1,
            serie_id,
            title: Some("Kept".to_owned()),
            ..NewChapterDto::default()
        };
        api.upload_chapter(&titled, chapter_of(&[30, 60])).await.unwrap();
        let id = chapters(&api, serie_id).await[0].id;
        let trash_folder = server.folder().join("trash");
        let trash = Arc::new(UploadTrash::new(trash_folder.clone()));
        let file = server.folder().join("processing/Berserk/1.cbz");
        let read = async || {
            let stored = chapters(&api, serie_id).await;
            assert_eq!(stored.len(), 1);
            assert_eq!((stored[0].id, stored[0].title.as_deref()), (id, Some("Kept")));
            pages(&api, &stored[0]).await
        };

        write(&file, chapter_of(&[90]));
        let refused = send_file(&api, &trash, &file, (serie_id, 1), Sending::New).await;
        assert_eq!(refused, Err("ChapterAlreadyExists".to_owned()));
        assert!(file.is_file());
        assert!(!trash_folder.exists());
        assert_shades(&read().await, &[30, 60]);

        send_file(&api, &trash, &file, (serie_id, 1), Sending::Replace)
            .await
            .unwrap();
        assert!(!file.exists());
        assert_shades(&read().await, &[90]);

        write(&file, zip_of(&[("0.png", picture(ImageFormat::Png, (1600, 60), 120))]));
        send_file(&api, &trash, &file, (serie_id, 1), Sending::Append)
            .await
            .unwrap();
        let pages = read().await;
        assert_shades(&pages, &[90, 120]);
        assert_eq!(pages[1].size, (800, 30));
        assert_eq!(kept(&trash_folder, &api, (serie_id, 1)), ["1 (1).cbz", "1.cbz"]);
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_marked_folder_becomes_a_special_chapter() {
    run(async {
        let (server, api) = start(&[FeatureType::SpecialChapters]).await;
        let serie_id = serie(&api, "Berserk").await;
        for number in [1, 2] {
            let chapter = NewChapterDto {
                number,
                serie_id,
                ..NewChapterDto::default()
            };
            api.upload_chapter(&chapter, chapter_of(&[30])).await.unwrap();
        }
        let processing = server.folder().join("processing");
        let folder = processing.join("Berserk/Chapter 1.5");
        write(&folder.join("1.png"), picture(ImageFormat::Png, (40, 60), 90));
        let mark = Mark {
            title: "Bonus".to_owned(),
            after: Some(1),
        };
        special::write(&folder, &mark).unwrap();

        compress_all(&chapter_folders(&processing).unwrap(), |error| assert!(error.is_none()));
        let series = find_series(&processing).unwrap();
        let file = &series[0].chapters[0];
        assert!(special::is_marked(file));
        assert!(transfer_special(api.clone(), file, serie_id).await.is_ok());

        assert!(!file.exists() && !special::is_marked(file));
        let stored = chapters(&api, serie_id).await;
        let numbers: Vec<_> = stored.iter().map(|chapter| chapter.number).collect();
        assert_eq!(numbers, [Some(1), None, Some(2)]);
        assert_eq!(stored[1].title.as_deref(), Some("Bonus"));
        assert_eq!(stored[1].special.unwrap().after, Some(1));
        assert_shades(&pages(&api, &stored[1]).await, &[90]);
    });
}

#[test]
#[ignore = "needs MANAX_SERVER_BIN"]
fn a_chapter_stays_in_its_folder_while_the_server_is_away() {
    run(async {
        let (mut server, api) = start(&[]).await;
        let serie_id = serie(&api, "Berserk").await;
        let trash_folder = server.folder().join("trash");
        let trash = Arc::new(UploadTrash::new(trash_folder.clone()));
        let file = server.folder().join("processing/Berserk/1.cbz");
        write(&file, chapter_of(&[90]));

        server.stop();
        let failed = send_file(&api, &trash, &file, (serie_id, 1), Sending::New).await;
        assert_eq!(failed, Err("Unreachable".to_owned()));
        assert!(file.is_file());
        assert!(!trash_folder.exists());

        server.restart().await;
        send_file(&api, &trash, &file, (serie_id, 1), Sending::New)
            .await
            .unwrap();
        assert_eq!(kept(&trash_folder, &api, (serie_id, 1)), ["1.cbz"]);
        assert_eq!(chapters(&api, serie_id).await.len(), 1);
    });
}
