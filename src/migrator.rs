//! The Komga migration itself: libraries and users, then the persons, tags, series and
//! chapters with their Komga dates, then the reading progress of the Komga account in use and, given Komga's database, of
//! the users selected. Runs on the tokio runtime and reports on a channel; the page that shows it is in
//! [migration.rs](migration.rs).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::chrono::{DateTime, Utc};
use manax_library::dto::chapter::{ChapterTitleDto, MAX_CHAPTER_TITLES, NewChapterDto};
use manax_library::dto::library::LibraryCreateDto;
use manax_library::dto::limits::PasswordRulesDto;
use manax_library::dto::person_role::PersonRoleDto;
use manax_library::dto::read::ReadCreateDto;
use manax_library::dto::serie::{AlternativeTitleDto, SerieCreateDto, SeriePersonDto, SerieUpdateDto, Status};
use manax_library::dto::user::{UserCreateDto, UserRole};
use manax_library::logging::LogName;
use manax_library::password;
use reqwest::StatusCode;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::creation;
use crate::import_run::{Link, Runner};
use crate::komga::{Author, Book, Komga, Library, ReadProgress, Serie, User};
use crate::komga_db;
use crate::prepare;
use crate::upload_limit::{self, UploadLimit};

const MAX_SERIE_UPDATE_ATTEMPTS: u32 = 4;
const MAX_CONCURRENT_SERIE_UPDATES: usize = 8;
const MAX_DOWNLOAD_ATTEMPTS: u32 = 4;
const MAX_SERIES_PER_REQUEST: usize = 1000;
const MAX_CHAPTERS_PER_REQUEST: usize = 1000;
const RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Step {
    Database,
    Libraries,
    Users,
    FetchingSeries,
    PersonRoles,
    Persons,
    Tags,
    Series,
    FetchingChapters,
    Chapters,
    ChapterNames,
    Reads,
}

impl Step {
    /// The key of the step's text in `ui/migration.slint`.
    pub fn key(self) -> &'static str {
        match self {
            Step::Database => "Database",
            Step::Libraries => "Libraries",
            Step::Users => "Users",
            Step::FetchingSeries => "FetchingSeries",
            Step::PersonRoles => "PersonRoles",
            Step::Persons => "Persons",
            Step::Tags => "Tags",
            Step::Series => "Series",
            Step::FetchingChapters => "FetchingChapters",
            Step::Chapters => "Chapters",
            Step::ChapterNames => "ChapterNames",
            Step::Reads => "Reads",
        }
    }

    /// The steps a migration of these goes through, in order; the persons and their roles only with `persons`, the
    /// reading of Komga's database only with `database`.
    pub fn all(libraries: bool, users: bool, persons: bool, database: bool) -> Vec<Step> {
        let mut steps = Vec::new();
        if database {
            steps.push(Step::Database);
        }
        if libraries {
            steps.push(Step::Libraries);
        }
        if users {
            steps.push(Step::Users);
        }
        if libraries {
            steps.extend([Step::FetchingSeries, Step::FetchingChapters]);
            if persons {
                steps.extend([Step::PersonRoles, Step::Persons]);
            }
            steps.extend([
                Step::Tags,
                Step::Series,
                Step::Chapters,
                Step::ChapterNames,
                Step::Reads,
            ]);
        }
        steps
    }
}

/// Why a step failed: a key of the failure texts, then the two values its text shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepError {
    pub key: &'static str,
    pub first: String,
    pub second: String,
}

#[derive(Debug)]
pub enum Event {
    Progress {
        step: Step,
        current: usize,
        total: usize,
    },
    Completed {
        step: Step,
        total: usize,
    },
    /// The step failed and the migration goes on without it.
    Failed {
        step: Step,
        error: StepError,
    },
    /// The chapters are about to be uploaded, of this size in all.
    Uploading {
        bytes: u64,
    },
    /// A chapter was uploaded, before the progress it makes.
    Uploaded {
        bytes: u64,
    },
    UserCreated {
        username: String,
        password: String,
    },
}

#[derive(Debug)]
pub enum Failure {
    Cancelled,
    Step(StepError),
}

type Outcome<T> = Result<T, Failure>;

fn fail(key: &'static str, first: impl Into<String>, second: impl Into<String>) -> Failure {
    Failure::Step(StepError {
        key,
        first: first.into(),
        second: second.into(),
    })
}

/// A failure of the Manax server: the second value is the key of its text.
fn api_fail(key: &'static str, first: impl Into<String>, error: &ApiError) -> Failure {
    fail(key, first, error.key())
}

/// A Komga user and who it becomes.
#[derive(Debug, Clone)]
pub struct UserMapping {
    pub user: User,
    /// The Manax user it is mapped to, `None` to create one.
    pub target: Option<(i64, String)>,
}

pub struct Plan {
    pub libraries: Vec<Library>,
    pub users: Vec<UserMapping>,
    /// The chapters sent at once, `None` to adjust it to the best throughput.
    pub concurrent_uploads: Option<usize>,
    pub override_existing_chapters: bool,
    /// The chapters take their Komga titles. Off, they have none, and those an earlier migration gave are removed.
    pub chapter_names: bool,
    /// The `Persons` feature is on: the authors are migrated as persons and credited. Off, they are left out.
    pub persons: bool,
    /// Komga's database, to migrate the reading progress of the users selected too. For the owner alone.
    pub database: Option<PathBuf>,
}

/// The migration as a run of [`crate::import_run`].
pub struct MigrationJob {
    pub api: Arc<ManaxApi>,
    pub komga: Komga,
    pub plan: Plan,
}

