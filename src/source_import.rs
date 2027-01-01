//! An import from a source plugin: each serie is matched to an entry of the source (the saved match, a sure one, or
//! the user's answer), then the fields picked are written as the run was told: filling what is empty, merging lists or
//! replacing. The import goes on while the user is asked. Runs on tokio and reports on a channel; the tab that shows it
//! is in [sources.rs](sources.rs).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::person::{PersonDto, PersonUpdateDto};
use manax_library::dto::serie::{
    AlternativeTitleDto, SerieDto, SeriePersonDto, SerieRelationDto, SerieUpdateDto, Status,
};
use manax_library::dto::source::{SerieSourceLinkDto, SourceDefinition};
use manax_library::logging::LogName;
use tokio::sync::mpsc;

use crate::creation;
use crate::import_run::{Link, Runner};
use crate::prepare::{self, Kind};
use crate::runtime::detach;
use crate::source_engine::{self, Candidate, Engine, SourceSerie};

/// Between an answer and the next question, so that a double click does not answer both.
const NEXT_QUESTION: Duration = Duration::from_millis(500);

/// The fields an import writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Fields {
    pub description: bool,
    pub status: bool,
    pub alternative_titles: bool,
    pub tags: bool,
    pub persons: bool,
    pub poster: bool,
    pub banner: bool,
    pub relations: bool,
    pub similar: bool,
    /// The description and poster of the persons credited.
    pub person_details: bool,
}

impl Fields {
    /// The fields a plugin reads.
    pub fn supported(definition: &SourceDefinition) -> Self {
        let serie = &definition.serie;
        let person = definition.person.as_ref();
        Self {
            description: serie.description.is_some(),
            status: serie.status.is_some(),
            alternative_titles: !serie.alternative_titles.is_empty(),
            tags: !serie.tags.is_empty(),
            persons: !serie.persons.is_empty(),
            poster: serie.poster.is_some(),
            banner: serie.banner.is_some(),
            relations: !serie.relations.is_empty(),
            similar: !serie.similar.is_empty(),
            person_details: person.is_some_and(|person| person.description.is_some() || person.poster.is_some())
                && serie.persons.iter().any(|credit| credit.id.is_some()),
        }
    }

