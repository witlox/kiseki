//! The four kinds of encryption that are taken: AES in CBC with ciphertext stealing, with
//! HMAC-SHA1 (RFC 3961, RFC 3962) or HMAC-SHA2 (RFC 8009).

use aws_lc_rs::cipher::{
    DecryptingKey, DecryptionContext, EncryptingKey, EncryptionContext, UnboundCipherKey, AES_128,
    AES_256,
};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::hmac;
use zeroize::Zeroizing;

const BLOCK: usize = 16;

/// Something did not fit: a key's length, or what is said to be made with a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wrong;

/// A kind of encryption (RFC 3961 §8, RFC 8009 §8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Etype {
    /// `aes128-cts-hmac-sha1-96`
    Aes128Sha1,
    /// `aes256-cts-hmac-sha1-96`
    Aes256Sha1,
    /// `aes128-cts-hmac-sha256-128`
    Aes128Sha256,
    /// `aes256-cts-hmac-sha384-192`
    Aes256Sha384,
}

impl Etype {
    /// The kind with this number, if it is taken. A FIPS build takes none of those with SHA-1:
    /// FIPS does not know how RFC 3961 derives their keys.
    #[must_use]
    pub fn of(number: i64) -> Option<Self> {
        Some(match number {
            17 | 18 if kiseki_crypto::approved::FIPS => return None,
            17 => Self::Aes128Sha1,
            18 => Self::Aes256Sha1,
            19 => Self::Aes128Sha256,
            20 => Self::Aes256Sha384,
            _ => return None,
        })
    }

    /// Its number.
    #[must_use]
    pub fn number(self) -> u8 {
        match self {
            Self::Aes128Sha1 => 17,
            Self::Aes256Sha1 => 18,
            Self::Aes128Sha256 => 19,
            Self::Aes256Sha384 => 20,
        }
    }

    /// The length of its keys.
    #[must_use]
    pub fn key_length(self) -> usize {
        match self {
            Self::Aes128Sha1 | Self::Aes128Sha256 => 16,
            Self::Aes256Sha1 | Self::Aes256Sha384 => 32,
        }
    }

    /// The length of the keys for a checksum.
    fn mac_key_length(self) -> usize {
        match self {
            Self::Aes256Sha384 => 24,
            _ => self.key_length(),
        }
    }

    /// The length of a checksum.
    pub(crate) fn mac_length(self) -> usize {
        match self {
            Self::Aes128Sha1 | Self::Aes256Sha1 => 12,
            Self::Aes128Sha256 => 16,
            Self::Aes256Sha384 => 24,
        }
    }

    fn mac(self) -> hmac::Algorithm {
        match self {
            Self::Aes128Sha1 | Self::Aes256Sha1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            Self::Aes128Sha256 => hmac::HMAC_SHA256,
            Self::Aes256Sha384 => hmac::HMAC_SHA384,
        }
    }

    fn is_sha1(self) -> bool {
        matches!(self, Self::Aes128Sha1 | Self::Aes256Sha1)
    }
}

impl std::fmt::Display for Etype {
    /// As MIT Kerberos calls it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Aes128Sha1 => "aes128-cts-hmac-sha1-96",
            Self::Aes256Sha1 => "aes256-cts-hmac-sha1-96",
            Self::Aes128Sha256 => "aes128-cts-hmac-sha256-128",
            Self::Aes256Sha384 => "aes256-cts-hmac-sha384-192",
        })
    }
}

/// A key of one of those kinds. Its bytes are shown nowhere.
#[derive(Clone)]
pub struct Key {
    etype: Etype,
    bytes: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({:?})", self.etype)
    }
}

impl Key {
    /// `None` if it has not the length of its kind.
    #[must_use]
    pub fn new(etype: Etype, bytes: &[u8]) -> Option<Self> {
        (bytes.len() == etype.key_length()).then(|| Self {
            etype,
            bytes: Zeroizing::new(bytes.to_vec()),
        })
    }

    /// A new one that nobody has.
    pub(crate) fn random(etype: Etype) -> Result<Self, Wrong> {
        let mut bytes = Zeroizing::new(vec![0; etype.key_length()]);
        aws_lc_rs::rand::fill(&mut bytes).map_err(|_| Wrong)?;
        Ok(Self { etype, bytes })
    }

