//! A Manax server held in memory, on the loopback: its accounts, series and tags are given by a journey, it keeps the
//! reads, tags and features the window sends, and pushes them back on the push channel. It checks no permission. What
//! it does not know is answered by a `404` and listed in [`FakeServer::unknown`].

use std::collections::HashMap;
use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use manax_library::ErrorCode;
use manax_library::dto::backup::BackupStatusDto;
use manax_library::dto::chapter::{ChapterDto, PageSizeDto};
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::limits::{PasswordRulesDto, ServerLimitsDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ContinueReadingDto, ReadCreateDto, ReadDto, SerieProgressDto, is_finished};
use manax_library::dto::save_point::{DirectoryDto, DirectoryListingDto};
use manax_library::dto::serie::{SerieDto, Status};
use manax_library::dto::setting::SettingsDataDto;
use manax_library::dto::stats::{ServerStatsDto, UserStatsDto};
use manax_library::dto::tag::{TagCreateDto, TagDto};
use manax_library::dto::user::{UserDto, UserLoginDto, UserLoginResultDto, UserRole};
use manax_library::notification::{self, Notification};
use serde::Serialize;
use serde_json::{Value, json};

use crate::test_server::{Reply, Request, done, ok, read_request, refused};

/// The folder of the server the onboarding can make a save point of.
pub const FOLDER: &str = "manga";

/// Lists that stay empty here.
const EMPTY: &[&str] = &[
    "age-ratings",
    "issues/chapters/automatic",
    "issues/chapters/reported",
    "issues/chapters/reported/types",
    "issues/series/automatic",
    "issues/series/reported",
    "issues/series/reported/types",
    "libraries",
    "me/categories",
    "me/history",
    "me/ranks",
    "person-roles",
    "persons",
    "ranks",
    "save-points/deletions",
    "serie-links",
    "source-plugins",
];

pub struct Account {
    pub name: &'static str,
    pub password: &'static str,
    pub role: UserRole,
    pub permissions: Vec<Permission>,
    /// The only series the account is shown; none for all of them.
    pub series: Option<Vec<i64>>,
}

/// What the server holds. An account's id is its place in the list, from 1.
#[derive(Default)]
pub struct World {
    pub accounts: Vec<Account>,
    /// The features on; the others are off.
    pub features: Vec<FeatureType>,
    pub series: Vec<SerieDto>,
    pub chapters: Vec<ChapterDto>,
    pub tags: Vec<TagDto>,
    /// The paths of the save points, whose ids are their places from 1.
    pub save_points: Vec<String>,
    /// Answered instead of anything else, by method and path (`"GET /api/tags"`).
    pub answers: HashMap<&'static str, Reply>,
    /// The path whose requests get their answer only once this is changed.
    pub stalled: Option<&'static str>,
    // Filled by the requests.
    pub reads: Vec<ReadDto>,
    pub sessions: Vec<Session>,
    /// The sessions opened so far, for each to have tokens of its own.
    pub issued: usize,
}

pub struct Session {
    access: String,
    refresh: String,
    user: i64,
}

/// An event, to one user or to all.
type Event = (Option<i64>, Notification);

#[derive(Default)]
struct Shared {
    world: Mutex<World>,
    /// The push channels, with whose they are; none while offline.
    channels: Mutex<Channels>,
    requests: Mutex<Vec<Request>>,
    unknown: Mutex<Vec<String>>,
}

#[derive(Default)]
struct Channels {
    offline: bool,
    open: Vec<(i64, TcpStream)>,
}

#[derive(Clone)]
pub struct FakeServer {
    pub address: String,
    shared: Arc<Shared>,
}

