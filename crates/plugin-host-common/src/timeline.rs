//! Offline rendering timeline and block driver shared by AU and VST3 hosts.
use crate::{
    audio::{encode_sound, sanitize},
    descriptor::ParamSpec,
};
use plugin::{Answer, Call, Sound, invalid};
use protocol::Value;
use std::collections::{HashMap, HashSet};

/// Samples per audio processing block during offline rendering.
pub const BLOCK_SIZE: usize = 512;
/// Upper bound on compensated plugin latency (10 seconds).
pub const MAX_LATENCY_SECONDS: f64 = 10.0;
/// Upper bound on rendered tail after phrase end (30 seconds).
pub const MAX_TAIL_SECONDS: f64 = 30.0;
/// Default tail ceiling when a plugin reports 0 tail time (allows natural release decay while silence detection stops early).
pub const DEFAULT_TAIL_SECONDS: f64 = 4.0;
/// Consecutive quiet duration after phrase end that terminates tail rendering early. Longer than the usual gap between
/// two echoes of a delay, such as a dotted half note at 120 BPM.
pub const SILENCE_WINDOW_SECONDS: f64 = 2.0;
/// `-96 dBFS` peak threshold (`10^(-96/20)`).
pub const SILENCE_THRESHOLD: f32 = 1.5848932e-5;
/// Maximum phrase length accepted in a single render request (30 minutes).
const MAX_PHRASE_SECONDS: f64 = 1800.0;

/// Expression IDs from `soraoto_dsl` (`engine/compiler/plan.ts`).
pub const EXPR_PITCH: i128 = 1;
pub const EXPR_PRESSURE: i128 = 2;
pub const EXPR_TIMBRE: i128 = 3;
pub const EXPR_EXPRESSION: i128 = 4;
pub const EXPR_PAN: i128 = 5;

/// Sample-accurate event dispatched to an `OfflineHost`.
#[derive(Clone, Debug, PartialEq)]
pub enum TimelineEvent {
    Parameter { sample: usize, id: u32, value: f64 },
    PitchBend { sample: usize, channel: u8, semitones: f64 },
    ControlChange { sample: usize, channel: u8, cc: u8, value: u8 },
    ChannelPressure { sample: usize, channel: u8, value: u8 },
    NoteOff { sample: usize, note_id: u32, channel: u8, key: u8 },
    NoteOn { sample: usize, note_id: u32, channel: u8, key: u8, pitch: f64, velocity: f32 },
}

impl TimelineEvent {
    pub fn sample(&self) -> usize {
        match *self {
            Self::Parameter { sample, .. }
            | Self::PitchBend { sample, .. }
            | Self::ControlChange { sample, .. }
            | Self::ChannelPressure { sample, .. }
            | Self::NoteOff { sample, .. }
            | Self::NoteOn { sample, .. } => sample,
        }
    }

    /// Ordering priority at the same sample offset:
    /// parameter/CC/bend updates -> NoteOff -> NoteOn.
    fn priority(&self) -> u8 {
        match self {
            Self::Parameter { .. } => 0,
            Self::ControlChange { .. } | Self::ChannelPressure { .. } => 1,
            Self::NoteOff { .. } => 2,
            Self::PitchBend { .. } => 3,
            Self::NoteOn { .. } => 4,
        }
    }
}

/// Parsed offline render request ready to execute block-by-block.
#[derive(Clone, Debug)]
pub struct RenderPlan {
    pub sample_rate: f64,
    pub length: usize,
    pub events: Vec<TimelineEvent>,
    pub state: Option<Value>,
}

impl RenderPlan {
    pub fn parse(request: &Value) -> Answer<Self> {
        let rate = request
            .get("sample_rate")
            .number()
            .filter(|r| r.is_finite() && (8000.0..=384_000.0).contains(r))
            .ok_or_else(|| invalid("invalid sample_rate"))?;
        let length_raw = request
            .get("length")
            .int()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| invalid("invalid length"))?;
        let max_length = (rate * MAX_PHRASE_SECONDS) as usize;
        if length_raw > max_length {
            return Err(invalid("render length exceeds maximum"));
        }

        let mut events = Vec::new();
        let mut asking = Vec::new();
        let mut key_notes = Vec::new();
        let mut next_note_id = 1u32;

