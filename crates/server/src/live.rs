//! Sound that an instrument makes block by block while somebody plays, as packets of Opus (spec §71.5).
use crate::{
    opus::{BITRATES, Encoder, PACKET, RATE},
    shelf::{Answer, invalid},
};
use protocol::{Failure, instance, status};

/// Before every block.
const HEAD: usize = 16;

/// What one instance plays, from `start_processing` to `stop_processing`.
#[derive(Default)]
pub struct Stream {
    /// The rate that the instrument was configured with.
    pub rate: f64,
    now: Now,
}
#[derive(Default)]
enum Now {
    /// It does not play, or something failed.
    #[default]
    Over,
    Fresh,
    Exact,
    Small(u32, usize, Encoder),
}

fn word(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(at..at.checked_add(4)?)?.try_into().unwrap()) as usize)
}
/// The blocks of a call.
fn blocks(mut body: &[u8]) -> Option<Vec<&[u8]>> {
    let mut all = Vec::new();
    while !body.is_empty() {
        let size = word(body, 0)?;
        all.push(body.get(HEAD..HEAD.checked_add(size)?)?);
        body = &body[HEAD + size..];
    }
    Some(all)
}
/// Where the channels of the one output of a block are.
fn output(b: &[u8]) -> Option<Vec<usize>> {
    if word(b, 8)? != PACKET || word(b, 28)? != 1 {
        return None;
    }
    let bus = word(b, 24)?;
    let (channels, table) = (word(b, bus.checked_add(4)?)?, word(b, bus.checked_add(8)?)?);
    if !(1..=2).contains(&channels) {
        return None;
    }
    let places: Vec<usize> = (0..channels).map(|c| word(b, table.checked_add(c * 4)?)).collect::<Option<_>>()?;
    places.iter().all(|p| p.checked_add(PACKET * 4).is_some_and(|end| end <= b.len())).then_some(places)
}

impl Stream {
    /// One of the calls around the sound went well.
    pub fn step(&mut self, function: u16) {
        match function {
            instance::START_PROCESSING => self.now = Now::Fresh,
            instance::STOP_PROCESSING => self.now = Now::Over,
            _ => {}
        }
    }
    pub fn fail(&mut self) {
        self.now = Now::Over;
    }
    fn wrong() -> Failure {
        Failure::new(status::BAD_STATE, "one sound keeps its form and its bit rate from start to stop")
    }
    /// Before exact sound is made.
    pub fn exact(&mut self) -> Answer {
        match self.now {
            // The instrument itself says that it does not play.
            Now::Over => Ok(()),
            Now::Fresh | Now::Exact => {
                self.now = Now::Exact;
                Ok(())
            }
            Now::Small(..) => Err(Self::wrong()),
        }
    }
    /// Before sound that is not exact is made: the blocks for the instrument.
    pub fn small<'a>(&mut self, body: &'a [u8]) -> Answer<&'a [u8]> {
        let (bitrate, rest) = bitrate(body)?;
        if self.rate != RATE as f64 {
            return Err(invalid("small sound is at 48 kHz"));
        }
        let all: Option<Vec<usize>> = blocks(rest).and_then(|b| b.iter().map(|b| output(b).map(|o| o.len())).collect());
        let channels = all.as_ref().and_then(|a| a.first().copied()).filter(|c| all.iter().flatten().all(|n| n == c)).ok_or_else(|| invalid("a block of small sound has 960 samples and one output of one or two channels"))?;
        match &self.now {
            Now::Fresh => self.now = Now::Small(bitrate, channels, Encoder::new(channels, bitrate, true).ok_or_else(|| Failure::new(status::INTERNAL, "no Opus"))?),
            Now::Small(b, c, _) if (*b, *c) == (bitrate, channels) => {}
            _ => return Err(Self::wrong()),
        }
        Ok(rest)
    }
    /// The answer for what the instrument made of the blocks.
    pub fn packets(&mut self, made: &[u8]) -> Answer<Vec<u8>> {
        let broken = || Failure::new(status::INTERNAL, "the instrument gave broken blocks");
        let Now::Small(_, channels, encoder) = &mut self.now else { return Err(broken()) };
        let mut out = Vec::new();
        for b in blocks(made).ok_or_else(broken)? {
            let places = output(b).filter(|p| p.len() == *channels).ok_or_else(broken)?;
            let samples: Vec<f32> = (0..PACKET).flat_map(|i| places.iter().map(move |p| f32::from_le_bytes(b[p + i * 4..p + i * 4 + 4].try_into().unwrap()))).collect();
            let packet = encoder.packet(&samples).ok_or_else(broken)?;
            out.extend((samples.iter().all(|s| *s == 0.0) as u32).to_le_bytes());
            out.extend((packet.len() as u32).to_le_bytes());
            out.extend(packet);
        }
        Ok(out)
    }
}
/// The bits per second at the beginning of a call, and the rest.
pub fn bitrate(body: &[u8]) -> Answer<(u32, &[u8])> {
    let (n, rest) = body.split_first_chunk().ok_or_else(|| invalid("no bit rate"))?;
    let n = u32::from_le_bytes(*n);
    if BITRATES.contains(&n) { Ok((n, rest)) } else { Err(invalid("the bit rate is 96000 or 128000")) }
}