impl FakeServer {
    pub fn start(world: World) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::new(Shared {
            world: Mutex::new(world),
            ..Shared::default()
        });
        let server = Self { address, shared };
        let serving = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (stream, server) = (stream.unwrap(), serving.clone());
                std::thread::spawn(move || server.serve(stream));
            }
        });
        server
    }

    /// Every connection is dropped, and each new one without an answer, until back online.
    pub fn set_offline(&self, offline: bool) {
        self.shared.channels.lock().unwrap().offline = offline;
        if offline {
            self.drop_channels();
        }
    }

    /// Drops the push channels, which the clients open again.
    pub fn drop_channels(&self) {
        for (_, channel) in self.shared.channels.lock().unwrap().open.drain(..) {
            let _ = channel.shutdown(Shutdown::Both);
        }
    }

    pub fn channel_count(&self) -> usize {
        self.shared.channels.lock().unwrap().open.len()
    }

    pub fn change(&self, change: impl FnOnce(&mut World)) {
        change(&mut self.shared.world.lock().unwrap());
    }

    /// The bodies of the requests received so far.
    pub fn received(&self, method: &str, path: &str) -> Vec<Value> {
        let requests = self.shared.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.method == method && request.path == path)
            .map(|request| serde_json::from_slice(&request.body).unwrap_or_default())
            .collect()
    }

    /// The requests this server has no answer to, for the tests to notice what they do not cover.
    pub fn unknown(&self) -> Vec<String> {
        self.shared.unknown.lock().unwrap().clone()
    }

    pub fn push(&self, (user, notification): Event) {
        let frame = text_frame(&serde_json::to_string(&notification).unwrap());
        let mut channels = self.shared.channels.lock().unwrap();
        channels.open.retain_mut(|(owner, channel)| {
            user.is_some_and(|user| user != *owner) || channel.write_all(&frame).is_ok()
        });
    }

    fn is_offline(&self) -> bool {
        self.shared.channels.lock().unwrap().offline
    }

    fn serve(&self, mut stream: TcpStream) {
        if self.is_offline() {
            return;
        }
        let Some(request) = read_request(&stream) else { return };
        if self.is_offline() {
            return;
        }
        self.shared.requests.lock().unwrap().push(request.clone());
        if request.path == notification::PATH {
            return self.open_channel(stream, &request);
        }
        while self.shared.world.lock().unwrap().stalled == Some(request.path.as_str()) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut events = Vec::new();
        let answer = self.shared.world.lock().unwrap().answer(&request, &mut events);
        let reply = answer.unwrap_or_else(|| {
            let unknown = format!("{} {}", request.method, request.path);
            eprintln!("the fake server does not know {unknown}");
            self.shared.unknown.lock().unwrap().push(unknown);
            (404, Vec::new())
        });
        send(&mut stream, &reply);
        for event in events {
            self.push(event);
        }
    }

    /// Answers the handshake of a WebSocket, then only writes to it.
    fn open_channel(&self, mut stream: TcpStream, request: &Request) {
        let user = self.shared.world.lock().unwrap().user_of(request);
        let (Some(user), Some(key)) = (user, request.header("sec-websocket-key")) else {
            return send(&mut stream, &refused_session());
        };
        let head = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(key)
        );
        let hello = text_frame(&serde_json::to_string(&Notification::Connected).unwrap());
        let mut channels = self.shared.channels.lock().unwrap();
        if !channels.offline && stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&hello).is_ok() {
            channels.open.push((user, stream));
        }
    }
}

fn send(stream: &mut TcpStream, (status, body): &Reply) {
    let head = format!(
        "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    // The client may have given up.
    let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body));
}

fn refused_session() -> Reply {
    (401, ErrorCode::InvalidToken.code().to_string().into_bytes())
}

fn sent(value: impl Serialize) -> Reply {
    ok(serde_json::to_value(value).unwrap())
}

