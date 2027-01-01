//! The engine of VOICEVOX and its voices. All instances share them, as a voice needs much memory.
use crate::score::{FRAMES, Phrase};
use plugin::{Answer, Call, invalid};
use protocol::{Failure, Value, status};
use serde_json::{Value as Json, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use voicevox_core::{
    FrameAudioQuery, Score, StyleId, StyleType,
    blocking::{Onnxruntime, Synthesizer, VoiceModelFile},
};

/// Sound that stays in the memory, so that another volume does not sing again. An official voice sounds different each time.
const KEPT: usize = 24;
const TERMS: &str = include_str!("../archive/docs/terms/voice-models.txt");

#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub id: u32,
    pub character: String,
    pub name: String,
    pub sings: bool,
    pub teaches: bool,
}
impl Style {
    /// What the `voices` command tells about this voice (spec §70.2).
    pub fn voice_description(&self) -> Option<&'static str> {
        match (self.sings, self.teaches) {
            (true, true) => Some("ソング(歌声らしい声)。音域の基準は key_range: 0"),
            (true, false) => Some("ハミング(喋り声に近い声)"),
            _ => None,
        }
    }
    /// What the `teachers` command tells about this teacher (spec §70.2). Unknown ones are omitted.
    pub fn teacher_description(&self) -> Option<&'static str> {
        match (self.sings, self.teaches) {
            (true, true) => Some("ソングの手本。音域の基準は key_range: 0"),
            _ => None,
        }
    }
}
type Styles = HashMap<PathBuf, (u64, Vec<Style>)>;
static KNOWN: Mutex<Option<Styles>> = Mutex::new(None);

fn failed(e: impl std::fmt::Display) -> Failure {
    Failure::new(status::INTERNAL, e.to_string())
}
/// What a model offers for singing. It needs no engine.
pub fn styles(path: &Path) -> Answer<Vec<Style>> {
    let size = std::fs::metadata(path)?.len();
    let mut known = KNOWN.lock().unwrap();
    let known = known.get_or_insert_default();
    if let Some((_, s)) = known.get(path).filter(|(n, _)| *n == size) {
        return Ok(s.clone());
    }
    let file = VoiceModelFile::open(path).map_err(failed)?;
    let mut all = Vec::new();
    for c in file.metas().iter() {
        for s in &c.styles {
            let (sings, teaches) = match s.r#type {
                StyleType::FrameDecode => (true, false),
                StyleType::SingingTeacher => (false, true),
                StyleType::Sing => (true, true),
                _ => continue,
            };
            all.push(Style { id: s.id.0, character: c.name.clone(), name: s.name.clone(), sings, teaches });
        }
    }
    known.insert(path.into(), (size, all.clone()));
    Ok(all)
}
/// As the terms say it, because some characters have another name there.
pub fn credit(character: &str) -> String {
    let own = TERMS.split("\n## ").find(|s| s.lines().next().is_some_and(|l| l.trim() == character));
    let said = own.and_then(|s| s.split("「VOICEVOX:").nth(1)).and_then(|s| s.split('」').next());
    format!("VOICEVOX:{}", said.unwrap_or(character))
}

struct Engine {
    synth: Arc<Synthesizer<()>>,
    loaded: Vec<PathBuf>,
}
static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);
#[derive(Clone)]
pub struct Made {
    /// As the engine gives it.
    pub audio: Arc<Vec<i16>>,
    pub rate: f64,
    /// Phoneme timings in request sample_rate samples (spec §31.16).
    pub phonemes: Vec<Value>,
}
static MADE: Mutex<Vec<(Vec<u8>, Made)>> = Mutex::new(Vec::new());

fn engine(home: &Path, model: &Path) -> Answer<Arc<Synthesizer<()>>> {
    let mut engine = ENGINE.lock().unwrap();
    if engine.is_none() {
        let runtime = std::fs::read_dir(home.join("runtime"))?.flatten().map(|f| f.path()).find(|p| p.extension().is_some_and(|e| ["dylib", "so", "dll"].iter().any(|k| e == *k)));
        let runtime = runtime.ok_or_else(|| Failure::new(status::ASSET_UNAVAILABLE, "「声と規約」で、歌を作る部品を入れてください"))?;
        let runtime = Onnxruntime::load_once().filename(runtime).perform().map_err(failed)?;
        *engine = Some(Engine { synth: Arc::new(Synthesizer::builder(runtime).build().map_err(failed)?), loaded: Vec::new() });
    }
    let e = engine.as_mut().unwrap();
    if !e.loaded.iter().any(|p| p == model) {
        e.synth.load_voice_model(&VoiceModelFile::open(model).map_err(failed)?).perform().map_err(failed)?;
        e.loaded.push(model.into());
    }
    Ok(e.synth.clone())
}

/// Reads the engine and the model on another thread, so that the first phrase need not wait for them. `sing` says what is wrong.
pub fn warm(home: &Path, model: &Path) {
    let (home, model) = (home.to_owned(), model.to_owned());
    std::thread::spawn(move || drop(engine(&home, &model)));
}

