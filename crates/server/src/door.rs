//! The head of a request that wants a WebSocket, and the site that waits until the user allows it.
use crate::config::random;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
};

const MOST_HEAD: usize = 16 << 10;

/// The head of a request.
pub struct Request {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
}
impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    /// Whether the browser means this server, and not a name that somebody pointed to this computer.
    pub fn is_here(&self, port: u16) -> bool {
        self.header("host").is_some_and(|h| h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}"))
    }
}
pub async fn read(s: &mut TcpStream) -> Option<Request> {
    let mut b = Vec::new();
    let end = loop {
        if let Some(i) = b.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if b.len() > MOST_HEAD || s.read_buf(&mut b).await.ok()? == 0 {
            return None;
        }
    };
    let head = std::str::from_utf8(&b[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect();
    Some(Request { method, path, headers })
}
/// Ends a request that does not become a WebSocket.
pub async fn refuse(s: &mut TcpStream, status: &str) {
    let _ = s.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await;
    let _ = s.shutdown().await;
}

/// A site that waits for the user.
pub struct Waiting {
    pub origin: String,
    pub code: String,
    pub done: oneshot::Sender<bool>,
}
impl Waiting {
    pub fn new(origin: String, done: oneshot::Sender<bool>) -> Self {
        let n = u32::from_str_radix(&random(4), 16).unwrap_or(0) % 10_000;
        Self { origin, code: format!("{n:04}"), done }
    }
}
