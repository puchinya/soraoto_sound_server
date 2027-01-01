//! The tempo, the meter and the place in the song that a plugin sees while a phrase is made (Soraoto DSL §31.16).
use protocol::Value;

/// What a plugin needs of the song, as `renderer.timeline` of its descriptor says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineNeed {
    None,
    Tempo,
    /// Also what a plugin gets that does not say.
    Position,
}

impl TimelineNeed {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Tempo => "tempo",
            Self::Position => "position",
        }
    }
}

/// The song at one sample. Beats are quarter notes from the first bar, and may be negative.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Moment {
    pub sample: i64,
    pub beat: f64,
    pub bar_beat: f64,
    pub bpm: f64,
    pub numerator: u32,
    pub denominator: u32,
}

impl Moment {
    /// Samples until the next quarter note.
    pub fn to_next_beat(&self, rate: f64) -> u32 {
        ((self.beat.ceil() - self.beat) * 60.0 / self.bpm * rate).round() as u32
    }
}

#[derive(Clone, Copy, Debug)]
struct Meter {
    /// Where it begins, from the start of the phrase.
    sample: i64,
    /// Where a bar of it begins.
    beat: f64,
    numerator: u32,
    denominator: u32,
}

/// Tells the place in the song of each sample of a phrase.
#[derive(Clone, Debug)]
pub struct SongClock {
    rate: f64,
    /// Samples between two values of the tempo.
    step: f64,
    /// Beats from the start of the phrase, and the tempo there.
    tempo: Vec<(f64, f64)>,
    meters: Vec<Meter>,
    start: Moment,
}

impl SongClock {
    /// 120 BPM in 4/4 from the first bar on, when nothing plays that has a tempo.
    pub fn plain(rate: f64) -> Self {
        Self {
            rate,
            step: rate,
            tempo: vec![(0.0, 120.0)],
            meters: vec![Meter { sample: 0, beat: 0.0, numerator: 4, denominator: 4 }],
            start: Moment { sample: 0, beat: 0.0, bar_beat: 0.0, bpm: 120.0, numerator: 4, denominator: 4 },
        }
    }

    /// What a request says. A value that cannot be is left out.
    pub fn parse(request: &Value, rate: f64) -> Self {
        let timeline = request.get("timeline");
        let mut clock = Self::plain(rate);
        let lane = timeline.get("tempo");
        if let Some(hz) = lane.get("control_hz").number().filter(|hz| hz.is_finite() && *hz > 0.0) {
            clock.step = rate / hz;
            let values: Vec<f64> = lane.get("values").list().iter().filter_map(|v| v.number()).filter(|v| v.is_finite() && *v > 0.0).collect();
            let mut beat = 0.0;
            let mut before = None;
            let tempo: Vec<_> = values
                .into_iter()
                .map(|bpm| {
                    if let Some(before) = before {
                        beat += (before + bpm) / 2.0 / 60.0 / hz;
                    }
                    before = Some(bpm);
                    (beat, bpm)
                })
                .collect();
            if !tempo.is_empty() {
                clock.tempo = tempo;
            }
        }
        let position = timeline.get("position");
        let place = |key: &str| position.get(key).number().filter(|b| b.is_finite());
        let (beat, bar_beat) = (place("beat").unwrap_or(0.0), place("bar_beat").unwrap_or(0.0));
        let meters: Vec<Meter> = timeline
            .get("meters")
            .list()
            .iter()
            .filter_map(|m| {
                let of = |key: &str| m.get(key).int().and_then(|n| u32::try_from(n).ok());
                let (sample, numerator, denominator) = (of("at")?, of("numerator")?, of("denominator")?);
                // The first bar may have begun before the phrase. All others begin where their meter does.
                let begins = if sample == 0 { bar_beat } else { beat + clock.beats(sample as f64) };
                (numerator > 0 && denominator > 0).then_some(Meter { sample: sample as i64, beat: begins, numerator, denominator })
            })
            .collect();
        if meters.first().is_some_and(|m| m.sample == 0) {
            clock.meters = meters;
        }
        // Where the phrase would begin if the song had this tempo from its first bar on.
        clock.start = Moment { sample: (beat * 60.0 / clock.tempo[0].1 * rate).round() as i64, beat, ..clock.start };
        clock
    }

    /// Beats from the start of the phrase. The tempo moves evenly from one value to the next, and the last one stays.
    fn beats(&self, sample: f64) -> f64 {
        let i = ((sample / self.step) as usize).min(self.tempo.len() - 1);
        let (beat, bpm) = self.tempo[i];
        let seconds = (sample - i as f64 * self.step) / self.rate;
        let next = self.tempo.get(i + 1).map_or(bpm, |t| t.1);
        let there = bpm + (next - bpm) * (seconds * self.rate / self.step).min(1.0);
        beat + (bpm + there) / 2.0 / 60.0 * seconds
    }

