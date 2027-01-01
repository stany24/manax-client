//! Runs a source plugin ([`SourceDefinition`]): sends its requests and reads its fields, and nothing else. A plugin is
//! data, not code: it reaches only its hosts, over HTTPS (redirects included), one request at a time at its pace (one a
//! second at most, see [`web`]), and
//! answers are read through JSON paths, CSS selectors and regular expressions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use html5ever::driver::{self, ParseOpts};
use html5ever::tendril::TendrilSink;
use html5ever::tree_builder::TreeBuilderOpts;
use manax_library::dto::serie::{SerieRelationType, Status};
use manax_library::dto::source::{
    Nodes, RequestMethod, RequestSpec, ResponseFormat, Selector, SourceDefinition, https_host, relation_named,
    status_named,
};
use manax_library::json_path::{JsonPath, Node};
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, StatusCode, redirect};
use scraper::{ElementRef, Html, HtmlTreeSink};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::web;

const TIMEOUT: Duration = Duration::from_secs(30);
/// The largest answer read, a page or an image.
const MAX_ANSWER: usize = 20 << 20;
/// A source limiting the rate is waited for this many times, at most `MAX_RATE_WAIT` each.
const RATE_RETRIES: u32 = 3;
const MAX_RATE_WAIT: Duration = Duration::from_secs(60);
const DEFAULT_RATE_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum Error {
    /// A URL outside the plugin's hosts, or not HTTPS.
    HostNotAllowed,
    Unreachable(reqwest::Error),
    /// The source answered with this status.
    Refused(StatusCode),
    TooLarge,
    /// The answer is not the JSON the plugin reads.
    Unreadable,
}

impl Error {
    /// The key of its text in `Texts`.
    pub fn key(&self) -> &'static str {
        match self {
            Error::HostNotAllowed => "SourceHostNotAllowed",
            Error::Unreachable(_) => "SourceUnreachable",
            Error::Refused(_) => "SourceRefused",
            Error::TooLarge => "SourceTooLarge",
            Error::Unreadable => "SourceUnreadable",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::HostNotAllowed => f.write_str("the URL is outside the hosts of the plugin"),
            Error::Unreachable(error) => write!(f, "{error}"),
            Error::Refused(status) => write!(f, "the source answered {status}"),
            Error::TooLarge => f.write_str("the answer is too large"),
            Error::Unreadable => f.write_str("the answer cannot be read"),
        }
    }
}

/// An entry found by a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub alternative_titles: Vec<String>,
    pub year: String,
    /// The URL of its image.
    pub poster: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credit {
    pub id: Option<String>,
    pub name: String,
    pub role: String,
}

/// What a plugin read of an entry; empty where it reads nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceSerie {
    pub description: Option<String>,
    pub status: Option<Status>,
    /// Name and language (empty when unknown).
    pub alternative_titles: Vec<(String, String)>,
    pub tags: Vec<String>,
    pub persons: Vec<Credit>,
    pub poster: Option<String>,
    pub banner: Option<String>,
    /// An image to lay over the banner, see `prepare::overlaid`.
    pub banner_overlay: Option<String>,
    pub relations: Vec<(String, SerieRelationType)>,
    pub similar: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourcePerson {
    pub description: Option<String>,
    pub poster: Option<String>,
}

/// A plugin ready to run: its expressions compiled, its own HTTP client.
pub struct Engine {
    definition: SourceDefinition,
    paths: HashMap<String, JsonPath>,
    css: HashMap<String, scraper::Selector>,
    patterns: HashMap<String, Regex>,
    client: Client,
    last_request: Mutex<Option<Instant>>,
}

/// Where values are read: a node of a JSON document or an element of an HTML one.
#[derive(Clone, Copy)]
enum Place<'a> {
    Json { document: &'a Value, node: Node<'a> },
    Html(ElementRef<'a>),
}

enum Document {
    Json(Value),
    Html(Html),
}

