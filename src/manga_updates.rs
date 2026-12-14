//! The public API of MangaUpdates, for the authors.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::sync::Mutex;

use crate::web;

const BASE_URL: &str = "https://api.mangaupdates.com/v1";
/// The least time between two requests to the API.
const MIN_INTERVAL: Duration = Duration::from_secs(3);
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Candidate {
    pub id: i64,
    #[serde(default)]
    pub name: String,
}

/// Empty fields when MangaUpdates has none.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Author {
    pub description: String,
    pub image_url: String,
}

#[derive(Deserialize)]
struct SearchResponse {
    results: Option<Vec<SearchResult>>,
}

#[derive(Deserialize)]
struct SearchResult {
    record: Option<Candidate>,
}

#[derive(Deserialize)]
struct AuthorResponse {
    comments: Option<String>,
    image: Option<ImageModel>,
}

#[derive(Deserialize)]
struct ImageModel {
    url: Option<ImageUrl>,
}

#[derive(Deserialize)]
struct ImageUrl {
    original: Option<String>,
}

impl From<SearchResponse> for Vec<Candidate> {
    fn from(response: SearchResponse) -> Self {
        let results = response.results.unwrap_or_default();
        results.into_iter().filter_map(|result| result.record).collect()
    }
}

impl From<AuthorResponse> for Author {
    fn from(response: AuthorResponse) -> Self {
        Self {
            description: response.comments.unwrap_or_default(),
            image_url: response
                .image
                .and_then(|image| image.url)
                .and_then(|url| url.original)
                .unwrap_or_default(),
        }
    }
}

fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .user_agent("Manax/1.0")
            .timeout(TIMEOUT)
            .build()
            .expect("could not set up the MangaUpdates client")
    })
}

/// How long to wait before a request, the last one having been sent `since` ago.
fn delay(since: Option<Duration>) -> Duration {
    since.map_or(Duration::ZERO, |since| MIN_INTERVAL.saturating_sub(since))
}

/// Waits for the turn of a request to the API.
async fn throttle() {
    static LAST: Mutex<Option<Instant>> = Mutex::const_new(None);
    let mut last = LAST.lock().await;
    tokio::time::sleep(delay(last.map(|last| last.elapsed()))).await;
    web::turn().await;
    *last = Some(Instant::now());
}

async fn send<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, reqwest::Error> {
    throttle().await;
    request.send().await?.error_for_status()?.json().await
}

pub async fn search_authors(name: &str) -> Result<Vec<Candidate>, reqwest::Error> {
    let request = client()
        .post(format!("{BASE_URL}/authors/search"))
        .json(&json!({ "search": name, "perpage": 10 }));
    send::<SearchResponse>(request).await.map(Into::into)
}

pub async fn author(id: i64) -> Result<Author, reqwest::Error> {
    let request = client().get(format!("{BASE_URL}/authors/{id}"));
    send::<AuthorResponse>(request).await.map(Into::into)
}

pub async fn image(url: &str) -> Result<Vec<u8>, reqwest::Error> {
    web::turn().await;
    let response = client().get(url).send().await?.error_for_status()?;
    Ok(response.bytes().await?.to_vec())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Author, AuthorResponse, Candidate, SearchResponse, delay};

    #[test]
    fn answers_are_read_with_what_they_lack_left_empty() {
        let json = r#"{"results": [{"record": {"id": 1, "name": "ONE", "url": "x"}}, {"hit_name": "y"}]}"#;
        let found: Vec<Candidate> = serde_json::from_str::<SearchResponse>(json).unwrap().into();
        let one = Candidate {
            id: 1,
            name: "ONE".into(),
        };
        assert_eq!(found, [one]);

        let author = |json: &str| Author::from(serde_json::from_str::<AuthorResponse>(json).unwrap());
        let full = author(r#"{"comments": "Mangaka.", "image": {"url": {"original": "https://a/b.jpg"}}}"#);
        assert_eq!(full.description, "Mangaka.");
        assert_eq!(full.image_url, "https://a/b.jpg");
        let empty = author(r#"{"comments": null, "image": {"url": {"original": null}}}"#);
        assert_eq!(empty, Author::default());
    }

    #[test]
    fn requests_are_three_seconds_apart() {
        assert_eq!(delay(None), Duration::ZERO);
        assert_eq!(delay(Some(Duration::from_secs(1))), Duration::from_secs(2));
        assert_eq!(delay(Some(Duration::from_secs(4))), Duration::ZERO);
    }
}
