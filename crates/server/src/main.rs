//! A server on this computer that lets the Web Player of soraotoDSL use its instruments.
mod config;
mod door;
mod download;
mod line;
mod program;
mod shelf;
mod zip;

use config::Config;
use door::Waiting;
use program::Program;
use protocol::{Failure, Value, map};
use shelf::Sounds;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::broadcast,
    time::timeout,
};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const HOME: &str = ".soraoto_sound_server";
/// The instruments that come with the server, beside its own file.
const PROGRAMS: [&str; 1] = ["soraoto-voicevox"];
const USAGE: &str = "soraoto-sound-server [--port NUMBER] [--home FOLDER] [--plugin PROGRAM]...";

/// What every line hears.
#[derive(Clone)]
pub enum News {
    Files(String),
    Plugins,
    Revoked(String),
}
pub struct App {
    pub port: u16,
    pub home: PathBuf,
    pub config: Config,
    pub sounds: Sounds,
    pub waiting: Mutex<Option<Waiting>>,
    pub news: broadcast::Sender<News>,
    pub downloads: tokio::sync::Mutex<()>,
    paths: Vec<PathBuf>,
    /// Each program, or why it cannot be used.
    programs: Mutex<Vec<(PathBuf, Result<Arc<Program>, String>)>>,
}
impl App {
    pub fn tell(&self, n: News) {
        let _ = self.news.send(n);
    }
    /// A place in the folder of the server, as the user sees it.
    pub fn show(&self, name: &str) -> String {
        let path = self.home.join(name);
        match std::env::home_dir().and_then(|h| path.strip_prefix(h).ok().map(|p| p.to_path_buf())) {
            Some(p) if cfg!(windows) => format!("%USERPROFILE%\\{}", p.display()),
            Some(p) => format!("~/{}", p.display()),
            None => path.display().to_string(),
        }
    }
    pub fn program(&self, id: &str) -> Result<Arc<Program>, Failure> {
        self.programs.lock().unwrap().iter().filter_map(|(_, p)| p.as_ref().ok()).find(|p| p.id == id).cloned().ok_or_else(|| shelf::invalid(format!("the server has no plugin {id}")))
    }
    /// Looks for the programs that did not work before.
    pub async fn scan(&self) {
        for path in &self.paths {
            if self.programs.lock().unwrap().iter().any(|(p, r)| p == path && r.is_ok()) {
                continue;
            }
            let news = self.news.clone();
            let mut made = Program::open(path, &self.home.join("resources/plugins"), move || drop(news.send(News::Plugins))).await.map(Arc::new);
            let mut all = self.programs.lock().unwrap();
            if let Ok(p) = &made
                && all.iter().any(|(_, r)| r.as_ref().is_ok_and(|q| q.id == p.id))
            {
                made = Err(format!("{} is there already", p.id));
            }
            all.retain(|(p, _)| p != path);
            all.push((path.clone(), made));
        }
        self.tell(News::Plugins);
    }
    pub fn list(&self) -> Value {
        let all = self.programs.lock().unwrap();
        let plugins = all.iter().map(|(path, p)| match p {
            Ok(p) => {
                let (state, reason) = p.state();
                map! { "id" => p.id.as_str(), "name" => p.text("name"), "state" => state, "reason" => reason, "descriptor" => p.descriptor_bytes.clone(), "archive_sha256" => p.archive_sha256.as_str() }
            }
            Err(e) => map! { "id" => Value::Null, "name" => path.file_name().unwrap_or_default().to_string_lossy().into_owned(), "state" => "broken", "reason" => e.as_str() },
        });
        map! { "plugins" => plugins.collect::<Vec<_>>() }
    }
}

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("{e}");
    std::process::exit(1)
}

#[tokio::main]
async fn main() {
    let (mut port, mut home, mut paths) = (None, None, Vec::new());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut next = || args.next().unwrap_or_else(|| fail(USAGE));
        match a.as_str() {
            "--port" => port = Some(next().parse().unwrap_or_else(|_| fail(USAGE))),
            "--home" => home = Some(PathBuf::from(next())),
            "--plugin" => paths.push(PathBuf::from(next())),
            _ => fail(USAGE),
        }
    }
    let home = home.unwrap_or_else(|| std::env::home_dir().unwrap_or_else(|| fail("there is no home folder")).join(HOME));
    std::fs::create_dir_all(home.join("resources")).unwrap_or_else(|e| fail(format!("{}: {e}", home.display())));
    let home = std::path::absolute(home).unwrap_or_else(|e| fail(e));
    let config = Config::open(home.join("config.yaml")).unwrap_or_else(|e| fail(e));
    if paths.is_empty() {
        let own = std::env::current_exe().unwrap_or_else(|e| fail(e));
        paths = PROGRAMS.iter().map(|p| own.with_file_name(format!("{p}{}", std::env::consts::EXE_SUFFIX))).collect();
    }
    let port = port.unwrap_or(config.port());
    // Nobody outside of this computer reaches it.
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap_or_else(|e| fail(format!("port {port}: {e}")));
    let port = listener.local_addr().map_or(port, |a| a.port());
    let sounds = Sounds::open(home.join("resources/sounds")).unwrap_or_else(|e| fail(e));
    let app = Arc::new(App { port, home, config, sounds, waiting: Mutex::default(), news: broadcast::channel(256).0, downloads: Default::default(), paths, programs: Mutex::default() });
    app.scan().await;
    for (path, p) in app.programs.lock().unwrap().iter() {
        match p {
            Ok(p) => eprintln!("{} {}", p.text("name"), p.text("version")),
            Err(e) => eprintln!("{}: {e}", path.display()),
        }
    }
    println!("ws://127.0.0.1:{port}/v1");
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        tokio::spawn(open(app.clone(), stream));
    }
}

async fn open(app: Arc<App>, mut s: TcpStream) {
    let _ = s.set_nodelay(true);
    let Ok(Some(r)) = timeout(Duration::from_secs(10), door::read(&mut s)).await else { return };
    if !r.is_here(app.port) {
        return door::answer(&mut s, "403 Forbidden", "").await;
    }
    match r.path.as_str() {
        "/allow" => door::page(&app, &mut s, r).await,
        "/v1" => {
            let site = r.header("origin").filter(|o| o.starts_with("https://") || o.starts_with("http://")).map(str::to_string);
            let is_socket = r.method == "GET" && r.header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket")) && r.header("sec-websocket-version") == Some("13");
            let (Some(origin), true, Some(key)) = (site, is_socket, r.header("sec-websocket-key")) else { return door::answer(&mut s, "403 Forbidden", "").await };
            let head = format!("HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {}\r\n\r\n", derive_accept_key(key.as_bytes()));
            if s.write_all(head.as_bytes()).await.is_ok() {
                line::serve(app, s, origin).await;
            }
        }
        _ => door::answer(&mut s, "404 Not Found", "").await,
    }
}