impl World {
    /// `None` for a request it does not know.
    fn answer(&mut self, request: &Request, events: &mut Vec<Event>) -> Option<Reply> {
        let path = request.path.split('?').next().unwrap_or_default();
        if let Some(reply) = self.answers.get(format!("{} {path}", request.method).as_str()) {
            return Some(reply.clone());
        }
        let path = path.strip_prefix("/api/")?;
        let parts: Vec<&str> = path.split('/').collect();
        if let Some(reply) = self.answer_anyone(request, path) {
            return Some(reply);
        }
        let Some(user) = self.user_of(request) else {
            return Some(refused_session());
        };
        Some(match (request.method.as_str(), parts.as_slice()) {
            ("POST", ["auth", "logout"]) => {
                self.sessions
                    .retain(|session| Some(&*session.access) != bearer(request));
                done()
            }
            ("POST", ["auth", "logout-everywhere"]) => {
                self.sessions.retain(|session| session.user != user);
                done()
            }
            ("GET", ["me", "permissions"]) => sent(&self.account(user).permissions),
            ("GET", ["features"]) => sent(
                FeatureType::ALL
                    .iter()
                    .map(|&key| self.feature(key))
                    .collect::<Vec<_>>(),
            ),
            ("PUT", ["features"]) => {
                let features: Vec<Feature> = serde_json::from_slice(&request.body).unwrap();
                self.features = features.iter().filter(|it| it.value).map(|it| it.key).collect();
                events.extend(features.into_iter().map(|it| (None, Notification::FeatureModified(it))));
                done()
            }

            ("GET", ["series"]) => sent(self.series_of(user).map(|serie| serie.id).collect::<Vec<_>>()),
            ("POST", ["series", "lookup"]) => {
                let ids = ids(request);
                sent(
                    self.series_of(user)
                        .filter(|it| ids.contains(&it.id))
                        .collect::<Vec<_>>(),
                )
            }
            ("GET", ["series", "latest-chapters"]) => ok(json!([])),
            ("GET", ["series", serie, "chapters"]) => {
                let chapters = self.chapters_of(id(serie));
                sent(chapters.map(|chapter| chapter.id).collect::<Vec<_>>())
            }
            ("GET", ["series", serie, "reads"]) => {
                let chapters: Vec<i64> = self.chapters_of(id(serie)).map(|chapter| chapter.id).collect();
                let reads = self.reads_of(user).filter(|read| chapters.contains(&read.chapter_id));
                sent(reads.collect::<Vec<_>>())
            }
            ("GET", ["series", _, "volumes"]) => ok(json!([])),
            ("GET", ["series", _, "poster"]) => refused(ErrorCode::SerieHasNoPoster),
            ("GET", ["series", _, "banner"]) => refused(ErrorCode::SerieHasNoBanner),
            ("POST", ["chapters", "lookup"]) => {
                let ids = ids(request);
                sent(
                    self.chapters
                        .iter()
                        .filter(|it| ids.contains(&it.id))
                        .collect::<Vec<_>>(),
                )
            }
            ("GET", ["chapters", chapter, "page-sizes"]) => {
                let (width, height) = PAGE;
                let pages = self.chapter(id(chapter))?.number_of_pages as usize;
                sent(vec![PageSizeDto { width, height }; pages])
            }
            ("GET", ["chapters", chapter, "pages", page]) => {
                self.chapter(id(chapter))?;
                (200, page_image(page.parse().unwrap()))
            }

            ("POST", ["me", "reads"]) => {
                let read: ReadCreateDto = serde_json::from_slice(&request.body).unwrap();
                let read = ReadDto {
                    chapter_id: read.chapter_id,
                    page: read.page,
                    date: read.date.unwrap_or_else(Utc::now),
                    user_id: user,
                };
                self.reads
                    .retain(|it| (it.user_id, it.chapter_id) != (user, read.chapter_id));
                self.reads.push(read.clone());
                events.push((Some(user), Notification::ReadCreated(read)));
                done()
            }
            ("GET", ["me", "progress"]) => sent(self.progress(user)),
            ("GET", ["me", "continue-reading"]) => sent(self.started(user)),
            ("GET", ["me", "stats"]) => sent(self.user_stats(user)),
            ("GET", ["stats"]) => sent(self.server_stats()),

            ("GET", ["tags"]) => sent(self.tags.iter().map(|tag| tag.id).collect::<Vec<_>>()),
            ("GET", ["tags", tag]) => sent(self.tags.iter().find(|it| it.id == id(tag))?),
            ("POST", ["tags"]) => {
                let tag: TagCreateDto = serde_json::from_slice(&request.body).unwrap();
                if self.tags.iter().any(|it| it.name == tag.name) {
                    return Some(refused(ErrorCode::TagAlreadyExists));
                }
                let id = self.tags.iter().map(|it| it.id).max().unwrap_or(0) + 1;
                self.tags.push(TagDto {
                    id,
                    name: tag.name,
                    color_argb: tag.color_argb,
                    age_rating_id: None,
                    serie_ids: Vec::new(),
                });
                events.push((None, Notification::TagCreated(self.tags.last()?.clone())));
                ok(json!(id))
            }
            ("DELETE", ["tags", tag]) => {
                self.tags.retain(|it| it.id != id(tag));
                events.push((None, Notification::TagDeleted(id(tag))));
                done()
            }

            ("GET", ["users"]) => sent((1..=self.accounts.len()).collect::<Vec<_>>()),
            ("GET", ["users", user]) => sent(self.user(id(user))),
            ("GET", ["settings"]) => sent(SettingsDataDto::default()),
            ("GET", ["limits"]) => sent(ServerLimitsDto::default()),
            ("GET", ["save-points"]) => sent((1..=self.save_points.len()).collect::<Vec<_>>()),
            ("POST", ["save-points"]) => {
                let path = request.json()["path"].as_str().unwrap_or_default().to_owned();
                if path != format!("/{FOLDER}") {
                    return Some(refused(ErrorCode::SavePointPathDoesNotExist));
                }
                self.save_points.push(path);
                ok(json!(self.save_points.len()))
            }
            ("POST", ["filesystem"]) => directories(request.json()["path"].as_str().unwrap_or_default()),
            ("GET", ["backup", "status"]) => sent(BackupStatusDto {
                reachable: true,
                unreachable_since: None,
                last_complete_copy: None,
                pending_changes: 0,
                last_error: None,
            }),
            ("GET", _) if EMPTY.contains(&path) => ok(json!([])),
            _ => return None,
        })
    }

