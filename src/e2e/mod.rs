//! End-to-end tests: journeys through the real window of the client, from the pointer and the keys to what is shown,
//! against a server in memory ([`server`]). No display is needed: Slint runs on its testing backend.
//!
//! Slint has one platform a process, bound to its thread, and the client reads its data folder from the environment.
//! So each test starts the test binary again for itself alone, in a folder of its own ([`journey`]), one at a time.
//! In that process the journey is a future on the Slint event loop, as the client's own: what the tokio runtime
//! brings back wakes the same loop, and the journey only waits for what it expects to see ([`Client::wait`]).
//!
//! The views are found by what they read out (accessible role and label), so by the English texts. That takes the
//! debug info `ui/build.rs` adds to the builds without optimizations: these tests do not work with `--release`.

mod journeys;
mod server;

use std::fs::File;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

use crate::app::{self, App};
use crate::storage::{self, DATA_FOLDER_VARIABLE, TestFolder};
use crate::{AppWindow, theme, watch_input};

/// Set in the process of a journey.
const WALKING: &str = "MANAX_CLIENT_E2E";

/// How the process of a journey ends when it went well. Not 0, which is also how it ends when it ran no test.
const ARRIVED: i32 = 42;

/// The longest a journey may take.
const JOURNEY_LIMIT: Duration = Duration::from_secs(180);

/// How long something expected may take to show: longer than the client's retries of the push channel in a journey.
const PATIENCE: Duration = Duration::from_secs(30);

/// As the main thread's of a debug build would need: the views are deep.
const STACK_SIZE: usize = 64 * 1024 * 1024;

/// Larger than the window opens, for whole pages to be shown: what is scrolled away is not found.
const WINDOW_SIZE: slint::LogicalSize = slint::LogicalSize {
    width: 1600.0,
    height: 2000.0,
};

