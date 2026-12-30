//! A stand-in for an HTTP server on the loopback: each request is recorded and answered by a function.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use manax_library::ErrorCode;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    /// With its query.
    pub path: String,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let header = self.headers.iter().find(|(header, _)| header == name);
        header.map(|(_, value)| value.as_str())
    }

    /// A text field of a multipart form.
    pub fn field(&self, name: &str) -> String {
        let body = String::from_utf8_lossy(&self.body);
        let (_, rest) = body.split_once(&format!("name=\"{name}\"\r\n\r\n")).unwrap();
        rest.split_once("\r\n").unwrap().0.to_owned()
    }

    pub fn has_field(&self, name: &str) -> bool {
        String::from_utf8_lossy(&self.body).contains(&format!("name=\"{name}\"\r\n"))
    }
}

pub type Reply = (u16, Vec<u8>);

pub fn ok(value: Value) -> Reply {
    (200, value.to_string().into_bytes())
}

pub fn done() -> Reply {
    (200, Vec::new())
}

pub fn refused(code: ErrorCode) -> Reply {
    (400, code.code().to_string().into_bytes())
}

#[derive(Clone)]
pub struct Stub {
    pub address: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Stub {
    pub fn start(answer: impl FnMut(&Request) -> Reply + Send + 'static) -> Self {
        Self::start_with_header("", answer)
    }

    /// `header` goes along with each reply: a whole line, its end included.
    pub fn start_with_header(header: &'static str, mut answer: impl FnMut(&Request) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let (sender, receiver) = std::sync::mpsc::channel::<(TcpStream, Request)>();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (stream, sender) = (stream.unwrap(), sender.clone());
                std::thread::spawn(move || {
                    if let Some(request) = read_request(&stream) {
                        let _ = sender.send((stream, request));
                    }
                });
            }
        });
        std::thread::spawn(move || {
            for (mut stream, request) in receiver {
                let (status, body) = answer(&request);
                log.lock().unwrap().push(request);
                let head = format!(
                    "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nConnection: close\r\n{header}\r\n",
                    body.len()
                );
                // The client may have given up.
                let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&body));
            }
        });
        Self { address, requests }
    }

    pub fn requests(&self, method: &str, path: &str) -> Vec<Request> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.method == method && request.path == path)
            .cloned()
            .collect()
    }

    /// How many requests were answered.
    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// What was sent to change something: neither reads, lookups nor the sign-in.
    pub fn writes(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.method != "GET")
            .filter(|request| !request.path.ends_with("/lookup") && request.path != "/api/auth/login")
            .map(|request| format!("{} {}", request.method, request.path))
            .collect()
    }
}

pub fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let (method, path) = (words.next()?.to_owned(), words.next()?.to_owned());
    let mut length = 0;
    let mut headers = Vec::new();
    loop {
        line.clear();
        reader.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let (name, value) = (name.to_ascii_lowercase(), value.trim().to_owned());
            if name == "content-length" {
                length = value.parse().ok()?;
            }
            headers.push((name, value));
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}