    /// What needs no session.
    fn answer_anyone(&mut self, request: &Request, path: &str) -> Option<Reply> {
        Some(match (request.method.as_str(), path) {
            ("GET", "auth/claim") => ok(json!(self.accounts.is_empty())),
            ("GET", "auth/password-rules") => sent(PasswordRulesDto { min_length: 14 }),
            ("POST", "auth/claim") if self.accounts.is_empty() => {
                let login: UserLoginDto = serde_json::from_slice(&request.body).unwrap();
                self.accounts.push(Account {
                    // One account a journey at most.
                    name: login.username.leak(),
                    password: login.password.leak(),
                    role: UserRole::Owner,
                    permissions: Permission::ALL.to_vec(),
                    series: None,
                });
                self.open_session(1)
            }
            ("POST", "auth/login") => {
                let login: UserLoginDto = serde_json::from_slice(&request.body).unwrap();
                let place = self
                    .accounts
                    .iter()
                    .position(|account| account.name == login.username && account.password == login.password);
                match place {
                    Some(place) => self.open_session(place as i64 + 1),
                    None => (401, ErrorCode::BadCredentials.code().to_string().into_bytes()),
                }
            }
            ("POST", "auth/resume" | "auth/refresh") => {
                let token = request.json()["refreshToken"].as_str().unwrap_or_default().to_owned();
                // The earlier session stays: the window closed by a journey goes on in the same process.
                let session = self.sessions.iter().find(|session| session.refresh == token);
                match session.map(|session| session.user) {
                    Some(user) => self.open_session(user),
                    None => refused_session(),
                }
            }
            _ => return None,
        })
    }

    fn open_session(&mut self, user: i64) -> Reply {
        self.issued += 1;
        let (access, refresh) = (format!("access-{}", self.issued), format!("refresh-{}", self.issued));
        self.sessions.push(Session {
            access: access.clone(),
            refresh: refresh.clone(),
            user,
        });
        sent(UserLoginResultDto {
            access_token: access,
            refresh_token: refresh,
            user: self.user(user),
        })
    }