pub fn sing(home: &Path, model: &Path, singer: u32, teacher: u32, phrase: &Phrase, request: &Value, call: &Call) -> Answer<Made> {
    let key = {
        let Value::Map(m) = request else { return Err(invalid("no request")) };
        let without = |(k, v): &(String, Value)| (k.clone(), if k == "parameters" { v.list().iter().filter(|p| p.get("id").int() != Some(crate::VOLUME as i128)).cloned().collect::<Vec<_>>().into() } else { v.clone() });
        let mut key = Value::Map(m.iter().map(without).collect()).encode();
        key.extend(model.to_string_lossy().as_bytes());
        key.extend([singer, teacher].iter().flat_map(|n| n.to_le_bytes()));
        key
    };
    if let Some((_, m)) = MADE.lock().unwrap().iter().find(|(k, _)| *k == key) {
        return Ok(m.clone());
    }
    // Without a word that can be sung there is nothing to ask the engine for.
    if phrase.is_silent() {
        return Ok(Made { audio: Arc::new(vec![0; phrase.frames() * 256]), rate: FRAMES * 256.0, phonemes: phrase.with_unread(Vec::new()) });
    }
    call.progress(0.02, "")?;
    let synth = engine(home, model)?;
    call.progress(0.1, "")?;
    let (singer, teacher) = (StyleId(singer), StyleId(teacher));
    let shift = phrase.lane(1, 0.0, 0.0);
    let score: Score = serde_json::from_value(phrase.score(shift))?;
    let mut query = serde_json::to_value(synth.create_sing_frame_audio_query(&score, teacher).map_err(failed)?)?;
    let (phonemes_changed, phonemes) = match query.get_mut("phonemes").and_then(Json::as_array_mut) {
        Some(list) => phrase.place_phonemes(list),
        None => (false, Vec::new()),
    };
    if phonemes_changed {
        let adjusted: FrameAudioQuery = serde_json::from_value(query.clone())?;
        query["f0"] = serde_json::to_value(synth.create_sing_frame_f0(&score, &adjusted, teacher).map_err(failed)?)?;
    }
    call.progress(0.3, "")?;
    // The loudness follows the pitch that will be sung, seen from the teacher.
    let mut f0 = numbers(&query["f0"]);
    phrase.bend(&mut f0, shift);
    let down = (-shift.round() / 12.0).exp2();
    query["f0"] = json!(f0.iter().map(|f| f * down).collect::<Vec<_>>());
    let taught: FrameAudioQuery = serde_json::from_value(query.clone())?;
    let mut volume = numbers(&serde_json::to_value(synth.create_sing_frame_volume(&score, &taught, teacher).map_err(failed)?)?);
    phrase.weigh(&mut volume);
    phrase.project(&mut volume);
    query["f0"] = json!(f0);
    query["volume"] = json!(volume);
    call.progress(0.4, "")?;
    let query: FrameAudioQuery = serde_json::from_value(query)?;
    let wav = synth.frame_synthesis(&query, singer).perform().map_err(failed)?;
    let mut made = read(&wav).ok_or_else(|| failed("the engine gave no sound"))?;
    made.phonemes = phrase.with_unread(phonemes);
    let mut all = MADE.lock().unwrap();
    if all.len() >= KEPT {
        all.remove(0);
    }
    all.push((key, made.clone()));
    Ok(made)
}
fn numbers(v: &Json) -> Vec<f64> {
    v.as_array().into_iter().flatten().filter_map(Json::as_f64).collect()
}
/// A WAV of 16 bits. The first channel is enough.
fn read(wav: &[u8]) -> Option<Made> {
    let word = |at: usize| wav.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let (mut at, mut form) = (12, None);
    loop {
        let (name, size) = (wav.get(at..at + 4)?, word(at + 4)? as usize);
        match name {
            b"fmt " => form = Some((wav.get(at + 10).copied()? as usize, word(at + 12)?)).filter(|_| wav.get(at + 22) == Some(&16)),
            b"data" => {
                let (channels, rate) = form.filter(|f| f.0 > 0)?;
                let audio = wav.get(at + 8..(at + 8 + size).min(wav.len()))?.chunks_exact(2 * channels).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
                return Some(Made { audio: Arc::new(audio), rate: rate as f64, phonemes: Vec::new() });
            }
            _ => {}
        }
        at += 8 + size + size % 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credits_are_those_of_the_terms() {
        assert_eq!(credit("春日部つむぎ"), "VOICEVOX:春日部つむぎ");
        assert_eq!(credit("もち子さん"), "VOICEVOX:もち子(cv 明日葉よもぎ)");
        assert_eq!(credit("だれか"), "VOICEVOX:だれか");
    }
    #[test]
    fn only_sound_of_16_bits_is_read() {
        let wav = |bits: u8| [&b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0"[..], &24000u32.to_le_bytes(), &[0, 0, 0, 0, 4, 0, bits, 0], b"data\x08\0\0\0", &[1, 0, 9, 9, 254, 255, 9, 9]].concat();
        let made = read(&wav(16)).unwrap();
        assert_eq!((&made.audio[..], made.rate), (&[1, -2][..], 24000.0));
        assert!(read(&wav(24)).is_none());
    }
}
