//! Sound that is small and not exact (spec §71.5), by libopus.
use protocol::sound::{self, View};
use std::{f64::consts::PI, ffi::CStr, ptr::NonNull};

/// The only rate, and the samples of a packet.
pub const RATE: u32 = 48000;
pub const PACKET: usize = 960;
/// The bits per second that a device may ask for.
pub const BITRATES: [u32; 2] = [96_000, 128_000];
/// How a sound says that it is in this form.
const FORM: u8 = 4;
const LONGEST: usize = 4000;

pub struct Encoder {
    own: NonNull<opusic_sys::OpusEncoder>,
    channels: usize,
}
// SAFETY: libopus keeps nothing that belongs to a thread.
unsafe impl Send for Encoder {}
impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: it was made by `opus_encoder_create` and nobody else has it.
        unsafe { opusic_sys::opus_encoder_destroy(self.own.as_ptr()) }
    }
}
impl Encoder {
    /// `live` delays the sound by 2.5 ms only, for a little less quality.
    pub fn new(channels: usize, bitrate: u32, live: bool) -> Option<Self> {
        let kind = if live { opusic_sys::OPUS_APPLICATION_RESTRICTED_LOWDELAY } else { opusic_sys::OPUS_APPLICATION_AUDIO };
        let mut error = 0;
        // SAFETY: libopus checks the numbers, and says null when it does not take them.
        let own = Self { own: NonNull::new(unsafe { opusic_sys::opus_encoder_create(RATE as i32, channels as i32, kind, &mut error) })?, channels };
        // SAFETY: this request takes one i32.
        let set = unsafe { opusic_sys::opus_encoder_ctl(own.own.as_ptr(), opusic_sys::OPUS_SET_BITRATE_REQUEST, bitrate as i32) };
        (set == opusic_sys::OPUS_OK).then_some(own)
    }
    fn delay(&self) -> usize {
        let mut n = 0i32;
        // SAFETY: this request writes one i32.
        unsafe { opusic_sys::opus_encoder_ctl(self.own.as_ptr(), opusic_sys::OPUS_GET_LOOKAHEAD_REQUEST, &mut n) };
        n as usize
    }
    /// `PACKET` samples of each channel, one channel beside the other.
    pub fn packet(&mut self, samples: &[f32]) -> Option<Vec<u8>> {
        assert_eq!(samples.len(), PACKET * self.channels);
        let mut out = vec![0u8; LONGEST];
        // SAFETY: both have the sizes that they say.
        let n = unsafe { opusic_sys::opus_encode_float(self.own.as_ptr(), samples.as_ptr(), PACKET as i32, out.as_mut_ptr(), LONGEST as i32) };
        out.truncate(usize::try_from(n).ok()?);
        Some(out)
    }
}

/// A stream of Ogg (RFC 3533).
#[derive(Default)]
struct Ogg {
    out: Vec<u8>,
    laces: Vec<u8>,
    body: Vec<u8>,
    pages: u32,
}
impl Ogg {
    fn add(&mut self, packet: &[u8]) {
        self.laces.extend(std::iter::repeat_n(255, packet.len() / 255).chain([(packet.len() % 255) as u8]));
        self.body.extend(packet);
    }
    fn page(&mut self, position: u64, last: bool) {
        let from = self.out.len();
        self.out.extend(b"OggS\0");
        self.out.push(if self.pages == 0 { 2 } else { 0 } | if last { 4 } else { 0 });
        self.out.extend(position.to_le_bytes());
        self.out.extend(1u32.to_le_bytes());
        self.out.extend(self.pages.to_le_bytes());
        self.out.extend([0; 4]);
        self.out.push(self.laces.len() as u8);
        self.out.append(&mut self.laces);
        self.out.append(&mut self.body);
        let sum = self.out[from..].iter().fold(0u32, |c, b| c << 8 ^ SUMS[(c >> 24) as usize ^ *b as usize]);
        self.out[from + 22..from + 26].copy_from_slice(&sum.to_le_bytes());
        self.pages += 1;
    }
}
static SUMS: [u32; 256] = {
    let (mut all, mut i) = ([0; 256], 0);
    while i < 256 {
        let (mut r, mut j) = ((i as u32) << 24, 0);
        while j < 8 {
            r = if r & 0x8000_0000 != 0 { r << 1 ^ 0x04c1_1db7 } else { r << 1 };
            j += 1;
        }
        all[i] = r;
        i += 1;
    }
    all
};