impl Runner for MigrationJob {
    type Event = Event;
    type Question = std::convert::Infallible;
    type Answer = std::convert::Infallible;
    type Failure = Failure;

    async fn run(self, events: Link<Self>, cancelled: Arc<AtomicBool>) -> Result<(), Failure> {
        Migrator::new(self.api, self.komga, self.plan, events, cancelled)
            .run()
            .await
    }
}

pub struct Migrator {
    api: Arc<ManaxApi>,
    komga: Komga,
    plan: Plan,
    events: Link<MigrationJob>,
    cancelled: Arc<AtomicBool>,
}

/// A chapter to send.
#[derive(Clone)]
struct ChapterUpload {
    serie_title: String,
    serie_id: i64,
    book: Book,
    replace: bool,
}

/// What a Komga serie gives the serie it became.
struct SerieWork {
    komga_id: String,
    title: String,
    update: SerieUpdateDto,
}

/// The chapters read in Komga of a serie, by number.
struct SerieReads {
    serie_title: String,
    serie_id: i64,
    users: Vec<UserReads>,
}

/// The chapters a user read, by number.
struct UserReads {
    /// The Manax user, `None` for the one signed in.
    user_id: Option<i64>,
    progress: HashMap<u32, ReadProgress>,
}

/// A Komga user whose reading progress comes from the database.
struct Reader {
    user_id: i64,
    /// By book id.
    progress: HashMap<String, ReadProgress>,
}

/// The Komga books of the chapters a serie already had, by number.
struct SerieNames {
    serie_title: String,
    serie_id: i64,
    books: HashMap<u32, Book>,
}

struct ReadMigration {
    user_id: Option<i64>,
    serie_title: String,
    serie_id: i64,
    number: u32,
    chapter_id: i64,
    page: u32,
    date: DateTime<Utc>,
}

