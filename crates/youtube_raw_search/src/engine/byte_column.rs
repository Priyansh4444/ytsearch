//! Numbers that are nearly always small: a byte each, then the index and value
//! (32 bits each) of those whose byte is 255.

use crate::{
    Error, Result,
    format::{read_u32, widen},
};

/// Stands for a number listed after the bytes.
const LISTED: u8 = 0xff;
const LISTED_BYTES: usize = 8;

/// Whether `column` can hold `len` numbers.
pub(super) fn holds(column: &[u8], len: u32) -> bool {
    column
        .len()
        .checked_sub(widen(len))
        .is_some_and(|listed| listed.is_multiple_of(LISTED_BYTES))
}

/// The number at `index` of a column of `len`.
#[inline]
pub(super) fn get(column: &[u8], len: u32, index: u32) -> Result<u32> {
    match column.get(widen(index)) {
        Some(&LISTED) if index < len => listed(column, len, index),
        Some(byte) if index < len => Ok(u32::from(*byte)),
        _ => Err(missing()),
    }
}

#[cold]
#[inline(never)]
fn listed(column: &[u8], len: u32, index: u32) -> Result<u32> {
    let listed = column.get(widen(len)..).unwrap_or_default();
    let (entries, _) = listed.as_chunks::<LISTED_BYTES>();
    let number = |entry: &[u8; LISTED_BYTES], at: usize| read_u32(entry, at).unwrap_or_default();
    entries
        .binary_search_by_key(&index, |entry| number(entry, 0))
        .ok()
        .and_then(|at| entries.get(at))
        .map(|entry| number(entry, 4))
        .ok_or_else(missing)
}

#[cold]
#[inline(never)]
fn missing() -> Error {
    Error::Corrupt("byte column is missing a number".to_string())
}

#[cfg(test)]
pub(super) fn encode(numbers: impl IntoIterator<Item = u32>) -> Vec<u8> {
    let mut column = ByteColumnWriter::default();
    numbers.into_iter().for_each(|number| column.push(number));
    column.finish()
}

#[derive(Default)]
pub(super) struct ByteColumnWriter {
    bytes: Vec<u8>,
    listed: Vec<u8>,
    len: u32,
}

impl ByteColumnWriter {
    pub(super) fn push(&mut self, number: u32) {
        let byte = u8::try_from(number).unwrap_or(LISTED);
        if byte == LISTED {
            self.listed.extend_from_slice(&self.len.to_le_bytes());
            self.listed.extend_from_slice(&number.to_le_bytes());
        }
        self.bytes.push(byte);
        self.len = self.len.saturating_add(1);
    }

    pub(super) fn finish(mut self) -> Vec<u8> {
        self.bytes.append(&mut self.listed);
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_of_every_size_come_back() {
        let numbers = [0, 254, 255, 7, 256, u32::MAX, 1];
        let column = encode(numbers);
        // Three of them are listed.
        assert_eq!(column.len(), 7 + 3 * 8);
        assert_eq!(column[..7], [0, 254, 255, 7, 255, 255, 1]);
        let read = (0..7).map(|index| get(&column, 7, index));
        assert_eq!(read.collect::<Result<Vec<_>>>().expect("read"), numbers);
        assert!(get(&column, 7, 7).is_err(), "read a byte of the list");
        for length in 0..=column.len() {
            let whole = length >= 7 && (length - 7) % 8 == 0;
            assert_eq!(holds(&column[..length], 7), whole);
        }
        assert!(get(&column[..7], 7, 2).is_err(), "a listed number is gone");
    }
}
