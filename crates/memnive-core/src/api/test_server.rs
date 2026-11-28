//! A scripted HTTP/1.1 server on 127.0.0.1 for the tests of the HTTP
//! implementations: one canned response per connection, in order.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// One response to send.
#[derive(Clone, Debug)]
pub(crate) struct Canned {
    /// The status code.
    pub status: u16,
    /// Extra headers, sent after `Content-Type`.
    pub headers: Vec<(&'static str, String)>,
    /// The body.
    pub body: Vec<u8>,
    /// How long to wait after reading the request before answering.
    pub delay: Duration,
    /// Whether to send the body with chunked transfer coding instead of a
    /// `Content-Length`.
    pub chunked: bool,
}

impl Canned {
    /// A JSON response with the given status and body.
    pub(crate) fn json(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: vec![("content-type", "application/json".to_owned())],
            body: body.as_bytes().to_vec(),
            delay: Duration::ZERO,
            chunked: false,
        }
    }
}

/// One request the server read.
#[derive(Clone, Debug)]
pub(crate) struct Captured {
    /// The method, such as `POST`.
    pub method: String,
    /// The path and query of the request line.
    pub path: String,
    /// The headers, with lowercase names, in the order they came.
    pub headers: Vec<(String, String)>,
    /// The body as UTF-8.
    pub body: String,
}

impl Captured {
    /// The value of the first header with this lowercase name.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The running server. Dropping it stops accepting connections.
pub(crate) struct TestServer {
    url: String,
    requests: Arc<Mutex<Vec<Captured>>>,
    stop: Arc<AtomicBool>,
}

impl TestServer {
    /// Starts a server that answers the next connections with `responses`
    /// in order and then stops.
    pub(crate) fn start(responses: Vec<Canned>) -> Self {
        Self::with_responses(|_| responses)
    }

    /// Builds responses containing URLs on this server after its port is assigned.
    pub(crate) fn with_responses(build: impl FnOnce(&str) -> Vec<Canned>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let responses = build(&url);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (captured, stopped) = (Arc::clone(&requests), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut responses = responses.into_iter();
            let Some(mut next) = responses.next() else {
                return;
            };
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        serve(stream, &next, &captured);
                        match responses.next() {
                            Some(response) => next = response,
                            None => return,
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            url,
            requests,
            stop,
        }
    }

    /// The base URL, such as `http://127.0.0.1:49152`, without a trailing slash.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// The requests read so far.
    pub(crate) fn requests(&self) -> Vec<Captured> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Reads one request, records it before answering, and answers it.
/// Returns `None` when the request was cut off.
fn serve(stream: TcpStream, response: &Canned, captured: &Mutex<Vec<Captured>>) -> Option<()> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let request = Captured {
        method,
        path,
        headers,
        body: String::from_utf8(body).ok()?,
    };
    // Recorded first, so a client that returns has its request listed.
    captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(request);
    std::thread::sleep(response.delay);
    // A client that gave up closes the socket; the write then fails quietly.
    let _ = answer(reader.get_mut(), response);
    Some(())
}

fn answer(stream: &mut TcpStream, response: &Canned) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} Scripted\r\nconnection: close\r\n",
        response.status
    );
    for (name, value) in &response.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if response.chunked {
        head.push_str("transfer-encoding: chunked\r\n\r\n");
        stream.write_all(head.as_bytes())?;
        for chunk in response.body.chunks(512) {
            stream.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())?;
            stream.write_all(chunk)?;
            stream.write_all(b"\r\n")?;
        }
        stream.write_all(b"0\r\n\r\n")?;
    } else {
        if !matches!(response.status, 204 | 304) {
            let _ = write!(head, "content-length: {}\r\n", response.body.len());
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        stream.write_all(&response.body)?;
    }
    stream.flush()
}