impl Document {
    fn root(&self) -> Place<'_> {
        match self {
            Document::Json(document) => Place::Json {
                document,
                node: Node::root(document),
            },
            Document::Html(html) => Place::Html(html.root_element()),
        }
    }
}

impl Engine {
    /// Checks the plugin whole, as the server cannot: its CSS selectors and regular expressions too.
    pub fn new(definition: SourceDefinition) -> Result<Self, String> {
        definition.check()?;
        let mut paths = HashMap::from([(String::new(), JsonPath::parse("").map_err(|error| error.to_string())?)]);
        let mut css = HashMap::new();
        let mut patterns = HashMap::new();
        let (all_nodes, selectors) = parts(&definition);
        let wheres = all_nodes
            .iter()
            .map(|nodes| (&nodes.path, &nodes.css))
            .chain(selectors.iter().map(|selector| (&selector.path, &selector.css)));
        for (path, selector) in wheres {
            if let Some(path) = path {
                let parsed = JsonPath::parse(path).map_err(|error| error.to_string())?;
                paths.insert(path.clone(), parsed);
            }
            if let Some(text) = selector {
                let parsed = scraper::Selector::parse(text).map_err(|error| format!("css \"{text}\": {error}"))?;
                css.insert(text.clone(), parsed);
            }
        }
        for pattern in selectors.iter().filter_map(|selector| selector.pattern.as_ref()) {
            let regex = Regex::new(pattern).map_err(|error| format!("pattern \"{pattern}\": {error}"))?;
            patterns.insert(pattern.clone(), regex);
        }
        let hosts: Arc<[String]> = definition.hosts.clone().into();
        let client = Client::builder()
            .user_agent("Manax/1.0")
            .timeout(TIMEOUT)
            .redirect(redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 5 || !allowed(&hosts, attempt.url().as_str()) {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            definition,
            paths,
            css,
            patterns,
            client,
            last_request: Mutex::new(None),
        })
    }

    /// The entries the source finds for `query`, each once.
    pub async fn search(&self, query: &str) -> Result<Vec<Candidate>, Error> {
        let spec = &self.definition.search;
        let document = self.fetch(&spec.request, &[("query", query)]).await?;
        Ok(self.read_candidates(&document))
    }

    fn read_candidates(&self, document: &Document) -> Vec<Candidate> {
        let spec = &self.definition.search;
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for place in self.items(&spec.results, document.root()) {
            let Some(id) = self.first(&spec.id, place, "") else {
                continue;
            };
            let Some(title) = self.first(&spec.title, place, &id) else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            let mut alternative_titles: Vec<String> = Vec::new();
            for selector in &spec.alternative_titles {
                for name in self.values(selector, place, &id) {
                    if name != title && !alternative_titles.contains(&name) {
                        alternative_titles.push(name);
                    }
                }
            }
            let year = spec
                .year
                .as_ref()
                .and_then(|year| self.first(year, place, &id))
                .unwrap_or_default();
            let poster = spec.poster.as_ref().and_then(|poster| self.first(poster, place, &id));
            found.push(Candidate {
                id,
                title,
                alternative_titles,
                year,
                poster,
            });
        }
        found
    }

    /// The entry `id` of the source.
    pub async fn serie(&self, id: &str) -> Result<SourceSerie, Error> {
        let document = self.fetch(&self.definition.serie.request, &[("id", id)]).await?;
        Ok(self.read_serie(&document, id))
    }

