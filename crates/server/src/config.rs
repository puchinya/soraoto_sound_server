//! The settings: `config.yaml` in the folder of the server, and the sites that may use it.
use crate::shelf::{hex, now, write_whole};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io, path::PathBuf, sync::Mutex};

pub const PORT: u16 = 47810;
const HEAD: &str = "# The settings of soraoto_sound_server. The server writes this file again when a site is allowed or removed.\n";

/// A site that the user allowed. Only the hash of its key is kept.
#[derive(Serialize, Deserialize, Clone)]
pub struct Site {
    pub origin: String,
    pub key_sha256: String,
    /// Milliseconds since 1970.
    pub added: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub port: u16,
    pub sites: Vec<Site>,
}
impl Default for Settings {
    fn default() -> Self {
        Self { port: PORT, sites: Vec::new() }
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
    pub fn sites(&self) -> Vec<Site> {
        self.all.lock().unwrap().sites.clone()
    }
    fn change(&self, f: impl FnOnce(&mut Settings)) -> io::Result<()> {
        let mut all = self.all.lock().unwrap();
        f(&mut all);
        let text = serde_yaml_ng::to_string(&*all).map_err(io::Error::other)?;
        write_whole(&self.file, format!("{HEAD}{text}").as_bytes())?;
        #[cfg(unix)]
        fs::set_permissions(&self.file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        Ok(())
    }
    pub fn knows(&self, origin: &str, key: &str) -> bool {
        let hash = hash(key);
        self.all.lock().unwrap().sites.iter().any(|s| s.origin == origin && s.key_sha256 == hash)
    }
    /// Gives the site a new key. Another browser on this computer keeps its own.
    pub fn allow(&self, origin: &str) -> io::Result<String> {
        let key = random(32);
        self.change(|s| s.sites.push(Site { origin: origin.into(), key_sha256: hash(&key), added: now() }))?;
        Ok(key)
    }
    pub fn revoke(&self, origin: &str) -> io::Result<()> {
        self.change(|s| s.sites.retain(|s| s.origin != origin))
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
        let _ = fs::remove_dir_all(&dir);
    }
}