impl Migrator {
    pub fn new(
        api: Arc<ManaxApi>,
        komga: Komga,
        plan: Plan,
        events: Link<MigrationJob>,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            api,
            komga,
            plan,
            events,
            cancelled,
        }
    }

    fn report(&self, step: Step, current: usize, total: usize) {
        self.events.send(Event::Progress { step, current, total });
    }

    /// Each library is loaded in one go: how many are done, or of only one, that it is going on.
    fn report_library(&self, step: Step, done: usize) {
        let total = self.plan.libraries.len();
        self.report(step, done, if total > 1 { total } else { 0 });
    }

    fn complete(&self, step: Step, total: usize) {
        self.events.send(Event::Completed { step, total });
    }

    fn check(&self) -> Outcome<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(Failure::Cancelled)
        } else {
            Ok(())
        }
    }

    pub async fn run(self) -> Outcome<()> {
        // First: a wrong file stops the migration before it changes anything.
        let mut progress = self.read_database().await?;
        self.create_libraries().await?;
        let readers = self
            .migrate_users()
            .await?
            .into_iter()
            .filter_map(|(komga_id, user_id)| {
                let progress = progress.remove(&komga_id)?;
                Some(Reader { user_id, progress })
            })
            .collect::<Vec<_>>();
        if self.plan.libraries.is_empty() {
            return Ok(());
        }

        let mut series = Vec::new();
        for (done, library) in self.plan.libraries.iter().enumerate() {
            self.check()?;
            self.report_library(Step::FetchingSeries, done);
            let found = self.komga.series(library).await;
            series.extend(found.map_err(|error| komga_fail("SeriesLoadFailed", &error))?);
        }
        self.complete(Step::FetchingSeries, series.len());
        let books = self.fetch_books().await?;

        let roles = if self.plan.persons {
            let roles = self.create_person_roles(&series).await?;
            self.create_persons(&series).await?;
            roles
        } else {
            Vec::new()
        };
        self.create_tags(&series).await?;

        let serie_map = self.create_series(&series, &books, &roles).await?;
        let (names, reads) = self.upload_chapters(&series, &books, &serie_map, &readers).await?;
        match self.migrate_names(&names).await {
            Err(Failure::Step(error)) => {
                tracing::warn!("the chapter names were not updated: {}", error.key);
                let step = Step::ChapterNames;
                self.events.send(Event::Failed { step, error });
            }
            outcome => outcome?,
        }
        self.migrate_reads(&reads).await
    }

    async fn fetch_books(&self) -> Outcome<HashMap<String, Vec<Book>>> {
        let mut total = 0;
        let mut books: HashMap<String, Vec<Book>> = HashMap::new();
        for (done, library) in self.plan.libraries.iter().enumerate() {
            self.check()?;
            self.report_library(Step::FetchingChapters, done);
            let found = self.komga.books(library).await;
            for book in found.map_err(|error| komga_fail("ChaptersFetchFailed", &error))? {
                total += 1;
                books.entry(book.series_id.clone()).or_default().push(book);
            }
        }
        self.check()?;
        self.complete(Step::FetchingChapters, total);
        Ok(books)
    }

    async fn read_database(&self) -> Outcome<komga_db::Progress> {
        let Some(path) = self.plan.database.clone() else {
            return Ok(HashMap::new());
        };
        self.report(Step::Database, 0, 0);
        let users: Vec<String> = self.plan.users.iter().map(|mapping| mapping.user.id.clone()).collect();
        let progress = tokio::task::spawn_blocking(move || komga_db::read(&path, &users))
            .await
            .expect("the database task panicked")
            .map_err(|error| match error {
                komga_db::Error::OtherServer => fail("DatabaseMismatch", "", ""),
                komga_db::Error::Unreadable(error) => {
                    tracing::warn!("the Komga database could not be read: {error}");
                    fail("DatabaseFailed", "", "")
                }
            })?;
        self.complete(Step::Database, progress.values().map(HashMap::len).sum());
        Ok(progress)
    }

    async fn create_libraries(&self) -> Outcome<()> {
        let libraries = &self.plan.libraries;
        if libraries.is_empty() {
            return Ok(());
        }
        let total = libraries.len();
        self.report(Step::Libraries, 0, total);
        for (done, library) in libraries.iter().enumerate() {
            self.check()?;
            self.report(Step::Libraries, done, total);
            let create = LibraryCreateDto {
                name: library.name.clone(),
                age_rating_id: None,
            };
            ensure_created(
                self.api.create_library(&create).await,
                ErrorCode::LibraryAlreadyExists,
                "LibraryFailed",
                &library.name,
            )?;
        }
        self.complete(Step::Libraries, total);
        Ok(())
    }

    /// Returns, with Komga's database, the Komga id and the Manax id of each user.
    async fn migrate_users(&self) -> Outcome<Vec<(String, i64)>> {
        let users = &self.plan.users;
        let mut ids = Vec::new();
        if users.is_empty() {
            return Ok(ids);
        }
        let total = users.len();
        self.report(Step::Users, 0, total);
        let age_rating_id = self.lowest_age_rating().await;
        // A server which does not tell its rules checks the password itself.
        let rules = self
            .api
            .password_rules()
            .await
            .unwrap_or(PasswordRulesDto { min_length: 0 });
        for (done, mapping) in users.iter().enumerate() {
            self.check()?;
            self.report(Step::Users, done, total);
            if let Some((id, name)) = &mapping.target {
                tracing::info!(
                    "mapped the Komga user {} to {}",
                    LogName::email(&mapping.user.email),
                    LogName::user(*id, name)
                );
                ids.push((mapping.user.id.clone(), *id));
                continue;
            }
            let username = mapping.user.email.clone();
            let password = password::generate(&rules);
            let create = UserCreateDto {
                role: if mapping.user.is_admin() {
                    UserRole::Admin
                } else {
                    UserRole::User
                },
                username: username.clone(),
                password: password.clone(),
                age_rating_id,
            };
            match self.api.create_user(&create).await {
                Ok(id) => {
                    ids.push((mapping.user.id.clone(), id));
                    self.events.send(Event::UserCreated { username, password });
                }
                Err(error) if error.code() == Some(ErrorCode::UserAlreadyExists) => {
                    if self.plan.database.is_some() {
                        let id = self.user_id(&username).await?;
                        ids.push((mapping.user.id.clone(), id));
                    }
                }
                Err(error) => return Err(api_fail("UserFailed", username, &error)),
            }
        }
        self.complete(Step::Users, total);
        Ok(ids)
    }

    /// The id of the Manax user of this name, which the server says exists.
    async fn user_id(&self, username: &str) -> Outcome<i64> {
        let load = |error: &ApiError| api_fail("UserFailed", username, error);
        for id in self.api.user_ids().await.map_err(|error| load(&error))? {
            let user = self.api.user(id).await.map_err(|error| load(&error))?;
            if user.username.eq_ignore_ascii_case(username) {
                return Ok(id);
            }
        }
        Err(fail("UserFailed", username, "Unexpected"))
    }

    /// With the age rating feature on, users need a valid rating: the lowest. Off, the endpoint is gated and the server
    /// gives the highest to a user created with 0.
    async fn lowest_age_rating(&self) -> i64 {
        match self.api.age_ratings().await {
            Ok(ratings) => ratings
                .iter()
                .min_by_key(|rating| rating.value)
                .map_or(0, |rating| rating.id),
            Err(_) => 0,
        }
    }

    async fn create_person_roles(&self, series: &[Serie]) -> Outcome<Vec<PersonRoleDto>> {
        let mut names: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for author in series.iter().flat_map(Serie::authors) {
            if seen.insert(author.role.as_str()) {
                names.push(&author.role);
            }
        }
        self.report(Step::PersonRoles, 0, names.len());
        for (done, name) in names.iter().enumerate() {
            self.check()?;
            self.report(Step::PersonRoles, done, names.len());
            creation::create_role(&self.api, name)
                .await
                .map_err(|error| api_fail("PersonRoleFailed", *name, &error))?;
        }
        let roles = self
            .api
            .person_roles()
            .await
            .map_err(|error| api_fail("PersonRolesLoadFailed", "", &error))?;
        self.complete(Step::PersonRoles, names.len());
        Ok(roles)
    }

    async fn person_map(&self) -> Outcome<HashMap<String, i64>> {
        let persons = self
            .api
            .persons()
            .await
            .map_err(|error| api_fail("PersonsLoadFailed", "", &error))?;
        let mut map = HashMap::new();
        for person in persons {
            map.entry(person_key(&person.first_name, &person.last_name, &person.pseudonym))
                .or_insert(person.id);
        }
        Ok(map)
    }

    async fn create_persons(&self, series: &[Serie]) -> Outcome<()> {
        let mut authors: Vec<&Author> = Vec::new();
        let mut distinct = HashSet::new();
        for author in series.iter().flat_map(Serie::authors) {
            if distinct.insert(author) {
                authors.push(author);
            }
        }
        self.report(Step::Persons, 0, authors.len());
        let mut seen: HashSet<String> = self.person_map().await?.into_keys().collect();
        for (done, author) in authors.iter().enumerate() {
            self.check()?;
            self.report(Step::Persons, done, authors.len());
            let (first_name, last_name, pseudonym) = author.name_parts();
            if !seen.insert(person_key(&first_name, &last_name, &pseudonym)) {
                continue;
            }
            creation::create_person(&self.api, &author.name)
                .await
                .map_err(|error| api_fail("PersonFailed", author.name.as_str(), &error))?;
        }
        self.complete(Step::Persons, authors.len());
        Ok(())
    }

    async fn tag_map(&self) -> Outcome<HashMap<String, i64>> {
        let load = |error: &ApiError| api_fail("TagsLoadFailed", "", error);
        let mut map = HashMap::new();
        for id in self.api.tag_ids().await.map_err(|error| load(&error))? {
            let tag = self.api.tag(id).await.map_err(|error| load(&error))?;
            map.insert(tag.name.to_lowercase(), id);
        }
        Ok(map)
    }

    async fn create_tags(&self, series: &[Serie]) -> Outcome<()> {
        let mut tags: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for tag in series.iter().flat_map(|serie| &serie.metadata.tags) {
            let tag = tag.trim();
            if !tag.is_empty() && seen.insert(tag.to_lowercase()) {
                tags.push(tag.to_owned());
            }
        }
        self.report(Step::Tags, 0, tags.len());
        let existing = self.tag_map().await?;
        for (done, tag) in tags.iter().enumerate() {
            self.check()?;
            self.report(Step::Tags, done, tags.len());
            if existing.contains_key(&tag.to_lowercase()) {
                continue;
            }
            creation::create_tag(&self.api, tag)
                .await
                .map_err(|error| api_fail("TagFailed", tag.as_str(), &error))?;
        }
        self.complete(Step::Tags, tags.len());
        Ok(())
    }

    async fn library_map(&self) -> Outcome<HashMap<String, i64>> {
        let load = |error: &ApiError| api_fail("LibrariesLoadFailed", "", error);
        let mut by_name = HashMap::new();
        for id in self.api.library_ids().await.map_err(|error| load(&error))? {
            let library = self.api.library(id).await.map_err(|error| load(&error))?;
            by_name.insert(library.name, id);
        }
        Ok(self
            .plan
            .libraries
            .iter()
            .filter_map(|library| Some((library.id.clone(), *by_name.get(&library.name)?)))
            .collect())
    }

    /// The titles of the series the server has, to the first of each.
    async fn existing_series(&self) -> Outcome<HashMap<String, i64>> {
        let load = |error: &ApiError| api_fail("SeriesLoadFailed", "", error);
        let ids = self.api.serie_ids().await.map_err(|error| load(&error))?;
        let mut map = HashMap::new();
        for batch in ids.chunks(MAX_SERIES_PER_REQUEST) {
            self.check()?;
            for serie in self.api.series(batch).await.map_err(|error| load(&error))? {
                map.entry(serie.title).or_insert(serie.id);
            }
        }
        Ok(map)
    }

    async fn create_series(
        &self,
        series: &[Serie],
        books: &HashMap<String, Vec<Book>>,
        roles: &[PersonRoleDto],
    ) -> Outcome<HashMap<String, i64>> {
        self.report(Step::Series, 0, series.len());
        let libraries = self.library_map().await?;
        let persons = if self.plan.persons {
            self.person_map().await?
        } else {
            HashMap::new()
        };
        let tags = self.tag_map().await?;
        let existing = self.existing_series().await?;

        // Komga series sharing a title become one. Each is created then updated before the next takes its place, a few
        // at a time as Komga is slow to send each poster, so that the progress follows what is created.
        let mut groups: Vec<Vec<SerieWork>> = Vec::new();
        let mut group_of: HashMap<&str, usize> = HashMap::new();
        for serie in series {
            let title = serie.title();
            let created = books
                .get(&serie.id)
                .map(|books| books.iter().filter_map(|book| book.created));
            let update = SerieUpdateDto {
                title: title.to_owned(),
                description: serie.metadata.summary.clone(),
                library_id: libraries.get(&serie.library_id).copied(),
                status: map_status(&serie.metadata.status),
                tag_ids: resolve_tag_ids(serie, &tags),
                persons: resolve_persons(serie, roles, &persons),
                age_rating_id: None,
                is_age_rating_manual: false,
                alternative_titles: serie
                    .metadata
                    .alternate_titles
                    .iter()
                    .map(|alternative| AlternativeTitleDto {
                        id: 0,
                        name: alternative.title.clone(),
                        language: alternative.label.clone(),
                    })
                    .collect(),
                relations: Vec::new(),
                similar_serie_ids: Vec::new(),
                // A serie was created with its first chapter and last modified by its latest.
                creation: created.clone().and_then(Iterator::min),
                last_modification: created.and_then(Iterator::max),
            };
            let work = SerieWork {
                komga_id: serie.id.clone(),
                title: title.to_owned(),
                update,
            };
            let group = *group_of.entry(title).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[group].push(work);
        }

        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SERIE_UPDATES));
        let mut tasks = JoinSet::new();
        for works in groups {
            let found = existing.get(&works[0].title).copied();
            let permits = permits.clone();
            let api = self.api.clone();
            let komga = self.komga.clone();
            let cancelled = self.cancelled.clone();
            tasks.spawn(async move {
                let _permit = permits.acquire_owned().await.expect("the semaphore is never closed");
                if cancelled.load(Ordering::Relaxed) {
                    return Err(Failure::Cancelled);
                }
                let id = match found {
                    Some(id) => id,
                    None => create_serie(&api, &works[0].title).await?,
                };
                for work in &works {
                    if cancelled.load(Ordering::Relaxed) {
                        return Err(Failure::Cancelled);
                    }
                    update_serie(&api, &komga, id, work).await?;
                }
                Ok((id, works))
            });
        }
        let mut serie_map = HashMap::new();
        while let Some(joined) = tasks.join_next().await {
            let (id, works) = joined.expect("a serie task panicked")?;
            serie_map.extend(works.into_iter().map(|work| (work.komga_id, id)));
            self.report(Step::Series, serie_map.len(), series.len());
        }
        self.check()?;
        self.complete(Step::Series, series.len());
        Ok(serie_map)
    }

    async fn upload_chapters(
        &self,
        series: &[Serie],
        books: &HashMap<String, Vec<Book>>,
        serie_map: &HashMap<String, i64>,
        readers: &[Reader],
    ) -> Outcome<(Vec<SerieNames>, Vec<SerieReads>)> {
        self.report(Step::Chapters, 0, 0);
        let mut chapters = Vec::new();
        let mut names = Vec::new();
        let mut reads = Vec::new();
        let mut claimed: HashSet<(i64, u32)> = HashSet::new();
        for serie in series {
            self.check()?;
            let serie_id = serie_map[&serie.id];
            let existing: HashSet<u32> = self
                .api
                .serie_chapter_numbers(serie_id)
                .await
                .map_err(|error| api_fail("ChaptersLoadFailed", serie.title(), &error))?
                .into_iter()
                .collect();
            // Of the user signed in, then of each reader.
            let mut progress = vec![HashMap::new(); readers.len() + 1];
            let mut kept = HashMap::new();
            for book in books.get(&serie.id).map(Vec::as_slice).unwrap_or_default() {
                let Ok(number) = u32::try_from(book.number) else {
                    continue;
                };
                // Komga series sharing a name are one serie here: of their books with the same number, the first is
                // kept, its reads along, rather than whichever upload the server happens to take last.
                if !claimed.insert((serie_id, number)) {
                    continue;
                }
                let exists = existing.contains(&number);
                if !exists || self.plan.override_existing_chapters {
                    chapters.push(ChapterUpload {
                        serie_title: serie.title().to_owned(),
                        serie_id,
                        book: book.clone(),
                        replace: exists,
                    });
                } else {
                    kept.insert(number, book.clone());
                }
                let from_database = readers.iter().map(|reader| reader.progress.get(&book.id));
                let found = std::iter::once(book.read_progress.as_ref()).chain(from_database);
                for (progress, read) in progress.iter_mut().zip(found) {
                    if let Some(read) = read {
                        progress.insert(number, read.clone());
                    }
                }
            }
            if !kept.is_empty() {
                names.push(SerieNames {
                    serie_title: serie.title().to_owned(),
                    serie_id,
                    books: kept,
                });
            }
            let users: Vec<UserReads> = std::iter::once(None)
                .chain(readers.iter().map(|reader| Some(reader.user_id)))
                .zip(progress)
                .filter(|(_, progress)| !progress.is_empty())
                .map(|(user_id, progress)| UserReads { user_id, progress })
                .collect();
            if !users.is_empty() {
                reads.push(SerieReads {
                    serie_title: serie.title().to_owned(),
                    serie_id,
                    users,
                });
            }
        }

        let total = chapters.len();
        let bytes = chapters.iter().map(|chapter| chapter.book.size_bytes).sum();
        self.events.send(Event::Uploading { bytes });
        self.report(Step::Chapters, 0, total);
        let mut done = 0;
        let mut limit = UploadLimit::new(self.plan.concurrent_uploads, Instant::now());
        let mut failed = self.migrate_chapters(chapters, total, &mut done, &mut limit).await?;
        if !failed.is_empty() {
            tracing::warn!("retrying {} failed chapters", failed.len());
            failed = self.migrate_chapters(failed, total, &mut done, &mut limit).await?;
        }
        if !failed.is_empty() {
            return Err(fail("ChaptersFailed", failed.len().to_string(), total.to_string()));
        }
        self.complete(Step::Chapters, total);
        Ok((names, reads))
    }

    /// Returns the chapters that could not be sent.
    async fn migrate_chapters(
        &self,
        chapters: Vec<ChapterUpload>,
        total: usize,
        done: &mut usize,
        limit: &mut UploadLimit,
    ) -> Outcome<Vec<ChapterUpload>> {
        let mut chapters = chapters.into_iter();
        let mut tasks = JoinSet::new();
        let mut failed = Vec::new();
        loop {
            while tasks.len() < limit.get()
                && !self.cancelled.load(Ordering::Relaxed)
                && let Some(chapter) = chapters.next()
            {
                let api = self.api.clone();
                let komga = self.komga.clone();
                let cancelled = self.cancelled.clone();
                let named = self.plan.chapter_names;
                tasks.spawn(async move {
                    let sent = migrate_chapter(&api, &komga, &chapter, named, &cancelled).await;
                    (chapter, sent)
                });
            }
            let Some(joined) = tasks.join_next().await else {
                break;
            };
            let (chapter, sent) = joined.expect("a chapter task panicked");
            limit.record(sent, tasks.len(), Instant::now());
            if let upload_limit::Outcome::Sent(_) = sent {
                *done += 1;
                let bytes = chapter.book.size_bytes;
                self.events.send(Event::Uploaded { bytes });
                self.report(Step::Chapters, *done, total);
            } else {
                failed.push(chapter);
            }
        }
        self.check()?;
        Ok(failed)
    }

    /// The names of the chapters which were already there and not replaced.
    async fn migrate_names(&self, series: &[SerieNames]) -> Outcome<()> {
        let total: usize = series.iter().map(|serie| serie.books.len()).sum();
        self.report(Step::ChapterNames, 0, total);
        let mut done = 0;
        let mut changes = Vec::new();
        for serie in series {
            self.check()?;
            let title = serie.serie_title.as_str();
            let load_failed = |error| api_fail("ChaptersLoadFailed", title, &error);
            let ids = self.api.serie_chapter_ids(serie.serie_id).await.map_err(load_failed)?;
            for batch in ids.chunks(MAX_CHAPTERS_PER_REQUEST) {
                for chapter in self.api.chapters(batch).await.map_err(load_failed)? {
                    if let Some(book) = chapter.number.and_then(|number| serie.books.get(&number))
                        && let Some(title) = renamed(chapter.title.as_deref(), book, self.plan.chapter_names)
                    {
                        changes.push(ChapterTitleDto { id: chapter.id, title });
                    }
                }
            }
            while changes.len() >= MAX_CHAPTER_TITLES {
                self.check()?;
                let rest = changes.split_off(MAX_CHAPTER_TITLES);
                self.set_names(&std::mem::replace(&mut changes, rest)).await?;
            }
            done += serie.books.len();
            self.report(Step::ChapterNames, done, total);
        }
        if !changes.is_empty() {
            self.check()?;
            self.set_names(&changes).await?;
        }
        self.complete(Step::ChapterNames, total);
        Ok(())
    }

    async fn set_names(&self, titles: &[ChapterTitleDto]) -> Outcome<()> {
        self.api
            .set_chapter_titles(titles)
            .await
            .map_err(|error| match error.status() {
                // A server from before this call.
                Some(StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED) => fail("ChapterNamesUnsupported", "", ""),
                _ => api_fail("ChapterNamesFailed", "", &error),
            })
    }

    async fn migrate_reads(&self, series: &[SerieReads]) -> Outcome<()> {
        let total: usize = series.iter().map(SerieReads::len).sum();
        self.report(Step::Reads, 0, total);
        // Serie by serie, so the progress moves while the reads are resolved too.
        let mut done = 0;
        let mut failed = 0;
        let mut count = 0;
        // A server from before the reads of another user could be written.
        let mut unsupported = false;
        for serie in series {
            self.check()?;
            let reads = self.resolve_reads(serie).await?;
            let skipped = serie.len() - reads.len();
            done += skipped;
            count += reads.len();
            self.report(Step::Reads, done, total);
            for read in reads {
                self.check()?;
                let create = ReadCreateDto {
                    chapter_id: read.chapter_id,
                    page: read.page,
                    date: Some(read.date),
                    seconds: 0,
                    mark: true,
                };
                let sent = match read.user_id {
                    None => self.api.mark_as_read(&create).await,
                    Some(_) if unsupported => continue,
                    Some(user_id) => self.api.mark_as_read_for(user_id, &create).await,
                };
                if let Err(error) = sent {
                    if read.user_id.is_some() && error.code() == Some(ErrorCode::EndpointDoesNotExist) {
                        unsupported = true;
                        continue;
                    }
                    failed += 1;
                    tracing::warn!(
                        "failed to migrate the read of chapter {} of {}: {error}",
                        read.number,
                        LogName::serie(read.serie_id, read.serie_title)
                    );
                }
                done += 1;
                self.report(Step::Reads, done, total);
            }
        }
        if unsupported {
            return Err(fail("UserReadsUnsupported", "", ""));
        }
        if failed > 0 {
            return Err(fail("ReadsFailed", failed.to_string(), count.to_string()));
        }
        self.complete(Step::Reads, total);
        Ok(())
    }

    /// Leaves out the chapters missing on the server and those the user signed in already read as far in Manax; for
    /// another user, the server does.
    async fn resolve_reads(&self, serie: &SerieReads) -> Outcome<Vec<ReadMigration>> {
        let title = serie.serie_title.as_str();
        let ids = self
            .api
            .serie_chapter_ids(serie.serie_id)
            .await
            .map_err(|error| api_fail("ChaptersLoadFailed", title, &error))?;
        let read_pages: HashMap<i64, u32> = if serie.users.iter().any(|user| user.user_id.is_none()) {
            self.api
                .serie_reads(serie.serie_id)
                .await
                .map_err(|error| api_fail("ReadsLoadFailed", title, &error))?
                .into_iter()
                .map(|read| (read.chapter_id, read.page))
                .collect()
        } else {
            HashMap::new()
        };

        let numbers: HashSet<u32> = serie
            .users
            .iter()
            .flat_map(|user| user.progress.keys().copied())
            .collect();
        let mut reads = Vec::new();
        let mut found = 0;
        for batch in ids.chunks(MAX_CHAPTERS_PER_REQUEST) {
            if found == numbers.len() {
                break;
            }
            let chapters = self
                .api
                .chapters(batch)
                .await
                .map_err(|error| api_fail("ChaptersLoadFailed", title, &error))?;
            for chapter in chapters {
                let Some(number) = chapter.number.filter(|number| numbers.contains(number)) else {
                    continue;
                };
                found += 1;
                for user in &serie.users {
                    let Some(progress) = user.progress.get(&number) else {
                        continue;
                    };
                    let page = page_of(progress, chapter.number_of_pages);
                    if user.user_id.is_none() && read_pages.get(&chapter.id).is_some_and(|current| *current >= page) {
                        continue;
                    }
                    reads.push(ReadMigration {
                        user_id: user.user_id,
                        serie_title: title.to_owned(),
                        serie_id: serie.serie_id,
                        number,
                        chapter_id: chapter.id,
                        page,
                        date: progress.read_date,
                    });
                }
            }
        }
        if found < numbers.len() {
            tracing::warn!(
                "skipped the reads of {} chapters of {} missing on the server",
                numbers.len() - found,
                LogName::serie(serie.serie_id, title)
            );
        }
        Ok(reads)
    }
}

