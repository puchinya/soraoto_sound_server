//! Contents that are packed on their way (spec §71.3): their size, and deflate without a head.
use crate::{Failure, Message, PACKED, status};
use flate2::{Compression, Decompress, FlushDecompress, Status, write::DeflateEncoder};
use std::io::Write;

/// A smaller content is not worth it.
const LEAST: usize = 1 << 10;

/// None when it would not become smaller.
pub fn pack(body: &[u8]) -> Option<Vec<u8>> {
    if body.len() < LEAST {
        return None;
    }
    let mut out = DeflateEncoder::new((body.len() as u32).to_le_bytes().to_vec(), Compression::default());
    out.write_all(body).ok()?;
    out.finish().ok().filter(|p| p.len() < body.len())
}
/// The content of a call, which may be up to `most` bytes. What is wrong with it only concerns the call.
pub fn unpack(m: &mut Message, most: usize) -> Result<(), Failure> {
    if m.flags & PACKED == 0 {
        return Ok(());
    }
    m.body = open(&m.body, most)?;
    m.flags &= !PACKED;
    Ok(())
}
/// The bytes of a packed content.
pub fn open(body: &[u8], most: usize) -> Result<Vec<u8>, Failure> {
    let wrong = || Failure::new(status::INVALID_ARGUMENT, "the content is not packed well");
    let (size, packed) = body.split_first_chunk().ok_or_else(wrong)?;
    let size = u32::from_le_bytes(*size) as usize;
    if size > most {
        return Err(Failure::new(status::INVALID_ARGUMENT, "the content is too large"));
    }
    // One byte more shows that there is more than it says.
    let (mut out, mut from) = (vec![0; size + 1], Decompress::new(false));
    let end = from.decompress(packed, &mut out, FlushDecompress::Finish).map_err(|_| wrong())?;
    if end != Status::StreamEnd || from.total_out() != size as u64 || from.total_in() != packed.len() as u64 {
        return Err(wrong());
    }
    out.truncate(size);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn get(body: Vec<u8>, most: usize) -> Result<Vec<u8>, Failure> {
        let mut m = Message { flags: PACKED, ..Message::call(1, 0, 1, body) };
        unpack(&mut m, most).map(|()| m.body)
    }
    #[test]
    fn a_content_comes_back_and_never_grows() {
        let body: Vec<u8> = (0..100_000u32).map(|i| (i / 9) as u8).collect();
        let packed = pack(&body).unwrap();
        assert!(packed.len() < body.len() / 2);
        assert!(get(packed, body.len()) == Ok(body.clone()));
        assert_eq!(pack(&body[..LEAST - 1]), None);
        let mut n = 1u32;
        let noise: Vec<u8> = (0..5000).map(|_| { n = n.wrapping_mul(1664525).wrapping_add(1013904223); (n >> 24) as u8 }).collect();
        assert_eq!(pack(&noise), None);
    }
    #[test]
    fn a_broken_content_is_refused() {
        let body = vec![7; 50_000];
        let packed = pack(&body).unwrap();
        let says = |n: u32| [&n.to_le_bytes()[..], &packed[4..]].concat();
        for wrong in [says(49_999), says(50_001), says(0), packed[..packed.len() - 1].to_vec(), [&packed[..], &[0]].concat(), vec![1, 2], says(10)[..4].to_vec()] {
            assert!(get(wrong, 1 << 20).is_err());
        }
        assert!(get(packed, 49_999).is_err());
    }
}
