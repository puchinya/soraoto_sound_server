//! Dynamic plugin catalog: canonical ID validation, host scanning (`--scan`), lightweight descriptors, and persistent scan cache.
use crate::shelf::{hex, write_whole};
use protocol::{Value, map};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

pub const CACHE_FILE: &str = "plugin-scan-cache.json";
const CACHE_SCHEMA: u32 = 9;
const SCAN_TIMEOUT: Duration = Duration::from_secs(60);

/// Format of a plugin hosted by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginFormat {
    Builtin,
    Vst3,
    Au,
}

impl PluginFormat {
    pub fn host_binary_name(self) -> Option<&'static str> {
        match self {
            Self::Builtin => None,
            Self::Vst3 => Some("soraoto-vst3"),
            Self::Au => Some("soraoto-au"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Vst3 => "vst3",
            Self::Au => "au",
        }
    }
}

/// General plugin ID syntax shared with `soraoto_dsl` §24.3 / §70.1 and filesystem paths.
pub fn valid_base_id(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('.') && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a canonical plugin ID for the given format.
///
/// - Builtin: `[A-Za-z0-9._-]+`, not starting with `.`.
/// - VST3: `vst.<32 lowercase hex>` (16-byte TUID).
/// - AU: `au.<type>.<8 lowercase hex>.<8 lowercase hex>` (FourCharCode type + hex subtype & manufacturer).
pub fn valid_id(format: PluginFormat, id: &str) -> bool {
    if !valid_base_id(id) {
        return false;
    }
    match format {
        PluginFormat::Builtin => true,
        PluginFormat::Vst3 => id.strip_prefix("vst.").is_some_and(|h| is_lower_hex(h, 32)),
        PluginFormat::Au => {
            let Some(rest) = id.strip_prefix("au.") else { return false };
            let mut parts = rest.split('.');
            let (Some(ty), Some(sub), Some(mfr), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
                return false;
            };
            let valid_type = (ty.len() == 4 && ty.bytes().all(|b| b.is_ascii_alphanumeric())) || is_lower_hex(ty, 8);
            valid_type && is_lower_hex(sub, 8) && is_lower_hex(mfr, 8)
        }
    }
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn default_kind() -> String {
    "instrument".to_string()
}

/// Cached metadata of one discovered dynamic plugin.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedPlugin {
    pub format: PluginFormat,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub version: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub bundle_path: Option<String>,
    #[serde(default)]
    pub mtime: u64,
    #[serde(default)]
    pub size: u64,
    /// Hex-encoded CBOR of the full `PluginDescriptorV1`, populated lazily on first use.
    #[serde(default)]
    pub detailed_descriptor: Option<String>,
    #[serde(default)]
    pub archive_sha256: Option<String>,
}

/// A plugin bundle that crashed or timed out during probing.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlacklistEntry {
    pub format: PluginFormat,
    pub path: String,
    #[serde(default)]
    pub mtime: u64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub reason: String,
}

/// Persistent scan cache saved at `<home>/resources/plugin-scan-cache.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanCache {
    pub schema: u32,
    #[serde(default)]
    pub entries: BTreeMap<String, CachedPlugin>,
    #[serde(default)]
    pub blacklist: Vec<BlacklistEntry>,
}

impl Default for ScanCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanCache {
    pub fn new() -> Self {
        Self { schema: CACHE_SCHEMA, entries: BTreeMap::new(), blacklist: Vec::new() }
    }

    pub fn open(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::new();
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(cache) if cache.schema == CACHE_SCHEMA => cache,
            _ => Self::new(),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        write_whole(path, &body)
    }