impl SerieReads {
    fn len(&self) -> usize {
        self.users.iter().map(|user| user.progress.len()).sum()
    }
}

/// The title a chapter already there takes, `None` to leave the one it has. With names, only a chapter without a title
/// gets one. Without, a title goes only when it is Komga's: the title of the book, or its file, which earlier versions
/// sent for a book without a title.
fn renamed(current: Option<&str>, book: &Book, named: bool) -> Option<Option<String>> {
    let current = current.map(str::trim).filter(|title| !title.is_empty());
    match (current, named) {
        (None, true) => book.title().map(|title| Some(title.to_owned())),
        (Some(current), false) => {
            let from_komga = book.title().is_some_and(|title| title.trim() == current) || book.name.trim() == current;
            from_komga.then_some(None)
        }
        _ => None,
    }
}

async fn create_serie(api: &ManaxApi, title: &str) -> Outcome<i64> {
    let create = SerieCreateDto {
        title: title.to_owned(),
    };
    let id = api.create_serie(&create).await.map_err(|error| {
        if error.code() == Some(ErrorCode::NoSavePointAvailable) {
            fail("NoSavePoint", "", "")
        } else {
            api_fail("SerieFailed", title, &error)
        }
    })?;
    tracing::info!("created {}", LogName::serie(id, title));
    Ok(id)
}