    fn user_of(&self, request: &Request) -> Option<i64> {
        let access = bearer(request)?;
        let session = self.sessions.iter().find(|session| session.access == access)?;
        Some(session.user)
    }

    fn account(&self, user: i64) -> &Account {
        &self.accounts[user as usize - 1]
    }

    fn user(&self, user: i64) -> UserDto {
        let account = self.account(user);
        UserDto {
            id: user,
            username: account.name.to_owned(),
            role: account.role,
            age_rating_id: 1,
            creation: day(),
            last_login: None,
        }
    }

    fn feature(&self, key: FeatureType) -> Feature {
        Feature {
            key,
            value: self.features.contains(&key),
        }
    }

    fn series_of(&self, user: i64) -> impl Iterator<Item = &SerieDto> {
        let shown = self.account(user).series.as_ref();
        self.series
            .iter()
            .filter(move |serie| shown.is_none_or(|shown| shown.contains(&serie.id)))
    }

    fn chapters_of(&self, serie: i64) -> impl Iterator<Item = &ChapterDto> {
        self.chapters.iter().filter(move |chapter| chapter.serie_id == serie)
    }

    fn chapter(&self, id: i64) -> Option<&ChapterDto> {
        self.chapters.iter().find(|chapter| chapter.id == id)
    }

    fn reads_of(&self, user: i64) -> impl Iterator<Item = &ReadDto> {
        self.reads.iter().filter(move |read| read.user_id == user)
    }

    fn is_finished(&self, read: &ReadDto) -> bool {
        self.chapter(read.chapter_id)
            .is_some_and(|chapter| is_finished(read.page, chapter.number_of_pages))
    }

    fn progress(&self, user: i64) -> Vec<SerieProgressDto> {
        let progress = self.series_of(user).map(|serie| {
            let chapters: Vec<i64> = self.chapters_of(serie.id).map(|chapter| chapter.id).collect();
            let reads = self.reads_of(user).filter(|read| chapters.contains(&read.chapter_id));
            SerieProgressDto {
                serie_id: serie.id,
                chapters: chapters.len() as u32,
                finished: reads.filter(|read| self.is_finished(read)).count() as u32,
            }
        });
        progress.collect()
    }

    /// The chapters to continue: the ones started and not finished.
    fn started(&self, user: i64) -> Vec<ContinueReadingDto> {
        let started = self.reads_of(user).filter(|read| !self.is_finished(read));
        started
            .filter_map(|read| {
                Some(ContinueReadingDto {
                    chapter: self.chapter(read.chapter_id)?.clone(),
                    read: Some(read.clone()),
                })
            })
            .collect()
    }

    fn user_stats(&self, user: i64) -> UserStatsDto {
        UserStatsDto {
            series_total: self.series.len() as i64,
            series_completed: 0,
            series_in_progress: 0,
            chapters_total: self.chapters.len() as i64,
            chapters_read: self.reads_of(user).count() as i64,
            reading_time: "00:00:00".into(),
            ranks: Vec::new(),
            reads: Vec::new(),
        }
    }

    fn server_stats(&self) -> ServerStatsDto {
        ServerStatsDto {
            disk_size: 1 << 30,
            available_disk_size: 1 << 34,
            series: self.series.len() as i32,
            series_in_libraries: Default::default(),
            never_read_serie_ids: Vec::new(),
            chapters: self.chapters.len() as i32,
            users: self.accounts.len() as i32,
            active_users: 1,
        }
    }
}

fn bearer(request: &Request) -> Option<&str> {
    request.header("authorization")?.strip_prefix("Bearer ")
}

fn id(text: &str) -> i64 {
    text.parse().unwrap()
}

fn ids(request: &Request) -> Vec<i64> {
    serde_json::from_slice(&request.body).unwrap()
}