    /// Merges fresh scan output for `format` while preserving cached `detailed_descriptor` for unchanged entries.
    pub fn merge_scan(&mut self, format: PluginFormat, scanned: &[ScannedPlugin], blacklist: Vec<BlacklistEntry>) {
        let mut previous: BTreeMap<String, CachedPlugin> = BTreeMap::new();
        self.entries.retain(|id, entry| {
            if entry.format == format {
                previous.insert(id.clone(), entry.clone());
                false
            } else {
                true
            }
        });

        for item in scanned {
            let mut cached = item.to_cached(format);
            if cached.detailed_descriptor.is_none()
                && let Some(old) = previous.get(&item.id)
                && old.bundle_path == cached.bundle_path
                && old.mtime == cached.mtime
                && old.size == cached.size
                && old.version == cached.version
            {
                cached.detailed_descriptor = old.detailed_descriptor.clone();
                cached.archive_sha256 = old.archive_sha256.clone();
            }
            self.entries.insert(item.id.clone(), cached);
        }

        self.blacklist.retain(|b| b.format != format);
        self.blacklist.extend(blacklist);
    }

    /// Persists a lazily discovered full `PluginDescriptorV1` and its archive hash.
    pub fn record_detailed(&mut self, id: &str, descriptor_bytes: &[u8], archive_sha256: &str) -> bool {
        let Some(entry) = self.entries.get_mut(id) else {
            return false;
        };
        entry.detailed_descriptor = Some(hex(descriptor_bytes));
        entry.archive_sha256 = Some(archive_sha256.to_string());
        true
    }
}

/// Synthesizes a compact `PluginDescriptorV1` for an unstarted dynamic plugin so `LIST_PLUGINS` stays small over WebRTC
/// while still satisfying `soraoto_dsl` `checkLicenses` and `checkRenderer`.
pub fn lightweight_descriptor(entry: &CachedPlugin) -> Value {
    let kind = if entry.kind.is_empty() { "instrument" } else { entry.kind.as_str() };
    let format_label = match entry.format {
        PluginFormat::Au => "Audio Unit (AU)",
        PluginFormat::Vst3 => "VST3",
        PluginFormat::Builtin => "local",
    };
    let license_text = if entry.vendor.is_empty() {
        format!(
            "{} is a locally installed {} plugin on this computer. Its use is governed by the license terms provided by its vendor.",
            entry.name, format_label
        )
    } else {
        format!(
            "{} by {} is a locally installed {} plugin on this computer. Its use is governed by the license terms provided by its vendor.",
            entry.name, entry.vendor, format_label
        )
    };
    let copyright = if entry.vendor.is_empty() { entry.name.as_str() } else { entry.vendor.as_str() };
    map! {
        "abi_major" => 1u32,
        "abi_minor" => 0u32,
        "id" => entry.id.as_str(),
        "name" => entry.name.as_str(),
        "vendor" => entry.vendor.as_str(),
        "version" => entry.version.as_str(),
        "license" => map! {
            "copyright" => copyright,
            "license" => "LicenseRef-local-plugin",
            "text" => license_text.as_str(),
        },
        "third_party" => Vec::<Value>::new(),
        "kinds" => vec![Value::from(kind)],
        "units" => vec![map! { "id" => 0u32, "parent_id" => Value::Null, "name" => "Root", "program_list_id" => Value::Null }],
        "audio_buses" => vec![
            map! {
                "id" => 2u32,
                "name" => "Main Out",
                "unit_id" => 0u32,
                "direction" => "output",
                "role" => "main",
                "channels" => 2u32,
                "main" => true,
                "default_active" => true,
                "required" => true,
                "supported_layouts" => vec![map! { "kind" => "speakers", "channels" => vec![Value::from("L"), Value::from("R")] }],
            },
            map! {
                "id" => 3u32,
                "name" => "Rendered",
                "unit_id" => 0u32,
                "direction" => "input",
                "role" => "rendered",
                "default_active" => true,
                "required" => true,
                "supported_layouts" => vec![map! { "kind" => "speakers", "channels" => vec![Value::from("L"), Value::from("R")] }],
            },
        ],
        "event_buses" => vec![map! {
            "id" => 1u32,
            "name" => "Notes",
            "unit_id" => 0u32,
            "direction" => "input",
            "main" => true,
            "dialects" => Vec::<Value>::new(),
        }],
        "io_modes" => vec![Value::from("offline")],
        "process_modes" => vec![Value::from("offline"), Value::from("realtime")],
        "renderer" => map! {
            "bus_id" => 3u32,
            "parameters" => Vec::<Value>::new(),
            "control_hz" => 50u32,
            "timeout_ms" => 30000u32,
            "timeline" => "position",
            "repeatable" => false,
        },
        "factory_presets" => Vec::<Value>::new(),
        "state_targets" => vec![Value::from("song")],
        "commands" => vec![map! { "id" => "open_editor", "name" => "Open Editor", "parameters" => Vec::<Value>::new() }],
        "parameters" => Vec::<Value>::new(),
    }
}

