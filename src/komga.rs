//! The Komga server a migration reads from.

use std::time::Duration;

use manax_library::chrono::{DateTime, Utc};
use manax_library::dto::date;
use reqwest::header::HeaderValue;
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

const TIMEOUT: Duration = Duration::from_secs(300);
/// Sent empty, Komga answers with the id of the session it opened; sent with that id, it uses the session.
const SESSION_HEADER: &str = "X-Auth-Token";

#[derive(Debug, Deserialize)]
struct Page<T> {
    #[serde(default = "Vec::new")]
    content: Vec<T>,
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
    pub id: String,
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

/// Of the Komga account the migration is connected with, or of any user from [its database](crate::komga_db).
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
struct Media {
    pages_count: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Book {
    pub id: String,
    pub series_id: String,
    /// The position in the serie, from 1: not the chapter number.
    pub number: i64,
    /// The file on disk.
    pub name: String,
    pub size_bytes: u64,
    metadata: BookMetadata,
    media: Media,
    #[serde(with = "date::option")]
    pub created: Option<DateTime<Utc>>,
    #[serde(with = "date::option")]
    pub last_modified: Option<DateTime<Utc>>,
    pub read_progress: Option<ReadProgress>,
}

impl Book {
    /// `None` when blank.
    pub fn title(&self) -> Option<&str> {
        Some(self.metadata.title.as_str()).filter(|title| !title.trim().is_empty())
    }

    /// The one book `parts` make, in order: the first one, with the size and the dates of all. The title goes when it
    /// is only the file name, which tells a part. Its own reading progress is not joined: see
    /// [`ReadProgress::joined`].
    pub fn joined(parts: &[&Self]) -> Option<Self> {
        let (first, rest) = parts.split_first()?;
        let mut book = (*first).clone();
        if rest.is_empty() {
            return Some(book);
        }
        if book.metadata.title.trim() == book.name.trim() {
            book.metadata.title.clear();
        }
        book.size_bytes = parts.iter().map(|part| part.size_bytes).sum();
        book.created = parts.iter().filter_map(|part| part.created).min();
        book.last_modified = parts.iter().filter_map(|part| part.last_modified).max();
        Some(book)
    }
}

impl ReadProgress {
    /// The progress in the one book `parts` make, from that in each: as far as the last part read. `None` when
    /// none was.
    pub fn joined(parts: &[&Book], of: impl Fn(&Book) -> Option<Self>) -> Option<Self> {
        let (index, mut progress) = parts
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, part)| Some((index, of(part)?)))?;
        let pages = |parts: &[&Book]| parts.iter().map(|part| part.media.pages_count).sum::<i64>();
        if progress.completed {
            progress.page = pages(&parts[..=index]);
            progress.completed = index + 1 == parts.len();
        } else {
            progress.page += pages(&parts[..index]);
        }
        Some(progress)
    }
}

