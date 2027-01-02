//! The journeys. Each reads as what a user does and sees; the server holds three series and one tag.

use i_slint_backend_testing::AccessibleRole;
use manax_library::ErrorCode;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::Status;
use manax_library::dto::user::UserRole;
use manax_library::notification::Notification;
use serde_json::json;
use slint::platform::{Key, PointerEventButton};
use slint::{ComponentHandle, Model};

use super::server::{Account, FOLDER, FakeServer, World, chapter, serie, tag};
use super::{Client, journey};
use crate::storage;
use crate::test_server::{ok, refused};
use crate::{NoticesData, Screen, Section, SerieData, Theme};

const PASSWORD: &str = "Correct-horse-1";

/// Ann may do everything an admin can; Bob only reads, and is shown one serie.
fn library() -> World {
    World {
        accounts: vec![
            Account {
                name: "ann",
                password: PASSWORD,
                role: UserRole::Admin,
                permissions: Permission::ALL.to_vec(),
                series: None,
            },
            Account {
                name: "bob",
                password: PASSWORD,
                role: UserRole::User,
                permissions: vec![
                    Permission::ReadSeries,
                    Permission::ReadChapters,
                    Permission::ReadTags,
                    Permission::ReadPersons,
                    Permission::ReadFeatures,
                ],
                series: Some(vec![2]),
            },
        ],
        series: vec![
            serie(1, "Dungeon Meals", Status::Ongoing, 2),
            serie(2, "Glass Harbor", Status::Completed, 0),
            serie(3, "Quiet Orbit", Status::Hiatus, 0),
        ],
        chapters: vec![
            chapter(11, 1, 1, "The first door", 3),
            chapter(12, 1, 2, "A cold kitchen", 4),
        ],
        tags: vec![tag(1, "Comedy")],
        save_points: vec!["/manga".into()],
        ..World::default()
    }
}

#[test]
fn a_session_is_remembered_until_the_user_signs_out_and_leaves_nothing_to_the_next_one() {
    journey(|| async {
        let server = FakeServer::start(library());
        let client = Client::start();
        client.reach(&server.address).await;

        client.sign_in("ann", "not it").await;
        client.see("Bad credentials").await;
        assert_eq!(client.window.get_screen(), Screen::Login);

        client.click("Remember me").await;
        client.sign_in("ann", PASSWORD).await;
        client.click("All series").await;
        client.see("Dungeon Meals").await;
        assert_eq!(Client::saved("login.json")["username"], "ann");

        let client = client.start_again();
        client.click("All series").await;
        client.see("Dungeon Meals").await;
        assert_eq!(server.received("POST", "/api/auth/resume").len(), 1);

        client.fill("Search a title", "dungeon").await;
        client.see("1 of 3 series").await;
        client.sign_out("ann").await;
        assert!(!client.shows("Dungeon Meals"));
        assert_eq!(client.window.get_username(), "ann");
        assert_eq!(client.window.get_password(), "");
        let saved = Client::saved("login.json");
        assert_eq!(saved["refreshToken"].as_str().unwrap_or_default(), "");

        // The filter went with the first user, and so did their series.
        client.sign_in("bob", PASSWORD).await;
        client.click("All series").await;
        client.see("Glass Harbor").await;
        assert!(!client.shows("Dungeon Meals"));
        let search = client.find(AccessibleRole::TextInput, "Search a title").unwrap();
        assert_eq!(search.accessible_value().unwrap_or_default(), "");
        client.sign_out("bob").await;

        // Nobody is signed in at the next start: the known server asks who.
        let client = client.start_again();
        client.see_button("Sign in").await;
        assert_eq!(client.window.get_username(), "bob");
        assert_eq!(client.window.get_screen(), Screen::Login);
    });
}

#[test]
fn issues_are_listed_under_the_serie_they_are_about() {
    journey(|| async {
        let created = "2026-01-02T03:04:05Z";
        let server = FakeServer::start(World {
            features: FeatureType::ALL.to_vec(),
            answers: [
                (
                    "GET /api/issues/chapters/automatic",
                    ok(json!([{"createdAt": created, "chapterId": 12, "problem": 0}])),
                ),
                (
                    "GET /api/issues/series/automatic",
                    ok(json!([
                        {"createdAt": created, "serieId": 1, "problem": 3,
                            "missingChapters": [{"first": 4, "last": 4}, {"first": 7, "last": 9}]},
                        {"createdAt": created, "serieId": 2, "problem": 1},
                    ])),
                ),
            ]
            .into(),
            ..library()
        });
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;
        client.open("Issues").await;

        let chapter = "Automatic, Image too small, Chapter 2 • A cold kitchen";
        client.see(chapter).await;
        client.see("Automatic, Missing: 4, 7–9").await;
        client.see("Automatic, Poster missing").await;
        client.see_button("Replace file…").await;

        client.press("Collapse Dungeon Meals").await;
        client.no_longer_see(chapter).await;
        client.see("Automatic, Poster missing").await;
        client.press("Expand Dungeon Meals").await;
        client.see(chapter).await;

        client.fill("Search a title", "harbor").await;
        client.no_longer_see("Dungeon Meals").await;
        client.see("Glass Harbor").await;
        client.fill("Search a title", "dungeon").await;
        client.press(chapter).await;
        client
            .wait("the page of the serie", || {
                (client.window.get_screen() == Screen::Serie).then_some(())
            })
            .await;
    });
}

