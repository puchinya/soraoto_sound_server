//! The instrument of the tests. `process` is Example Tone of Soraoto DSL, so its sound can be compared. `render` is a
//! simple voice, and some words let the tests see what a faulty program does.
use plugin::{Answer, Begin, Call, Instrument, Samples, SlotFile, Sound, block::Event, invalid, unsupported, window};
use protocol::{Value, map};
use soraoto_dsp::{math, simd::F32x4};
use std::{borrow::Cow, f64::consts::TAU, io::Write, thread::sleep, time::{Duration, Instant}};

#[derive(Copy, Clone)]
struct Voice {
    id: u64,
    step: f32,
    phase: f32,
    amplitude: f32,
    held: bool,
}
/// The output of the high notes.
const HIGH: i128 = 5;
const IDLE: Voice = Voice { id: 0, step: 0.0, phase: 0.0, amplitude: 0.0, held: false };

struct Tone {
    rate: f32,
    level: f32,
    decay: f32,
    square: bool,
    voices: [Voice; 16],
    file: Option<SlotFile>,
    local: bool,
    listener: Option<window::Listener>,
    window: Option<window::WindowSound>,
    result: Value,
    changed: bool,
}

fn make_tone(b: &Begin) -> Answer<Box<dyn Instrument>> {
    Ok(Box::new(Tone {
        rate: b.sample_rate as f32,
        level: 0.25,
        decay: 0.0,
        square: false,
        voices: [IDLE; 16],
        file: None,
        local: b.local,
        listener: b.window.clone(),
        window: None,
        result: Value::Null,
        changed: false,
    }))
}