/// The channels as a file of Ogg Opus (RFC 7845).
fn file(channels: &[Vec<f64>], bitrate: u32) -> Option<Vec<u8>> {
    let mut encoder = Encoder::new(channels.len(), bitrate, false)?;
    let (delay, length) = (encoder.delay(), channels[0].len());
    let (mut ogg, end) = (Ogg::default(), delay + length);
    let mut about = b"OpusHead\x01".to_vec();
    about.push(channels.len() as u8);
    about.extend((delay as u16).to_le_bytes());
    about.extend(RATE.to_le_bytes());
    about.extend([0; 3]);
    ogg.add(&about);
    ogg.page(0, false);
    // SAFETY: it is a text that is always there.
    let maker = unsafe { CStr::from_ptr(opusic_sys::opus_get_version_string()) }.to_bytes();
    ogg.add(&[b"OpusTags", &(maker.len() as u32).to_le_bytes()[..], maker, &[0; 4]].concat());
    ogg.page(0, false);
    // Silence at the end pushes the delay of the encoder out.
    let packets = end.div_ceil(PACKET).max(1);
    for i in 0..packets {
        let part: Vec<f32> = (i * PACKET..(i + 1) * PACKET).flat_map(|at| channels.iter().map(move |c| c.get(at).copied().unwrap_or(0.0) as f32)).collect();
        ogg.add(&encoder.packet(&part)?);
        // A page has 255 pieces at most.
        if i + 1 == packets || ogg.laces.len() >= 200 {
            ogg.page(((i + 1) * PACKET).min(end) as u64, i + 1 == packets);
        }
    }
    Some(ogg.out)
}

fn common(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { common(b, a % b) }
}
/// To 48 kHz, with the windowed sinc of the spec.
fn resample(x: &[f64], from: f64) -> Vec<f64> {
    let to = RATE as f64;
    if from == to {
        return x.to_vec();
    }
    let (step, cut) = (from / to, 0.97 * (to / from).min(1.0));
    let wide = (16.0 / cut).ceil();
    let taps = |part: f64| -> Vec<f64> {
        (0..2 * wide as usize)
            .map(|n| {
                let d = part + wide - 1.0 - n as f64;
                (if d == 0.0 { cut } else { (PI * d * cut).sin() / (PI * d) }) * (0.5 + 0.5 * (PI * d / wide).cos())
            })
            .collect()
    };
    // Between whole rates only a few places between two samples come up, again and again.
    let known = (from.fract() == 0.0).then(|| common(from as u64, RATE as u64)).map(|k| (from as u64 / k, RATE as u64 / k)).filter(|(_, q)| *q <= 2048);
    let all: Vec<Vec<f64>> = known.map_or(Vec::new(), |(p, q)| (0..q).map(|j| taps((j * p % q) as f64 / q as f64)).collect());
    let sum = |at: usize, taps: &[f64]| {
        let first = at as i64 - wide as i64 + 1;
        taps.iter().enumerate().skip((-first).max(0) as usize).map_while(|(n, h)| Some(x.get((first + n as i64) as usize)? * h)).sum()
    };
    (0..(x.len() as f64 / step) as usize)
        .map(|j| match known {
            Some((p, q)) => sum((j as u64 * p / q) as usize, &all[(j as u64 % q) as usize]),
            None => sum((j as f64 * step) as usize, &taps((j as f64 * step).fract())),
        })
        .collect()
}

