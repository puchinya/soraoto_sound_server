//! A server on this computer that lets the Web Player of soraotoDSL use its instruments.
mod awake;
pub mod config;
pub mod devices;
mod door;
mod download;
mod line;
pub mod link;
mod program;
mod rtc;
#[doc(hidden)]
pub mod seal;
mod shelf;
pub mod traffic;
mod zip;

use awake::Awake;
use config::Config;
use devices::Devices;
use door::Waiting;
use link::{Link, LinkInfo};
use program::Program;
use protocol::{Failure, Value, map};
use shelf::Sounds;
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::{broadcast, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const HOME: &str = ".soraoto_sound_server";
/// The instruments that come with the server, beside its own file.
const PROGRAMS: [&str; 1] = ["soraoto-voicevox"];
pub const USAGE: &str = "soraoto-sound-server [--port NUMBER] [--home FOLDER] [--plugin PROGRAM]... [--pair] [--code CODE]\nsoraoto-sound-server --licenses";

/// Startup options shared by the CLI and the tray application.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub port: Option<u16>,
    pub home: Option<PathBuf>,
    pub plugins: Vec<PathBuf>,
    /// Shows a QR code for a phone.
    pub pair: bool,
    /// Registers this server for the relay.
    pub code: Option<String>,
}

impl Options {
    pub fn parse_args<I>(args: I, ignore_psn: bool) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(a) = args.next() {
            if ignore_psn && a.starts_with("-psn_") {
                continue;
            }
            let mut next = || args.next().ok_or_else(|| USAGE.to_string());
            match a.as_str() {
                "--port" => {
                    let raw = next()?;
                    options.port = Some(raw.parse().map_err(|_| USAGE.to_string())?);
                }
                "--home" => options.home = Some(PathBuf::from(next()?)),
                "--plugin" => options.plugins.push(PathBuf::from(next()?)),
                "--pair" => options.pair = true,
                "--code" => options.code = Some(next()?),
                _ => return Err(USAGE.to_string()),
            }
        }
        Ok(options)
    }

    pub fn resolve_home(&self) -> Result<PathBuf, String> {
        let home = match &self.home {
            Some(home) => home.clone(),
            None => std::env::home_dir().ok_or_else(|| "there is no home folder".to_string())?.join(HOME),
        };
        std::fs::create_dir_all(home.join("resources")).map_err(|e| format!("{}: {e}", home.display()))?;
        std::path::absolute(home).map_err(|e| e.to_string())
    }

    pub fn resolve_plugins(&self) -> Result<Vec<PathBuf>, String> {
        if !self.plugins.is_empty() {
            return Ok(self.plugins.clone());
        }
        let own = std::env::current_exe().map_err(|e| e.to_string())?;
        Ok(PROGRAMS.iter().map(|p| own.with_file_name(format!("{p}{}", std::env::consts::EXE_SUFFIX))).collect())
    }
}

/// The license of this program.
pub const LICENSE: &str = include_str!("../../../LICENSE");
/// What the program contains from others, with their licenses. `scripts/licenses.py` writes it.
pub const THIRD_PARTY_LICENSES: &str = include_str!("../../../THIRD_PARTY_LICENSES.txt");

/// The name of this computer, as people know it.
pub fn computer() -> String {
    #[cfg(unix)]
    let name = rustix::system::uname().nodename().to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    name.trim_end_matches(".local").to_string()
}

