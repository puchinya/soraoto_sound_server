//! Reads one file of the archive of a plugin (spec §70.1).
use std::io::Read;

pub fn read(zip: &[u8], path: &str) -> Option<Vec<u8>> {
    let number = |at: usize, n: usize| zip.get(at..at + n).map(|b| b.iter().rev().fold(0usize, |v, b| v << 8 | *b as usize));
    let end = zip.windows(4).rposition(|w| w == b"PK\x05\x06")?;
    let (count, mut at) = (number(end + 10, 2)?, number(end + 16, 4)?);
    for _ in 0..count {
        let [name, extra, comment] = [number(at + 28, 2)?, number(at + 30, 2)?, number(at + 32, 2)?];
        if zip.get(at + 46..at + 46 + name)? == path.as_bytes() {
            let (method, packed, size, place) = (number(at + 10, 2)?, number(at + 20, 4)?, number(at + 24, 4)?, number(at + 42, 4)?);
            let from = place + 30 + number(place + 26, 2)? + number(place + 28, 2)?;
            let body = zip.get(from..from + packed)?;
            let mut out = Vec::new();
            match method {
                0 => out.extend(body),
                _ => drop(flate2::read::DeflateDecoder::new(body).take(size as u64).read_to_end(&mut out).ok()?),
            }
            return Some(out);
        }
        at += 46 + name + extra + comment;
    }
    None
}
