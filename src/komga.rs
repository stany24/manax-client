//! The Komga server a migration reads from.

use std::time::Duration;

use manax_library::chrono::{DateTime, Utc};
use manax_library::dto::date;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

const PAGE_SIZE: u32 = 500;
const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Page<T> {
    content: Vec<T>,
    last: bool,
    total_elements: usize,
}

impl<T> Default for Page<T> {
    fn default() -> Self {
        Self {
            content: Vec::new(),
            last: true,
            total_elements: 0,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Library {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct User {
    pub email: String,
    pub roles: Vec<String>,
}

impl User {
    pub fn is_admin(&self) -> bool {
        self.roles.iter().any(|role| role == "ADMIN")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(default)]
pub struct Author {
    pub name: String,
    pub role: String,
}

impl Author {
    /// First name, last name and pseudonym: a name of two words is a first and a last name, any other a pseudonym.
    pub fn name_parts(&self) -> (String, String, String) {
        name_parts(&self.name)
    }
}

/// First name, last name and pseudonym of a full name: two words are a first and a last name, any other a pseudonym.
pub fn name_parts(name: &str) -> (String, String, String) {
    let parts: Vec<&str> = name.split(' ').filter(|part| !part.is_empty()).collect();
    match parts[..] {
        [first, last] => (first.to_owned(), last.to_owned(), String::new()),
        _ => (String::new(), String::new(), name.to_owned()),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AlternateTitle {
    pub label: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SerieMetadata {
    pub title: String,
    pub summary: String,
    pub status: String,
    pub tags: Vec<String>,
    pub alternate_titles: Vec<AlternateTitle>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct BooksMetadata {
    authors: Vec<Author>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Serie {
    pub id: String,
    pub library_id: String,
    /// The folder on disk.
    pub name: String,
    books_metadata: BooksMetadata,
    pub metadata: SerieMetadata,
}

impl Serie {
    pub fn authors(&self) -> &[Author] {
        &self.books_metadata.authors
    }

    /// What Komga shows: the title, else the folder.
    pub fn title(&self) -> &str {
        if self.metadata.title.trim().is_empty() {
            &self.name
        } else {
            &self.metadata.title
        }
    }
}

/// Of the Komga account the migration is connected with.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadProgress {
    /// From 1.
    #[serde(default)]
    pub page: i64,
    #[serde(default)]
    pub completed: bool,
    #[serde(with = "date")]
    pub read_date: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct BookMetadata {
    title: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Book {
    pub id: String,
    pub series_id: String,
    pub number: i64,
    /// The file on disk.
    pub name: String,
    metadata: BookMetadata,
    #[serde(with = "date::option")]
    pub created: Option<DateTime<Utc>>,
    #[serde(with = "date::option")]
    pub last_modified: Option<DateTime<Utc>>,
    pub read_progress: Option<ReadProgress>,
}

impl Book {
    /// What Komga shows: the title, else the file.
    pub fn title(&self) -> &str {
        if self.metadata.title.trim().is_empty() {
            &self.name
        } else {
            &self.metadata.title
        }
    }
}

/// The search body of what is in one of the libraries.
fn in_libraries(libraries: &[Library]) -> serde_json::Value {
    let conditions: Vec<_> = libraries
        .iter()
        .map(|library| json!({"libraryId": {"operator": "is", "value": library.id}}))
        .collect();
    json!({"condition": {"anyOf": conditions}})
}

/// Whether `host` is an http(s) address.
pub fn is_address(host: &str) -> bool {
    Url::parse(host.trim()).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// A failure talking to Komga. The text names the server, so it only goes to the log.
#[derive(Debug)]
pub struct Error(pub String);

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        // `without_url`: the address is the user's.
        Self(error.without_url().to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A Komga server, signed in with basic authentication. Cheap to clone.
#[derive(Clone)]
pub struct Komga {
    client: Client,
    host: Url,
    username: String,
    password: String,
}

impl Komga {
    /// Checks the credentials against the server.
    pub async fn connect(host: &str, username: &str, password: &str) -> Result<Self, Error> {
        if !is_address(host) {
            return Err(Error("invalid address".into()));
        }
        let host = Url::parse(host.trim()).map_err(|_| Error("invalid address".into()))?;
        let client = Client::builder().timeout(TIMEOUT).build()?;
        let komga = Self {
            client,
            host,
            username: username.to_owned(),
            password: password.to_owned(),
        };
        komga.get("api/v2/users/me").send().await?.error_for_status()?;
        Ok(komga)
    }

    fn url(&self, path: &str) -> Url {
        // The host may carry a path (a reverse proxy): joined as a folder.
        let mut base = self.host.clone();
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        base.join(path).expect("a fixed path")
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(self.url(path))
            .basic_auth(&self.username, Some(&self.password))
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(self.url(path))
            .basic_auth(&self.username, Some(&self.password))
    }

    async fn json<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        Ok(self.get(path).send().await?.error_for_status()?.json().await?)
    }

    pub async fn libraries(&self) -> Result<Vec<Library>, Error> {
        self.json("api/v1/libraries").await
    }

    pub async fn users(&self) -> Result<Vec<User>, Error> {
        self.json("api/v2/users").await
    }

    pub async fn series(&self, libraries: &[Library]) -> Result<Vec<Serie>, Error> {
        if libraries.is_empty() {
            return Ok(Vec::new());
        }
        self.all_pages("api/v1/series/list", &in_libraries(libraries), |_, _| ())
            .await
    }

    /// The books of the libraries, in a few requests rather than one a serie: Komga takes long to answer each.
    /// `progress` gets how many are loaded and how many there are after each page.
    pub async fn books(&self, libraries: &[Library], progress: impl FnMut(usize, usize)) -> Result<Vec<Book>, Error> {
        if libraries.is_empty() {
            return Ok(Vec::new());
        }
        self.all_pages("api/v1/books/list", &in_libraries(libraries), progress)
            .await
    }

    pub async fn book_file(&self, book_id: &str) -> Result<Vec<u8>, Error> {
        let response = self
            .get(&format!("api/v1/books/{book_id}/file"))
            .send()
            .await?
            .error_for_status()?;
        Ok(response.bytes().await?.to_vec())
    }

    /// `None` when the serie has no thumbnail.
    pub async fn poster(&self, serie_id: &str) -> Result<Option<Vec<u8>>, Error> {
        let response = self.get(&format!("api/v1/series/{serie_id}/thumbnail")).send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.bytes().await?.to_vec()))
    }

    async fn all_pages<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<Vec<T>, Error> {
        let mut items = Vec::new();
        for page in 0.. {
            let response = self
                .post(&format!("{path}?page={page}&size={PAGE_SIZE}"))
                .json(body)
                .send()
                .await?
                .error_for_status()?;
            let result: Page<T> = response.json().await?;
            items.extend(result.content);
            progress(items.len(), result.total_elements.max(items.len()));
            if result.last {
                break;
            }
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn two_words_are_a_first_and_a_last_name() {
        let author = |name: &str| Author {
            name: name.into(),
            role: "writer".into(),
        };
        assert_eq!(
            author("Eiichiro  Oda").name_parts(),
            ("Eiichiro".into(), "Oda".into(), String::new())
        );
        assert_eq!(author("Oda").name_parts(), (String::new(), String::new(), "Oda".into()));
        assert_eq!(
            author("Akira Toriyama Sensei").name_parts(),
            (String::new(), String::new(), "Akira Toriyama Sensei".into())
        );
    }

    #[test]
    fn a_serie_is_read_as_komga_sends_it() {
        let serie: Serie = serde_json::from_value(json!({
            "id": "s1", "libraryId": "l1", "name": "folder",
            "booksMetadata": {"authors": [{"name": "A B", "role": "writer"}]},
            "metadata": {"title": " ", "summary": "x", "status": "ENDED", "tags": ["a"],
                         "alternateTitles": [{"label": "ja", "title": "t"}]}
        }))
        .unwrap();
        assert_eq!(serie.title(), "folder");
        assert_eq!(serie.authors().len(), 1);
        assert_eq!(serie.metadata.alternate_titles[0].label, "ja");
    }

    #[test]
    fn a_book_reads_its_dates_with_and_without_an_offset() {
        let book: Book = serde_json::from_value(json!({
            "id": "b1", "seriesId": "s1", "number": 3, "name": "file", "metadata": {"title": "Title"},
            "created": "2024-01-02T03:04:05", "lastModified": "2024-01-02T03:04:05Z",
            "readProgress": {"page": 4, "completed": false, "readDate": "2024-02-03T04:05:06.5Z"}
        }))
        .unwrap();
        assert_eq!(book.title(), "Title");
        assert_eq!(book.series_id, "s1");
        assert_eq!(book.created, book.last_modified);
        assert_eq!(book.read_progress.unwrap().page, 4);
        let book: Book = serde_json::from_value(json!({"id": "b2", "created": null})).unwrap();
        assert!(book.created.is_none() && book.read_progress.is_none());
    }

    #[test]
    fn a_page_without_content_is_the_last() {
        let page: Page<Book> = serde_json::from_value(json!({})).unwrap();
        assert!(page.last && page.content.is_empty());
    }

    #[test]
    fn urls_join_under_the_hosts_path() {
        let komga = |host: &str| Komga {
            client: Client::new(),
            host: Url::parse(host).unwrap(),
            username: String::new(),
            password: String::new(),
        };
        assert_eq!(
            komga("http://h:1/komga").url("api/v1/libraries").as_str(),
            "http://h:1/komga/api/v1/libraries"
        );
        assert_eq!(komga("http://h:1").url("api/v1/x").as_str(), "http://h:1/api/v1/x");
    }
}
