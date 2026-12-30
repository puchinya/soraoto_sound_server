//! VST3 bundle discovery, `moduleinfo.json` fast-path parser, isolated timeout-guarded `--probe`,
//! and crash/timeout blacklist management.
use crate::{
    com::{cstr_array_to_string, format_canonical_id, normalize_cid_hex},
    module::Vst3Module,
};
use protocol::{Value, map};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    mem::MaybeUninit,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};
use vst3::Steinberg::{
    IPluginFactory2, IPluginFactory2Trait, IPluginFactoryTrait, PClassInfo, PClassInfo2,
    PFactoryInfo, kResultOk,
};

const AUDIO_MODULE_CLASS: &str = "Audio Module Class";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SCAN_DEPTH: usize = 8;

/// One discovered VST3 instrument class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedVst3 {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub bundle_path: String,
    pub mtime: u64,
    pub size: u64,
}

/// One VST3 bundle that crashed or timed out during probing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlacklistRecord {
    pub path: String,
    pub mtime: u64,
    pub size: u64,
    pub reason: String,
}

/// Complete output of `soraoto-vst3 --scan`.
#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    pub plugins: Vec<ScannedVst3>,
    pub blacklist: Vec<BlacklistRecord>,
}

/// Returns the directories searched for `.vst3` bundles.
///
/// Honors `SORAOTO_VST3_PATHS` (OS path-list separator) when set for deterministic tests.
pub fn default_search_dirs() -> Vec<PathBuf> {
    if let Some(override_paths) = std::env::var_os("SORAOTO_VST3_PATHS") {
        return std::env::split_paths(&override_paths)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
    }

    let mut dirs = Vec::new();
    #[cfg(target_os = "macos")]
    {
        dirs.push(PathBuf::from("/Library/Audio/Plug-Ins/VST3"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Library/Audio/Plug-Ins/VST3"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(common) = std::env::var_os("CommonProgramFiles") {
            dirs.push(PathBuf::from(common).join("VST3"));
        } else {
            dirs.push(PathBuf::from(r"C:\Program Files\Common Files\VST3"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join(r"Programs\Common\VST3"));
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        dirs.push(PathBuf::from("/usr/lib/vst3"));
        dirs.push(PathBuf::from("/usr/local/lib/vst3"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join(".vst3"));
        }
    }
    dirs
}

/// Recursively discovers `.vst3` bundles (directories or single-file `.vst3` DLLs on Windows).
pub fn discover_bundles(search_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut visited_dirs = HashSet::new();
    for dir in search_dirs {
        collect_bundles(dir, 0, &mut visited_dirs, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

fn collect_bundles(dir: &Path, depth: usize, visited: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    if depth > MAX_SCAN_DEPTH || !dir.is_dir() {
        return;
    }
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("vst3")) {
            out.push(path);
        } else if path.is_dir() {
            collect_bundles(&path, depth + 1, visited, out);
        }
    }
}

/// Computes a lightweight `(mtime_secs, size_bytes)` fingerprint for a `.vst3` bundle so plugin
/// updates automatically invalidate scan cache entries and blacklist records.
pub fn bundle_fingerprint(path: &Path) -> (u64, u64) {
    let mut max_mtime = meta_mtime(path);
    let mut total_size = fs::metadata(path).map(|m| if m.is_file() { m.len() } else { 0 }).unwrap_or(0);

    if path.is_dir() {
        for rel in [
            "Contents/Info.plist",
            "Contents/Resources/moduleinfo.json",
            "Contents/moduleinfo.json",
        ] {
            let p = path.join(rel);
            if let Ok(m) = fs::metadata(&p) {
                max_mtime = max_mtime.max(system_time_secs(&m));
                total_size = total_size.saturating_add(m.len());
            }
        }
        for sub in ["Contents/MacOS", "Contents/x86_64-win", "Contents/arm64-win", "Contents/x86_64-linux", "Contents/aarch64-linux"] {
            let d = path.join(sub);
            if let Ok(entries) = fs::read_dir(&d) {
                for entry in entries.flatten() {
                    if let Ok(m) = entry.metadata() {
                        max_mtime = max_mtime.max(system_time_secs(&m));
                        total_size = total_size.saturating_add(m.len());
                    }
                }
            }
        }
    }
    (max_mtime, total_size)
}

fn meta_mtime(path: &Path) -> u64 {
    fs::metadata(path).map(|m| system_time_secs(&m)).unwrap_or(0)
}

fn system_time_secs(m: &fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

fn is_instrument_subcategories(raw: &str) -> bool {
    raw.split('|')
        .map(str::trim)
        .any(|s| s.eq_ignore_ascii_case("Instrument"))
}

/// Parses a `moduleinfo.json` payload (Steinberg VST 3.7.5+ specification).
///
/// Returns `Some(instruments)` when the JSON is valid and contains a non-empty `Classes` array
/// (even if 0 of those classes are instruments, e.g. an effect-only plugin).
/// Returns `None` when empty, malformed, or missing `Classes`, signaling the caller to fall back
/// to an isolated `--probe`.
pub fn parse_moduleinfo_json(bytes: &[u8], bundle_path: &str, mtime: u64, size: u64) -> Option<Vec<ScannedVst3>> {
    if bytes.is_empty() {
        return None;
    }
    let root: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let classes = root.get("Classes")?.as_array()?;
    if classes.is_empty() {
        return None;
    }
    let factory_vendor = root
        .get("Factory Info")
        .and_then(|v| v.get("Vendor"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();

    let mut out = Vec::new();
    for class in classes {
        let category = class.get("Category").and_then(serde_json::Value::as_str).unwrap_or_default();
        if category != AUDIO_MODULE_CLASS {
            continue;
        }
        let is_instrument = match class.get("Sub Categories") {
            Some(serde_json::Value::Array(arr)) => arr
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(is_instrument_subcategories),
            Some(serde_json::Value::String(s)) => is_instrument_subcategories(s),
            _ => false,
        };
        if !is_instrument {
            continue;
        }
        let Some(cid_raw) = class.get("CID").and_then(serde_json::Value::as_str) else { continue };
        let Some(hex) = normalize_cid_hex(cid_raw) else { continue };
        let id = format!("vst.{hex}");
        let name = class
            .get("Name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let vendor = class
            .get("Vendor")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| factory_vendor.clone());
        let version = class
            .get("Version")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();

        out.push(ScannedVst3 {
            id,
            name,
            vendor,
            version,
            bundle_path: bundle_path.to_string(),
            mtime,
            size,
        });
    }
    Some(out)
}

fn try_read_moduleinfo(bundle_path: &Path, bundle_str: &str, mtime: u64, size: u64) -> Option<Vec<ScannedVst3>> {
    for rel in ["Contents/Resources/moduleinfo.json", "Contents/moduleinfo.json"] {
        let candidate = bundle_path.join(rel);
        if let Ok(bytes) = fs::read(&candidate)
            && let Some(found) = parse_moduleinfo_json(&bytes, bundle_str, mtime, size)
        {
            return Some(found);
        }
    }
    None
}

/// Loads one `.vst3` bundle in-process via `GetPluginFactory` / `IPluginFactory2` and returns all
/// instrument classes. Executed inside an isolated `--probe <bundle>` child process so a buggy
/// plugin cannot crash the main scan.
pub fn probe_bundle_in_process(bundle_path: &Path) -> Result<Vec<ScannedVst3>, String> {
    let (mtime, size) = bundle_fingerprint(bundle_path);
    let bundle_str = bundle_path.to_string_lossy().into_owned();
    let module = Vst3Module::open(bundle_path)?;
    let factory = module.factory();

    let mut factory_info = MaybeUninit::<PFactoryInfo>::zeroed();
    let factory_vendor = if unsafe { factory.getFactoryInfo(factory_info.as_mut_ptr()) } == kResultOk {
        let info = unsafe { factory_info.assume_init() };
        cstr_array_to_string(&info.vendor)
    } else {
        String::new()
    };

    let factory2 = factory.cast::<IPluginFactory2>();
    let count = unsafe { factory.countClasses() }.max(0);
    let mut out = Vec::new();

    for i in 0..count {
        if let Some(f2) = &factory2 {
            let mut info2 = MaybeUninit::<PClassInfo2>::zeroed();
            if unsafe { f2.getClassInfo2(i, info2.as_mut_ptr()) } == kResultOk {
                let info2 = unsafe { info2.assume_init() };
                let category = cstr_array_to_string(&info2.category);
                let sub = cstr_array_to_string(&info2.subCategories);
                if category != AUDIO_MODULE_CLASS || !is_instrument_subcategories(&sub) {
                    continue;
                }
                let id = format_canonical_id(&info2.cid);
                let name = cstr_array_to_string(&info2.name);
                let name = if name.is_empty() { id.clone() } else { name };
                let vendor = cstr_array_to_string(&info2.vendor);
                let vendor = if vendor.is_empty() { factory_vendor.clone() } else { vendor };
                let version = cstr_array_to_string(&info2.version);
                out.push(ScannedVst3 {
                    id,
                    name,
                    vendor,
                    version,
                    bundle_path: bundle_str.clone(),
                    mtime,
                    size,
                });
                continue;
            }
        }

        // Legacy fallback when IPluginFactory2 is absent.
        let mut info = MaybeUninit::<PClassInfo>::zeroed();
        if unsafe { factory.getClassInfo(i, info.as_mut_ptr()) } == kResultOk {
            let info = unsafe { info.assume_init() };
            if cstr_array_to_string(&info.category) != AUDIO_MODULE_CLASS {
                continue;
            }
            let id = format_canonical_id(&info.cid);
            let name = cstr_array_to_string(&info.name);
            let name = if name.is_empty() { id.clone() } else { name };
            out.push(ScannedVst3 {
                id,
                name,
                vendor: factory_vendor.clone(),
                version: String::new(),
                bundle_path: bundle_str.clone(),
                mtime,
                size,
            });
        }
    }

    Ok(out)
}

/// Encodes `--probe` child output as CBOR.
pub fn encode_probe_cbor(plugins: &[ScannedVst3]) -> Vec<u8> {
    let list: Vec<Value> = plugins
        .iter()
        .map(|p| {
            map! {
                "id" => p.id.as_str(),
                "name" => p.name.as_str(),
                "vendor" => p.vendor.as_str(),
                "version" => p.version.as_str(),
            }
        })
        .collect();
    Value::List(list).encode()
}

/// Runs a program to its end, and reads what it says meanwhile, as it would wait for that with a full pipe.
fn output_within(mut cmd: Command, limit: Duration) -> Result<Output, String> {
    fn read(from: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let mut all = Vec::new();
            if let Some(mut from) = from {
                let _ = from.read_to_end(&mut all);
            }
            all
        })
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("failed to spawn probe: {e}"))?;
    let (stdout, stderr) = (read(child.stdout.take()), read(child.stderr.take()));
    let deadline = Instant::now() + limit;
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => break Err(format!("probe timed out after {}s", limit.as_secs())),
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(e) => break Err(format!("probe wait error: {e}")),
        }
    };
    match ended {
        Ok(status) => Ok(Output { status, stdout: stdout.join().unwrap_or_default(), stderr: stderr.join().unwrap_or_default() }),
        Err(reason) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(reason)
        }
    }
}

fn probe_bundle_isolated(bundle_path: &Path, bundle_str: &str, mtime: u64, size: u64) -> Result<Vec<ScannedVst3>, BlacklistRecord> {
    let exe = std::env::current_exe().map_err(|e| BlacklistRecord {
        path: bundle_str.to_string(),
        mtime,
        size,
        reason: format!("cannot resolve soraoto-vst3 binary: {e}"),
    })?;

    let mut cmd = Command::new(exe);
    cmd.arg("--probe")
        .arg(bundle_path)
        .stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    let output = output_within(cmd, PROBE_TIMEOUT).map_err(|reason| BlacklistRecord { path: bundle_str.to_string(), mtime, size, reason })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        let detail: String = detail.chars().take(240).collect();
        let reason = if detail.is_empty() {
            format!("probe exited with {}", output.status)
        } else {
            format!("probe failed ({}): {detail}", output.status)
        };
        return Err(BlacklistRecord { path: bundle_str.to_string(), mtime, size, reason });
    }

    let val = Value::decode(&output.stdout).map_err(|_| BlacklistRecord {
        path: bundle_str.to_string(),
        mtime,
        size,
        reason: "probe returned invalid CBOR".into(),
    })?;
    let mut found = Vec::new();
    for item in val.list() {
        let Some(id) = item.get("id").text().map(str::to_string) else { continue };
        let name = item.get("name").text().unwrap_or(&id).to_string();
        let vendor = item.get("vendor").text().unwrap_or_default().to_string();
        let version = item.get("version").text().unwrap_or_default().to_string();
        found.push(ScannedVst3 {
            id,
            name,
            vendor,
            version,
            bundle_path: bundle_str.to_string(),
            mtime,
            size,
        });
    }
    Ok(found)
}

#[derive(Default)]
struct ExistingCache {
    blacklist: HashMap<(String, u64, u64), BlacklistRecord>,
    by_bundle: HashMap<(String, u64, u64), Vec<ScannedVst3>>,
}

fn load_existing_cache(cache_path: Option<&Path>) -> ExistingCache {
    let Some(path) = cache_path else { return ExistingCache::default() };
    let Ok(bytes) = fs::read(path) else { return ExistingCache::default() };
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return ExistingCache::default();
    };
    let mut cache = ExistingCache::default();
    if let Some(bl) = root.get("blacklist").and_then(serde_json::Value::as_array) {
        for item in bl {
            if item.get("format").and_then(serde_json::Value::as_str) != Some("vst3") {
                continue;
            }
            let Some(p) = item.get("path").and_then(serde_json::Value::as_str) else { continue };
            let mtime = item.get("mtime").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let size = item.get("size").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let reason = item.get("reason").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
            cache.blacklist.insert(
                (p.to_string(), mtime, size),
                BlacklistRecord { path: p.to_string(), mtime, size, reason },
            );
        }
    }
    if let Some(entries) = root.get("entries").and_then(serde_json::Value::as_object) {
        for entry in entries.values() {
            if entry.get("format").and_then(serde_json::Value::as_str) != Some("vst3") {
                continue;
            }
            let Some(id) = entry.get("id").and_then(serde_json::Value::as_str) else { continue };
            let Some(bp) = entry.get("bundle_path").and_then(serde_json::Value::as_str) else { continue };
            let mtime = entry.get("mtime").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let size = entry.get("size").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let name = entry.get("name").and_then(serde_json::Value::as_str).unwrap_or(id).to_string();
            let vendor = entry.get("vendor").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
            let version = entry.get("version").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
            cache
                .by_bundle
                .entry((bp.to_string(), mtime, size))
                .or_default()
                .push(ScannedVst3 {
                    id: id.to_string(),
                    name,
                    vendor,
                    version,
                    bundle_path: bp.to_string(),
                    mtime,
                    size,
                });
        }
    }
    cache
}