    /// Its kind.
    #[must_use]
    pub fn etype(&self) -> Etype {
        self.etype
    }

    /// Its bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The key that is made of this one for a use (RFC 3961 §5.3, RFC 8009 §5).
    fn derived(&self, usage: u32, what: u8, length: usize) -> Result<Zeroizing<Vec<u8>>, Wrong> {
        let mut label = [0; 5];
        label[..4].copy_from_slice(&usage.to_be_bytes());
        label[4] = what;
        let mut out = Zeroizing::new(Vec::with_capacity(64));
        if self.etype.is_sha1() {
            let key = encrypting(self.etype, &self.bytes)?;
            let mut block = Zeroizing::new(n_fold(label));
            while out.len() < length {
                encrypt_blocks(&key, &mut block[..])?;
                out.extend_from_slice(&block[..]);
            }
        } else {
            let bits = u32::try_from(length * 8).map_err(|_| Wrong)?;
            let key = hmac::Key::new(self.etype.mac(), &self.bytes);
            let mut of = hmac::Context::with_key(&key);
            of.update(&1_u32.to_be_bytes());
            of.update(&label);
            of.update(&[0]);
            of.update(&bits.to_be_bytes());
            out.extend_from_slice(of.sign().as_ref());
        }
        out.truncate(length);
        Ok(out)
    }

    /// Made ready to encrypt and decrypt for one use.
    pub(crate) fn sealing(&self, usage: u32) -> Result<Sealing, Wrong> {
        let etype = self.etype;
        let cipher = self.derived(usage, 0xAA, etype.key_length())?;
        let mac = self.derived(usage, 0x55, etype.mac_key_length())?;
        Ok(Sealing { etype, cipher, mac })
    }

    /// Made ready to sign for one use.
    pub(crate) fn signing(&self, usage: u32) -> Result<Signing, Wrong> {
        let etype = self.etype;
        let key = self.derived(usage, 0x99, etype.mac_key_length())?;
        Ok(Signing { etype, key })
    }
}

/// Signs, for one use of a key. It has the key's bytes: what a cipher makes of them takes
/// kilobytes, and there is a context for each user of each client.
pub(crate) struct Signing {
    etype: Etype,
    key: Zeroizing<Vec<u8>>,
}

impl Signing {
    /// The checksum of `parts`, one after the other.
    pub(crate) fn sign(&self, parts: &[&[u8]]) -> Vec<u8> {
        mac(self.etype, &self.key, parts)
    }

    pub(crate) fn verify(&self, parts: &[&[u8]], checksum: &[u8]) -> Result<(), Wrong> {
        verify_slices_are_equal(&self.sign(parts), checksum).map_err(|_| Wrong)
    }
}

/// Encrypts and decrypts, for one use of a key.
pub(crate) struct Sealing {
    etype: Etype,
    cipher: Zeroizing<Vec<u8>>,
    mac: Zeroizing<Vec<u8>>,
}

impl Sealing {
    /// How much longer it gets.
    pub(crate) fn overhead(&self) -> usize {
        BLOCK + self.etype.mac_length()
    }

    pub(crate) fn seal(&self, plain: &[&[u8]]) -> Result<Vec<u8>, Wrong> {
        let mut confounder = [0; BLOCK];
        aws_lc_rs::rand::fill(&mut confounder).map_err(|_| Wrong)?;
        self.seal_with(&confounder, plain)
    }

    fn seal_with(&self, confounder: &[u8; BLOCK], plain: &[&[u8]]) -> Result<Vec<u8>, Wrong> {
        let length: usize = plain.iter().map(|part| part.len()).sum();
        let mut out = Vec::with_capacity(length + self.overhead() + BLOCK);
        out.extend_from_slice(confounder);
        for part in plain {
            out.extend_from_slice(part);
        }
        // RFC 3961 signs what is encrypted, RFC 8009 the result.
        let before = self.etype.is_sha1().then(|| self.mac_of(&out));
        encrypt(&encrypting(self.etype, &self.cipher)?, &mut out)?;
        let mac = before.unwrap_or_else(|| self.mac_of(&out));
        out.extend_from_slice(&mac);
        Ok(out)
    }