async fn update_serie(api: &ManaxApi, komga: &Komga, id: i64, work: &SerieWork) -> Outcome<()> {
    update_with_retry(api, id, &work.update)
        .await
        .map_err(|error| api_fail("SerieUpdateFailed", work.title.as_str(), &error))?;
    upload_poster(api, komga, id, work).await
}

async fn update_with_retry(api: &ManaxApi, id: i64, update: &SerieUpdateDto) -> Result<(), ApiError> {
    let mut result = api.update_serie(id, update).await;
    for attempt in 2..=MAX_SERIE_UPDATE_ATTEMPTS {
        if result.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt - 1))).await;
        result = api.update_serie(id, update).await;
    }
    result
}

async fn upload_poster(api: &ManaxApi, komga: &Komga, id: i64, work: &SerieWork) -> Outcome<()> {
    let poster = match komga.poster(&work.komga_id).await {
        Ok(Some(poster)) if !poster.is_empty() => poster,
        Ok(_) => return Ok(()),
        Err(error) => {
            tracing::warn!("poster download failed: {error}");
            return Err(fail("PosterFailed", work.title.as_str(), "Unexpected"));
        }
    };
    let sent = match prepare::image(api, poster, prepare::Kind::Poster).await {
        Ok(poster) => api.upload_serie_poster(id, &poster, "poster.jpg").await,
        Err(error) => Err(error),
    };
    match sent {
        Err(error) if error.code() != Some(ErrorCode::PosterAlreadyExists) => {
            Err(api_fail("PosterFailed", work.title.as_str(), &error))
        }
        _ => Ok(()),
    }
}

