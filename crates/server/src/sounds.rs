//! The sound of phrases that was made already (spec §71.7). It is only in memory, small, and apart for each device.
use protocol::{LAST, PACKED, pack, sound};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// How long the sound of a device stays after its line ended.
pub const STAYS: Duration = Duration::from_secs(600);

/// A sound as a line that packs its contents sends it.
#[derive(Clone)]
pub struct Kept {
    pub body: Arc<Vec<u8>>,
    /// `LAST`, with `PACKED` when the sound became smaller.
    pub flags: u8,
}
impl Kept {
    pub fn new(sound: Vec<u8>) -> Self {
        match pack::pack(sound::filter(&sound).as_ref().unwrap_or(&sound)) {
            Some(small) => Self { body: Arc::new(small), flags: LAST | PACKED },
            None => Self { body: Arc::new(sound), flags: LAST },
        }
    }
    /// The sound as its instrument gave it.
    pub fn plain(&self) -> Vec<u8> {
        if self.flags & PACKED == 0 {
            return self.body.to_vec();
        }
        let whole = pack::open(&self.body, usize::MAX).expect("what we packed ourselves");
        sound::unfilter(&whole).unwrap_or(whole)
    }
}

#[derive(Default)]
struct Shelf {
    all: HashMap<String, (Kept, u64)>,
    bytes: u64,
    /// Lines that are open, and when the last one ended.
    lines: usize,
    left: Option<Instant>,
}
impl Shelf {
    /// What was not used for the longest time goes first.
    fn shrink(&mut self, most: u64) {
        while self.bytes > most {
            let Some(key) = self.all.iter().min_by_key(|(_, (_, used))| used).map(|(k, _)| k.clone()) else { return };
            self.bytes -= self.all.remove(&key).map_or(0, |(k, _)| k.body.len() as u64);
        }
    }
}
#[derive(Default)]
struct State {
    /// By the device. The sites on this computer share the one without a name.
    shelves: HashMap<String, Shelf>,
    /// Counts what is used, as a clock.
    now: u64,
}
#[derive(Default)]
pub struct Sounds(Mutex<State>);
impl Sounds {
    /// A line of this device is there. `devices` may have sound at once, so that of the ones that left longest ago goes.
    pub fn enter(&self, id: &str, devices: usize) {
        let mut s = self.0.lock().unwrap();
        let own = s.shelves.entry(id.into()).or_default();
        own.lines += 1;
        own.left = None;
        while s.shelves.keys().filter(|k| !k.is_empty()).count() > devices {
            let Some(old) = s.shelves.iter().filter(|(k, v)| !k.is_empty() && v.lines == 0).min_by_key(|(_, v)| v.left).map(|(k, _)| k.clone()) else { return };
            s.shelves.remove(&old);
        }
    }
    pub fn leave(&self, id: &str) {
        if let Some(own) = self.0.lock().unwrap().shelves.get_mut(id) {
            own.lines = own.lines.saturating_sub(1);
            if own.lines == 0 {
                own.left = Some(Instant::now());
            }
        }
    }
    /// Lets go of what devices left behind `stays` ago.
    pub fn tidy(&self, stays: Duration) {
        self.0.lock().unwrap().shelves.retain(|_, s| s.left.is_none_or(|l| l.elapsed() < stays));
    }
    /// The device may not come any more. What its last calls still make is not kept either.
    pub fn forget(&self, id: &str) {
        self.0.lock().unwrap().shelves.remove(id);
    }
    pub fn get(&self, id: &str, key: &str) -> Option<Kept> {
        let mut s = self.0.lock().unwrap();
        s.now += 1;
        let now = s.now;
        let (kept, used) = s.shelves.get_mut(id)?.all.get_mut(key)?;
        *used = now;
        Some(kept.clone())
    }
    /// `most` are the bytes that one device may have.
    pub fn put(&self, id: &str, key: String, kept: Kept, most: u64) {
        let mut s = self.0.lock().unwrap();
        s.now += 1;
        let now = s.now;
        let Some(own) = s.shelves.get_mut(id) else { return };
        let size = kept.body.len() as u64;
        if size > most {
            return;
        }
        own.bytes += size;
        own.bytes -= own.all.insert(key, (kept, now)).map_or(0, |(k, _)| k.body.len() as u64);
        own.shrink(most);
    }
    pub fn limit(&self, most: u64) {
        self.0.lock().unwrap().shelves.values_mut().for_each(|s| s.shrink(most));
    }
    /// Bytes of all devices.
    pub fn bytes(&self) -> u64 {
        self.0.lock().unwrap().shelves.values().map(|s| s.bytes).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sound(samples: usize) -> Vec<u8> {
        let wave = (0..samples).map(|i| ((i as f64 * 0.03).sin() * 9000.0) as i16).collect();
        sound::Sound { lead: 3, rate: 24000.0, samples: sound::Samples::S16(vec![Arc::new(wave)]), gain_hz: 50.0, gain: vec![-1.0, 2.0], phonemes: None, outputs: Vec::new() }.encode()
    }
    fn raw(bytes: usize) -> Kept {
        Kept { body: Arc::new(vec![0; bytes]), flags: LAST }
    }
    #[test]
    fn a_sound_is_small_and_comes_back() {
        let whole = sound(20_000);
        let kept = Kept::new(whole.clone());
        assert!(kept.flags == LAST | PACKED && kept.body.len() < whole.len() / 2 && kept.plain() == whole);
        let short = Kept::new(sound(4));
        assert!(short.flags == LAST && short.plain() == sound(4));
    }
    #[test]
    fn old_sound_goes_first_and_devices_are_apart() {
        let s = Sounds::default();
        s.enter("a", 2);
        s.enter("b", 2);
        s.put("b", "x".into(), raw(9), 20);
        s.put("a", "x".into(), raw(9), 20);
        s.put("a", "y".into(), raw(9), 20);
        assert!(s.get("a", "x").is_some());
        s.put("a", "z".into(), raw(9), 20);
        assert!(s.get("a", "y").is_none() && s.get("a", "x").is_some() && s.get("a", "z").is_some() && s.get("b", "x").is_some());
        // The same sound again takes no more room, and one that is too large pushes nothing out.
        s.put("a", "z".into(), raw(9), 20);
        s.put("a", "huge".into(), raw(21), 20);
        assert!(s.get("a", "huge").is_none() && s.bytes() == 27);
        s.put("a", "exact".into(), raw(2), 20);
        assert_eq!(s.bytes(), 29);
        s.limit(9);
        assert!(s.bytes() == 11 && s.get("a", "exact").is_some());
    }
    #[test]
    fn what_devices_leave_behind_ends() {
        let s = Sounds::default();
        for id in ["", "a", "b"] {
            s.enter(id, 2);
            s.put(id, "x".into(), raw(1), 9);
        }
        // Two lines of one device: the older one ends after the newer one began.
        s.enter("a", 2);
        s.leave("a");
        s.tidy(Duration::ZERO);
        assert!(s.get("a", "x").is_some());
        s.leave("b");
        s.leave("a");
        s.leave("");
        s.tidy(STAYS);
        assert_eq!(s.bytes(), 3);
        // There is room for one more device, for which the one that left first goes. This computer does not count.
        s.enter("c", 2);
        assert!(s.get("b", "x").is_none() && s.get("a", "x").is_some() && s.get("", "x").is_some());
        s.enter("a", 2);
        s.tidy(Duration::ZERO);
        assert!(s.get("a", "x").is_some() && s.get("", "x").is_none());
        s.forget("a");
        s.put("a", "late".into(), raw(1), 9);
        assert_eq!(s.bytes(), 0);
    }
}
