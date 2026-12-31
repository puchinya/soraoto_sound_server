//! Sound as the instrument made it (spec §71.5). The Host brings it to the rate and the volume of the song.
use crate::Value;
use std::{borrow::Cow, sync::Arc};

/// Bytes before the volume and the samples.
const HEAD: usize = 32;
/// Where the head says how the samples are, how they are arranged, its flags, and how many values the volume has.
const FORM: usize = 12;
const FILTER: usize = 13;
const FLAGS: usize = 14;
const GAINS: usize = 28;
/// Bit 0 of `flags`: CBOR phoneme timings follow `gain[]` (spec §71.5).
const FLAG_PHONEMES: u16 = 1;
/// Bit 1 of `flags`: the sounds of other outputs follow, right before the samples.
const FLAG_OUTPUTS: u16 = 2;

/// The samples of each channel, as their source has them.
#[derive(Clone, Debug, PartialEq)]
pub enum Samples {
    S16(Vec<Arc<Vec<i16>>>),
    /// From -2^23 to 2^23 - 1.
    S24(Vec<Arc<Vec<i32>>>),
    F32(Vec<Arc<Vec<f32>>>),
}
/// One or two channels of the same length.
#[derive(Clone, Debug, PartialEq)]
pub struct Sound {
    /// Samples of the song that sound before the phrase.
    pub lead: u32,
    /// The rate of these samples.
    pub rate: f64,
    pub samples: Samples,
    /// The volume in dB, with `gain_hz` values in a second from the first sample on. Without any, the sound stays as it is.
    pub gain_hz: f32,
    pub gain: Vec<f32>,
    /// Optional phoneme timing list (spec §31.16 / §71.5). Present only when `renderer.phonemes` is true.
    pub phonemes: Option<Vec<Value>>,
    /// The sound of the outputs beside the main one, by their buses (spec §31.16). They have the same lead, and nothing beside them.
    pub outputs: Vec<(u32, Sound)>,
}
fn size<T>(channels: &[Arc<Vec<T>>]) -> (usize, usize) {
    (channels.len(), channels.first().map_or(0, |c| c.len()))
}
fn put<T: Copy, const N: usize>(out: &mut Vec<u8>, channels: &[Arc<Vec<T>>], bytes: impl Fn(T) -> [u8; N]) {
    channels.iter().flat_map(|c| c.iter()).for_each(|s| out.extend(bytes(*s)));
}
impl Sound {
    pub fn encode(&self) -> Vec<u8> {
        join(self.encode_main(), &self.outputs.iter().map(|(bus, s)| (*bus, s.encode_main())).collect::<Vec<_>>())
    }
    fn encode_main(&self) -> Vec<u8> {
        let ((channels, length), form, width) = match &self.samples {
            Samples::S16(c) => (size(c), 1, 2),
            Samples::S24(c) => (size(c), 2, 3),
            Samples::F32(c) => (size(c), 3, 4),
        };
        let phonemes = self.phonemes.as_ref().map(|p| Value::List(p.clone()).encode());
        let flags: u16 = if phonemes.is_some() { FLAG_PHONEMES } else { 0 };
        let extra = phonemes.as_ref().map_or(0, |b| 4 + b.len());
        let mut out = Vec::with_capacity(HEAD + self.gain.len() * 4 + extra + channels * length * width);
        [self.lead, channels as u32, length as u32].iter().for_each(|n| out.extend(n.to_le_bytes()));
        out.extend([form, 0]);
        out.extend(flags.to_le_bytes());
        out.extend(self.rate.to_le_bytes());
        out.extend(if self.gain.is_empty() { 0.0 } else { self.gain_hz }.to_le_bytes());
        out.extend((self.gain.len() as u32).to_le_bytes());
        out.extend(self.gain.iter().flat_map(|g| g.to_le_bytes()));
        if let Some(p) = phonemes {
            out.extend((p.len() as u32).to_le_bytes());
            out.extend(p);
        }
        match &self.samples {
            Samples::S16(c) => put(&mut out, c, i16::to_le_bytes),
            Samples::S24(c) => put(&mut out, c, |s| [s as u8, (s >> 8) as u8, (s >> 16) as u8]),
            Samples::F32(c) => put(&mut out, c, f32::to_le_bytes),
        }
        out
    }
}

