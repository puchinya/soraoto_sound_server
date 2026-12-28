//! Sound as the instrument made it (spec §71.5). The Host brings it to the rate and the volume of the song.
use std::sync::Arc;

/// Bytes before the volume and the samples.
const HEAD: usize = 32;
/// Where the head says how the samples are, how they are arranged, and how many values the volume has.
const FORM: usize = 12;
const FILTER: usize = 13;
const GAINS: usize = 28;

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
}
fn size<T>(channels: &[Arc<Vec<T>>]) -> (usize, usize) {
    (channels.len(), channels.first().map_or(0, |c| c.len()))
}
fn put<T: Copy, const N: usize>(out: &mut Vec<u8>, channels: &[Arc<Vec<T>>], bytes: impl Fn(T) -> [u8; N]) {
    channels.iter().flat_map(|c| c.iter()).for_each(|s| out.extend(bytes(*s)));
}
impl Sound {
    pub fn encode(&self) -> Vec<u8> {
        let ((channels, length), form, width) = match &self.samples {
            Samples::S16(c) => (size(c), 1, 2),
            Samples::S24(c) => (size(c), 2, 3),
            Samples::F32(c) => (size(c), 3, 4),
        };
        let mut out = Vec::with_capacity(HEAD + self.gain.len() * 4 + channels * length * width);
        [self.lead, channels as u32, length as u32].iter().for_each(|n| out.extend(n.to_le_bytes()));
        out.extend([form, 0, 0, 0]);
        out.extend(self.rate.to_le_bytes());
        out.extend(if self.gain.is_empty() { 0.0 } else { self.gain_hz }.to_le_bytes());
        out.extend((self.gain.len() as u32).to_le_bytes());
        out.extend(self.gain.iter().flat_map(|g| g.to_le_bytes()));
        match &self.samples {
            Samples::S16(c) => put(&mut out, c, i16::to_le_bytes),
            Samples::S24(c) => put(&mut out, c, |s| [s as u8, (s >> 8) as u8, (s >> 16) as u8]),
            Samples::F32(c) => put(&mut out, c, f32::to_le_bytes),
        }
        out
    }
}

/// Arranges the samples of an encoded sound so that they become smaller when they are packed. None when it is no such sound.
pub fn filter(sound: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| sound.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let (length, gains) = (word(8)?, word(GAINS)?);
    let width = match (sound[FORM], sound[FILTER]) {
        (form @ 1..=3, 0) => form as usize + 1,
        _ => return None,
    };
    let from = HEAD.checked_add(gains.checked_mul(4)?)?;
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
        Sound { lead: 9, rate: 24000.0, samples, gain_hz: 50.0, gain }.encode()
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
            }
        }
        assert_eq!(filter(b"not a sound"), None);
        assert_eq!(filter(&[1; 40]), None);
    }
}