fn mock_scan() -> Value {
    let is_au = std::env::var("SORAOTO_MOCK_FORMAT").as_deref() == Ok("au");
    if is_au {
        map! {
            "plugins" => vec![
                map! {
                    "id" => "au.aumu.646c7320.6170706c",
                    "name" => "Mock DLSMusicDevice",
                    "vendor" => "Apple",
                    "version" => "1.0.0",
                    "kind" => "instrument",
                },
                map! {
                    "id" => "au.invalid",
                    "name" => "Should Be Ignored",
                },
            ],
            "blacklist" => Vec::<Value>::new(),
        }
    } else {
        map! {
            "plugins" => vec![
                map! {
                    "id" => "vst.56535456697461766974616c00000000",
                    "name" => "Mock Vital",
                    "vendor" => "Mock Audio",
                    "version" => "1.5.5",
                    "kind" => "instrument",
                    "bundle_path" => "/mock/Vital.vst3",
                    "mtime" => 1700000000u64,
                    "size" => 4096u64,
                },
                map! {
                    "id" => "vst.56535453757267655854000000000000",
                    "name" => "Mock Surge",
                    "vendor" => "Mock Audio",
                    "version" => "1.3.0",
                    "kind" => "instrument",
                    "bundle_path" => "/mock/Surge.vst3",
                    "mtime" => 1700000001u64,
                    "size" => 8192u64,
                },
                map! {
                    "id" => "vst.NOT_VALID_HEX",
                    "name" => "Should Be Ignored",
                },
            ],
            "blacklist" => vec![
                map! {
                    "path" => "/mock/Broken.vst3",
                    "mtime" => 1700000002u64,
                    "size" => 512u64,
                    "reason" => "probe timed out",
                },
            ],
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--scan") {
        std::io::stdout().write_all(&mock_scan().encode()).expect("stdout");
        return;
    }
    let mut program = plugin::program!(make_tone);
    if let Some(pos) = args.iter().position(|a| a == "--plugin")
        && let Some(id) = args.get(pos + 1)
    {
        let mut desc = Value::decode(program.descriptor.as_ref()).expect("descriptor");
        if let Value::Map(entries) = &mut desc {
            for (k, v) in entries.iter_mut() {
                if k == "id" {
                    *v = Value::from(id.as_str());
                } else if k == "name" {
                    *v = Value::from(format!("Detailed {id}"));
                }
            }
        }
        program.descriptor = Cow::Owned(desc.encode());
    }
    plugin::main(program);
}

impl Instrument for Tone {
    fn set_parameter(&mut self, id: u32, value: f64) {
        match id {
            1 => self.level = value as f32,
            // From 0.005 to 5 s, as the descriptor says.
            2 => self.decay = math::exp(-6.9 / (0.005 * math::exp2((5.0f64 / 0.005).log2() as f32 * value as f32) * self.rate)),
            3 => self.square = value >= 0.5,
            _ => {}
        }
    }
    fn event(&mut self, event: &Event) {
        match *event {
            Event::NoteOn { id, pitch, velocity } => {
                let quietest = (0..16).fold(0, |a, b| if self.voices[b].amplitude < self.voices[a].amplitude { b } else { a });
                self.voices[quietest] = Voice { id, step: math::pitch_to_hz(pitch as f32) / self.rate, phase: 0.0, amplitude: velocity, held: true };
            }
            Event::NoteOff { id } => self.voices.iter_mut().filter(|v| v.id == id).for_each(|v| v.held = false),
        }
    }
    fn process(&mut self, outputs: &mut [&mut [f32]]) {
        let Some((first, others)) = outputs.split_first_mut() else { return };
        first.fill(0.0);
        let partials = F32x4::new([1.0, 3.0, 5.0, 7.0]) * F32x4::splat(std::f32::consts::TAU);
        let weights = F32x4::new(if self.square { [1.0, 0.333, 0.2, 0.143] } else { [1.0, 0.0, 0.0, 0.0] });
        for v in self.voices.iter_mut().filter(|v| v.amplitude != 0.0) {
            for out in first.iter_mut() {
                *out += (math::sinx4(partials * F32x4::splat(v.phase)) * weights).sum() * v.amplitude;
                v.phase += v.step;
                if v.phase >= 1.0 {
                    v.phase -= 1.0;
                }
                if !v.held {
                    v.amplitude *= self.decay;
                    if v.amplitude < 1e-5 {
                        v.amplitude = 0.0;
                    }
                }
            }
            if v.amplitude == 0.0 {
                *v = IDLE;
            }
        }
        first.iter_mut().for_each(|s| *s *= self.level);
        others.iter_mut().for_each(|c| c.copy_from_slice(first));
    }
    fn reset(&mut self) {
        self.voices = [IDLE; 16];
    }

    fn check_state(&self, _: &str, state: &Value) -> Vec<(String, String)> {
        let Value::Map(m) = state else { return Vec::new() };
        m.iter().filter(|(k, v)| k != "voice" || v.text().is_none()).map(|(k, _)| (k.clone(), "is not known".into())).collect()
    }
    fn set_state(&mut self, _: &str, state: &Value) -> Answer {
        match state.get("voice").text() {
            None => self.file = None,
            Some(name) if self.file.as_ref().is_some_and(|f| f.name == name) => {}
            Some(name) => return Err(plugin::missing(name)),
        }
        Ok(())
    }
    fn state(&self, target: &str) -> Answer<Value> {
        if target == "user" {
            return Ok(map! { "local" => self.local });
        }
        Ok(self.file.as_ref().map_or(map! {}, |f| map! { "voice" => f.name.as_str() }))
    }
    fn set_file(&mut self, file: SlotFile) -> Answer {
        self.file = Some(file);
        Ok(())
    }
    fn files(&self) -> Vec<SlotFile> {
        self.file.iter().cloned().collect()
    }
    fn command(&mut self, id: &str, arguments: &[Value], call: &Call) -> Answer {
        (self.result, self.changed) = (Value::Null, false);
        match id {
            "choose" => {
                self.file = Some(SlotFile::read(arguments[0].list().first().ok_or_else(|| invalid("no voice"))?)?);
                self.changed = true;
            }
            "window" => {
                let Some(to) = self.listener.clone() else { return unsupported("a window") };
                let (rate, began) = (self.rate as f64, Instant::now());
                self.window = None;
                self.window = Some(window::WindowSound::start(to, rate, move || began.elapsed() < Duration::from_secs(3), move |left, right, at| {
                    let sample = |i: usize| (at + i as u64) as f64 / rate;
                    for i in (0..left.len()).filter(|i| sample(*i) < 1.0 || (2.0..2.5).contains(&sample(*i))) {
                        left[i] = 0.2 * (TAU * 440.0 * sample(i)).sin() as f32;
                        right[i] = left[i];
                    }
                    true
                }));
            }
            "credit" => self.result = "TEST: Good".into(),
            _ => {
                for i in 0..40 {
                    call.progress(i as f64 / 40.0, "Waiting")?;
                    sleep(Duration::from_millis(50));
                }
            }
        }
        Ok(())
    }
    fn ui_events(&mut self, _: &[Value]) -> Answer {
        (self.result, self.changed) = (Value::Null, false);
        Ok(())
    }
    fn ui_output(&self) -> Value {
        let name = self.file.as_ref().map_or("no voice", |f| &f.name);
        let drawing = map! {
            "canvas" => "face", "cursor" => "default",
            "commands" => vec![Value::List(vec!["fill".into(), 0x808080ffu32.into()]), Value::List(vec!["text".into(), name.into(), 4.0.into(), 24.0.into(), 14.0.into(), 400u32.into(), "left".into()])],
            "regions" => vec![map! { "id" => "name", "role" => "button", "label" => name, "x" => 0.0, "y" => 0.0, "width" => 100.0, "height" => 40.0 }],
        };
        let actions: Vec<Value> = if self.changed { vec![map! { "kind" => "state_changed", "target" => "song" }] } else { Vec::new() };
        map! { "result" => self.result.clone(), "actions" => actions, "drawings" => vec![drawing], "next_timer_ms" => Value::Null }
    }

    fn render(&mut self, request: &Value, call: &Call) -> Answer<Sound> {
        let whole = |v: &Value| v.int().unwrap_or(0) as usize;
        let (rate, length, notes) = (request.get("sample_rate").number().unwrap_or(48000.0), whole(request.get("length")), request.get("notes").list());
        let said = |text: &str| notes.iter().any(|n| n.get("lyric").get("reading").text() == Some(text));
        if said("fail") {
            return Err(invalid("this word cannot be sung"));
        }
        if said("crash") {
            panic!("the test asked for it");
        }
        if said("hang") {
            sleep(Duration::from_secs(3600));
        }
        // "endless" is there to be taken back, however busy the computer is.
        let steps = if said("endless") { 1200 } else if said("slow") { 20 } else { 0 };
        if steps > 0 {
            for i in 0..steps {
                call.progress(i as f64 / steps as f64, "")?;
                sleep(Duration::from_millis(50));
            }
        }
        let cents = self.file.as_ref().and_then(|f| std::fs::read(&f.path).ok()).and_then(|b| b.first().copied()).unwrap_or(0) as f64;
        // The words for sound of another form: 16 bits at another rate, two channels and a volume, or 24 bits.
        let (small, fine) = (said("small"), said("fine"));
        let own = if small { 24000.0 } else { rate };
        let length = (length as f64 * own / rate) as usize;
        let mut out = vec![0f32; length + if said("long") { own as usize * 20 } else { 0 }];
        // The notes from C5 on have an output of their own, where the song wants it.
        let apart = request.get("outputs").list().iter().any(|o| o.int() == Some(HIGH));
        let mut high = vec![0f32; if apart { out.len() } else { 0 }];
        for n in notes {
            let to_high = apart && n.get("pitch").number().is_some_and(|p| p >= 72.0);
            let step = 440.0 * 2f64.powf((n.get("pitch").number().unwrap_or(60.0) + cents / 100.0 - 69.0) / 12.0) / own;
            let [from, to] = ["start", "end"].map(|k| ((whole(n.get(k)) as f64 * own / rate) as usize).min(length));
            (if to_high { &mut high } else { &mut out }).iter_mut().enumerate().take(to).skip(from).for_each(|(i, s)| *s += 0.2 * (TAU * step * i as f64).sin() as f32);
        }
        call.progress(1.0, "")?;
        let samples = if small {
            let left: Vec<i16> = out.iter().map(|s| (s * 32768.0) as i16).collect();
            Samples::S16(vec![left.iter().map(|s| s / 2).collect::<Vec<_>>().into(), left.into()])
        } else if fine {
            Samples::S24(vec![out.iter().map(|s| (s * 8388608.0) as i32).collect::<Vec<_>>().into()])
        } else {
            Samples::F32(vec![out.into()])
        };
        let outputs = if apart { vec![(HIGH as u32, Sound { lead: 0, rate: own, samples: Samples::F32(vec![high.into()]), gain_hz: 0.0, gain: Vec::new(), phonemes: None, outputs: Vec::new() })] } else { Vec::new() };
        Ok(Sound { lead: 0, rate: own, samples, gain_hz: 10.0, gain: if small { vec![-6.0, 0.0, -12.0] } else { Vec::new() }, phonemes: None, outputs })
    }
}
