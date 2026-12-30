//! How the notes of a phrase reach a plugin, so that each of them can have a pitch and an expression of its own.
use plugin::{Answer, invalid};
use protocol::Value;

/// What `midi_per_note` offers. Only VST3 has the last one.
pub const PER_NOTE_VALUES: [&str; 4] = ["auto", "one_channel", "mpe", "note_expression"];
/// The greatest pitch bend that MPE allows, in semitones.
pub const MOST_BEND: i64 = 96;
/// The channels of an MPE zone besides its master, which is channel 0.
const MPE_MEMBERS: u8 = 15;
/// The member channel for the notes that need nothing of their own.
const MPE_PLAIN: u8 = 1;
/// VST3 tunes a note by up to 120 semitones.
const MOST_TUNING: f64 = 120.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PerNote {
    /// All notes share the bend and the expressions of the first channel.
    #[default]
    OneChannel,
    /// A note with a bend or an expression has a channel for itself.
    Mpe,
    /// VST3 events that name their note.
    NoteExpression,
}

/// How the notes of one phrase are sent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoteSetup {
    pub per_note: PerNote,
    /// The semitones of a full pitch bend.
    pub bend_range: f64,
}

impl Default for NoteSetup {
    fn default() -> Self {
        Self::new(PerNote::OneChannel, 0.0)
    }
}

impl NoteSetup {
    /// `bend_range` is 0 for the usual one.
    fn new(per_note: PerNote, bend_range: f64) -> Self {
        let usual = if per_note == PerNote::Mpe { 48.0 } else { 2.0 };
        Self { per_note, bend_range: if bend_range > 0.0 { bend_range } else { usual } }
    }

    /// The MIDI channels that the notes use.
    pub fn channels(&self) -> std::ops::RangeInclusive<u8> {
        0..=if self.per_note == PerNote::Mpe { MPE_MEMBERS } else { 0 }
    }

    /// Fails for a pitch that the plugin would play wrong.
    pub fn check_bend(&self, semitones: f64) -> Answer<()> {
        let (most, hint) = match self.per_note {
            PerNote::NoteExpression => (MOST_TUNING, ""),
            _ => (self.bend_range, ": raise midi_bend_range, and the range of the plugin with it"),
        };
        if semitones.abs() > most + 1e-9 {
            return Err(invalid(format!("a pitch bend of {semitones:.2} semitones exceeds the range of {most}{hint}")));
        }
        Ok(())
    }

    /// The controllers that tell the plugin of this setup after another, as `(channel, controller, value)`.
    ///
    /// None for the usual setup, which every plugin has from the start.
    pub fn messages(&self, before: &Self) -> Vec<(u8, u8, u8)> {
        let mut out = Vec::new();
        // Closes the registered parameter at the end, so that no later data reaches it.
        let mut rpn = |channel, number, value| out.extend([(101, 0), (100, number), (6, value), (101, 127), (100, 127)].map(|(cc, v)| (channel, cc, v)));
        let range = self.bend_range.round() as u8;
        if self.per_note == PerNote::Mpe {
            rpn(0, 6, MPE_MEMBERS);
            // After the zone, which sets the range to its usual value.
            (1..=MPE_MEMBERS).for_each(|channel| rpn(channel, 0, range));
        } else {
            if before.per_note == PerNote::Mpe {
                rpn(0, 6, 0);
            }
            if self.per_note == PerNote::OneChannel && (*self != Self::default() || self != before) {
                rpn(0, 0, range);
            }
        }
        out
    }
}

/// The VST3 note expression of each kind that the plugin has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoteExpressions {
    pub tuning: Option<u32>,
    pub pressure: Option<u32>,
    pub timbre: Option<u32>,
    pub expression: Option<u32>,
    pub pan: Option<u32>,
}

/// What a plugin says that it can do, and the parameters of the user for it.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoteSupport {
    /// The ids of `midi_per_note` and `midi_bend_range`.
    pub params: Option<(u32, u32)>,
    pub mpe: bool,
    pub expressions: NoteExpressions,
}

impl NoteSupport {
    /// Whether the parameter is one of the host, which the plugin does not know.
    pub fn owns(&self, id: u32) -> bool {
        self.params.is_some_and(|(per_note, range)| id == per_note || id == range)
    }

    /// The setup for a phrase, from the values that its parameters begin with.
    pub fn setup(&self, request: &Value) -> NoteSetup {
        let first = |id: u32| {
            let lanes = request.get("parameters").list();
            let lane = lanes.iter().find(|p| p.get("id").int() == Some(id as i128))?;
            lane.get("values").list().first()?.number().filter(|v| v.is_finite())
        };
        let (choice, range) = self.params.map_or((0.0, 0.0), |(per_note, range)| (first(per_note).unwrap_or(0.0), first(range).unwrap_or(0.0)));
        // Without a tuning for each note, the first channel does more.
        let tunes = self.expressions.tuning.is_some();
        let per_note = match choice.round() as i64 {
            1 => PerNote::OneChannel,
            2 => PerNote::Mpe,
            3 if tunes => PerNote::NoteExpression,
            3 => PerNote::OneChannel,
            _ if tunes => PerNote::NoteExpression,
            _ if self.mpe => PerNote::Mpe,
            _ => PerNote::OneChannel,
        };
        NoteSetup::new(per_note, range.round().clamp(0.0, MOST_BEND as f64))
    }
}

