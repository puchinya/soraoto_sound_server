//! From the notes and words of a phrase to the score of VOICEVOX, and the changes of its query. All times are frames.
use plugin::{Answer, invalid};
use protocol::{Value, map};
use serde_json::{Value as Json, json};

pub const FRAMES: f64 = 93.75;
/// Silence before the first note. A consonant sounds in it before its note begins.
pub const BEFORE: usize = 47;
/// Silence after the last note, for its end.
pub const AFTER: usize = 24;
const PITCH: i128 = 1;
const VOICE_VOLUME: u32 = 5;

/// Values over time, from the start of the phrase.
pub struct Lane {
    hz: f64,
    values: Vec<f64>,
}
impl Lane {
    pub fn at(&self, seconds: f64) -> f64 {
        let i = (seconds * self.hz).floor().max(0.0) as usize;
        self.values.get(i).or(self.values.last()).copied().unwrap_or(0.0)
    }
    /// On the line from one value to the next.
    fn between(&self, seconds: f64) -> f64 {
        let at = (seconds * self.hz).max(0.0);
        let [now, next] = [0, 1].map(|n| self.values.get(at as usize + n).or(self.values.last()).copied().unwrap_or(0.0));
        now + (next - now) * at.fract()
    }
}
pub struct Note {
    from: usize,
    to: usize,
    pitch: f64,
    velocity: f64,
    /// Semitones by frame, from the start of the phrase.
    bends: Vec<(usize, f64)>,
    /// Requested phoneme timing offsets (index in note, offset in request sample_rate samples).
    phonemes: Vec<(u32, i32)>,
}
pub struct Phrase {
    pub rate: f64,
    pub length: usize,
    pub notes: Vec<Note>,
    /// The words of each note, one sound each.
    sounds: Vec<Vec<String>>,
    /// The words that cannot be sung, by their note. It has no sounds, and neither have the notes that hold it.
    unread: Vec<(usize, String)>,
    lanes: Vec<(u32, Lane)>,
}

const VOWELS: [(&str, &str); 6] = [
    ("ア", "アァカガサザタダナハバパマヤャラワヮヵ"),
    ("イ", "イィキギシジチヂニヒビピミリヰ"),
    ("ウ", "ウゥクグスズツヅヌフブプムユュルヴ"),
    ("エ", "エェケゲセゼテデネヘベペメレヱヶ"),
    ("オ", "オォコゴソゾトドノホボポモヨョロヲ"),
    ("ン", "ン"),
];
fn katakana(c: char) -> char {
    if ('ぁ'..='ゖ').contains(&c) { char::from_u32(c as u32 + 0x60).unwrap_or(c) } else { c }
}
fn vowel(sound: &str) -> Option<&'static str> {
    let last = sound.chars().last()?;
    VOWELS.iter().find(|(_, all)| all.contains(last)).map(|(v, _)| *v)
}
/// One text for each sound, or nothing where the words cannot be sung. Signs around the words do not sound.
fn sounds(reading: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for c in reading.chars().map(katakana) {
        match c {
            'ー' | '〜' | '~' => {
                let v = out.last().and_then(|s| vowel(s))?;
                out.push(v.into());
            }
            'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' | 'ャ' | 'ュ' | 'ョ' | 'ヮ' if !out.is_empty() => out.last_mut().unwrap().push(c),
            'ァ'..='ヺ' => out.push(match c {
                'ヂ' => "ジ".into(),
                'ヅ' => "ズ".into(),
                'ヲ' => "オ".into(),
                c => c.to_string(),
            }),
            c if c.is_alphanumeric() => return None,
            _ => {}
        }
    }
    out.iter().all(|s| serde_json::from_value::<voicevox_core::Note>(json!({ "key": 60, "frame_length": 1, "lyric": s })).is_ok()).then_some(out)
}

