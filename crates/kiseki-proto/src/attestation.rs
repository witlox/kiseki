//! The first message of a client on a sealed link, which says and proves of which tenant it is
//! (ADR-056 L4, ADR-042 §2.4.2).

use crate::native_gateway_kernel::CXI_MAX_ENVELOPE_BYTES;

/// What a signature is over begins with it, so that it is good for nothing else.
pub const CXI_ATTESTATION_SIG_DOMAIN: &[u8] = b"kiseki/cxi-attestation/v1";

/// The only one there is.
pub const CXI_ATTESTATION_VERSION: u8 = 1;

/// A longer name is none.
const MAX_NAME_BYTES: u32 = 1024;

/// Random bytes that a node gives out. They stand for content that it holds, once.
pub type Ticket = [u8; 32];

/// How long the pieces of an answer may take on the link, `bytes` in all. Each end gives up then. A
/// full answer has 42 s, so it ends within the client's minute.
#[must_use]
pub const fn sent_within(bytes: u64) -> std::time::Duration {
    const SLOWEST_PER_SECOND: u64 = 2 << 20;
    std::time::Duration::from_secs(10 + bytes / SLOWEST_PER_SECOND)
}

/// How the node answers a ticket, in one byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Answer {
    /// What the ticket stands for follows.
    Taken = 0,
    /// Too many at once. The ticket stays good for as long as it was.
    NotNow = 1,
    /// The node does not know the ticket, or not any more.
    Unknown = 2,
    /// The client is not served with it.
    Refused = 3,
}

impl Answer {
    /// What a byte means. `None`: nothing.
    #[must_use]
    pub const fn of(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Taken),
            1 => Some(Self::NotNow),
            2 => Some(Self::Unknown),
            3 => Some(Self::Refused),
            _ => None,
        }
    }
}

/// The part of fixed length, which says how long the rest is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    /// How many bytes the certificates take.
    pub chain: u32,
    /// How many bytes the signature has.
    pub signature: u32,
    /// How many bytes the name has.
    pub name: u32,
    /// In milliseconds since 1970.
    pub issued_at_ms: u64,
    /// The first ticket.
    pub nonce: Ticket,
}

impl Head {
    /// How many bytes it has.
    pub const LEN: usize = 1 + 3 * 4 + 8 + 32;

    /// `None`: it is of a version that this program does not know.
    #[must_use]
    pub fn read(bytes: &[u8; Self::LEN]) -> Option<Self> {
        let (version, rest) = bytes.split_first()?;
        let (chain, rest) = rest.split_first_chunk()?;
        let (signature, rest) = rest.split_first_chunk()?;
        let (name, rest) = rest.split_first_chunk()?;
        let (issued_at_ms, rest) = rest.split_first_chunk()?;
        (*version == CXI_ATTESTATION_VERSION).then_some(Self {
            chain: u32::from_be_bytes(*chain),
            signature: u32::from_be_bytes(*signature),
            name: u32::from_be_bytes(*name),
            issued_at_ms: u64::from_be_bytes(*issued_at_ms),
            nonce: rest.try_into().ok()?,
        })
    }

    fn write(&self) -> Vec<u8> {
        let mut bytes = vec![CXI_ATTESTATION_VERSION];
        for len in [self.chain, self.signature, self.name] {
            bytes.extend(len.to_be_bytes());
        }
        bytes.extend(self.issued_at_ms.to_be_bytes());
        bytes.extend(self.nonce);
        bytes
    }

    /// How many bytes all of it has. What is too long to count is too long, and so is a message
    /// with a name that is none.
    #[must_use]
    pub fn total(&self) -> u32 {
        if self.name > MAX_NAME_BYTES {
            return u32::MAX;
        }
        let rest = [self.chain, self.signature, self.name];
        let total = rest
            .iter()
            .fold(Self::LEN as u64, |sum, len| sum + u64::from(*len));
        u32::try_from(total).unwrap_or(u32::MAX)
    }

    /// How many bytes follow it. `None`: more than any message has.
    #[must_use]
    pub fn rest(&self) -> Option<usize> {
        let total = Some(self.total()).filter(|total| *total <= CXI_MAX_ENVELOPE_BYTES)?;
        (total as usize).checked_sub(Self::LEN)
    }
}

/// The message. ADR-042 §2.4.2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CxiAttestationEnvelope {
    /// The client's certificate, and those between it and the CA's. Each DER.
    pub cert_chain_der: Vec<Vec<u8>>,
    /// The tenant, as the first certificate names it.
    pub canonical_san: String,
    /// In milliseconds since 1970.
    pub issued_at_ms: u64,
    /// The first ticket.
    pub nonce: Ticket,
    /// ECDSA on P-256 with SHA-256, over [`Self::signed`]. ASN.1.
    pub signature: Vec<u8>,
}

impl CxiAttestationEnvelope {
    /// What the signature is over. The client and the node both make it here. What follows the
    /// name has a fixed length, so two messages never give the same bytes.
    #[must_use]
    pub fn signed(name: &str, issued_at_ms: u64, nonce: &Ticket) -> Vec<u8> {
        let mut bytes = CXI_ATTESTATION_SIG_DOMAIN.to_vec();
        bytes.push(CXI_ATTESTATION_VERSION);
        bytes.extend(name.as_bytes());
        bytes.extend(issued_at_ms.to_be_bytes());
        bytes.extend(nonce);
        bytes
    }