#[test]
fn every_page_an_admin_is_offered_opens_from_the_sidebar() {
    journey(|| async {
        let server = FakeServer::start(World {
            features: FeatureType::ALL.to_vec(),
            ..library()
        });
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;

        // The heading of a page named as its entry shows its name a second time.
        let pages = [
            ("Home", Screen::Browse, Section::Home, "All series", 1),
            ("History", Screen::History, Section::History, "History", 2),
            ("Tags", Screen::Tags, Section::Tags, "Tags (1)", 1),
            ("People", Screen::Persons, Section::Persons, "People (0)", 1),
            ("Categories", Screen::Browse, Section::Categories, "New category", 1),
            ("Issues", Screen::Issues, Section::Issues, "Issues", 2),
            ("Upload pipeline", Screen::Upload, Section::Upload, "Auto cleanup", 1),
            ("Users", Screen::Users, Section::Users, "Users", 2),
            ("Ranks", Screen::Ranks, Section::Ranks, "Ranks", 2),
            ("My stats", Screen::UserStats, Section::UserStats, "My stats", 2),
            (
                "Server stats",
                Screen::ServerStats,
                Section::ServerStats,
                "Server stats",
                2,
            ),
            ("Settings", Screen::Settings, Section::Settings, "Settings", 2),
            (
                "Server settings",
                Screen::ServerSettings,
                Section::ServerSettings,
                "Server settings",
                2,
            ),
            ("About", Screen::About, Section::About, "About", 2),
        ];
        let entries: Vec<&str> = pages.iter().map(|page| page.0).collect();
        client
            .wait("every entry of the sidebar", || {
                (client.sidebar() == entries).then_some(())
            })
            .await;
        for (entry, screen, section, heading, times) in pages {
            client.open(entry).await;
            client
                .wait(&format!("the page {entry}"), || {
                    let open = client.window.get_screen() == screen && client.window.get_section() == section;
                    (open && client.all(heading).len() >= times).then_some(())
                })
                .await;
        }

        client.press("←").await;
        client
            .wait("the page before", || {
                (client.window.get_section() == Section::ServerSettings).then_some(())
            })
            .await;
        let unknown = server.unknown();
        assert!(unknown.is_empty(), "the fake server does not know {unknown:?}");
    });
}

#[test]
fn the_sidebar_offers_what_the_permissions_and_features_allow_as_they_change() {
    journey(|| async {
        let server = FakeServer::start(library());
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("bob", PASSWORD).await;

        let offers = async |entries: &[&str]| {
            client
                .wait(&format!("the sidebar {entries:?}"), || {
                    (client.sidebar() == entries).then_some(())
                })
                .await;
        };
        offers(&["Home", "Tags", "My stats", "Settings", "About"]).await;
        client
            .wait("the push channel", || (server.channel_count() == 1).then_some(()))
            .await;

        server.change(|world| world.features.push(FeatureType::Persons));
        let persons = Feature {
            key: FeatureType::Persons,
            value: true,
        };
        server.push((None, Notification::FeatureModified(persons)));
        offers(&["Home", "Tags", "People", "My stats", "Settings", "About"]).await;

        let left = vec![Permission::ReadSeries, Permission::ReadFeatures];
        server.change(|world| world.accounts[1].permissions.clone_from(&left));
        server.push((Some(2), Notification::PermissionModified(left)));
        offers(&["Home", "My stats", "Settings", "About"]).await;

        // Changed while the channel is away: nothing is pushed.
        server.change(|world| world.accounts[1].permissions.push(Permission::ReadTags));
        server.drop_channels();
        offers(&["Home", "Tags", "My stats", "Settings", "About"]).await;
    });
}

