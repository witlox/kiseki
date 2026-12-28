//! As much of DER as Kerberos uses (RFC 4120 §5, X.690). It takes one way of writing each thing,
//! and nothing that it does not know.

use super::etype::Wrong;

pub(crate) const INTEGER: u8 = 0x02;
pub(crate) const BIT_STRING: u8 = 0x03;
pub(crate) const OCTETS: u8 = 0x04;
pub(crate) const OID: u8 = 0x06;
pub(crate) const TIME: u8 = 0x18;
/// `KerberosString` is a `GeneralString`.
pub(crate) const TEXT: u8 = 0x1B;
pub(crate) const SEQUENCE: u8 = 0x30;

/// The tag of `[number]`, as Kerberos writes each field of a sequence.
pub(crate) const fn field(number: u8) -> u8 {
    0xA0 | number
}

/// The tag of `[APPLICATION number]`.
pub(crate) const fn application(number: u8) -> u8 {
    0x60 | number
}

/// What is left to read.
#[derive(Clone, Copy)]
pub(crate) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub(crate) fn new(text: &'a [u8]) -> Self {
        Self(text)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Everything was read.
    pub(crate) fn end(&self) -> Result<(), Wrong> {
        self.is_empty().then_some(()).ok_or(Wrong)
    }

    pub(crate) fn rest(self) -> &'a [u8] {
        self.0
    }

    pub(crate) fn take(&mut self, length: usize) -> Result<&'a [u8], Wrong> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(Wrong)?;
        self.0 = rest;
        Ok(taken)
    }

    pub(crate) fn bytes<const N: usize>(&mut self) -> Result<[u8; N], Wrong> {
        self.take(N)?.try_into().map_err(|_| Wrong)
    }

    fn length(&mut self) -> Result<usize, Wrong> {
        let [first] = self.bytes()?;
        if first < 0x80 {
            return Ok(first.into());
        }
        // Up to 16 MiB, in as few bytes as it can be.
        let count = usize::from(first & 0x7F);
        if !(1..=3).contains(&count) {
            return Err(Wrong);
        }
        let bytes = self.take(count)?;
        let length = bytes.iter().fold(0, |n, b| n << 8 | usize::from(*b));
        if bytes[0] == 0 || length < 0x80 {
            return Err(Wrong);
        }
        Ok(length)
    }

    /// What is in the next thing, which has this tag.
    pub(crate) fn get(&mut self, tag: u8) -> Result<Reader<'a>, Wrong> {
        self.maybe(tag)?.ok_or(Wrong)
    }

    /// The same, or `None` if something else is next, or nothing.
    pub(crate) fn maybe(&mut self, tag: u8) -> Result<Option<Reader<'a>>, Wrong> {
        if self.0.first() != Some(&tag) {
            return Ok(None);
        }
        self.0 = &self.0[1..];
        let length = self.length()?;
        self.take(length).map(|inner| Some(Reader(inner)))
    }

    /// The only thing here, which has this tag.
    pub(crate) fn only(mut self, tag: u8) -> Result<Reader<'a>, Wrong> {
        let inner = self.get(tag)?;
        self.end()?;
        Ok(inner)
    }

    /// What is in `[number]`, which has one thing with this tag.
    pub(crate) fn in_field(&mut self, number: u8, tag: u8) -> Result<Reader<'a>, Wrong> {
        self.get(field(number))?.only(tag)
    }

    pub(crate) fn maybe_field(&mut self, number: u8, tag: u8) -> Result<Option<Reader<'a>>, Wrong> {
        let field = self.maybe(field(number))?;
        field.map(|inner| inner.only(tag)).transpose()
    }

    /// A whole number of up to 8 bytes, in as few as it can be.
    fn number(self) -> Result<i64, Wrong> {
        let bytes = self.0;
        let (first, rest) = bytes.split_first().ok_or(Wrong)?;
        let negative = *first >= 0x80;
        let longer = rest
            .first()
            .is_some_and(|next| (*first == 0 && *next < 0x80) || (*first == 0xFF && *next >= 0x80));
        if longer || bytes.len() > 8 {
            return Err(Wrong);
        }
        let sign = if negative { -1 } else { 0 };
        Ok(bytes.iter().fold(sign, |n, b| n << 8 | i64::from(*b)))
    }

    pub(crate) fn number_in(&mut self, field: u8) -> Result<i64, Wrong> {
        self.in_field(field, INTEGER)?.number()
    }

    pub(crate) fn maybe_number_in(&mut self, field: u8) -> Result<Option<i64>, Wrong> {
        let inner = self.maybe_field(field, INTEGER)?;
        inner.map(Self::number).transpose()
    }

    /// The first 32 flags; RFC 4120 §5.2.8 asks for at least so many.
    pub(crate) fn flags_in(&mut self, field: u8) -> Result<u32, Wrong> {
        let mut bits = self.in_field(field, BIT_STRING)?;
        let [unused] = bits.bytes()?;
        let flags = u32::from_be_bytes(bits.bytes()?);
        (unused < 8).then_some(flags).ok_or(Wrong)
    }

    /// Seconds since 1970 of `YYYYMMDDHHMMSSZ` (RFC 4120 §5.2.3).
    pub(crate) fn time(self) -> Result<u64, Wrong> {
        let (digits, zone) = self.0.split_at_checked(14).ok_or(Wrong)?;
        if zone != b"Z" || !digits.iter().all(u8::is_ascii_digit) {
            return Err(Wrong);
        }
        let of = |range: std::ops::Range<usize>| {
            let digits = &digits[range];
            digits.iter().fold(0, |n, d| n * 10 + u64::from(d - b'0'))
        };
        let (year, month, day) = (of(0..4), of(4..6), of(6..8));
        let (hour, minute, second) = (of(8..10), of(10..12), of(12..14));
        let leap = |year: u64| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            2 if leap(year) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => return Err(Wrong),
        };
        if year < 1970 || !(1..=days).contains(&day) || hour > 23 || minute > 59 || second > 60 {
            return Err(Wrong);
        }
        // Days since 1970, of a calendar whose year begins in March.
        let (y, m) = if month > 2 {
            (year, month - 3)
        } else {
            (year - 1, month + 9)
        };
        let before = y * 365 + y / 4 - y / 100 + y / 400;
        let day = before + (153 * m + 2) / 5 + day - 1 - 719_468;
        Ok(((day * 24 + hour) * 60 + minute) * 60 + second)
    }

    pub(crate) fn time_in(&mut self, field: u8) -> Result<u64, Wrong> {
        self.in_field(field, TIME)?.time()
    }

    pub(crate) fn maybe_time_in(&mut self, field: u8) -> Result<Option<u64>, Wrong> {
        let inner = self.maybe_field(field, TIME)?;
        inner.map(Self::time).transpose()
    }
}

