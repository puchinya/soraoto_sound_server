//! Song state serialization across the 1 MiB CBOR boundary (spec §70.5 / §70.6).
use plugin::{Answer, SlotFile, invalid, missing};
use protocol::{Value, map};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Inline CBOR threshold (768 KiB), leaving comfortable headroom under the 1 MiB song state limit.
pub const INLINE_STATE_LIMIT: usize = 768 * 1024;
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
    pub fn encode(&mut self, state_bytes: &[u8], controller_bytes: Option<&[u8]>) -> Value {
        let total = state_bytes.len() + controller_bytes.map_or(0, <[u8]>::len);
        if total <= INLINE_STATE_LIMIT {
            self.active_file = None;
            return match controller_bytes {
                Some(ctrl) => map! {
                    "format" => self.format,
                    "state" => state_bytes.to_vec(),
                    "controller_state" => ctrl.to_vec(),
                },
                None => map! {
                    "format" => self.format,
                    "state" => state_bytes.to_vec(),
                },
            };
        }

        // Pack state (+ optional controller_state) as CBOR inside a content-addressed `.bin` file in `states/`.
        let blob = match controller_bytes {
            Some(ctrl) => map! { "state" => state_bytes.to_vec(), "controller_state" => ctrl.to_vec() }.encode(),
            None => map! { "state" => state_bytes.to_vec() }.encode(),
        };
        let hash = hex(&Sha256::digest(&blob));
        let name = format!("{hash}.bin");
        let dir = self.home.join(STATE_SLOT);
        if fs::create_dir_all(&dir).is_ok() {
            let path = dir.join(&name);
            if !path.exists() {
                let _ = fs::write(&path, &blob);
            }
            self.active_file = Some(SlotFile {
                slot: STATE_SLOT.to_string(),
                name: name.clone(),
                size: blob.len() as u64,
                path,
            });
        }
        map! {
            "format" => self.format,
            "state_file" => name,
        }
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
        let encoded = store.encode(b"plist-bytes", None);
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
        let encoded = store.encode(&big, Some(b"ctrl"));
        assert!(store.check("song", &encoded).is_empty());
        assert!(encoded.get("state").bytes().is_none());
        assert!(encoded.get("state_file").text().is_some());
        assert_eq!(store.files().len(), 1);

        let (state, ctrl) = store.decode(&encoded).unwrap().unwrap();
        assert_eq!(state, big);
        assert_eq!(ctrl.as_deref(), Some(&b"ctrl"[..]));
        let _ = fs::remove_dir_all(&dir);
    }
}
