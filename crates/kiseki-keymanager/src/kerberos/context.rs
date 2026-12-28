//! What two ends that share a key say to each other (RFC 4121 §4.2).

use std::sync::atomic::{AtomicU64, Ordering};

use zeroize::Zeroizing;

use super::etype::{Key, Sealing, Signing, Wrong};

const HEADER: usize = 16;
const MIC: [u8; 2] = [4, 4];
const WRAP: [u8; 2] = [5, 4];

const SENT_BY_ACCEPTOR: u8 = 1;
const SEALED: u8 = 2;
const ACCEPTOR_SUBKEY: u8 = 4;

/// The uses of the key (RFC 4121 §2).
const ACCEPTOR_SEAL: u32 = 22;
const ACCEPTOR_SIGN: u32 = 23;
const INITIATOR_SEAL: u32 = 24;
const INITIATOR_SIGN: u32 = 25;

/// A security context that this end accepted.
///
/// If the client asked for proof of the server, the key was made here, and a request that
/// somebody recorded and sends again gives another context, for which nothing recorded fits. If
/// it did not, the key is the client's, and **the copy gives one with the same key**. It is of
/// no use to who sends it, who does not know the key, as long as what the client signs has in it
/// for which context it is: the header of a call has the context's handle (RFC 2203 §5.3.1), so
/// no two contexts may ever have the same, on whichever node.
///
/// The numbers in what the client sends are not looked at: `RPCSEC_GSS` has its own (RFC 2203
/// §5.2.2 asks the client not to have these).
pub struct Context {
    signs: Signing,
    verifies: Signing,
    seals: Sealing,
    opens: Sealing,
    next: AtomicU64,
    /// Which end this is, as the header of each token says: 1 for the acceptor.
    end: u8,
    /// Whether the key was made by the acceptor, as each header says too.
    subkey: u8,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Context")
    }
}

impl Context {
    /// With `key`, made here or by the client. The first number is `first`.
    pub(crate) fn accepted(key: &Key, made_here: bool, first: u32) -> Result<Self, Wrong> {
        let (sign, seal) = (
            [ACCEPTOR_SIGN, INITIATOR_SIGN],
            [ACCEPTOR_SEAL, INITIATOR_SEAL],
        );
        Self::with((key, made_here), first, sign, seal, SENT_BY_ACCEPTOR)
    }

    /// The client's end, with the same key.
    #[cfg(any(test, feature = "test-tickets"))]
    pub(crate) fn asked_for(key: &Key, made_there: bool) -> Result<Self, Wrong> {
        let (sign, seal) = (
            [INITIATOR_SIGN, ACCEPTOR_SIGN],
            [INITIATOR_SEAL, ACCEPTOR_SEAL],
        );
        Self::with((key, made_there), 0, sign, seal, 0)
    }

    fn with(
        (key, by_acceptor): (&Key, bool),
        first: u32,
        sign: [u32; 2],
        seal: [u32; 2],
        end: u8,
    ) -> Result<Self, Wrong> {
        Ok(Self {
            end,
            subkey: if by_acceptor { ACCEPTOR_SUBKEY } else { 0 },
            signs: key.signing(sign[0])?,
            verifies: key.signing(sign[1])?,
            seals: key.sealing(seal[0])?,
            opens: key.sealing(seal[1])?,
            next: AtomicU64::new(first.into()),
        })
    }

    /// The flag of what the other end sends.
    fn other(&self) -> u8 {
        self.end ^ SENT_BY_ACCEPTOR
    }

    fn header(&self, [one, two]: [u8; 2], flags: u8, count: [u8; 4]) -> [u8; HEADER] {
        let mut header = [0xFF; HEADER];
        header[..3].copy_from_slice(&[one, two, flags | self.end | self.subkey]);
        header[4..8].copy_from_slice(&count);
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        header[8..].copy_from_slice(&number.to_be_bytes());
        header
    }

    /// A signature of `message` (a MIC token).
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        let header = self.header(MIC, 0, [0xFF; 4]);
        let mut token = header.to_vec();
        token.extend_from_slice(&self.signs.sign(&[message, &header]));
        token
    }

    /// Whether `token` is the other end's signature of `message`.
    #[must_use]
    pub fn verify(&self, message: &[u8], token: &[u8]) -> bool {
        let Some((header, sum)) = token.split_at_checked(HEADER) else {
            return false;
        };
        let flags = self.other() | self.subkey;
        let begins = [MIC[0], MIC[1], flags, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        header[..8] == begins && self.verifies.verify(&[message, header], sum).is_ok()
    }

    /// `message` for the other end alone (a Wrap token).
    ///
    /// # Errors
    /// There is no randomness.
    pub fn seal(&self, message: &[u8]) -> Result<Vec<u8>, SealFailed> {
        let header = self.header(WRAP, SEALED, [0; 4]);
        let sealed = self.seals.seal(&[message, &header]);
        let sealed = sealed.map_err(|_| SealFailed)?;
        Ok([&header[..], &sealed].concat())
    }

    /// What the other end sealed in `token`. `None` if it did not. It is not taken if it is only
    /// signed.
    #[must_use]
    pub fn open(&self, token: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let (header, sealed) = token.split_at_checked(HEADER)?;
        let flags = self.other() | self.subkey | SEALED;
        if header[..4] != [WRAP[0], WRAP[1], flags, 0xFF] {
            return None;
        }
        let two = |at: usize| usize::from(u16::from_be_bytes([header[at], header[at + 1]]));
        let (extra, turned) = (two(4), two(6));
        let mut sealed = sealed.to_vec();
        if !sealed.is_empty() {
            let by = turned % sealed.len();
            sealed.rotate_left(by);
        }
        let mut plain = self.opens.open(sealed).ok()?;
        let end = plain.len().checked_sub(HEADER)?;
        // All of the header is sealed too, but for by how much it was turned.
        if plain[end..][..6] != header[..6] || plain[end..][8..] != header[8..] {
            return None;
        }
        plain.truncate(end.checked_sub(extra)?);
        Some(plain)
    }
}