/// Whether `host` is an http(s) address.
pub fn is_address(host: &str) -> bool {
    Url::parse(host.trim()).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// A failure talking to Komga. The text names the server, so it only goes to the log.
#[derive(Debug)]
pub struct Error {
    text: String,
    /// What Komga answered, `None` when it did not.
    pub status: Option<reqwest::StatusCode>,
    /// The credentials are right, but the account is not an admin.
    pub not_admin: bool,
}

impl Error {
    fn invalid_address() -> Self {
        Self {
            text: "invalid address".into(),
            status: None,
            not_admin: false,
        }
    }

    fn not_admin() -> Self {
        Self {
            text: "the account is not an admin".into(),
            status: None,
            not_admin: true,
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        // `without_url`: the address is the user's.
        Self {
            status: error.status(),
            text: error.without_url().to_string(),
            not_admin: false,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// A Komga server, signed in with basic authentication. Cheap to clone.
///
/// Every request carries the session of the sign-in too: Komga then skips checking the password, which is slow on
/// purpose. The credentials still go along, for when the session is gone.
#[derive(Clone)]
pub struct Komga {
    client: Client,
    host: Url,
    username: String,
    password: String,
    session: Option<HeaderValue>,
}

impl Komga {
    /// Checks the credentials against the server, and that the account is an admin: any other sees only part of it.
    pub async fn connect(host: &str, username: &str, password: &str) -> Result<Self, Error> {
        if !is_address(host) {
            return Err(Error::invalid_address());
        }
        let host = Url::parse(host.trim()).map_err(|_| Error::invalid_address())?;
        let client = Client::builder().timeout(TIMEOUT).build()?;
        let mut komga = Self {
            client,
            host,
            username: username.to_owned(),
            password: password.to_owned(),
            session: Some(HeaderValue::from_static("")),
        };
        let response = komga.get("api/v2/users/me").send().await?.error_for_status()?;
        komga.session = response.headers().get(SESSION_HEADER).cloned().map(|mut session| {
            session.set_sensitive(true);
            session
        });
        let user: User = response.json().await?;
        if !user.is_admin() {
            return Err(Error::not_admin());
        }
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

    fn get(&self, path: &str) -> RequestBuilder {
        self.signed(self.client.get(self.url(path)))
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.signed(self.client.post(self.url(path)))
    }

    fn signed(&self, request: RequestBuilder) -> RequestBuilder {
        let request = request.basic_auth(&self.username, Some(&self.password));
        match &self.session {
            Some(session) => request.header(SESSION_HEADER, session.clone()),
            None => request,
        }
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

    pub async fn series(&self, library: &Library) -> Result<Vec<Serie>, Error> {
        self.all_of("api/v1/series/list", library).await
    }

    pub async fn books(&self, library: &Library) -> Result<Vec<Book>, Error> {
        self.all_of("api/v1/books/list", library).await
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

    /// What is in the library, in one request: for each page, Komga counts the whole library again and goes through
    /// all that comes before the page.
    async fn all_of<T: DeserializeOwned>(&self, path: &str, library: &Library) -> Result<Vec<T>, Error> {
        let response = self
            .post(&format!("{path}?unpaged=true"))
            .json(&json!({"condition": {"libraryId": {"operator": "is", "value": library.id}}}))
            .send()
            .await?
            .error_for_status()?;
        let page: Page<T> = response.json().await?;
        Ok(page.content)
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
            "id": "b1", "seriesId": "s1", "number": 3, "name": "file", "sizeBytes": 5, "metadata": {"title": "Title"},
            "created": "2024-01-02T03:04:05", "lastModified": "2024-01-02T03:04:05Z",
            "readProgress": {"page": 4, "completed": false, "readDate": "2024-02-03T04:05:06.5Z"}
        }))
        .unwrap();
        assert_eq!(book.title(), Some("Title"));
        assert_eq!(book.series_id, "s1");
        assert_eq!(book.size_bytes, 5);
        assert_eq!(book.created, book.last_modified);
        assert_eq!(book.read_progress.unwrap().page, 4);
        let book: Book = serde_json::from_value(json!({"id": "b2", "created": null})).unwrap();
        assert!(book.created.is_none() && book.read_progress.is_none() && book.title().is_none());
    }

    #[test]
    fn the_parts_of_a_chapter_make_one_book() {
        let part = |name: &str, day: u32| -> Book {
            let date = format!("2024-01-0{day}T00:00:00Z");
            serde_json::from_value(json!({
                "id": name, "name": name, "sizeBytes": 5, "metadata": {"title": name}, "media": {"pagesCount": 10},
                "created": date, "lastModified": date
            }))
            .unwrap()
        };
        let (first, second) = (part("12.1", 2), part("12.2", 3));
        let parts = [&first, &second];
        let book = Book::joined(&parts).unwrap();
        assert_eq!((book.id.as_str(), book.title(), book.size_bytes), ("12.1", None, 10));
        assert_eq!(
            (book.created, book.last_modified),
            (first.created, second.last_modified)
        );
        assert_eq!(Book::joined(&parts[..1]).unwrap().title(), Some("12.1"));

        let joined = |reads: [Option<(i64, bool)>; 2]| {
            let progress = ReadProgress::joined(&parts, |part| {
                let (page, completed) = reads[usize::from(part.id == "12.2")]?;
                Some(ReadProgress {
                    page,
                    completed,
                    read_date: Utc::now(),
                })
            })?;
            Some((progress.page, progress.completed))
        };
        assert_eq!(joined([None, None]), None);
        assert_eq!(joined([Some((4, false)), None]), Some((4, false)));
        assert_eq!(joined([Some((10, true)), None]), Some((10, false)));
        assert_eq!(joined([Some((10, true)), Some((3, false))]), Some((13, false)));
        assert_eq!(joined([None, Some((10, true))]), Some((20, true)));
    }

    #[test]
    fn a_page_without_content_is_empty() {
        let page: Page<Book> = serde_json::from_value(json!({})).unwrap();
        assert!(page.content.is_empty());
    }

    #[test]
    fn urls_join_under_the_hosts_path() {
        let komga = |host: &str| Komga {
            client: Client::new(),
            host: Url::parse(host).unwrap(),
            username: String::new(),
            password: String::new(),
            session: None,
        };
        assert_eq!(
            komga("http://h:1/komga").url("api/v1/libraries").as_str(),
            "http://h:1/komga/api/v1/libraries"
        );
        assert_eq!(komga("http://h:1").url("api/v1/x").as_str(), "http://h:1/api/v1/x");
    }
}