        for note in request.get("notes").list() {
            let start = note
                .get("start")
                .number()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n.round() as usize)
                .ok_or_else(|| invalid("note missing start"))?;
            let end = note
                .get("end")
                .number()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n.round() as usize)
                .ok_or_else(|| invalid("note missing end"))?;
            let pitch = note
                .get("pitch")
                .number()
                .filter(|p| p.is_finite())
                .ok_or_else(|| invalid("note missing pitch"))?;
            let velocity = note.get("velocity").number().unwrap_or(0.8).clamp(0.0, 1.0) as f32;
            let key = pitch.round().clamp(0.0, 127.0) as u8;
            let note_id = next_note_id;
            next_note_id = next_note_id.wrapping_add(1);

            let detune = pitch - (key as f64);
            let end = end.max(start.saturating_add(1));
            let mut points = Vec::new();
            if detune.abs() > 1e-4 {
                points.push((Controller::Bend, start, detune));
            }

            key_notes.push(KeyNote { start, end, note_id, key, pitch, velocity });

            for curve in note.get("curves").list() {
                let expr = curve.get("expression").int().unwrap_or(0);
                for pt in curve.get("points").list() {
                    let list = pt.list();
                    let (Some(pos), Some(val)) = (
                        list.first().and_then(Value::number).filter(|n| n.is_finite() && *n >= 0.0),
                        list.get(1).and_then(Value::number).filter(|v| v.is_finite()),
                    ) else {
                        continue;
                    };
                    let sample = pos.round() as usize;
                    let (controller, value) = match expr {
                        EXPR_PITCH => (Controller::Bend, val + detune),
                        EXPR_PRESSURE => (Controller::Pressure, midi_value(val)),
                        EXPR_TIMBRE => (Controller::Cc(CC_TIMBRE), midi_value(val)),
                        EXPR_EXPRESSION => (Controller::Cc(CC_EXPRESSION), midi_value(val)),
                        EXPR_PAN => (Controller::Cc(CC_PAN), midi_value((val.clamp(-1.0, 1.0) + 1.0) * 0.5)),
                        _ => continue,
                    };
                    points.push((controller, sample.max(start), value));
                }
            }
            asking.push(AskingNote { start, end, points });
        }
        for n in one_voice_per_key(key_notes) {
            let channel = 0u8;
            events.push(TimelineEvent::NoteOn { sample: n.start, note_id: n.note_id, channel, key: n.key, pitch: n.pitch, velocity: n.velocity });
            events.push(TimelineEvent::NoteOff { sample: n.end, note_id: n.note_id, channel, key: n.key });
        }
        for controller in Controller::ALL {
            events.extend(channel_values(&asking, controller).into_iter().map(|(sample, value)| controller.event(sample, value)));
        }

        for param in request.get("parameters").list() {
            let (Some(id_raw), Some(hz)) = (param.get("id").int(), param.get("control_hz").number()) else {
                return Err(invalid("parameter lane missing id or control_hz"));
            };
            let id = u32::try_from(id_raw).map_err(|_| invalid("invalid parameter id"))?;
            if !hz.is_finite() || hz <= 0.0 {
                continue;
            }
            let mut last: Option<f64> = None;
            for (i, val) in param.get("values").list().iter().enumerate() {
                let Some(v) = val.number().filter(|v| v.is_finite()) else { continue };
                if last.is_some_and(|prev| (prev - v).abs() <= 1e-9) {
                    continue;
                }
                last = Some(v);
                let sample = ((i as f64) * rate / hz).round().max(0.0) as usize;
                events.push(TimelineEvent::Parameter { sample, id, value: v });
            }
        }

        events.sort_by_key(|e| (e.sample(), e.priority()));

        let state = match request.get("state") {
            Value::Null => None,
            other => Some(other.clone()),
        };

        Ok(Self { sample_rate: rate, length: length_raw, events, state })
    }

    /// Returns whether this render plan contains at least one note-on event.
    pub fn has_notes(&self) -> bool {
        self.events.iter().any(|e| matches!(e, TimelineEvent::NoteOn { .. }))
    }

    /// Drops constant sample-0 parameter lanes that merely echo a parameter's factory default,
    /// while preserving explicit Web Player edits, automation, and resets back to default.
    ///
    /// `soraoto_dsl` emits a lane for every parameter in `renderer.parameters`, filling untouched
    /// parameters with `q.p.default`. Pruning untouched default lanes prevents clobbering both
    /// plugin init patches (where `AudioUnitParameterInfo.defaultValue` can disagree with the live
    /// patch) and saved native-editor / preset `song` states.
    pub fn prune_default_lanes(&mut self, params: &HashMap<u32, ParamSpec>, overridden: &mut HashSet<u32>) {
        let mut count_by_id: HashMap<u32, usize> = HashMap::new();
        for ev in &self.events {
            if let TimelineEvent::Parameter { id, .. } = *ev {
                *count_by_id.entry(id).or_insert(0) += 1;
            }
        }
        let mut next_overridden = HashSet::new();
        self.events.retain(|ev| match *ev {
            TimelineEvent::Parameter { sample: 0, id, value } if count_by_id.get(&id) == Some(&1) => {
                let is_default = params.get(&id).is_some_and(|spec| {
                    let def = spec.default_plain();
                    let tol = 1e-5_f64.max(def.abs() * 1e-5);
                    (value - def).abs() <= tol
                });
                if is_default {
                    // Only re-apply default if this parameter was previously overridden on this instance.
                    overridden.contains(&id)
                } else {
                    next_overridden.insert(id);
                    true
                }
            }
            TimelineEvent::Parameter { id, .. } => {
                next_overridden.insert(id);
                true
            }
            _ => true,
        });
        *overridden = next_overridden;
    }
}

