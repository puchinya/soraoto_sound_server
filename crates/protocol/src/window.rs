//! The sound of the window that an instrument opens by itself, in the event `SOUND` (spec §71.5 and §71.8).
use crate::{Kind, LAST, Message, PART, event};

/// Bytes before the samples.
const HEAD: usize = 24;
/// A block without a sample as large as this is silence, and does not go out.
pub const AUDIBLE: f32 = 1.0 / 65536.0;
/// Seconds of sound that may wait to go out.
pub const WAITS: f64 = 0.5;

/// The most frames that one message takes.
pub const fn most_frames(channels: usize) -> usize {
    (PART - HEAD) / 4 / channels
}

/// The event with a block, or none when there is nothing to hear. `position` counts the samples since the window opened.
/// All channels have the same length, up to `most_frames`.
pub fn message(instance: u32, position: u64, rate: f64, channels: &[&[f32]]) -> Option<Message> {
    let frames = channels.first()?.len();
    debug_assert!(channels.len() <= 2 && frames <= most_frames(channels.len()) && channels.iter().all(|c| c.len() == frames));
    // What is not a number is heard by nobody.
    let finite = |s: f32| if s.is_finite() { s } else { 0.0 };
    if !channels.iter().any(|c| c.iter().any(|s| finite(*s).abs() >= AUDIBLE)) {
        return None;
    }
    let mut body = Vec::with_capacity(HEAD + channels.len() * frames * 4);
    body.extend(position.to_le_bytes());
    body.extend(rate.to_le_bytes());
    body.extend((channels.len() as u32).to_le_bytes());
    body.extend((frames as u32).to_le_bytes());
    channels.iter().for_each(|c| c.iter().for_each(|s| body.extend(finite(*s).to_le_bytes())));
    Some(Message { kind: Kind::Event, flags: LAST, function: event::SOUND, instance, call: 0, status: 0, body })
}

/// How long the block is. None for what has another form.
pub fn seconds(body: &[u8]) -> Option<f64> {
    let word = |at: usize| Some(u32::from_le_bytes(body.get(at..at + 4)?.try_into().unwrap()) as usize);
    let (rate, channels, frames) = (f64::from_le_bytes(body.get(8..16)?.try_into().unwrap()), word(16)?, word(20)?);
    let whole = (1..=2).contains(&channels) && (1..=most_frames(channels)).contains(&frames) && body.len() == HEAD + channels * frames * 4;
    (whole && (8000.0..=192000.0).contains(&rate)).then(|| frames as f64 / rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_what_can_be_heard_becomes_a_message() {
        let quiet = [AUDIBLE * 0.9; 480];
        assert!(message(7, 0, 48000.0, &[&quiet, &quiet]).is_none());
        assert!(message(7, 0, 48000.0, &[&[f32::NAN; 480]]).is_none());
        let mut loud = quiet;
        (loud[479], loud[3]) = (-0.5, f32::INFINITY);
        let m = message(7, 960, 48000.0, &[&quiet, &loud]).unwrap();
        assert_eq!((m.kind, m.function, m.instance, m.call), (Kind::Event, event::SOUND, 7, 0));
        assert_eq!(seconds(&m.body), Some(0.01));
        assert_eq!(m.body[..8], 960u64.to_le_bytes());
        assert_eq!(m.body[m.body.len() - 4..], (-0.5f32).to_le_bytes());
        assert_eq!(m.body[HEAD + (480 + 3) * 4..][..4], 0f32.to_le_bytes());
    }
    #[test]
    fn another_form_has_no_length() {
        let body = message(1, 0, 48000.0, &[&[0.5; 10]]).unwrap().body;
        assert!(seconds(&body[..body.len() - 1]).is_none() && seconds(&[]).is_none());
        for (at, value) in [(16, 3u32), (20, 0), (20, u32::MAX)] {
            let mut other = body.clone();
            other[at..at + 4].copy_from_slice(&value.to_le_bytes());
            assert!(seconds(&other).is_none());
        }
        let most = vec![0.5; most_frames(2)];
        assert!(message(1, 0, 48000.0, &[&most, &most]).unwrap().body.len() <= PART);
    }
}
