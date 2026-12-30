//! The Komga migration itself: libraries and users, then the persons, tags, series and
//! chapters with their Komga dates, then the reading progress of the Komga account in use and, given Komga's database, of
//! the users selected. Runs on the tokio runtime and reports on a channel; the page that shows it is in
//! [migration.rs](migration.rs).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::chrono::{DateTime, Utc};
use manax_library::dto::chapter::{
    ChapterDto, ChapterTitleDto, MAX_CHAPTER_TITLES, NewChapterDto, NewSpecialChapterDto, is_special,
};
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
use crate::split;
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
    /// The `SpecialChapters` feature is on: a book such as 10.5 beside 10 becomes a special chapter.
    pub specials: bool,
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

/// What tells a chapter apart in its serie.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    Numbered(u32),
    /// The number of the chapter it comes after, and its title.
    Special {
        after: Option<u32>,
        title: String,
    },
}

impl Place {
    fn of(chapter: &ChapterDto) -> Option<Self> {
        match (chapter.number, chapter.special) {
            (Some(number), _) => Some(Self::Numbered(number)),
            (None, Some(special)) => Some(Self::Special {
                after: special.after,
                title: chapter.title.clone().unwrap_or_default(),
            }),
            (None, None) => None,
        }
    }
}

/// For the log, which has no titles.
impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Numbered(number) => write!(f, "{number}"),
            Self::Special { after: Some(after), .. } => write!(f, "special after {after}"),
            Self::Special { after: None, .. } => f.write_str("special before the first"),
        }
    }
}

/// A chapter as the books of a Komga serie make it.
struct KomgaChapter<'a> {
    place: Place,
    /// Its order among the special chapters of its place, 0 for a numbered one.
    order: usize,
    /// Several for a split chapter.
    parts: Vec<&'a Book>,
}

impl<'a> KomgaChapter<'a> {
    fn numbered(number: u32, parts: Vec<&'a Book>) -> Self {
        Self {
            place: Place::Numbered(number),
            order: 0,
            parts,
        }
    }
}

/// A chapter to send.
#[derive(Clone)]
struct ChapterUpload {
    serie_title: String,
    serie_id: i64,
    place: Place,
    book: Book,
    /// The ids of the books whose pages follow, for a chapter split in several.
    other_parts: Vec<String>,
    replace: bool,
}

/// What a Komga serie gives the serie it became.
struct SerieWork {
    komga_id: String,
    title: String,
    update: SerieUpdateDto,
}

/// The chapters read in Komga of a serie.
struct SerieReads {
    serie_title: String,
    serie_id: i64,
    users: Vec<UserReads>,
}

/// The chapters a user read.
struct UserReads {
    /// The Manax user, `None` for the one signed in.
    user_id: Option<i64>,
    progress: HashMap<Place, ReadProgress>,
}

/// A Komga user whose reading progress comes from the database.
struct Reader {
    user_id: i64,
    /// By book id.
    progress: HashMap<String, ReadProgress>,
}

/// The Komga books of the numbered chapters a serie already had, by number.
struct SerieNames {
    serie_title: String,
    serie_id: i64,
    books: HashMap<u32, Book>,
}

struct ReadMigration {
    user_id: Option<i64>,
    serie_title: String,
    serie_id: i64,
    place: Place,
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

