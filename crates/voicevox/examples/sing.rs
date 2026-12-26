//! Sings a short tune with an official voice, twice, and says how long it took. It plays nothing.
use std::time::Instant;
use voicevox_core::{Score, StyleId, blocking::{Onnxruntime, Synthesizer, VoiceModelFile}};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let [_, runtime, model, singer, teacher] = std::env::args().collect::<Vec<_>>().try_into().map_err(|_| "runtime, model, singer and teacher")?;
    let t = Instant::now();
    let synth = Synthesizer::builder(Onnxruntime::load_once().filename(runtime).perform()?).cpu_num_threads(std::env::var("THREADS").ok().and_then(|n| n.parse().ok()).unwrap_or(0)).build()?;
    synth.load_voice_model(&VoiceModelFile::open(&model)?).perform()?;
    println!("loaded in {:.2} s", t.elapsed().as_secs_f64());
    let mut notes = vec![serde_json::json!({ "key": null, "frame_length": 15, "lyric": "" })];
    for (key, lyric) in [(60, "ド"), (62, "レ"), (64, "ミ"), (65, "ファ"), (67, "ソ"), (69, "ラ"), (71, "シ"), (72, "ド")] {
        notes.push(serde_json::json!({ "key": key, "frame_length": 47, "lyric": lyric }));
    }
    notes.push(serde_json::json!({ "key": null, "frame_length": 15, "lyric": "" }));
    let score: Score = serde_json::from_value(serde_json::json!({ "notes": notes }))?;
    let (singer, teacher) = (StyleId::new(singer.parse()?), StyleId::new(teacher.parse()?));
    for _ in 0..3 {
        let t = Instant::now();
        let query = synth.create_sing_frame_audio_query(&score, teacher)?;
        let asked = t.elapsed().as_secs_f64();
        let wav = synth.frame_synthesis(&query, singer).perform()?;
        let s: Vec<f64> = wav[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f64 / 32768.0).collect();
        let rate = u32::from_le_bytes(wav[24..28].try_into()?);
        let sum = s.iter().fold(0u64, |h, v| h.wrapping_mul(31).wrapping_add((v * 32768.0) as i64 as u64));
        println!("{:.2} s of sound at {rate} Hz, {} channels, in {:.2} s (query {asked:.2}), peak {:.3}, sum {sum:x}", s.len() as f64 / rate as f64, wav[22], t.elapsed().as_secs_f64(), s.iter().fold(0.0f64, |m, v| m.max(v.abs())));
    }
    Ok(())
}
