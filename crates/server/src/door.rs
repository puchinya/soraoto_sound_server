//! The page where the user allows a site. Only this page goes over HTTP; everything else goes over the WebSocket.
use crate::{App, config::random};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
};

const MOST_HEAD: usize = 16 << 10;
const MOST_FORM: usize = 1024;

/// A request without its content.
pub struct Request {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
    /// What came after the head already.
    rest: Vec<u8>,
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
    Some(Request { method, path, headers, rest: b[end + 4..].to_vec() })
}
pub async fn answer(s: &mut TcpStream, status: &str, body: &str) {
    // Nobody can put the page into another one, and nothing on it comes from elsewhere.
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nx-frame-options: DENY\r\ncontent-security-policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'\r\nreferrer-policy: same-origin\r\ncross-origin-opener-policy: same-origin\r\ncross-origin-resource-policy: same-origin\r\nx-content-type-options: nosniff\r\ncache-control: no-store\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = s.write_all(head.as_bytes()).await;
    let _ = s.write_all(body.as_bytes()).await;
    let _ = s.shutdown().await;
}

/// A site that waits for the user.
pub struct Waiting {
    pub origin: String,
    pub code: String,
    /// Goes with the form, and works once.
    nonce: String,
    pub done: oneshot::Sender<bool>,
}
impl Waiting {
    pub fn new(origin: String, done: oneshot::Sender<bool>) -> Self {
        let n = u32::from_str_radix(&random(4), 16).unwrap_or(0) % 10_000;
        Self { origin, code: format!("{n:04}"), nonce: random(16), done }
    }
}

pub async fn page(app: &App, s: &mut TcpStream, r: Request) {
    let ja = r.header("accept-language").is_none_or(|l| l.starts_with("ja"));
    let say = |a: &'static str, b: &'static str| if ja { a } else { b };
    let show = |title: &str, body: String| {
        format!(
            "<!doctype html><html lang=\"{}\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title><style>:root{{color-scheme:light dark}}body{{font:16px/1.7 system-ui,sans-serif;max-width:32rem;margin:12vh auto;padding:0 1.5rem}}h1{{font-size:1.25rem}}.site{{font-weight:600;overflow-wrap:anywhere}}.code{{font:600 3rem/1.2 ui-monospace,monospace;letter-spacing:.2em;margin:1rem 0}}button{{font:inherit;padding:.5rem 1.25rem;margin-right:.75rem;border-radius:.5rem;border:1px solid GrayText;cursor:pointer}}button.yes{{background:#2563eb;border-color:#2563eb;color:#fff}}</style><h1>{title}</h1>{body}</html>",
            if ja { "ja" } else { "en" }
        )
    };
    let nobody = || show(say("許可を待っているサイトはありません", "No site is waiting"), format!("<p>{}</p>", say("Web Playerの「プラグイン」タブにある「音源サーバー」で「接続」を押すと、ここに表示されます。", "Press Connect under Sound server in the Plugins tab of the Web Player, and the site appears here.")));
    match r.method.as_str() {
        "GET" => {
            let body = {
                let mut w = app.waiting.lock().unwrap();
                match w.as_mut().filter(|w| !w.done.is_closed()) {
                    None => nobody(),
                    Some(w) => {
                        w.nonce = random(16);
                        let form = format!(
                            "<p><span class=\"site\">{}</span> {}</p><p class=\"code\">{}</p><p>{}</p><form method=\"post\" action=\"/allow\"><input type=\"hidden\" name=\"nonce\" value=\"{}\"><button class=\"yes\" name=\"answer\" value=\"yes\">{}</button><button name=\"answer\" value=\"no\">{}</button></form>",
                            escape(&w.origin),
                            say("が、このコンピューターの音源を使用しようとしています。", "wants to use the instruments of this computer."),
                            w.code,
                            say("Web Playerに同じ番号が出ていることを確かめてください。違うときや、心当たりがないときは拒否してください。", "Make sure that the Web Player shows the same number. Refuse when it does not, or when you did not ask for this."),
                            w.nonce,
                            say("許可", "Allow"),
                            say("拒否", "Refuse")
                        );
                        show(say("このサイトを許可しますか", "Allow this site?"), form)
                    }
                }
            };
            answer(s, "200 OK", &body).await;
        }
        "POST" => {
            let own = r.header("origin").is_some_and(|o| r.header("host").is_some_and(|h| o == format!("http://{h}"))) && r.header("sec-fetch-site").is_none_or(|v| v == "same-origin");
            let length = r.header("content-length").and_then(|l| l.parse().ok()).filter(|n| *n <= MOST_FORM);
            let (Some(length), true) = (length, own) else { return answer(s, "403 Forbidden", "").await };
            let mut form = r.rest;
            while form.len() < length {
                if s.read_buf(&mut form).await.unwrap_or(0) == 0 {
                    return;
                }
            }
            let form = String::from_utf8_lossy(&form).into_owned();
            let field = |name: &str| form.split('&').filter_map(|f| f.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v);
            let taken = {
                let mut w = app.waiting.lock().unwrap();
                if w.as_ref().is_some_and(|w| field("nonce") == Some(&w.nonce)) { w.take() } else { None }
            };
            let Some(w) = taken else { return answer(s, "409 Conflict", &nobody()).await };
            let yes = field("answer") == Some("yes");
            let title = match (w.done.send(yes).is_ok(), yes) {
                (false, _) => return answer(s, "409 Conflict", &nobody()).await,
                (_, true) => say("許可しました", "Allowed"),
                _ => say("拒否しました", "Refused"),
            };
            app.tell(crate::News::Waiting);
            answer(s, "200 OK", &show(title, format!("<p>{}</p>", say("このページは閉じてかまいません。", "You can close this page.")))).await;
        }
        _ => answer(s, "405 Method Not Allowed", "").await,
    }
}
fn escape(t: &str) -> String {
    t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}
