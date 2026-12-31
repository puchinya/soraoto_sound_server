//! The settings: `config.yaml` in the folder of the server, and the sites that may use it.
use crate::shelf::{hex, now, write_whole};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io, path::PathBuf, sync::Mutex};

pub const PORT: u16 = 47810;
/// Where a server in development goes instead of to the broker and the site of the settings.
const DEVELOPMENT: (&str, &str) = ("wss://linkdev.soraoto.app", "https://dev.soraoto.app/");
const HEAD: &str = "# The settings of soraoto_sound_server. The server writes this file again when a setting changes and when a site is allowed or removed.\n";

/// A browser that the user allowed to use the server from a site. Only the hash of its key is kept.
#[derive(Serialize, Deserialize, Clone)]
pub struct Site {
    #[serde(default = "id")]
    pub id: String,
    pub origin: String,
    pub key_sha256: String,
    /// Milliseconds since 1970.
    pub added: u64,
    /// When it came in the last time.
    #[serde(default)]
    pub used: u64,
}
/// The language of the screens. `Auto` is that of the computer.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Auto,
    Ja,
    En,
}
#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub port: u16,
    pub language: Language,
    /// Whether browsers on this computer come in (WebSocket), and devices elsewhere (WebRTC).
    pub websocket: bool,
    pub webrtc: bool,
    /// The computer does not fall asleep by itself while the server runs.
    pub keep_awake: bool,
    /// Scans and exposes installed VST3 plugins (off by default).
    pub vst3: bool,
    /// Scans and exposes installed Audio Unit (AU) plugins on macOS (off by default; inactive on other OSes).
    pub au: bool,
    /// The broker between a device elsewhere and this server, and the site that the QR code opens.
    pub broker: String,
    pub site: String,
    /// The broker and the site for development are used instead of those two.
    pub development: bool,
    /// How long the record of each connection of a device stays.
    pub record_days: u64,
    /// Devices at once.
    pub devices: usize,
    /// The sound that one device may have in memory, in MB.
    pub sound_memory_mb: u64,
    pub sites: Vec<Site>,
}
impl Default for Settings {
    fn default() -> Self {
        Self { port: PORT, language: Language::Auto, websocket: true, webrtc: false, keep_awake: false, vst3: false, au: false, broker: "wss://link.soraoto.app".into(), site: "https://soraoto.app/".into(), development: false, record_days: 90, devices: 2, sound_memory_mb: 500, sites: Vec::new() }
    }
}
/// The most devices at once, and the least sound for each of them.
pub const MOST_DEVICES: usize = 5;
pub const LEAST_MEMORY: u64 = 200;
/// How much sound in MB each of so many devices may have, when this computer has `memory` bytes. The sites on it are
/// one more, and half of the memory stays for everything else.
fn most_memory(memory: u64, devices: usize) -> u64 {
    (memory / 2 / (devices as u64 + 1) / 1_000_000).max(LEAST_MEMORY)
}
impl Settings {
    /// The nearest that is possible.
    fn fit(&mut self) {
        self.devices = self.devices.clamp(1, MOST_DEVICES);
        self.sound_memory_mb = self.sound_memory_mb.clamp(LEAST_MEMORY, most_memory(crate::memory(), self.devices));
    }
}
pub struct Config {
    file: PathBuf,
    all: Mutex<Settings>,
}
pub fn random(bytes: usize) -> String {
    let mut b = vec![0; bytes];
    getrandom::fill(&mut b).expect("random numbers of the system");
    hex(&b)
}
fn id() -> String {
    random(16)
}
fn hash(key: &str) -> String {
    hex(&Sha256::digest(key))
}
impl Config {
    pub fn open(file: PathBuf) -> io::Result<Self> {
        let all = match fs::read_to_string(&file) {
            // An empty file has the usual settings.
            Ok(t) if t.lines().all(|l| l.trim().is_empty() || l.starts_with('#')) => Settings::default(),
            Ok(t) => serde_yaml_ng::from_str(&t).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", file.display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e),
        };
        let config = Self { file, all: Mutex::new(all) };
        config.change(|_| ())?;
        Ok(config)
    }
    pub fn port(&self) -> u16 {
        self.all.lock().unwrap().port
    }
    pub fn set_port(&self, port: u16) -> io::Result<()> {
        self.change(|s| s.port = port)
    }
    pub fn language(&self) -> Language {
        self.all.lock().unwrap().language
    }
    pub fn set_language(&self, language: Language) -> io::Result<()> {
        self.change(|s| s.language = language)
    }
    pub fn websocket(&self) -> bool {
        self.all.lock().unwrap().websocket
    }
    pub fn set_websocket(&self, on: bool) -> io::Result<()> {
        self.change(|s| s.websocket = on)
    }
    pub fn webrtc(&self) -> bool {
        self.all.lock().unwrap().webrtc
    }
    pub fn set_webrtc(&self, on: bool) -> io::Result<()> {
        self.change(|s| s.webrtc = on)
    }
    pub fn keep_awake(&self) -> bool {
        self.all.lock().unwrap().keep_awake
    }
    pub fn set_keep_awake(&self, on: bool) -> io::Result<()> {
        self.change(|s| s.keep_awake = on)
    }
    pub fn vst3(&self) -> bool {
        self.all.lock().unwrap().vst3
    }
    pub fn set_vst3(&self, on: bool) -> io::Result<()> {
        self.change(|s| s.vst3 = on)
    }
    /// Whether Audio Unit (AU) scanning is active. Always `false` outside macOS.
    pub fn au(&self) -> bool {
        cfg!(target_os = "macos") && self.all.lock().unwrap().au
    }
    pub fn set_au(&self, on: bool) -> io::Result<()> {
        self.change(|s| s.au = on)
    }
    /// The address of the broker, that of the site, and the days that records stay.
    pub fn link(&self) -> (String, String, u64) {
        let all = self.all.lock().unwrap();
        let (broker, site) = if all.development { DEVELOPMENT } else { (&*all.broker, &*all.site) };
        (broker.into(), site.into(), all.record_days)
    }
    pub fn development(&self) -> bool {
        self.all.lock().unwrap().development
    }
    pub fn set_development(&self, on: bool) -> io::Result<()> {
        self.change(|s| s.development = on)
    }
    pub fn devices(&self) -> usize {
        self.all.lock().unwrap().devices
    }
    /// The sound of one device in MB, and the most that it can be.
    pub fn sound_memory(&self) -> (u64, u64) {
        let all = self.all.lock().unwrap();
        (all.sound_memory_mb, most_memory(crate::memory(), all.devices))
    }
    pub fn set_devices(&self, devices: usize) -> io::Result<()> {
        self.change(|s| s.devices = devices)
    }
    pub fn set_sound_memory(&self, mb: u64) -> io::Result<()> {
        self.change(|s| s.sound_memory_mb = mb)
    }
    pub fn sites(&self) -> Vec<Site> {
        self.all.lock().unwrap().sites.clone()
    }
    fn change(&self, f: impl FnOnce(&mut Settings)) -> io::Result<()> {
        let mut all = self.all.lock().unwrap();
        f(&mut all);
        all.fit();
        let text = serde_yaml_ng::to_string(&*all).map_err(io::Error::other)?;
        write_whole(&self.file, format!("{HEAD}{text}").as_bytes())?;
        #[cfg(unix)]
        fs::set_permissions(&self.file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        Ok(())
    }
    /// The ID of a site that comes in, when the user has allowed it with this key.
    pub fn enter(&self, origin: &str, key: &str) -> Option<String> {
        let hash = hash(key);
        let id = self.sites().into_iter().find(|s| s.origin == origin && s.key_sha256 == hash)?.id;
        // It may come in even if nobody can note when.
        let _ = self.change(|s| s.sites.iter_mut().filter(|s| s.id == id).for_each(|s| s.used = now()));
        Some(id)
    }
    /// Gives the site an ID and a new key. Another browser on this computer keeps its own.
    pub fn allow(&self, origin: &str) -> io::Result<(String, String)> {
        let (id, key, now) = (id(), random(32), now());
        self.change(|s| s.sites.push(Site { id: id.clone(), origin: origin.into(), key_sha256: hash(&key), added: now, used: now }))?;
        Ok((id, key))
    }
    pub fn revoke(&self, id: &str) -> io::Result<()> {
        self.change(|s| s.sites.retain(|s| s.id != id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_port_persists_to_config_yaml_and_preserves_sites() {
        let dir = std::env::temp_dir().join(format!("soraoto_config_test_{}", random(8)));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.yaml");
        let cfg = Config::open(file.clone()).unwrap();
        assert_eq!(cfg.port(), PORT);
        cfg.allow("https://example.com").unwrap();
        cfg.set_port(47811).unwrap();
        assert_eq!(cfg.port(), 47811);

        let reloaded = Config::open(file).unwrap();
        assert_eq!(reloaded.port(), 47811);
        assert_eq!(reloaded.sites().len(), 1);
        assert_eq!(reloaded.sites()[0].origin, "https://example.com");
        assert_eq!(reloaded.sites()[0].id, cfg.sites()[0].id);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbers_that_are_not_possible_become_the_nearest() {
        assert_eq!((most_memory(16 << 30, 2), most_memory(16 << 30, 5), most_memory(2 << 30, 5)), (2863, 1431, 200));
        let file = std::env::temp_dir().join(format!("soraoto_config_test_{}.yaml", random(8)));
        fs::write(&file, "devices: 9\nsound_memory_mb: 5\n").unwrap();
        let config = Config::open(file.clone()).unwrap();
        assert!(config.devices() == 5 && config.sound_memory().0 == 200);
        config.set_devices(0).unwrap();
        config.set_sound_memory(u64::MAX).unwrap();
        let again = Config::open(file.clone()).unwrap();
        let (now, most) = again.sound_memory();
        assert!(again.devices() == 1 && now == most);
        // More devices leave less for each.
        again.set_devices(5).unwrap();
        assert!(again.sound_memory().0 == again.sound_memory().1 && again.sound_memory().1 <= most);
        let _ = fs::remove_file(&file);
    }
    #[test]
    fn development_goes_elsewhere_and_back() {
        let file = std::env::temp_dir().join(format!("soraoto_config_test_{}.yaml", random(8)));
        fs::write(&file, "broker: wss://mine.example\n").unwrap();
        let of = |c: &Config| (c.link().0, c.link().1);
        let mine = ("wss://mine.example".to_string(), "https://soraoto.app/".to_string());
        let config = Config::open(file.clone()).unwrap();
        assert!(!config.development() && of(&config) == mine);
        config.set_development(true).unwrap();
        let again = Config::open(file.clone()).unwrap();
        assert!(again.development() && of(&again) == ("wss://linkdev.soraoto.app".into(), "https://dev.soraoto.app/".into()));
        again.set_development(false).unwrap();
        assert!(of(&Config::open(file.clone()).unwrap()) == mine);
        let _ = fs::remove_file(&file);
    }

    #[test]
    fn a_site_without_an_id_gets_one_that_stays() {
        let file = std::env::temp_dir().join(format!("soraoto_config_test_{}.yaml", random(8)));
        fs::write(&file, format!("port: 47810\nsites:\n- origin: https://example.com\n  key_sha256: {}\n  added: 5\n", hash("k"))).unwrap();
        let first = Config::open(file.clone()).unwrap();
        let id = first.enter("https://example.com", "k").unwrap();
        assert!(first.enter("https://example.com", "other").is_none() && first.enter("https://other.example", "k").is_none());
        let again = Config::open(file.clone()).unwrap();
        assert!(id.len() == 32 && again.sites()[0].id == id && again.sites()[0].used > 5);
        again.revoke(&id).unwrap();
        assert!(again.sites().is_empty());
        let _ = fs::remove_file(&file);
    }

    #[test]
    fn only_websocket_is_on_at_first() {
        let file = std::env::temp_dir().join(format!("soraoto_config_test_{}.yaml", random(8)));
        // A file of an older version does not have them.
        fs::write(&file, "port: 47810\n").unwrap();
        let config = Config::open(file.clone()).unwrap();
        assert!(config.websocket() && !config.webrtc() && config.language() == Language::Auto);
        config.set_language(Language::En).unwrap();
        config.set_websocket(false).unwrap();
        config.set_webrtc(true).unwrap();
        let again = Config::open(file.clone()).unwrap();
        assert!(!again.websocket() && again.webrtc() && again.language() == Language::En);
        let _ = fs::remove_file(&file);
    }

    #[test]
    fn vst3_and_au_default_off_and_persist() {
        let dir = std::env::temp_dir().join(format!("soraoto_config_vst3_au_{}", random(8)));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.yaml");

        let cfg = Config::open(file.clone()).unwrap();
        assert!(!cfg.vst3());
        assert!(!cfg.au());

        cfg.set_vst3(true).unwrap();
        cfg.set_au(true).unwrap();
        assert!(cfg.vst3());
        assert_eq!(cfg.au(), cfg!(target_os = "macos"));

        let reloaded = Config::open(file.clone()).unwrap();
        assert!(reloaded.vst3());
        assert_eq!(reloaded.au(), cfg!(target_os = "macos"));

        // `deny_unknown_fields` must accept `au: true` even when moved across OSes.
        let yaml = fs::read_to_string(&file).unwrap();
        assert!(yaml.contains("vst3: true"));
        assert!(yaml.contains("au: true"));

        reloaded.set_vst3(false).unwrap();
        reloaded.set_au(false).unwrap();
        assert!(!reloaded.vst3());
        assert!(!reloaded.au());
        let _ = fs::remove_dir_all(&dir);
    }
}
