//! A real manax-server on the loopback, for the tests of what the client prepares and sends end to end. Each test has a
//! server process of its own, with its data in a temporary folder.
//!
//! The program is the one `MANAX_SERVER_BIN` names. These tests are ignored, as most machines have none:
//! `MANAX_SERVER_BIN=../manax-server/target/debug/manax-server cargo test -- --ignored real_server`. The tests of a
//! module's private parts are in its own `real_server_tests`.

mod limits;
mod session;
mod upload;

use std::collections::HashSet;
use std::fs::{self, File};
use std::future::Future;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::{DynamicImage, RgbImage};
use manax_library::api::ManaxApi;
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::save_point::SavePointCreateDto;
use manax_library::dto::serie::SerieCreateDto;
use manax_library::dto::setting::ImageFormat;
use manax_library::dto::user::{UserCreateDto, UserRole};
use zip::write::SimpleFileOptions;

use crate::pictures;
use crate::storage::TestFolder;

/// Of every user of the tests.
const PASSWORD: &str = "Correct-horse-1";
/// How long anything waited for may take, on a loaded machine too.
const PATIENCE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);

pub struct RealServer {
    port: u16,
    process: Option<Child>,
    folder: TestFolder,
}

/// Runs a scenario to its end.
pub fn run<F: Future>(scenario: F) -> F::Output {
    tokio::runtime::Runtime::new().unwrap().block_on(scenario)
}

/// Fails the test when `work` takes too long.
pub async fn in_time<T>(what: &str, work: impl Future<Output = T>) -> T {
    match tokio::time::timeout(PATIENCE, work).await {
        Ok(output) => output,
        Err(_) => panic!("waited too long for {what}"),
    }
}

/// A server with a save point and these features on, and its owner signed in.
pub async fn start(features: &[FeatureType]) -> (RealServer, Arc<ManaxApi>) {
    let folder = TestFolder::new();
    for name in ["data", "series"] {
        fs::create_dir(folder.path().join(name)).unwrap();
    }
    let mut server = RealServer {
        port: 0,
        process: None,
        folder,
    };
    let mut attempts = 0;
    loop {
        server.port = free_port();
        if server.launch().await {
            break;
        }
        // The port may have been taken meanwhile.
        attempts += 1;
        assert!(attempts < 5, "the server does not start");
    }

    let owner = server.visitor();
    owner.claim("owner", PASSWORD).await.unwrap();
    let path = server.folder.path().join("series").to_str().unwrap().to_owned();
    owner.create_save_point(&SavePointCreateDto { path }).await.unwrap();
    let features: Vec<Feature> = features.iter().map(|&key| Feature { key, value: true }).collect();
    owner.set_features(&features).await.unwrap();
    (server, Arc::new(owner))
}

/// One no other test was given.
fn free_port() -> u16 {
    static GIVEN: Mutex<Option<HashSet<u16>>> = Mutex::new(None);
    let mut given = GIVEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let given = given.get_or_insert_default();
    loop {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        if given.insert(port) {
            return port;
        }
    }
}

impl RealServer {
    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// For the files of the test itself.
    pub fn folder(&self) -> &std::path::Path {
        self.folder.path()
    }

    /// Not signed in.
    pub fn visitor(&self) -> ManaxApi {
        ManaxApi::new(&self.address()).unwrap()
    }

    /// A new session of the user.
    pub async fn sign_in(&self, username: &str) -> Arc<ManaxApi> {
        let api = self.visitor();
        api.login(username, PASSWORD).await.unwrap();
        Arc::new(api)
    }

    pub fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            // Fails when it ended by itself.
            let _ = process.kill();
            process.wait().unwrap();
        }
    }

    /// Stops the server at once, as a crash would, and starts it again at the same address with the same data.
    pub async fn restart(&mut self) {
        self.stop();
        let restarted = async {
            // Another connection may hold the port for a moment.
            while !self.launch().await {
                tokio::time::sleep(POLL).await;
            }
        };
        in_time("the restart", restarted).await;
    }

    /// Starts the process and waits until it answers; false when it ended instead.
    async fn launch(&mut self) -> bool {
        self.process = Some(self.spawn());
        let visitor = self.visitor();
        let ready = async {
            loop {
                if self.process.as_mut().unwrap().try_wait().unwrap().is_some() {
                    self.process = None;
                    return false;
                }
                if matches!(visitor.can_claim().await, Ok(Some(_))) {
                    return true;
                }
                tokio::time::sleep(POLL).await;
            }
        };
        in_time("the server to answer", ready).await
    }

    fn spawn(&self) -> Child {
        let program = std::env::var_os("MANAX_SERVER_BIN").expect("MANAX_SERVER_BIN is the path of a manax-server");
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.folder.path().join("server.log"))
            .unwrap();
        Command::new(program)
            .env("MANAX_DATA_DIR", self.folder.path().join("data"))
            .env("MANAX_LISTEN", format!("127.0.0.1:{}", self.port))
            .env_remove("MANAX_KNOWN_PROXIES")
            .env_remove("MANAX_KNOWN_NETWORKS")
            .env_remove("MANAX_ENVIRONMENT")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("MANAX_SERVER_BIN cannot be run")
    }
}

