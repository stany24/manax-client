//! The import tab of the server settings: pick a source (only Komga for now), connect
//! to its server, pick libraries and users, run [the migrator](crate::migrator). The state lives in `App`, so the
//! migration keeps running when the tab or the page is left; the window's `MigrationData` global keeps what is shown.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use manax_library::api::ManaxApi;
use manax_library::dto::action::Action;
use manax_library::dto::feature::FeatureType;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::import_run::{ImportRun, Update};
use crate::komga::{self, Komga, Library, User};
use crate::migrator::{Event, Failure, MigrationJob, Plan, Step, UserMapping};
use crate::ui_int::{to_ui, ui_index};
use crate::{
    AppWindow, CreatedUserRow, MigrationData, MigrationLibraryRow, MigrationStepRow, MigrationUserRow, Texts, notices,
};

/// How many of the last chapters tell the pace: enough to even out their sizes, few enough to follow a change.
const PACE_CHAPTERS: usize = 100;
/// Fewer chapters than this say too little of the pace.
const MIN_PACE_CHAPTERS: usize = 10;

/// The state of the migration tab, on the UI thread.
#[derive(Default)]
pub struct Migration {
    run: ImportRun<MigrationJob>,
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    komga: Option<Komga>,
    connecting: bool,
    libraries: Vec<Library>,
    users: Vec<User>,
    /// The users of the Manax server a Komga user can be mapped to; the user rows count from 1 (0 creates).
    targets: Vec<(i64, String)>,
    steps: Vec<Step>,
    library_rows: Rc<VecModel<MigrationLibraryRow>>,
    user_rows: Rc<VecModel<MigrationUserRow>>,
    step_rows: Rc<VecModel<MigrationStepRow>>,
    created_rows: Rc<VecModel<CreatedUserRow>>,
    pace: Pace,
}

/// When the upload of the chapters started, then when each of the last ones was done.
#[derive(Default)]
struct Pace(VecDeque<Instant>);

impl Pace {
    /// The minutes left, rounded up, once `current` of `total` chapters are done; 0 while the pace is not known.
    fn minutes_left(&mut self, current: usize, total: usize, now: Instant) -> i32 {
        if current == 0 {
            self.0.clear();
        }
        self.0.push_back(now);
        if self.0.len() > PACE_CHAPTERS + 1 {
            self.0.pop_front();
        }
        let chapters = self.0.len() - 1;
        if chapters < MIN_PACE_CHAPTERS || current >= total {
            return 0;
        }
        let each = (now - self.0[0]).as_secs_f64() / chapters as f64;
        ((each * (total - current) as f64 / 60.0).ceil() as i32).max(1)
    }
}

/// Who may start a migration: it creates series and uploads chapters.
pub fn allowed(app: &App) -> bool {
    app.store().allows_action(Action::Migrate)
}

/// Warns that the authors are left out while the `Persons` feature is off.
pub fn follow_features(app: &App) {
    app.window()
        .global::<MigrationData>()
        .set_persons_off(!app.store().feature(FeatureType::Persons));
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<MigrationData>();
    {
        let state = app.migration.state.borrow();
        data.set_libraries(ModelRc::from(state.library_rows.clone()));
        data.set_users(ModelRc::from(state.user_rows.clone()));
        data.set_steps(ModelRc::from(state.step_rows.clone()));
        data.set_created_users(ModelRc::from(state.created_rows.clone()));
    }
    let on = |work: fn(&Rc<App>)| bind!(app, |app| work(&app));
    data.on_connect(on(connect));
    data.on_start(on(start));
    data.on_cancel(on(|app| app.migration.run.cancel()));
    data.on_select_libraries(bind!(app, |app, selected| {
        let rows = app.migration.state.borrow().library_rows.clone();
        for index in 0..rows.row_count() {
            toggle_library(&rows, index, selected);
        }
    }));
    data.on_select_users(bind!(app, |app, selected| {
        let rows = app.migration.state.borrow().user_rows.clone();
        for index in 0..rows.row_count() {
            toggle_user(&rows, index, selected);
        }
    }));
    data.on_toggle_library(bind!(app, |app, index, selected| {
        let rows = app.migration.state.borrow().library_rows.clone();
        if let Some(index) = ui_index(index) {
            toggle_library(&rows, index, selected);
        }
    }));
    data.on_toggle_user(bind!(app, |app, index, selected| {
        let rows = app.migration.state.borrow().user_rows.clone();
        if let Some(index) = ui_index(index) {
            toggle_user(&rows, index, selected);
        }
    }));
    data.on_set_user_target(bind!(app, |app, index, target| {
        let rows = app.migration.state.borrow().user_rows.clone();
        if let Some(index) = ui_index(index)
            && let Some(mut row) = rows.row_data(index)
        {
            row.target = target;
            rows.set_row_data(index, row);
        }
    }));
}