    fn read_serie(&self, document: &Document, id: &str) -> SourceSerie {
        let spec = &self.definition.serie;
        let root = document.root();
        let first = |selector: &Option<Selector>| selector.as_ref().and_then(|selector| self.first(selector, root, id));
        let mut serie = SourceSerie {
            description: first(&spec.description),
            status: spec.status.as_ref().and_then(|selector| {
                self.values(selector, root, id)
                    .iter()
                    .find_map(|name| status_named(name))
            }),
            poster: first(&spec.poster),
            banner: first(&spec.banner),
            banner_overlay: first(&spec.banner_overlay),
            ..SourceSerie::default()
        };
        for title in &spec.alternative_titles {
            for place in self.items(&title.items, root) {
                let language = title
                    .language
                    .as_ref()
                    .and_then(|language| self.first(language, place, id));
                for name in self.values(&title.name, place, id) {
                    let title = (name, language.clone().unwrap_or_default());
                    if !serie.alternative_titles.iter().any(|known| known.0 == title.0) {
                        serie.alternative_titles.push(title);
                    }
                }
            }
        }
        for selector in &spec.tags {
            for tag in self.values(selector, root, id) {
                if !serie.tags.iter().any(|known| known.eq_ignore_ascii_case(&tag)) {
                    serie.tags.push(tag);
                }
            }
        }
        for credits in &spec.persons {
            for place in self.items(&credits.items, root) {
                let (Some(name), Some(role)) = (
                    self.first(&credits.name, place, id),
                    self.first(&credits.role, place, id),
                ) else {
                    continue;
                };
                let person_id = credits.id.as_ref().and_then(|selector| self.first(selector, place, id));
                let credit = Credit {
                    id: person_id,
                    name,
                    role,
                };
                if !serie.persons.contains(&credit) {
                    serie.persons.push(credit);
                }
            }
        }
        for relations in &spec.relations {
            for place in self.items(&relations.items, root) {
                let Some(related) = self.first(&relations.id, place, id) else {
                    continue;
                };
                let relation = self
                    .values(&relations.relation, place, id)
                    .iter()
                    .find_map(|name| relation_named(name));
                if let Some(relation) = relation
                    && related != id
                    && !serie.relations.iter().any(|known| known.0 == related)
                {
                    serie.relations.push((related, relation));
                }
            }
        }
        for selector in &spec.similar {
            for similar in self.values(selector, root, id) {
                if similar != id && !serie.similar.contains(&similar) {
                    serie.similar.push(similar);
                }
            }
        }
        serie
    }

    /// Whether the plugin reads the description and the poster of a person.
    pub fn person_details(&self) -> (bool, bool) {
        let person = self.definition.person.as_ref();
        (
            person.is_some_and(|person| person.description.is_some()),
            person.is_some_and(|person| person.poster.is_some()),
        )
    }

    /// The person `id` of the source, None when the plugin reads no persons.
    pub async fn person(&self, id: &str) -> Result<Option<SourcePerson>, Error> {
        let Some(spec) = &self.definition.person else {
            return Ok(None);
        };
        let document = self.fetch(&spec.request, &[("id", id)]).await?;
        let root = document.root();
        let first = |selector: &Option<Selector>| selector.as_ref().and_then(|selector| self.first(selector, root, id));
        Ok(Some(SourcePerson {
            description: first(&spec.description),
            poster: first(&spec.poster),
        }))
    }

    /// The bytes of an image the plugin read, from its hosts only.
    pub async fn image(&self, url: &str) -> Result<Vec<u8>, Error> {
        if !allowed(&self.definition.hosts, url) {
            return Err(Error::HostNotAllowed);
        }
        let sent = headers(&self.definition.headers, &[]);
        self.send(|client| client.get(url).headers(sent.clone())).await
    }

    async fn fetch(&self, request: &RequestSpec, values: &[(&str, &str)]) -> Result<Document, Error> {
        let url = fill(&request.url, values, true);
        if !allowed(&self.definition.hosts, &url) {
            return Err(Error::HostNotAllowed);
        }
        let mut sent = headers(&self.definition.headers, values);
        sent.extend(headers(&request.headers, values));
        let body = request.body.as_ref().map(|body| fill_body(body, values));
        let bytes = self
            .send(|client| {
                let builder = match request.method {
                    RequestMethod::Get => client.get(&url),
                    RequestMethod::Post => client.post(&url),
                };
                let builder = builder.headers(sent.clone());
                match &body {
                    Some(body) => builder.json(body),
                    None => builder,
                }
            })
            .await?;
        match request.format {
            ResponseFormat::Json => serde_json::from_slice(&bytes)
                .map(Document::Json)
                .map_err(|_| Error::Unreadable),
            ResponseFormat::Html => Ok(Document::Html(parse_page(&String::from_utf8_lossy(&bytes)))),
        }
    }