/// The root, empty or `/`, holds [`FOLDER`] alone, which holds nothing.
fn directories(path: &str) -> Reply {
    let folder = format!("/{FOLDER}");
    match path {
        "" | "/" => sent(DirectoryListingDto {
            path: "/".into(),
            parent: None,
            directories: vec![DirectoryDto {
                name: FOLDER.into(),
                path: folder,
            }],
        }),
        path if path == folder => sent(DirectoryListingDto {
            path: folder,
            parent: Some("/".into()),
            directories: Vec::new(),
        }),
        _ => refused(ErrorCode::SavePointPathDoesNotExist),
    }
}

fn day() -> DateTime<Utc> {
    "2026-12-09T10:20:30Z".parse().unwrap()
}

pub fn serie(id: i64, title: &str, status: Status, chapter_count: i32) -> SerieDto {
    SerieDto {
        id,
        persons: Vec::new(),
        tag_ids: Vec::new(),
        library_id: None,
        title: title.into(),
        description: String::new(),
        status,
        creation: day(),
        last_modification: day(),
        age_rating_id: None,
        is_age_rating_manual: false,
        alternative_titles: Vec::new(),
        relations: Vec::new(),
        similar_serie_ids: Vec::new(),
        chapter_count,
    }
}

pub fn chapter(id: i64, serie_id: i64, number: u32, title: &str, number_of_pages: u32) -> ChapterDto {
    ChapterDto {
        id,
        serie_id,
        number: Some(number),
        special: None,
        title: Some(title.into()),
        number_of_pages,
        creation: day(),
        last_modification: day(),
    }
}

pub fn tag(id: i64, name: &str) -> TagDto {
    TagDto {
        id,
        name: name.into(),
        color_argb: 0xFF30_A46C_u32 as i32,
        age_rating_id: None,
        serie_ids: Vec::new(),
    }
}

/// The size of every page: the proportions of a printed one, which the reader turns rather than scrolls.
const PAGE: (u32, u32) = (200, 300);

/// Each page of its own grey.
fn page_image(page: u8) -> Vec<u8> {
    let (width, height) = PAGE;
    let shade = 40 + page.wrapping_mul(30);
    let image = image::RgbImage::from_pixel(width, height, image::Rgb([shade; 3]));
    let mut bytes = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .unwrap();
    bytes
}

/// A whole text message, unmasked as a server sends it (RFC 6455, section 5.2).
fn text_frame(text: &str) -> Vec<u8> {
    let mut frame = vec![0x81];
    match text.len() {
        length @ ..126 => frame.push(length as u8),
        length @ 126..65536 => {
            frame.push(126);
            frame.extend((length as u16).to_be_bytes());
        }
        length => {
            frame.push(127);
            frame.extend((length as u64).to_be_bytes());
        }
    }
    frame.extend(text.as_bytes());
    frame
}

/// The answer to the `Sec-WebSocket-Key` of a handshake (RFC 6455, section 4.2.2).
fn accept_key(key: &str) -> String {
    base64(&sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()))
}

/// Written out for the handshake alone, which no dependency of the client does on the server's side.
fn sha1(message: &[u8]) -> [u8; 20] {
    let mut padded = message.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend((message.len() as u64 * 8).to_be_bytes());

    let mut state: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for block in padded.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in words.iter().enumerate() {
            let (mixed, constant) = match i {
                0..20 => ((b & c) | (!b & d), 0x5A827999),
                20..40 => (b ^ c ^ d, 0x6ED9EBA1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(mixed)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (part, change) in state.iter_mut().zip([a, b, c, d, e]) {
            *part = part.wrapping_add(change);
        }
    }
    let mut digest = [0; 20];
    for (bytes, part) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        bytes.copy_from_slice(&part.to_be_bytes());
    }
    digest
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let group = chunk.iter().fold(0u32, |group, byte| (group << 8) | u32::from(*byte)) << (8 * (3 - chunk.len()));
        for place in 0..4 {
            let digit = DIGITS[(group >> (18 - 6 * place)) as usize & 63];
            text.push(if place <= chunk.len() { digit.into() } else { '=' });
        }
    }
    text
}

/// The example of RFC 6455, section 1.3.
#[test]
fn a_websocket_handshake_is_answered_as_the_rfc_says() {
    assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
}
