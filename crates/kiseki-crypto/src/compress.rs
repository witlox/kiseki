//! What a tenant that has its data compressed stores in the place of a piece of an object
//! (I-K14, ADR-044 "Compressed chunks"): the piece deflated, and filled up with zeros so that
//! its length shows less of what is in it. It is off by default; who may turn it on is
//! `kiseki_control::tenant_policy_kernel::compression_allowed`'s to say.

use std::io::{Read as _, Write as _};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use zeroize::Zeroizing;

use crate::error::CryptoError;

/// A compressed chunk is a multiple of this long.
pub const FILLED_TO: usize = 4096;

/// What is stored in the place of `piece`. `None`: that would not be shorter, so the piece is
/// stored as it is.
///
/// # Errors
/// The compressor failed.
pub fn pack(piece: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>, CryptoError> {
    if piece.len() <= FILLED_TO {
        return Ok(None);
    }
    // The longest that is still shorter than the piece, filled up.
    let most = (piece.len() - 1) / FILLED_TO * FILLED_TO;
    let mut encoder = DeflateEncoder::new(UpTo::new(most), Compression::fast());
    let done = encoder.write_all(piece).and_then(|()| encoder.try_finish());
    let out = encoder.get_mut();
    if out.is_full {
        return Ok(None);
    }
    done.map_err(|e| CryptoError::CompressionFailed(e.to_string()))?;
    let mut packed = std::mem::take(&mut out.bytes);
    let filled = packed.len().next_multiple_of(FILLED_TO);
    // There may be no room for the zeros: a new buffer, and the old one is overwritten.
    if filled > packed.capacity() {
        let mut larger = Zeroizing::new(Vec::with_capacity(filled));
        larger.extend_from_slice(&packed);
        packed = larger;
    }
    packed.resize(filled, 0);
    Ok(Some(packed))
}

/// The piece of `len` bytes that [`pack`] made `packed` of. No more memory than that is taken,
/// whatever `packed` says.
///
/// # Errors
/// It is not one, or not of this length.
pub fn unpack(packed: &[u8], len: usize) -> Result<Vec<u8>, CryptoError> {
    let failed = |e: std::io::Error| CryptoError::CompressionFailed(e.to_string());
    let mut decoder = DeflateDecoder::new(packed);
    let mut piece = vec![0; len];
    decoder.read_exact(&mut piece).map_err(failed)?;
    let more = decoder.read(&mut [0]).map_err(failed)?;
    if more > 0 {
        return Err(CryptoError::CompressionFailed(format!(
            "more than the {len} bytes that the row says"
        )));
    }
    Ok(piece)
}

/// Takes the compressor's output up to a length; beyond it the compressor stops, for the rest
/// would be in vain. The output is of the tenant's data: overwritten when it grows out of a
/// buffer or is dropped (I-O3).
struct UpTo {
    bytes: Zeroizing<Vec<u8>>,
    most: usize,
    is_full: bool,
}

impl UpTo {
    fn new(most: usize) -> Self {
        Self {
            bytes: Zeroizing::default(),
            most,
            is_full: false,
        }
    }
}

impl std::io::Write for UpTo {
    fn write(&mut self, more: &[u8]) -> std::io::Result<usize> {
        let needs = self.bytes.len() + more.len();
        if needs > self.most {
            self.is_full = true;
            return Err(std::io::Error::other("not shorter than the piece"));
        }
        if needs > self.bytes.capacity() {
            let room = needs.max(2 * self.bytes.capacity()).min(self.most);
            let mut larger = Zeroizing::new(Vec::with_capacity(room));
            larger.extend_from_slice(&self.bytes);
            self.bytes = larger;
        }
        self.bytes.extend_from_slice(more);
        Ok(more.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(len: usize) -> Vec<u8> {
        let line = b"the same line of a log file, again and again\n";
        line.iter().copied().cycle().take(len).collect()
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        aws_lc_rs::rand::fill(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn a_piece_comes_back_as_it_was() {
        for len in [4097, 8192, 8193, 100_000, 3 << 20] {
            let piece = text(len);
            let packed = pack(&piece).unwrap().expect("it gets shorter");
            assert!(packed.len() < piece.len());
            assert_eq!(packed.len() % FILLED_TO, 0);
            assert_eq!(unpack(&packed, len).unwrap(), piece);
        }
    }

    /// Only a form that takes less room is stored.
    #[test]
    fn what_does_not_get_shorter_is_left_alone() {
        assert!(pack(&[]).unwrap().is_none());
        assert!(pack(&text(FILLED_TO)).unwrap().is_none());
        assert!(pack(&noise(100_000)).unwrap().is_none());
        // Two steps before, two steps after.
        let mut half = noise(5000);
        half.extend(text(3000));
        assert!(pack(&half).unwrap().is_none());
    }

    /// It stops where it is known to be in vain, and never takes more room than the piece.
    #[test]
    fn what_does_not_get_shorter_is_given_up_early() {
        let mut out = UpTo::new(8192);
        out.write_all(&[1; 8000]).unwrap();
        assert!(!out.is_full && out.bytes.capacity() <= 8192);
        out.write_all(&[1; 193]).unwrap_err();
        assert!(out.is_full && out.bytes.len() == 8000);
    }

    /// Two pieces that differ in what is in them, and little in how well they compress, show
    /// the same length.
    #[test]
    fn the_length_goes_in_steps() {
        let (mut one, mut other) = (text(50_000), text(50_000));
        one[100..140].copy_from_slice(&[b'x'; 40]);
        other[100..140].copy_from_slice(&noise(40));
        let len = |piece: &[u8]| pack(piece).unwrap().unwrap().len();
        assert_eq!(len(&one), len(&other));
    }

    #[test]
    fn a_piece_of_another_length_is_refused() {
        let packed = pack(&text(100_000)).unwrap().unwrap();
        for len in [0, 99_999, 100_001] {
            assert!(unpack(&packed, len).is_err(), "{len}");
        }
        assert!(unpack(&text(8192), 100).is_err());
        assert!(unpack(&packed[..packed.len() / 2 / FILLED_TO], 100_000).is_err());
    }

    /// 64 MiB of zeros take 64 KiB; whoever expects 10 bytes of them gets an error, not 64 MiB.
    #[test]
    fn a_bomb_does_not_go_off() {
        let packed = pack(&vec![0; 64 << 20]).unwrap().unwrap();
        assert!(packed.len() < 1 << 20);
        assert!(unpack(&packed, 10).is_err());
    }
}