    /// Sends at the plugin's pace, waiting for a source that limits the rate a few times.
    async fn send(&self, request: impl Fn(&Client) -> reqwest::RequestBuilder) -> Result<Vec<u8>, Error> {
        let mut retries = 0;
        loop {
            self.throttle().await;
            let response = request(&self.client).send().await.map_err(Error::Unreachable)?;
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS && retries < RATE_RETRIES {
                retries += 1;
                let wait = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok()?.trim().parse().ok())
                    .map_or(DEFAULT_RATE_WAIT, Duration::from_secs)
                    .min(MAX_RATE_WAIT);
                tokio::time::sleep(wait).await;
                continue;
            }
            if !status.is_success() {
                return Err(Error::Refused(status));
            }
            return read_limited(response).await;
        }
    }

    /// The plugin's own pace, then the client's (`web::turn`): a plugin asking for faster still gets one a second.
    async fn throttle(&self) {
        let interval = Duration::from_millis(self.definition.min_interval_ms.into());
        let mut last = self.last_request.lock().await;
        if let Some(last) = *last {
            tokio::time::sleep(interval.saturating_sub(last.elapsed())).await;
        }
        web::turn().await;
        *last = Some(Instant::now());
    }

    /// The places of `nodes`, from `place`.
    fn items<'a>(&self, nodes: &Nodes, place: Place<'a>) -> Vec<Place<'a>> {
        match place {
            Place::Json { document, node } => match &nodes.path {
                Some(path) => self.paths[path]
                    .select(document, node)
                    .into_iter()
                    .flat_map(|found| match found.value {
                        // An array reached is its elements, as for values.
                        Value::Array(items) => items.iter().map(|value| Node { key: None, value }).collect(),
                        _ => vec![found],
                    })
                    .map(|node| Place::Json { document, node })
                    .collect(),
                None => vec![place],
            },
            Place::Html(element) => match &nodes.css {
                Some(css) => element.select(&self.css[css]).map(Place::Html).collect(),
                None => vec![place],
            },
        }
    }

    fn first(&self, selector: &Selector, place: Place<'_>, id: &str) -> Option<String> {
        self.values(selector, place, id).into_iter().next()
    }

    /// The values of `selector` read from `place`, changed as it says; `id` is the entry read.
    fn values(&self, selector: &Selector, place: Place<'_>, id: &str) -> Vec<String> {
        let raw = match &selector.value {
            Some(value) => vec![value.clone()],
            None => self.raw(selector, place),
        };
        let mut values: Vec<String> = raw
            .into_iter()
            .map(|value| if selector.strip_html { html_text(&value) } else { value })
            .collect();
        if let Some(separator) = &selector.split {
            values = values
                .iter()
                .flat_map(|value| value.split(separator.as_str()).map(str::to_owned))
                .collect();
        }
        values = tidy(values);
        if let Some(pattern) = &selector.pattern {
            let regex = &self.patterns[pattern];
            values = tidy(
                values
                    .iter()
                    .filter_map(|value| {
                        let found = regex.captures(value)?;
                        found
                            .get(1)
                            .or_else(|| found.get(0))
                            .map(|part| part.as_str().to_owned())
                    })
                    .collect(),
            );
        }
        if !selector.map.is_empty() || selector.map_only {
            values = tidy(
                values
                    .into_iter()
                    .filter_map(|value| match mapped(&selector.map, &value) {
                        Some(to) => Some(to.to_owned()),
                        None if selector.map_only => None,
                        None => Some(value),
                    })
                    .collect(),
            );
        }
        if let Some(template) = &selector.template {
            values = tidy(
                values
                    .iter()
                    .map(|value| fill(template, &[("value", value), ("id", id)], false))
                    .collect(),
            );
        }
        values
    }

    fn raw(&self, selector: &Selector, place: Place<'_>) -> Vec<String> {
        match place {
            Place::Json { document, node } => {
                self.paths[selector.path.as_deref().unwrap_or("")].strings(document, node)
            }
            Place::Html(element) => {
                let elements: Vec<ElementRef<'_>> = match &selector.css {
                    Some(css) => element.select(&self.css[css]).collect(),
                    None => vec![element],
                };
                elements
                    .into_iter()
                    .filter_map(|element| match &selector.attribute {
                        Some(name) => element.value().attr(name).map(str::to_owned),
                        None => Some(collapse_spaces(&element.text().collect::<String>())),
                    })
                    .collect()
            }
        }
    }
}