fn toggle_library(rows: &VecModel<MigrationLibraryRow>, index: usize, selected: bool) {
    if let Some(mut row) = rows.row_data(index) {
        row.selected = selected;
        rows.set_row_data(index, row);
    }
}

fn toggle_user(rows: &VecModel<MigrationUserRow>, index: usize, selected: bool) {
    if let Some(mut row) = rows.row_data(index) {
        row.selected = selected;
        rows.set_row_data(index, row);
    }
}

/// Stops a running migration and forgets the connection, the lists and the password: the session is over.
pub fn reset(app: &Rc<App>) {
    app.migration.run.reset();
    let mut state = app.migration.state.borrow_mut();
    *state = State {
        library_rows: state.library_rows.clone(),
        user_rows: state.user_rows.clone(),
        step_rows: state.step_rows.clone(),
        created_rows: state.created_rows.clone(),
        ..State::default()
    };
    state.library_rows.set_vec(Vec::new());
    state.user_rows.set_vec(Vec::new());
    state.step_rows.set_vec(Vec::new());
    state.created_rows.set_vec(Vec::new());
    let window = app.window();
    let data = window.global::<MigrationData>();
    data.set_password(Default::default());
    data.set_status(Default::default());
    data.set_connecting(false);
    data.set_connected(false);
    data.set_running(false);
    data.set_server_open(true);
    data.set_libraries_open(true);
    data.set_users_open(true);
    data.set_migration_open(true);
    data.set_progress_open(true);
    data.set_created_open(true);
}

/// What a connection loaded.
struct Loaded {
    komga: Komga,
    libraries: Vec<Library>,
    users: Vec<User>,
    targets: Vec<(i64, String)>,
}

async fn load(api: Arc<ManaxApi>, host: String, username: String, password: String) -> Result<Loaded, komga::Error> {
    let komga = Komga::connect(&host, &username, &password).await?;
    let libraries = komga.libraries().await?;
    let users = komga.users().await?;
    // Without `ReadUsers`, every Komga user can only be created.
    let mut targets = Vec::new();
    if let Ok(ids) = api.user_ids().await {
        for id in ids {
            if let Ok(user) = api.user(id).await {
                targets.push((id, user.username));
            }
        }
    }
    Ok(Loaded {
        komga,
        libraries,
        users,
        targets,
    })
}

fn connect(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    let window = app.window();
    let data = window.global::<MigrationData>();
    if app.migration.state.borrow().connecting || app.migration.run.running() {
        return;
    }
    let host = data.get_host().to_string();
    if !komga::is_address(&host) {
        data.set_status("MigrationInvalidUrl".into());
        return;
    }
    data.set_status(Default::default());
    data.set_connected(false);
    data.set_connecting(true);
    {
        let mut state = app.migration.state.borrow_mut();
        state.connecting = true;
        state.komga = None;
    }
    let (username, password) = (data.get_username().to_string(), data.get_password().to_string());
    let loading = app.migration.run.load(load(api, host, username, password));
    let app = app.clone();
    App::spawn(async move {
        // A reset or a newer connection made this one stale.
        let Some(result) = loading.await else { return };
        let window = app.window();
        let data = window.global::<MigrationData>();
        data.set_connecting(false);
        let mut state = app.migration.state.borrow_mut();
        state.connecting = false;
        match result {
            Ok(loaded) => show_loaded(&window, &mut state, loaded),
            Err(error) => {
                tracing::warn!("Komga connection failed: {error}");
                data.set_status("MigrationConnectionFailed".into());
            }
        }
    });
}