    /// The song at a sample of the phrase.
    pub fn at(&self, sample: u64) -> Moment {
        let i = ((sample as f64 / self.step) as usize).min(self.tempo.len() - 1);
        let beat = self.start.beat + self.beats(sample as f64);
        let meter = self.meters.iter().rfind(|m| m.sample <= sample as i64).unwrap_or(&self.meters[0]);
        let bar = 4.0 * meter.numerator as f64 / meter.denominator as f64;
        Moment {
            sample: self.start.sample + sample as i64,
            beat,
            bar_beat: meter.beat + ((beat - meter.beat) / bar + 1e-9).floor() * bar,
            bpm: self.tempo[i].1,
            numerator: meter.numerator,
            denominator: meter.denominator,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::map;

    fn clock(tempo: &[f64], meters: &[(u32, u32, u32)], position: Option<(f64, f64)>) -> SongClock {
        let meters: Vec<Value> = meters.iter().map(|&(at, n, d)| map! { "at" => at, "numerator" => n, "denominator" => d }).collect();
        let values: Vec<Value> = tempo.iter().map(|&v| v.into()).collect();
        let position = position.map_or(Value::Null, |(beat, bar)| map! { "beat" => beat, "bar_beat" => bar });
        let timeline = map! { "tempo" => map! { "control_hz" => 50u32, "values" => values }, "meters" => meters, "position" => position };
        SongClock::parse(&map! { "timeline" => timeline }, 48000.0)
    }

    #[test]
    fn a_request_without_a_timeline_has_the_usual_tempo() {
        let m = SongClock::parse(&map! { "timeline" => Value::Null }, 48000.0).at(24000 * 5);
        assert_eq!(m, Moment { sample: 120_000, beat: 5.0, bar_beat: 4.0, bpm: 120.0, numerator: 4, denominator: 4 });
    }

    #[test]
    fn beats_and_bars_follow_the_place_of_the_phrase() {
        let c = clock(&[90.0], &[(0, 3, 4)], Some((10.0, 9.0)));
        assert_eq!((c.at(0).beat, c.at(0).bar_beat, c.at(0).sample), (10.0, 9.0, 320_000));
        // A quarter note at 90 BPM has 32000 samples.
        assert_eq!((c.at(64000).beat, c.at(64000).bar_beat, c.at(64000).bpm, c.at(64000).numerator), (12.0, 12.0, 90.0, 3));
        assert_eq!(c.at(16000).to_next_beat(48000.0), 16000);
    }

    #[test]
    fn a_pickup_counts_up_to_the_first_bar() {
        let c = clock(&[120.0], &[(0, 3, 4), (24000, 3, 4)], Some((-1.0, -1.0)));
        assert_eq!((c.at(0).beat, c.at(0).bar_beat, c.at(0).sample), (-1.0, -1.0, -24000));
        assert_eq!((c.at(24000).beat, c.at(24000).bar_beat), (0.0, 0.0));
        assert_eq!(c.at(24000 * 5).bar_beat, 3.0);
    }

    #[test]
    fn the_tempo_moves_and_its_last_value_stays() {
        // A second that slows down from 120 to 60 BPM has one and a half beats.
        let values: Vec<f64> = (0..=50).map(|i| 120.0 - 60.0 * i as f64 / 50.0).collect();
        let c = clock(&values, &[(0, 4, 4)], None);
        assert!((c.at(48000).beat - 1.5).abs() < 1e-9, "{}", c.at(48000).beat);
        assert!((c.at(96000).beat - 2.5).abs() < 1e-9 && c.at(96000).bpm == 60.0);
        assert!((c.at(480).beat - 0.0199).abs() < 1e-4, "{}", c.at(480).beat);
    }

    #[test]
    fn a_meter_begins_a_bar() {
        let c = clock(&[120.0], &[(0, 4, 4), (48000, 6, 8)], Some((2.0, 0.0)));
        assert_eq!((c.at(47999).numerator, c.at(47999).bar_beat), (4, 0.0));
        assert_eq!((c.at(48000).numerator, c.at(48000).denominator, c.at(48000).bar_beat), (6, 8, 4.0));
        assert_eq!(c.at(48000 + 72000).bar_beat, 7.0);
    }

    #[test]
    fn wrong_values_are_left_out() {
        let c = clock(&[0.0, f64::NAN, -3.0], &[(0, 0, 4)], Some((f64::NAN, 0.0)));
        assert_eq!((c.at(24000).beat, c.at(24000).bpm, c.at(24000).numerator), (1.0, 120.0, 4));
    }
}