/// A note as the keyboard of the plugin sees it.
#[derive(Clone, Debug, PartialEq)]
struct KeyNote {
    start: usize,
    end: usize,
    note_id: u32,
    key: u8,
    pitch: f64,
    velocity: f32,
}

/// Lets at most one note sound on each key, as a note-off ends every note on its key in MIDI.
///
/// A note that begins while its key sounds takes the key over, and holds it until the last of them ends. Notes that begin
/// together become one, with the greatest velocity.
fn one_voice_per_key(mut notes: Vec<KeyNote>) -> Vec<KeyNote> {
    notes.sort_by_key(|n| n.start);
    let mut out: Vec<KeyNote> = Vec::with_capacity(notes.len());
    // The place in `out` of the latest note of each key.
    let mut latest: HashMap<u8, usize> = HashMap::new();
    for mut note in notes {
        if let Some(before) = latest.get(&note.key).map(|&i| &mut out[i])
            && note.start < before.end
        {
            if note.start == before.start {
                before.end = before.end.max(note.end);
                before.velocity = before.velocity.max(note.velocity);
                continue;
            }
            note.end = note.end.max(before.end);
            before.end = note.start;
        }
        latest.insert(note.key, out.len());
        out.push(note);
    }
    out
}

const CC_PAN: u8 = 10;
const CC_EXPRESSION: u8 = 11;
const CC_TIMBRE: u8 = 74;

/// Something that all notes of the channel share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Controller {
    Bend,
    Pressure,
    Cc(u8),
}

impl Controller {
    const ALL: [Self; 5] = [Self::Bend, Self::Pressure, Self::Cc(CC_TIMBRE), Self::Cc(CC_EXPRESSION), Self::Cc(CC_PAN)];

    /// The value for a note that asks for none.
    fn neutral(self) -> f64 {
        match self {
            Self::Bend | Self::Pressure => 0.0,
            Self::Cc(CC_EXPRESSION) => 127.0,
            Self::Cc(_) => 64.0,
        }
    }

    fn event(self, sample: usize, value: f64) -> TimelineEvent {
        let channel = 0;
        match self {
            Self::Bend => TimelineEvent::PitchBend { sample, channel, semitones: value },
            Self::Pressure => TimelineEvent::ChannelPressure { sample, channel, value: value as u8 },
            Self::Cc(cc) => TimelineEvent::ControlChange { sample, channel, cc, value: value as u8 },
        }
    }
}

/// A value from 0 to 1 as one of MIDI, from 0 to 127.
fn midi_value(value: f64) -> f64 {
    (value.clamp(0.0, 1.0) * 127.0).round()
}

/// When a note sounds, and the values it asks for as `(controller, sample, value)`.
struct AskingNote {
    start: usize,
    end: usize,
    points: Vec<(Controller, usize, f64)>,
}