/// Scans all VST3 search directories, preferring `moduleinfo.json`, skipping unchanged blacklisted
/// bundles unless `force` is true, and isolating legacy bundles via `--probe`.
pub fn scan_dirs(dirs: &[PathBuf], cache_path: Option<&Path>, force: bool) -> ScanResult {
    let existing = if force { ExistingCache::default() } else { load_existing_cache(cache_path) };
    let bundles = discover_bundles(dirs);
    let mut plugins = Vec::new();
    let mut blacklist = Vec::new();

    for bundle in bundles {
        let (mtime, size) = bundle_fingerprint(&bundle);
        let bundle_str = bundle.to_string_lossy().into_owned();
        let key = (bundle_str.clone(), mtime, size);

        // 1. Respect unchanged blacklist entries unless force-rescanning.
        if let Some(record) = existing.blacklist.get(&key) {
            blacklist.push(record.clone());
            continue;
        }

        // 2. Fast path: valid non-empty `moduleinfo.json`.
        if let Some(found) = try_read_moduleinfo(&bundle, &bundle_str, mtime, size) {
            plugins.extend(found);
            continue;
        }

        // 3. Reuse unchanged cached probe results when not force-rescanning.
        if let Some(cached) = existing.by_bundle.get(&key) {
            plugins.extend(cached.clone());
            continue;
        }

        // 4. Isolated subprocess probe with timeout & crash protection.
        match probe_bundle_isolated(&bundle, &bundle_str, mtime, size) {
            Ok(found) => plugins.extend(found),
            Err(record) => blacklist.push(record),
        }
    }

    plugins.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    plugins.dedup_by(|a, b| a.id == b.id);
    ScanResult { plugins, blacklist }
}

