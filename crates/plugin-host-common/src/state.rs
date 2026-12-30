//! Song state serialization across the 1 MiB CBOR boundary (spec §70.5 / §70.6).
use plugin::{Answer, SlotFile, invalid, missing};
use protocol::{Failure, Value, map, status};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Inline CBOR threshold (768 KiB), leaving comfortable headroom under the 1 MiB song state limit.
pub const INLINE_STATE_LIMIT: usize = 768 * 1024;
/// The limits of the file slot. The descriptor says them too.
pub const MOST_STATE_BYTES: u64 = 64 << 20;
pub const MOST_STATES: u64 = 1024;
/// Writable file slot name used for oversized (> 768 KiB) plugin states.
pub const STATE_SLOT: &str = "states";

/// Holds state blobs and tracks oversized state files in `<home>/states/`.
#[derive(Clone, Debug)]
pub struct StateStore {
    format: &'static str,
    home: PathBuf,
    active_file: Option<SlotFile>,
}

impl StateStore {
    pub fn new(format: &'static str, home: PathBuf) -> Self {
        Self { format, home, active_file: None }
    }

    pub fn set_file(&mut self, file: SlotFile) -> Answer {
        if file.slot != STATE_SLOT {
            return Err(invalid(format!("unknown file slot {}", file.slot)));
        }
        self.active_file = Some(file);
        Ok(())
    }

    pub fn files(&self) -> Vec<SlotFile> {
        self.active_file.iter().cloned().collect()
    }

    /// Validates a `song` state map before applying it.
    pub fn check(&self, target: &str, state: &Value) -> Vec<(String, String)> {
        if target != "song" {
            return Vec::new();
        }
        let Value::Map(entries) = state else {
            return vec![("".into(), "state must be a map".into())];
        };
        if entries.is_empty() {
            return Vec::new();
        }
        let mut problems = Vec::new();
        if let Some(fmt) = state.get("format").text() {
            if fmt != self.format {
                problems.push(("format".into(), format!("expected {}, got {fmt}", self.format)));
            }
        } else {
            problems.push(("format".into(), "missing format".into()));
        }

        let has_inline = state.get("state").bytes().is_some();
        let has_file = state.get("state_file").text().is_some();
        if !has_inline && !has_file {
            problems.push(("state".into(), "expected inline bytes or state_file".into()));
        }
        if let Some(name) = state.get("state_file").text()
            && !valid_state_filename(name)
        {
            problems.push(("state_file".into(), "invalid state_file name".into()));
        }
        problems
    }

    /// Encodes raw plugin state bytes into a `song` state `Value`, spilling to `<home>/states/<sha256>.bin`
    /// whenever the payload exceeds `INLINE_STATE_LIMIT`.
    pub fn encode(&mut self, state_bytes: &[u8], controller_bytes: Option<&[u8]>) -> Answer<Value> {
        let total = state_bytes.len() + controller_bytes.map_or(0, <[u8]>::len);
        if total <= INLINE_STATE_LIMIT {
            self.active_file = None;
            return Ok(match controller_bytes {
                Some(ctrl) => map! {
                    "format" => self.format,
                    "state" => state_bytes.to_vec(),
                    "controller_state" => ctrl.to_vec(),
                },
                None => map! {
                    "format" => self.format,
                    "state" => state_bytes.to_vec(),
                },
            });
        }

        // Pack state (+ optional controller_state) as CBOR inside a content-addressed `.bin` file in `states/`.
        let blob = match controller_bytes {
            Some(ctrl) => map! { "state" => state_bytes.to_vec(), "controller_state" => ctrl.to_vec() }.encode(),
            None => map! { "state" => state_bytes.to_vec() }.encode(),
        };
        let hash = hex(&Sha256::digest(&blob));
        let name = format!("{hash}.bin");
        let dir = self.home.join(STATE_SLOT);
        let path = dir.join(&name);
        if !path.exists() {
            write_state(&dir, &path, &blob)?;
        }
        self.active_file = Some(SlotFile {
            slot: STATE_SLOT.to_string(),
            name: name.clone(),
            size: blob.len() as u64,
            path,
        });
        Ok(map! {
            "format" => self.format,
            "state_file" => name,
        })
    }

