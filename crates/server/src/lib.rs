//! A server on this computer that lets the Web Player of soraotoDSL use its instruments.
mod awake;
pub mod catalog;
pub mod config;
pub mod devices;
mod door;
mod download;
mod line;
mod live;
pub mod link;
mod opus;
mod program;
mod rtc;
#[doc(hidden)]
pub mod seal;
mod shelf;
pub mod sounds;
pub mod traffic;
mod zip;

use awake::Awake;
use catalog::{PluginFormat, ScanCache};
use config::Config;
use devices::Devices;
use door::Waiting;
use link::{Link, LinkInfo};
use program::{DEFAULT_IDLE_TIMEOUT, DynamicProgramSpec, Program};
use protocol::{Failure, Value, map};
use sha2::{Digest, Sha256};
use sounds::Sounds;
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
pub const USAGE: &str = "SoraotoSoundServer [--port NUMBER] [--home FOLDER] [--plugin PROGRAM]...";

/// Startup options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub port: Option<u16>,
    pub home: Option<PathBuf>,
    pub plugins: Vec<PathBuf>,
    /// Override dynamic VST3 host binary path (defaults to `soraoto-vst3` beside current exe).
    pub vst3_host: Option<PathBuf>,
    /// Override dynamic AU host binary path on macOS (defaults to `soraoto-au` beside current exe).
    pub au_host: Option<PathBuf>,
    /// Idle spin-down timeout for dynamic plugin child processes (defaults to 60s).
    pub idle_timeout: Option<Duration>,
}

impl Options {
    pub fn parse_args<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(a) = args.next() {
            // The Finder of macOS may add it.
            if a.starts_with("-psn_") {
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

/// The bytes of memory of this computer.
pub fn memory() -> u64 {
    #[cfg(unix)]
    // SAFETY: it only reads two numbers of the system.
    let all = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) as i64 * libc::sysconf(libc::_SC_PAGESIZE) as i64 };
    #[cfg(windows)]
    let all = {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: it is a plain struct of numbers, and its first field says how large it is.
        let mut s: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        s.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut s) } == 0 { 0 } else { s.ullTotalPhys as i64 }
    };
    all.max(0) as u64
}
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
    /// Nobody may come over a WebSocket any more, or no device over WebRTC.
    WebSocketOff,
    WebRtcOff,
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
    pub language: config::Language,
    pub websocket: bool,
    pub webrtc: bool,
    /// The setting, and why the system does not follow it.
    pub keep_awake: bool,
    /// Whether the broker and the site for development are used.
    pub development: bool,
    /// Devices at once, the sound of each in MB, and the most that it can be.
    pub devices: usize,
    pub sound_memory: (u64, u64),
    pub awake_error: Option<String>,
    pub vst3: bool,
    pub au: bool,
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