/// One plugin entry returned by `<host> --scan`.
#[derive(Clone, Debug)]
pub struct ScannedPlugin {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub kind: String,
    pub bundle_path: Option<String>,
    pub mtime: u64,
    pub size: u64,
    pub args: Vec<String>,
    pub descriptor_bytes: Option<Vec<u8>>,
    pub archive: Option<Vec<u8>>,
    pub detailed: bool,
}

impl ScannedPlugin {
    pub fn to_cached(&self, format: PluginFormat) -> CachedPlugin {
        let detailed_descriptor = if self.detailed {
            self.descriptor_bytes.as_deref().map(hex)
        } else {
            None
        };
        let archive_sha256 = self.archive.as_deref().map(|a| {
            use sha2::{Digest, Sha256};
            hex(&Sha256::digest(a))
        });
        CachedPlugin {
            format,
            id: self.id.clone(),
            name: self.name.clone(),
            vendor: self.vendor.clone(),
            version: self.version.clone(),
            kind: self.kind.clone(),
            bundle_path: self.bundle_path.clone(),
            mtime: self.mtime,
            size: self.size,
            detailed_descriptor,
            archive_sha256,
        }
    }
}

/// Result of running `<host> --scan`.
#[derive(Clone, Debug, Default)]
pub struct ScanOutcome {
    pub plugins: Vec<ScannedPlugin>,
    pub blacklist: Vec<BlacklistEntry>,
}

/// Resolves the dynamic host binary path for `format`, using an override or looking beside `current_exe()`.
pub fn resolve_host_binary(format: PluginFormat, override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return Some(path.to_path_buf());
    }
    let name = format.host_binary_name()?;
    let own = std::env::current_exe().ok()?;
    Some(own.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
}

