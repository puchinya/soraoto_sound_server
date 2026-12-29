//! How much each device sent and received, and on which way. It stays on this computer.
use crate::shelf::{now, write_whole};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf, sync::Mutex};

const DAY: u64 = 86_400_000;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Route {
    /// In one network.
    Lan,
    Direct,
    /// Through TURN, which costs the owner of the broker.
    Relay,
}
impl Route {
    pub fn name(self) -> &'static str {
        match self {
            Self::Lan => "lan",
            Self::Direct => "direct",
            Self::Relay => "relay",
        }
    }
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bytes {
    pub sent: u64,
    pub received: u64,
}
/// One connection of a device.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub device: String,
    pub name: String,
    /// Milliseconds since 1970.
    pub began: u64,
    /// The end, or when it was seen the last time.
    pub until: u64,
    /// Why it ended. None while it is there, and after the server was killed.
    pub end: Option<String>,
    #[serde(default)]
    pub lan: Bytes,
    #[serde(default)]
    pub direct: Bytes,
    #[serde(default)]
    pub relay: Bytes,
}
impl Record {
    pub fn add(&mut self, route: Route, more: Bytes) {
        let to = match route {
            Route::Lan => &mut self.lan,
            Route::Direct => &mut self.direct,
            Route::Relay => &mut self.relay,
        };
        to.sent += more.sent;
        to.received += more.received;
    }
}

/// One line of JSON for each connection.
pub struct Traffic {
    file: PathBuf,
    days: u64,
    all: Mutex<Vec<Record>>,
}
impl Traffic {
    pub fn open(file: PathBuf, days: u64) -> io::Result<Self> {
        let all = match fs::read_to_string(&file) {
            Ok(t) => t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Self { file, days, all: Mutex::new(all) })
    }
    /// The oldest first.
    pub fn list(&self) -> Vec<Record> {
        self.all.lock().unwrap().clone()
    }
    /// Writes the record of a connection, or its next state.
    pub fn put(&self, r: Record) -> io::Result<()> {
        let mut all = self.all.lock().unwrap();
        match all.iter_mut().find(|o| o.began == r.began && o.device == r.device) {
            Some(o) => *o = r,
            None => all.push(r),
        }
        self.write(&mut all)
    }
    /// Lets go of what is too old.
    pub fn tidy(&self) -> io::Result<()> {
        self.write(&mut self.all.lock().unwrap())
    }
    fn write(&self, all: &mut Vec<Record>) -> io::Result<()> {
        let first = now().saturating_sub(self.days * DAY);
        all.retain(|r| r.until >= first);
        if all.is_empty() && !self.file.exists() {
            return Ok(());
        }
        let text: String = all.iter().map(|r| serde_json::to_string(r).unwrap() + "\n").collect();
        write_whole(&self.file, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn records_stay_and_old_ones_go() {
        let file = std::env::temp_dir().join(format!("soraoto-traffic-{}.jsonl", crate::config::random(8)));
        let (t, now) = (Traffic::open(file.clone(), 90).unwrap(), now());
        t.tidy().unwrap();
        assert!(!file.exists());
        let mut r = Record { device: "a".into(), name: "iPhone".into(), began: now, until: now, ..Default::default() };
        r.add(Route::Lan, Bytes { sent: 5, received: 1 });
        t.put(r.clone()).unwrap();
        r.add(Route::Relay, Bytes { sent: 7, received: 2 });
        r.end = Some("closed".into());
        t.put(r.clone()).unwrap();
        t.put(Record { device: "b".into(), began: 1, until: now - 91 * DAY, ..Default::default() }).unwrap();
        fs::write(&file, fs::read_to_string(&file).unwrap() + "{\"half").unwrap();
        assert_eq!(Traffic::open(file.clone(), 90).unwrap().list(), [r]);
        let _ = fs::remove_file(&file);
    }
}