/// Puts the sounds of other outputs into the main one.
fn join(main: Vec<u8>, others: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let Some(at) = samples_offset(&main).filter(|_| !others.is_empty()) else { return main };
    let bytes: usize = others.iter().map(|(_, s)| 8 + s.len()).sum();
    let mut out = Vec::with_capacity(main.len() + 4 + bytes);
    out.extend(&main[..at]);
    out[FLAGS] |= FLAG_OUTPUTS as u8;
    out.extend((bytes as u32).to_le_bytes());
    for (bus, sound) in others {
        out.extend(bus.to_le_bytes());
        out.extend((sound.len() as u32).to_le_bytes());
        out.extend(sound);
    }
    out.extend(&main[at..]);
    out
}

/// The main sound without the others, and these with their buses. None when it is no such sound.
pub fn split(sound: &[u8]) -> Option<(Cow<'_, [u8]>, Vec<(u32, &[u8])>)> {
    let word = |at: usize| sound.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let at = samples_offset(sound)?;
    if sound[FLAGS] & FLAG_OUTPUTS as u8 == 0 {
        return Some((Cow::Borrowed(sound), Vec::new()));
    }
    let (end, mut others) = (at.checked_add(4)?.checked_add(word(at)? as usize)?, Vec::new());
    let (mut from, samples) = (at + 4, sound.get(end..)?);
    while from < end {
        let next = from.checked_add(8)?.checked_add(word(from + 4)? as usize).filter(|n| *n <= end)?;
        others.push((word(from)?, &sound[from + 8..next]));
        from = next;
    }
    let mut main = [&sound[..at], samples].concat();
    main[FLAGS] &= !(FLAG_OUTPUTS as u8);
    Some((Cow::Owned(main), others))
}

/// Changes the main sound and those of the other outputs, each alone. None when one of them cannot change.
pub fn each(sound: &[u8], change: impl Fn(&[u8]) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let (main, others) = split(sound)?;
    let others = others.into_iter().map(|(bus, s)| Some((bus, change(s)?))).collect::<Option<Vec<_>>>()?;
    Some(join(change(&main)?, &others))
}

/// Byte offset where the sample payload starts in an encoded `Sound` (skipping `gain[]` and optional `phonemes`), or where other outputs come first.
pub fn samples_offset(sound: &[u8]) -> Option<usize> {
    if sound.len() < HEAD {
        return None;
    }
    let word = |at: usize| sound.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let after = HEAD.checked_add(word(GAINS)?.checked_mul(4)?)?;
    let flags = u16::from_le_bytes([sound[FLAGS], sound[FLAGS + 1]]);
    if flags & FLAG_PHONEMES != 0 {
        let size = word(after)?;
        let at = after.checked_add(4)?.checked_add(size)?;
        (at <= sound.len()).then_some(at)
    } else {
        (after <= sound.len()).then_some(after)
    }
}

/// An encoded sound, which is not arranged and has no other outputs.
pub struct View<'a> {
    pub channels: usize,
    pub length: usize,
    pub rate: f64,
    /// Everything before the samples.
    pub head: &'a [u8],
    width: usize,
    samples: &'a [u8],
}
impl<'a> View<'a> {
    pub fn new(sound: &'a [u8]) -> Option<Self> {
        let word = |at: usize| sound.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
        let (channels, length, from) = (word(4)?, word(8)?, samples_offset(sound)?);
        let width = match (sound[FORM], sound[FILTER]) {
            (form @ 1..=3, 0) => form as usize + 1,
            _ => return None,
        };
        let samples = sound.get(from..)?;
        (samples.len() == channels.checked_mul(length)?.checked_mul(width)?).then(|| Self { channels, length, rate: f64::from_le_bytes(sound[16..24].try_into().unwrap()), head: &sound[..from], width, samples })
    }
    /// Whether nothing of it can be heard, below -96 dBFS.
    pub fn is_silent(&self) -> bool {
        (0..self.channels).all(|c| self.each_sample(c).all(|s| !s.is_finite() || s.abs() < 1.5848932e-5))
    }
    /// The samples of a channel, from -1 to 1.
    pub fn channel(&self, c: usize) -> Vec<f64> {
        self.each_sample(c).collect()
    }
    fn each_sample(&self, c: usize) -> impl Iterator<Item = f64> {
        let size = self.length * self.width;
        let whole = |b: &[u8]| b.iter().rev().fold(0u32, |n, b| n << 8 | *b as u32);
        let width = self.width;
        self.samples[c * size..(c + 1) * size]
            .chunks_exact(width)
            .map(move |b| match width {
                2 => whole(b) as u16 as i16 as f64 / 32768.0,
                3 => ((whole(b) << 8) as i32 >> 8) as f64 / 8388608.0,
                _ => f32::from_bits(whole(b)) as f64,
            })
    }
}
/// A head for the same sound with `bytes` of another form, whose samples are at 48 kHz.
pub fn with(head: &[u8], length: usize, form: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = [head, bytes].concat();
    out[8..12].copy_from_slice(&(length as u32).to_le_bytes());
    out[FORM] = form;
    out[16..24].copy_from_slice(&48000f64.to_le_bytes());
    out
}

