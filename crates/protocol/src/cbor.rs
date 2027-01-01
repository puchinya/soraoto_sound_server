//! The CBOR of Soraoto DSL (spec §61.1): sorted keys, the shortest heads, and Float64 only.

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Bytes(Vec<u8>),
    Text(String),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
}
#[derive(Debug, PartialEq)]
pub struct Broken;
/// Lists and maps in each other.
const DEEPEST: usize = 64;

impl Value {
    pub fn get(&self, key: &str) -> &Value {
        const NULL: Value = Value::Null;
        match self {
            Value::Map(m) => m.iter().find(|(k, _)| k == key).map_or(&NULL, |(_, v)| v),
            _ => &NULL,
        }
    }
    pub fn text(&self) -> Option<&str> {
        if let Value::Text(t) = self { Some(t) } else { None }
    }
    pub fn bytes(&self) -> Option<&[u8]> {
        if let Value::Bytes(b) = self { Some(b) } else { None }
    }
    pub fn list(&self) -> &[Value] {
        if let Value::List(l) = self { l } else { &[] }
    }
    pub fn bool(&self) -> bool {
        *self == Value::Bool(true)
    }
    pub fn int(&self) -> Option<i128> {
        if let Value::Int(i) = self { Some(*i) } else { None }
    }
    /// A whole number counts as well.
    pub fn number(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }
    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Value::Null => out.push(0xf6),
            Value::Bool(b) => out.push(0xf4 + *b as u8),
            Value::Int(i) if *i >= 0 => head(out, 0, *i as u64),
            Value::Int(i) => head(out, 1, (-1 - *i) as u64),
            Value::Float(f) => {
                out.push(0xfb);
                // There is one zero, and nothing that is no number.
                out.extend((if f.is_finite() { *f + 0.0 } else { 0.0 }).to_be_bytes());
            }
            Value::Bytes(b) => {
                head(out, 2, b.len() as u64);
                out.extend(b);
            }
            Value::Text(t) => text(out, t),
            Value::List(l) => {
                head(out, 4, l.len() as u64);
                l.iter().for_each(|v| v.write(out));
            }
            Value::Map(m) => {
                let mut sorted: Vec<_> = m.iter().collect();
                sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                head(out, 5, m.len() as u64);
                for (k, v) in sorted {
                    text(out, k);
                    v.write(out);
                }
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Value, Broken> {
        let mut at = bytes;
        let v = read(&mut at, 0)?;
        if at.is_empty() { Ok(v) } else { Err(Broken) }
    }
}
fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    match n {
        0..24 => out.push(m | n as u8),
        24..0x100 => out.extend([m | 24, n as u8]),
        0x100..0x1_0000 => {
            out.push(m | 25);
            out.extend((n as u16).to_be_bytes());
        }
        0x1_0000..0x1_0000_0000 => {
            out.push(m | 26);
            out.extend((n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend(n.to_be_bytes());
        }
    }
}
fn text(out: &mut Vec<u8>, t: &str) {
    head(out, 3, t.len() as u64);
    out.extend(t.as_bytes());
}
fn take<'a>(at: &mut &'a [u8], n: usize) -> Result<&'a [u8], Broken> {
    let (part, rest) = at.split_at_checked(n).ok_or(Broken)?;
    *at = rest;
    Ok(part)
}
fn read(at: &mut &[u8], depth: usize) -> Result<Value, Broken> {
    if depth > DEEPEST {
        return Err(Broken);
    }
    let b = take(at, 1)?[0];
    let (major, info) = (b >> 5, b & 31);
    if major == 7 {
        return Ok(match info {
            20 | 21 => Value::Bool(info == 21),
            22 => Value::Null,
            27 => Value::Float(f64::from_be_bytes(take(at, 8)?.try_into().unwrap())),
            _ => return Err(Broken),
        });
    }
    let n = match info {
        0..24 => info as u64,
        24..28 => take(at, 1 << (info - 24))?.iter().fold(0, |n, b| n << 8 | *b as u64),
        _ => return Err(Broken),
    };
    // Nothing is set aside for a count that the bytes cannot hold.
    let string = |at: &mut &[u8]| Ok(take(at, usize::try_from(n).map_err(|_| Broken)?)?.to_vec());
    Ok(match major {
        0 => Value::Int(n as i128),
        1 => Value::Int(-1 - n as i128),
        2 => Value::Bytes(string(at)?),
        3 => Value::Text(String::from_utf8(string(at)?).map_err(|_| Broken)?),
        4 => Value::List((0..n).map(|_| read(at, depth + 1)).collect::<Result<_, _>>()?),
        5 => {
            let mut m: Vec<(String, Value)> = Vec::new();
            for _ in 0..n {
                let Value::Text(k) = read(at, depth + 1)? else { return Err(Broken) };
                m.push((k, read(at, depth + 1)?));
            }
            Value::Map(m)
        }
        _ => return Err(Broken),
    })
}

macro_rules! from {
    ($($t:ty => |$v:ident| $e:expr),* $(,)?) => { $(impl From<$t> for Value { fn from($v: $t) -> Self { $e } })* };
}
from! {
    bool => |v| Value::Bool(v), u32 => |v| Value::Int(v as i128), u64 => |v| Value::Int(v as i128), usize => |v| Value::Int(v as i128), i32 => |v| Value::Int(v as i128),
    f64 => |v| Value::Float(v), &str => |v| Value::Text(v.into()), String => |v| Value::Text(v), Vec<Value> => |v| Value::List(v), Vec<u8> => |v| Value::Bytes(v),
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Value::Null, Into::into)
    }
}
/// `map! { "name" => value }`
#[macro_export]
macro_rules! map {
    ($($k:expr => $v:expr),* $(,)?) => { $crate::cbor::Value::Map(vec![$(($k.to_string(), $crate::cbor::Value::from($v))),*]) };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn what_was_written_comes_back() {
        let v = map! { "b" => vec![Value::Int(-1), 70_000u32.into(), 1.0.into(), Value::Null], "a" => "歌", "c" => vec![1u8, 2] };
        let bytes = v.encode();
        assert_eq!(bytes[..3], [0xa3, 0x61, b'a']);
        assert_eq!(Value::decode(&bytes).unwrap().encode(), bytes);
    }
    #[test]
    fn broken_bytes_are_an_error() {
        for bytes in [&[][..], &[0x82, 1], &[0x9b, 255, 255, 255, 255, 255, 255, 255, 255], &[0x7b, 255, 255, 255, 255, 255, 255, 255, 255], &[1, 1], &[0xa1, 1, 1], &[0xf9, 0, 0], &[0x81; 200]] {
            assert_eq!(Value::decode(bytes), Err(Broken));
        }
    }
}
