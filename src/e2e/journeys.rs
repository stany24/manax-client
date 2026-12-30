//! The journeys. Each reads as what a user does and sees; the server holds three series and one tag.

use i_slint_backend_testing::AccessibleRole;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::Status;
use manax_library::dto::user::UserRole;
use manax_library::notification::Notification;
use serde_json::json;
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton};

use super::server::{Account, FOLDER, FakeServer, World, chapter, serie, tag};
use super::{Client, journey};
use crate::{Screen, Section, Theme};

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

/// A suspected bug of the client, which this test shows until it is settled: `sidebar::load_permissions` runs once, at
/// sign-in. When it fails, nothing says so, and the sidebar stays bare even once the server is back.
#[test]
#[ignore = "suspected bug: permissions that failed to load at sign-in are never asked again"]
fn suspected_bug_permissions_that_failed_at_sign_in_come_with_the_next_connection() {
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
        client
            .wait("the push channel", || (server.channel_count() == 1).then_some(()))
            .await;

        server.change(|world| {
            world.answers.remove(PERMISSIONS);
        });
        server.drop_channels();
        client
            .wait("the push channel again", || (server.channel_count() == 1).then_some(()))
            .await;
        client.open("Tags").await;
    });
}
