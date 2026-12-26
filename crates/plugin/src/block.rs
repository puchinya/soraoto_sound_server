//! Blocks of spec §29.12 in one message (spec §71): each has 16 bytes with its size before it, and its pointers count
//! from its own first byte.
use super::{Answer, Instrument, invalid};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    NoteOn { id: u64, pitch: f64, velocity: f32 },
    NoteOff { id: u64 },
}
/// Its frame, and an event or the value of a parameter.
type Step = (usize, Option<Event>, Option<(u32, f64)>);
const BLOCK: usize = 176;
const MOST_FRAMES: usize = 1 << 16;

fn at<const N: usize>(b: &[u8], from: usize) -> Answer<[u8; N]> {
    b.get(from..from.saturating_add(N)).map(|s| s.try_into().unwrap()).ok_or_else(|| invalid("a position lies outside of the block"))
}
fn word(b: &[u8], from: usize) -> Answer<usize> {
    Ok(u32::from_le_bytes(at(b, from)?) as usize)
}

/// Runs every block and writes its sound into its place.
pub fn run(body: &mut [u8], to: &mut dyn Instrument) -> Answer {
    let mut from = 0;
    while from < body.len() {
        let size = word(body, from)?;
        let block = body.get_mut(from + 16..from + 16 + size).filter(|_| size >= BLOCK && size % 16 == 0).ok_or_else(|| invalid("a block has a wrong size"))?;
        one(block, to)?;
        from += 16 + size;
    }
    Ok(())
}
fn one(b: &mut [u8], to: &mut dyn Instrument) -> Answer {
    if word(b, 4)? >> 16 != 1 {
        return Err(invalid("another version of the ABI"));
    }
    let frames = word(b, 8)?;
    if frames > MOST_FRAMES {
        return Err(invalid("too many frames"));
    }
    // Events and values by their place, values first.
    let mut steps: Vec<Step> = Vec::new();
    let (points, count) = (word(b, 56)?, word(b, 60)?.min(b.len() / 24));
    for i in 0..count {
        let p = points + i * 24;
        steps.push((word(b, p + 4)?, None, Some((word(b, p)? as u32, f64::from_le_bytes(at(b, p + 8)?)))));
    }
    let (events, count) = (word(b, 32)?, word(b, 36)?.min(b.len() / 64));
    for i in 0..count {
        let e = events + i * 64;
        let id = u64::from_le_bytes(at(b, e + 16)?);
        let event = match u16::from_le_bytes(at(b, e)?) {
            1 => Some(Event::NoteOn { id, pitch: f64::from_le_bytes(at(b, e + 24)?), velocity: f32::from_le_bytes(at(b, e + 32)?) }),
            2 => Some(Event::NoteOff { id }),
            _ => None,
        };
        steps.push((word(b, e + 12)?, event, None));
    }
    steps.sort_by_key(|s| s.0);
    if steps.last().is_some_and(|s| s.0 >= frames.max(1)) {
        return Err(invalid("an event lies outside of the block"));
    }
    // The first bus is the main output.
    let bus = word(b, 24)?;
    let channels = if word(b, 28)? == 0 { 0 } else { word(b, bus + 4)?.min(64) };
    let mut sound = vec![vec![0f32; frames]; channels];
    let (mut start, mut next) = (0, steps.iter().peekable());
    loop {
        while let Some((_, event, value)) = next.next_if(|s| s.0 <= start) {
            if let Some((id, v)) = value {
                to.set_parameter(*id, v.clamp(0.0, 1.0));
            }
            if let Some(e) = event {
                to.event(e);
            }
        }
        let end = next.peek().map_or(frames, |s| s.0);
        if end > start {
            to.process(&mut sound.iter_mut().map(|c| &mut c[start..end]).collect::<Vec<_>>());
        }
        start = end;
        if start >= frames {
            break;
        }
    }
    if channels > 0 {
        let (table, mut silent) = (word(b, bus + 8)?, 0u64);
        for (i, c) in sound.iter().enumerate() {
            silent |= (c.iter().all(|s| *s == 0.0) as u64) << i;
            let place = word(b, table + i * 4)?;
            let place = b.get_mut(place..place.saturating_add(frames * 4)).ok_or_else(|| invalid("a channel lies outside of the block"))?;
            place.as_chunks_mut::<4>().0.iter_mut().zip(c).for_each(|(to, s)| *to = s.to_le_bytes());
        }
        b.get_mut(bus + 16..bus + 24).ok_or_else(|| invalid("a bus lies outside of the block"))?.copy_from_slice(&silent.to_le_bytes());
    }
    // Nothing comes out but sound.
    for count in [48, 72, 112, 128, 148, 152, 168] {
        b[count..count + 4].fill(0);
    }
    Ok(())
}