/// `parts`, one after the other, as one thing with this tag.
pub(crate) fn put(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    let mut out = vec![tag];
    let bytes = length.to_be_bytes();
    if length < 0x80 {
        out.push(bytes[bytes.len() - 1]);
    } else {
        let from = bytes.iter().position(|b| *b != 0).unwrap_or(0);
        let bytes = &bytes[from..];
        out.push(0x80 | bytes.len().to_be_bytes()[size_of::<usize>() - 1]);
        out.extend_from_slice(bytes);
    }
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

/// A number that is not negative.
pub(crate) fn put_number(number: u32) -> Vec<u8> {
    let bytes = u64::from(number).to_be_bytes();
    // A first bit that is set would be a sign.
    let from = (0..7).find(|at| bytes[*at] != 0 || bytes[at + 1] >= 0x80);
    put(INTEGER, &[&bytes[from.unwrap_or(7)..]])
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn what_is_left_over_is_wrong() {
        assert_eq!(Reader::new(&[]).end(), Ok(()));
        assert_eq!(Reader::new(&[0]).end(), Err(Wrong));
        assert!(Reader::new(&[TIME, 0]).only(TIME).is_ok());
        assert!(Reader::new(&[TIME, 0, 0]).only(TIME).is_err());
    }

    #[test]
    fn each_thing_is_written_in_one_way() {
        let get = |text: &[u8]| Reader::new(text).get(OCTETS).map(Reader::rest).is_ok();
        assert!(get(&[OCTETS, 1, 7]));
        assert!(!get(&[OCTETS, 2, 7]), "cut");
        assert!(!get(&[OCTETS, 0x81, 1, 7]), "a long length for a short one");
        assert!(!get(&[OCTETS, 0x80, 7, 0, 0]), "a length that is not said");
        assert!(!get(&[OCTETS, 0x84, 0, 0, 0, 1, 7]));
        let mut long = vec![OCTETS, 0x82, 0, 0x80];
        long.extend([7; 128]);
        assert!(!get(&long), "a zero before the length");
        assert!(!get(&[]));
        assert!(!get(&[INTEGER, 1, 7]));

        let number = |bytes: &[u8]| Reader::new(bytes).number();
        assert_eq!(number(&[0]), Ok(0));
        assert_eq!(number(&[0xFF]), Ok(-1));
        assert_eq!(number(&[0xFF, 0x7F]), Ok(-129));
        assert_eq!(number(&[0, 0x80]), Ok(128));
        for bad in [&[][..], &[0, 1], &[0xFF, 0x80], &[1; 9]] {
            assert_eq!(number(bad), Err(Wrong), "{bad:?}");
        }
    }

    #[test]
    fn a_time_is_that_of_a_clock() {
        let time = |text: &str| Reader::new(text.as_bytes()).time();
        for (text, is) in [
            ("19700101000000Z", 0),
            ("20000229120000Z", 951_825_600),
            ("20261228045900Z", 1_798_433_940),
            ("20380119031408Z", 2_147_483_648),
            ("21000301000000Z", 4_107_542_400),
        ] {
            assert_eq!(time(text), Ok(is), "{text}");
        }
        for bad in [
            "",
            "20261228045900",
            "20261228045900+",
            "20261228045900.5Z",
            "20261328045900Z",
            "20260229045900Z",
            "20260200045900Z",
            "20261228245900Z",
            "20261228046000Z",
            "2026122804590 Z",
            "19691231235959Z",
        ] {
            assert_eq!(time(bad), Err(Wrong), "{bad}");
        }
    }

    proptest! {
        #[test]
        fn what_is_written_is_read(length in 0_usize..70_000, number: u32) {
            let what = vec![7; length];
            let all = put(SEQUENCE, &[&put(field(3), &[&put(OCTETS, &[&what])]),
                &put(field(4), &[&put_number(number)])]);
            let mut in_it = Reader::new(&all).only(SEQUENCE).unwrap();
            prop_assert_eq!(in_it.in_field(3, OCTETS).unwrap().rest(), &what[..]);
            prop_assert_eq!(in_it.maybe_number_in(5), Ok(None));
            prop_assert_eq!(in_it.number_in(4), Ok(i64::from(number)));
            prop_assert_eq!(in_it.end(), Ok(()));
        }

        #[test]
        fn nothing_that_comes_ends_the_program(text: Vec<u8>, tag: u8) {
            let mut reader = Reader::new(&text);
            while let Ok(inner) = reader.get(text.first().copied().unwrap_or(tag)) {
                let _ = inner.number();
                let _ = inner.time();
                let _ = Reader::new(inner.rest()).flags_in(tag & 0x1F);
            }
        }
    }
}