/// The node wheres and value selectors of a plugin, to compile them.
fn parts(definition: &SourceDefinition) -> (Vec<&Nodes>, Vec<&Selector>) {
    let search = &definition.search;
    let serie = &definition.serie;
    let mut nodes = vec![&search.results];
    let mut selectors = vec![&search.id, &search.title];
    selectors.extend(&search.alternative_titles);
    selectors.extend(&search.year);
    selectors.extend(&search.poster);
    selectors.extend(
        [
            &serie.description,
            &serie.status,
            &serie.poster,
            &serie.banner,
            &serie.banner_overlay,
        ]
        .into_iter()
        .flatten(),
    );
    for title in &serie.alternative_titles {
        nodes.push(&title.items);
        selectors.push(&title.name);
        selectors.extend(&title.language);
    }
    selectors.extend(&serie.tags);
    for credit in &serie.persons {
        nodes.push(&credit.items);
        selectors.extend(&credit.id);
        selectors.extend([&credit.name, &credit.role]);
    }
    for relation in &serie.relations {
        nodes.push(&relation.items);
        selectors.extend([&relation.id, &relation.relation]);
    }
    selectors.extend(&serie.similar);
    if let Some(person) = &definition.person {
        selectors.extend([&person.description, &person.poster].into_iter().flatten());
    }
    (nodes, selectors)
}

/// An HTTPS URL to one of the hosts.
fn allowed(hosts: &[String], url: &str) -> bool {
    https_host(url).is_some_and(|host| hosts.iter().any(|allowed| allowed.eq_ignore_ascii_case(host)))
}

fn mapped<'a>(map: &'a BTreeMap<String, String>, value: &str) -> Option<&'a str> {
    let value = value.to_lowercase();
    map.iter()
        .find(|(from, _)| from.to_lowercase() == value)
        .map(|(_, to)| to.as_str())
}

/// Trimmed, the empty ones dropped.
fn tidy(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect()
}

/// `${name}` replaced by its value, encoded for a URL when `encode`.
fn fill(template: &str, values: &[(&str, &str)], encode: bool) -> String {
    let mut text = template.to_owned();
    for (name, value) in values {
        let value = if encode {
            encode_component(value)
        } else {
            value.replace(|c: char| c.is_control(), " ")
        };
        text = text.replace(&format!("${{{name}}}"), &value);
    }
    text
}

/// The headers of a plugin with their values filled, those that cannot be sent left out.
fn headers(headers: &BTreeMap<String, String>, values: &[(&str, &str)]) -> HeaderMap {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = HeaderName::try_from(name.as_str()).ok()?;
            Some((name, HeaderValue::try_from(fill(value, values, false)).ok()?))
        })
        .collect()
}