    /// The fields of both.
    pub fn and(self, other: Self) -> Self {
        Self {
            description: self.description && other.description,
            status: self.status && other.status,
            alternative_titles: self.alternative_titles && other.alternative_titles,
            tags: self.tags && other.tags,
            persons: self.persons && other.persons,
            poster: self.poster && other.poster,
            banner: self.banner && other.banner,
            relations: self.relations && other.relations,
            similar: self.similar && other.similar,
            person_details: self.person_details && other.person_details,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matching {
    /// A sure match is taken, the user picks among the others.
    AskWhenUnsure,
    AlwaysAsk,
    /// A sure match is taken, the others are skipped.
    Automatic,
}

/// What becomes of a field that has a value already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overwrite {
    /// Written only where empty (a status where `Ongoing`, the default).
    FillEmpty,
    /// Lists get what they lack; other fields as `FillEmpty`.
    Merge,
    /// What the source has replaces what is stored; a field it lacks is left.
    Replace,
}

pub struct Plan {
    pub plugin_id: i64,
    pub engine: Arc<Engine>,
    pub serie_ids: Vec<i64>,
    pub fields: Fields,
    pub matching: Matching,
    /// Takes the match saved by an earlier import rather than searching.
    pub reuse_links: bool,
    /// Leaves the series that have a value in every field imported, without asking the source.
    pub only_missing: bool,
    pub overwrite: Overwrite,
    /// Creates the tags, persons and roles the server lacks, else drops them.
    pub create_missing: bool,
}

/// The user is asked which entry a serie is.
pub struct Question {
    pub serie_id: i64,
    pub serie_title: String,
    pub query: String,
    pub candidates: Vec<Candidate>,
    /// The ids of the candidates that have one of the serie's names.
    pub same_name: HashSet<String>,
    /// The key of the text of a failed search.
    pub error: Option<&'static str>,
}

pub enum Answer {
    /// The id of the entry.
    Use(String),
    Search(String),
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Updated,
    Unchanged,
    /// No sure match, in an automatic import.
    NotFound,
    Skipped,
    /// The key of what failed; what could be written is.
    Failed(String),
}

pub enum Event {
    Progress {
        done: usize,
        total: usize,
    },
    /// One more serie waits for the user, who is asked about one at a time.
    Unsure,
    Serie {
        title: String,
        outcome: Outcome,
    },
}

#[derive(Debug)]
pub enum Failure {
    Cancelled,
    /// What the server holds could not be loaded: the key of why.
    Load(String),
}

/// The import as a run of [`crate::import_run`].
pub struct SourceJob {
    pub api: Arc<ManaxApi>,
    pub plan: Plan,
}

impl Runner for SourceJob {
    type Event = Event;
    type Question = Question;
    type Answer = Answer;
    type Failure = Failure;

    async fn run(self, events: Link<Self>, cancelled: Arc<AtomicBool>) -> Result<(), Failure> {
        Importer::new(self.api, self.plan, events, cancelled).run().await
    }
}

pub struct Importer {
    api: Arc<ManaxApi>,
    plan: Plan,
    events: Link<SourceJob>,
    cancelled: Arc<AtomicBool>,
}

/// What the server holds, loaded at the start and kept up to date with what the import creates.
#[derive(Default)]
struct Catalog {
    tags: Vec<(i64, String)>,
    persons: Vec<PersonDto>,
    roles: Vec<(i64, String)>,
    /// The entry of each serie matched with the plugin.
    links: HashMap<i64, String>,
    /// The persons whose details were written already.
    detailed: HashSet<i64>,
}

impl Catalog {
    /// The series matched to an entry.
    fn series_of(&self, external_id: &str) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .links
            .iter()
            .filter(|(_, id)| *id == external_id)
            .map(|(serie, _)| *serie)
            .collect();
        ids.sort_unstable();
        ids
    }
}

enum Match {
    Found(String),
    NotFound,
    Unsure(Box<Unsure>),
}

/// A serie the user is to be asked about.
struct Unsure {
    serie: SerieDto,
    query: String,
    /// What the search of `query` gave.
    found: Result<Vec<Candidate>, source_engine::Error>,
}

/// What the user answered about a serie.
#[derive(Debug, PartialEq, Eq)]
struct Reply {
    serie_id: i64,
    /// `None` when skipped.
    external_id: Option<String>,
}

enum Imported {
    Done(Outcome),
    Unsure(Box<Unsure>),
}

/// Asks the user about each serie of `asked`, one at a time, searching again as told. Ends once the import does, or on
/// a cancel, which closes `replies`.
async fn ask_each(
    engine: Arc<Engine>,
    events: Link<SourceJob>,
    cancelled: Arc<AtomicBool>,
    mut asked: mpsc::UnboundedReceiver<Unsure>,
    replies: mpsc::UnboundedSender<Reply>,
) {
    while let Some(unsure) = asked.recv().await {
        let Unsure {
            serie,
            mut query,
            mut found,
        } = unsure;
        let external_id = loop {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let (candidates, error) = match found {
                Ok(candidates) => (candidates, None),
                Err(error) => (Vec::new(), Some(error.key())),
            };
            let question = Question {
                serie_id: serie.id,
                serie_title: serie.title.clone(),
                query,
                same_name: same_name(&serie, &candidates),
                candidates,
                error,
            };
            match events.ask(question).await {
                Some(Answer::Use(id)) => break Some(id),
                Some(Answer::Skip) => break None,
                Some(Answer::Search(text)) => {
                    found = engine.search(&text).await;
                    query = text;
                }
                // A cancel drops the question.
                None => return,
            }
        };
        let reply = Reply {
            serie_id: serie.id,
            external_id,
        };
        if replies.send(reply).is_err() {
            return;
        }
        tokio::time::sleep(NEXT_QUESTION).await;
    }
}

/// Letters and digits of a title, lowercased, words separated by one space.
fn normalize(title: &str) -> String {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The alternative titles to search when the title finds nothing: those that are another search.
fn other_names(serie: &SerieDto) -> Vec<String> {
    let mut seen = HashSet::from([String::new(), normalize(&serie.title)]);
    serie
        .alternative_titles
        .iter()
        .filter(|title| seen.insert(normalize(&title.name)))
        .map(|title| title.name.clone())
        .collect()
}

/// The entries whose title or an alternative title is the serie's title or one of its alternative titles.
fn same_name(serie: &SerieDto, candidates: &[Candidate]) -> HashSet<String> {
    let names: HashSet<String> = std::iter::once(&serie.title)
        .chain(serie.alternative_titles.iter().map(|title| &title.name))
        .map(|name| normalize(name))
        .filter(|name| !name.is_empty())
        .collect();
    candidates
        .iter()
        .filter(|candidate| {
            std::iter::once(&candidate.title)
                .chain(&candidate.alternative_titles)
                .any(|name| names.contains(&normalize(name)))
        })
        .map(|candidate| candidate.id.clone())
        .collect()
}

/// The one entry of the same name.
fn sure_match(serie: &SerieDto, candidates: &[Candidate]) -> Option<String> {
    let mut matching = same_name(serie, candidates).into_iter();
    matching.next().filter(|_| matching.next().is_none())
}

/// The words of a name, lowercased and sorted, so that "Oda Eiichiro" is "Eiichiro Oda".
fn name_key(name: &str) -> Vec<String> {
    let mut words: Vec<String> = name
        .split(|c: char| c.is_whitespace() || c == ',' || c == '\'')
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.sort();
    words
}

fn person_key(person: &PersonDto) -> Vec<String> {
    name_key(&format!(
        "{} {} {}",
        person.first_name, person.last_name, person.pseudonym
    ))
}

/// `incoming` written over `current` as `overwrite` says; `same` tells two elements for one.
fn write_list<T>(overwrite: Overwrite, current: &mut Vec<T>, incoming: Vec<T>, same: impl Fn(&T, &T) -> bool) {
    if incoming.is_empty() {
        return;
    }
    match overwrite {
        Overwrite::FillEmpty => {
            if current.is_empty() {
                *current = incoming;
            }
        }
        Overwrite::Merge => {
            for element in incoming {
                if !current.iter().any(|known| same(known, &element)) {
                    current.push(element);
                }
            }
        }
        Overwrite::Replace => *current = incoming,
    }
}

/// What a serie update keeps of the serie: everything, its dates included.
fn update_of(serie: &SerieDto) -> SerieUpdateDto {
    SerieUpdateDto {
        title: serie.title.clone(),
        description: serie.description.clone(),
        library_id: serie.library_id,
        status: serie.status,
        tag_ids: serie.tag_ids.clone(),
        persons: serie.persons.clone(),
        age_rating_id: serie.age_rating_id,
        is_age_rating_manual: serie.is_age_rating_manual,
        alternative_titles: serie.alternative_titles.clone(),
        relations: serie.relations.clone(),
        similar_serie_ids: serie.similar_serie_ids.clone(),
        creation: Some(serie.creation),
        // Kept: it orders the series that got a chapter last.
        last_modification: Some(serie.last_modification),
    }
}

/// The first failure of a serie, kept while the rest is written.
#[derive(Default)]
struct Report {
    changed: bool,
    failure: Option<String>,
}

impl Report {
    fn fail(&mut self, key: impl Into<String>) {
        self.failure.get_or_insert(key.into());
    }

    fn outcome(self) -> Outcome {
        match (self.failure, self.changed) {
            (Some(key), _) => Outcome::Failed(key),
            (None, true) => Outcome::Updated,
            (None, false) => Outcome::Unchanged,
        }
    }
}

impl Importer {
    pub fn new(api: Arc<ManaxApi>, plan: Plan, events: Link<SourceJob>, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            api,
            plan,
            events,
            cancelled,
        }
    }

    fn check(&self) -> Result<(), Failure> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(Failure::Cancelled)
        } else {
            Ok(())
        }
    }

    fn send(&self, event: Event) {
        self.events.send(event);
    }

    /// Goes on with the next series while the user is asked about the unsure ones. One serie is written at a time, those
    /// answered first: what one creates is known to the next.
    pub async fn run(self) -> Result<(), Failure> {
        let mut catalog = self.load().await.map_err(|error| Failure::Load(error.key()))?;
        let total = self.plan.serie_ids.len();
        let mut pending = Vec::new();
        let (questions, asked) = mpsc::unbounded_channel();
        let (replies, mut answered) = mpsc::unbounded_channel();
        detach(ask_each(
            self.plan.engine.clone(),
            self.events.clone(),
            self.cancelled.clone(),
            asked,
            replies,
        ));
        let mut series = self.plan.serie_ids.iter();
        let mut waiting = 0;
        let mut done = 0;
        loop {
            self.check()?;
            self.send(Event::Progress { done, total });
            let (serie_id, answer) = if let Ok(reply) = answered.try_recv() {
                waiting -= 1;
                (reply.serie_id, Some(reply.external_id))
            } else if let Some(&serie_id) = series.next() {
                (serie_id, None)
            } else if waiting > 0 {
                // The questions end without an answer only when the run is cancelled.
                let reply = answered.recv().await.ok_or(Failure::Cancelled)?;
                waiting -= 1;
                (reply.serie_id, Some(reply.external_id))
            } else {
                break;
            };
            // Read again after an answer: the serie may have changed since it was asked about.
            let serie = match self.api.serie(serie_id).await {
                Ok(serie) => serie,
                // Deleted or hidden since the run started.
                Err(error) if error.code() == Some(ErrorCode::SerieDoesNotExist) => {
                    done += 1;
                    continue;
                }
                Err(error) => {
                    done += 1;
                    self.send(Event::Serie {
                        title: String::new(),
                        outcome: Outcome::Failed(error.key()),
                    });
                    continue;
                }
            };
            let outcome = match answer {
                None => match self.import(&mut catalog, &serie, &mut pending).await? {
                    Imported::Done(outcome) => outcome,
                    Imported::Unsure(unsure) => {
                        waiting += 1;
                        self.send(Event::Unsure);
                        // Refused only once the run is cancelled, which the next check tells.
                        let _ = questions.send(*unsure);
                        continue;
                    }
                },
                Some(None) => Outcome::Skipped,
                Some(Some(external_id)) => {
                    self.save_link(&mut catalog, serie_id, &external_id).await;
                    self.write(&mut catalog, &serie, &external_id, &mut pending).await?
                }
            };
            if let Outcome::Failed(key) = &outcome {
                tracing::warn!(
                    "import of {} failed: {key}",
                    LogName::serie(serie.id, serie.title.as_str())
                );
            }
            done += 1;
            self.send(Event::Serie {
                title: serie.title,
                outcome,
            });
        }
        self.link_later(&catalog, pending).await?;
        self.send(Event::Progress { done: total, total });
        Ok(())
    }

    async fn load(&self) -> Result<Catalog, ApiError> {
        let api = &self.api;
        let fields = self.plan.fields;
        let mut catalog = Catalog::default();
        if fields.tags {
            for id in api.tag_ids().await? {
                if let Ok(tag) = api.tag(id).await {
                    catalog.tags.push((tag.id, tag.name));
                }
            }
        }
        if fields.persons {
            catalog.persons = api.persons().await?;
            catalog.roles = api
                .person_roles()
                .await?
                .into_iter()
                .map(|role| (role.id, role.name))
                .collect();
        }
        catalog.links = api
            .source_links(self.plan.plugin_id)
            .await?
            .into_iter()
            .map(|link| (link.serie_id, link.external_id))
            .collect();
        Ok(catalog)
    }

    /// Matches the serie and imports it, unless the user is to be asked first.
    async fn import(
        &self,
        catalog: &mut Catalog,
        serie: &SerieDto,
        pending: &mut Vec<(i64, SourceSerie)>,
    ) -> Result<Imported, Failure> {
        if self.plan.only_missing {
            match self.lacks_a_field(catalog, serie).await {
                Ok(true) => {}
                Ok(false) => return Ok(Imported::Done(Outcome::Unchanged)),
                Err(error) => return Ok(Imported::Done(Outcome::Failed(error.key()))),
            }
            self.check()?;
        }
        match self.external_id(catalog, serie).await? {
            Match::Found(id) => Ok(Imported::Done(self.write(catalog, serie, &id, pending).await?)),
            Match::NotFound => Ok(Imported::Done(Outcome::NotFound)),
            Match::Unsure(unsure) => Ok(Imported::Unsure(unsure)),
        }
    }

    /// Writes what the source has of the entry to the serie; one whose related entries are not matched yet goes to
    /// `pending`.
    async fn write(
        &self,
        catalog: &mut Catalog,
        serie: &SerieDto,
        external_id: &str,
        pending: &mut Vec<(i64, SourceSerie)>,
    ) -> Result<Outcome, Failure> {
        let source = match self.plan.engine.serie(external_id).await {
            Ok(source) => source,
            Err(error) => {
                tracing::warn!("the source refused an entry: {}", error.key());
                return Ok(Outcome::Failed(error.key().into()));
            }
        };
        self.check()?;
        let mut report = Report::default();
        let credited = self.write_serie(catalog, serie, &source, &mut report).await;
        self.write_image(serie.id, source.poster.as_deref(), None, Kind::Poster, &mut report)
            .await;
        self.write_image(
            serie.id,
            source.banner.as_deref(),
            source.banner_overlay.as_deref(),
            Kind::Banner,
            &mut report,
        )
        .await;
        if self.plan.fields.person_details {
            for (person_id, source_id) in credited {
                self.check()?;
                self.write_person(catalog, person_id, &source_id, &mut report).await;
            }
        }
        if self.unresolved(catalog, &source) {
            pending.push((serie.id, source));
        }
        Ok(report.outcome())
    }

    /// Whether a field imported is empty, as [`Overwrite::FillEmpty`] tells it: a status is where `Ongoing`.
    async fn lacks_a_field(&self, catalog: &Catalog, serie: &SerieDto) -> Result<bool, ApiError> {
        let fields = self.plan.fields;
        if (fields.description && serie.description.trim().is_empty())
            || (fields.status && serie.status == Status::Ongoing)
            || (fields.alternative_titles && serie.alternative_titles.is_empty())
            || (fields.tags && serie.tag_ids.is_empty())
            || (fields.persons && serie.persons.is_empty())
            || (fields.relations && serie.relations.is_empty())
            || (fields.similar && serie.similar_serie_ids.is_empty())
        {
            return Ok(true);
        }
        let (description, poster) = self.plan.engine.person_details();
        let credited = |person: &&PersonDto| serie.persons.iter().any(|credit| credit.person_id == person.id);
        if fields.person_details
            && description
            && catalog
                .persons
                .iter()
                .filter(credited)
                .any(|person| person.description.trim().is_empty())
        {
            return Ok(true);
        }
        // The images last: each is a request.
        if (fields.poster && self.api.serie_poster(serie.id).await?.is_none())
            || (fields.banner && self.api.serie_banner(serie.id).await?.is_none())
        {
            return Ok(true);
        }
        if fields.person_details && poster {
            for person in catalog.persons.iter().filter(credited) {
                if self.api.person_poster(person.id).await?.is_none() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The entry of the serie, saved for the next imports when found now.
    async fn external_id(&self, catalog: &mut Catalog, serie: &SerieDto) -> Result<Match, Failure> {
        if self.plan.reuse_links
            && let Some(id) = catalog.links.get(&serie.id)
        {
            return Ok(Match::Found(id.clone()));
        }
        let engine = &self.plan.engine;
        let mut query = serie.title.clone();
        let mut found = engine.search(&query).await;
        self.check()?;
        for name in other_names(serie) {
            // An error is not "nothing found": it is told rather than searched around.
            if !found.as_ref().is_ok_and(Vec::is_empty) {
                break;
            }
            found = engine.search(&name).await;
            self.check()?;
            query = name;
        }
        // Nothing under any name: the question starts from the title.
        if found.as_ref().is_ok_and(Vec::is_empty) {
            query.clone_from(&serie.title);
        }
        if self.plan.matching != Matching::AlwaysAsk
            && let Ok(candidates) = &found
            && let Some(id) = sure_match(serie, candidates)
        {
            self.save_link(catalog, serie.id, &id).await;
            return Ok(Match::Found(id));
        }
        if self.plan.matching == Matching::Automatic {
            return Ok(match found {
                Ok(_) => Match::NotFound,
                Err(error) => {
                    tracing::warn!("a search failed: {}", error.key());
                    Match::NotFound
                }
            });
        }
        Ok(Match::Unsure(Box::new(Unsure {
            serie: serie.clone(),
            query,
            found,
        })))
    }

    async fn save_link(&self, catalog: &mut Catalog, serie_id: i64, external_id: &str) {
        let link = SerieSourceLinkDto {
            serie_id,
            external_id: external_id.to_owned(),
        };
        // Not saving it only means matching again next time.
        if let Err(error) = self.api.set_source_link(self.plan.plugin_id, &link).await {
            tracing::warn!("could not save the match of serie {serie_id}: {}", error.key());
        }
        catalog.links.insert(serie_id, external_id.to_owned());
    }

    /// Writes the serie's fields; returns the persons credited with their id at the source.
    async fn write_serie(
        &self,
        catalog: &mut Catalog,
        serie: &SerieDto,
        source: &SourceSerie,
        report: &mut Report,
    ) -> Vec<(i64, String)> {
        let (fields, overwrite) = (self.plan.fields, self.plan.overwrite);
        let mut update = update_of(serie);
        let before = serde_json::to_value(&update).ok();
        if fields.description
            && let Some(description) = &source.description
            && (overwrite == Overwrite::Replace || update.description.trim().is_empty())
        {
            update.description = description.clone();
        }
        if fields.status
            && let Some(status) = source.status
            && (overwrite == Overwrite::Replace || update.status == Status::Ongoing)
        {
            update.status = status;
        }
        if fields.alternative_titles {
            let incoming = source
                .alternative_titles
                .iter()
                .filter(|(name, _)| normalize(name) != normalize(&serie.title))
                .map(|(name, language)| AlternativeTitleDto {
                    id: 0,
                    name: name.clone(),
                    language: language.clone(),
                })
                .collect();
            write_list(overwrite, &mut update.alternative_titles, incoming, |a, b| {
                a.name.to_lowercase() == b.name.to_lowercase()
            });
        }
        if fields.tags {
            let mut incoming = Vec::new();
            for name in &source.tags {
                match self.tag_id(catalog, name).await {
                    Ok(Some(id)) if !incoming.contains(&id) => incoming.push(id),
                    Ok(_) => {}
                    Err(error) => report.fail(error.key()),
                }
            }
            write_list(overwrite, &mut update.tag_ids, incoming, |a, b| a == b);
        }
        let mut credited = Vec::new();
        if fields.persons {
            let mut incoming = Vec::new();
            for credit in &source.persons {
                let ids = match (
                    self.person_id(catalog, &credit.name).await,
                    self.role_id(catalog, &credit.role).await,
                ) {
                    (Ok(Some(person)), Ok(Some(role))) => (person, role),
                    (Err(error), _) | (_, Err(error)) => {
                        report.fail(error.key());
                        continue;
                    }
                    _ => continue,
                };
                let credit_dto = SeriePersonDto {
                    person_id: ids.0,
                    person_role_id: ids.1,
                };
                if !incoming.contains(&credit_dto) {
                    incoming.push(credit_dto);
                }
                if let Some(source_id) = &credit.id
                    && !credited.iter().any(|(person, _)| *person == ids.0)
                {
                    credited.push((ids.0, source_id.clone()));
                }
            }
            write_list(overwrite, &mut update.persons, incoming, |a, b| a == b);
        }
        self.link_fields(catalog, serie.id, source, &mut update);
        if serde_json::to_value(&update).ok() != before {
            match self.api.update_serie(serie.id, &update).await {
                Ok(()) => report.changed = true,
                Err(error) => report.fail(error.key()),
            }
        }
        credited
    }

    /// The relations and similar series of the serie, to the series matched to their entries.
    fn link_fields(&self, catalog: &Catalog, serie_id: i64, source: &SourceSerie, update: &mut SerieUpdateDto) {
        let (fields, overwrite) = (self.plan.fields, self.plan.overwrite);
        if fields.relations {
            let incoming: Vec<SerieRelationDto> = source
                .relations
                .iter()
                .flat_map(|(external_id, relation)| {
                    catalog
                        .series_of(external_id)
                        .into_iter()
                        .filter(|id| *id != serie_id)
                        .map(|related_serie_id| SerieRelationDto {
                            related_serie_id,
                            relation_type: *relation,
                        })
                })
                .collect();
            let mut unique: Vec<SerieRelationDto> = Vec::new();
            for relation in incoming {
                if !unique
                    .iter()
                    .any(|known| known.related_serie_id == relation.related_serie_id)
                {
                    unique.push(relation);
                }
            }
            write_list(overwrite, &mut update.relations, unique, |a, b| {
                a.related_serie_id == b.related_serie_id
            });
        }
        if fields.similar {
            let mut incoming: Vec<i64> = Vec::new();
            for id in source
                .similar
                .iter()
                .flat_map(|external_id| catalog.series_of(external_id))
            {
                if id != serie_id && !incoming.contains(&id) {
                    incoming.push(id);
                }
            }
            write_list(overwrite, &mut update.similar_serie_ids, incoming, |a, b| a == b);
        }
    }

    /// Whether some relation or similar entry of the source is not matched to a serie yet.
    fn unresolved(&self, catalog: &Catalog, source: &SourceSerie) -> bool {
        let fields = self.plan.fields;
        let unmatched = |external_id: &String| catalog.series_of(external_id).is_empty();
        (fields.relations && source.relations.iter().any(|(id, _)| unmatched(id)))
            || (fields.similar && source.similar.iter().any(unmatched))
    }

    /// Links the series whose related entries were matched after them, once all are.
    async fn link_later(&self, catalog: &Catalog, pending: Vec<(i64, SourceSerie)>) -> Result<(), Failure> {
        for (serie_id, source) in pending {
            self.check()?;
            let Ok(serie) = self.api.serie(serie_id).await else {
                continue;
            };
            let mut update = update_of(&serie);
            let before = serde_json::to_value(&update).ok();
            self.link_fields(catalog, serie_id, &source, &mut update);
            if serde_json::to_value(&update).ok() != before
                && let Err(error) = self.api.update_serie(serie_id, &update).await
            {
                tracing::warn!(
                    "could not link {}: {}",
                    LogName::serie(serie_id, serie.title.as_str()),
                    error.key()
                );
            }
        }
        Ok(())
    }

    async fn tag_id(&self, catalog: &mut Catalog, name: &str) -> Result<Option<i64>, ApiError> {
        let lower = name.to_lowercase();
        if let Some((id, _)) = catalog.tags.iter().find(|(_, known)| known.to_lowercase() == lower) {
            return Ok(Some(*id));
        }
        if !self.plan.create_missing {
            return Ok(None);
        }
        // `None`: the server has it, hidden from the caller.
        let id = creation::create_tag(&self.api, name).await?;
        if let Some(id) = id {
            catalog.tags.push((id, name.to_owned()));
        }
        Ok(id)
    }

    async fn person_id(&self, catalog: &mut Catalog, name: &str) -> Result<Option<i64>, ApiError> {
        let key = name_key(name);
        if key.is_empty() {
            return Ok(None);
        }
        if let Some(person) = catalog.persons.iter().find(|person| person_key(person) == key) {
            return Ok(Some(person.id));
        }
        if !self.plan.create_missing {
            return Ok(None);
        }
        let person = creation::create_person(&self.api, name).await?;
        let id = person.as_ref().map(|person| person.id);
        catalog.persons.extend(person);
        Ok(id)
    }

    async fn role_id(&self, catalog: &mut Catalog, name: &str) -> Result<Option<i64>, ApiError> {
        let lower = name.to_lowercase();
        if let Some((id, _)) = catalog.roles.iter().find(|(_, known)| known.to_lowercase() == lower) {
            return Ok(Some(*id));
        }
        if !self.plan.create_missing {
            return Ok(None);
        }
        let id = creation::create_role(&self.api, name).await?;
        if let Some(id) = id {
            catalog.roles.push((id, name.to_owned()));
        }
        Ok(id)
    }

    /// A poster or banner of the serie from `url`, `overlay` laid over it, unless it has one and the import does not
    /// replace.
    async fn write_image(
        &self,
        serie_id: i64,
        url: Option<&str>,
        overlay: Option<&str>,
        kind: Kind,
        report: &mut Report,
    ) {
        let fields = self.plan.fields;
        let wanted = match kind {
            Kind::Poster => fields.poster,
            Kind::Banner => fields.banner,
            Kind::PersonPoster => false,
        };
        let Some(url) = url.filter(|_| wanted) else { return };
        let replace = self.plan.overwrite == Overwrite::Replace;
        if !replace {
            let stored = match kind {
                Kind::Banner => self.api.serie_banner(serie_id).await,
                _ => self.api.serie_poster(serie_id).await,
            };
            match stored {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(error) => return report.fail(error.key()),
            }
        }
        let bytes = match self.plan.engine.image(url).await {
            Ok(bytes) => bytes,
            Err(error) => return report.fail(error.key()),
        };
        // Without its overlay the banner is not sent: once there, a later import would not complete it.
        let bytes = match overlay {
            Some(overlay) => {
                let overlay = match self.plan.engine.image(overlay).await {
                    Ok(overlay) => overlay,
                    Err(error) => return report.fail(error.key()),
                };
                match prepare::overlaid(bytes, overlay).await {
                    Ok(bytes) => bytes,
                    Err(error) => return report.fail(error.key()),
                }
            }
            None => bytes,
        };
        let bytes = match prepare::image(&self.api, bytes, kind).await {
            Ok(bytes) => bytes,
            Err(error) => return report.fail(error.key()),
        };
        let api = &self.api;
        let result = match (kind, replace) {
            (Kind::Banner, true) => api.replace_serie_banner(serie_id, &bytes, "banner.jpg").await,
            (Kind::Banner, false) => api.upload_serie_banner(serie_id, &bytes, "banner.jpg").await,
            (_, true) => api.replace_serie_poster(serie_id, &bytes, "poster.jpg").await,
            (_, false) => api.upload_serie_poster(serie_id, &bytes, "poster.jpg").await,
        };
        match result {
            Ok(()) => report.changed = true,
            // Set meanwhile.
            Err(error)
                if matches!(
                    error.code(),
                    Some(ErrorCode::PosterAlreadyExists | ErrorCode::BannerAlreadyExists)
                ) => {}
            Err(error) => report.fail(error.key()),
        }
    }

    /// The description and poster of a credited person, once per run.
    async fn write_person(&self, catalog: &mut Catalog, person_id: i64, source_id: &str, report: &mut Report) {
        if !catalog.detailed.insert(person_id) {
            return;
        }
        let source = match self.plan.engine.person(source_id).await {
            Ok(Some(source)) => source,
            Ok(None) => return,
            Err(error) => return report.fail(error.key()),
        };
        let replace = self.plan.overwrite == Overwrite::Replace;
        let Some(person) = catalog.persons.iter_mut().find(|person| person.id == person_id) else {
            return;
        };
        if let Some(description) = source.description
            && (replace || person.description.trim().is_empty())
            && description != person.description
        {
            let update = PersonUpdateDto {
                first_name: person.first_name.clone(),
                last_name: person.last_name.clone(),
                pseudonym: person.pseudonym.clone(),
                description: description.clone(),
            };
            match self.api.update_person(person_id, &update).await {
                Ok(()) => {
                    person.description = description;
                    report.changed = true;
                }
                Err(error) => report.fail(error.key()),
            }
        }
        let Some(url) = source.poster else { return };
        if !replace {
            match self.api.person_poster(person_id).await {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(error) => return report.fail(error.key()),
            }
        }
        let bytes = match self.plan.engine.image(&url).await {
            Ok(bytes) => bytes,
            Err(error) => return report.fail(error.key()),
        };
        let result = match prepare::image(&self.api, bytes, Kind::PersonPoster).await {
            Ok(bytes) => self.api.set_person_poster(person_id, &bytes, "poster.jpg").await,
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => report.changed = true,
            Err(error) => report.fail(error.key()),
        }
    }
}

#[cfg(test)]
mod real_server_tests;
#[cfg(test)]
mod write_tests;
#[cfg(test)]
mod tests {
    use manax_library::chrono::Utc;

    use super::*;

    fn serie(title: &str, alternatives: &[&str]) -> SerieDto {
        SerieDto {
            id: 1,
            persons: Vec::new(),
            tag_ids: Vec::new(),
            library_id: None,
            title: title.into(),
            description: String::new(),
            status: Status::Ongoing,
            creation: Utc::now(),
            last_modification: Utc::now(),
            age_rating_id: None,
            is_age_rating_manual: false,
            alternative_titles: alternatives
                .iter()
                .map(|name| AlternativeTitleDto {
                    id: 0,
                    name: (*name).into(),
                    language: String::new(),
                })
                .collect(),
            relations: Vec::new(),
            similar_serie_ids: Vec::new(),
            chapter_count: 0,
        }
    }

    fn candidate(id: &str, title: &str, alternatives: &[&str]) -> Candidate {
        Candidate {
            id: id.into(),
            title: title.into(),
            alternative_titles: alternatives.iter().map(|name| (*name).into()).collect(),
            year: String::new(),
            poster: None,
        }
    }

    #[test]
    fn a_sure_match_is_the_only_entry_of_the_same_name() {
        let one_piece = serie("One Piece", &["ワンピース"]);
        let found = [
            candidate("1", "One Piece: Party", &[]),
            candidate("2", "ONE PIECE!", &[]),
        ];
        assert_eq!(sure_match(&one_piece, &found).as_deref(), Some("2"));
        let by_alternative = [candidate("3", "Wan Pisu", &["ワンピース"])];
        assert_eq!(sure_match(&one_piece, &by_alternative).as_deref(), Some("3"));
        let two = [candidate("1", "One Piece", &[]), candidate("2", "One-Piece", &[])];
        assert_eq!(sure_match(&one_piece, &two), None);
        assert_eq!(same_name(&one_piece, &two), HashSet::from(["1".into(), "2".into()]));
        assert_eq!(sure_match(&one_piece, &[candidate("1", "Naruto", &[])]), None);
    }

    #[test]
    fn the_unsure_series_are_asked_about_one_at_a_time() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            use crate::source_engine::TEST_PLUGIN;
            let engine = Arc::new(Engine::new(SourceDefinition::parse(TEST_PLUGIN).unwrap()).unwrap());
            let (events, mut link) = Link::collecting();
            let (questions, asked) = mpsc::unbounded_channel();
            let (replies, mut answered) = mpsc::unbounded_channel();
            for id in 1..=3 {
                let unsure = Unsure {
                    serie: SerieDto {
                        id,
                        ..serie("One", &[])
                    },
                    query: "One".into(),
                    found: Ok(vec![candidate("a", "One", &[]), candidate("b", "One", &[])]),
                };
                assert!(questions.send(unsure).is_ok());
            }
            tokio::spawn(ask_each(engine, events, Arc::default(), asked, replies));

            let (question, reply) = link.question().await.unwrap();
            assert_eq!((question.serie_id, question.same_name.len()), (1, 2));
            assert!(reply.send(Answer::Use("b".into())).is_ok());
            let used = Reply {
                serie_id: 1,
                external_id: Some("b".into()),
            };
            assert_eq!(answered.recv().await, Some(used));

            let (question, reply) = link.question().await.unwrap();
            assert_eq!(question.serie_id, 2);
            assert!(reply.send(Answer::Skip).is_ok());
            let skipped = Reply {
                serie_id: 2,
                external_id: None,
            };
            assert_eq!(answered.recv().await, Some(skipped));

            // A cancel drops the question: no answer comes any more.
            let (question, reply) = link.question().await.unwrap();
            assert_eq!(question.serie_id, 3);
            drop(reply);
            assert_eq!(answered.recv().await, None);
        });
    }

    #[test]
    fn other_names_are_searched_once_each() {
        let one_piece = serie("One Piece", &["ONE PIECE!", "ワンピース", "", "Wan Pisu", "wan-pisu"]);
        assert_eq!(other_names(&one_piece), ["ワンピース", "Wan Pisu"]);
        assert!(other_names(&serie("One Piece", &[])).is_empty());
    }

    #[test]
    fn a_plugin_supports_the_fields_it_reads() {
        use crate::source_engine::TEST_PLUGIN;
        let full = Fields::supported(&SourceDefinition::parse(TEST_PLUGIN).unwrap());
        assert!(full.description && full.poster && full.relations && full.person_details);
        assert!(full.banner && full.similar);
        let mut partial: serde_json::Value = serde_json::from_str(TEST_PLUGIN).unwrap();
        partial["person"] = serde_json::Value::Null;
        partial["serie"]["banner"] = serde_json::Value::Null;
        partial["serie"]["similar"] = serde_json::json!([]);
        let partial = Fields::supported(&serde_json::from_value(partial).unwrap());
        assert!(partial.description && partial.poster && partial.relations);
        assert!(!partial.banner && !partial.similar && !partial.person_details);
    }

    #[test]
    fn lists_are_filled_merged_or_replaced() {
        let same = |a: &i32, b: &i32| a == b;
        let write = |overwrite, current: &[i32], incoming: &[i32]| {
            let mut current = current.to_vec();
            write_list(overwrite, &mut current, incoming.to_vec(), same);
            current
        };
        assert_eq!(write(Overwrite::FillEmpty, &[1], &[2]), [1]);
        assert_eq!(write(Overwrite::FillEmpty, &[], &[2]), [2]);
        assert_eq!(write(Overwrite::Merge, &[1, 2], &[2, 3]), [1, 2, 3]);
        assert_eq!(write(Overwrite::Replace, &[1, 2], &[3]), [3]);
        assert_eq!(write(Overwrite::Replace, &[1, 2], &[]), [1, 2]);
    }

    #[test]
    fn names_match_whatever_the_order_of_their_words() {
        let person = PersonDto {
            id: 1,
            first_name: "Eiichiro".into(),
            last_name: "Oda".into(),
            pseudonym: String::new(),
            description: String::new(),
            serie_ids: Vec::new(),
            series: Vec::new(),
        };
        assert_eq!(person_key(&person), name_key("ODA Eiichiro"));
        assert_ne!(person_key(&person), name_key("Oda"));
    }
}
