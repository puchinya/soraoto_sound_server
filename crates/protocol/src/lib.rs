//! What the Web Player and the server say to each other (spec §71), and the server and the program of an instrument.
pub mod cbor;
pub mod flow;
pub mod pack;
pub mod sound;
pub mod window;
pub use cbor::Value;

/// The version of the messages.
pub const VERSION: u32 = 1;
/// Bytes of a message without its content.
pub const HEAD: usize = 16;
/// The most content in one message.
pub const PART: usize = 16 << 10;
/// Bytes that may be under way for one call in one direction.
pub const WINDOW: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Call = 1,
    Return = 2,
    Part = 3,
    Cancel = 4,
    Credit = 5,
    Event = 6,
}
/// The last message of a content.
pub const LAST: u8 = 1;
/// The content is packed. The first message says it.
pub const PACKED: u8 = 2;

/// Functions of the server itself, whose instance is 0.
pub mod server {
    pub const HELLO: u16 = 1;
    pub const LIST_PLUGINS: u16 = 2;
    pub const GET_ARCHIVE: u16 = 3;
    pub const RESTART: u16 = 4;
    pub const LIST_FILES: u16 = 5;
    pub const READ_FILE: u16 = 6;
    pub const WRITE_FILE: u16 = 7;
    pub const RENAME_FILE: u16 = 8;
    pub const REMOVE_FILE: u16 = 9;
    pub const DOWNLOAD: u16 = 10;
    pub const LIST_GRANTS: u16 = 11;
    pub const REVOKE_GRANT: u16 = 12;
    pub const CREATE: u16 = 13;
    pub const DESTROY: u16 = 14;
    pub const PING: u16 = 15;
    pub const RESCAN: u16 = 16;
    pub const CONFIRM: u16 = 17;
    pub const RENEW_ICE: u16 = 18;
    pub const RESTART_ICE: u16 = 19;
    pub const MEASURE: u16 = 20;
    pub const RELAY_STATUS: u16 = 21;
    pub const ROUTE: u16 = 22;
}
/// Functions of an instance: those of spec §23.1.2 and the request of a renderer (spec §31.16).
pub mod instance {
    pub const CONTROL: u16 = 32;
    pub const ACTIVATE: u16 = 33;
    pub const DEACTIVATE: u16 = 34;
    pub const START_PROCESSING: u16 = 35;
    pub const STOP_PROCESSING: u16 = 36;
    pub const PROCESS: u16 = 37;
    pub const RESET: u16 = 38;
    pub const LATENCY_SAMPLES: u16 = 39;
    pub const TAIL_SAMPLES: u16 = 40;
    pub const RENDER: u16 = 41;
    /// The two with sound that is not exact, which begin with the bits per second.
    pub const RENDER_SMALL: u16 = 42;
    pub const PROCESS_SMALL: u16 = 43;
}
pub mod event {
    /// How far a call is, with its number.
    pub const PROGRESS: u16 = 1;
    /// The files of a plugin changed.
    pub const FILES: u16 = 2;
    /// The program of a plugin began, ended or stopped.
    pub const PLUGINS: u16 = 3;
    /// The user has to allow this site, with the number that they see.
    pub const WAITING: u16 = 4;
    /// Sound of the window of an instance, whose content is not CBOR but that of `window`.
    pub const SOUND: u16 = 5;
}
/// Status codes of spec §23.3.
pub mod status {
    pub const OK: i32 = 0;
    pub const INVALID_ARGUMENT: i32 = -1;
    pub const BAD_STATE: i32 = -2;
    pub const UNSUPPORTED: i32 = -3;
    pub const ASSET_UNAVAILABLE: i32 = -8;
    pub const INTERNAL: i32 = -9;
    pub const CANCELLED: i32 = -10;
}

/// A message. All numbers are little-endian.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: Kind,
    pub flags: u8,
    pub function: u16,
    pub instance: u32,
    pub call: u32,
    pub status: i32,
    pub body: Vec<u8>,
}
impl Message {
    pub fn call(function: u16, instance: u32, call: u32, body: Vec<u8>) -> Self {
        Self { kind: Kind::Call, flags: LAST, function, instance, call, status: 0, body }
    }
    pub fn answer(instance: u32, call: u32, result: Result<Vec<u8>, Failure>) -> Self {
        let (status, body) = match result {
            Ok(body) => (status::OK, body),
            Err(f) => (f.status, f.reason.into_bytes()),
        };
        Self { kind: Kind::Return, flags: LAST, function: 0, instance, call, status, body }
    }
    pub fn event(function: u16, instance: u32, call: u32, body: &Value) -> Self {
        Self { kind: Kind::Event, flags: LAST, function, instance, call, status: 0, body: body.encode() }
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEAD + self.body.len());
        out.extend([self.kind as u8, self.flags]);
        out.extend(self.function.to_le_bytes());
        out.extend(self.instance.to_le_bytes());
        out.extend(self.call.to_le_bytes());
        out.extend(self.status.to_le_bytes());
        out.extend(&self.body);
        out
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let (h, body) = b.split_at_checked(HEAD)?;
        let word = |at: usize| u32::from_le_bytes(h[at..at + 4].try_into().unwrap());
        let kind = [Kind::Call, Kind::Return, Kind::Part, Kind::Cancel, Kind::Credit, Kind::Event].into_iter().find(|k| *k as u8 == h[0])?;
        Some(Self { kind, flags: h[1], function: u16::from_le_bytes([h[2], h[3]]), instance: word(4), call: word(8), status: word(12) as i32, body: body.to_vec() })
    }
}

/// Why a call did not work. The reason goes to the user.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub status: i32,
    pub reason: String,
}
impl Failure {
    pub fn new(status: i32, reason: impl Into<String>) -> Self {
        Self { status, reason: reason.into() }
    }
}
impl<E: std::error::Error> From<E> for Failure {
    fn from(e: E) -> Self {
        Self::new(status::INTERNAL, e.to_string())
    }
}

/// Messages on the pipes between the server and the program of an instrument have their length before them, and come whole.
pub mod pipe {
    use super::Message;
    use std::io::{self, Read, Write};
    /// No content is larger.
    pub const MOST: usize = 512 << 20;
    pub fn write(to: &mut impl Write, m: &Message) -> io::Result<()> {
        let bytes = m.encode();
        to.write_all(&(bytes.len() as u32).to_le_bytes())?;
        to.write_all(&bytes)?;
        to.flush()
    }
    /// None at the end.
    pub fn read(from: &mut impl Read) -> io::Result<Option<Message>> {
        let mut n = [0; 4];
        match from.read_exact(&mut n) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            r => r?,
        }
        let n = u32::from_le_bytes(n) as usize;
        if n > MOST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; n];
        from.read_exact(&mut bytes)?;
        Message::decode(&bytes).map(Some).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_message_comes_back() {
        let m = Message::answer(7, 9, Err(Failure::new(status::CANCELLED, "no")));
        assert_eq!(Message::decode(&m.encode()), Some(m.clone()));
        let mut pipe = Vec::new();
        pipe::write(&mut pipe, &m).unwrap();
        let mut from = &pipe[..];
        assert_eq!(pipe::read(&mut from).unwrap(), Some(m));
        assert_eq!(pipe::read(&mut from).unwrap(), None);
        assert_eq!(Message::decode(&[9; 16]), None);
        assert_eq!(Message::decode(&[1; 15]), None);
    }
}
