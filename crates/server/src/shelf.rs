//! What the server keeps for the instruments: the files of the user with the terms they agreed to, and the sound that was made.
use protocol::{Failure, Value, map, status};
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

pub type Answer<T = ()> = Result<T, Failure>;
pub const PRESETS: &str = "presets";
const MOST_PRESET: u64 = 4 << 20;
const MOST_SOUND: u64 = 1 << 30;
/// Bytes that stay free on the disk.
const SPARE: u64 = 500 << 20;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
pub fn hash_file(path: &Path) -> io::Result<String> {
    let mut h = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut h)?;
    Ok(hex(&h.finalize()))
}
pub fn invalid(reason: impl Into<String>) -> Failure {
    Failure::new(status::INVALID_ARGUMENT, reason)
}
/// Replaces the file only when all of it is written.
pub fn write_whole(path: &Path, body: &[u8]) -> io::Result<()> {
    let part = path.with_extension("new");
    fs::write(&part, body)?;
    fs::rename(part, path)
}

/// The files of one instrument: `<slot>/<name>` and `presets/<name>`. `index.json` has their hashes and what the user agreed to.
pub struct Shelf {
    pub folder: PathBuf,
    slots: Mutex<Vec<Value>>,
    index: Mutex<Map<String, Json>>,
    ready: AtomicBool,
}
impl Shelf {
    pub fn open(folder: PathBuf, descriptor: &Value) -> io::Result<Self> {
        let shelf = Self {
            folder,
            slots: Mutex::new(descriptor.get("file_slots").list().to_vec()),
            index: Mutex::new(Map::new()),
            ready: AtomicBool::new(false),
        };
        shelf.ensure_ready()?;
        Ok(shelf)
    }
    /// Opens a shelf without creating directories on disk until the plugin is actually used.
    /// If the folder already exists (e.g. saved presets from an earlier session), loads it immediately.
    pub fn open_lazy(folder: PathBuf, descriptor: &Value) -> io::Result<Self> {
        if folder.exists() {
            return Self::open(folder, descriptor);
        }
        Ok(Self {
            folder,
            slots: Mutex::new(descriptor.get("file_slots").list().to_vec()),
            index: Mutex::new(Map::new()),
            ready: AtomicBool::new(false),
        })
    }
    pub fn ensure_ready(&self) -> io::Result<()> {
        if self.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let slot_names: Vec<String> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.get("id").text().map(str::to_string))
            .collect();
        for name in slot_names.iter().map(String::as_str).chain([PRESETS, "parts-of-files"]) {
            fs::create_dir_all(self.folder.join(name))?;
        }
        let disk_index: Map<String, Json> = fs::read(self.folder.join("index.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        {
            let mut idx = self.index.lock().unwrap();
            if idx.is_empty() {
                *idx = disk_index;
            }
        }
        // What a stopped server left behind.
        for part in fs::read_dir(self.folder.join("parts-of-files"))?.flatten() {
            if part.path().extension().is_some_and(|e| e == "upload") {
                fs::remove_file(part.path())?;
            }
        }
        self.look()?;
        self.ready.store(true, Ordering::Release);
        Ok(())
    }
    /// Refreshes declared file slots when a dynamic plugin loads its full descriptor lazily.
    pub fn update_slots(&self, descriptor: &Value) -> io::Result<()> {
        let next = descriptor.get("file_slots").list().to_vec();
        let slot_names: Vec<String> = next.iter().filter_map(|s| s.get("id").text().map(str::to_string)).collect();
        *self.slots.lock().unwrap() = next;
        if self.ready.load(Ordering::Acquire) {
            for name in slot_names {
                fs::create_dir_all(self.folder.join(name))?;
            }
            self.look()?;
        }
        Ok(())
    }
    pub fn slot(&self, id: &str) -> Answer<Value> {
        self.slots
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.get("id").text() == Some(id))
            .cloned()
            .ok_or_else(|| invalid(format!("there is no place {id}")))
    }
    /// A download that the instrument offers.
    pub fn offer(&self, slot: &str, name: &str) -> Answer<Value> {
        self.slot(slot)?
            .get("downloads")
            .list()
            .iter()
            .find(|d| d.get("name").text() == Some(name))
            .cloned()
            .ok_or_else(|| invalid(format!("{name} is not offered")))
    }
    /// Where an unfinished file is.
    pub fn part(&self, name: &str) -> PathBuf {
        let _ = self.ensure_ready();
        self.folder.join("parts-of-files").join(name)
    }

    /// Checks a path from outside, and gives the folder and the name.
    pub fn place<'a>(&self, path: &'a str) -> Answer<(&'a str, &'a str)> {
        let (folder, name) = path.split_once('/').ok_or_else(|| invalid(format!("{path} is not a file")))?;
        if folder != PRESETS {
            self.slot(folder)?;
        }
        if name.is_empty() || name.len() > 200 || name.starts_with('.') || name.contains(|c: char| r#"/\:"#.contains(c) || c.is_control()) {
            return Err(invalid(format!("{name}: this cannot be the name of a file")));
        }
        Ok((folder, name))
    }
    /// The rules of spec §70.6 for a file that comes. They are checked before anything is written.
    pub fn may(&self, path: &str, size: u64) -> Answer {
        let (folder, name) = self.place(path)?;
        let ending = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        if folder == PRESETS {
            if ending != "soraotopreset" || size > MOST_PRESET {
                return Err(invalid(format!("{name} is not a preset")));
            }
        } else {
            let slot = self.slot(folder)?;
            let extensions: Vec<_> = slot.get("extensions").list().iter().filter_map(Value::text).collect();
            if !extensions.contains(&ending.as_str()) {
                return Err(invalid(format!("{name}: only .{}", extensions.join(", ."))));
            }
            let number = |key| slot.get(key).int().unwrap_or(0) as u64;
            if size > number("max_bytes") {
                return Err(invalid(format!("{name}: more than {} bytes", number("max_bytes"))));
            }
            let there = self.index.lock().unwrap().keys().filter(|k| **k != path && k.starts_with(&format!("{folder}/"))).count() as u64;
            if there >= number("max_count") {
                return Err(invalid(format!("{}: at most {}", slot.get("name").text().unwrap_or(folder), number("max_count"))));
            }
        }
        if size + SPARE > self.free() {
            return Err(invalid(format!("the disk has no space for {} MB", size / 1_000_000)));
        }
        Ok(())
    }
    fn existing_path(&self) -> &Path {
        let mut p = self.folder.as_path();
        while !p.exists() {
            match p.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => p = parent,
                _ => break,
            }
        }
        p
    }
    pub fn free(&self) -> u64 {
        let path = self.existing_path();
        #[cfg(unix)]
        {
            rustix::fs::statvfs(path).map_or(u64::MAX, |s| s.f_bavail * s.f_frsize)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut free_bytes_available: u64 = 0;
            // SAFETY: `wide` is null-terminated UTF-16 and `free_bytes_available` is a valid out-pointer.
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide.as_ptr(),
                    &mut free_bytes_available,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if ok != 0 { free_bytes_available } else { u64::MAX }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            u64::MAX
        }
    }

    /// Makes the index right again: files may come and go while the server is not there.
    fn look(&self) -> io::Result<()> {
        let slot_names: Vec<String> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.get("id").text().map(str::to_string))
            .collect();
        let mut index = self.index.lock().unwrap();
        let mut there = Vec::new();
        for folder in slot_names.iter().map(String::as_str).chain([PRESETS]) {
            for f in fs::read_dir(self.folder.join(folder))?.flatten() {
                let (Ok(name), Ok(meta)) = (f.file_name().into_string(), f.metadata()) else { continue };
                if !meta.is_file() || name.starts_with('.') || name.ends_with(".new") {
                    continue;
                }
                let path = format!("{folder}/{name}");
                if index.get(&path).is_none_or(|e| e["size"] != meta.len()) {
                    index.insert(path.clone(), json!({ "size": meta.len(), "sha256": hash_file(&f.path())? }));
                }
                there.push(path);
            }
        }
        index.retain(|k, _| there.contains(k));
        self.save(&index)
    }
    fn save(&self, index: &Map<String, Json>) -> io::Result<()> {
        write_whole(&self.folder.join("index.json"), &serde_json::to_vec_pretty(index)?)
    }
    /// Takes a finished file from `from`. `consent` is what the user agreed to.
    pub fn put(&self, path: &str, from: &Path, sha256: String, consent: Option<Json>) -> Answer {
        self.ensure_ready()?;
        let size = fs::metadata(from)?.len();
        self.may(path, size)?;
        let mut index = self.index.lock().unwrap();
        fs::rename(from, self.folder.join(path))?;
        let mut entry = json!({ "size": size, "sha256": sha256 });
        if let Some(c) = consent {
            entry["consent"] = c;
        }
        index.insert(path.into(), entry);
        Ok(self.save(&index)?)
    }
    pub fn remove(&self, path: &str) -> Answer {
        self.place(path)?;
        let mut index = self.index.lock().unwrap();
        if index.remove(path).is_some() {
            fs::remove_file(self.folder.join(path))?;
            self.save(&index)?;
        }
        Ok(())
    }
    pub fn rename(&self, path: &str, to: &str) -> Answer {
        let ((folder, _), (other, _)) = (self.place(path)?, self.place(to)?);
        let ending = |p: &str| p.rsplit_once('.').map(|(_, e)| e.to_lowercase());
        if folder != other || ending(path) != ending(to) {
            return Err(invalid("a file keeps its place and its kind"));
        }
        let mut index = self.index.lock().unwrap();
        if index.contains_key(to) {
            return Err(invalid(format!("{to} is there already")));
        }
        let entry = index.remove(path).ok_or_else(|| invalid(format!("{path} is not there")))?;
        fs::rename(self.folder.join(path), self.folder.join(to))?;
        index.insert(to.into(), entry);
        Ok(self.save(&index)?)
    }
    pub fn read_preset(&self, path: &str) -> Answer<Vec<u8>> {
        if self.place(path)?.0 != PRESETS {
            return Err(invalid("only presets can be read"));
        }
        Ok(fs::read(self.folder.join(path))?)
    }
    /// The file with this content, whatever its name is now.
    pub fn find(&self, sha256: &str) -> Option<PathBuf> {
        self.index.lock().unwrap().iter().find(|(k, e)| e["sha256"] == sha256 && !k.starts_with(PRESETS)).map(|(k, _)| self.folder.join(k))
    }
    pub fn list(&self) -> Value {
        let index = self.index.lock().unwrap();
        // The map itself may keep the order in which files came.
        let mut all: Vec<_> = index.iter().collect();
        all.sort_by_key(|(path, _)| *path);
        let files = all.into_iter().map(|(path, e)| {
            let consent = &e["consent"];
            let consent = if consent.is_null() { Value::Null } else { of_json(consent) };
            map! { "path" => path.as_str(), "size" => e["size"].as_u64().unwrap_or(0), "sha256" => e["sha256"].as_str().unwrap_or_default(), "consent" => consent }
        });
        map! { "files" => files.collect::<Vec<_>>(), "free" => self.free() }
    }
}
fn of_json(v: &Json) -> Value {
    match v {
        Json::Null => Value::Null,
        Json::Bool(b) => (*b).into(),
        Json::Number(n) => n.as_i64().map_or_else(|| n.as_f64().unwrap_or(0.0).into(), |i| Value::Int(i as i128)),
        Json::String(s) => s.as_str().into(),
        Json::Array(a) => a.iter().map(of_json).collect::<Vec<_>>().into(),
        Json::Object(m) => Value::Map(m.iter().map(|(k, v)| (k.clone(), of_json(v))).collect()),
    }
}
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The sound of phrases by the hash of what they were made from. What was not used for the longest time goes first.
pub struct Sounds {
    folder: PathBuf,
    most: u64,
}
impl Sounds {
    pub fn open(folder: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&folder)?;
        let sounds = Self { folder, most: MOST_SOUND };
        sounds.clean();
        Ok(sounds)
    }
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let path = self.folder.join(key);
        let sound = fs::read(&path).ok()?;
        let _ = fs::File::options().append(true).open(path).and_then(|f| f.set_modified(SystemTime::now()));
        Some(sound)
    }
    pub fn put(&self, key: &str, sound: &[u8]) {
        // Without it the phrase is only made again.
        if write_whole(&self.folder.join(key), sound).is_ok() {
            self.clean();
        }
    }
    fn clean(&self) {
        let mut all: Vec<_> = fs::read_dir(&self.folder).into_iter().flatten().flatten().filter_map(|f| f.metadata().ok().map(|m| (m.modified().unwrap_or(UNIX_EPOCH), m.len(), f.path()))).collect();
        all.sort();
        let mut bytes: u64 = all.iter().map(|f| f.1).sum();
        for (_, size, path) in all {
            if bytes <= self.most {
                break;
            }
            bytes -= size;
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn folder(name: &str) -> PathBuf {
        let f = std::env::temp_dir().join(format!("soraoto-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&f);
        fs::create_dir_all(&f).unwrap();
        f
    }
    fn descriptor() -> Value {
        map! { "file_slots" => vec![map! { "id" => "voices", "name" => "Voices", "extensions" => vec![Value::from("voice")], "max_count" => 1u32, "max_bytes" => 10u32 }] }
    }
    #[test]
    fn a_path_cannot_leave_its_place() {
        let f = folder("paths");
        let s = Shelf::open(f.clone(), &descriptor()).unwrap();
        for bad in ["voices/../a.voice", "voices/a/b.voice", "../a.voice", "index.json", "voices/", "voices/.a.voice", "other/a.voice", "voices/a\\b.voice", "voices/a\n.voice", "parts-of-files/a.voice"] {
            assert!(s.place(bad).is_err(), "{bad}");
        }
        assert!(s.may("voices/a.voice", 10).is_ok());
        assert!(s.may("voices/a.voice", 11).is_err());
        assert!(s.may("voices/a.txt", 1).is_err());
        fs::remove_dir_all(f).unwrap();
    }
    #[test]
    fn files_stay_after_a_start_and_have_a_most() {
        let f = folder("files");
        fs::create_dir_all(f.join("voices")).unwrap();
        fs::write(f.join("voices/a.voice"), "abc").unwrap();
        let s = Shelf::open(f.clone(), &descriptor()).unwrap();
        let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(s.find(sha), Some(f.join("voices/a.voice")));
        assert!(s.may("voices/b.voice", 1).is_err());
        s.rename("voices/a.voice", "voices/b.voice").unwrap();
        let s = Shelf::open(f.clone(), &descriptor()).unwrap();
        assert_eq!(s.find(sha), Some(f.join("voices/b.voice")));
        s.remove("voices/b.voice").unwrap();
        assert_eq!(s.list().get("files").list().len(), 0);
        fs::remove_dir_all(f).unwrap();
    }
    #[test]
    fn old_sound_goes_first() {
        let mut s = Sounds::open(folder("sounds")).unwrap();
        s.most = 20;
        for (i, key) in ["a", "b", "c"].iter().enumerate() {
            s.put(key, &[0; 9]);
            fs::File::options().append(true).open(s.folder.join(key)).unwrap().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(i as u64 + 1)).unwrap();
        }
        assert!(s.get("a").is_none() && s.get("b").is_some() && s.get("c").is_some());
        fs::remove_dir_all(&s.folder).unwrap();
    }
}
