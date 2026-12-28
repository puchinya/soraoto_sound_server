//! The devices that may come in from elsewhere, and the secrets of this server (spec §71.9).
//! They are apart from `config.yaml`, because nobody has to see or change them.
use crate::{
    seal::{self, Key},
    shelf::{hex, now},
};
use protocol::{Value, map};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf, sync::Mutex};

/// A device that was not here for so long is forgotten.
const FORGET: u64 = 180 * 86_400_000;

#[derive(Serialize, Deserialize, Clone)]
pub struct Device {
    pub id: String,
    pub name: String,
    #[serde(with = "text")]
    key: Key,
    /// Milliseconds since 1970.
    pub added: u64,
    pub used: u64,
}
#[derive(Serialize, Deserialize)]
struct All {
    #[serde(with = "text")]
    room: Key,
    #[serde(with = "text")]
    registration: Key,
    generation: u32,
    devices: Vec<Device>,
    /// The user was told once that a computer that sleeps cannot be reached.
    #[serde(default)]
    advised: bool,
}
mod text {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};
    pub fn serialize<S: Serializer>(k: &Key, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex(k))
    }
    pub fn deserialize<'a, D: Deserializer<'a>>(d: D) -> Result<Key, D::Error> {
        let t = String::deserialize(d)?;
        unhex(&t).and_then(|b| b.try_into().ok()).ok_or_else(|| D::Error::custom("no key"))
    }
}
pub fn unhex(t: &str) -> Option<Vec<u8>> {
    if t.len() % 2 != 0 || !t.is_ascii() {
        return None;
    }
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).ok()).collect()
}

/// A device that has its key but did not say yet that it kept it.
pub struct Grant {
    pub id: [u8; 16],
    pub key: Key,
}
impl Grant {
    pub fn new() -> Self {
        Self { id: seal::random(), key: seal::random() }
    }
    pub fn value(&self) -> Value {
        map! { "device" => self.id.to_vec(), "key" => self.key.to_vec() }
    }
}

pub struct Devices {
    file: PathBuf,
    all: Mutex<All>,
}
impl Devices {
    pub fn open(file: PathBuf) -> io::Result<Self> {
        let all = match fs::read(&file) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", file.display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => All { room: seal::random(), registration: seal::random(), generation: 1, devices: Vec::new(), advised: false },
            Err(e) => return Err(e),
        };
        let own = Self { file, all: Mutex::new(all) };
        own.change(|_| ())?;
        Ok(own)
    }
    fn change<T>(&self, f: impl FnOnce(&mut All) -> T) -> io::Result<T> {
        let mut all = self.all.lock().unwrap();
        let answer = f(&mut all);
        let part = self.file.with_extension("new");
        // Nobody else may read it, not even for a moment.
        let mut open = fs::File::options();
        open.create(true).truncate(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        let mut to = open.open(&part)?;
        serde_json::to_writer_pretty(&mut to, &*all)?;
        to.sync_all()?;
        drop(to);
        fs::rename(part, &self.file)?;
        Ok(answer)
    }
    pub fn secret(&self) -> Key {
        self.all.lock().unwrap().room
    }
    pub fn room(&self) -> Key {
        seal::room(&self.secret())
    }
    pub fn registration_key(&self) -> Key {
        self.all.lock().unwrap().registration
    }
    /// What another device of the same user needs.
    pub fn registration(&self) -> Value {
        let room = self.room();
        let all = self.all.lock().unwrap();
        map! { "room" => room.to_vec(), "key" => all.registration.to_vec(), "generation" => all.generation, "name" => crate::computer() }
    }
    pub fn list(&self) -> Vec<Device> {
        self.all.lock().unwrap().devices.clone()
    }
    pub fn is_empty(&self) -> bool {
        self.all.lock().unwrap().devices.is_empty()
    }
    pub fn key(&self, id: &str) -> Option<Key> {
        self.all.lock().unwrap().devices.iter().find(|d| d.id == id).map(|d| d.key)
    }
    pub fn add(&self, grant: &Grant, name: &str) -> io::Result<()> {
        let now = now();
        self.change(|a| a.devices.push(Device { id: hex(&grant.id), name: name.into(), key: grant.key, added: now, used: now }))
    }
    pub fn uses(&self, id: &str, name: &str) -> io::Result<()> {
        self.change(|a| a.devices.iter_mut().filter(|d| d.id == id).for_each(|d| (d.used, d.name) = (now(), name.into())))
    }
    /// Those that keep their permission register other devices with a new key from now on.
    pub fn revoke(&self, id: &str) -> io::Result<bool> {
        self.keep(|d| d.id != id).map(|gone| !gone.is_empty())
    }
    /// The IDs of the devices that were not here for a long time.
    pub fn forget(&self, now: u64) -> io::Result<Vec<String>> {
        self.keep(|d| d.used + FORGET > now)
    }
    fn keep(&self, stays: impl Fn(&Device) -> bool) -> io::Result<Vec<String>> {
        let gone: Vec<String> = self.list().into_iter().filter(|d| !stays(d)).map(|d| d.id).collect();
        if !gone.is_empty() {
            self.change(|a| {
                a.devices.retain(|d| !gone.contains(&d.id));
                a.registration = seal::random();
                a.generation += 1;
            })?;
        }
        Ok(gone)
    }
    /// True only the first time.
    pub fn advise(&self) -> bool {
        !self.all.lock().unwrap().advised && self.change(|a| a.advised = true).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_stay_and_a_revocation_changes_the_key() {
        let file = std::env::temp_dir().join(format!("soraoto-devices-{}.json", crate::config::random(8)));
        let first = Devices::open(file.clone()).unwrap();
        let (a, b) = (Grant::new(), Grant::new());
        first.add(&a, "iPhone").unwrap();
        first.add(&b, "iPad").unwrap();
        let again = Devices::open(file.clone()).unwrap();
        assert!(again.secret() == first.secret() && again.key(&hex(&a.id)) == Some(a.key) && again.list().len() == 2);
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);
        let before = again.registration_key();
        assert!(!again.revoke("nobody").unwrap() && again.registration_key() == before);
        assert!(again.revoke(&hex(&a.id)).unwrap() && again.key(&hex(&a.id)).is_none());
        assert!(again.registration_key() != before && again.registration().get("generation").int() == Some(2));
        assert!(again.forget(now()).unwrap().is_empty());
        assert_eq!(again.forget(now() + FORGET + 1000).unwrap(), [hex(&b.id)]);
        assert!(again.is_empty() && again.registration().get("generation").int() == Some(3));
        assert!(again.advise() && !again.advise());
        let _ = fs::remove_file(&file);
    }
}