/// Nothing could be sealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("an answer cannot be sealed: there is no randomness")]
pub struct SealFailed;

#[cfg(test)]
mod tests {
    use super::super::etype::Etype;
    use super::*;

    fn both(etype: Etype) -> (Context, Context) {
        let key = Key::random(etype).unwrap();
        let client = Context::asked_for(&key, true).unwrap();
        (client, Context::accepted(&key, true, 5).unwrap())
    }

    /// Whose key it is is said in each token, or one end would take the other's for its own.
    #[test]
    fn both_ends_agree_on_whose_key_it_is() {
        let key = Key::random(Etype::Aes256Sha1).unwrap();
        for (there, here) in [(true, true), (true, false), (false, true), (false, false)] {
            let client = Context::asked_for(&key, there).unwrap();
            let server = Context::accepted(&key, here, 0).unwrap();
            assert_eq!(server.verify(b"", &client.sign(b"")), there == here);
            let sealed = client.seal(b"").unwrap();
            assert_eq!(server.open(&sealed).is_some(), there == here);
        }
    }

    /// There may be 65,536 for a tenant at each node.
    #[test]
    fn a_context_is_small() {
        assert!(size_of::<Context>() <= 256, "{}", size_of::<Context>());
    }

    /// As a client may: with so many bytes of filling, and turned by so many.
    fn seal(client: &Context, message: &[u8], extra: u8, turned: u8) -> Vec<u8> {
        let mut header = client.header(WRAP, SEALED, [0, extra, 0, 0]);
        let filling = vec![0; extra.into()];
        let sealed = client.seals.seal(&[message, &filling, &header]);
        let mut sealed = sealed.unwrap();
        let by = usize::from(turned) % sealed.len();
        sealed.rotate_right(by);
        header[7] = turned;
        [&header[..], &sealed].concat()
    }

    #[test]
    fn each_end_reads_what_the_other_says() {
        for etype in [Etype::Aes256Sha1, Etype::Aes128Sha256, Etype::Aes256Sha384] {
            let (client, server) = both(etype);
            let message = b"a call";
            assert!(server.verify(message, &client.sign(message)));
            assert!(client.verify(message, &server.sign(message)));
            let answer = client.open(&server.seal(message).unwrap());
            assert_eq!(*answer.unwrap(), message);
            for (extra, turned) in [(0, 0), (0, 28), (16, 0), (3, 200)] {
                let token = seal(&client, message, extra, turned);
                let read = server.open(&token).unwrap();
                assert_eq!(*read, message, "{extra} {turned}");
            }
            // Its own numbers go on.
            let numbers: Vec<_> = (0..2).map(|_| server.sign(b"")[8..16].to_vec()).collect();
            assert!(numbers[0] < numbers[1]);
        }
    }

    #[test]
    fn what_was_changed_is_not_taken() {
        let (client, server) = both(Etype::Aes256Sha384);
        let token = client.sign(b"a call");
        assert!(!server.verify(b"a cal1", &token));
        for at in 0..token.len() {
            let mut other = token.clone();
            other[at] ^= 1;
            assert!(!server.verify(b"a call", &other), "{at}");
            assert!(!server.verify(b"a call", &token[..at]), "{at}");
        }
        let token = seal(&client, b"a call", 2, 5);
        for at in 0..token.len() {
            let mut other = token.clone();
            other[at] ^= 1;
            let read = server.open(&other);
            // By how much it is turned is not signed; it may be the same again.
            let same = (6..8).contains(&at) && read.as_ref().is_some_and(|r| **r == b"a call"[..]);
            assert!(read.is_none() || same, "{at}");
            assert!(server.open(&token[..at]).is_none(), "{at}");
        }
        // The server's own words are not the client's.
        assert!(!server.verify(b"a call", &server.sign(b"a call")));
        assert!(server.open(&server.seal(b"a call").unwrap()).is_none());
        // Another context's are not either.
        let (stranger, _) = both(Etype::Aes256Sha384);
        assert!(!server.verify(b"a call", &stranger.sign(b"a call")));
        assert!(server.open(&stranger.seal(b"a call").unwrap()).is_none());
    }

    #[test]
    fn what_is_no_sealed_message_is_not_taken_for_one() {
        let (client, server) = both(Etype::Aes128Sha256);
        assert!(server.open(&seal(&client, b"", 0, 0)).unwrap().is_empty());
        let mut token = seal(&client, b"a call", 0, 0);
        token[2] &= !SEALED;
        assert!(
            server.open(&token).is_none(),
            "it says that it is only signed"
        );
        // It says that there is more filling than there is of all.
        let header = client.header(WRAP, SEALED, [0, 7, 0, 0]);
        let sealed = client.seals.seal(&[b"a call", &header]).unwrap();
        let token = [&header[..], &sealed].concat();
        assert!(server.open(&token).is_none());
        // The header that was sealed is another one.
        let other = client.header(WRAP, SEALED, [0; 4]);
        let sealed = client.seals.seal(&[b"a call", &header]).unwrap();
        assert!(server.open(&[&other[..], &sealed].concat()).is_none());
    }
}