/// What `filter` was given.
pub fn unfilter(sound: &[u8]) -> Option<Vec<u8>> {
    each(sound, unfilter_one)
}
fn unfilter_one(sound: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| sound.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let (length, from) = (word(8)?, samples_offset(sound)?);
    let width = match (sound[FORM], sound[FILTER]) {
        (form @ 1..=3, 1) => form as usize + 1,
        _ => return None,
    };
    if length == 0 || !sound.get(from..)?.len().is_multiple_of(length * width) {
        return None;
    }
    let mut out = sound.to_vec();
    out[FILTER] = 0;
    for (from, to) in sound[from..].chunks_exact(length * width).zip(out[from..].chunks_exact_mut(length * width)) {
        let (mut last, mut before) = (0u32, 0u32);
        for (i, s) in to.chunks_exact_mut(width).enumerate() {
            let z = (0..width).fold(0u32, |n, b| n | (from[b * length + i] as u32) << (8 * b));
            let x = if width == 4 {
                z
            } else {
                let x = ((z >> 1) ^ (z & 1).wrapping_neg()).wrapping_add(last.wrapping_mul(2)).wrapping_sub(before);
                (before, last) = (last, x);
                x
            };
            s.copy_from_slice(&x.to_le_bytes()[..width]);
        }
    }
    Some(out)
}