    /// What `sealed` holds. Its own bytes are lost, also if it is wrong.
    pub(crate) fn open(&self, mut sealed: Vec<u8>) -> Result<Zeroizing<Vec<u8>>, Wrong> {
        let length = sealed.len().checked_sub(self.etype.mac_length());
        let length = length.filter(|length| *length >= BLOCK).ok_or(Wrong)?;
        let mac = sealed.split_off(length);
        let is = |of: &[u8]| verify_slices_are_equal(&self.mac_of(of), &mac).map_err(|_| Wrong);
        if !self.etype.is_sha1() {
            is(&sealed)?;
        }
        let mut plain = Zeroizing::new(sealed);
        decrypt(&decrypting(self.etype, &self.cipher)?, &mut plain)?;
        if self.etype.is_sha1() {
            is(&plain)?;
        }
        plain.drain(..BLOCK);
        Ok(plain)
    }

    fn mac_of(&self, text: &[u8]) -> Vec<u8> {
        // The first cipher state is all zero.
        let state: &[u8] = if self.etype.is_sha1() {
            &[]
        } else {
            &[0; BLOCK]
        };
        mac(self.etype, &self.mac, &[state, text])
    }
}

fn mac(etype: Etype, key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut of = hmac::Context::with_key(&hmac::Key::new(etype.mac(), key));
    for part in parts {
        of.update(part);
    }
    of.sign().as_ref()[..etype.mac_length()].to_vec()
}

fn algorithm(etype: Etype) -> &'static aws_lc_rs::cipher::Algorithm {
    if etype.key_length() == 16 {
        &AES_128
    } else {
        &AES_256
    }
}

fn encrypting(etype: Etype, key: &[u8]) -> Result<EncryptingKey, Wrong> {
    let key = UnboundCipherKey::new(algorithm(etype), key).map_err(|_| Wrong)?;
    EncryptingKey::cbc(key).map_err(|_| Wrong)
}

fn decrypting(etype: Etype, key: &[u8]) -> Result<DecryptingKey, Wrong> {
    let key = UnboundCipherKey::new(algorithm(etype), key).map_err(|_| Wrong)?;
    DecryptingKey::cbc(key).map_err(|_| Wrong)
}

/// CBC from a first vector of zeros: what is random comes first in each text.
fn encrypt_blocks(key: &EncryptingKey, text: &mut [u8]) -> Result<(), Wrong> {
    let zero = EncryptionContext::Iv128([0; BLOCK].into());
    let done = key.less_safe_encrypt(text, zero);
    done.map(drop).map_err(|_| Wrong)
}

fn decrypt_blocks(key: &DecryptingKey, text: &mut [u8]) -> Result<(), Wrong> {
    let zero = DecryptionContext::Iv128([0; BLOCK].into());
    key.decrypt(text, zero).map(drop).map_err(|_| Wrong)
}

/// With ciphertext stealing: the last two blocks change places, and the last one is cut to
/// what the text had (RFC 3962 §5). A text of one block is one of CBC.
fn encrypt(key: &EncryptingKey, text: &mut Vec<u8>) -> Result<(), Wrong> {
    let length = text.len();
    let blocks = length.div_ceil(BLOCK);
    text.resize(blocks * BLOCK, 0);
    encrypt_blocks(key, text)?;
    if let Some(last) = blocks.checked_sub(2) {
        swap_blocks(&mut text[last * BLOCK..]);
    }
    text.truncate(length);
    Ok(())
}

fn decrypt(key: &DecryptingKey, text: &mut Vec<u8>) -> Result<(), Wrong> {
    let length = text.len();
    let blocks = length.div_ceil(BLOCK);
    if let Some(last) = blocks.checked_sub(2) {
        // What was cut off the last block is in the one before it, which was the last.
        let from = last * BLOCK;
        let mut stolen = Zeroizing::new([0; BLOCK]);
        stolen.copy_from_slice(&text[from..from + BLOCK]);
        decrypt_blocks(key, &mut stolen[..])?;
        let kept = length - from - BLOCK;
        text.extend_from_slice(&stolen[kept..]);
        swap_blocks(&mut text[from..]);
    }
    decrypt_blocks(key, text)?;
    text.truncate(length);
    Ok(())
}