/// The body with its strings filled; a string that is exactly `${id:int}` becomes the id as a number when it is one.
fn fill_body(body: &Value, values: &[(&str, &str)]) -> Value {
    match body {
        Value::String(text) if text == "${id:int}" => {
            let id = values
                .iter()
                .find(|(name, _)| *name == "id")
                .map_or("", |(_, value)| value);
            match id.parse::<i64>() {
                Ok(number) => Value::from(number),
                Err(_) => Value::from(id),
            }
        }
        Value::String(text) => Value::String(fill(text, values, false)),
        Value::Array(items) => Value::Array(items.iter().map(|item| fill_body(item, values)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), fill_body(value, values)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Percent-encodes all but the unreserved characters of RFC 3986.
fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of an HTML fragment: line breaks and paragraph ends as new lines, at most one empty line in a row.
pub fn html_text(fragment: &str) -> String {
    let breaks = Regex::new(r"(?i)<br\s*/?>|</p\s*>|</div\s*>|</li\s*>").expect("valid pattern");
    let marked = breaks.replace_all(fragment, "\n");
    let text: String = Html::parse_fragment(&marked).root_element().text().collect();
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines().map(collapse_spaces) {
        if line.is_empty() && lines.last().is_none_or(String::is_empty) {
            continue;
        }
        lines.push(line);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

/// A page as a browser without scripts reads it: what `<noscript>` holds is part of it. Pages that load their images
/// with a script often keep the real one there.
fn parse_page(page: &str) -> Html {
    let options = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    driver::parse_document(HtmlTreeSink::new(Html::new_document()), options).one(page)
}

async fn read_limited(mut response: reqwest::Response) -> Result<Vec<u8>, Error> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ANSWER as u64)
    {
        return Err(Error::TooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::Unreachable)? {
        if bytes.len() + chunk.len() > MAX_ANSWER {
            return Err(Error::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// A plugin that uses most of the format, for the tests.
#[cfg(test)]
pub const TEST_PLUGIN: &str = include_str!("source_engine/test_plugin.json");

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn engine(text: &str) -> Engine {
        Engine::new(SourceDefinition::parse(text).unwrap()).unwrap()
    }

    #[test]
    fn reads_json_answers() {
        let engine = engine(TEST_PLUGIN);
        let search = Document::Json(json!({"data": {"results": [
            {"id": 30013, "title": {"romaji": "One Piece", "english": "One Piece", "native": "ワンピース"},
             "synonyms": ["OP"], "startDate": {"year": 1997}, "cover": "f.jpg"},
            {"id": 1, "title": {"romaji": null}}
        ]}}));
        assert_eq!(
            engine.read_candidates(&search),
            [Candidate {
                id: "30013".into(),
                title: "One Piece".into(),
                alternative_titles: vec!["ワンピース".into(), "OP".into()],
                year: "1997".into(),
                poster: Some("https://img.example.org/small/30013/f.jpg".into()),
            }]
        );
        let serie = Document::Json(json!({"data": {
            "description": "A <i>pirate</i>.<br>\n<br>\nThe end.",
            "status": "107 Volumes (Ongoing)\n4 side stories (Complete)",
            "country": "JP",
            "title": {"romaji": "Wan Pisu", "english": "One Piece"},
            "altTitles": [{"ja": "ワンピース"}, {"fr": "One Piece"}],
            "synonyms": ["OP"],
            "genres": ["Action", "Adventure"],
            "tags": [{"name": "Pirates", "spoiler": false}, {"name": "Secret", "spoiler": true}],
            "staff": [
                {"role": "Story & Art", "person": {"id": 96881, "name": "Eiichiro Oda"}},
                {"role": "Art (vol 1-2)", "person": {"id": 3, "name": "Someone Else"}},
                {"role": "Assistant (vol 1-2)", "person": {"id": 2, "name": "Someone"}}
            ],
            "images": [{"type": "back", "file": "b.jpg"}, {"type": "cover", "file": "f.jpg"}],
            "banner": null,
            "characters": "https://img.example.org/characters.png",
            "relations": [
                {"relation": "SEQUEL", "entry": {"id": 5, "type": "MANGA"}},
                {"relation": "ADAPTATION", "entry": {"id": 6, "type": "MANGA"}},
                {"relation": "SIDE_STORY", "entry": {"id": 7, "type": "ANIME"}}
            ],
            "recommendations": [{"entry": {"id": 8}}, {"entry": null}]
        }}));
        assert_eq!(
            engine.read_serie(&serie, "30013"),
            SourceSerie {
                description: Some("A pirate.\n\nThe end.".into()),
                status: Some(Status::Ongoing),
                alternative_titles: vec![
                    ("Wan Pisu".into(), "ja-ro".into()),
                    ("One Piece".into(), "en".into()),
                    ("ワンピース".into(), "ja".into()),
                    ("OP".into(), String::new()),
                ],
                tags: vec!["Action".into(), "Adventure".into(), "Pirates".into()],
                persons: vec![
                    Credit {
                        id: Some("96881".into()),
                        name: "Eiichiro Oda".into(),
                        role: "author".into(),
                    },
                    Credit {
                        id: Some("3".into()),
                        name: "Someone Else".into(),
                        role: "artist".into(),
                    },
                ],
                poster: Some("https://img.example.org/covers/30013/f.jpg".into()),
                banner: None,
                banner_overlay: Some("https://img.example.org/characters.png".into()),
                relations: vec![("5".into(), SerieRelationType::Sequel)],
                similar: vec!["8".into()],
            }
        );
    }

    #[test]
    fn reads_html_pages_with_css_selectors() {
        let plugin = json!({
            "key": "html",
            "name": "Html",
            "hosts": ["example.org"],
            "search": {
                "request": {"url": "https://example.org/?q=${query}", "format": "html"},
                "results": {"css": "li.result"},
                "id": {"css": "a", "attribute": "href", "pattern": "/series/(\\d+)"},
                "title": {"css": "a"},
                "year": {"css": ".year"},
                "poster": {"css": "img", "attribute": "src", "pattern": "^https://.+"}
            },
            "serie": {
                "request": {"url": "https://example.org/series/${id}", "format": "html"},
                "description": {"css": "#summary"},
                "tags": [{"css": ".genres", "split": ","}]
            }
        });
        let engine = engine(&plugin.to_string());
        let page = parse_page(
            r#"<ul><li class="result"><a href="/series/12">One   <b>Piece</b></a><span class="year">1997</span>
                   <noscript><img src="https://example.org/12.webp"/></noscript><img src="data:image/svg+xml,x"/></li>
               <li class="result"><a href="/other">Nothing</a></li></ul>"#,
        );
        assert_eq!(
            engine.read_candidates(&Document::Html(page)),
            [Candidate {
                id: "12".into(),
                title: "One Piece".into(),
                alternative_titles: Vec::new(),
                year: "1997".into(),
                poster: Some("https://example.org/12.webp".into()),
            }]
        );
        let page = parse_page(r#"<p id="summary">Pirates.</p><p class="genres">Action, Drama</p>"#);
        let serie = engine.read_serie(&Document::Html(page), "12");
        assert_eq!(serie.description.as_deref(), Some("Pirates."));
        assert_eq!(serie.tags, ["Action", "Drama"]);
    }

    #[test]
    fn refuses_bad_expressions() {
        let mut plugin: Value = serde_json::from_str(TEST_PLUGIN).unwrap();
        plugin["serie"]["status"]["pattern"] = "(".into();
        assert!(Engine::new(serde_json::from_value(plugin).unwrap()).is_err());
    }

    #[test]
    fn templates_are_filled_and_encoded() {
        assert_eq!(
            fill("https://x.org/?q=${query}", &[("query", "a b&c/é")], true),
            "https://x.org/?q=a%20b%26c%2F%C3%A9"
        );
        assert_eq!(
            fill_body(&json!({"v": {"id": "${id:int}", "s": "${id}"}}), &[("id", "12")]),
            json!({"v": {"id": 12, "s": "12"}})
        );
        assert_eq!(fill_body(&json!("${id:int}"), &[("id", "a-1")]), json!("a-1"));
    }

    #[test]
    fn only_the_hosts_are_reached_over_https() {
        let hosts = vec!["api.example.org".to_owned()];
        assert!(allowed(&hosts, "https://api.example.org/x"));
        assert!(allowed(&hosts, "https://API.example.org:443/x"));
        assert!(!allowed(&hosts, "http://api.example.org/x"));
        assert!(!allowed(&hosts, "https://api.example.org.evil.org/x"));
        assert!(!allowed(&hosts, "https://evil.org/api.example.org"));
        assert!(!allowed(&hosts, "https://api.example.org@evil.org/"));
    }

    /// Reaches the sources of the plugins of manax-sources, cloned beside this repository:
    /// `cargo test -- --ignored live`.
    #[test]
    #[ignore = "needs manax-sources and reaches the sources over the network"]
    fn live_plugins_read_their_sources() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(live());
    }

    async fn live() {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../manax-sources");
        let mut files: Vec<_> = std::fs::read_dir(folder)
            .expect("manax-sources is not beside manax-client")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no plugin in manax-sources");
        for file in files {
            let engine = engine(&std::fs::read_to_string(file).unwrap());
            let key = &engine.definition.key;
            // Some sources lack the first one.
            let query = match key.as_str() {
                "comikey" => "8% Opacity",
                "webtoons" => "Tower of God",
                _ => "One Piece",
            };
            let found = engine
                .search(query)
                .await
                .unwrap_or_else(|error| panic!("{key}: {error}"));
            let first = found.first().unwrap_or_else(|| panic!("{key}: nothing found"));
            let cover = first
                .poster
                .as_deref()
                .unwrap_or_else(|| panic!("{key}: no cover found"));
            assert!(!engine.image(cover).await.unwrap().is_empty());
            let serie = engine
                .serie(&first.id)
                .await
                .unwrap_or_else(|error| panic!("{key}: {error}"));
            println!("{key}: {first:?}\n{serie:#?}");
            // A plugin may read some fields only.
            let spec = &engine.definition.serie;
            assert!(
                spec.description.is_none() || serie.description.is_some(),
                "{key}: no description"
            );
            assert!(
                spec.persons.is_empty() || !serie.persons.is_empty(),
                "{key}: no persons"
            );
            assert!(spec.poster.is_none() || serie.poster.is_some(), "{key}: no poster");
            assert!(
                spec.banner_overlay.is_none() || serie.banner_overlay.is_some(),
                "{key}: no banner overlay"
            );
            for url in [&serie.poster, &serie.banner, &serie.banner_overlay]
                .into_iter()
                .flatten()
            {
                assert!(!engine.image(url).await.unwrap().is_empty(), "{key}: {url}");
            }
            if let Some(credit) = serie.persons.iter().find(|credit| credit.id.is_some()) {
                let person = engine.person(credit.id.as_deref().unwrap()).await;
                println!("{key}: {person:?}");
                assert!(person.is_ok(), "{key}: {person:?}");
            }
        }
    }

    #[test]
    fn headers_are_filled() {
        let sent = headers(
            &BTreeMap::from([
                ("Referer".into(), "https://example.org/${id}".into()),
                ("not a name".into(), "x".into()),
            ]),
            &[("id", "7")],
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(sent["referer"], "https://example.org/7");
    }

    #[test]
    fn html_becomes_text() {
        assert_eq!(
            html_text("<p>One &amp; two</p><p>Three<br/>four</p>\n\n\n"),
            "One & two\nThree\nfour"
        );
    }
}
