//! Binary property lists: a trailer points to a table with the offset of each
//! object; arrays and dictionaries refer to objects by number. (UxPlay never
//! answers us with the XML form.)

use std::collections::BTreeMap;

const MAGIC: &[u8] = b"bplist00";
const TRAILER: usize = 32;

/// Limits for what others send us: nesting, and objects plus their bytes.
const MAX_DEPTH: usize = 16;
const MAX_SIZE: usize = 1 << 20;

pub type Dictionary = BTreeMap<String, Value>;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Integer(u64),
    Data(Vec<u8>),
    String(String),
    Array(Vec<Value>),
    Dictionary(Dictionary),
    /// Read, but not needed here: null, negative and real numbers, dates.
    Other,
}

impl Value {
    pub fn as_unsigned_integer(&self) -> Option<u64> {
        match self {
            Self::Integer(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Self::Data(d) => Some(d),
            _ => None,
        }
    }

    pub fn as_string(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_dictionary(&self) -> Option<&Dictionary> {
        match self {
            Self::Dictionary(d) => Some(d),
            _ => None,
        }
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl From<u64> for Value {
    fn from(i: u64) -> Self {
        Self::Integer(i)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::String(s.to_owned())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}

pub fn write(d: Dictionary) -> Vec<u8> {
    let mut w = Writer {
        out: MAGIC.to_vec(),
        offsets: Vec::new(),
    };
    let root = w.add(&Value::Dictionary(d));
    let table = w.out.len() as u64;
    for offset in &w.offsets {
        w.out.extend(offset.to_be_bytes());
    }
    // Offsets and references have 4 bytes
    w.out.extend([0, 0, 0, 0, 0, 0, 4, 4]);
    w.out.extend((w.offsets.len() as u64).to_be_bytes());
    w.out.extend(u64::from(root).to_be_bytes());
    w.out.extend(table.to_be_bytes());
    w.out
}

struct Writer {
    out: Vec<u8>,
    offsets: Vec<u32>,
}

impl Writer {
    /// Write an object, after those it contains; returns its number.
    fn add(&mut self, value: &Value) -> u32 {
        match value {
            Value::Bool(b) => {
                self.begin();
                self.out.push(if *b { 0x09 } else { 0x08 });
            }
            Value::Integer(i) => {
                self.begin();
                self.integer(*i);
            }
            Value::Data(d) => {
                self.begin();
                self.head(0x40, d.len());
                self.out.extend(d);
            }
            Value::String(s) => self.string(s),
            Value::Array(a) => {
                let items: Vec<u32> = a.iter().map(|v| self.add(v)).collect();
                self.begin();
                self.head(0xa0, a.len());
                self.references(&items);
            }
            Value::Dictionary(d) => {
                let mut items = Vec::with_capacity(2 * d.len());
                for key in d.keys() {
                    self.string(key);
                    items.push(self.last());
                }
                items.extend(d.values().map(|v| self.add(v)).collect::<Vec<_>>());
                self.begin();
                self.head(0xd0, d.len());
                self.references(&items);
            }
            Value::Other => {
                self.begin();
                self.out.push(0x00);
            }
        }
        self.last()
    }

    /// The next object starts here.
    fn begin(&mut self) {
        self.offsets.push(self.out.len() as u32);
    }

    /// Number of the object written last.
    fn last(&self) -> u32 {
        self.offsets.len() as u32 - 1
    }

    /// Type and length of an object; from 15 on, the length is an integer.
    fn head(&mut self, kind: u8, len: usize) {
        if len < 15 {
            self.out.push(kind | len as u8);
        } else {
            self.out.push(kind | 15);
            self.integer(len as u64);
        }
    }

    fn integer(&mut self, i: u64) {
        // 8 bytes are signed, fewer are not
        if let Ok(i) = u8::try_from(i) {
            self.out.extend([0x10, i]);
        } else if let Ok(i) = u32::try_from(i) {
            self.out.push(0x12);
            self.out.extend(i.to_be_bytes());
        } else if i <= i64::MAX as u64 {
            self.out.push(0x13);
            self.out.extend(i.to_be_bytes());
        } else {
            self.out.push(0x14);
            self.out.extend(u128::from(i).to_be_bytes());
        }
    }

    fn string(&mut self, s: &str) {
        self.begin();
        if s.is_ascii() {
            self.head(0x50, s.len());
            self.out.extend(s.as_bytes());
        } else {
            self.head(0x60, s.encode_utf16().count());
            self.out.extend(s.encode_utf16().flat_map(u16::to_be_bytes));
        }
    }

    fn references(&mut self, items: &[u32]) {
        self.out.extend(items.iter().flat_map(|i| i.to_be_bytes()));
    }
}

/// `None` if this is no binary property list with a dictionary.
pub fn read(bytes: &[u8]) -> Option<Dictionary> {
    if !bytes.starts_with(MAGIC) {
        return None;
    }
    let trailer = bytes.len().checked_sub(TRAILER)?;
    let mut r = Reader {
        bytes,
        offset_size: usize::from(bytes[trailer + 6]),
        reference_size: usize::from(bytes[trailer + 7]),
        count: number(bytes, trailer + 8, 8)?,
        table: number(bytes, trailer + 24, 8)?.try_into().ok()?,
        left: MAX_SIZE,
    };
    match r.object(number(bytes, trailer + 16, 8)?, 0)? {
        Value::Dictionary(d) => Some(d),
        _ => None,
    }
}

/// Unsigned number of `size` (1–8) bytes at `at`.
fn number(bytes: &[u8], at: usize, size: usize) -> Option<u64> {
    if !(1..=8).contains(&size) {
        return None;
    }
    let bytes = bytes.get(at..at.checked_add(size)?)?;
    Some(bytes.iter().fold(0, |n, &b| n << 8 | u64::from(b)))
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset_size: usize,
    reference_size: usize,
    /// Number of objects, and where their offsets are.
    count: u64,
    table: usize,
    /// Objects and bytes we still accept: a small list can refer to the same
    /// objects over and over.
    left: usize,
}

impl<'a> Reader<'a> {
    fn object(&mut self, index: u64, depth: usize) -> Option<Value> {
        if index >= self.count || depth > MAX_DEPTH {
            return None;
        }
        let entry = usize::try_from(index).ok()?.checked_mul(self.offset_size)?;
        let entry = self.table.checked_add(entry)?;
        let at = usize::try_from(number(self.bytes, entry, self.offset_size)?).ok()?;
        let head = *self.bytes.get(at)?;
        let at = at + 1;
        self.left = self.left.checked_sub(1)?;
        Some(match (head >> 4, head & 15) {
            (0x0, 8) => Value::Bool(false),
            (0x0, 9) => Value::Bool(true),
            (0x1, size) => integer(self.bytes, at, size)?.map_or(Value::Other, Value::Integer),
            (0x4, len) => {
                let (at, len) = self.length(at, len)?;
                Value::Data(self.take(at, len)?.to_vec())
            }
            (0x5, len) => {
                let (at, len) = self.length(at, len)?;
                Value::String(String::from_utf8_lossy(self.take(at, len)?).into_owned())
            }
            (0x6, len) => {
                let (at, len) = self.length(at, len)?;
                let units = self.take(at, len.checked_mul(2)?)?.chunks_exact(2);
                let units: Vec<u16> = units.map(|u| u16::from_be_bytes([u[0], u[1]])).collect();
                Value::String(String::from_utf16_lossy(&units))
            }
            (0xa, len) => {
                let (at, len) = self.length(at, len)?;
                let items = (0..len).map(|i| self.item(at, i, depth));
                Value::Array(items.collect::<Option<_>>()?)
            }
            (0xd, len) => {
                let (at, len) = self.length(at, len)?;
                let entry = |i| match self.item(at, i, depth)? {
                    Value::String(key) => Some((key, self.item(at, len.checked_add(i)?, depth)?)),
                    _ => None,
                };
                Value::Dictionary((0..len).map(entry).collect::<Option<_>>()?)
            }
            _ => Value::Other,
        })
    }

    /// Item `i` of the array or dictionary whose references start at `at`.
    fn item(&mut self, at: usize, i: usize, depth: usize) -> Option<Value> {
        let at = i.checked_mul(self.reference_size)?.checked_add(at)?;
        self.object(number(self.bytes, at, self.reference_size)?, depth + 1)
    }

    /// Where the contents of an object start, and their length.
    fn length(&self, at: usize, len: u8) -> Option<(usize, usize)> {
        if len < 15 {
            return Some((at, len.into()));
        }
        let head = *self.bytes.get(at)?;
        if head >> 4 != 1 {
            return None;
        }
        let len = integer(self.bytes, at + 1, head & 15)??;
        Some((at + 1 + (1 << (head & 15)), len.try_into().ok()?))
    }

    fn take(&mut self, at: usize, len: usize) -> Option<&'a [u8]> {
        self.left = self.left.checked_sub(len)?;
        self.bytes.get(at..at.checked_add(len)?)
    }
}

/// Integer of 2^`size` bytes; `Some(None)` if it is negative or too large.
fn integer(bytes: &[u8], at: usize, size: u8) -> Option<Option<u64>> {
    Some(match size {
        0..=2 => Some(number(bytes, at, 1 << size)?),
        3 => Some(number(bytes, at, 8)?).filter(|&i| i <= i64::MAX as u64),
        4 => {
            let high = number(bytes, at, 8)?;
            let low = number(bytes, at.checked_add(8)?, 8)?;
            (high == 0).then_some(low)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Written by Python's plistlib.
    const SAMPLE: &str = "\
         62706c6973743030d80102030405060708090a0b0c121314155162516451655169516e517251\
         735175094f1014000102030405060708090a0b0c0d0e0f10111213d0a50d0e0f101110011101\
         2c1200011170130000010000000000140000000000000000800000000000000013ffffffffff\
         ffffff233ff800000000000052545665004b00fc00630068006508191b1d1f21232527292a41\
         42484a4d525b6c757e8100000000000001010000000000000016000000000000000000000000\
         0000008c";

    fn sample() -> Vec<u8> {
        let digits = SAMPLE.as_bytes().chunks(2);
        let byte = |d| u8::from_str_radix(std::str::from_utf8(d).unwrap(), 16).unwrap();
        digits.map(byte).collect()
    }

    fn contents() -> Dictionary {
        let integers = [1, 300, 70_000, 1 << 40, 1 << 63].map(Value::Integer);
        let entries = [
            ("b", true.into()),
            ("i", Value::Array(integers.into())),
            ("n", Value::Other),
            ("d", Value::Data((0..20).collect())),
            ("s", "TV".into()),
            ("u", "Küche".into()),
            ("r", Value::Other),
            ("e", Value::Dictionary(Dictionary::new())),
        ];
        entries.map(|(k, v)| (k.to_owned(), v)).into()
    }

    #[test]
    fn reads_what_others_write() {
        assert_eq!(read(&sample()), Some(contents()));
    }

    #[test]
    fn reads_what_it_writes() {
        let mut d = contents();
        d.insert("long".into(), "x".repeat(300).into());
        d.insert(
            "list".into(),
            Value::Array(vec![Value::Dictionary(d.clone()); 20]),
        );
        assert_eq!(read(&write(d.clone())), Some(d));
    }

    #[test]
    fn broken_input_is_no_panic() {
        let good = sample();
        for len in 0..good.len() {
            assert_eq!(read(&good[..len]), None);
        }
        for i in 0..good.len() {
            for b in 0..=255 {
                let mut bad = good.clone();
                bad[i] = b;
                let _ = read(&bad);
            }
        }
        assert_eq!(read(b"<?xml version=\"1.0\"?>"), None);
    }

    /// `objects`, the first of them the root; one byte per offset and reference.
    fn list(objects: &[&[u8]]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        let mut offsets = Vec::new();
        for object in objects {
            offsets.push(out.len() as u8);
            out.extend(*object);
        }
        let table = out.len() as u64;
        out.extend(offsets);
        out.extend([0, 0, 0, 0, 0, 0, 1, 1]);
        out.extend(
            [objects.len() as u64, 0, table]
                .map(u64::to_be_bytes)
                .concat(),
        );
        out
    }

    #[test]
    fn references_do_not_explode() {
        // dictionary {"a": object 2}; the rest are arrays
        let (root, key): (&[u8], &[u8]) = (&[0xd1, 1, 2], b"\x51a");
        assert!(read(&list(&[root, key, &[0xa0]])).is_some());
        // contains itself
        assert_eq!(read(&list(&[root, key, &[0xa1, 2]])), None);
        // 14^10 objects
        let next: Vec<[u8; 15]> = (3..13)
            .map(|n| std::array::from_fn(|i| if i == 0 { 0xae } else { n }))
            .collect();
        let mut objects = vec![root, key];
        objects.extend(next.iter().map(|o| &o[..]));
        objects.push(&[0x09]);
        assert_eq!(read(&list(&objects)), None);
    }
}