/// Downloads a chapter from Komga and sends it: sent once the server has it.
async fn migrate_chapter(
    api: &ManaxApi,
    komga: &Komga,
    chapter: &ChapterUpload,
    named: bool,
    cancelled: &AtomicBool,
) -> upload_limit::Outcome {
    let data = match download_with_retry(komga, chapter, cancelled).await {
        Ok(data) => data,
        Err(failure) => return failure,
    };
    let size = data.len();
    let Ok(number) = u32::try_from(chapter.book.number) else {
        return upload_limit::Outcome::Failed;
    };
    let dto = NewChapterDto {
        number,
        serie_id: chapter.serie_id,
        title: chapter.book.title().filter(|_| named).map(str::to_owned),
        creation: chapter.book.created,
        last_modification: chapter.book.last_modified,
    };
    let result = match prepare::chapter(api, data).await {
        Ok(data) if chapter.replace => api.replace_chapter(&dto, data).await,
        Ok(data) => api.upload_chapter(&dto, data).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => upload_limit::Outcome::Sent(size),
        // Created by an earlier attempt whose answer was lost.
        Err(error) if error.code() == Some(ErrorCode::ChapterAlreadyExists) => upload_limit::Outcome::Sent(size),
        Err(error) => {
            tracing::warn!(
                "failed to upload chapter {number} of {}: {error}",
                LogName::serie(chapter.serie_id, &chapter.serie_title)
            );
            let unanswered = matches!(error, ApiError::Timeout | ApiError::Unreachable);
            failure(unanswered || error.status().is_some_and(is_overload))
        }
    }
}