#[test]
fn a_serie_is_found_read_with_the_keyboard_and_shows_the_progress() {
    journey(|| async {
        let server = FakeServer::start(library());
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;
        client.click("All series").await;
        client.see("Quiet Orbit").await;

        client.fill("Search a title", "dungeon").await;
        client.see("1 of 3 series").await;
        assert!(!client.shows("Glass Harbor"));
        client.fill("Search a title", "").await;
        client.see("Glass Harbor").await;

        client.press("Status").await;
        client.press("Completed").await;
        client.see("1 of 3 series").await;
        assert!(client.shows("Glass Harbor") && !client.shows("Dungeon Meals"));
        client.key(Key::Escape);
        client.no_longer_see("Hiatus").await;
        client.press("Clear all").await;

        client.click("Dungeon Meals").await;
        client.see_button("Start · Ch. 1").await;
        client.see("Ch. 2").await;
        client.click("The first door").await;
        client.see("Dungeon Meals — Chapter 1: The first door").await;
        client.see("1 / 3").await;
        client
            .wait("pages turned from right to left", || {
                (client.window.get_reader_paged() && client.window.get_reader_right_to_left()).then_some(())
            })
            .await;
        client.key(Key::LeftArrow);
        client.see("2 / 3").await;
        client.key(" ");
        client.see("3 / 3").await;
        client.key(Key::RightArrow);
        client.see("2 / 3").await;

        client.press("Back").await;
        client.see("p. 2 of 3").await;
        let sent = server.received("POST", "/api/me/reads");
        let last = sent.last().unwrap();
        assert_eq!((&last["chapterId"], &last["page"]), (&json!(11), &json!(1)));

        // The chapter opens where it was left; its end leads to the next one.
        client.press("Continue · Ch. 1").await;
        client.see("2 / 3").await;
        client.key(Key::PageDown);
        client.see("3 / 3").await;
        client.press("Back").await;
        client.see_button("Continue · Ch. 2").await;
        assert!(!client.shows("p. 2 of 3"));
    });
}

#[test]
fn a_change_the_server_refuses_is_told_and_a_lost_session_only_on_the_sign_in_screen() {
    journey(|| async {
        let server = FakeServer::start(library());
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;
        client.click("All series").await;
        client.click("Dungeon Meals").await;
        client.see_button("Start · Ch. 1").await;
        let mark_read = || client.window.global::<SerieData>().invoke_mark_read(11);

        server.change(|world| {
            let refusal = refused(ErrorCode::ChapterDoesNotExist);
            world.answers.insert("POST /api/me/reads", refusal);
        });
        mark_read();
        client.see("Chapter does not exist").await;
        client.see_button("Start · Ch. 1").await;

        server.change(|world| {
            world.answers.clear();
            world.sessions.clear();
        });
        mark_read();
        client
            .wait("the sign-in screen", || {
                (client.window.get_screen() == Screen::Login).then_some(())
            })
            .await;
        assert_eq!(client.window.global::<NoticesData>().get_notices().row_count(), 0);
    });
}

#[test]
fn a_popup_is_checked_canceled_refused_and_confirmed() {
    journey(|| async {
        let server = FakeServer::start(library());
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;
        client.open("Tags").await;
        client.see("Tags (1)").await;
        let asked = || server.received("POST", "/api/tags").len();

        // The field has the focus: nothing is clicked before typing.
        client.press("New tag").await;
        client.type_over("Name", "").await;
        client
            .wait("“Save” disabled", || {
                let save = client.find(AccessibleRole::Button, "Save")?;
                (save.accessible_enabled() == Some(false)).then_some(())
            })
            .await;
        client.key(Key::Return);
        client.key(Key::Escape);
        client.no_longer_see("Save").await;
        assert_eq!(asked(), 0);

        client.press("New tag").await;
        client.type_over("Name", "Comedy").await;
        client.press("Save").await;
        client.see("Tag already exists").await;
        client.press("Cancel").await;
        client.no_longer_see("Save").await;

        client.press("New tag").await;
        client.see_button("Save").await;
        assert!(!client.shows("Tag already exists"));
        client.type_over("Name", "Slice of life").await;
        client.key(Key::Return);
        client.no_longer_see("Save").await;
        client.see("Tags (2)").await;
        assert_eq!(asked(), 2);

        let ask_to_delete = async || {
            let card = client.see_button("Slice of life").await;
            let more = card.query_descendants().match_accessible_label("More actions");
            let more = more.find_first().unwrap();
            more.single_click(PointerEventButton::Left).await;
            client.click("Delete").await;
            client.see("Delete this tag?").await;
        };
        ask_to_delete().await;
        client.press("Cancel").await;
        client.no_longer_see("Delete this tag?").await;
        assert!(client.shows("Slice of life"));
        ask_to_delete().await;
        client.press("Delete").await;
        client.see("Tags (1)").await;
        assert_eq!(server.received("DELETE", "/api/tags/2").len(), 1);
    });
}