/// What every line and status observer hears.
#[derive(Clone)]
pub enum News {
    Files(String),
    Plugins,
    /// The permission with this ID is gone.
    Revoked(String),
    Waiting,
    Connections,
    Awake,
    /// Something about devices, the broker or the QR code.
    Link,
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInfo {
    pub id: Option<String>,
    pub name: String,
    pub version: String,
    pub state: String,
    pub reason: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingInfo {
    pub origin: String,
    pub code: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteInfo {
    pub origin: String,
    pub added: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub port: u16,
    pub home: PathBuf,
    pub connections: Vec<String>,
    pub waiting: Option<WaitingInfo>,
    pub plugins: Vec<PluginInfo>,
    pub sites: Vec<SiteInfo>,
    /// The setting, and why the system does not follow it.
    pub keep_awake: bool,
    /// Whether the broker and the site for development are used.
    pub development: bool,
    pub awake_error: Option<String>,
    pub link: LinkInfo,
}

pub struct ConnectionGuard {
    app: Arc<App>,
    id: u64,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.app.connections.lock().unwrap().retain(|(id, _)| *id != self.id);
        self.app.tell(News::Connections);
    }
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
    connections: Mutex<Vec<(u64, String)>>,
    next_connection: AtomicU64,
    awake: Mutex<Result<Option<Awake>, String>>,
    pub link: Link,
}

impl App {
    pub fn tell(&self, n: News) {
        let _ = self.news.send(n);
    }

    pub fn connect(self: &Arc<Self>, origin: &str) -> ConnectionGuard {
        let id = self.next_connection.fetch_add(1, Ordering::Relaxed);
        self.connections.lock().unwrap().push((id, origin.to_string()));
        self.tell(News::Connections);
        ConnectionGuard { app: self.clone(), id }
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

    pub fn plugins(&self) -> Vec<PluginInfo> {
        let all = self.programs.lock().unwrap();
        all.iter()
            .map(|(path, p)| match p {
                Ok(p) => {
                    let (state, reason) = p.state();
                    PluginInfo { id: Some(p.id.clone()), name: p.text("name").to_string(), version: p.text("version").to_string(), state: state.to_string(), reason, path: path.clone() }
                }
                Err(e) => PluginInfo { id: None, name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(), version: String::new(), state: "broken".to_string(), reason: e.clone(), path: path.clone() },
            })
            .collect()
    }

    pub fn restart_plugin(&self, id: &str) -> Result<(), String> {
        let p = self.program(id).map_err(|e| e.reason)?;
        p.restart();
        Ok(())
    }

    /// Takes the permission of a site or a device back.
    pub fn revoke(&self, id: &str) -> io::Result<()> {
        if !self.link.revoke(self, id)? {
            self.config.revoke(id)?;
        }
        self.tell(News::Revoked(id.to_string()));
        Ok(())
    }

    /// Takes the permission back from all browsers of a site.
    pub fn revoke_site(&self, origin: &str) -> io::Result<()> {
        self.config.sites().iter().filter(|s| s.origin == origin).try_for_each(|s| self.revoke(&s.id))
    }

    /// Directly answers the currently waiting site approval request without going through `/allow`.
    pub fn answer_waiting(&self, allow: bool) -> bool {
        let taken = self.waiting.lock().unwrap().take();
        let answered = taken.is_some_and(|w| w.done.send(allow).is_ok());
        self.tell(News::Waiting);
        answered
    }

    /// Does what the setting says. A refusal of the system stays to be shown.
    fn follow_keep_awake(&self) -> Result<(), String> {
        let made = if self.config.keep_awake() { Awake::new().map(Some) } else { Ok(None) };
        let answer = made.as_ref().map(drop).map_err(String::clone);
        *self.awake.lock().unwrap() = made;
        self.tell(News::Awake);
        answer
    }

    pub fn set_keep_awake(&self, on: bool) -> Result<(), String> {
        self.config.set_keep_awake(on).map_err(|e| e.to_string())?;
        self.follow_keep_awake()
    }

    /// Takes effect at once.
    pub fn set_development(&self, on: bool) -> Result<(), String> {
        self.config.set_development(on).map_err(|e| e.to_string())?;
        let (broker, site, _) = self.config.link();
        self.link.go(self, broker, site);
        Ok(())
    }

    pub fn stop_all(&self) {
        *self.awake.lock().unwrap() = Ok(None);
        self.waiting.lock().unwrap().take();
        let programs: Vec<Arc<Program>> = self.programs.lock().unwrap().iter().filter_map(|(_, p)| p.as_ref().ok().cloned()).collect();
        for p in programs {
            p.stop();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let waiting = self.waiting.lock().unwrap().as_ref().filter(|w| !w.done.is_closed()).map(|w| WaitingInfo {
            origin: w.origin.clone(),
            code: w.code.clone(),
            url: format!("http://127.0.0.1:{}/allow", self.port),
        });
        let connections = self.connections.lock().unwrap().iter().map(|(_, origin)| origin.clone()).collect();
        let mut sites: Vec<SiteInfo> = Vec::new();
        for s in self.config.sites() {
            if sites.iter().all(|existing| existing.origin != s.origin) {
                sites.push(SiteInfo { origin: s.origin, added: s.added });
            }
        }
        Snapshot { port: self.port, home: self.home.clone(), connections, waiting, plugins: self.plugins(), sites, keep_awake: self.config.keep_awake(), development: self.config.development(), awake_error: self.awake.lock().unwrap().as_ref().err().cloned(), link: self.link.info() }
    }
}

/// A live server listening on `127.0.0.1`. Dropping it stops the listener and instrument processes.
pub struct RunningServer {
    pub app: Arc<App>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    link: JoinHandle<()>,
}

impl RunningServer {
    pub async fn start(options: Options) -> Result<Self, String> {
        let home = options.resolve_home()?;
        let config = Config::open(home.join("config.yaml")).map_err(|e| e.to_string())?;
        let paths = options.resolve_plugins()?;
        let port = options.port.unwrap_or(config.port());
        // Nobody outside of this computer reaches it.
        let listener = TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| format!("port {port}: {e}"))?;
        let port = listener.local_addr().map_or(port, |a| a.port());
        let sounds = Sounds::open(home.join("resources/sounds")).map_err(|e| e.to_string())?;
        let (broker, site, days) = config.link();
        let devices = Devices::open(home.join("devices.json")).map_err(|e| e.to_string())?;
        let link = Link::new(devices, traffic::Traffic::open(home.join("connections.jsonl"), days).map_err(|e| e.to_string())?, broker, site);
        let app = Arc::new(App {
            port,
            home,
            config,
            sounds,
            waiting: Mutex::default(),
            news: broadcast::channel(256).0,
            downloads: Default::default(),
            paths,
            programs: Mutex::default(),
            connections: Mutex::default(),
            next_connection: AtomicU64::new(1),
            awake: Mutex::new(Ok(None)),
            link,
        });
        if let Err(e) = app.follow_keep_awake() {
            eprintln!("the computer may fall asleep: {e}");
        }
        app.scan().await;
        let (stop, mut stopped) = oneshot::channel();
        let task_app = app.clone();
        let link = tokio::spawn(link::keep(app.clone()));
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        tokio::spawn(open(task_app.clone(), stream));
                    }
                }
            }
        });
        Ok(Self { app, stop: Some(stop), task: Some(task), link })
    }

    pub async fn wait(mut self) {
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    pub async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.link.abort();
        self.app.tell(News::Shutdown);
        self.app.stop_all();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.link.abort();
        self.app.tell(News::Shutdown);
        self.app.stop_all();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse_flags_and_optional_psn() {
        let parsed = Options::parse_args(
            ["-psn_0_12345", "--port", "47811", "--home", "/tmp/h", "--plugin", "/tmp/a", "--plugin", "/tmp/b"]
                .into_iter()
                .map(String::from),
            true,
        )
        .unwrap();
        assert_eq!(parsed.port, Some(47811));
        assert_eq!(parsed.home, Some(PathBuf::from("/tmp/h")));
        assert_eq!(parsed.plugins, vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]);

        assert!(Options::parse_args(["-psn_0_12345".to_string()], false).is_err());
        assert!(Options::parse_args(["--port".to_string(), "not-a-port".to_string()], false).is_err());
    }
}
