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
/// Consecutive quiet duration after phrase end that terminates tail rendering early.
pub const SILENCE_WINDOW_SECONDS: f64 = 0.25;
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
            let channel = 0u8;

            let detune = pitch - (key as f64);
            if detune.abs() > 1e-4 {
                events.push(TimelineEvent::PitchBend { sample: start, channel, semitones: detune });
            }

            events.push(TimelineEvent::NoteOn { sample: start, note_id, channel, key, pitch, velocity });
            events.push(TimelineEvent::NoteOff { sample: end.max(start.saturating_add(1)), note_id, channel, key });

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
                    match expr {
                        EXPR_PITCH => {
                            events.push(TimelineEvent::PitchBend { sample, channel, semitones: val + detune });
                        }
                        EXPR_PRESSURE => {
                            let v = (val.clamp(0.0, 1.0) * 127.0).round() as u8;
                            events.push(TimelineEvent::ChannelPressure { sample, channel, value: v });
                        }
                        EXPR_TIMBRE => {
                            let v = (val.clamp(0.0, 1.0) * 127.0).round() as u8;
                            events.push(TimelineEvent::ControlChange { sample, channel, cc: 74, value: v });
                        }
                        EXPR_EXPRESSION => {
                            let v = (val.clamp(0.0, 1.0) * 127.0).round() as u8;
                            events.push(TimelineEvent::ControlChange { sample, channel, cc: 11, value: v });
                        }
                        EXPR_PAN => {
                            let v = (((val.clamp(-1.0, 1.0) + 1.0) * 0.5) * 127.0).round() as u8;
                            events.push(TimelineEvent::ControlChange { sample, channel, cc: 10, value: v });
                        }
                        _ => {}
                    }
                }
            }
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
    let silence_window = (SILENCE_WINDOW_SECONDS * rate).round().max(1.0) as usize;

    let phrase_end = plan.length.saturating_add(latency);
    let total_limit = phrase_end.saturating_add(max_tail);

    let mut left_all = Vec::with_capacity(phrase_end.min(rate as usize * 60));
    let mut right_all = Vec::with_capacity(phrase_end.min(rate as usize * 60));
    let mut left_block = vec![0.0f32; BLOCK_SIZE];
    let mut right_block = vec![0.0f32; BLOCK_SIZE];

    let mut event_idx = 0usize;
    let mut cursor = 0usize;
    let mut silent_run = 0usize;
    let mut last_non_silent_end = phrase_end;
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

            let pos = cursor + i;
            if pos >= phrase_end {
                if l.abs() < SILENCE_THRESHOLD && r.abs() < SILENCE_THRESHOLD {
                    silent_run += 1;
                } else {
                    silent_run = 0;
                    last_non_silent_end = pos + 1;
                }
            }
        }

        cursor = block_end;
        blocks_done += 1;

        if cursor >= phrase_end && silent_run >= silence_window {
            break;
        }

        if blocks_done.is_multiple_of(16) && phrase_end > 0 {
            let share = (cursor as f64 / phrase_end as f64).min(0.99);
            call.progress(share, "")?;
        }
    }

    // Trim leading latency and trailing silence past `plan.length`.
    let start = latency.min(left_all.len());
    let end = last_non_silent_end.max(phrase_end).min(left_all.len());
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