#[test]
fn the_language_and_theme_change_the_open_window_and_the_next_one() {
    journey(|| async {
        let server = FakeServer::start(library());
        let client = Client::start();
        client.reach(&server.address).await;
        client.click("Remember me").await;
        client.sign_in("ann", PASSWORD).await;
        client.open("Settings").await;
        client.choose("Language", "Français").await;
        client.see("Langue").await;
        client
            .wait("the sidebar in French", || {
                (client.sidebar().first()? == "Accueil").then_some(())
            })
            .await;

        let theme = client.window.global::<Theme>();
        let (dark, background) = (theme.get_dark(), theme.get_colors().background);
        client.press(if dark { "Thème clair" } else { "Thème sombre" }).await;
        client.see(if dark { "Thème sombre" } else { "Thème clair" }).await;
        assert_eq!(theme.get_dark(), !dark);
        assert_ne!(theme.get_colors().background, background);
        let saved = Client::saved("appearance.json");
        assert_eq!(saved["language"], "fr");
        assert_eq!(saved["mode"], if dark { "Light" } else { "Dark" });

        let client = client.start_again();
        client.see("Toutes les séries").await;
        assert_eq!(client.window.global::<Theme>().get_dark(), !dark);
    });
}

#[test]
fn a_server_out_of_reach_is_told_and_the_window_goes_on_once_it_is_back() {
    const AWAY: &str = "The server cannot be reached.";
    journey(|| async {
        let server = FakeServer::start(library());
        server.set_offline(true);
        let client = Client::start();
        client.reach(&server.address).await;
        client.see(AWAY).await;
        server.set_offline(false);
        client.press("Continue").await;
        client.see_button("Sign in").await;
        assert!(!client.shows(AWAY));

        client.click("Remember me").await;
        client.sign_in("ann", PASSWORD).await;
        client.click("All series").await;
        client.see("Dungeon Meals").await;
        client
            .wait("the push channel", || (server.channel_count() == 1).then_some(()))
            .await;

        // Dropped while in use: the serie cannot load, the rest of the window still answers.
        server.set_offline(true);
        client.click("Dungeon Meals").await;
        client.see(AWAY).await;
        client.open("Settings").await;
        client.see("Appearance").await;
        client.press("←").await;
        client.see("Dungeon Meals").await;

        // Nothing is clicked: the push channel, back, has the page load again.
        server.set_offline(false);
        client.see("The first door").await;
        client.no_longer_see(AWAY).await;

        // A start without the server keeps the session for a later one.
        server.set_offline(true);
        let client = client.start_again();
        client.see(AWAY).await;
        server.set_offline(false);
        client.press("Continue").await;
        client.see_button("Sign in").await;
        let client = client.start_again();
        client.see("All series").await;
    });
}

#[test]
fn a_new_server_is_claimed_and_given_its_first_save_point_and_features() {
    journey(|| async {
        let server = FakeServer::start(World::default());
        let client = Client::start();
        client.reach(&server.address).await;
        client.see_button("Claim the server").await;
        client.fill("Username", "olga").await;
        client.fill("Password", PASSWORD).await;
        client.fill("Confirm the password", "another").await;
        client.see("The passwords do not match.").await;
        client.fill("Confirm the password", PASSWORD).await;
        client.press("Claim the server").await;

        client.see("Create your first save point").await;
        let folder = format!("{FOLDER}/");
        client.see_button(&folder).await;
        client.fill("Folder path on the server", "/nowhere").await;
        client.press("Create save point").await;
        client.see("Save point path does not exist").await;
        client.press(&folder).await;
        client
            .wait("the path of the folder", || {
                let field = client.find(AccessibleRole::TextInput, "Folder path on the server")?;
                (field.accessible_value()? == "/manga").then_some(())
            })
            .await;
        client.press("Create save point").await;

        client.see("Choose the optional features").await;
        let ranks = || client.find(AccessibleRole::Switch, "Ranks system");
        let switch = client.wait("the switch of the ranks", ranks).await;
        switch.single_click(PointerEventButton::Left).await;
        client
            .wait("the ranks on", || {
                (ranks()?.accessible_checked() == Some(true)).then_some(())
            })
            .await;
        client.press("Continue").await;
        client.see("Features updated successfully.").await;
        client.open("Ranks").await;
        let sent = server.received("PUT", "/api/features");
        assert!(
            sent[0]
                .as_array()
                .unwrap()
                .contains(&json!({ "key": 0, "value": true }))
        );
    });
}