/// Encodes `--scan` output in the CBOR schema expected by `server::catalog::scan_host`.
pub fn scan_cbor(cache_path: Option<&Path>, force: bool) -> Vec<u8> {
    let dirs = default_search_dirs();
    let res = scan_dirs(&dirs, cache_path, force);
    let plugins: Vec<Value> = res
        .plugins
        .into_iter()
        .map(|p| {
            map! {
                "id" => p.id.as_str(),
                "name" => p.name.as_str(),
                "vendor" => p.vendor.as_str(),
                "version" => p.version.as_str(),
                "kind" => "instrument",
                "bundle_path" => p.bundle_path.as_str(),
                "mtime" => p.mtime,
                "size" => p.size,
            }
        })
        .collect();
    let blacklist: Vec<Value> = res
        .blacklist
        .into_iter()
        .map(|b| {
            map! {
                "path" => b.path.as_str(),
                "mtime" => b.mtime,
                "size" => b.size,
                "reason" => b.reason.as_str(),
            }
        })
        .collect();
    map! {
        "plugins" => plugins,
        "blacklist" => blacklist,
    }
    .encode()
}

/// Resolves metadata & bundle path for a specific canonical VST3 ID (`--plugin <id> [--bundle <path>]`).
pub fn find_plugin_by_id(id: &str, bundle_hint: Option<&Path>) -> Result<ScannedVst3, String> {
    if let Some(bundle) = bundle_hint {
        let (mtime, size) = bundle_fingerprint(bundle);
        let bundle_str = bundle.to_string_lossy().into_owned();
        if let Some(list) = try_read_moduleinfo(bundle, &bundle_str, mtime, size)
            && let Some(hit) = list.into_iter().find(|p| p.id == id)
        {
            return Ok(hit);
        }
        if let Ok(list) = probe_bundle_in_process(bundle)
            && let Some(hit) = list.into_iter().find(|p| p.id == id)
        {
            return Ok(hit);
        }
    }

    let cache_path = std::env::var_os("SORAOTO_SCAN_CACHE").map(PathBuf::from);
    let res = scan_dirs(&default_search_dirs(), cache_path.as_deref(), false);
    res.plugins
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("VST3 instrument not found: {id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_probe_that_says_much_or_hangs_ends() {
        let shell = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            cmd
        };
        // More than a pipe holds, on both outputs.
        let said = output_within(shell("head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2"), Duration::from_secs(20)).unwrap();
        assert_eq!((said.stdout.len(), said.stderr.len()), (300_000, 300_000));
        assert!(output_within(shell("exec sleep 30"), Duration::from_millis(100)).unwrap_err().contains("timed out"));
    }

    #[test]
    fn parses_valid_moduleinfo_and_filters_non_instruments() {
        let json = br#"{
            "Name": "TestSuite",
            "Factory Info": { "Vendor": "Acme Audio" },
            "Classes": [
                {
                    "CID": "56535456697461766974616C00000000",
                    "Category": "Audio Module Class",
                    "Name": "Vital Synth",
                    "Vendor": "Vital Audio",
                    "Version": "1.5.5",
                    "Sub Categories": ["Instrument", "Synth"]
                },
                {
                    "CID": "56535446784566666563740000000001",
                    "Category": "Audio Module Class",
                    "Name": "Reverb FX",
                    "Version": "2.0.0",
                    "Sub Categories": ["Fx", "Reverb"]
                },
                {
                    "CID": "5653544374726C000000000000000002",
                    "Category": "Component Controller Class",
                    "Name": "Vital Controller",
                    "Sub Categories": []
                },
                {
                    "CID": "5653545069616E6F0000000000000003",
                    "Category": "Audio Module Class",
                    "Name": "Pipe Piano",
                    "Version": "1.0.0",
                    "Sub Categories": "Instrument|Piano"
                }
            ]
        }"#;

        let list = parse_moduleinfo_json(json, "/tmp/Test.vst3", 10, 20).expect("valid moduleinfo");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "vst.56535456697461766974616c00000000");
        assert_eq!(list[0].name, "Vital Synth");
        assert_eq!(list[0].vendor, "Vital Audio");
        assert_eq!(list[0].version, "1.5.5");
        assert_eq!(list[1].id, "vst.5653545069616e6f0000000000000003");
        assert_eq!(list[1].vendor, "Acme Audio");
    }

    #[test]
    fn empty_or_malformed_moduleinfo_triggers_probe_fallback() {
        assert!(parse_moduleinfo_json(b"", "/tmp/Serum.vst3", 1, 2).is_none());
        assert!(parse_moduleinfo_json(b"not json", "/tmp/Broken.vst3", 1, 2).is_none());
        assert!(parse_moduleinfo_json(br#"{"Classes": []}"#, "/tmp/Empty.vst3", 1, 2).is_none());
    }

    #[test]
    fn scan_dirs_handles_moduleinfo_and_blacklists_broken_bundle() {
        let root = std::env::temp_dir().join(format!("soraoto_vst3_scan_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        // 1. Valid instrument bundle with Contents/Resources/moduleinfo.json
        let good = root.join("Nested/MockSynth.vst3/Contents/Resources");
        fs::create_dir_all(&good).unwrap();
        fs::write(
            good.join("moduleinfo.json"),
            br#"{
                "Factory Info": { "Vendor": "MockCo" },
                "Classes": [{
                    "CID": "11223344556677889900aabbccddeeff",
                    "Category": "Audio Module Class",
                    "Name": "MockSynth",
                    "Version": "1.2.3",
                    "Sub Categories": ["Instrument"]
                }]
            }"#,
        )
        .unwrap();

        // 2. Effect-only bundle with Contents/moduleinfo.json (should yield 0 instruments and NOT be blacklisted)
        let fx = root.join("MockFx.vst3/Contents");
        fs::create_dir_all(&fx).unwrap();
        fs::write(
            fx.join("moduleinfo.json"),
            br#"{
                "Classes": [{
                    "CID": "ffeeddccbbaa00998877665544332211",
                    "Category": "Audio Module Class",
                    "Name": "MockFx",
                    "Sub Categories": ["Fx"]
                }]
            }"#,
        )
        .unwrap();

        // 3. Broken bundle without valid moduleinfo.json or binary (isolated probe fails -> blacklist)
        let broken = root.join("Broken.vst3/Contents");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("moduleinfo.json"), b"").unwrap();

        let res = scan_dirs(&[root.clone()], None, false);
        assert_eq!(res.plugins.len(), 1);
        assert_eq!(res.plugins[0].id, "vst.11223344556677889900aabbccddeeff");
        assert_eq!(res.plugins[0].name, "MockSynth");
        assert_eq!(res.blacklist.len(), 1);
        assert!(res.blacklist[0].path.ends_with("Broken.vst3"));

        let _ = fs::remove_dir_all(&root);
    }
}