async fn download_with_retry(
    komga: &Komga,
    chapter: &ChapterUpload,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, upload_limit::Outcome> {
    let mut attempt = 1;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(upload_limit::Outcome::Failed);
        }
        match komga.book_file(&chapter.book.id).await {
            Ok(data) => return Ok(data),
            Err(error) if attempt < MAX_DOWNLOAD_ATTEMPTS => {
                tracing::debug!("chapter download failed, retrying: {error}");
                tokio::time::sleep(RETRY_DELAY * attempt).await;
                attempt += 1;
            }
            Err(error) => {
                tracing::warn!(
                    "failed to download chapter {} of {}: {error}",
                    chapter.book.number,
                    LogName::serie(chapter.serie_id, &chapter.serie_title)
                );
                return Err(failure(error.status.is_none_or(is_overload)));
            }
        }
    }
}

fn failure(overloaded: bool) -> upload_limit::Outcome {
    if overloaded {
        upload_limit::Outcome::Overloaded
    } else {
        upload_limit::Outcome::Failed
    }
}

fn is_overload(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

/// The Komga failures only name the server: the text shows none of it, the log has it.
fn komga_fail(key: &'static str, error: &crate::komga::Error) -> Failure {
    tracing::warn!("Komga request failed: {error}");
    fail(key, "", "Unexpected")
}

/// `Ok(true)` when created, `Ok(false)` when it was there.
fn ensure_created<T>(
    result: Result<T, ApiError>,
    already_exists: ErrorCode,
    key: &'static str,
    name: &str,
) -> Outcome<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(error) if error.code() == Some(already_exists) => Ok(false),
        Err(error) => Err(api_fail(key, name, &error)),
    }
}