    /// As it is sent.
    #[must_use]
    pub fn write(&self) -> Vec<u8> {
        let len = |bytes: usize| u32::try_from(bytes).unwrap_or(u32::MAX);
        let mut chain = Vec::new();
        for certificate in &self.cert_chain_der {
            chain.extend(len(certificate.len()).to_be_bytes());
            chain.extend(certificate);
        }
        let head = Head {
            chain: len(chain.len()),
            signature: len(self.signature.len()),
            name: len(self.canonical_san.len()),
            issued_at_ms: self.issued_at_ms,
            nonce: self.nonce,
        };
        let parts = [
            &head.write(),
            &chain,
            &self.signature,
            self.canonical_san.as_bytes(),
        ];
        parts.concat()
    }

    /// From what follows `head`. `None`: it is not what the head says.
    #[must_use]
    pub fn read(head: &Head, rest: &[u8]) -> Option<Self> {
        let (mut chain, rest) = rest.split_at_checked(head.chain as usize)?;
        let (signature, name) = rest.split_at_checked(head.signature as usize)?;
        if name.len() != head.name as usize {
            return None;
        }
        let mut cert_chain_der = Vec::new();
        while !chain.is_empty() {
            let (len, after) = chain.split_first_chunk()?;
            let len = u32::from_be_bytes(*len) as usize;
            // Else many of them cost more to look at than their bytes.
            if len == 0 {
                return None;
            }
            let (certificate, after) = after.split_at_checked(len)?;
            cert_chain_der.push(certificate.to_vec());
            chain = after;
        }
        Some(Self {
            cert_chain_der,
            canonical_san: std::str::from_utf8(name).ok()?.to_owned(),
            issued_at_ms: head.issued_at_ms,
            nonce: head.nonce,
            signature: signature.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope() -> CxiAttestationEnvelope {
        CxiAttestationEnvelope {
            cert_chain_der: vec![vec![1; 300], vec![2; 5]],
            canonical_san: "spiffe://kiseki/tenant/x".into(),
            issued_at_ms: 0x0102_0304_0506_0708,
            nonce: [0x77; 32],
            signature: vec![0xAB; 70],
        }
    }

    fn split(bytes: &[u8]) -> (Head, &[u8]) {
        let (head, rest) = bytes.split_first_chunk().unwrap();
        (Head::read(head).unwrap(), rest)
    }

    #[test]
    fn what_is_written_is_read() {
        let sent = envelope();
        let bytes = sent.write();
        let (head, rest) = split(&bytes);
        assert_eq!(head.total() as usize, bytes.len());
        assert_eq!(head.rest(), Some(rest.len()));
        assert_eq!(CxiAttestationEnvelope::read(&head, rest), Some(sent));
    }

    /// Of any length, and with each length in it changed: nothing is read past its end.
    #[test]
    fn what_is_not_as_it_says_is_not_read() {
        let bytes = envelope().write();
        let (head, rest) = split(&bytes);
        let read = CxiAttestationEnvelope::read;
        for end in 0..rest.len() {
            assert_eq!(read(&head, &rest[..end]), None);
        }
        assert_eq!(read(&head, &[rest, &[0]].concat()), None);
        for change in [1, u32::MAX] {
            let mut longer = [head; 3];
            longer[0].chain = longer[0].chain.wrapping_add(change);
            longer[1].signature = longer[1].signature.wrapping_add(change);
            longer[2].name = longer[2].name.wrapping_add(change);
            for head in longer {
                assert_eq!(read(&head, rest), None);
            }
        }
        let empty = Head {
            chain: 4,
            signature: 0,
            name: 0,
            ..head
        };
        assert_eq!(read(&empty, &[0; 4]), None);
        let mut other = *bytes.first_chunk::<{ Head::LEN }>().unwrap();
        other[0] = 2;
        assert_eq!(Head::read(&other), None);
    }

    /// Three lengths that add up to a small one if the sum wraps.
    #[test]
    fn lengths_are_added_without_wrapping() {
        let (head, _) = split(&envelope().write());
        let long = Head {
            chain: u32::MAX,
            signature: 100,
            ..head
        };
        assert_eq!((long.total(), long.rest()), (u32::MAX, None));
        let most = CXI_MAX_ENVELOPE_BYTES - u32::try_from(Head::LEN).unwrap() - head.name;
        let just = Head {
            chain: most - 5,
            signature: 5,
            ..head
        };
        assert_eq!(just.total(), CXI_MAX_ENVELOPE_BYTES);
        assert!(just.rest().is_some());
        let over = Head {
            signature: 6,
            ..just
        };
        assert_eq!(over.rest(), None);
        let name = |name| {
            Head {
                chain: 0,
                signature: 0,
                name,
                ..head
            }
            .rest()
        };
        assert_eq!((name(1024), name(1025)), (Some(1024), None));
    }

    /// Another program has to make the same bytes (ADR-042 §2.4.2).
    #[test]
    fn what_is_signed_is_laid_out_as_the_spec_says() {
        let signed = CxiAttestationEnvelope::signed("san", 0x0102_0304_0506_0708, &[0x11; 32]);
        let mut wanted =
            b"kiseki/cxi-attestation/v1\x01san\x01\x02\x03\x04\x05\x06\x07\x08".to_vec();
        wanted.extend([0x11; 32]);
        assert_eq!(signed, wanted);
    }

    #[test]
    fn each_answer_is_its_byte() {
        for byte in 0..=u8::MAX {
            assert_eq!(
                Answer::of(byte).map(|answer| answer as u8),
                (byte < 4).then_some(byte)
            );
        }
    }
}