impl Phrase {
    pub fn read(request: &Value) -> Answer<Self> {
        let wrong = || invalid("the request is not complete");
        let rate = request.get("sample_rate").number().filter(|r| *r >= 8000.0).ok_or_else(wrong)?;
        let length = request.get("length").int().ok_or_else(wrong)? as usize;
        let frame = |v: &Value| v.number().map(|s| (s / rate * FRAMES).round().max(0.0) as usize).ok_or_else(wrong);
        let mut phrase = Phrase { rate, length, notes: Vec::new(), sounds: Vec::new(), unread: Vec::new(), lanes: Vec::new() };
        // What is left of a word for the notes that hold it.
        let (mut word, mut silent): (Vec<String>, bool) = (Vec::new(), false);
        for n in request.get("notes").list() {
            let (from, to) = (frame(n.get("start"))?, frame(n.get("end"))?);
            if let Some(last) = phrase.notes.last_mut() {
                if from <= last.from {
                    return Err(invalid("同時に鳴る2つの音は歌えません"));
                }
                last.to = last.to.min(from);
            }
            let lyric = n.get("lyric");
            let (index, count) = (lyric.get("index").int().unwrap_or(0), lyric.get("count").int().unwrap_or(1));
            if index == 0 {
                let reading = lyric.get("reading").text().unwrap_or("ラ");
                let read = sounds(reading);
                silent = read.is_none();
                if silent {
                    phrase.unread.push((phrase.notes.len(), reading.into()));
                }
                word = read.unwrap_or_default();
                if word.is_empty() && !silent {
                    word.push("ラ".into());
                }
                word.reverse();
            }
            // Each note takes one sound, the last one all that are left, and a note without one holds the vowel.
            let mut own = Vec::new();
            while let Some(s) = word.pop() {
                own.push(s);
                if index + 1 < count {
                    break;
                }
            }
            if own.is_empty() && !silent {
                let before = phrase.sounds.last().and_then(|s| s.last()).and_then(|s| vowel(s)).unwrap_or("ア");
                own.push(before.into());
            }
            let bends = n.get("curves").list().iter().filter(|c| c.get("expression").int() == Some(PITCH)).flat_map(|c| c.get("points").list());
            let bends = bends.map(|p| Ok((frame(p.list().first().ok_or_else(wrong)?)?, p.list().get(1).and_then(Value::number).ok_or_else(wrong)?))).collect::<Answer<Vec<_>>>()?;
            let phonemes = n
                .get("phonemes")
                .list()
                .iter()
                .filter_map(|p| {
                    let index = u32::try_from(p.get("index").int()?).ok()?;
                    let offset = i32::try_from(p.get("offset").int()?).ok()?;
                    Some((index, offset))
                })
                .collect();
            phrase.notes.push(Note { from, to: to.max(from + 1), pitch: n.get("pitch").number().ok_or_else(wrong)?, velocity: n.get("velocity").number().unwrap_or(0.8), bends, phonemes });
            phrase.sounds.push(own);
        }
        if phrase.notes.is_empty() {
            return Err(wrong());
        }
        for p in request.get("parameters").list() {
            let (Some(id), Some(hz)) = (p.get("id").int(), p.get("control_hz").number()) else { return Err(wrong()) };
            phrase.lanes.push((id as u32, Lane { hz, values: p.get("values").list().iter().filter_map(Value::number).collect() }));
        }
        Ok(phrase)
    }
    pub fn lane(&self, id: u32, usual: f64, seconds: f64) -> f64 {
        self.lanes.iter().find(|l| l.0 == id).map_or(usual, |l| l.1.at(seconds))
    }
    /// A lane for sound of so many seconds that begins `lead` seconds before the phrase: its values in a second, and the values.
    pub fn volume(&self, id: u32, lead: f64, seconds: f64) -> (f32, Vec<f32>) {
        let Some((_, lane)) = self.lanes.iter().find(|l| l.0 == id) else { return (0.0, Vec::new()) };
        // The last value holds, so one is enough where nothing moves.
        let mut all: Vec<f32> = (0..=(seconds * lane.hz).ceil() as usize).map(|i| lane.between(i as f64 / lane.hz - lead) as f32).collect();
        while all.len() > 1 && all[all.len() - 1] == all[all.len() - 2] {
            all.pop();
        }
        if all == [0.0] { (0.0, Vec::new()) } else { (lane.hz as f32, all) }
    }
    /// Seconds in the phrase of a frame of the score.
    fn seconds(frame: usize) -> f64 {
        (frame as f64 - BEFORE as f64) / FRAMES
    }
    fn key(&self, n: &Note, shift: f64) -> i64 {
        (n.pitch.round() - shift.round()).clamp(0.0, 127.0) as i64
    }

