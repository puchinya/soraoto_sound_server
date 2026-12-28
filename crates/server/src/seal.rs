//! The keys between a device and the server (spec §71.9). The broker in between cannot read or change what they say.
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    digest, hkdf,
};

pub type Key = [u8; 32];

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("random numbers of the system");
    b
}
/// Everybody may know it. Only who has the secret is the owner of the room.
pub fn room(secret: &Key) -> Key {
    let mut h = digest::Context::new(&digest::SHA256);
    h.update(b"soraoto link room");
    h.update(secret);
    h.finish().as_ref().try_into().unwrap()
}
/// Base64url without padding.
pub fn text(bytes: &[u8]) -> String {
    const ALL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = u32::from_be_bytes([0, c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)]);
        (0..=c.len()).for_each(|i| out.push(ALL[(n >> (18 - 6 * i)) as usize & 63] as char));
    }
    out
}

struct Bytes64;
impl hkdf::KeyType for Bytes64 {
    fn len(&self) -> usize {
        64
    }
}
/// What the device and the server use to send.
fn derive(key: &[u8], device_nonce: &[u8], own_nonce: &[u8], kind: &str, room: &Key, device: &[u8]) -> (Key, Key) {
    let salt = [device_nonce, own_nonce].concat();
    let mut both = [0; 64];
    let info = [b"soraoto link 1 ", kind.as_bytes(), room, device];
    hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(key).expand(&info, Bytes64).and_then(|o| o.fill(&mut both)).expect("64 bytes are few");
    (both[..32].try_into().unwrap(), both[32..].try_into().unwrap())
}

/// One direction. The number of a content is never used twice.
struct Way {
    key: LessSafeKey,
    next: u64,
}
impl Way {
    fn new(key: Key) -> Self {
        Self { key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).unwrap()), next: 0 }
    }
    fn nonce(&mut self) -> Nonce {
        let mut n = [0; 12];
        n[4..].copy_from_slice(&self.next.to_le_bytes());
        self.next += 1;
        Nonce::assume_unique_for_key(n)
    }
}
pub struct Seal {
    out: Way,
    into: Way,
}
impl Seal {
    /// The side of the server.
    pub fn new(key: &[u8], device_nonce: &[u8], own_nonce: &[u8], kind: &str, room: &Key, device: &[u8]) -> Self {
        let (theirs, ours) = derive(key, device_nonce, own_nonce, kind, room, device);
        Self { out: Way::new(ours), into: Way::new(theirs) }
    }
    /// The side of the device, for the tests.
    pub fn of_device(key: &[u8], device_nonce: &[u8], own_nonce: &[u8], kind: &str, room: &Key, device: &[u8]) -> Self {
        let (ours, theirs) = derive(key, device_nonce, own_nonce, kind, room, device);
        Self { out: Way::new(ours), into: Way::new(theirs) }
    }
    pub fn close(&mut self, content: &[u8]) -> Vec<u8> {
        let mut b = content.to_vec();
        let nonce = self.out.nonce();
        self.out.key.seal_in_place_append_tag(nonce, Aad::empty(), &mut b).expect("a content is small");
        b
    }
    pub fn open(&mut self, mut content: Vec<u8>) -> Option<Vec<u8>> {
        let nonce = self.into.nonce();
        let n = self.into.key.open_in_place(nonce, Aad::empty(), &mut content).ok()?.len();
        content.truncate(n);
        Some(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::hex;
    fn run<const N: usize>(from: u8) -> [u8; N] {
        std::array::from_fn(|i| from + i as u8)
    }
    #[test]
    fn the_example_of_the_specification() {
        let id = room(&run(0));
        assert_eq!(hex(&id), "c7c394c093f898fcfba975f604cf5b54f6bc997bd36add8303975415171c790c");
        let (key, device, theirs, ours): (Key, [u8; 16], [u8; 16], [u8; 16]) = (run(0x40), run(0x80), run(0xa0), run(0xb0));
        let (a, b) = derive(&key, &theirs, &ours, "device", &id, &device);
        assert_eq!(hex(&a), "5a080faa33f8a249601f7cace34821dfa254cb857a7ed55215875400b40ca96a");
        assert_eq!(hex(&b), "79865e32473f031d7576145de038b2fb4e9d1e6bfd237bf585507356a261c1b4");
        let name = protocol::map! { "name" => "iPhone" }.encode();
        let (mut phone, mut own) = (Seal::of_device(&key, &theirs, &ours, "device", &id, &device), Seal::new(&key, &theirs, &ours, "device", &id, &device));
        let first = phone.close(&name);
        assert_eq!(hex(&first), "88e8931c8b9ed72d0c71a176efcc076a92e89f2f11d759bbe754439011");
        let second = phone.close(&name);
        assert_eq!(hex(&second), "03c9d7e6bfda1b2371bc498443b6851a0822e70169d0fb6f80c3708ba1");
        assert_eq!(own.open(first.clone()), Some(name.clone()));
        // The same one again is not right.
        assert_eq!(own.open(first), None);
        assert_eq!(phone.open(own.close(b"x")), Some(b"x".to_vec()));
    }
    #[test]
    fn base64url() {
        assert_eq!([text(b""), text(b"f"), text(b"fo"), text(b"foo"), text(&[0xfb, 0xff])], ["", "Zg", "Zm8", "Zm9v", "-_8"]);
    }
}