/// The MPE channel for each note, given as `(start, end, needs its own)`.
///
/// Of the free channels a note takes the one that is free for the longest time, so that the last note there can fade.
pub fn mpe_channels(notes: &[(usize, usize, bool)]) -> Answer<Vec<u8>> {
    let mut order: Vec<usize> = (0..notes.len()).filter(|&i| notes[i].2).collect();
    order.sort_by_key(|&i| notes[i].0);
    let mut channels = vec![MPE_PLAIN; notes.len()];
    let mut free_from = [0usize; (MPE_MEMBERS - MPE_PLAIN) as usize];
    for i in order {
        let (start, end, _) = notes[i];
        let Some(slot) = (0..free_from.len()).filter(|&s| free_from[s] <= start).min_by_key(|&s| free_from[s]) else {
            return Err(invalid(format!("more than {} notes with their own pitch or expression sound together in MPE", free_from.len())));
        };
        free_from[slot] = end;
        channels[i] = MPE_PLAIN + 1 + slot as u8;
    }
    Ok(channels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::map;

    fn phrase(per_note: f64, range: f64) -> Value {
        let lane = |id: u32, value: f64| map! { "id" => id, "control_hz" => 50.0, "values" => vec![Value::from(value)] };
        map! { "parameters" => vec![lane(1, per_note), lane(2, range)] }
    }

    #[test]
    fn the_plugin_decides_unless_the_user_does() {
        let plain = NoteSupport { params: Some((1, 2)), ..Default::default() };
        let mpe = NoteSupport { mpe: true, ..plain };
        let tunes = NoteSupport { expressions: NoteExpressions { tuning: Some(2), ..Default::default() }, ..plain };
        let of = |s: &NoteSupport, choice, range| {
            let setup = s.setup(&phrase(choice, range));
            (setup.per_note, setup.bend_range)
        };
        assert_eq!(of(&plain, 0.0, 0.0), (PerNote::OneChannel, 2.0));
        assert_eq!(of(&mpe, 0.0, 0.0), (PerNote::Mpe, 48.0));
        assert_eq!(of(&tunes, 0.0, 0.0).0, PerNote::NoteExpression);
        assert_eq!(of(&mpe, 1.0, 12.0), (PerNote::OneChannel, 12.0));
        assert_eq!(of(&plain, 2.0, 24.0), (PerNote::Mpe, 24.0));
        assert_eq!(of(&plain, 3.0, 0.0), (PerNote::OneChannel, 2.0));
        assert_eq!(mpe.setup(&map! {}).per_note, PerNote::Mpe);
    }

    #[test]
    fn the_plugin_hears_of_an_unusual_setup_and_of_its_end() {
        let usual = NoteSetup::default();
        let (wide, mpe) = (NoteSetup::new(PerNote::OneChannel, 12.0), NoteSetup::new(PerNote::Mpe, 0.0));
        assert_eq!(usual.messages(&usual), []);
        assert_eq!(wide.messages(&wide), [(0, 101, 0), (0, 100, 0), (0, 6, 12), (0, 101, 127), (0, 100, 127)]);
        assert_eq!(usual.messages(&wide)[2], (0, 6, 2));
        let begin = mpe.messages(&usual);
        assert_eq!((begin.len(), begin[1], begin[2], begin[5 * 15 + 2]), (5 * 16, (0, 100, 6), (0, 6, 15), (15, 6, 48)));
        assert_eq!(usual.messages(&mpe).iter().filter(|m| m.1 == 6).copied().collect::<Vec<_>>(), [(0, 6, 0), (0, 6, 2)]);
    }

    #[test]
    fn notes_with_an_expression_have_a_channel_each() {
        // Plain notes share one. A channel rests for as long as possible.
        assert_eq!(mpe_channels(&[(0, 100, true), (0, 100, false), (0, 50, true), (100, 200, true), (100, 200, false)]).unwrap(), [2, 1, 3, 4, 1]);
        let mut chord = vec![(0, 100, true); 14];
        chord.push((100, 200, true));
        assert_eq!(mpe_channels(&chord).unwrap()[14], 2);
        chord.push((50, 60, false));
        assert!(mpe_channels(&chord).is_ok());
        chord.push((50, 60, true));
        assert!(mpe_channels(&chord).is_err());
    }
}
