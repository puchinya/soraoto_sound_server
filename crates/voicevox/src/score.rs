//! From the notes and words of a phrase to the score of VOICEVOX, and the changes of its query. All times are frames.
use plugin::{Answer, invalid};
use protocol::Value;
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
}
pub struct Phrase {
    pub rate: f64,
    pub length: usize,
    pub notes: Vec<Note>,
    /// The words of each note, one sound each.
    sounds: Vec<Vec<String>>,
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
/// One text for each sound. Signs around the words do not sound.
fn sounds(reading: &str) -> Answer<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for c in reading.chars().map(katakana) {
        match c {
            'ー' | '〜' | '~' => {
                let v = out.last().and_then(|s| vowel(s)).ok_or_else(|| invalid(format!("「{reading}」は歌えません。のばす音の前に、かなが要ります")))?;
                out.push(v.into());
            }
            'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' | 'ャ' | 'ュ' | 'ョ' | 'ヮ' if !out.is_empty() => out.last_mut().unwrap().push(c),
            'ァ'..='ヺ' => out.push(match c {
                'ヂ' => "ジ".into(),
                'ヅ' => "ズ".into(),
                'ヲ' => "オ".into(),
                c => c.to_string(),
            }),
            c if c.is_alphanumeric() => return Err(invalid(format!("「{reading}」は歌えません。かなで書くか、読みを付けてください(例: 歌{{うた}})"))),
            _ => {}
        }
    }
    for s in &out {
        serde_json::from_value::<voicevox_core::Note>(json!({ "key": 60, "frame_length": 1, "lyric": s })).map_err(|_| invalid(format!("「{s}」は歌えません")))?;
    }
    Ok(out)
}

impl Phrase {
    pub fn read(request: &Value) -> Answer<Self> {
        let wrong = || invalid("the request is not complete");
        let rate = request.get("sample_rate").number().filter(|r| *r >= 8000.0).ok_or_else(wrong)?;
        let length = request.get("length").int().ok_or_else(wrong)? as usize;
        let frame = |v: &Value| v.number().map(|s| (s / rate * FRAMES).round().max(0.0) as usize).ok_or_else(wrong);
        let mut phrase = Phrase { rate, length, notes: Vec::new(), sounds: Vec::new(), lanes: Vec::new() };
        // What is left of a word for the notes that hold it.
        let mut word: Vec<String> = Vec::new();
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
                word = match lyric.get("reading").text() {
                    None => vec!["ラ".into()],
                    Some(r) => sounds(r)?,
                };
                if word.is_empty() {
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
            if own.is_empty() {
                let before = phrase.sounds.last().and_then(|s| s.last()).and_then(|s| vowel(s)).unwrap_or("ア");
                own.push(before.into());
            }
            let bends = n.get("curves").list().iter().filter(|c| c.get("expression").int() == Some(PITCH)).flat_map(|c| c.get("points").list());
            let bends = bends.map(|p| Ok((frame(p.list().first().ok_or_else(wrong)?)?, p.list().get(1).and_then(Value::number).ok_or_else(wrong)?))).collect::<Answer<Vec<_>>>()?;
            phrase.notes.push(Note { from, to: to.max(from + 1), pitch: n.get("pitch").number().ok_or_else(wrong)?, velocity: n.get("velocity").number().unwrap_or(0.8), bends });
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
        for (n, sounds) in self.notes.iter().zip(&self.sounds) {
            if n.from > at {
                out.push(rest(n.from - at));
            }
            let (key, long) = (self.key(n, shift), n.to - n.from);
            // More sounds than frames cannot be told apart.
            let count = sounds.len().min(long);
            for (i, s) in sounds.iter().take(count).enumerate() {
                out.push(json!({ "key": key, "frame_length": long * (i + 1) / count - long * i / count, "lyric": s }));
            }
            at = n.to;
        }
        out.push(rest(AFTER));
        json!({ "notes": out })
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
    fn what_cannot_be_sung_is_told() {
        for word in ["hello", "歌", "ー"] {
            assert!(phrase(vec![note(0.0, 1.0, 60.0, Some((word, 0, 1)))]).is_err(), "{word}");
        }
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
}