/// Whoever signs in while the server is busy gets the whole sidebar once it answers.
#[test]
fn permissions_that_failed_at_sign_in_are_asked_for_again() {
    journey(|| async {
        const PERMISSIONS: &str = "GET /api/me/permissions";
        let server = FakeServer::start(library());
        server.change(|world| {
            world.answers.insert(PERMISSIONS, (503, Vec::new()));
        });
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;
        client.see("All series").await;

        server.change(|world| {
            world.answers.remove(PERMISSIONS);
        });
        client.open("Tags").await;
    });
}

#[test]
fn the_maximum_age_rating_of_the_home_page_is_picked_on_the_settings_page() {
    journey(|| async {
        let mut world = library();
        world.features = vec![FeatureType::AgeRating];
        // Unrated, at the maximum picked and above it; the last rating is above the user's own.
        world.series[1].age_rating_id = Some(2);
        world.series[2].age_rating_id = Some(1);
        let ratings = json!([
            { "id": 1, "name": "Adult", "value": 18 },
            { "id": 2, "name": "Teen", "value": 12 },
            { "id": 3, "name": "Extreme", "value": 21 },
        ]);
        world.answers.insert("GET /api/age-ratings", ok(ratings));
        let server = FakeServer::start(world);
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;
        client.click("All series").await;
        client.see("Quiet Orbit").await;

        client.open("Settings").await;
        client.choose("Maximum age rating", "Teen").await;
        client
            .wait("the maximum saved", || {
                (Client::saved("appearance.json")["homeMaxAgeRating"] == 12).then_some(())
            })
            .await;
        client.open("Home").await;
        client
            .wait("continue reading asked with the maximum", || {
                let path = "/api/me/continue-reading?count=30&maxAgeRating=12";
                (!server.received("GET", path).is_empty()).then_some(())
            })
            .await;
        client.no_longer_see("Quiet Orbit").await;
        // The libraries are not filtered.
        client.click("All series").await;
        for title in ["Glass Harbor", "Dungeon Meals", "Quiet Orbit"] {
            client.see(title).await;
        }

        client.open("Settings").await;
        let choice = client
            .wait("the choice of the maximum", || {
                client.find(AccessibleRole::Combobox, "Maximum age rating")
            })
            .await;
        assert_eq!(choice.accessible_value().unwrap(), "Teen");
        choice.single_click(PointerEventButton::Left).await;
        client
            .wait("the ratings offered", || client.find(AccessibleRole::ListItem, "Adult"))
            .await;
        assert!(client.find(AccessibleRole::ListItem, "Extreme").is_none());
        client.key(Key::Escape);
        client.choose("Maximum age rating", "No limit").await;
        client
            .wait("no maximum saved", || {
                Client::saved("appearance.json")["homeMaxAgeRating"]
                    .is_null()
                    .then_some(())
            })
            .await;
    });
}

#[test]
fn a_cleanup_is_found_again_from_the_sidebar_and_no_other_starts_before_it_ends() {
    journey(|| async {
        let processing = storage::data_folder().join("processing");
        std::fs::create_dir_all(processing.join("Glass Harbor/Chapter 1")).unwrap();
        let settings = json!({ "processingFolder": processing }).to_string();
        std::fs::write(storage::data_folder().join("upload.json"), settings).unwrap();
        // The cleanup begins by asking for the settings: it lasts as long as they do.
        let stalled = Some("/api/settings");
        let server = FakeServer::start(World { stalled, ..library() });
        let client = Client::start();
        client.reach(&server.address).await;
        client.sign_in("ann", PASSWORD).await;

        client.open("Upload pipeline").await;
        client.press("Start cleanup").await;
        client.see_button("Processing…").await;
        client.open("Tags").await;
        client.see("Comedy").await;
        client.open("Upload pipeline").await;
        client.see_button("Processing…").await;
        server.change(|world| world.stalled = None);
        // The page shown is the one that waited for it.
        client.see("Manual cleanup").await;

        server.change(|world| world.stalled = stalled);
        client.open("Upload pipeline").await;
        client.press("Start cleanup").await;
        client.see_button("Processing…").await;
        client.sign_out("ann").await;
        client.sign_in("ann", PASSWORD).await;
        client.open("Upload pipeline").await;
        let button = client.see_button("Processing…").await;
        assert_eq!(button.accessible_enabled(), Some(false));
        server.change(|world| world.stalled = None);
        // Free again, for the new page to start its own.
        client.press("Start cleanup").await;
        client.see("Manual cleanup").await;
    });
}