    /// The series of the server by title, with their creation dates, the oldest id first.
    async fn existing_series(&self) -> Outcome<HashMap<String, Vec<(i64, DateTime<Utc>)>>> {
        let load = |error: &ApiError| api_fail("SeriesLoadFailed", "", error);
        let ids = self.api.serie_ids().await.map_err(|error| load(&error))?;
        let mut map: HashMap<String, Vec<(i64, DateTime<Utc>)>> = HashMap::new();
        for batch in ids.chunks(MAX_SERIES_PER_REQUEST) {
            self.check()?;
            for serie in self.api.series(batch).await.map_err(|error| load(&error))? {
                map.entry(serie.title).or_default().push((serie.id, serie.creation));
            }
        }
        for series in map.values_mut() {
            series.sort_unstable();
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

        // Each is created then updated before the next takes its place, a few at a time as Komga is slow to send each
        // poster, so that the progress follows what is created. Those sharing a title go one after the other, in the
        // same order at each run.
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
        for mut works in groups {
            works.sort_by(|a, b| a.komga_id.cmp(&b.komga_id));
            let created: Vec<_> = works.iter().map(|work| work.update.creation).collect();
            let there = existing.get(&works[0].title).map(Vec::as_slice).unwrap_or_default();
            let found = same_series(&created, there);
            let permits = permits.clone();
            let api = self.api.clone();
            let komga = self.komga.clone();
            let cancelled = self.cancelled.clone();
            tasks.spawn(async move {
                let _permit = permits.acquire_owned().await.expect("the semaphore is never closed");
                if cancelled.load(Ordering::Relaxed) {
                    return Err(Failure::Cancelled);
                }
                let mut ids = Vec::new();
                for (work, found) in works.into_iter().zip(found) {
                    if cancelled.load(Ordering::Relaxed) {
                        return Err(Failure::Cancelled);
                    }
                    let id = match found {
                        Some(id) => id,
                        None => create_serie(&api, &work.title).await?,
                    };
                    update_serie(&api, &komga, id, &work).await?;
                    ids.push((work.komga_id, id));
                }
                Ok(ids)
            });
        }
        let mut serie_map = HashMap::new();
        while let Some(joined) = tasks.join_next().await {
            serie_map.extend(joined.expect("a serie task panicked")?);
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
        // By order among the special chapters of a place: the server puts each after those it has, so one waits for the
        // one before it.
        let mut waves: BTreeMap<usize, Vec<ChapterUpload>> = BTreeMap::new();
        let mut names = Vec::new();
        let mut reads = Vec::new();
        for serie in series {
            self.check()?;
            let serie_id = serie_map[&serie.id];
            let mut existing: HashSet<Place> = self
                .api
                .serie_chapter_numbers(serie_id)
                .await
                .map_err(|error| api_fail("ChaptersLoadFailed", serie.title(), &error))?
                .into_iter()
                .map(Place::Numbered)
                .collect();
            // Of the user signed in, then of each reader.
            let mut progress = vec![HashMap::new(); readers.len() + 1];
            let mut kept = HashMap::new();
            let books = books.get(&serie.id).map(Vec::as_slice).unwrap_or_default();
            let (numbered, from_names) = numbered(books, self.plan.specials);
            if !from_names {
                tracing::warn!(
                    "the file names of {} do not give the chapter numbers: numbered by position",
                    LogName::serie(serie_id, serie.title())
                );
            }
            if numbered
                .iter()
                .any(|chapter| matches!(chapter.place, Place::Special { .. }))
            {
                let specials = specials_of(&self.api, serie_id)
                    .await
                    .map_err(|error| api_fail("ChaptersLoadFailed", serie.title(), &error))?;
                existing.extend(specials.into_keys());
            }
            for KomgaChapter { place, order, parts } in numbered {
                let Some(book) = Book::joined(&parts) else {
                    continue;
                };
                let exists = existing.contains(&place);
                if !exists || self.plan.override_existing_chapters {
                    waves.entry(order).or_default().push(ChapterUpload {
                        serie_title: serie.title().to_owned(),
                        serie_id,
                        place: place.clone(),
                        book,
                        other_parts: parts[1..].iter().map(|part| part.id.clone()).collect(),
                        replace: exists,
                    });
                } else if let Place::Numbered(number) = place {
                    kept.insert(number, book);
                }
                let own = ReadProgress::joined(&parts, |part| part.read_progress.clone());
                let from_database = readers
                    .iter()
                    .map(|reader| ReadProgress::joined(&parts, |part| reader.progress.get(&part.id).cloned()));
                let found = std::iter::once(own).chain(from_database);
                for (progress, read) in progress.iter_mut().zip(found) {
                    if let Some(read) = read {
                        progress.insert(place.clone(), read);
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

        let total: usize = waves.values().map(Vec::len).sum();
        let bytes = waves.values().flatten().map(|chapter| chapter.book.size_bytes).sum();
        self.events.send(Event::Uploading { bytes });
        self.report(Step::Chapters, 0, total);
        let mut done = 0;
        let mut limit = UploadLimit::new(self.plan.concurrent_uploads, Instant::now());
        let mut missing = 0;
        for chapters in waves.into_values() {
            let mut failed = self.migrate_chapters(chapters, total, &mut done, &mut limit).await?;
            if !failed.is_empty() {
                tracing::warn!("retrying {} failed chapters", failed.len());
                failed = self.migrate_chapters(failed, total, &mut done, &mut limit).await?;
            }
            missing += failed.len();
        }
        if missing > 0 {
            return Err(fail("ChaptersFailed", missing.to_string(), total.to_string()));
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
                        read.place,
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

        let places: HashSet<&Place> = serie.users.iter().flat_map(|user| user.progress.keys()).collect();
        let mut reads = Vec::new();
        let mut found = 0;
        for batch in ids.chunks(MAX_CHAPTERS_PER_REQUEST) {
            if found == places.len() {
                break;
            }
            let chapters = self
                .api
                .chapters(batch)
                .await
                .map_err(|error| api_fail("ChaptersLoadFailed", title, &error))?;
            for chapter in chapters {
                let Some(place) = Place::of(&chapter).filter(|place| places.contains(place)) else {
                    continue;
                };
                found += 1;
                for user in &serie.users {
                    let Some(progress) = user.progress.get(&place) else {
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
                        place: place.clone(),
                        chapter_id: chapter.id,
                        page,
                        date: progress.read_date,
                    });
                }
            }
        }
        if found < places.len() {
            tracing::warn!(
                "skipped the reads of {} chapters of {} missing on the server",
                places.len() - found,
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

/// The serie of the server each Komga serie of one title is, `None` for one to create. `created` has the dates of the
/// Komga series, which an earlier migration gave theirs: it tells them apart. The others take what is left in order, as
/// a serie made by hand has a date of its own.
fn same_series(created: &[Option<DateTime<Utc>>], there: &[(i64, DateTime<Utc>)]) -> Vec<Option<i64>> {
    let mut left = there.to_vec();
    let mut found: Vec<Option<i64>> = created
        .iter()
        .map(|created| {
            let at = left.iter().position(|(_, creation)| Some(*creation) == *created)?;
            Some(left.remove(at).0)
        })
        .collect();
    let mut left = left.into_iter().map(|(id, _)| id);
    for id in found.iter_mut().filter(|id| id.is_none()) {
        *id = left.next();
    }
    found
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

/// The special chapters a serie has on the server, with their ids.
async fn specials_of(api: &ManaxApi, serie_id: i64) -> Result<HashMap<Place, i64>, ApiError> {
    let mut ids = api.serie_chapter_ids(serie_id).await?;
    ids.retain(|id| is_special(*id));
    let mut specials = HashMap::new();
    for batch in ids.chunks(MAX_CHAPTERS_PER_REQUEST) {
        for chapter in api.chapters(batch).await? {
            if let Some(place) = Place::of(&chapter) {
                specials.insert(place, chapter.id);
            }
        }
    }
    Ok(specials)
}

/// The chapters of a Komga serie, and whether their numbers come from the file names.
///
/// Komga's `number` is only the position of the book in its serie, from 1, whatever chapter it is. The names are used
/// when they make sense along the positions ([`by_name`]); otherwise each book is a chapter numbered by its position,
/// from 0 when the first book is chapter 0.
fn numbered(books: &[Book], specials: bool) -> (Vec<KomgaChapter<'_>>, bool) {
    let mut placed: Vec<(u32, &Book)> = books
        .iter()
        .filter_map(|book| Some((u32::try_from(book.number).ok()?, book)))
        .collect();
    placed.sort_by_key(|(position, _)| *position);
    if let Some(chapters) = by_name(&placed, specials) {
        return (chapters, true);
    }
    let first = placed.first().and_then(|(_, book)| split::chapter_and_part(&book.name));
    let from_zero = first.is_some_and(|(number, _)| number == 0);
    let chapters = placed
        .into_iter()
        .map(|(position, book)| KomgaChapter::numbered(position.saturating_sub(u32::from(from_zero)), vec![book]))
        .collect();
    (chapters, false)
}

/// A book with the part its name tells, `None` for a whole chapter.
type Part<'a> = (Option<u32>, &'a Book);

/// The chapters as the file names number them. Of the books sharing a number, the parts 1, 2 and so on ("12.1", "12.2")
/// are one chapter; those beside a whole one ("10.5" beside "10") are, with `specials`, special chapters after it.
/// `None` when a name has no number, the numbers do not increase, or books share one in another way.
fn by_name<'a>(placed: &[(u32, &'a Book)], specials: bool) -> Option<Vec<KomgaChapter<'a>>> {
    let mut groups: Vec<(u32, Vec<Part<'a>>)> = Vec::new();
    for &(_, book) in placed {
        let (number, part) = split::chapter_and_part(&book.name)?;
        match groups.last_mut() {
            Some((last, group)) if *last == number => group.push((part, book)),
            Some((last, _)) if *last > number => return None,
            _ => groups.push((number, vec![(part, book)])),
        }
    }
    let mut chapters = Vec::new();
    for (number, group) in groups {
        let (whole, parts): (Vec<_>, Vec<_>) = group.iter().partition(|(part, _)| part.is_none());
        if group.len() == 1 || (whole.is_empty() && (1..).zip(&parts).all(|(at, (part, _))| *part == Some(at))) {
            let books = group.iter().map(|(_, book)| *book).collect();
            chapters.push(KomgaChapter::numbered(number, books));
        } else if let ([(_, whole)], true) = (whole.as_slice(), specials) {
            chapters.push(KomgaChapter::numbered(number, vec![*whole]));
            let mut titles = HashSet::new();
            for (order, (_, book)) in parts.into_iter().enumerate() {
                // The title tells special chapters apart; the file names differ.
                let title = book.title().map(str::trim).filter(|title| !titles.contains(title));
                let title = title.unwrap_or(book.name.trim());
                titles.insert(title);
                chapters.push(KomgaChapter {
                    place: Place::Special {
                        after: Some(number),
                        title: title.to_owned(),
                    },
                    order,
                    parts: vec![book],
                });
            }
        } else {
            return None;
        }
    }
    Some(chapters)
}

/// Downloads a chapter from Komga, its parts joined, and sends it: sent once the server has it.
async fn migrate_chapter(
    api: &ManaxApi,
    komga: &Komga,
    chapter: &ChapterUpload,
    named: bool,
    cancelled: &AtomicBool,
) -> upload_limit::Outcome {
    // The server takes a special chapter twice, and an earlier attempt may have made it, its answer lost.
    let special = match &chapter.place {
        Place::Numbered(_) => None,
        Place::Special { .. } => match specials_of(api, chapter.serie_id).await {
            Ok(specials) => specials.get(&chapter.place).copied(),
            Err(error) => {
                tracing::warn!("failed to look up chapter {}: {error}", chapter.place);
                return failure(error.status().is_none_or(is_overload));
            }
        },
    };
    if special.is_some() && !chapter.replace {
        return upload_limit::Outcome::Sent(0);
    }
    let mut data = match download_with_retry(komga, chapter, &chapter.book.id, cancelled).await {
        Ok(data) => data,
        Err(failure) => return failure,
    };
    let mut size = data.len();
    for part in &chapter.other_parts {
        let added = match download_with_retry(komga, chapter, part, cancelled).await {
            Ok(added) => added,
            Err(failure) => return failure,
        };
        size += added.len();
        data = match prepare::joined(data, added).await {
            Ok(joined) => joined,
            Err(error) => {
                tracing::warn!(
                    "failed to join the parts of chapter {} of {}: {error}",
                    chapter.place,
                    LogName::serie(chapter.serie_id, &chapter.serie_title)
                );
                return upload_limit::Outcome::Failed;
            }
        };
    }
    let result = match prepare::chapter(api, data).await {
        Ok(data) => send_chapter(api, chapter, special, named, data).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => upload_limit::Outcome::Sent(size),
        // Created by an earlier attempt whose answer was lost.
        Err(error) if error.code() == Some(ErrorCode::ChapterAlreadyExists) => upload_limit::Outcome::Sent(size),
        Err(error) => {
            tracing::warn!(
                "failed to upload chapter {} of {}: {error}",
                chapter.place,
                LogName::serie(chapter.serie_id, &chapter.serie_title)
            );
            let unanswered = matches!(error, ApiError::Timeout | ApiError::Unreachable);
            failure(unanswered || error.status().is_some_and(is_overload))
        }
    }
}

/// `special` is the special chapter the server already has there.
async fn send_chapter(
    api: &ManaxApi,
    chapter: &ChapterUpload,
    special: Option<i64>,
    named: bool,
    data: Vec<u8>,
) -> Result<(), ApiError> {
    let serie_id = chapter.serie_id;
    match (&chapter.place, special) {
        (Place::Numbered(number), _) => {
            let dto = NewChapterDto {
                number: *number,
                serie_id,
                title: chapter.book.title().filter(|_| named).map(str::to_owned),
                creation: chapter.book.created,
                last_modification: chapter.book.last_modified,
            };
            if chapter.replace {
                api.replace_chapter(&dto, data).await
            } else {
                api.upload_chapter(&dto, data).await
            }
        }
        (Place::Special { .. }, Some(id)) => api.replace_special_chapter(id, data).await,
        (Place::Special { after, title }, None) => {
            let dto = NewSpecialChapterDto {
                serie_id,
                after: *after,
                title: title.clone(),
                creation: chapter.book.created,
                last_modification: chapter.book.last_modified,
            };
            api.upload_special_chapter(&dto, data).await
        }
    }
}

async fn download_with_retry(
    komga: &Komga,
    chapter: &ChapterUpload,
    book_id: &str,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, upload_limit::Outcome> {
    let mut attempt = 1;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(upload_limit::Outcome::Failed);
        }
        match komga.book_file(book_id).await {
            Ok(data) => return Ok(data),
            Err(error) if attempt < MAX_DOWNLOAD_ATTEMPTS => {
                tracing::debug!("chapter download failed, retrying: {error}");
                tokio::time::sleep(RETRY_DELAY * attempt).await;
                attempt += 1;
            }
            Err(error) => {
                tracing::warn!(
                    "failed to download chapter {} of {}: {error}",
                    chapter.place,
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
mod real_server_tests;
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

    /// The places of the chapters made of books with these names, and whether they come from the names.
    fn places(names: &[&str], specials: bool) -> (Vec<String>, bool) {
        let mut books: Vec<Book> = (1..)
            .zip(names)
            .map(|(number, name): (i64, _)| {
                serde_json::from_value(serde_json::json!({"number": number, "name": name})).unwrap()
            })
            .collect();
        // Whatever order Komga lists them in.
        books.reverse();
        let (chapters, from_names) = numbered(&books, specials);
        let places = chapters.iter().map(|chapter| match &chapter.place {
            Place::Special { title, .. } => format!("{}: {title}", chapter.place),
            place => place.to_string(),
        });
        (places.collect(), from_names)
    }

    #[test]
    fn chapters_are_numbered_by_their_file_names_else_by_position() {
        let cases: &[(&[&str], &[&str], bool)] = &[
            (&["Chapter 0", "Chapter 1", "Chapter 2"], &["0", "1", "2"], true),
            (&["Chapter 1", "Chapter 2", "Chapter 5"], &["1", "2", "5"], true),
            (&["Chapter 1", "Chapter 1.5", "Chapter 2"], &["1", "2", "3"], false),
            (&["Chapter 0", "Chapter 1", "Chapter 1.5"], &["0", "1", "2"], false),
            (&["Chapter 1", "Extra"], &["1", "2"], false),
            (&[], &[], true),
            // The parts of a split chapter are one.
            (&["11", "12.1", "12.2", "13"], &["11", "12", "13"], true),
            (&["12.1", "12.3"], &["1", "2"], false),
        ];
        for &(names, expected, from_names) in cases {
            let expected = expected.iter().map(|place| (*place).to_owned()).collect();
            assert_eq!(places(names, false), (expected, from_names), "{names:?}");
        }
    }

    #[test]
    fn a_decimal_beside_its_chapter_is_a_special_one_with_the_feature() {
        let cases: &[(&[&str], &[&str], bool)] = &[
            (
                &["10", "10.3", "10.5", "11"],
                &["10", "special after 10: 10.3", "special after 10: 10.5", "11"],
                true,
            ),
            (&["11", "12.1", "12.2"], &["11", "12"], true),
            (&["12.1", "12.3"], &["1", "2"], false),
            (&["10", "10", "10.5"], &["1", "2", "3"], false),
        ];
        for &(names, expected, from_names) in cases {
            let expected = expected.iter().map(|place| (*place).to_owned()).collect();
            assert_eq!(places(names, true), (expected, from_names), "{names:?}");
        }
    }

    #[test]
    fn series_sharing_a_title_are_found_again_by_their_dates() {
        let day = |day: i64| DateTime::from_timestamp(day * 86_400, 0).unwrap();
        let (first, second) = (Some(day(1)), Some(day(2)));
        assert_eq!(same_series(&[first, second], &[]), [None, None]);
        assert_eq!(
            same_series(&[first, second], &[(5, day(2)), (6, day(1))]),
            [Some(6), Some(5)]
        );
        assert_eq!(same_series(&[first, second], &[(5, day(2))]), [None, Some(5)]);
        // Made by hand, or dated otherwise since.
        assert_eq!(same_series(&[first], &[(5, day(9))]), [Some(5)]);
        assert_eq!(same_series(&[first, second], &[(5, day(9))]), [Some(5), None]);
        assert_eq!(
            same_series(&[None, second], &[(5, day(9)), (6, day(2))]),
            [Some(5), Some(6)]
        );
        // Scanned in the same second.
        assert_eq!(
            same_series(&[first, first], &[(5, day(1)), (6, day(1))]),
            [Some(5), Some(6)]
        );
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