fn map_status(komga: &str) -> Status {
    match komga {
        "ENDED" => Status::Completed,
        "ABANDONED" => Status::Cancelled,
        "HIATUS" => Status::Hiatus,
        _ => Status::Ongoing,
    }
}

fn person_key(first_name: &str, last_name: &str, pseudonym: &str) -> String {
    format!("{first_name}|{last_name}|{pseudonym}").to_lowercase()
}

fn resolve_tag_ids(serie: &Serie, tags: &HashMap<String, i64>) -> Vec<i64> {
    let mut ids = Vec::new();
    for tag in &serie.metadata.tags {
        if let Some(id) = tags.get(&tag.trim().to_lowercase())
            && !ids.contains(id)
        {
            ids.push(*id);
        }
    }
    ids
}

fn resolve_persons(serie: &Serie, roles: &[PersonRoleDto], persons: &HashMap<String, i64>) -> Vec<SeriePersonDto> {
    let mut result: Vec<SeriePersonDto> = Vec::new();
    for author in serie.authors() {
        let Some(role) = roles.iter().find(|role| role.name == author.role) else {
            continue;
        };
        let (first_name, last_name, pseudonym) = author.name_parts();
        let Some(person_id) = persons.get(&person_key(&first_name, &last_name, &pseudonym)) else {
            continue;
        };
        let credit = SeriePersonDto {
            person_id: *person_id,
            person_role_id: role.id,
        };
        if !result.contains(&credit) {
            result.push(credit);
        }
    }
    result
}

/// The page to open at, from 0, in a chapter of `pages` pages.
fn page_of(progress: &ReadProgress, pages: u32) -> u32 {
    let last = pages.saturating_sub(1);
    if progress.completed {
        last
    } else {
        u32::try_from((progress.page - 1).max(0)).unwrap_or(u32::MAX).min(last)
    }
}

/// Random 64 bits: each `RandomState` is keyed by the system's randomness.
fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u8(0);
    hasher.finish()
}

pub fn random_color() -> i32 {
    // 0xFF000000 | random RGB, as the signed integer the server reads.
    (0xFF00_0000_u32 | (random() as u32 & 0x00FF_FFFF)) as i32
}

#[cfg(test)]
mod run_tests;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_steps_follow_what_is_selected() {
        assert!(Step::all(false, false, true, false).is_empty());
        assert_eq!(Step::all(false, true, true, false), [Step::Users]);
        assert_eq!(Step::all(true, true, true, true).first(), Some(&Step::Database));
        let all = Step::all(true, true, true, false);
        assert_eq!(all.first(), Some(&Step::Libraries));
        assert_eq!(all[1], Step::Users);
        assert_eq!(all.last(), Some(&Step::Reads));
        assert_eq!(Step::all(true, false, true, false).len(), 10);
        let without_persons = Step::all(true, false, false, false);
        assert_eq!(without_persons.len(), 8);
        assert!(!without_persons.contains(&Step::Persons) && !without_persons.contains(&Step::PersonRoles));
    }

    #[test]
    fn colors_are_opaque() {
        for _ in 0..20 {
            assert_eq!((random_color() as u32) >> 24, 0xFF);
        }
    }

    #[test]
    fn komga_statuses_map_to_ours() {
        assert_eq!(map_status("ENDED"), Status::Completed);
        assert_eq!(map_status("ABANDONED"), Status::Cancelled);
        assert_eq!(map_status("HIATUS"), Status::Hiatus);
        assert_eq!(map_status("ONGOING"), Status::Ongoing);
        assert_eq!(map_status(""), Status::Ongoing);
    }

    #[test]
    fn the_page_is_from_zero_and_bounded() {
        let progress = |page, completed| ReadProgress {
            page,
            completed,
            read_date: Utc::now(),
        };
        assert_eq!(page_of(&progress(5, false), 20), 4);
        assert_eq!(page_of(&progress(0, false), 20), 0);
        assert_eq!(page_of(&progress(99, false), 20), 19);
        assert_eq!(page_of(&progress(3, true), 20), 19);
        assert_eq!(page_of(&progress(3, true), 0), 0);
    }

    #[test]
    fn persons_are_keyed_without_case() {
        assert_eq!(person_key("Eiichiro", "Oda", ""), person_key("eiichiro", "ODA", ""));
        assert_ne!(person_key("A", "", "B"), person_key("A", "B", ""));
    }

    #[test]
    fn authors_resolve_once_per_person_and_role() {
        let serie: Serie = serde_json::from_value(serde_json::json!({
            "booksMetadata": {"authors": [
                {"name": "A B", "role": "writer"}, {"name": "A B", "role": "writer"},
                {"name": "A B", "role": "unknown"}, {"name": "C D", "role": "writer"}
            ]}
        }))
        .unwrap();
        let roles = [PersonRoleDto {
            id: 7,
            name: "writer".into(),
        }];
        let persons = HashMap::from([(person_key("A", "B", ""), 1)]);
        assert_eq!(
            resolve_persons(&serie, &roles, &persons),
            [SeriePersonDto {
                person_id: 1,
                person_role_id: 7
            }]
        );
    }
}