    /// Decodes a `song` state `Value` back into `(state_bytes, optional_controller_bytes)`.
    /// Returns `Ok(None)` for an empty map (meaning default/unchanged state).
    pub fn decode(&mut self, state: &Value) -> Answer<Option<(Vec<u8>, Option<Vec<u8>>)>> {
        let Value::Map(entries) = state else {
            return Err(invalid("state must be a map"));
        };
        if entries.is_empty() {
            return Ok(None);
        }
        if let Some(bytes) = state.get("state").bytes() {
            let ctrl = state.get("controller_state").bytes().map(<[u8]>::to_vec);
            return Ok(Some((bytes.to_vec(), ctrl)));
        }
        if let Some(name) = state.get("state_file").text() {
            if !valid_state_filename(name) {
                return Err(invalid("invalid state_file name"));
            }
            let path = self.resolve_state_file(name).ok_or_else(|| missing(name))?;
            let raw = fs::read(&path).map_err(|_| missing(name))?;
            let decoded = Value::decode(&raw).map_err(|_| invalid("corrupted state file"))?;
            let bytes = decoded
                .get("state")
                .bytes()
                .map(<[u8]>::to_vec)
                .ok_or_else(|| invalid("state file missing state bytes"))?;
            let ctrl = decoded.get("controller_state").bytes().map(<[u8]>::to_vec);
            return Ok(Some((bytes, ctrl)));
        }
        Err(invalid("state missing inline bytes or state_file"))
    }

    fn resolve_state_file(&self, name: &str) -> Option<PathBuf> {
        if let Some(file) = &self.active_file
            && file.name == name
            && file.path.exists()
        {
            return Some(file.path.clone());
        }
        let local = self.home.join(STATE_SLOT).join(name);
        if local.exists() {
            return Some(local);
        }
        None
    }
}

/// Writes a new state file as a whole or not at all, within the limits of the slot.
///
/// Older files stay, as only the songs know whether they use them, and those are not here.
fn write_state(dir: &Path, path: &Path, blob: &[u8]) -> Answer<()> {
    let failed = |e: std::io::Error| Failure::new(status::INTERNAL, format!("the state could not be saved: {e}"));
    if blob.len() as u64 > MOST_STATE_BYTES {
        return Err(invalid(format!("the state of the plugin is larger than {} MiB", MOST_STATE_BYTES >> 20)));
    }
    fs::create_dir_all(dir).map_err(failed)?;
    let there = fs::read_dir(dir).map_err(failed)?.flatten().filter(|f| f.path().extension().is_some_and(|e| e == "bin")).count() as u64;
    if there >= MOST_STATES {
        return Err(invalid(format!("there are already {MOST_STATES} plugin states: remove those that no song uses")));
    }
    // Two instances may save the same state at the same time.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let part = path.with_extension(format!("{}.new", NEXT.fetch_add(1, Ordering::Relaxed)));
    fs::write(&part, blob).and_then(|_| fs::rename(&part, path)).map_err(|e| {
        let _ = fs::remove_file(&part);
        failed(e)
    })
}

/// Computes a SHA-256 digest of a CBOR `Value` to detect state changes across `render()` calls.
pub fn state_hash(state: &Value) -> [u8; 32] {
    Sha256::digest(state.encode()).into()
}

fn valid_state_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !Path::new(name).is_absolute()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        && !name.contains("..")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_state_roundtrips_under_limit() {
        let dir = std::env::temp_dir().join(format!("soraoto_state_inline_{}", std::process::id()));
        let mut store = StateStore::new("au", dir.clone());
        let encoded = store.encode(b"plist-bytes", None).unwrap();
        assert!(store.check("song", &encoded).is_empty());
        assert!(store.files().is_empty());
        let (state, ctrl) = store.decode(&encoded).unwrap().unwrap();
        assert_eq!(state, b"plist-bytes");
        assert!(ctrl.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_state_spills_to_states_slot_file() {
        let dir = std::env::temp_dir().join(format!("soraoto_state_spill_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = StateStore::new("vst3", dir.clone());
        let big = vec![0xABu8; INLINE_STATE_LIMIT + 1024];
        let encoded = store.encode(&big, Some(b"ctrl")).unwrap();
        assert!(store.check("song", &encoded).is_empty());
        assert!(encoded.get("state").bytes().is_none());
        assert!(encoded.get("state_file").text().is_some());
        assert_eq!(store.files().len(), 1);

        let (state, ctrl) = store.decode(&encoded).unwrap().unwrap();
        assert_eq!(state, big);
        assert_eq!(ctrl.as_deref(), Some(&b"ctrl"[..]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_state_that_does_not_fit_is_no_success() {
        let dir = std::env::temp_dir().join(format!("soraoto_state_limits_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = StateStore::new("au", dir.clone());
        assert!(store.encode(&vec![0u8; MOST_STATE_BYTES as usize + 1], None).is_err());

        let slot = dir.join(STATE_SLOT);
        fs::create_dir_all(&slot).unwrap();
        let big = vec![1u8; INLINE_STATE_LIMIT + 1];
        let saved = store.encode(&big, None).unwrap();
        for i in 1..MOST_STATES {
            fs::write(slot.join(format!("{i}.bin")), []).unwrap();
        }
        assert!(store.encode(&vec![2u8; INLINE_STATE_LIMIT + 1], None).is_err());
        // The one that is there already is still fine, and nothing was removed or left behind.
        assert_eq!(store.encode(&big, None).unwrap(), saved);
        assert_eq!(fs::read_dir(&slot).unwrap().count() as u64, MOST_STATES);
        let _ = fs::remove_dir_all(&dir);
    }
}