fn show_loaded(window: &AppWindow, state: &mut State, loaded: Loaded) {
    let data = window.global::<MigrationData>();
    state.library_rows.set_vec(
        loaded
            .libraries
            .iter()
            .map(|library| MigrationLibraryRow {
                name: library.name.as_str().into(),
                selected: true,
            })
            .collect::<Vec<_>>(),
    );
    state.user_rows.set_vec(
        loaded
            .users
            .iter()
            .map(|user| MigrationUserRow {
                email: user.email.as_str().into(),
                selected: false,
                // The Manax user of the same name, else a new one.
                target: loaded
                    .targets
                    .iter()
                    .position(|(_, name)| name.eq_ignore_ascii_case(&user.email))
                    .map_or(0, |index| to_ui(index).saturating_add(1)),
            })
            .collect::<Vec<_>>(),
    );
    let create = window.global::<Texts>().invoke_text("MigrationCreateUser".into());
    let names: Vec<slint::SharedString> = std::iter::once(create)
        .chain(loaded.targets.iter().map(|(_, name)| name.as_str().into()))
        .collect();
    data.set_user_targets(ModelRc::from(Rc::new(VecModel::from(names))));
    data.set_connected(true);
    data.set_server_open(false);
    data.set_libraries_open(true);
    data.set_users_open(true);
    data.set_migration_open(true);
    state.komga = Some(loaded.komga);
    state.libraries = loaded.libraries;
    state.users = loaded.users;
    state.targets = loaded.targets;
}

fn start(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    let window = app.window();
    let data = window.global::<MigrationData>();
    let mut state = app.migration.state.borrow_mut();
    let Some(komga) = state.komga.clone() else { return };
    if app.migration.run.running() {
        return;
    }
    let libraries: Vec<Library> = state
        .library_rows
        .iter()
        .zip(&state.libraries)
        .filter(|(row, _)| row.selected)
        .map(|(_, library)| library.clone())
        .collect();
    let users: Vec<UserMapping> = state
        .user_rows
        .iter()
        .zip(&state.users)
        .filter(|(row, _)| row.selected)
        .map(|(row, user)| UserMapping {
            user: user.clone(),
            target: usize::try_from(row.target - 1)
                .ok()
                .and_then(|index| state.targets.get(index).cloned()),
        })
        .collect();
    let persons = app.store().feature(FeatureType::Persons);
    let steps = Step::all(!libraries.is_empty(), !users.is_empty(), persons);
    if steps.is_empty() {
        data.set_status("MigrationNothingSelected".into());
        return;
    }

    data.set_status(Default::default());
    data.set_running(true);
    data.set_libraries_open(false);
    data.set_users_open(false);
    data.set_progress_open(true);
    data.set_created_open(true);
    state.step_rows.set_vec(
        steps
            .iter()
            .map(|step| MigrationStepRow {
                key: step.key().into(),
                state: 0,
                current: 0,
                total: 0,
                minutes_left: 0,
                error: Default::default(),
                error_first: Default::default(),
                error_second: Default::default(),
            })
            .collect::<Vec<_>>(),
    );
    state.steps = steps;
    state.created_rows.set_vec(Vec::new());

    let plan = Plan {
        libraries,
        users,
        concurrent_uploads: (!data.get_auto_uploads()).then(|| usize::try_from(data.get_max_uploads()).unwrap_or(1)),
        override_existing_chapters: data.get_override_chapters(),
        persons,
    };
    drop(state);
    tracing::info!("starting the Komga migration");
    let handler = app.clone();
    let Ok(pump) = app
        .migration
        .run
        .start(MigrationJob { api, komga, plan }, move |update| {
            handle(&handler, update)
        })
    else {
        return;
    };
    App::spawn(pump);
}