/// The values of a controller of the channel that all `notes` share, as `(sample, value)`.
///
/// The latest value that a sounding note asked for holds. Without one it returns to neutral as long as any note sounds.
/// When none sounds it stays, as the last notes may still be in their release.
fn channel_values(notes: &[AskingNote], controller: Controller) -> Vec<(usize, f64)> {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Moment {
        End,
        Start,
        Point,
    }
    let mut moments = Vec::new();
    for (i, n) in notes.iter().enumerate() {
        moments.push((n.start, Moment::Start, i, 0.0));
        moments.push((n.end, Moment::End, i, 0.0));
        moments.extend(n.points.iter().filter(|p| p.0 == controller).map(|&(_, at, value)| (at, Moment::Point, i, value)));
    }
    // Stable, so points at the same sample keep their order and the last one holds.
    moments.sort_by_key(|&(at, moment, ..)| (at, moment));

    let mut out = Vec::new();
    // Hosts center the bend before each phrase. What a sound does with another controller before its first value is up to
    // the plugin, so nothing is sent until a note asks for it.
    let mut sent = (controller == Controller::Bend).then_some(controller.neutral());
    let mut sounding = 0usize;
    // The values for the notes that sound, the latest at the end.
    let mut asked: Vec<(usize, f64)> = Vec::new();
    for same in moments.chunk_by(|a, b| a.0 == b.0) {
        let mut release = sent;
        for &(at, moment, i, value) in same {
            match moment {
                Moment::End => {
                    sounding -= 1;
                    asked.retain(|&(of, _)| of != i);
                }
                Moment::Start => sounding += 1,
                Moment::Point if at < notes[i].end => {
                    asked.retain(|&(of, _)| of != i);
                    asked.push((i, value));
                }
                Moment::Point => release = Some(value),
            }
        }
        let value = match asked.last() {
            Some(&(_, value)) => Some(value),
            None if sounding > 0 => sent.map(|_| controller.neutral()),
            None => release,
        };
        if let Some(value) = value
            && sent != Some(value)
        {
            out.push((same[0].0, value));
            sent = Some(value);
        }
    }
    out
}

/// The controllers that a phrase moved, which would stay so for the next one on the same instance.
#[derive(Debug, Default)]
pub struct MovedControllers(Vec<Controller>);

impl MovedControllers {
    pub fn follow(&mut self, event: &TimelineEvent) {
        let controller = match *event {
            TimelineEvent::PitchBend { .. } => Controller::Bend,
            TimelineEvent::ChannelPressure { .. } => Controller::Pressure,
            TimelineEvent::ControlChange { cc, .. } => Controller::Cc(cc),
            _ => return,
        };
        if !self.0.contains(&controller) {
            self.0.push(controller);
        }
    }

    /// The events that bring them back to neutral, once.
    pub fn take_resets(&mut self) -> Vec<TimelineEvent> {
        std::mem::take(&mut self.0).into_iter().map(|c| c.event(0, c.neutral())).collect()
    }
}

/// Converts a semitone pitch-bend offset into a 14-bit MIDI pitch wheel value (`0..=16383`, center `8192`)
/// assuming a `±bend_range_semitones` (standard MIDI default: `2.0`) range.
pub fn semitones_to_midi_pitch_bend(semitones: f64, bend_range_semitones: f64) -> u16 {
    let range = bend_range_semitones.max(0.01);
    let norm = (semitones / range).clamp(-1.0, 1.0);
    let val = (8192.0 + norm * 8191.0).round();
    val.clamp(0.0, 16383.0) as u16
}

/// Backend adapter implemented by AU and VST3 hosts to drive `render_offline`.
pub trait OfflineHost {
    fn sample_rate(&self) -> f64;
    fn latency_samples(&self) -> usize {
        0
    }
    fn tail_samples(&self) -> usize {
        0
    }
    fn set_parameter(&mut self, id: u32, value: f64);
    fn handle_event(&mut self, event: &TimelineEvent, frame_offset: u32);
    fn render_block(&mut self, left: &mut [f32], right: &mut [f32], sample_time: u64) -> Answer<()>;
}

/// Finds where the sound after a phrase ends.
struct Tail {
    phrase_end: usize,
    window: usize,
    quiet: usize,
    /// The sample after the last one that is heard, not before the end of the phrase.
    end: usize,
}