    /// The score, sung `shift` semitones lower, so that the teacher is where it sings well.
    pub fn score(&self, shift: f64) -> Json {
        let rest = |n: usize| json!({ "key": null, "frame_length": n, "lyric": "" });
        let (mut out, mut at) = (vec![rest(BEFORE)], 0);
        // A note that cannot be sung is a rest.
        for (note_idx, (n, sounds)) in self.notes.iter().zip(&self.sounds).enumerate().filter(|(_, (_, s))| !s.is_empty()) {
            if n.from > at {
                out.push(rest(n.from - at));
            }
            let (key, long, id) = (self.key(n, shift), n.to - n.from, note_idx.to_string());
            // More sounds than frames cannot be told apart.
            let count = sounds.len().min(long);
            for (i, s) in sounds.iter().take(count).enumerate() {
                out.push(json!({ "id": id, "key": key, "frame_length": long * (i + 1) / count - long * i / count, "lyric": s }));
            }
            at = n.to;
        }
        out.push(rest(self.frames() - BEFORE - at));
        json!({ "notes": out })
    }
    /// How long the score is.
    pub fn frames(&self) -> usize {
        BEFORE + self.notes.last().map_or(0, |n| n.to) + AFTER
    }
    /// Nothing of it can be sung.
    pub fn is_silent(&self) -> bool {
        self.sounds.iter().all(Vec::is_empty)
    }
    /// Puts the words that were not read among the phonemes, each over its whole note (spec §31.16).
    pub fn with_unread(&self, mut phonemes: Vec<Value>) -> Vec<Value> {
        for (note, words) in &self.unread {
            let [from, to] = [self.notes[*note].from, self.notes[*note].to].map(|f| self.sample_of(f + BEFORE));
            let at = phonemes.iter().position(|p| p.get("note").int() > Some(*note as i128)).unwrap_or(phonemes.len());
            phonemes.insert(at, map! {
                "note" => *note as u32,
                "index" => 0u32,
                "phoneme" => words.as_str(),
                "start" => from,
                "end" => to,
                "base_start" => from,
                "base_end" => to,
                "unread" => true,
            });
        }
        phonemes
    }
    fn sample_of(&self, frame: usize) -> i32 {
        ((frame as f64 - BEFORE as f64) / FRAMES * self.rate).round() as i32
    }
    fn offset_frames(&self, note: usize, index: u32) -> i64 {
        self.notes[note]
            .phonemes
            .iter()
            .rev()
            .find(|(i, _)| *i == index)
            .map_or(0, |(_, off)| (*off as f64 / self.rate * FRAMES).round() as i64)
    }
    /// Applies requested phoneme offsets (spec §31.16) to VOICEVOX `query.phonemes` while preserving total frames
    /// and ordering, returning whether any frame length changed and the CBOR phoneme positions in request samples.
    pub fn place_phonemes(&self, query_phonemes: &mut [Json]) -> (bool, Vec<Value>) {
        let m = query_phonemes.len();
        if m == 0 {
            return (false, Vec::new());
        }
        let mut len = Vec::with_capacity(m);
        let mut note_of = Vec::with_capacity(m);
        let mut counts = vec![0usize; self.notes.len()];
        let mut idx_in_note = vec![0usize; m];
        for (k, p) in query_phonemes.iter().enumerate() {
            len.push(p["frame_length"].as_u64().unwrap_or(0) as usize);
            let note = p["note_id"].as_str().and_then(|s| s.parse::<usize>().ok()).filter(|&n| n < self.notes.len());
            if let Some(n) = note {
                idx_in_note[k] = counts[n];
                counts[n] += 1;
            }
            note_of.push(note);
        }

        let mut base_b = Vec::with_capacity(m + 1);
        base_b.push(0usize);
        for &l in &len {
            base_b.push(base_b.last().unwrap() + l);
        }
        let min_len: Vec<usize> = len.iter().map(|&l| l.min(1)).collect();

        // Spec §31.16: boundary between adjacent phonemes moves with the following phoneme's start;
        // an offset at `index == count` moves the end of the note's last phoneme when a rest follows.
        let mut delta = vec![0i64; m + 1];
        for j in 1..m {
            delta[j] = match (note_of[j - 1], note_of[j]) {
                (_, Some(n)) => self.offset_frames(n, idx_in_note[j] as u32),
                (Some(n), None) => self.offset_frames(n, counts[n] as u32),
                (None, None) => 0,
            };
        }

        // Apply rightward shifts right-to-left and leftward shifts left-to-right so each moved boundary
        // uses available room without crossing untouched neighbors or breaking phoneme ordering.
        let mut b = base_b.clone();
        for j in (1..m).rev() {
            if delta[j] > 0 {
                let hi = (b[j + 1] - min_len[j]) as i64;
                b[j] = (base_b[j] as i64 + delta[j]).min(hi).max(base_b[j] as i64) as usize;
            }
        }
        for j in 1..m {
            if delta[j] < 0 {
                let lo = (b[j - 1] + min_len[j - 1]) as i64;
                b[j] = (base_b[j] as i64 + delta[j]).max(lo).min(base_b[j] as i64) as usize;
            }
        }

        let changed = b != base_b;
        if changed {
            for k in 0..m {
                query_phonemes[k]["frame_length"] = json!(b[k + 1] - b[k]);
            }
        }

        let mut out = Vec::new();
        for k in 0..m {
            let Some(n) = note_of[k] else { continue };
            let name = query_phonemes[k]["phoneme"].as_str().unwrap_or("");
            if name.is_empty() {
                continue;
            }
            out.push(map! {
                "note" => n as u32,
                "index" => idx_in_note[k] as u32,
                "phoneme" => name,
                "start" => self.sample_of(b[k]),
                "end" => self.sample_of(b[k + 1]),
                "base_start" => self.sample_of(base_b[k]),
                "base_end" => self.sample_of(base_b[k + 1]),
            });
        }
        (changed, out)
    }
    /// The note of a frame. A consonant and the end belong to the note beside them.
    fn note(&self, frame: usize) -> &Note {
        let t = frame.saturating_sub(BEFORE);
        self.notes.iter().rev().find(|n| n.from <= t).unwrap_or(&self.notes[0])
    }
    /// Puts the pitch of the song and the amount of movement into the pitch that the teacher made.
    pub fn bend(&self, f0: &mut [f64], shift: f64) {
        for (i, f) in f0.iter_mut().enumerate().filter(|(_, f)| **f > 0.0) {
            let (n, seconds) = (self.note(i), Self::seconds(i));
            let sung = 12.0 * (*f / 440.0).log2() + 69.0 - self.key(n, shift) as f64;
            let bend = n.bends.iter().rev().find(|b| b.0 + BEFORE <= i).map_or(0.0, |b| b.1);
            let pitch = n.pitch + sung * self.lane(2, 100.0, seconds) / 100.0 + bend;
            *f = 440.0 * ((pitch - 69.0) / 12.0).exp2();
        }
    }
    /// Puts the velocities and the amount of loudness into the loudness that the teacher made.
    pub fn weigh(&self, volume: &mut [f64]) {
        let loud: Vec<f64> = volume.iter().copied().filter(|v| *v > 1e-3).map(f64::ln).collect();
        if loud.is_empty() {
            return;
        }
        let mean = loud.iter().sum::<f64>() / loud.len() as f64;
        for (i, v) in volume.iter_mut().enumerate().filter(|(_, v)| **v > 1e-3) {
            let amount = self.lane(3, 100.0, Self::seconds(i)) / 100.0;
            // Silence stays silence: only what sounds comes nearer to the mean or goes away from it.
            let level = v.ln() - mean;
            let level = if level > -2.0 { level * amount } else { level + 2.0 - 2.0 * amount };
            *v = (mean + level + (self.note(i).velocity - 0.8) * 2.3 * amount).exp();
        }
    }
    /// Applies voice volume (`voice_volume`, dB) to the frame volume before synthesis, matching VOICEVOX's `volumeRangeAdjustment`.
    pub fn project(&self, volume: &mut [f64]) {
        let Some((_, lane)) = self.lanes.iter().find(|l| l.0 == VOICE_VOLUME) else { return };
        for (i, v) in volume.iter_mut().enumerate() {
            let db = lane.between(Self::seconds(i));
            *v = (*v * 10f64.powf(db / 20.0)).max(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::map;
    fn note(from: f64, to: f64, pitch: f64, words: Option<(&str, u32, u32)>) -> Value {
        let lyric = words.map(|(r, i, n)| map! { "reading" => r, "index" => i, "count" => n });
        map! { "start" => from * 48000.0, "end" => to * 48000.0, "pitch" => pitch, "velocity" => 0.8, "lyric" => lyric, "curves" => Vec::<Value>::new() }
    }
    fn phrase(notes: Vec<Value>) -> Answer<Phrase> {
        Phrase::read(&map! { "sample_rate" => 48000.0, "length" => 96000u32, "notes" => notes })
    }
    fn sung(p: &Phrase) -> String {
        p.score(0.0)["notes"].as_array().unwrap().iter().map(|n| format!("{}{}", n["lyric"].as_str().unwrap(), n["frame_length"])).collect::<Vec<_>>().join(" ")
    }
    #[test]
    fn the_volume_begins_with_the_sound() {
        let mut p = phrase(vec![note(0.0, 1.0, 60.0, None)]).unwrap();
        p.lanes = vec![(4, Lane { hz: 10.0, values: vec![-6.0, -4.0, 0.0] }), (5, Lane { hz: 10.0, values: vec![0.0; 9] })];
        assert_eq!(p.volume(4, 0.2, 9.0), (10.0, vec![-6.0, -6.0, -6.0, -4.0, 0.0]));
        assert_eq!(p.volume(4, 0.25, 9.0).1, [-6.0, -6.0, -6.0, -5.0, -2.0, 0.0]);
        assert_eq!(p.volume(4, 0.0, 0.1).1, [-6.0, -4.0]);
        assert_eq!([p.volume(5, 0.2, 9.0), p.volume(6, 0.2, 9.0)], [(0.0, vec![]), (0.0, vec![])]);
    }
    #[test]
    fn words_go_to_the_notes() {
        let p = phrase(vec![note(0.0, 1.0, 60.0, Some(("きょう", 0, 1))), note(1.0, 1.32, 62.0, None), note(1.64, 2.0, 62.0, Some(("らー", 0, 1)))]).unwrap();
        assert_eq!(sung(&p), "47 キョ47 ウ47 ラ30 30 ラ17 ア17 24");
        // A word over three notes.
        let p = phrase((0..3).map(|i| note(i as f64 * 0.32, (i + 1) as f64 * 0.32, 60.0, Some(("さく", i, 3)))).collect()).unwrap();
        assert_eq!(sung(&p), "47 サ30 ク30 ウ30 24");
        assert!(sounds("っん、ヴァ!").unwrap() == ["ッ", "ン", "ヴァ"]);
    }
    #[test]
    fn what_cannot_be_sung_is_silent_and_told() {
        for word in ["hello", "歌", "ー"] {
            let p = phrase(vec![note(0.0, 0.32, 60.0, Some(("さ", 0, 1))), note(0.32, 0.64, 60.0, Some((word, 0, 2))), note(0.64, 0.96, 60.0, Some((word, 1, 2))), note(0.96, 1.28, 60.0, Some(("く", 0, 1)))]).unwrap();
            assert_eq!(sung(&p), "47 サ30 60 ク30 24", "{word}");
            let other = |note: u32| map! { "note" => note, "index" => 0u32, "phoneme" => "a" };
            let all = p.with_unread(vec![other(0), other(3)]);
            assert_eq!(all.iter().map(|x| x.get("note").int().unwrap()).collect::<Vec<_>>(), [0, 1, 3], "{word}");
            assert_eq!(all[1].get("phoneme").text(), Some(word));
            assert_eq!(all[1].get("unread"), &Value::from(true));
            assert_eq!([all[1].get("start").int(), all[1].get("end").int()], [Some(15360), Some(30720)]);
            assert!(!p.is_silent());
        }
        // At the end, the length stays.
        let p = phrase(vec![note(0.0, 0.32, 60.0, Some(("さ", 0, 1))), note(0.32, 0.64, 60.0, Some(("歌", 0, 1)))]).unwrap();
        assert_eq!(sung(&p), "47 サ30 54");
        assert!(phrase(vec![note(0.0, 1.0, 60.0, Some(("歌", 0, 1)))]).unwrap().is_silent());
        assert!(phrase(vec![note(0.0, 1.0, 60.0, None), note(0.0, 1.0, 64.0, None)]).is_err());
    }
    #[test]
    fn the_pitch_is_that_of_the_song() {
        let p = phrase(vec![note(0.0, 1.0, 60.5, None)]).unwrap();
        // The teacher sang four semitones lower, and half a semitone too high.
        let mut f0 = vec![440.0 * ((57.5f64 - 69.0) / 12.0).exp2(); 100];
        p.bend(&mut f0, 4.0);
        let pitch = 12.0 * (f0[60] / 440.0).log2() + 69.0;
        assert!((pitch - 61.0).abs() < 1e-9, "{pitch}");
    }
    #[test]
    fn negative_key_range_raises_teacher_score_for_low_notes() {
        let p = phrase(vec![note(0.0, 1.0, 48.0, None)]).unwrap();
        // Lower key_range (-17) asks the teacher to sing 17 semitones higher (C3 -> F4), then shifts pitch back to C3.
        assert_eq!(p.score(-17.0)["notes"][1]["key"].as_i64(), Some(65));
        assert_eq!(p.score(12.0)["notes"][1]["key"].as_i64(), Some(36));
        let mut f0 = vec![440.0 * ((65.25f64 - 69.0) / 12.0).exp2(); 100];
        p.bend(&mut f0, -17.0);
        let pitch = 12.0 * (f0[60] / 440.0).log2() + 69.0;
        assert!((pitch - 48.25).abs() < 1e-9, "{pitch}");
    }
    #[test]
    fn voice_volume_scales_query_volume_in_db() {
        let mut p = phrase(vec![note(0.0, 1.0, 60.0, None)]).unwrap();
        // 1 Hz lane: 0 dB at t=0s, +6 dB at t=1s, -6 dB at t=2s.
        p.lanes = vec![(VOICE_VOLUME, Lane { hz: 1.0, values: vec![0.0, 6.0, -6.0] })];
        // Frame indices: BEFORE (t=0s), BEFORE+94 (~t=1s), BEFORE+188 (~t=2s), plus silence frame.
        let mut vol = vec![0.5; BEFORE + 200];
        vol[0] = 0.0;
        p.project(&mut vol);
        assert_eq!(vol[0], 0.0);
        assert!((vol[BEFORE] - 0.5).abs() < 1e-6);
        let at_1s = 0.5 * 10f64.powf(6.0 / 20.0);
        assert!((vol[BEFORE + 94] - at_1s).abs() < 0.01, "{} vs {at_1s}", vol[BEFORE + 94]);
        let at_2s = 0.5 * 10f64.powf(-6.0 / 20.0);
        assert!((vol[BEFORE + 188] - at_2s).abs() < 0.01, "{} vs {at_2s}", vol[BEFORE + 188]);
    }
    #[test]
    fn phoneme_offsets_move_boundaries_and_preserve_order() {
        // Two notes separated by a rest: note 0 has [k, o], note 1 has [a].
        let mut n0 = note(0.0, 0.5, 60.0, Some(("コ", 0, 1)));
        let Value::Map(m0) = &mut n0 else { unreachable!() };
        // Move k earlier by 5 frames (~2560 samples @ 48kHz), move end of o later by 3 frames (~1536 samples),
        // and ignore out-of-range index 9.
        let five = (5.0 / FRAMES * 48000.0).round() as i32;
        let three = (3.0 / FRAMES * 48000.0).round() as i32;
        m0.push(("phonemes".into(), Value::List(vec![
            map! { "index" => 0u32, "offset" => -five },
            map! { "index" => 2u32, "offset" => three },
            map! { "index" => 9u32, "offset" => five },
        ])));
        let mut n1 = note(0.7, 1.2, 62.0, Some(("ア", 0, 1)));
        let Value::Map(m1) = &mut n1 else { unreachable!() };
        // Extreme negative offset on note 1 start must clamp without colliding with note 0.
        m1.push(("phonemes".into(), Value::List(vec![map! { "index" => 0u32, "offset" => -480000i32 }])));
        let p = phrase(vec![n0, n1]).unwrap();
        let mut q = vec![
            json!({ "phoneme": "pau", "frame_length": 45, "note_id": null }),
            json!({ "phoneme": "k", "frame_length": 4, "note_id": "0" }),
            json!({ "phoneme": "o", "frame_length": 45, "note_id": "0" }),
            json!({ "phoneme": "pau", "frame_length": 19, "note_id": null }),
            json!({ "phoneme": "a", "frame_length": 47, "note_id": "1" }),
            json!({ "phoneme": "pau", "frame_length": 24, "note_id": null }),
        ];
        let total_before: u64 = q.iter().map(|x| x["frame_length"].as_u64().unwrap()).sum();
        let (changed, placed) = p.place_phonemes(&mut q);
        assert!(changed);
        let total_after: u64 = q.iter().map(|x| x["frame_length"].as_u64().unwrap()).sum();
        assert_eq!(total_before, total_after);
        assert!(q.iter().all(|x| x["frame_length"].as_u64().unwrap() >= 1));
        // pau(0) shrank by 5 -> 40, k grew by 5 -> 9, o grew by 3 -> 48, mid pau clamped to 1, a absorbed remaining 15 -> 62.
        assert_eq!(q[0]["frame_length"].as_u64(), Some(40));
        assert_eq!(q[1]["frame_length"].as_u64(), Some(9));
        assert_eq!(q[2]["frame_length"].as_u64(), Some(48));
        assert_eq!(q[3]["frame_length"].as_u64(), Some(1));
        assert_eq!(q[4]["frame_length"].as_u64(), Some(62));
        assert_eq!(q[5]["frame_length"].as_u64(), Some(24));
        assert_eq!(placed.len(), 3);
        assert_eq!(placed[0].get("phoneme").text(), Some("k"));
        assert_eq!(placed[0].get("note").int(), Some(0));
        assert_eq!(placed[0].get("index").int(), Some(0));
        assert!(placed[0].get("start").int().unwrap() < placed[0].get("base_start").int().unwrap());
        assert_eq!(placed[1].get("phoneme").text(), Some("o"));
        assert_eq!(placed[1].get("index").int(), Some(1));
        assert!(placed[1].get("end").int().unwrap() > placed[1].get("base_end").int().unwrap());
        assert_eq!(placed[2].get("note").int(), Some(1));
        assert_eq!(placed[2].get("index").int(), Some(0));
        assert!(placed[2].get("start").int().unwrap() >= placed[1].get("end").int().unwrap());
    }
}