/// Runs `steps`, given as a closure of the test itself, in a process of their own.
fn journey<F>(steps: impl FnOnce() -> F + Send + 'static)
where
    F: Future<Output = ()> + 'static,
{
    if std::env::var_os(WALKING).is_some() {
        walk(steps);
    }
    // "<crate>::e2e::journeys::<test>::{{closure}}", of which libtest names the test without the crate.
    let name = std::any::type_name_of_val(&steps);
    let test = name.strip_suffix("::{{closure}}").unwrap_or(name);
    let test = test.split_once("::").map_or(test, |(_, test)| test);
    launch(test);
}

fn launch(test: &str) {
    // Several windows at once would slow each other down, and take the memory of as many clients.
    static ALONE: Mutex<()> = Mutex::new(());
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);

    let folder = TestFolder::new();
    let data = folder.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    // The language of the texts these tests look for, whatever the one of the system.
    std::fs::write(data.join("appearance.json"), r#"{"language":"en"}"#).unwrap();
    let log = folder.path().join("output.txt");
    let output = File::create(&log).unwrap();

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--include-ignored", "--nocapture", "--test-threads=1"])
        .env(WALKING, "1")
        .env(DATA_FOLDER_VARIABLE, &data)
        // Nothing is read from or written to the user's own folders.
        .env("HOME", folder.path())
        .env("XDG_CONFIG_HOME", folder.path())
        .env("APPDATA", folder.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + JOURNEY_LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if status.and_then(|status| status.code()) != Some(ARRIVED) {
        let output = std::fs::read(&log).unwrap_or_default();
        let end = status.map_or("it took too long".to_owned(), |status| status.to_string());
        panic!("{test}: {end}\n{}", String::from_utf8_lossy(&output));
    }
}

/// Runs the event loop until the steps are done, then ends the process.
fn walk<F>(steps: impl FnOnce() -> F + Send + 'static) -> !
where
    F: Future<Output = ()> + 'static,
{
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_ansi(false)
        .try_init();
    let (sender, arrival) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || {
            i_slint_backend_testing::init_integration_test_with_system_time();
            // A panic of the client's own futures and callbacks unwinds through the loop too.
            let walked = catch_unwind(AssertUnwindSafe(|| {
                slint::spawn_local(async move {
                    steps().await;
                    slint::quit_event_loop().unwrap();
                })
                .unwrap();
                slint::run_event_loop_until_quit().unwrap();
            }));
            let _ = sender.send(walked.is_ok());
            // The futures still waiting need their window: this thread never ends, so that nothing of it is dropped.
            loop {
                std::thread::park();
            }
        })
        .unwrap();
    let arrived = arrival.recv() == Ok(true);
    std::process::exit(if arrived { ARRIVED } else { 1 })
}

/// Runs the timers due and brings the views up to date, as drawing them would.
fn settle() {
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
}

/// Lets the event loop run a moment.
async fn pause() {
    let (sender, passed) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(10), move || {
        let _ = sender.send(());
    });
    let _ = passed.await;
}

/// The window of a client a user started.
struct Client {
    window: AppWindow,
}

impl Client {
    /// As `main` does, without the log files and the desktop entry.
    fn start() -> &'static Self {
        let window = AppWindow::new().unwrap();
        let app = App::new(&window);
        theme::attach(&window, &app.local.appearance);
        app::wire(&app, &window);
        app::start(&app);
        watch_input(&app, &window);
        window.window().set_size(WINDOW_SIZE);
        window.show().unwrap();
        window.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
        // Never dropped, neither the window: the client's futures may still be waiting.
        std::mem::forget(app);
        Box::leak(Box::new(Self { window }))
    }

    /// Closes the window and starts the client again on the same data folder. What the process keeps beside it, the
    /// language, is put back first.
    fn start_again(&self) -> &'static Self {
        self.window.hide().unwrap();
        slint::select_bundled_translation("en").unwrap();
        Self::start()
    }

    /// A file of the data folder.
    fn saved(file: &str) -> serde_json::Value {
        let text = std::fs::read(storage::data_folder().join(file)).unwrap_or_default();
        serde_json::from_slice(&text).unwrap_or_default()
    }

    /// The elements shown with this label.
    fn all(&self, label: &str) -> Vec<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.window, label).collect()
    }

    fn shows(&self, label: &str) -> bool {
        !self.all(label).is_empty()
    }

    fn find(&self, role: AccessibleRole, label: &str) -> Option<ElementHandle> {
        ElementQuery::from_root(&self.window)
            .match_accessible_role(role)
            .match_accessible_label(label)
            .find_first()
    }

    /// Every label shown, to tell what the window was at when a journey fails.
    fn labels(&self) -> Vec<String> {
        let labels = ElementQuery::from_root(&self.window)
            .match_predicate(|element| element.accessible_label().is_some_and(|label| !label.is_empty()))
            .find_all();
        labels
            .iter()
            .filter_map(|element| Some(element.accessible_label()?.to_string()))
            .collect()
    }

    /// Waits for `found` to find something; `what` tells what was missing.
    async fn wait<T>(&self, what: &str, mut found: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            settle();
            if let Some(value) = found() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "waited in vain for {what} on {:?}, which shows {:?}",
                self.window.get_screen(),
                self.labels()
            );
            pause().await;
        }
    }

    async fn see(&self, label: &str) -> ElementHandle {
        self.wait(&format!("“{label}”"), || self.all(label).into_iter().next())
            .await
    }

    async fn no_longer_see(&self, label: &str) {
        self.wait(&format!("“{label}” to go"), || (!self.shows(label)).then_some(()))
            .await;
    }

    async fn see_button(&self, label: &str) -> ElementHandle {
        self.wait(&format!("the button “{label}”"), || {
            self.find(AccessibleRole::Button, label)
        })
        .await
    }

    /// Clicks whatever is shown with this label.
    async fn click(&self, label: &str) {
        self.see(label).await.single_click(PointerEventButton::Left).await;
    }

    /// Clicks a button, once it is enabled.
    async fn press(&self, label: &str) {
        let button = self
            .wait(&format!("the button “{label}” enabled"), || {
                self.find(AccessibleRole::Button, label)
                    .filter(|button| button.accessible_enabled() != Some(false))
            })
            .await;
        button.single_click(PointerEventButton::Left).await;
    }

    /// Opens a page from the sidebar. After a sign-in the entries still move as others come: a click during which this
    /// one moved was lost, and is made again.
    async fn open(&self, entry: &str) {
        let what = format!("“{entry}” in the sidebar");
        loop {
            let element = self.wait(&what, || self.sidebar_entry(entry)).await;
            let place = element.absolute_position();
            element.single_click(PointerEventButton::Left).await;
            settle();
            // Its label changes with the language, never by this click.
            if self
                .sidebar_entry(entry)
                .is_some_and(|element| element.absolute_position() == place)
            {
                return;
            }
        }
    }

    fn sidebar_entry(&self, entry: &str) -> Option<ElementHandle> {
        let mut entries = self.sidebar_entries().into_iter();
        entries.find(|(label, _)| label == entry).map(|(_, element)| element)
    }

    /// The labels of the sidebar's entries, from the top.
    fn sidebar(&self) -> Vec<String> {
        self.sidebar_entries().into_iter().map(|(label, _)| label).collect()
    }

    fn sidebar_entries(&self) -> Vec<(String, ElementHandle)> {
        let entries = ElementQuery::from_root(&self.window)
            .match_inherits("SidebarEntry")
            .find_all();
        entries
            .into_iter()
            .filter_map(|entry| {
                // Its text, before the count beside it.
                let text = entry
                    .query_descendants()
                    .match_accessible_role(AccessibleRole::Text)
                    .find_first()?;
                Some((text.accessible_label()?.to_string(), text))
            })
            .collect()
    }

    /// Clicks in a field and types over what it holds.
    async fn fill(&self, label: &str, text: &str) {
        let field = self
            .wait(&format!("the field “{label}”"), || {
                self.find(AccessibleRole::TextInput, label)
                    .filter(|field| field.accessible_enabled() != Some(false))
            })
            .await;
        field.single_click(PointerEventButton::Left).await;
        self.type_over(label, text).await;
    }

    /// Types over what a field holds, which has the focus already.
    async fn type_over(&self, label: &str, text: &str) {
        let field = self
            .wait(&format!("the field “{label}”"), || {
                self.find(AccessibleRole::TextInput, label)
            })
            .await;
        let held = field.accessible_value().unwrap_or_default().chars().count();
        // On both sides of the cursor, wherever it is: the End key moves it nowhere on macOS.
        for _ in 0..held {
            self.key(Key::Backspace);
            self.key(Key::Delete);
        }
        for letter in text.chars() {
            self.key(letter);
        }
        self.wait(&format!("“{text}” typed in “{label}”"), || {
            let field = self.find(AccessibleRole::TextInput, label)?;
            (field.accessible_value()? == text).then_some(())
        })
        .await;
    }

    fn key(&self, key: impl Into<slint::SharedString>) {
        let text = key.into();
        let window = self.window.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
        settle();
    }

    /// Picks a value of a combo box.
    async fn choose(&self, label: &str, value: &str) {
        let picker = self
            .wait(&format!("the choice “{label}”"), || {
                self.find(AccessibleRole::Combobox, label)
            })
            .await;
        picker.single_click(PointerEventButton::Left).await;
        let choice = self
            .wait(&format!("“{value}” to choose"), || {
                self.find(AccessibleRole::ListItem, value)
            })
            .await;
        choice.single_click(PointerEventButton::Left).await;
    }

    /// Answers the first form, which asks for the server.
    async fn reach(&self, address: &str) {
        self.fill("Server address", address).await;
        self.press("Continue").await;
    }

    async fn sign_in(&self, name: &str, password: &str) {
        self.fill("Username", name).await;
        self.fill("Password", password).await;
        self.press("Sign in").await;
    }

    async fn sign_out(&self, name: &str) {
        self.press(name).await;
        self.click("Sign out").await;
        self.see_button("Sign in").await;
    }
}