fn handle(app: &Rc<App>, update: Update<MigrationJob>) {
    let mut state = app.migration.state.borrow_mut();
    match update {
        Update::Question(never) => match never {},
        Update::Event(event) => handle_event(&mut state, event),
        Update::Finished(result) => {
            let rows = state.step_rows.clone();
            drop(state);
            let window = app.window();
            window.global::<MigrationData>().set_running(false);
            finished(app, &rows, result);
        }
    }
}

fn handle_event(state: &mut State, event: Event) {
    match event {
        Event::Progress { step, current, total } => {
            let minutes_left = match step {
                Step::Chapters => state.pace.minutes_left(current, total, Instant::now()),
                _ => 0,
            };
            update(state, step, |row| {
                row.state = 1;
                row.current = count(current);
                row.total = count(total);
                row.minutes_left = minutes_left;
            });
        }
        Event::Completed { step, total } => update(state, step, |row| {
            row.state = 2;
            row.current = count(total);
            row.total = count(total);
        }),
        Event::UserCreated { username, password } => state.created_rows.push(CreatedUserRow {
            username: username.as_str().into(),
            password: password.as_str().into(),
        }),
    }
}

fn finished(app: &Rc<App>, rows: &VecModel<MigrationStepRow>, result: Result<(), Failure>) {
    let running = (0..rows.row_count()).find(|&index| rows.row_data(index).is_some_and(|row| row.state == 1));
    match result {
        Ok(()) => {
            tracing::info!("the Komga migration finished");
            app.window().global::<MigrationData>().set_migration_open(false);
            notices::show(app, "MigrationFinished");
        }
        Err(Failure::Cancelled) => {
            tracing::info!("the Komga migration was cancelled");
            if let Some(index) = running
                && let Some(mut row) = rows.row_data(index)
            {
                row.state = 4;
                rows.set_row_data(index, row);
            }
        }
        Err(Failure::Step(error)) => {
            tracing::warn!("the Komga migration failed: {}", error.key);
            if let Some(index) = running
                && let Some(mut row) = rows.row_data(index)
            {
                row.state = 3;
                row.error = error.key.into();
                row.error_first = error.first.as_str().into();
                row.error_second = error.second.as_str().into();
                rows.set_row_data(index, row);
            }
            notices::show(app, "MigrationFailed");
        }
    }
}

fn update(state: &State, step: Step, change: impl FnOnce(&mut MigrationStepRow)) {
    let Some(index) = state.steps.iter().position(|candidate| *candidate == step) else {
        return;
    };
    if let Some(mut row) = state.step_rows.row_data(index) {
        change(&mut row);
        state.step_rows.set_row_data(index, row);
    }
}

fn count(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_time_left_follows_the_pace_of_the_last_chapters() {
        let mut now = Instant::now();
        let mut pace = Pace::default();
        assert_eq!(pace.minutes_left(0, 1000, now), 0);
        let mut advance = |pace: &mut Pace, chapters: std::ops::RangeInclusive<usize>, seconds: u64| {
            let mut left = 0;
            for done in chapters {
                now += Duration::from_secs(seconds);
                left = pace.minutes_left(done, 1000, now);
            }
            left
        };
        assert_eq!(advance(&mut pace, 1..=9, 6), 0, "too few to tell");
        assert_eq!(advance(&mut pace, 10..=10, 6), 99, "990 chapters of 6 s");
        assert_eq!(advance(&mut pace, 11..=400, 60), 600, "the first ones no longer count");
        assert_eq!(advance(&mut pace, 401..=999, 1), 1, "never none while some are left");
        assert_eq!(advance(&mut pace, 1000..=1000, 1), 0);
        assert_eq!(advance(&mut pace, 0..=5, 1), 0, "another run starts over");
    }
}