/// Executes `<host_path> --scan` and parses the CBOR catalog payload.
pub async fn scan_host(format: PluginFormat, host_path: &Path, cache_path: &Path, force: bool) -> Result<ScanOutcome, String> {
    let fail = |e: String| format!("{}: {e}", host_path.display());
    let mut cmd = Command::new(host_path);
    cmd.arg("--scan")
        .env("SORAOTO_SCAN_CACHE", cache_path)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    if force {
        cmd.arg("--force");
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    let out = timeout(SCAN_TIMEOUT, cmd.output())
        .await
        .map_err(|_| fail("plugin scan timed out".into()))?
        .map_err(|e| fail(e.to_string()))?;
    if !out.status.success() {
        return Err(fail(format!("plugin scan exited with {}", out.status)));
    }

    let root = Value::decode(&out.stdout).map_err(|_| fail("invalid CBOR from --scan".into()))?;
    let mut plugins = Vec::new();
    for item in root.get("plugins").list() {
        let Some(id) = item.get("id").text().map(str::to_string) else { continue };
        if !valid_id(format, &id) {
            eprintln!("{}: skipping plugin with invalid {} id: {id}", host_path.display(), format.as_str());
            continue;
        }
        let name = item.get("name").text().filter(|s| !s.is_empty()).unwrap_or(&id).to_string();
        let vendor = item.get("vendor").text().unwrap_or_default().to_string();
        let version = item.get("version").text().unwrap_or_default().to_string();
        let kind = item.get("kind").text().filter(|s| !s.is_empty()).unwrap_or("instrument").to_string();
        let bundle_path = item.get("bundle_path").text().map(str::to_string);
        let mtime = item.get("mtime").int().and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
        let size = item.get("size").int().and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
        let args: Vec<String> = {
            let explicit: Vec<String> = item.get("args").list().iter().filter_map(|v| v.text().map(str::to_string)).collect();
            if !explicit.is_empty() {
                explicit
            } else {
                let mut a = vec!["--plugin".to_string(), id.clone()];
                if let Some(bundle) = &bundle_path {
                    a.push("--bundle".to_string());
                    a.push(bundle.clone());
                }
                a
            }
        };
        let descriptor_bytes = item.get("descriptor").bytes().map(<[u8]>::to_vec);
        let archive = item.get("archive").bytes().map(<[u8]>::to_vec);
        let detailed = item.get("detailed").bool();
        plugins.push(ScannedPlugin {
            id,
            name,
            vendor,
            version,
            kind,
            bundle_path,
            mtime,
            size,
            args,
            descriptor_bytes,
            archive,
            detailed,
        });
    }

    let mut blacklist = Vec::new();
    for item in root.get("blacklist").list() {
        let Some(path) = item.get("path").text().map(str::to_string) else { continue };
        let mtime = item.get("mtime").int().and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
        let size = item.get("size").int().and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
        let reason = item.get("reason").text().unwrap_or_default().to_string();
        blacklist.push(BlacklistEntry { format, path, mtime, size, reason });
    }

    Ok(ScanOutcome { plugins, blacklist })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::random;

    #[test]
    fn canonical_id_validation_matches_spec() {
        // Builtin
        assert!(valid_id(PluginFormat::Builtin, "voicevox"));
        assert!(valid_id(PluginFormat::Builtin, "tone"));
        assert!(!valid_id(PluginFormat::Builtin, ""));
        assert!(!valid_id(PluginFormat::Builtin, ".hidden"));
        assert!(!valid_id(PluginFormat::Builtin, "a:b"));
        assert!(!valid_id(PluginFormat::Builtin, "a/b"));

        // VST3: vst.<32 lowercase hex>
        assert!(valid_id(PluginFormat::Vst3, "vst.56535456697461766974616c00000000"));
        assert!(!valid_id(PluginFormat::Vst3, "vst.56535456697461766974616C00000000")); // uppercase rejected
        assert!(!valid_id(PluginFormat::Vst3, "vst.1234")); // too short
        assert!(!valid_id(PluginFormat::Vst3, "au.aumu.646c7320.6170706c")); // wrong prefix
        assert!(!valid_id(PluginFormat::Vst3, "vst:56535456697461766974616c00000000")); // colon rejected

        // AU: au.<type>.<8 hex>.<8 hex>
        assert!(valid_id(PluginFormat::Au, "au.aumu.646c7320.6170706c"));
        assert!(valid_id(PluginFormat::Au, "au.aufx.646c7320.6170706c"));
        assert!(!valid_id(PluginFormat::Au, "au.aumu.646C7320.6170706c")); // uppercase rejected
        assert!(!valid_id(PluginFormat::Au, "au.aumu.646c73.6170706c")); // short hex
        assert!(!valid_id(PluginFormat::Au, "au.aumu.646c7320")); // missing mfr
        assert!(!valid_id(PluginFormat::Au, "vst.56535456697461766974616c00000000"));
    }

    #[test]
    fn scan_cache_roundtrip_preserves_detailed_descriptor_and_blacklist() {
        let dir = std::env::temp_dir().join(format!("soraoto_cache_test_{}", random(8)));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(CACHE_FILE);

        let mut cache = ScanCache::open(&file);
        let au_id = "au.aumu.646c7320.6170706c".to_string();
        let vst_id = "vst.56535456697461766974616c00000000".to_string();

        let au_item = ScannedPlugin {
            id: au_id.clone(),
            name: "DLSMusicDevice".into(),
            vendor: "Apple".into(),
            version: "1.0.0".into(),
            kind: "instrument".into(),
            bundle_path: None,
            mtime: 100,
            size: 200,
            args: vec!["--plugin".into(), au_id.clone()],
            descriptor_bytes: None,
            archive: None,
            detailed: false,
        };
        let vst_item = ScannedPlugin {
            id: vst_id.clone(),
            name: "Vital".into(),
            vendor: "Vital Audio".into(),
            version: "1.5.5".into(),
            kind: "instrument".into(),
            bundle_path: Some("/Library/Audio/Plug-Ins/VST3/Vital.vst3".into()),
            mtime: 300,
            size: 400,
            args: vec!["--plugin".into(), vst_id.clone()],
            descriptor_bytes: None,
            archive: None,
            detailed: false,
        };

        cache.merge_scan(PluginFormat::Au, &[au_item.clone()], Vec::new());
        cache.merge_scan(
            PluginFormat::Vst3,
            &[vst_item.clone()],
            vec![BlacklistEntry {
                format: PluginFormat::Vst3,
                path: "/Library/Audio/Plug-Ins/VST3/Broken.vst3".into(),
                mtime: 50,
                size: 60,
                reason: "probe crashed".into(),
            }],
        );
        let full_desc = map! { "id" => au_id.as_str(), "name" => "DLSMusicDevice", "parameters" => vec![map! { "id" => 1u32, "name" => "Gain" }] }.encode();
        assert!(cache.record_detailed(&au_id, &full_desc, "abc123"));
        cache.save(&file).unwrap();

        let mut reloaded = ScanCache::open(&file);
        assert_eq!(reloaded.entries.len(), 2);
        assert_eq!(reloaded.blacklist.len(), 1);
        assert_eq!(unhex(reloaded.entries[&au_id].detailed_descriptor.as_deref().unwrap()).unwrap(), full_desc);

        // Re-scanning AU with unchanged metadata keeps detailed_descriptor and leaves VST3 untouched.
        reloaded.merge_scan(PluginFormat::Au, &[au_item], Vec::new());
        assert_eq!(unhex(reloaded.entries[&au_id].detailed_descriptor.as_deref().unwrap()).unwrap(), full_desc);
        assert!(reloaded.entries.contains_key(&vst_id));
        assert_eq!(reloaded.blacklist.len(), 1);

        // Changing version invalidates detailed_descriptor.
        let mut updated_au = reloaded.entries[&au_id].clone();
        updated_au.version = "2.0.0".into();
        let scanned_v2 = ScannedPlugin {
            id: au_id.clone(),
            name: "DLSMusicDevice".into(),
            vendor: "Apple".into(),
            version: "2.0.0".into(),
            kind: "instrument".into(),
            bundle_path: None,
            mtime: 100,
            size: 200,
            args: vec!["--plugin".into(), au_id.clone()],
            descriptor_bytes: None,
            archive: None,
            detailed: false,
        };
        reloaded.merge_scan(PluginFormat::Au, &[scanned_v2], Vec::new());
        assert!(reloaded.entries[&au_id].detailed_descriptor.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lightweight_descriptor_has_expected_fields() {
        let entry = CachedPlugin {
            format: PluginFormat::Au,
            id: "au.aumu.646c7320.6170706c".into(),
            name: "DLSMusicDevice".into(),
            vendor: "Apple".into(),
            version: "1.0.0".into(),
            kind: "instrument".into(),
            bundle_path: None,
            mtime: 0,
            size: 0,
            detailed_descriptor: None,
            archive_sha256: None,
        };
        let d = lightweight_descriptor(&entry);
        assert_eq!(d.get("id").text(), Some("au.aumu.646c7320.6170706c"));
        assert_eq!(d.get("name").text(), Some("DLSMusicDevice"));
        assert_eq!(d.get("vendor").text(), Some("Apple"));
        assert_eq!(d.get("license").get("license").text(), Some("LicenseRef-local-plugin"));
        assert!(d.get("license").get("text").text().is_some_and(|t| !t.is_empty()));
        assert!(matches!(d.get("third_party"), Value::List(_)));
        assert_eq!(d.get("renderer").get("bus_id").int(), Some(3));
        assert!(d.get("parameters").list().is_empty());
        assert_eq!(d.get("commands").list()[0].get("id").text(), Some("open_editor"));
    }
}