struct ProgramEntry {
    format: PluginFormat,
    path: PathBuf,
    program: Result<Arc<Program>, String>,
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
    vst3_host: Option<PathBuf>,
    au_host: Option<PathBuf>,
    idle_timeout: Duration,
    scan_lock: tokio::sync::Mutex<()>,
    scan_cache: Arc<Mutex<ScanCache>>,
    /// Each program, or why it cannot be used.
    programs: Mutex<Vec<ProgramEntry>>,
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
        self.programs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e.program.as_ref().ok())
            .find(|p| p.id == id)
            .cloned()
            .ok_or_else(|| shelf::invalid(format!("the server has no plugin {id}")))
    }

    fn cache_path(&self) -> PathBuf {
        self.home.join("resources").join(catalog::CACHE_FILE)
    }

    fn host_override(&self, format: PluginFormat) -> Option<&std::path::Path> {
        match format {
            PluginFormat::Vst3 => self.vst3_host.as_deref(),
            PluginFormat::Au => self.au_host.as_deref(),
            PluginFormat::Builtin => None,
        }
    }

    fn format_enabled(&self, format: PluginFormat) -> bool {
        match format {
            PluginFormat::Builtin => true,
            PluginFormat::Vst3 => self.config.vst3(),
            PluginFormat::Au => self.config.au(),
        }
    }

    /// Scans builtin programs that did not work before and any enabled dynamic formats (VST3 / AU).
    pub async fn scan(&self) {
        self.scan_inner(false).await;
    }

    /// Explicit user/client rescan: retries previously blacklisted bundles as well.
    pub async fn rescan(&self) {
        self.scan_inner(true).await;
    }

    async fn scan_inner(&self, force: bool) {
        let _guard = self.scan_lock.lock().await;
        self.scan_builtins_locked().await;
        for format in [PluginFormat::Au, PluginFormat::Vst3] {
            self.sync_dynamic_format_locked(format, force).await;
        }
        self.tell(News::Plugins);
    }

    async fn scan_builtins_locked(&self) {
        for path in &self.paths {
            if self
                .programs
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.format == PluginFormat::Builtin && &e.path == path && e.program.is_ok())
            {
                continue;
            }
            let news = self.news.clone();
            let mut made = Program::open(path, &self.home.join("resources/plugins"), move || drop(news.send(News::Plugins)))
                .await
                .map(Arc::new);
            let mut all = self.programs.lock().unwrap();
            if let Ok(p) = &made
                && all.iter().any(|e| e.program.as_ref().is_ok_and(|q| q.id == p.id))
            {
                made = Err(format!("{} is there already", p.id));
            }
            all.retain(|e| !(e.format == PluginFormat::Builtin && &e.path == path));
            all.push(ProgramEntry { format: PluginFormat::Builtin, path: path.clone(), program: made });
        }
    }

    fn remove_dynamic_format_locked(&self, format: PluginFormat) {
        let removed: Vec<Arc<Program>> = {
            let mut all = self.programs.lock().unwrap();
            let mut to_stop = Vec::new();
            all.retain(|e| {
                if e.format == format {
                    if let Ok(p) = &e.program {
                        to_stop.push(p.clone());
                    }
                    false
                } else {
                    true
                }
            });
            to_stop
        };
        for p in removed {
            p.stop();
        }
    }

    async fn sync_dynamic_format_locked(&self, format: PluginFormat, force: bool) {
        if !self.format_enabled(format) {
            self.remove_dynamic_format_locked(format);
            return;
        }
        let Some(host_path) = catalog::resolve_host_binary(format, self.host_override(format)) else {
            self.remove_dynamic_format_locked(format);
            return;
        };
        if !host_path.exists() {
            self.remove_dynamic_format_locked(format);
            return;
        }
        let cache_path = self.cache_path();
        let outcome = match catalog::scan_host(format, &host_path, &cache_path, force).await {
            Ok(outcome) => outcome,
            Err(err) => {
                self.remove_dynamic_format_locked(format);
                self.programs.lock().unwrap().push(ProgramEntry {
                    format,
                    path: host_path,
                    program: Err(err),
                });
                return;
            }
        };

        let cached_map = {
            let mut cache = self.scan_cache.lock().unwrap();
            cache.merge_scan(format, &outcome.plugins, outcome.blacklist);
            if let Err(e) = cache.save(&cache_path) {
                eprintln!("{}: {e}", cache_path.display());
            }
            cache.entries.clone()
        };

        let existing: std::collections::HashMap<String, Arc<Program>> = {
            let all = self.programs.lock().unwrap();
            all.iter()
                .filter(|e| e.format == format)
                .filter_map(|e| e.program.as_ref().ok().map(|p| (p.id.clone(), p.clone())))
                .collect()
        };
        let other_ids: std::collections::HashSet<String> = {
            let all = self.programs.lock().unwrap();
            all.iter()
                .filter(|e| e.format != format)
                .filter_map(|e| e.program.as_ref().ok().map(|p| p.id.clone()))
                .collect()
        };

        let homes = self.home.join("resources/plugins");
        let mut next_entries: Vec<ProgramEntry> = Vec::with_capacity(outcome.plugins.len());
        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

        for scanned in outcome.plugins {
            if other_ids.contains(&scanned.id) || !seen_ids.insert(scanned.id.clone()) {
                continue;
            }
            if let Some(prev) = existing.get(&scanned.id)
                && prev.path() == host_path
            {
                next_entries.push(ProgramEntry { format, path: host_path.clone(), program: Ok(prev.clone()) });
                continue;
            }

            let cached = cached_map.get(&scanned.id).cloned().unwrap_or_else(|| scanned.to_cached(format));
            let (descriptor, descriptor_bytes, detailed) = if scanned.detailed
                && let Some(raw) = &scanned.descriptor_bytes
                && let Ok(val) = Value::decode(raw)
            {
                (val, raw.clone(), true)
            } else if let Some(hex_desc) = &cached.detailed_descriptor
                && let Some(raw) = catalog::unhex(hex_desc)
                && let Ok(val) = Value::decode(&raw)
            {
                (val, raw, true)
            } else if let Some(raw) = &scanned.descriptor_bytes
                && let Ok(val) = Value::decode(raw)
            {
                (val, raw.clone(), false)
            } else {
                let val = catalog::lightweight_descriptor(&cached);
                let raw = val.encode();
                (val, raw, false)
            };

            let (archive, archive_loaded, archive_sha256) = match scanned.archive {
                Some(bytes) => {
                    let sha = shelf::hex(&Sha256::digest(&bytes));
                    (bytes, true, sha)
                }
                None => {
                    let sha = cached.archive_sha256.clone().unwrap_or_else(|| shelf::hex(&Sha256::digest([])));
                    (Vec::new(), false, sha)
                }
            };

            let news = self.news.clone();
            let cache_arc = self.scan_cache.clone();
            let cache_file = cache_path.clone();
            let spec = DynamicProgramSpec {
                format,
                id: scanned.id,
                path: host_path.clone(),
                args: scanned.args,
                descriptor,
                descriptor_bytes,
                archive,
                archive_sha256,
                detailed,
                archive_loaded,
                idle_timeout: Some(self.idle_timeout),
            };
            let made = Program::open_dynamic(
                spec,
                &homes,
                move || drop(news.send(News::Plugins)),
                move |id, desc_bytes, sha| {
                    let mut cache = cache_arc.lock().unwrap();
                    if cache.record_detailed(id, desc_bytes, sha) {
                        let _ = cache.save(&cache_file);
                    }
                },
            )
            .map(Arc::new);
            next_entries.push(ProgramEntry { format, path: host_path.clone(), program: made });
        }

        let to_stop: Vec<Arc<Program>> = existing
            .into_iter()
            .filter(|(id, _)| !seen_ids.contains(id))
            .map(|(_, p)| p)
            .collect();
        {
            let mut all = self.programs.lock().unwrap();
            all.retain(|e| e.format != format);
            all.extend(next_entries);
        }
        for p in to_stop {
            p.stop();
        }
    }

    pub async fn set_vst3(&self, on: bool) -> Result<(), String> {
        self.config.set_vst3(on).map_err(|e| e.to_string())?;
        let _guard = self.scan_lock.lock().await;
        self.sync_dynamic_format_locked(PluginFormat::Vst3, false).await;
        self.tell(News::Plugins);
        Ok(())
    }

    pub async fn set_au(&self, on: bool) -> Result<(), String> {
        self.config.set_au(on).map_err(|e| e.to_string())?;
        let _guard = self.scan_lock.lock().await;
        self.sync_dynamic_format_locked(PluginFormat::Au, false).await;
        self.tell(News::Plugins);
        Ok(())
    }

    pub fn list(&self) -> Value {
        let all = self.programs.lock().unwrap();
        let plugins = all.iter().map(|e| match &e.program {
            Ok(p) => {
                let (state, reason) = p.state();
                let meta = p.meta();
                let name = meta.descriptor.get("name").text().unwrap_or_default().to_string();
                map! { "id" => p.id.as_str(), "name" => name, "state" => state, "reason" => reason, "descriptor" => meta.descriptor_bytes, "archive_sha256" => meta.archive_sha256 }
            }
            Err(err) => map! { "id" => Value::Null, "name" => e.path.file_name().unwrap_or_default().to_string_lossy().into_owned(), "state" => "broken", "reason" => err.as_str() },
        });
        map! { "plugins" => plugins.collect::<Vec<_>>() }
    }

    pub fn plugins(&self) -> Vec<PluginInfo> {
        let all = self.programs.lock().unwrap();
        all.iter()
            .map(|e| match &e.program {
                Ok(p) => {
                    let (state, reason) = p.state();
                    PluginInfo { id: Some(p.id.clone()), name: p.text("name"), version: p.text("version"), state: state.to_string(), reason, path: e.path.clone() }
                }
                Err(err) => PluginInfo { id: None, name: e.path.file_name().unwrap_or_default().to_string_lossy().into_owned(), version: String::new(), state: "broken".to_string(), reason: err.clone(), path: e.path.clone() },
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
        self.sounds.forget(id);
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

    /// Answers the site that waits for the user. False when nobody waits any more.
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

    /// Takes effect at once. Off also ends the lines that are there, and refuses the site that waits.
    pub fn set_websocket(&self, on: bool) -> Result<(), String> {
        self.config.set_websocket(on).map_err(|e| e.to_string())?;
        if !on {
            self.tell(News::WebSocketOff);
            self.answer_waiting(false);
        }
        Ok(())
    }
    /// The same for devices. Those that the user allowed stay allowed.
    pub fn set_webrtc(&self, on: bool) -> Result<(), String> {
        self.config.set_webrtc(on).map_err(|e| e.to_string())?;
        if !on {
            self.tell(News::WebRtcOff);
        }
        self.link.switch(self, on);
        Ok(())
    }

    /// The devices that are here stay.
    pub fn set_devices(&self, devices: usize) -> Result<(), String> {
        self.config.set_devices(devices).map_err(|e| e.to_string())?;
        self.limit_sounds();
        Ok(())
    }
    pub fn set_sound_memory(&self, mb: u64) -> Result<(), String> {
        self.config.set_sound_memory(mb).map_err(|e| e.to_string())?;
        self.limit_sounds();
        Ok(())
    }
    fn limit_sounds(&self) {
        self.sounds.limit(self.sound_bytes());
        self.tell(News::Link);
    }
    /// The bytes of sound that one device may have.
    pub fn sound_bytes(&self) -> u64 {
        self.config.sound_memory().0 * 1_000_000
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
        let programs: Vec<Arc<Program>> = self.programs.lock().unwrap().iter().filter_map(|e| e.program.as_ref().ok().cloned()).collect();
        for p in programs {
            p.stop();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let waiting = self.waiting.lock().unwrap().as_ref().filter(|w| !w.done.is_closed()).map(|w| WaitingInfo {
            origin: w.origin.clone(),
            code: w.code.clone(),
        });
        let connections = self.connections.lock().unwrap().iter().map(|(_, origin)| origin.clone()).collect();
        let mut sites: Vec<SiteInfo> = Vec::new();
        for s in self.config.sites() {
            if sites.iter().all(|existing| existing.origin != s.origin) {
                sites.push(SiteInfo { origin: s.origin, added: s.added });
            }
        }
        Snapshot {
            port: self.port,
            home: self.home.clone(),
            connections,
            waiting,
            plugins: self.plugins(),
            sites,
            language: self.config.language(),
            websocket: self.config.websocket(),
            webrtc: self.config.webrtc(),
            keep_awake: self.config.keep_awake(),
            development: self.config.development(),
            devices: self.config.devices(),
            sound_memory: self.config.sound_memory(),
            awake_error: self.awake.lock().unwrap().as_ref().err().cloned(),
            vst3: self.config.vst3(),
            au: self.config.au(),
            link: self.link.info(),
        }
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
        let (broker, site, days) = config.link();
        let devices = Devices::open(home.join("devices.json")).map_err(|e| e.to_string())?;
        let link = Link::new(devices, traffic::Traffic::open(home.join("connections.jsonl"), days).map_err(|e| e.to_string())?, broker, site, config.webrtc());
        let scan_cache = Arc::new(Mutex::new(ScanCache::open(&home.join("resources").join(catalog::CACHE_FILE))));
        let app = Arc::new(App {
            port,
            home,
            config,
            sounds: Sounds::default(),
            waiting: Mutex::default(),
            news: broadcast::channel(256).0,
            downloads: Default::default(),
            paths,
            vst3_host: options.vst3_host,
            au_host: options.au_host,
            idle_timeout: options.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT),
            scan_lock: tokio::sync::Mutex::new(()),
            scan_cache,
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
        self.app.link.wait_drained(Duration::from_secs(2)).await;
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
    // The port stays taken, so that a second server cannot start beside this one.
    if !app.config.websocket() {
        return;
    }
    let _ = s.set_nodelay(true);
    let Ok(Some(r)) = timeout(Duration::from_secs(10), door::read(&mut s)).await else { return };
    if !r.is_here(app.port) {
        return door::refuse(&mut s, "403 Forbidden").await;
    }
    match r.path.as_str() {
        "/v1" => {
            let site = r.header("origin").filter(|o| o.starts_with("https://") || o.starts_with("http://")).map(str::to_string);
            let is_socket = r.method == "GET" && r.header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket")) && r.header("sec-websocket-version") == Some("13");
            let (Some(origin), true, Some(key)) = (site, is_socket, r.header("sec-websocket-key")) else { return door::refuse(&mut s, "403 Forbidden").await };
            let head = format!("HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {}\r\n\r\n", derive_accept_key(key.as_bytes()));
            if s.write_all(head.as_bytes()).await.is_ok() {
                line::serve(app, s, origin).await;
            }
        }
        _ => door::refuse(&mut s, "404 Not Found").await,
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
        )
        .unwrap();
        assert_eq!(parsed.port, Some(47811));
        assert_eq!(parsed.home, Some(PathBuf::from("/tmp/h")));
        assert_eq!(parsed.plugins, vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]);

        assert!(Options::parse_args(["--unknown".to_string()]).is_err());
        assert!(Options::parse_args(["--port".to_string(), "not-a-port".to_string()]).is_err());
    }
}