fn swap_blocks(two: &mut [u8]) {
    let (one, other) = two.split_at_mut(BLOCK);
    one.swap_with_slice(other);
}

/// `label` stretched to a block (RFC 3961 §5.1): copies of it, each turned to the right by 13
/// bits more, are added with the carry going round.
fn n_fold(label: [u8; 5]) -> [u8; BLOCK] {
    // 80 is the least length that both 5 and 16 divide.
    let mut copies = [0_u8; 80];
    for (at, byte) in copies.iter_mut().enumerate() {
        let bit = (at * 8 + label.len() * 8 * 13 - 13 * (at / label.len())) % (label.len() * 8);
        let of = |n: usize| u16::from(label[n % label.len()]);
        let two = of(bit / 8) << 8 | of(bit / 8 + 1);
        *byte = (two >> (8 - bit % 8)).to_be_bytes()[1];
    }
    let mut sum = [0_u8; BLOCK];
    for chunk in copies.chunks_exact(BLOCK) {
        let mut carry = 0;
        // Twice at most: a carry out of the first round is added in the second.
        for part in [chunk, &[0; BLOCK]] {
            for (to, add) in sum.iter_mut().zip(part).rev() {
                let all = u16::from(*to) + u16::from(*add) + carry;
                [_, *to] = all.to_be_bytes();
                carry = all >> 8;
            }
        }
    }
    sum
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        let byte = |two: &[u8]| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap();
        digits.chunks_exact(2).map(byte).collect()
    }

    const ALL: [Etype; 4] = [
        Etype::Aes128Sha1,
        Etype::Aes256Sha1,
        Etype::Aes128Sha256,
        Etype::Aes256Sha384,
    ];

    /// RFC 3962, appendix B.
    #[test]
    fn a_fips_build_takes_no_kind_with_sha1() {
        let taken: Vec<i64> = (0..30).filter(|n| Etype::of(*n).is_some()).collect();
        let with_sha1 = !kiseki_crypto::approved::FIPS;
        assert_eq!(
            taken,
            if with_sha1 {
                vec![17, 18, 19, 20]
            } else {
                vec![19, 20]
            }
        );
    }

    #[test]
    fn stealing_is_that_of_the_rfc() {
        let key = b"chicken teriyaki";
        let text = b"I would like the General Gau's Chicken, please, and wonton soup.";
        for (length, sealed) in [
            (17, "c6353568f2bf8cb4d8a580362da7ff7f97"),
            (
                31,
                "fc00783e0efdb2c1d445d4c8eff7ed2297687268d6ecccc0c07b25e25ecfe5",
            ),
            (
                32,
                "39312523a78662d5be7fcbcc98ebf5a897687268d6ecccc0c07b25e25ecfe584",
            ),
            (
                47,
                "97687268d6ecccc0c07b25e25ecfe584b3fffd940c16a18c1b5549d2f838029e\
                 39312523a78662d5be7fcbcc98ebf5",
            ),
            (
                48,
                "97687268d6ecccc0c07b25e25ecfe5849dad8bbb96c4cdc03bc103e1a194bbd8\
                 39312523a78662d5be7fcbcc98ebf5a8",
            ),
        ] {
            let mut done = text[..length].to_vec();
            encrypt(&encrypting(Etype::Aes128Sha1, key).unwrap(), &mut done).unwrap();
            assert_eq!(done, hex(sealed), "{length}");
            decrypt(&decrypting(Etype::Aes128Sha1, key).unwrap(), &mut done).unwrap();
            assert_eq!(done, text[..length], "{length}");
        }
    }

    /// RFC 3961, appendix A.1, has none of 5 bytes to 16. This is the same sum by its words:
    /// whole numbers of 128 bits.
    #[test]
    fn a_label_is_folded_as_the_rfc_says() {
        for label in [*b"\0\0\0\x02\x99", *b"\0\0\0\x17\xAA", [0xFF; 5], *b"12345"] {
            let bits = label.iter().fold(0_u64, |n, b| n << 8 | u64::from(*b));
            let mut long = Vec::new();
            for turn in 0..16_u32 {
                let by = (13 * turn) % 40;
                let turned = (bits >> by | bits << (40 - by)) & 0xFF_FFFF_FFFF;
                long.extend_from_slice(&turned.to_be_bytes()[3..]);
            }
            let mut sum = 0_u128;
            for block in long.chunks_exact(16) {
                let add = u128::from_be_bytes(block.try_into().unwrap());
                let (all, over) = sum.overflowing_add(add);
                sum = all + u128::from(over);
            }
            assert_eq!(n_fold(label), sum.to_be_bytes(), "{label:?}");
        }
    }

    /// RFC 8009, appendix A.
    #[test]
    fn keys_texts_and_checksums_are_those_of_the_rfc() {
        struct Of {
            etype: Etype,
            base: &'static str,
            kc: &'static str,
            ke: &'static str,
            ki: &'static str,
            sum: &'static str,
            texts: [(usize, &'static str, &'static str); 4],
        }
        let all = [
            Of {
                etype: Etype::Aes128Sha256,
                base: "3705D96080C17728A0E800EAB6E0D23C",
                kc: "B31A018A48F54776F403E9A396325DC3",
                ke: "9B197DD1E8C5609D6E67C3E37C62C72E",
                ki: "9FDA0E56AB2D85E1569A688696C26A6C",
                sum: "D78367186643D67B411CBA9139FC1DEE",
                texts: [
                    (
                        0,
                        "7E5895EAF2672435BAD817F545A37148",
                        "EF85FB890BB8472F4DAB20394DCA781DAD877EDA39D50C870C0D5A0A8E48C718",
                    ),
                    (
                        6,
                        "7BCA285E2FD4130FB55B1A5C83BC5B24",
                        "84D7F30754ED987BAB0BF3506BEB09CFB55402CEF7E6\
                         877CE99E247E52D16ED4421DFDF8976C",
                    ),
                    (
                        16,
                        "56AB21713FF62C0A1457200F6FA9948F",
                        "3517D640F50DDC8AD3628722B3569D2AE07493FA8263254080EA65C1008E8FC2\
                         95FB4852E7D83E1E7C48C37EEBE6B0D3",
                    ),
                    (
                        21,
                        "A7A4E29A4728CE10664FB64E49AD3FAC",
                        "720F73B18D9859CD6CCB4346115CD336C70F58EDC0C4437C5573544C31C813BC\
                         E1E6D072C186B39A413C2F92CA9B8334A287FFCBFC",
                    ),
                ],
            },
            Of {
                etype: Etype::Aes256Sha384,
                base: "6D404D37FAF79F9DF0D33568D320669800EB4836472EA8A026D16B7182460C52",
                kc: "EF5718BE86CC84963D8BBB5031E9F5C4BA41F28FAF69E73D",
                ke: "56AB22BEE63D82D7BC5227F6773F8EA7A5EB1C825160C38312980C442E5C7E49",
                ki: "69B16514E3CD8E56B82010D5C73012B622C4D00FFC23ED1F",
                sum: "45EE791567EEFCA37F4AC1E0222DE80D43C3BFA06699672A",
                texts: [
                    (
                        0,
                        "F764E9FA15C276478B2C7D0C4E5F58E4",
                        "41F53FA5BFE7026D91FAF9BE959195A0\
                         58707273A96A40F0A01960621AC612748B9BBFBE7EB4CE3C",
                    ),
                    (
                        6,
                        "B80D3251C1F6471494256FFE712D0B9A",
                        "4ED7B37C2BCAC8F74F23C1CF07E62BC7B75FB3F637B9\
                         F559C7F664F69EAB7B6092237526EA0D1F61CB20D69D10F2",
                    ),
                    (
                        16,
                        "53BF8A0D105265D4E276428624CE5E63",
                        "BC47FFEC7998EB91E8115CF8D19DAC4BBBE2E163E87DD37F49BECA92027764F6\
                         8CF51F14D798C2273F35DF574D1F932E40C4FF255B36A266",
                    ),
                    (
                        21,
                        "763E65367E864F02F55153C7E3B58AF1",
                        "40013E2DF58E8751957D2878BCD2D6FE101CCFD556CB1EAE79DB3C3EE86429F2\
                         B2A602AC86FEF6ECB647D6295FAE077A1FEB517508D2C16B4192E01F62",
                    ),
                ],
            },
        ];
        let plain: Vec<u8> = (0..21).collect();
        for of in all {
            let key = Key::new(of.etype, &hex(of.base)).unwrap();
            let macs = of.etype.mac_key_length();
            for (what, length, is) in [
                (0x99, macs, of.kc),
                (0xAA, of.etype.key_length(), of.ke),
                (0x55, macs, of.ki),
            ] {
                assert_eq!(*key.derived(2, what, length).unwrap(), hex(is), "{what:x}");
            }
            assert_eq!(key.signing(2).unwrap().sign(&[&plain]), hex(of.sum));
            let sealing = key.sealing(2).unwrap();
            for (length, confounder, sealed) in of.texts {
                let confounder = hex(confounder).try_into().unwrap();
                let plain = &plain[..length];
                let done = sealing.seal_with(&confounder, &[plain]).unwrap();
                assert_eq!(done, hex(sealed), "{length}");
                assert_eq!(*sealing.open(done).unwrap(), plain);
            }
        }
    }

    #[test]
    fn what_was_changed_does_not_open_nor_with_another_use_or_key() {
        for etype in ALL {
            let key = Key::random(etype).unwrap();
            let sealing = key.sealing(24).unwrap();
            for length in [0, 1, 15, 16, 17, 40] {
                let plain = vec![7; length];
                let sealed = sealing.seal(&[&plain]).unwrap();
                assert_eq!(sealed.len(), length + sealing.overhead());
                assert_eq!(*sealing.open(sealed.clone()).unwrap(), plain);
                assert_ne!(sealed, sealing.seal(&[&plain]).unwrap());
                for at in 0..sealed.len() {
                    let mut other = sealed.clone();
                    other[at] ^= 1;
                    assert_eq!(sealing.open(other).err(), Some(Wrong), "{at}");
                }
                for short in 0..sealed.len() {
                    let cut = sealed[..short].to_vec();
                    assert_eq!(sealing.open(cut).err(), Some(Wrong), "{short}");
                }
                let others = [key.clone(), Key::random(etype).unwrap()];
                for (other, usage) in others.iter().zip([22, 24]) {
                    let other = other.sealing(usage).unwrap();
                    assert_eq!(other.open(sealed.clone()).err(), Some(Wrong));
                }
            }
            let signing = key.signing(25).unwrap();
            let sum = signing.sign(&[b"one", b"two"]);
            assert_eq!(sum.len(), etype.mac_length());
            signing.verify(&[b"onetwo"], &sum).unwrap();
            assert_eq!(signing.verify(&[b"onetwO"], &sum), Err(Wrong));
            assert_eq!(signing.verify(&[b"onetwo"], &sum[1..]), Err(Wrong));
            assert_eq!(signing.verify(&[b"onetwo"], &[]), Err(Wrong));
        }
    }

    #[test]
    fn a_key_has_the_length_of_its_kind_and_is_not_shown() {
        for etype in ALL {
            let sha1_refused = kiseki_crypto::approved::FIPS && etype.number() < 19;
            let taken = (!sha1_refused).then_some(etype);
            assert_eq!(Etype::of(etype.number().into()), taken);
            let right = etype.key_length();
            assert!(Key::new(etype, &vec![0; right - 1]).is_none());
            assert!(Key::new(etype, &vec![0; right + 1]).is_none());
            let key = Key::new(etype, &vec![0xAB; right]).unwrap();
            assert_eq!(format!("{key:?}"), format!("Key({etype:?})"));
        }
        // DES, 3DES, RC4, Camellia.
        for number in [1, 3, 16, 23, 25, 26, 0, -1] {
            assert_eq!(Etype::of(number), None);
        }
    }
}