/// The same sound in a small form, which is not exact. None when it is no such sound.
pub fn small(whole: &[u8], bitrate: u32) -> Option<Vec<u8>> {
    sound::each(whole, |one| small_one(one, bitrate))
}
fn small_one(whole: &[u8], bitrate: u32) -> Option<Vec<u8>> {
    let v = View::new(whole).filter(|v| (1..=2).contains(&v.channels) && (8000.0..=192_000.0).contains(&v.rate))?;
    let channels: Vec<Vec<f64>> = (0..v.channels).map(|c| resample(&v.channel(c), v.rate)).collect();
    Some(sound::with(v.head, channels[0].len(), FORM, &file(&channels, bitrate)?))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use protocol::sound::{Samples, Sound};
    use std::sync::Arc;
    /// The samples of packets, one channel beside the other.
    pub fn decode<'a>(packets: impl IntoIterator<Item = &'a [u8]>, channels: usize) -> Vec<f32> {
        let mut error = 0;
        let own = unsafe { opusic_sys::opus_decoder_create(RATE as i32, channels as i32, &mut error) };
        let (mut out, mut part) = (Vec::new(), vec![0f32; PACKET * channels]);
        for p in packets {
            assert_eq!(unsafe { opusic_sys::opus_decode_float(own, p.as_ptr(), p.len() as i32, part.as_mut_ptr(), PACKET as i32, 0) }, PACKET as i32);
            out.extend(&part);
        }
        unsafe { opusic_sys::opus_decoder_destroy(own) };
        out
    }
    fn wave(rate: f64, hz: f64, length: usize) -> Vec<f64> {
        (0..length).map(|i| (i as f64 / rate * hz * 2.0 * PI).sin() * 0.5).collect()
    }
    /// The largest difference, away from the ends.
    fn far(a: &[f64], b: &[f64]) -> f64 {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).skip(2000).take(a.len() - 4000).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max)
    }
    #[test]
    fn other_rates_become_48_khz() {
        for (from, length) in [(24000.0, 24000), (44100.0, 44100), (96000.0, 96000), (44100.5, 44100)] {
            let made = resample(&wave(from, 1000.0, length), from);
            assert!(made.len() == (length as f64 / (from / 48000.0)) as usize && far(&made, &wave(48000.0, 1000.0, made.len())) < 1e-3, "{from}");
        }
    }
    #[test]
    fn a_small_sound_has_the_same_length_and_no_delay() {
        let length = 30_011;
        let own: Vec<i16> = wave(24000.0, 300.0, length).iter().map(|x| (x * 32768.0) as i16).collect();
        let other: Vec<i16> = own.iter().map(|x| x / 2).collect();
        let sound = Sound { lead: 7, rate: 24000.0, samples: Samples::S16(vec![Arc::new(own), Arc::new(other)]), gain_hz: 10.0, gain: vec![-3.0, 1.0], phonemes: None, outputs: Vec::new() };
        let whole = sound.encode();
        let made = small(&whole, 96_000).unwrap();
        let word = |at: usize| u32::from_le_bytes(made[at..at + 4].try_into().unwrap()) as usize;
        assert!((word(0), word(4), word(8), made[12], made[13], word(28)) == (7, 2, 2 * length, 4, 0, 2) && made[16..24] == 48000f64.to_le_bytes() && made[32..40] == whole[32..40] && made.len() < whole.len() / 2);
        // The packets of the file, whose last page says where the sound ends.
        let (mut at, mut packets, mut open, mut skip, mut end) = (40, Vec::new(), Vec::new(), 0, 0);
        while at < made.len() {
            assert_eq!(&made[at..at + 5], b"OggS\0");
            let laces = &made[at + 27..at + 27 + made[at + 26] as usize];
            end = u64::from_le_bytes(made[at + 6..at + 14].try_into().unwrap()) as usize;
            at += 27 + laces.len();
            for n in laces {
                open.extend(&made[at..at + *n as usize]);
                at += *n as usize;
                if *n < 255 {
                    packets.push(std::mem::take(&mut open));
                }
            }
        }
        for p in packets.drain(..2) {
            if p.starts_with(b"OpusHead") {
                skip = u16::from_le_bytes([p[10], p[11]]) as usize;
            }
        }
        let back = decode(packets.iter().map(Vec::as_slice), 2);
        assert!(end - skip == 2 * length && back.len() / 2 >= end);
        for (c, volume) in [(0, 1.0), (1, 0.5)] {
            let own: Vec<f64> = back.iter().skip(c).step_by(2).map(|x| *x as f64 / volume).skip(skip).take(2 * length).collect();
            assert!(far(&own, &wave(48000.0, 300.0, 2 * length)) < 0.05);
        }
    }
    #[test]
    fn every_output_becomes_small() {
        let one = |hz: f64| Sound { lead: 7, rate: 24000.0, samples: Samples::S16(vec![Arc::new(wave(24000.0, hz, 12_000).iter().map(|x| (x * 32768.0) as i16).collect())]), gain_hz: 0.0, gain: Vec::new(), phonemes: None, outputs: Vec::new() };
        let whole = Sound { outputs: vec![(5, one(500.0)), (9, one(700.0))], ..one(300.0) }.encode();
        let made = small(&whole, 96_000).unwrap();
        let (main, others) = sound::split(&made).unwrap();
        assert!(*main == small(&one(300.0).encode(), 96_000).unwrap());
        assert!(others[0] == (5, &small(&one(500.0).encode(), 96_000).unwrap()[..]) && others[1] == (9, &small(&one(700.0).encode(), 96_000).unwrap()[..]));
    }
    #[test]
    fn a_live_stream_is_late_by_120_samples() {
        let mut encoder = Encoder::new(1, 128_000, true).unwrap();
        assert_eq!(encoder.delay(), 120);
        let own = wave(48000.0, 440.0, PACKET * 40);
        let packets: Vec<Vec<u8>> = own.chunks(PACKET).map(|p| encoder.packet(&p.iter().map(|x| *x as f32).collect::<Vec<_>>()).unwrap()).collect();
        let back: Vec<f64> = decode(packets.iter().map(Vec::as_slice), 1).into_iter().map(f64::from).collect();
        assert!(far(&back[120..], &own[..own.len() - 120]) < 0.05);
    }
    #[test]
    fn small_sound_preserves_phonemes_header() {
        let length = 4800;
        let own: Vec<i16> = wave(24000.0, 300.0, length).iter().map(|x| (x * 32768.0) as i16).collect();
        let ph = vec![protocol::map! { "note" => 0u32, "index" => 0u32, "phoneme" => "k", "start" => -120i32, "end" => 40i32, "base_start" => -100i32, "base_end" => 40i32 }];
        let whole = Sound { lead: 240, rate: 24000.0, samples: Samples::S16(vec![Arc::new(own)]), gain_hz: 10.0, gain: vec![-2.0], phonemes: Some(ph.clone()), outputs: Vec::new() }.encode();
        let made = small(&whole, 96_000).unwrap();
        let at = protocol::sound::samples_offset(&made).unwrap();
        assert_eq!(u16::from_le_bytes([made[14], made[15]]), 1);
        assert_eq!(made[12], FORM);
        assert_eq!(made[16..24], 48000f64.to_le_bytes());
        assert_eq!(&made[32..at], &whole[32..at]);
        assert_eq!(&made[at..at + 5], b"OggS\0");
        let ph_bytes = protocol::Value::List(ph).encode();
        assert_eq!(&made[40..at], ph_bytes.as_slice());
    }
}