/// Arranges the samples of an encoded sound so that they become smaller when they are packed. None when it is no such sound.
pub fn filter(sound: &[u8]) -> Option<Vec<u8>> {
    each(sound, filter_one)
}
fn filter_one(sound: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| sound.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let (length, from) = (word(8)?, samples_offset(sound)?);
    let width = match (sound[FORM], sound[FILTER]) {
        (form @ 1..=3, 0) => form as usize + 1,
        _ => return None,
    };
    let samples = sound.get(from..)?;
    if length == 0 || samples.len() != word(4)?.checked_mul(length)?.checked_mul(width)? {
        return None;
    }
    let mut out = sound.to_vec();
    out[FILTER] = 1;
    // The bits above those of the sample are cut off in the end, so that the numbers go round as the samples do.
    let up = 32 - 8 * width as u32;
    for (from, to) in samples.chunks_exact(length * width).zip(out[from..].chunks_exact_mut(length * width)) {
        let (mut last, mut before) = (0i32, 0i32);
        for (i, s) in from.chunks_exact(width).enumerate() {
            let x = s.iter().rev().fold(0u32, |n, b| n << 8 | *b as u32) as i32;
            let z = if width == 4 {
                x as u32
            } else {
                let d = (x.wrapping_sub(last.wrapping_mul(2)).wrapping_add(before) << up) >> up;
                (before, last) = (last, x);
                ((d << 1) ^ (d >> 31)) as u32
            };
            (0..width).for_each(|b| to[b * length + i] = (z >> (8 * b)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// As the Host does it.
    fn back(sound: &[u8], at: usize, length: usize, width: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for c in sound[at..].chunks_exact(length * width) {
            let (mut last, mut before, mask) = (0i64, 0i64, (1i64 << (8 * width)) - 1);
            for i in 0..length {
                let z = (0..width).map(|b| (c[b * length + i] as i64) << (8 * b)).sum::<i64>();
                let x = if width == 4 { z } else { ((if z & 1 == 0 { z / 2 } else { -(z + 1) / 2 }) + 2 * last - before) & mask };
                (before, last) = (last, x);
                out.extend(&x.to_le_bytes()[..width]);
            }
        }
        out
    }
    fn sound(samples: Samples, gain: Vec<f32>) -> Vec<u8> {
        Sound { lead: 9, rate: 24000.0, samples, gain_hz: 50.0, gain, phonemes: None, outputs: Vec::new() }.encode()
    }
    #[test]
    fn phonemes_header_survives_filter_and_view() {
        let ph = vec![crate::map! { "note" => 0u32, "index" => 0u32, "phoneme" => "a", "start" => 0i32, "end" => 100i32, "base_start" => 0i32, "base_end" => 100i32 }];
        let plain = Sound { lead: 12, rate: 24000.0, samples: Samples::S16(vec![Arc::new(vec![10, 20, -30, 40])]), gain_hz: 50.0, gain: vec![-3.0], phonemes: Some(ph.clone()), outputs: Vec::new() }.encode();
        assert_eq!(u16::from_le_bytes([plain[FLAGS], plain[FLAGS + 1]]), FLAG_PHONEMES);
        let view = View::new(&plain).unwrap();
        assert_eq!(view.length, 4);
        let ph_bytes = Value::List(ph).encode();
        let after = HEAD + 4;
        assert_eq!(u32::from_le_bytes(view.head[after..after + 4].try_into().unwrap()) as usize, ph_bytes.len());
        assert_eq!(&view.head[after + 4..], ph_bytes.as_slice());
        let arranged = filter(&plain).unwrap();
        assert_eq!(arranged[FILTER], 1);
        assert_eq!(&arranged[..FILTER], &plain[..FILTER]);
        assert_eq!(&arranged[FLAGS..view.head.len()], &plain[FLAGS..view.head.len()]);
        assert_eq!(unfilter(&arranged).unwrap(), plain);
    }
    #[test]
    fn other_outputs_lie_before_the_samples() {
        let one = |v: i16| Sound { lead: 9, rate: 24000.0, samples: Samples::S16(vec![Arc::new(vec![v; 40])]), gain_hz: 0.0, gain: Vec::new(), phonemes: None, outputs: Vec::new() };
        let ph = vec![crate::map! { "phoneme" => "a" }];
        let main = Sound { gain_hz: 50.0, gain: vec![-3.0], phonemes: Some(ph), ..one(1) };
        let whole = Sound { outputs: vec![(5, one(2)), (7, one(3))], ..main.clone() }.encode();
        assert_eq!(whole[FLAGS], 3);
        let (first, others) = split(&whole).unwrap();
        assert_eq!(&*first, main.encode());
        assert_eq!(others, [(5, &one(2).encode()[..]), (7, &one(3).encode()[..])]);
        // The list comes right before the samples of the main sound, after its size in bytes.
        let (samples, bytes) = (80, 2 * (8 + HEAD + 80));
        assert_eq!(whole[whole.len() - samples - bytes - 4..][..8], [&(bytes as u32).to_le_bytes()[..], &5u32.to_le_bytes()].concat());
        // Each is arranged on its own, and comes back.
        let arranged = filter(&whole).unwrap();
        assert!(split(&arranged).unwrap().1.iter().all(|(_, s)| s[FILTER] == 1) && arranged[FILTER] == 1);
        assert_eq!(unfilter(&arranged).unwrap(), whole);
        // What is cut off is no such sound.
        assert!((HEAD..whole.len() - samples).all(|n| split(&whole[..n]).is_none_or(|(_, o)| o.is_empty())));
        assert!(View::new(&first).is_some_and(|v| !v.is_silent()) && View::new(&one(0).encode()).unwrap().is_silent());
    }
    #[test]
    fn the_head_says_what_follows() {
        let b = sound(Samples::S16(vec![vec![1, -2, 3].into()]), vec![-6.0]);
        assert_eq!(b, [&[9, 0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0, 1, 0, 0, 0][..], &24000f64.to_le_bytes(), &50f32.to_le_bytes(), &[1, 0, 0, 0], &(-6f32).to_le_bytes(), &[1, 0, 254, 255, 3, 0]].concat());
        assert_eq!(sound(Samples::F32(vec![Vec::new().into()]), Vec::new())[24..], [0; 8]);
    }
    #[test]
    fn what_is_arranged_comes_back() {
        let wild = |i: i32, most: i32| match i % 5 { 0 => most, 1 => -most - 1, 2 => 0, _ => (i.wrapping_mul(7_919_777)) % most };
        let s16 = |by: i32| Arc::new((0..500).map(|i| wild(i * by, i16::MAX as i32) as i16).collect());
        let s24 = |by: i32| Arc::new((0..500).map(|i| wild(i * by, (1 << 23) - 1)).collect());
        for (samples, width) in [(Samples::S16(vec![s16(1), s16(3)]), 2), (Samples::S24(vec![s24(1), s24(3)]), 3), (Samples::F32(vec![Arc::new((0..500).map(|i| (i as f32).sin()).collect())]), 4)] {
            for gain in [vec![], vec![0.0, 1.0]] {
                let (plain, at) = (sound(samples.clone(), gain.clone()), HEAD + gain.len() * 4);
                let other = filter(&plain).unwrap();
                assert!(plain != other && other.len() == plain.len() && other[FILTER] == 1);
                assert!(back(&other, at, 500, width) == plain[at..]);
                assert!(unfilter(&other).unwrap() == plain);
            }
        }
        assert_eq!(filter(b"not a sound"), None);
        assert_eq!(filter(&[1; 40]), None);
    }
}