impl Tail {
    fn new(phrase_end: usize, rate: f64) -> Self {
        Self { phrase_end, window: (SILENCE_WINDOW_SECONDS * rate).round().max(1.0) as usize, quiet: 0, end: phrase_end }
    }

    fn follow(&mut self, position: usize, peak: f32) {
        if position < self.phrase_end {
            return;
        }
        if peak < SILENCE_THRESHOLD {
            self.quiet += 1;
        } else {
            self.quiet = 0;
            self.end = position + 1;
        }
    }

    fn is_over(&self) -> bool {
        self.quiet >= self.window
    }
}

/// Runs block-by-block offline rendering with latency compensation, tail silence trimming,
/// cancellation checks, progress reporting, and WebRTC-optimized `Sound` encoding.
pub fn render_offline<H: OfflineHost>(host: &mut H, plan: &RenderPlan, call: &Call) -> Answer<Sound> {
    let rate = host.sample_rate();
    let latency = host.latency_samples().min((MAX_LATENCY_SECONDS * rate).round() as usize);
    let reported_tail = host.tail_samples();
    let max_tail = if reported_tail == 0 {
        (DEFAULT_TAIL_SECONDS * rate).round() as usize
    } else {
        reported_tail.min((MAX_TAIL_SECONDS * rate).round() as usize)
    };

    let phrase_end = plan.length.saturating_add(latency);
    let total_limit = phrase_end.saturating_add(max_tail);

    let mut left_all = Vec::with_capacity(phrase_end.min(rate as usize * 60));
    let mut right_all = Vec::with_capacity(phrase_end.min(rate as usize * 60));
    let mut left_block = vec![0.0f32; BLOCK_SIZE];
    let mut right_block = vec![0.0f32; BLOCK_SIZE];

    let mut event_idx = 0usize;
    let mut cursor = 0usize;
    let mut tail = Tail::new(phrase_end, rate);
    let mut blocks_done = 0usize;

    while cursor < total_limit {
        call.wanted()?;

        let frames = (total_limit - cursor).min(BLOCK_SIZE);
        let block_end = cursor + frames;

        while event_idx < plan.events.len() && plan.events[event_idx].sample() < block_end {
            let ev = &plan.events[event_idx];
            let offset = ev.sample().saturating_sub(cursor) as u32;
            match ev {
                TimelineEvent::Parameter { id, value, .. } => host.set_parameter(*id, *value),
                _ => host.handle_event(ev, offset),
            }
            event_idx += 1;
        }

        left_block[..frames].fill(0.0);
        right_block[..frames].fill(0.0);
        host.render_block(&mut left_block[..frames], &mut right_block[..frames], cursor as u64)?;

        for i in 0..frames {
            let l = sanitize(left_block[i]);
            let r = sanitize(right_block[i]);
            left_all.push(l);
            right_all.push(r);

            tail.follow(cursor + i, l.abs().max(r.abs()));
        }

        cursor = block_end;
        blocks_done += 1;

        if tail.is_over() {
            break;
        }

        if blocks_done.is_multiple_of(16) && phrase_end > 0 {
            let share = (cursor as f64 / phrase_end as f64).min(0.99);
            call.progress(share, "")?;
        }
    }

    // Trim leading latency and trailing silence past `plan.length`.
    let start = latency.min(left_all.len());
    let end = tail.end.min(left_all.len());
    let out_left = &left_all[start..end];
    let out_right = &right_all[start..end];

    call.progress(1.0, "")?;
    Ok(encode_sound(rate, out_left, out_right))
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::map;

    #[test]
    fn parses_notes_curves_and_parameters_in_order() {
        let req = map! {
            "sample_rate" => 48000.0,
            "length" => 48000u32,
            "notes" => vec![
                map! {
                    "start" => 100u32,
                    "end" => 500u32,
                    "pitch" => 60.0,
                    "velocity" => 0.75,
                    "curves" => vec![
                        map! { "expression" => 1u32, "points" => vec![Value::List(vec![200u32.into(), 1.0.into()])] },
                        map! { "expression" => 4u32, "points" => vec![Value::List(vec![100u32.into(), 0.5.into()])] },
                    ],
                },
            ],
            "parameters" => vec![
                map! { "id" => 7u32, "control_hz" => 100.0, "values" => vec![Value::from(0.25), Value::from(0.25), Value::from(0.5)] },
            ],
        };
        let plan = RenderPlan::parse(&req).unwrap();
        assert_eq!(plan.sample_rate, 48000.0);
        assert_eq!(plan.length, 48000);
        // Parameter 0.25 at sample 0, CC11 at 100, NoteOn at 100, PitchBend at 200, Parameter 0.5 at 960, NoteOff at 500.
        assert!(matches!(plan.events[0], TimelineEvent::Parameter { sample: 0, id: 7, .. }));
        assert!(matches!(plan.events[1], TimelineEvent::ControlChange { sample: 100, cc: 11, .. }));
        assert!(matches!(plan.events[2], TimelineEvent::NoteOn { sample: 100, key: 60, .. }));
        assert!(matches!(plan.events[3], TimelineEvent::PitchBend { sample: 200, .. }));
        assert!(matches!(plan.events[4], TimelineEvent::NoteOff { sample: 500, key: 60, .. }));
        assert!(matches!(plan.events[5], TimelineEvent::Parameter { sample: 960, id: 7, .. }));
    }

    /// A note of a request, with the points of its pitch curve.
    fn note(start: u32, end: u32, pitch: f64, curve: &[(u32, f64)]) -> Value {
        let points: Vec<Value> = curve.iter().map(|&(at, v)| Value::List(vec![at.into(), v.into()])).collect();
        let curves = if points.is_empty() { vec![] } else { vec![map! { "expression" => 1u32, "points" => points }] };
        map! { "start" => start, "end" => end, "pitch" => pitch, "velocity" => 0.8, "curves" => curves }
    }

    /// The pitch bends that the notes make, as `(sample, semitones)`.
    fn bends(notes: Vec<Value>) -> Vec<(usize, f64)> {
        let plan = RenderPlan::parse(&map! { "sample_rate" => 48000.0, "length" => 48000u32, "notes" => notes }).unwrap();
        plan.events
            .iter()
            .filter_map(|e| match *e {
                TimelineEvent::PitchBend { sample, semitones, .. } => Some((sample, semitones)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_bend_returns_to_the_center_for_the_next_whole_note() {
        // After a pitch between two semitones, and after a curve. A gap keeps the bend for the release of the note.
        assert_eq!(bends(vec![note(0, 100, 60.25, &[]), note(100, 200, 62.0, &[])]), [(0, 0.25), (100, 0.0)]);
        assert_eq!(bends(vec![note(0, 100, 60.0, &[(0, 0.0), (50, 1.0)]), note(150, 200, 62.0, &[])]), [(50, 1.0), (150, 0.0)]);
        // Notes that need no bend send none.
        assert_eq!(bends(vec![note(0, 100, 60.0, &[]), note(100, 200, 62.0, &[])]), []);
    }

    #[test]
    fn a_whole_note_leaves_the_bend_of_a_sounding_note_alone() {
        // In a chord, and when it begins later. The bend returns once the bent note ends while the other still sounds.
        assert_eq!(bends(vec![note(0, 100, 60.25, &[]), note(0, 100, 64.0, &[])]), [(0, 0.25)]);
        assert_eq!(bends(vec![note(0, 100, 64.0, &[]), note(0, 100, 60.25, &[])]), [(0, 0.25)]);
        assert_eq!(bends(vec![note(0, 110, 60.25, &[]), note(100, 200, 62.0, &[])]), [(0, 0.25), (110, 0.0)]);
        // The end of a whole note changes nothing.
        assert_eq!(bends(vec![note(0, 200, 60.25, &[]), note(0, 100, 64.0, &[])]), [(0, 0.25)]);
    }

    #[test]
    fn the_latest_change_of_the_bent_notes_that_sound_wins() {
        assert_eq!(bends(vec![note(0, 200, 60.25, &[]), note(50, 100, 63.75, &[])]), [(0, 0.25), (50, -0.25), (100, 0.25)]);
        // A point after the end of its note moves no other note, but still bends its own release.
        assert_eq!(bends(vec![note(0, 100, 60.0, &[(50, 1.0), (100, 2.0)]), note(100, 200, 62.0, &[])]), [(50, 1.0), (100, 0.0)]);
        assert_eq!(bends(vec![note(0, 100, 60.0, &[(50, 1.0), (100, 2.0)])]), [(50, 1.0), (100, 2.0)]);
    }

    #[test]
    fn the_bend_comes_between_the_note_off_and_the_note_on() {
        let notes = vec![note(0, 100, 60.25, &[]), note(100, 200, 62.0, &[])];
        let plan = RenderPlan::parse(&map! { "sample_rate" => 48000.0, "length" => 200u32, "notes" => notes }).unwrap();
        assert!(matches!(
            plan.events[2..5],
            [
                TimelineEvent::NoteOff { sample: 100, key: 60, .. },
                TimelineEvent::PitchBend { sample: 100, .. },
                TimelineEvent::NoteOn { sample: 100, key: 62, .. }
            ]
        ));
    }

    /// What the notes send besides pitch bends, as `(sample, controller, value)`. The pressure of the channel is controller 128.
    fn controls(notes: Vec<Value>) -> Vec<(usize, u8, u8)> {
        let plan = RenderPlan::parse(&map! { "sample_rate" => 48000.0, "length" => 48000u32, "notes" => notes }).unwrap();
        plan.events
            .iter()
            .filter_map(|e| match *e {
                TimelineEvent::ControlChange { sample, cc, value, .. } => Some((sample, cc, value)),
                TimelineEvent::ChannelPressure { sample, value, .. } => Some((sample, 128, value)),
                _ => None,
            })
            .collect()
    }

    /// A note with one value of an expression at its start.
    fn expressive(start: u32, end: u32, expression: i128, value: f64) -> Value {
        let points = vec![Value::List(vec![start.into(), value.into()])];
        map! { "start" => start, "end" => end, "pitch" => 60.0, "curves" => vec![map! { "expression" => expression as u32, "points" => points }] }
    }

    #[test]
    fn an_expression_does_not_reach_the_next_note() {
        for (expression, value, cc, sent, neutral) in
            [(EXPR_PRESSURE, 1.0, 128, 127, 0), (EXPR_TIMBRE, 1.0, 74, 127, 64), (EXPR_EXPRESSION, 0.0, 11, 0, 127), (EXPR_PAN, -1.0, 10, 0, 64)]
        {
            assert_eq!(controls(vec![expressive(0, 100, expression, value), note(150, 200, 62.0, &[])]), [(0, cc, sent), (150, cc, neutral)]);
            // A note that sounds together with it leaves it alone.
            assert_eq!(controls(vec![expressive(0, 100, expression, value), note(0, 100, 64.0, &[])]), [(0, cc, sent)]);
        }
        // Without an expression nothing is sent, and one that is asked for is sent even when it is the usual value.
        assert_eq!(controls(vec![note(0, 100, 60.0, &[])]), []);
        assert_eq!(controls(vec![expressive(0, 100, EXPR_TIMBRE, 0.5)]), [(0, 74, 64)]);
    }

    /// When each key goes down and up, as `(sample, key, down)`.
    fn keys(notes: Vec<Value>) -> Vec<(usize, u8, bool)> {
        let plan = RenderPlan::parse(&map! { "sample_rate" => 48000.0, "length" => 48000u32, "notes" => notes }).unwrap();
        plan.events
            .iter()
            .filter_map(|e| match *e {
                TimelineEvent::NoteOn { sample, key, .. } => Some((sample, key, true)),
                TimelineEvent::NoteOff { sample, key, .. } => Some((sample, key, false)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_end_of_a_note_does_not_end_another_on_its_key() {
        // The second takes the key over, also from one that ends after it.
        assert_eq!(keys(vec![note(0, 100, 60.0, &[]), note(50, 200, 60.0, &[])]), [(0, 60, true), (50, 60, false), (50, 60, true), (200, 60, false)]);
        assert_eq!(keys(vec![note(50, 100, 60.0, &[]), note(0, 200, 60.0, &[])]), [(0, 60, true), (50, 60, false), (50, 60, true), (200, 60, false)]);
        // Two that begin together are one.
        assert_eq!(keys(vec![note(0, 100, 60.0, &[]), note(0, 200, 60.0, &[])]), [(0, 60, true), (200, 60, false)]);
        // Other keys, and notes one after the other, stay as they are.
        assert_eq!(keys(vec![note(0, 100, 60.0, &[]), note(50, 200, 61.0, &[])]), [(0, 60, true), (50, 61, true), (100, 60, false), (200, 61, false)]);
        assert_eq!(keys(vec![note(0, 100, 60.0, &[]), note(100, 200, 60.0, &[])]), [(0, 60, true), (100, 60, false), (100, 60, true), (200, 60, false)]);
    }

    #[test]
    fn the_tail_waits_for_an_echo_and_ends_after_it() {
        let mut tail = Tail::new(100, 1000.0);
        // An echo 1.5 seconds after the phrase, and then silence.
        let over = (0..10_000).find(|&at| {
            tail.follow(at, if at < 100 || (1600..1610).contains(&at) { 0.5 } else { 0.0 });
            tail.is_over()
        });
        assert_eq!((over, tail.end), (Some(3609), 1610));
    }

    #[test]
    fn what_a_phrase_moved_returns_once() {
        let mut moved = MovedControllers::default();
        assert_eq!(moved.take_resets(), []);
        for value in [3, 4] {
            moved.follow(&TimelineEvent::ControlChange { sample: 9, channel: 0, cc: 11, value });
        }
        moved.follow(&TimelineEvent::ChannelPressure { sample: 9, channel: 0, value: 5 });
        moved.follow(&TimelineEvent::NoteOff { sample: 9, note_id: 1, channel: 0, key: 60 });
        assert_eq!(
            moved.take_resets(),
            [
                TimelineEvent::ControlChange { sample: 0, channel: 0, cc: 11, value: 127 },
                TimelineEvent::ChannelPressure { sample: 0, channel: 0, value: 0 },
            ]
        );
        assert_eq!(moved.take_resets(), []);
    }

    #[test]
    fn midi_pitch_bend_conversion_is_accurate() {
        assert_eq!(semitones_to_midi_pitch_bend(0.0, 2.0), 8192);
        assert_eq!(semitones_to_midi_pitch_bend(2.0, 2.0), 16383);
        assert_eq!(semitones_to_midi_pitch_bend(-2.0, 2.0), 1);
    }

    #[test]
    fn prune_default_lanes_drops_constant_defaults_and_keeps_edits_and_automation() {
        use crate::descriptor::ParamType;
        let req = map! {
            "sample_rate" => 48000.0,
            "length" => 48000u32,
            "notes" => Vec::<Value>::new(),
            "parameters" => vec![
                // Constant default (0.0 dB) -> pruned
                map! { "id" => 1u32, "control_hz" => 50.0, "values" => vec![Value::from(0.0), Value::from(0.0)] },
                // Constant non-default (-6.0 dB) -> kept
                map! { "id" => 2u32, "control_hz" => 50.0, "values" => vec![Value::from(-6.0), Value::from(-6.0)] },
                // Automated starting at default -> kept
                map! { "id" => 3u32, "control_hz" => 50.0, "values" => vec![Value::from(0.0), Value::from(6.0)] },
            ],
        };
        let mut plan = RenderPlan::parse(&req).unwrap();
        let make_spec = |id: u32| ParamSpec {
            id,
            path: format!("p_{id}"),
            name: format!("P{id}"),
            unit_id: 0,
            kind: ParamType::Float { min: -120.0, max: 40.0, default: 0.0, log: false },
            unit: "db".into(),
            read_only: false,
            hidden: false,
        };
        let params: HashMap<u32, ParamSpec> = [1, 2, 3].into_iter().map(|id| (id, make_spec(id))).collect();
        let mut overridden = HashSet::new();
        plan.prune_default_lanes(&params, &mut overridden);
        let ids: Vec<u32> = plan
            .events
            .iter()
            .filter_map(|e| match *e {
                TimelineEvent::Parameter { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec![2, 3, 3]);
        assert!(overridden.contains(&2) && overridden.contains(&3) && !overridden.contains(&1));

        // Resetting param 2 back to default IS applied once, then removed from `overridden`.
        let reset_req = map! {
            "sample_rate" => 48000.0,
            "length" => 48000u32,
            "notes" => Vec::<Value>::new(),
            "parameters" => vec![
                map! { "id" => 2u32, "control_hz" => 50.0, "values" => vec![Value::from(0.0)] },
            ],
        };
        let mut reset_plan = RenderPlan::parse(&reset_req).unwrap();
        reset_plan.prune_default_lanes(&params, &mut overridden);
        assert_eq!(reset_plan.events.len(), 1);
        assert!(!overridden.contains(&2));
    }
}
