//! The whole server with the test instrument, over a real WebSocket. Nothing sounds, and nothing leaves the computer.
use futures_util::{SinkExt, StreamExt};
use protocol::{Kind, Message, Value, event, PACKED, flow::Inbox, flow::Outbox, instance::*, map, pack, server::*, sound, status};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message as Frame, client::IntoClientRequest};

const SITE: &str = "https://example.com";

struct Server {
    child: Child,
    port: u16,
    home: PathBuf,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}
fn tone_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_test-server"))
        .with_file_name(format!("tone{}", std::env::consts::EXE_SUFFIX))
}
fn run(home: &PathBuf) -> (Child, u16) {
    let own = PathBuf::from(env!("CARGO_BIN_EXE_test-server"));
    let mut child = Command::new(&own).args(["--port", "0", "--home"]).arg(home).arg("--plugin").arg(tone_path()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port = line.trim().rsplit(':').next().and_then(|p| p.strip_suffix("/v1")).and_then(|p| p.parse().ok()).expect("cargo build first, so that the program tone is there");
    (child, port)
}
fn start(name: &str) -> Server {
    let home = std::env::temp_dir().join(format!("sound-server-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let (child, port) = run(&home);
    Server { child, port, home }
}
impl Server {
    fn http(&self, head: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let head = head.replace("PORT", &self.port.to_string());
        write!(s, "{head}\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }
    /// Answers the site that waits, as the user does.
    fn say(&self, answer: &str) {
        writeln!(self.child.stdin.as_ref().unwrap(), "{answer}").unwrap();
    }
    async fn socket(&self, origin: &str) -> Result<Site, String> {
        let mut r = format!("ws://127.0.0.1:{}/v1", self.port).into_client_request().unwrap();
        r.headers_mut().insert("origin", origin.parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(r).await.map_err(|e| e.to_string())?;
        Ok(Site { ws, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, events: Vec::new(), answers: Vec::new() })
    }
    /// A site that the user allows.
    async fn open(&self) -> (Site, String) {
        let mut s = self.socket(SITE).await.unwrap();
        let hello = s.send(HELLO, 0, map! { "version" => 1u32 }.encode()).await;
        let e = s.event(event::WAITING).await;
        assert!(e.get("code").text().is_some_and(|c| c.len() == 4 && c.bytes().all(|b| b.is_ascii_digit())));
        self.say("yes");
        let v = Value::decode(&s.answer(hello).await.unwrap()).unwrap();
        (s, v.get("key").text().unwrap().to_string())
    }
}
struct Site {
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    out: Outbox,
    into: Inbox,
    next: u32,
    events: Vec<Message>,
    answers: Vec<Message>,
}
impl Site {
    async fn flush(&mut self) {
        while let Some(m) = self.out.pop() {
            self.ws.send(Frame::Binary(m.encode().into())).await.unwrap();
        }
    }
    async fn send(&mut self, function: u16, instance: u32, body: Vec<u8>) -> u32 {
        self.next += 1;
        self.out.push(Message::call(function, instance, self.next, body));
        self.flush().await;
        self.next
    }
    /// False when the line is closed.
    async fn step(&mut self) -> bool {
        match timeout(Duration::from_secs(20), self.ws.next()).await.expect("nothing came") {
            Some(Ok(Frame::Binary(b))) => {
                let (whole, back) = self.into.take(Message::decode(&b).unwrap()).unwrap();
                back.into_iter().for_each(|m| self.out.push(m));
                match whole {
                    Some(m) if m.kind == Kind::Credit => self.out.credit(m.instance, u32::from_le_bytes(m.body.try_into().unwrap()) as usize),
                    Some(m) if m.kind == Kind::Event => self.events.push(m),
                    Some(m) => self.answers.push(m),
                    None => {}
                }
                self.flush().await;
                true
            }
            Some(Ok(Frame::Ping(_))) => true,
            _ => false,
        }
    }
    async fn answer(&mut self, call: u32) -> Result<Vec<u8>, (i32, String)> {
        loop {
            if let Some(i) = self.answers.iter().position(|m| m.call == call) {
                let m = self.answers.remove(i);
                return if m.status < 0 { Err((m.status, String::from_utf8(m.body).unwrap())) } else { Ok(m.body) };
            }
            assert!(self.step().await, "the line was closed");
        }
    }
    async fn event(&mut self, function: u16) -> Value {
        loop {
            if let Some(i) = self.events.iter().position(|m| m.function == function) {
                return Value::decode(&self.events.remove(i).body).unwrap();
            }
            assert!(self.step().await, "the line was closed");
        }
    }
    async fn ask(&mut self, function: u16, v: Value) -> Result<Value, (i32, String)> {
        let call = self.send(function, 0, v.encode()).await;
        self.answer(call).await.map(|b| if b.is_empty() { Value::Null } else { Value::decode(&b).unwrap() })
    }
    async fn control(&mut self, instance: u32, op: i32, v: Value) -> Result<Vec<u8>, (i32, String)> {
        let call = self.send(CONTROL, instance, [&op.to_le_bytes()[..], &v.encode()].concat()).await;
        self.answer(call).await
    }
    async fn create(&mut self, role: &str) -> u32 {
        let v = self.ask(CREATE, map! { "plugin" => "tone" }).await.unwrap();
        let id = v.get("instance").int().unwrap() as u32;
        self.control(id, 2, map! { "sample_rate" => 48000.0, "role" => role }).await.unwrap();
        id
    }
    async fn render(&mut self, instance: u32, word: &str, pitch: f64) -> u32 {
        let note = map! { "start" => 0u32, "end" => 48000u32, "pitch" => pitch, "velocity" => 1.0, "lyric" => map! { "reading" => word } };
        self.send(RENDER, instance, map! { "sample_rate" => 48000.0, "length" => 48000u32, "notes" => vec![note] }.encode()).await
    }
    async fn files(&mut self) -> Vec<String> {
        let v = self.ask(LIST_FILES, map! { "plugin" => "tone" }).await.unwrap();
        v.get("files").list().iter().map(|f| f.get("path").text().unwrap().to_string()).collect()
    }
}

#[tokio::test]
async fn only_an_allowed_site_comes_in() {
    let s = start("door");
    for (head, status) in [("GET /v1 HTTP/1.1\r\nhost: 127.0.0.1:PORT", 403), ("GET /v1 HTTP/1.1\r\nhost: evil.example:PORT", 403), ("GET /allow HTTP/1.1\r\nhost: 127.0.0.1:PORT", 404), ("POST /allow HTTP/1.1\r\nhost: 127.0.0.1:PORT\r\norigin: http://127.0.0.1:PORT", 404)] {
        assert!(s.http(head).starts_with(&format!("HTTP/1.1 {status}")), "{head}");
    }
    assert!(s.socket("null").await.is_err());

    let (_a, key) = s.open().await;
    let config = fs::read_to_string(s.home.join("config.yaml")).unwrap();
    assert!(config.contains(SITE) && !config.contains(&key));
    // The key is only good for its own site, and only one site waits at a time.
    let mut b = s.socket("https://other.example").await.unwrap();
    let first = b.send(HELLO, 0, map! { "version" => 1u32, "key" => key.as_str() }.encode()).await;
    b.event(event::WAITING).await;
    let mut c = s.socket("https://third.example").await.unwrap();
    let call = c.send(HELLO, 0, map! { "version" => 1u32 }.encode()).await;
    assert_eq!(c.answer(call).await.unwrap_err().0, status::BAD_STATE);
    s.say("no");
    assert_eq!(b.answer(first).await.unwrap_err().0, status::CANCELLED);

    // With its key a site needs nobody, until the user takes the permission back.
    let mut d = s.socket(SITE).await.unwrap();
    let call = d.send(HELLO, 0, map! { "version" => 1u32, "key" => key.as_str() }.encode()).await;
    let v = Value::decode(&d.answer(call).await.unwrap()).unwrap();
    let resources = v.get("resources").text().unwrap();
    assert!((resources.ends_with("/resources") || resources.ends_with("\\resources")) && *v.get("key") == Value::Null && !v.get("name").text().unwrap().is_empty());
    // Each browser has a permission of its own, and only the one that is taken back ends.
    let (mut other, _) = s.open().await;
    let grants = d.ask(LIST_GRANTS, Value::Null).await.unwrap();
    let grants = grants.get("grants").list();
    assert!(grants.len() == 2 && grants.iter().all(|g| g.get("name").text() == Some(SITE) && g.get("kind").text() == Some("site") && g.get("used").int() >= g.get("added").int()));
    let own: Vec<_> = grants.iter().filter(|g| g.get("own").bool()).collect();
    assert_eq!(own.len(), 1);
    d.send(REVOKE_GRANT, 0, map! { "id" => own[0].get("id").text().unwrap() }.encode()).await;
    while d.step().await {}
    assert_eq!(other.ask(LIST_GRANTS, Value::Null).await.unwrap().get("grants").list().len(), 1);
    let mut e = s.socket(SITE).await.unwrap();
    e.send(HELLO, 0, map! { "version" => 1u32, "key" => key }.encode()).await;
    e.event(event::WAITING).await;

    let mut f = s.socket(SITE).await.unwrap();
    let call = f.send(HELLO, 0, map! { "version" => 2u32 }.encode()).await;
    assert_eq!(f.answer(call).await.unwrap_err().0, status::UNSUPPORTED);
}

#[tokio::test]
async fn instruments_answer_side_by_side_and_can_be_cancelled() {
    let s = start("side");
    let (mut a, _) = s.open().await;
    let list = a.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    let plugin = &list.get("plugins").list()[0];
    assert_eq!(Value::decode(plugin.get("descriptor").bytes().unwrap()).unwrap().get("id").text(), Some("tone"));
    let call = a.send(GET_ARCHIVE, 0, map! { "plugin" => "tone" }.encode()).await;
    assert!(a.answer(call).await.unwrap().starts_with(b"PK"));

    let (x, y) = (a.create("processor").await, a.create("processor").await);
    // A long phrase takes 4 MB. The answers of the other instance come between its parts.
    let long = a.render(x, "long", 60.0).await;
    let slow = a.render(y, "endless", 60.0).await;
    let short = a.render(y, "la", 61.0).await;
    let body = a.answer(long).await.unwrap();
    assert_eq!(body.len(), 32 + 48000 * 21 * 4);
    // The one that waits and the one that works are both taken back.
    for call in [slow, short] {
        a.out.push(Message { kind: Kind::Cancel, ..Message::call(0, y, call, Vec::new()) });
    }
    a.flush().await;
    assert_eq!(a.answer(slow).await.unwrap_err().0, status::CANCELLED);
    assert_eq!(a.answer(short).await.unwrap_err().0, status::CANCELLED);
    assert!(a.events.iter().any(|e| e.function == event::PROGRESS && e.call == slow));
    let call = a.render(y, "fail", 60.0).await;
    assert_eq!(a.answer(call).await.unwrap_err().1, "this word cannot be sung");
    // The screen answers while another instance sings.
    let e = a.create("editor").await;
    let slow = a.render(y, "slow", 62.0).await;
    a.control(e, 43, map! { "events" => Vec::<Value>::new() }).await.unwrap();
    assert!(!a.answers.iter().any(|m| m.call == slow));
    a.answer(slow).await.unwrap();
    assert_eq!(a.control(y, 42, map! { "id" => "credit", "arguments" => Vec::<Value>::new() }).await.unwrap_err().0, status::BAD_STATE);
}

#[tokio::test]
async fn the_sound_of_a_window_comes_by_itself() {
    let s = start("window");
    let (mut a, key) = s.open().await;
    let mut b = s.socket(SITE).await.unwrap();
    let hello = b.send(HELLO, 0, map! { "version" => 1u32, "key" => key.as_str() }.encode()).await;
    b.answer(hello).await.unwrap();
    let (e, other) = (a.create("editor").await, a.create("editor").await);
    let window = map! { "id" => "window", "arguments" => Vec::<Value>::new() };
    a.control(e, 42, window.clone()).await.unwrap();
    // The calls to the editor are answered meanwhile, and the line waits for nothing else.
    let began = std::time::Instant::now();
    let mut slowest = Duration::ZERO;
    while began.elapsed() < Duration::from_millis(3300) {
        let asked = std::time::Instant::now();
        a.control(e, 43, map! { "events" => Vec::<Value>::new() }).await.unwrap();
        slowest = slowest.max(asked.elapsed());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(slowest < Duration::from_millis(500), "{slowest:?}");
    let sounds = |s: &mut Site| s.events.extract_if(.., |m| m.function == event::SOUND).collect::<Vec<_>>();
    let all = sounds(&mut a);
    assert!(all.iter().all(|m| m.instance == e && m.call == 0 && protocol::window::seconds(&m.body) == Some(0.01)));
    // Only what can be heard comes, in its order, and nothing after the window has closed.
    let at: Vec<u64> = all.iter().map(|m| u64::from_le_bytes(m.body[..8].try_into().unwrap())).collect();
    assert_eq!(at, (0..100).chain(200..250).map(|i| i * 480).collect::<Vec<_>>());

    // It ends with the instance as well, and no other line hears it.
    a.control(other, 42, window).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    a.ask(DESTROY, map! { "instance" => other }).await.unwrap();
    assert!(!sounds(&mut a).is_empty());
    tokio::time::sleep(Duration::from_millis(200)).await;
    a.ask(PING, Value::Null).await.unwrap();
    assert!(sounds(&mut a).is_empty());
    b.ask(PING, Value::Null).await.unwrap();
    assert!(sounds(&mut b).is_empty());
}

#[tokio::test]
async fn a_program_that_ends_harms_nobody() {
    let s = start("ends");
    let (mut a, _) = s.open().await;
    let x = a.create("processor").await;
    let call = a.render(x, "la", 60.0).await;
    let first = a.answer(call).await.unwrap();
    for _ in 0..2 {
        let x = a.create("processor").await;
        let call = a.render(x, "crash", 60.0).await;
        assert_eq!(a.answer(call).await.unwrap_err().0, status::BAD_STATE);
    }
    // After the second time it stays stopped, until the user starts it again.
    assert_eq!(a.ask(CREATE, map! { "plugin" => "tone" }).await.unwrap_err().0, status::BAD_STATE);
    let list = a.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    assert_eq!(list.get("plugins").list()[0].get("state").text(), Some("stopped"));
    a.ask(RESTART, map! { "plugin" => "tone" }).await.unwrap();
    let x = a.create("processor").await;
    // The server still has what was made before.
    let call = a.render(x, "la", 60.0).await;
    assert!(a.answer(call).await.unwrap() == first);
}

#[tokio::test]
async fn contents_are_packed_where_the_site_wants_it() {
    let s = start("pack");
    let (mut a, key) = s.open().await;
    let mut b = s.socket(SITE).await.unwrap();
    b.ask(HELLO, map! { "version" => 1u32, "compress" => true, "key" => key }).await.unwrap();
    let (x, y) = (a.create("processor").await, b.create("processor").await);
    for (word, most) in [("small", 0.25), ("fine", 0.7), ("la", 1.0)] {
        let call = a.render(x, word, 60.3).await;
        let plain = a.answer(call).await.unwrap();
        let call = b.render(y, word, 60.3).await;
        while !b.answers.iter().any(|m| m.call == call) {
            assert!(b.step().await);
        }
        let mut m = b.answers.pop().unwrap();
        assert!(m.flags & PACKED != 0 && (m.body.len() as f64) < plain.len() as f64 * most, "{word}: {} of {}", m.body.len(), plain.len());
        pack::unpack(&mut m, 1 << 24).unwrap();
        assert!(m.body == sound::filter(&plain).unwrap());
    }
    // Every output of an instrument is small on its own, and the high note is not in the main one.
    let note = |pitch: f64| map! { "start" => 0u32, "end" => 48000u32, "pitch" => pitch, "velocity" => 1.0, "lyric" => map! { "reading" => "la" } };
    let phrase = |outputs: Vec<Value>, notes: Vec<Value>| map! { "sample_rate" => 48000.0, "length" => 48000u32, "outputs" => outputs, "notes" => notes }.encode();
    let call = a.send(RENDER, x, phrase(vec![5u32.into()], vec![note(60.0), note(72.0)])).await;
    let plain = a.answer(call).await.unwrap();
    let (main, others) = sound::split(&plain).unwrap();
    assert_eq!(others.iter().map(|(bus, _)| *bus).collect::<Vec<_>>(), [5]);
    let call = a.send(RENDER, x, phrase(Vec::new(), vec![note(60.0)])).await;
    assert!(a.answer(call).await.unwrap() == *main);
    let call = a.send(RENDER, x, phrase(Vec::new(), vec![note(60.0), note(72.0)])).await;
    let together = a.answer(call).await.unwrap();
    let samples = |s: &[u8]| sound::View::new(s).unwrap().channel(0);
    assert!(samples(&together).iter().zip(samples(&main).iter().zip(samples(others[0].1))).all(|(all, (low, high))| (all - low - high).abs() < 1e-6));
    let call = b.send(RENDER, y, phrase(vec![5u32.into()], vec![note(60.0), note(72.0)])).await;
    while !b.answers.iter().any(|m| m.call == call) {
        assert!(b.step().await);
    }
    let mut m = b.answers.pop().unwrap();
    pack::unpack(&mut m, 1 << 24).unwrap();
    assert!(m.body == sound::filter(&plain).unwrap());
    // A packed call works too, a broken one harms no other, and a line without packing takes none.
    let words = "a word that comes again and again ".repeat(99);
    let body = map! { "plugin" => "tone", "more" => words }.encode();
    let packed = |b: Vec<u8>, call: u32| Message { flags: protocol::LAST | PACKED, ..Message::call(LIST_FILES, 0, call, b) };
    let small = pack::pack(&body).unwrap();
    b.out.push(packed(small.clone(), 1001));
    b.out.push(packed(small[..small.len() - 1].to_vec(), 1002));
    b.flush().await;
    assert!(Value::decode(&b.answer(1001).await.unwrap()).is_ok());
    assert_eq!(b.answer(1002).await.unwrap_err().0, status::INVALID_ARGUMENT);
    a.out.push(packed(small, 1001));
    a.flush().await;
    assert_eq!(a.answer(1001).await.unwrap_err().0, status::INVALID_ARGUMENT);
    a.ask(PING, Value::Null).await.unwrap();
}

#[tokio::test]
async fn the_line_can_be_measured() {
    let s = start("measure");
    let (_, key) = s.open().await;
    let mut b = s.socket(SITE).await.unwrap();
    b.ask(HELLO, map! { "version" => 1u32, "compress" => true, "key" => key }).await.unwrap();
    let mut last = Vec::new();
    for size in [0u32, 16 << 10, 1 << 20] {
        let call = b.send(MEASURE, 0, map! { "size" => size }.encode()).await;
        while !b.answers.iter().any(|m| m.call == call) {
            assert!(b.step().await);
        }
        let m = b.answers.pop().unwrap();
        assert!(m.status == status::OK && m.flags & PACKED == 0 && m.body.len() == size as usize);
        assert!(size == 0 || m.body[..64] != last[..]);
        last = m.body.iter().take(64).copied().collect();
        // Noise does not get smaller on its way.
        assert!(size == 0 || pack::pack(&m.body).is_none());
    }
    for v in [map! { "size" => (1u32 << 20) + 1 }, map! { "size" => -1i32 }, map! {}] {
        assert_eq!(b.ask(MEASURE, v).await.unwrap_err().0, status::INVALID_ARGUMENT);
    }
}

/// Serves the files of the downloads. `broken` is a file whose hash is wrong.
fn shop() -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (list, l) = (asked.clone(), TcpListener::bind("127.0.0.1:47819").unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut b = [0];
                s.read_exact(&mut b).unwrap();
                head.push(b[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let first = head.lines().next().unwrap().to_string();
            let body: Vec<u8> = if first.contains("part.tgz") { include_bytes!("part.tgz").to_vec() } else { (0..300_000usize).map(|i| (i * 7 + i / 251) as u8).collect() };
            let from: usize = head.split("range: bytes=").nth(1).and_then(|r| r.split('-').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
            // The first time the line breaks in the middle.
            let cut = first.contains("good") && !list.lock().unwrap().iter().any(|a: &String| a.contains("good"));
            list.lock().unwrap().push(format!("{first} {from}"));
            let end = if cut { 100_000 } else { body.len() };
            let _ = write!(s, "HTTP/1.1 {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", if from > 0 { "206 Partial Content" } else { "200 OK" }, body.len() - from);
            let _ = s.write_all(&body[from..end]);
        }
    });
    asked
}

#[tokio::test]
async fn files_need_consent_and_stay_on_the_server() {
    let (mut s, asked) = (start("files"), shop());
    let (mut a, key) = s.open().await;
    let get = |slot: &str, name: &str, agreed: bool| map! { "plugin" => "tone", "slot" => slot, "name" => name, "agreed" => agreed };
    assert!(a.ask(DOWNLOAD, get("voices", "good.voice", false)).await.is_err());
    assert!(asked.lock().unwrap().is_empty() && a.files().await.is_empty());
    // One that broke off is not used, and goes on where it was.
    assert!(a.ask(DOWNLOAD, get("voices", "good.voice", true)).await.is_err());
    assert!(a.files().await.is_empty());
    a.ask(DOWNLOAD, get("voices", "good.voice", true)).await.unwrap();
    assert_eq!(asked.lock().unwrap().last().unwrap(), "get /good.voice http/1.1 100000");
    assert!(a.ask(DOWNLOAD, get("voices", "broken.voice", true)).await.unwrap_err().1.contains("not the one"));
    assert!(a.ask(DOWNLOAD, get("voices", "other.voice", true)).await.is_err());
    a.ask(DOWNLOAD, get("parts", "engine.part", true)).await.unwrap();
    assert_eq!(a.files().await, ["parts/engine.part", "voices/good.voice"]);
    assert_eq!(fs::read(s.home.join("resources/plugins/tone/parts/engine.part")).unwrap(), b"the part ".repeat(1000));
    a.event(event::FILES).await;

    // From the site, in pieces.
    let body: Vec<u8> = (0..1_000_000u32).map(|i| (i * 3) as u8).collect();
    let piece = |path: &str, offset: usize, data: &[u8]| map! { "plugin" => "tone", "path" => path, "offset" => offset, "size" => body.len(), "data" => data.to_vec() };
    assert!(a.ask(WRITE_FILE, piece("voices/../x.voice", 0, &body)).await.is_err());
    a.ask(WRITE_FILE, piece("voices/own.voice", 0, &body[..600_000])).await.unwrap();
    assert_eq!(a.files().await.len(), 2);
    assert!(a.ask(WRITE_FILE, piece("voices/own.voice", 700_000, &body[700_000..])).await.is_err());
    a.ask(WRITE_FILE, piece("voices/own.voice", 600_000, &body[600_000..])).await.unwrap();
    assert_eq!(fs::read(s.home.join("resources/plugins/tone/voices/own.voice")).unwrap(), body);
    assert!(a.ask(READ_FILE, map! { "plugin" => "tone", "path" => "voices/own.voice" }).await.is_err());

    // A song names the content, and never a place on this computer.
    let e = a.create("processor").await;
    let file = |uri: &str| map! { "slot" => "voices", "name" => "good.voice", "size" => 300_000u32, "uri" => uri };
    for bad in ["/etc/hosts".to_string(), format!("asset://{}", "0".repeat(64))] {
        assert!(a.control(e, 41, file(&bad)).await.is_err());
    }
    let list = a.ask(LIST_FILES, map! { "plugin" => "tone" }).await.unwrap();
    let good = &list.get("files").list()[1];
    let uri = format!("asset://{}", good.get("sha256").text().unwrap());
    a.control(e, 41, file(&uri)).await.unwrap();
    a.control(e, 37, map! { "target" => "song", "state" => map! { "voice" => "good.voice" } }).await.unwrap();

    // Everything is there after another start, with the terms that the user agreed to.
    let _ = s.child.kill();
    let _ = s.child.wait();
    (s.child, s.port) = run(&s.home);
    let mut b = s.socket(SITE).await.unwrap();
    b.ask(HELLO, map! { "version" => 1u32, "key" => key }).await.unwrap();
    let list = b.ask(LIST_FILES, map! { "plugin" => "tone" }).await.unwrap();
    let consent = list.get("files").list()[1].get("consent");
    assert!(consent.get("terms").list()[0].get("text").text().unwrap().contains("terms of the test voice") && consent.get("at").int().unwrap() > 0);
    b.ask(REMOVE_FILE, map! { "plugin" => "tone", "path" => "voices/good.voice" }).await.unwrap();
    assert_eq!(b.files().await, ["parts/engine.part", "voices/own.voice"]);
}

#[tokio::test]
async fn in_process_server_tracks_snapshot_and_shuts_down() {
    let home = std::env::temp_dir().join(format!("sound-server-inproc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let tone = tone_path();
    let running = server::RunningServer::start(server::Options {
        port: Some(0),
        home: Some(home.clone()),
        plugins: vec![tone],
        ..Default::default()
    })
    .await
    .unwrap();
    let snap = running.app.snapshot();
    assert!(snap.port > 0);
    assert!(snap.connections.is_empty());
    assert!(snap.waiting.is_none());
    assert_eq!(snap.plugins.len(), 1);
    assert_eq!(snap.plugins[0].id.as_deref(), Some("tone"));

    let (_, key) = running.app.config.allow(SITE).unwrap();
    assert_eq!(running.app.snapshot().sites.len(), 1);

    let mut req = format!("ws://127.0.0.1:{}/v1", snap.port).into_client_request().unwrap();
    req.headers_mut().insert("origin", SITE.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let mut site = Site { ws, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, events: Vec::new(), answers: Vec::new() };
    site.ask(HELLO, map! { "version" => 1u32, "key" => key }).await.unwrap();
    assert_eq!(running.app.snapshot().connections, vec![SITE.to_string()]);

    running.shutdown().await;
    // What the server sent before it ended may still come first.
    timeout(Duration::from_secs(20), async { while site.step().await {} }).await.expect("the line stays open");
    let _ = fs::remove_dir_all(&home);
}

#[tokio::test]
async fn in_process_server_can_answer_waiting_directly() {
    let home = std::env::temp_dir().join(format!("sound-server-approve-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let tone = tone_path();
    let running = server::RunningServer::start(server::Options {
        port: Some(0),
        home: Some(home.clone()),
        plugins: vec![tone],
        ..Default::default()
    })
    .await
    .unwrap();
    let port = running.app.port;

    // 1. Refuse directly via answer_waiting(false)
    let mut req = format!("ws://127.0.0.1:{port}/v1").into_client_request().unwrap();
    req.headers_mut().insert("origin", SITE.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let mut denied = Site { ws, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, events: Vec::new(), answers: Vec::new() };
    let call = denied.send(HELLO, 0, map! { "version" => 1u32 }.encode()).await;
    let waiting = denied.event(event::WAITING).await;
    assert_eq!(running.app.snapshot().waiting.as_ref().map(|w| w.code.as_str()), waiting.get("code").text());
    assert!(running.app.answer_waiting(false));
    assert_eq!(denied.answer(call).await.unwrap_err().0, status::CANCELLED);

    // 2. Allow directly via answer_waiting(true)
    let mut req = format!("ws://127.0.0.1:{port}/v1").into_client_request().unwrap();
    req.headers_mut().insert("origin", SITE.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let mut allowed = Site { ws, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, events: Vec::new(), answers: Vec::new() };
    let call = allowed.send(HELLO, 0, map! { "version" => 1u32 }.encode()).await;
    let _ = allowed.event(event::WAITING).await;
    assert!(running.app.answer_waiting(true));
    let v = Value::decode(&allowed.answer(call).await.unwrap()).unwrap();
    assert!(v.get("key").text().is_some());
    assert!(running.app.snapshot().waiting.is_none());
    assert_eq!(running.app.snapshot().sites.len(), 1);

    running.shutdown().await;
    let _ = fs::remove_dir_all(&home);
}

#[tokio::test]
async fn without_websocket_no_site_comes_in() {
    let home = std::env::temp_dir().join(format!("sound-server-off-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let running = server::RunningServer::start(server::Options { port: Some(0), home: Some(home.clone()), plugins: vec![tone_path()], ..Default::default() }).await.unwrap();
    let app = &running.app;
    assert!(app.snapshot().websocket && !app.snapshot().webrtc);
    let (_, key) = app.config.allow(SITE).unwrap();
    let socket = async || {
        let mut r = format!("ws://127.0.0.1:{}/v1", app.port).into_client_request().unwrap();
        r.headers_mut().insert("origin", SITE.parse().unwrap());
        tokio_tungstenite::connect_async(r).await.map(|(ws, _)| Site { ws, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, events: Vec::new(), answers: Vec::new() })
    };
    let mut inside = socket().await.unwrap();
    inside.ask(HELLO, map! { "version" => 1u32, "key" => key.as_str() }).await.unwrap();
    let mut waits = socket().await.unwrap();
    let call = waits.send(HELLO, 0, map! { "version" => 1u32 }.encode()).await;
    waits.event(event::WAITING).await;
    let mut early = socket().await.unwrap();

    app.set_websocket(false).unwrap();
    assert_eq!(waits.answer(call).await.unwrap_err().0, status::CANCELLED);
    timeout(Duration::from_secs(20), async { while inside.step().await {} }).await.expect("the line stays open");
    let call = early.send(HELLO, 0, map! { "version" => 1u32 }.encode()).await;
    assert_eq!(early.answer(call).await.unwrap_err().0, status::BAD_STATE);
    assert!(socket().await.is_err() && app.snapshot().waiting.is_none() && app.snapshot().sites.len() == 1);

    app.set_websocket(true).unwrap();
    socket().await.unwrap().ask(HELLO, map! { "version" => 1u32, "key" => key }).await.unwrap();
    running.shutdown().await;
    let _ = fs::remove_dir_all(&home);
}

/// Whether the system knows that this process keeps the computer awake.
#[cfg(target_os = "macos")]
fn keeps_awake(pid: u32) -> bool {
    let all = Command::new("pmset").args(["-g", "assertions"]).output().unwrap();
    String::from_utf8_lossy(&all.stdout).lines().any(|l| l.contains(&format!("pid {pid}(")) && l.contains("PreventUserIdleSystemSleep"))
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_computer_stays_awake_only_as_long_as_asked() {
    let mut s = start("awake");
    assert!(!keeps_awake(s.child.id()));
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    fs::write(s.home.join("config.yaml"), "keep_awake: true\n").unwrap();
    (s.child, s.port) = run(&s.home);
    assert!(keeps_awake(s.child.id()));
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    assert!(!keeps_awake(s.child.id()));

    // Changed while it runs, and kept for the next time.
    let options = || server::Options { port: Some(0), home: Some(s.home.clone()), plugins: vec![tone_path()], ..Default::default() };
    let own = std::process::id();
    let running = server::RunningServer::start(options()).await.unwrap();
    assert!(keeps_awake(own) && running.app.snapshot().keep_awake && running.app.snapshot().awake_error.is_none());
    running.app.set_keep_awake(false).unwrap();
    assert!(!keeps_awake(own) && !running.app.snapshot().keep_awake);
    running.app.set_keep_awake(true).unwrap();
    assert!(keeps_awake(own));
    running.shutdown().await;
    assert!(!keeps_awake(own));
    let again = server::RunningServer::start(options()).await.unwrap();
    assert!(keeps_awake(own));
    drop(again);
    assert!(!keeps_awake(own));
}

#[tokio::test]
async fn dynamic_catalog_toggle_lazy_details_idle_spindown_and_local_flag() {
    let home = std::env::temp_dir().join(format!("sound-server-dynamic-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let tone = tone_path();
    let running = server::RunningServer::start(server::Options {
        port: Some(0),
        home: Some(home.clone()),
        plugins: vec![tone.clone()],
        vst3_host: Some(tone),
        idle_timeout: Some(Duration::from_millis(120)),
        ..Default::default()
    })
    .await
    .unwrap();

    // VST3 and AU default to OFF, so only builtin `tone` is listed.
    let snap = running.app.snapshot();
    assert!(!snap.vst3 && !snap.au);
    assert_eq!(snap.plugins.len(), 1);
    assert_eq!(snap.plugins[0].id.as_deref(), Some("tone"));

    // Connect a local WebSocket client.
    let (_, key) = running.app.config.allow(SITE).unwrap();
    let mut req = format!("ws://127.0.0.1:{}/v1", snap.port).into_client_request().unwrap();
    req.headers_mut().insert("origin", SITE.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let mut site = Site { ws, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, events: Vec::new(), answers: Vec::new() };
    site.ask(HELLO, map! { "version" => 1u32, "key" => key }).await.unwrap();

    // Enable VST3 at runtime without restarting the server.
    running.app.set_vst3(true).await.unwrap();
    let _ = site.event(event::PLUGINS).await;

    let vst_id = "vst.56535456697461766974616c00000000";
    let listed = site.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    let plugins = listed.get("plugins").list();
    // 1 builtin (`tone`) + 2 valid mock VST3 plugins (invalid ID filtered out).
    assert_eq!(plugins.len(), 3);
    let vst_entry = plugins.iter().find(|p| p.get("id").text() == Some(vst_id)).expect("vst plugin listed");
    assert_eq!(vst_entry.get("state").text(), Some("ready"));
    let light_desc = Value::decode(vst_entry.get("descriptor").bytes().unwrap()).unwrap();
    // Lightweight descriptor has empty parameters before first use, and no plugin folder on disk yet.
    assert!(light_desc.get("parameters").list().is_empty());
    assert!(!home.join("resources/plugins").join(vst_id).exists());

    // Scan cache & blacklist are persisted on disk.
    let cache_path = home.join("resources").join(server::catalog::CACHE_FILE);
    let cache = server::catalog::ScanCache::open(&cache_path);
    assert_eq!(cache.entries.len(), 2);
    assert_eq!(cache.blacklist.len(), 1);
    assert_eq!(cache.blacklist[0].path, "/mock/Broken.vst3");

    // First CREATE triggers lazy detail refresh (full descriptor + archive) and spawns the child process.
    let created = site.ask(CREATE, map! { "plugin" => vst_id }).await.unwrap();
    let inst = created.get("instance").int().unwrap() as u32;

    let listed_after = site.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    let vst_after = listed_after.get("plugins").list().iter().find(|p| p.get("id").text() == Some(vst_id)).unwrap();
    assert_eq!(vst_after.get("state").text(), Some("running"));
    let full_desc = Value::decode(vst_after.get("descriptor").bytes().unwrap()).unwrap();
    assert!(!full_desc.get("parameters").list().is_empty());
    assert_eq!(full_desc.get("name").text(), Some("Detailed vst.56535456697461766974616c00000000"));

    // Detailed descriptor is now persisted in scan cache.
    let cache_after = server::catalog::ScanCache::open(&cache_path);
    assert!(cache_after.entries[vst_id].detailed_descriptor.is_some());

    // GET_ARCHIVE returns the plugin's ZIP bytes.
    let archive_call = site.send(GET_ARCHIVE, 0, map! { "plugin" => vst_id }.encode()).await;
    let archive = site.answer(archive_call).await.unwrap();
    assert!(!archive.is_empty());

    // CONFIGURE on local WebSocket always sets `local: true`, even if client attempts to send `local: false`.
    let configure_body = [&2i32.to_le_bytes()[..], &map! { "sample_rate" => 48000.0, "role" => "editor", "local" => false }.encode()].concat();
    let cfg_call = site.send(CONTROL, inst, configure_body).await;
    site.answer(cfg_call).await.unwrap();
    let get_state_body = [&36i32.to_le_bytes()[..], &map! { "target" => "user" }.encode()].concat();
    let st_call = site.send(CONTROL, inst, get_state_body).await;
    let st = Value::decode(&site.answer(st_call).await.unwrap()).unwrap();
    assert_eq!(st.get("state").get("local").bool(), true);

    // DESTROY drops active instance count to 0 -> idle spin-down stops the child cleanly back to `ready`.
    site.ask(DESTROY, map! { "instance" => inst }).await.unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            let plugins = running.app.plugins();
            if plugins.iter().any(|p| p.id.as_deref() == Some(vst_id) && p.state == "ready") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("dynamic plugin did not spin down to ready after idle timeout");
    let info = running.app.plugins().into_iter().find(|p| p.id.as_deref() == Some(vst_id)).unwrap();
    assert_eq!(info.state, "ready");
    assert!(info.reason.is_empty());

    // Recreate works cleanly after idle spin-down, then disabling VST3 immediately stops & removes it.
    let created2 = site.ask(CREATE, map! { "plugin" => vst_id }).await.unwrap();
    assert!(created2.get("instance").int().unwrap() > 0);
    assert_eq!(running.app.plugins().into_iter().find(|p| p.id.as_deref() == Some(vst_id)).unwrap().state, "running");

    running.app.set_vst3(false).await.unwrap();
    let listed_off = site.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    assert_eq!(listed_off.get("plugins").list().len(), 1);
    assert_eq!(listed_off.get("plugins").list()[0].get("id").text(), Some("tone"));

    running.shutdown().await;
    let _ = fs::remove_dir_all(&home);
}

#[cfg(target_os = "macos")]
fn au_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_test-server"))
        .with_file_name(format!("soraoto-au{}", std::env::consts::EXE_SUFFIX))
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_au_dls_music_device_scans_renders_s24_states_and_cancels() {
    let home = std::env::temp_dir().join(format!("sound-server-au-dls-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let running = server::RunningServer::start(server::Options {
        port: Some(0),
        home: Some(home.clone()),
        plugins: vec![tone_path()],
        au_host: Some(au_path()),
        idle_timeout: Some(Duration::from_millis(200)),
        ..Default::default()
    })
    .await
    .unwrap();

    // Connect a local WebSocket client.
    let (_, key) = running.app.config.allow(SITE).unwrap();
    let mut req = format!("ws://127.0.0.1:{}/v1", running.app.port).into_client_request().unwrap();
    req.headers_mut().insert("origin", SITE.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let mut site = Site { ws, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, events: Vec::new(), answers: Vec::new() };
    site.ask(HELLO, map! { "version" => 1u32, "key" => key }).await.unwrap();

    // Enable AU dynamically and verify Apple DLSMusicDevice appears via `--scan`.
    running.app.set_au(true).await.unwrap();
    let _ = site.event(event::PLUGINS).await;

    let dls_id = "au.aumu.646c7320.6170706c";
    let listed = site.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    assert!(
        listed.get("plugins").list().iter().any(|p| p.get("id").text() == Some(dls_id)),
        "Apple DLSMusicDevice ({dls_id}) should be discovered by soraoto-au --scan"
    );

    // Instantiate & configure DLSMusicDevice (processor + editor simultaneously).
    let inst = site.ask(CREATE, map! { "plugin" => dls_id }).await.unwrap().get("instance").int().unwrap() as u32;
    let cfg = [&2i32.to_le_bytes()[..], &map! { "sample_rate" => 48000.0, "role" => "processor" }.encode()].concat();
    let call = site.send(CONTROL, inst, cfg).await;
    site.answer(call).await.unwrap();

    // Verify dynamic descriptor has real extracted parameters and GET_ARCHIVE has valid `/ui/main.soraotoui`.
    let listed_detailed = site.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    let dls_entry = listed_detailed.get("plugins").list().iter().find(|p| p.get("id").text() == Some(dls_id)).unwrap();
    let dls_desc = Value::decode(dls_entry.get("descriptor").bytes().unwrap()).unwrap();
    let first_param_id = dls_desc.get("parameters").list().first().expect("DLS exposes parameters").get("id").int().unwrap() as u32;
    let archive_call = site.send(GET_ARCHIVE, 0, map! { "plugin" => dls_id }.encode()).await;
    let archive = site.answer(archive_call).await.unwrap();
    let ui_marker = b"ui/main.soraotoui";
    assert!(archive.windows(ui_marker.len()).any(|w| w == ui_marker));
    let ui_text = String::from_utf8_lossy(&archive);
    assert!(ui_text.contains("use plugin") && ui_text.contains("presets { save: true") && ui_text.contains("open_editor()"));

    // Second simultaneous editor instance: audition + parameter control + local UI output heartbeat.
    let editor = site.ask(CREATE, map! { "plugin" => dls_id }).await.unwrap().get("instance").int().unwrap() as u32;
    let ed_cfg = [&2i32.to_le_bytes()[..], &map! { "sample_rate" => 48000.0, "role" => "editor" }.encode()].concat();
    let call = site.send(CONTROL, editor, ed_cfg).await;
    site.answer(call).await.unwrap();

    let set_param = [&9i32.to_le_bytes()[..], &map! { "values" => vec![map! { "parameter_id" => first_param_id, "value" => map! { "normalized" => 0.5 } }] }.encode()].concat();
    let call = site.send(CONTROL, editor, set_param).await;
    site.answer(call).await.unwrap();

    let audition = [&42i32.to_le_bytes()[..], &map! { "id" => "audition", "arguments" => vec![Value::from(60u32)] }.encode()].concat();
    let call = site.send(CONTROL, editor, audition).await;
    site.answer(call).await.unwrap();

    let get_ui = [&44i32.to_le_bytes()[..], &Value::Null.encode()].concat();
    let call = site.send(CONTROL, editor, get_ui).await;
    let ui_out = Value::decode(&site.answer(call).await.unwrap()).unwrap();
    assert!(ui_out.get("actions").list().iter().any(|a| a.get("kind").text() == Some("note_on") && a.get("pitch").int() == Some(60)));
    assert_eq!(ui_out.get("next_timer_ms").int(), Some(1000));
    site.ask(DESTROY, map! { "instance" => editor }).await.unwrap();

    // GET_STATE -> SET_STATE roundtrip via kAudioUnitProperty_ClassInfo plist.
    let get_song = [&36i32.to_le_bytes()[..], &map! { "target" => "song" }.encode()].concat();
    let call = site.send(CONTROL, inst, get_song).await;
    let state_resp = Value::decode(&site.answer(call).await.unwrap()).unwrap();
    let song_state = state_resp.get("state").clone();
    assert_eq!(song_state.get("format").text(), Some("au"));
    assert!(song_state.get("state").bytes().is_some_and(|b| !b.is_empty()));

    let set_song = [&37i32.to_le_bytes()[..], &map! { "target" => "song", "state" => song_state.clone() }.encode()].concat();
    let call = site.send(CONTROL, inst, set_song).await;
    site.answer(call).await.unwrap();

    // RENDER a real C4 note with plain parameter lanes (matching `soraoto_dsl` `phrasesOf`, where
    // DLSMusicDevice Volume is `0.0` dB on `-120..40`) and check that loud S24 audio comes back.
    let note = map! { "start" => 0u32, "end" => 12000u32, "pitch" => 60.0, "velocity" => 0.9 };
    let render_req = map! {
        "sample_rate" => 48000.0,
        "length" => 12000u32,
        "notes" => vec![note],
        "parameters" => vec![
            map! { "id" => 0u32, "control_hz" => 50.0, "values" => vec![Value::from(0.0), Value::from(0.0)] },
            map! { "id" => 1u32, "control_hz" => 50.0, "values" => vec![Value::from(0.0), Value::from(0.0)] },
            map! { "id" => 2u32, "control_hz" => 50.0, "values" => vec![Value::from(0.0), Value::from(0.0)] },
        ],
        "state" => Value::Null,
    };
    let call = site.send(RENDER, inst, render_req.encode()).await;
    let sound_bytes = site.answer(call).await.unwrap();
    assert!(sound_bytes.len() > 32, "rendered sound too short");
    let channels = u32::from_le_bytes(sound_bytes[4..8].try_into().unwrap()) as usize;
    let frames = u32::from_le_bytes(sound_bytes[8..12].try_into().unwrap()) as usize;
    let form = sound_bytes[12];
    assert!(channels == 1 || channels == 2);
    assert!(frames >= 12000);
    assert_eq!(form, 2, "expected S24 output (form=2) for DLSMusicDevice");
    let sample_bytes = &sound_bytes[32..];
    assert_eq!(sample_bytes.len(), channels * frames * 3);
    let mut peak: i32 = 0;
    for chunk in sample_bytes.chunks_exact(3) {
        let mut v = (chunk[0] as i32) | ((chunk[1] as i32) << 8) | ((chunk[2] as i32) << 16);
        if v & 0x80_0000 != 0 {
            v |= !0xFF_FFFF;
        }
        peak = peak.max(v.abs());
    }
    assert!(peak > 1000, "expected audible S24 waveform from DLSMusicDevice, got peak={peak}");

    // Verify CANCEL interrupts a long render cleanly.
    let long_note = map! { "start" => 0u32, "end" => 48000u32 * 60, "pitch" => 60.0, "velocity" => 0.8 };
    let long_req = map! {
        "sample_rate" => 48000.0,
        "length" => 48000u32 * 60,
        "notes" => vec![long_note],
    };
    let cancel_call = site.send(RENDER, inst, long_req.encode()).await;
    site.out.push(Message { kind: Kind::Cancel, ..Message::call(0, inst, cancel_call, Vec::new()) });
    site.flush().await;
    let err = site.answer(cancel_call).await.unwrap_err();
    assert_eq!(err.0, status::CANCELLED);

    site.ask(DESTROY, map! { "instance" => inst }).await.unwrap();
    running.shutdown().await;
    let _ = fs::remove_dir_all(&home);
}

fn vst3_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_test-server"))
        .with_file_name(format!("soraoto-vst3{}", std::env::consts::EXE_SUFFIX))
}

#[tokio::test]
async fn vst3_host_scans_moduleinfo_and_persists_blacklist() {
    let home = std::env::temp_dir().join(format!("sound-server-vst3-scan-{}", std::process::id()));
    let vst_dir = home.join("mock-vst3");
    let _ = fs::remove_dir_all(&home);

    // Mock valid instrument bundle with moduleinfo.json (fast path).
    let synth_dir = vst_dir.join("MockSynth.vst3/Contents/Resources");
    fs::create_dir_all(&synth_dir).unwrap();
    fs::write(
        synth_dir.join("moduleinfo.json"),
        br#"{
            "Factory Info": { "Vendor": "Mock Audio" },
            "Classes": [
                {
                    "CID": "0123456789abcdef0123456789abcdef",
                    "Category": "Audio Module Class",
                    "Name": "MockSynth",
                    "Version": "1.0.0",
                    "Sub Categories": ["Instrument", "Synth"]
                }
            ]
        }"#,
    )
    .unwrap();

    // Mock broken bundle without valid moduleinfo.json or binary (isolated probe fails -> blacklist).
    let broken_dir = vst_dir.join("Broken.vst3/Contents");
    fs::create_dir_all(&broken_dir).unwrap();
    fs::write(broken_dir.join("moduleinfo.json"), b"").unwrap();

    // SAFETY: No other integration test reads `SORAOTO_VST3_PATHS`.
    unsafe { std::env::set_var("SORAOTO_VST3_PATHS", &vst_dir) };

    let running = server::RunningServer::start(server::Options {
        port: Some(0),
        home: Some(home.clone()),
        plugins: vec![tone_path()],
        vst3_host: Some(vst3_path()),
        ..Default::default()
    })
    .await
    .unwrap();

    // VST3 defaults to OFF.
    assert!(!running.app.snapshot().vst3);
    assert_eq!(running.app.snapshot().plugins.len(), 1);

    // Enable VST3 dynamically -> real `soraoto-vst3 --scan` discovers MockSynth and blacklists Broken.vst3.
    running.app.set_vst3(true).await.unwrap();
    let expected_id = "vst.0123456789abcdef0123456789abcdef";
    let snap = running.app.snapshot();
    assert!(snap.vst3);
    assert!(
        snap.plugins.iter().any(|p| p.id.as_deref() == Some(expected_id) && p.state == "ready"),
        "expected MockSynth ({expected_id}) in snapshot: {:?}",
        snap.plugins
    );

    let cache = server::catalog::ScanCache::open(&home.join("resources").join(server::catalog::CACHE_FILE));
    assert!(cache.entries.contains_key(expected_id));
    assert_eq!(cache.blacklist.len(), 1);
    assert!(cache.blacklist[0].path.ends_with("Broken.vst3"));

    // Disable VST3 -> removes dynamic VST3 plugins cleanly.
    running.app.set_vst3(false).await.unwrap();
    assert!(!running.app.snapshot().vst3);
    assert_eq!(running.app.snapshot().plugins.len(), 1);

    running.shutdown().await;
    unsafe { std::env::remove_var("SORAOTO_VST3_PATHS") };
    let _ = fs::remove_dir_all(&home);
}