impl Drop for RealServer {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
        if std::thread::panicking() {
            let log = fs::read(self.folder.path().join("server.log")).unwrap_or_default();
            let log = String::from_utf8_lossy(&log);
            let lines: Vec<&str> = log.lines().collect();
            eprintln!(
                "the end of the server's log:\n{}",
                lines[lines.len().saturating_sub(40)..].join("\n")
            );
        }
    }
}

/// A user who may upload, signed in, and their id.
pub async fn uploader(server: &RealServer, owner: &ManaxApi) -> (i64, Arc<ManaxApi>) {
    let user = UserCreateDto {
        role: UserRole::Admin,
        username: "uploader".to_owned(),
        password: PASSWORD.to_owned(),
        // The one the server picks while the ratings are off.
        age_rating_id: 0,
    };
    let id = owner.create_user(&user).await.unwrap();
    (id, server.sign_in("uploader").await)
}

pub async fn serie(api: &ManaxApi, title: &str) -> i64 {
    let title = title.to_owned();
    api.create_serie(&SerieCreateDto { title }).await.unwrap()
}

/// The chapters of the serie, in order.
pub async fn chapters(api: &ManaxApi, serie_id: i64) -> Vec<ChapterDto> {
    let ids = api.serie_chapter_ids(serie_id).await.unwrap();
    let mut chapters = api.chapters(&ids).await.unwrap();
    chapters.sort_by_key(|chapter| ids.iter().position(|id| *id == chapter.id));
    chapters
}

/// An image of one shade of gray, which tells it from the others once converted.
pub fn picture(format: ImageFormat, (width, height): (u32, u32), shade: u8) -> Vec<u8> {
    let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, [shade; 3].into()));
    pictures::encode(&image, format, 90).unwrap()
}

/// A small picture of this many bytes: neither the client nor the server looks at what follows its end.
pub fn padded(format: ImageFormat, bytes: usize) -> Vec<u8> {
    let mut picture = picture(format, (40, 60), 80);
    picture.resize(bytes, 0);
    picture
}

pub fn zip_of(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    use std::io::Write;

    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in files {
        writer.start_file(*name, stored).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// The cbz of a chapter that fits the default settings, one page for each shade.
pub fn chapter_of(shades: &[u8]) -> Vec<u8> {
    let names: Vec<String> = (0..shades.len()).map(|index| format!("{index}.webp")).collect();
    let pages: Vec<(&str, Vec<u8>)> = names
        .iter()
        .zip(shades)
        .map(|(name, &shade)| (name.as_str(), picture(ImageFormat::Webp, (40, 60), shade)))
        .collect();
    zip_of(&pages)
}

/// An image as the server gives it.
#[derive(Debug)]
pub struct Shown {
    pub format: image::ImageFormat,
    pub size: (u32, u32),
    /// The red of its first and last pixels.
    pub shades: (u8, u8),
}

pub fn shown(bytes: &[u8]) -> Shown {
    let format = image::guess_format(bytes).unwrap();
    let image = pictures::decode_bytes(bytes).unwrap().to_rgb8();
    let (width, height) = image.dimensions();
    let red = |x, y| image.get_pixel(x, y).0[0];
    Shown {
        format,
        size: (width, height),
        shades: (red(0, 0), red(width - 1, height - 1)),
    }
}

/// The pages of the chapter as a reader gets them, one by one.
pub async fn pages(api: &ManaxApi, chapter: &ChapterDto) -> Vec<Shown> {
    let sizes = api.chapter_page_sizes(chapter.id).await.unwrap();
    assert_eq!(sizes.len(), chapter.number_of_pages as usize);
    let mut pages = Vec::new();
    for (number, size) in (0..).zip(sizes) {
        let page = shown(&api.chapter_page(chapter.id, number).await.unwrap());
        assert_eq!(page.size, (size.width, size.height), "page {number}");
        pages.push(page);
    }
    pages
}

/// Whether these are the pages of these shades, in order; compression moves a shade a little.
pub fn assert_shades(pages: &[Shown], shades: &[u8]) {
    let near = |page: &Shown, shade: u8| page.shades.0.abs_diff(shade) < 8 && page.shades.1.abs_diff(shade) < 8;
    assert!(
        pages.len() == shades.len() && pages.iter().zip(shades).all(|(page, &shade)| near(page, shade)),
        "{shades:?} expected: {pages:?}"
    );
}
