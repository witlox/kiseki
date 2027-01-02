//! A keytab: the file in which MIT Kerberos, Heimdal and the tools of Active Directory give the
//! keys of a service (MIT's "Keytab file format", version 2).

use super::der::Reader;
use super::etype::{Etype, Key, Wrong};
use super::ticket::{text, Principal, ServiceKey};

/// What a keytab has.
#[derive(Debug)]
pub struct Keytab {
    /// The keys that can be used.
    pub keys: Vec<ServiceKey>,
    /// Why the others cannot.
    pub left_out: Vec<LeftOut>,
}

/// Why a key of a keytab is not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, thiserror::Error)]
pub enum LeftOut {
    /// It is not for this server, or its name is one that nobody can tell from another.
    #[error("a key that is not of nfs/<name>")]
    Service,
    /// Its kind of encryption, by its number.
    #[error("a key of encryption {0}, which is not used")]
    Kind(u16),
}

/// It is no keytab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("this is no keytab, or one of an old form")]
pub struct NoKeytab;

impl From<Wrong> for NoKeytab {
    fn from(_: Wrong) -> Self {
        Self
    }
}

impl Keytab {
    /// Reads one.
    ///
    /// # Errors
    /// It is none, or not whole.
    pub fn read(file: &[u8]) -> Result<Self, NoKeytab> {
        let mut file = Reader::new(file);
        if file.bytes()? != [5, 2] {
            return Err(NoKeytab);
        }
        let mut read = Self {
            keys: Vec::new(),
            left_out: Vec::new(),
        };
        while !file.is_empty() {
            let size = i32::from_be_bytes(file.bytes()?);
            let length = usize::try_from(size.unsigned_abs()).map_err(|_| NoKeytab)?;
            let entry = file.take(length)?;
            // The place of one that was removed has its length with a minus.
            if size > 0 {
                read.entry(Reader::new(entry))?;
            }
        }
        Ok(read)
    }

    fn entry(&mut self, mut of: Reader<'_>) -> Result<(), NoKeytab> {
        let parts = u16::from_be_bytes(of.bytes()?);
        let realm = text(counted(&mut of)?);
        let mut name = Vec::new();
        for _ in 0..parts {
            name.push(text(counted(&mut of)?));
        }
        let name = name.into_iter().collect::<Result<Vec<_>, _>>();
        // The kind of the name, and when the entry was made.
        of.bytes::<8>()?;
        let [short] = of.bytes()?;
        let kind = u16::from_be_bytes(of.bytes()?);
        let key = counted(&mut of)?;
        // An old version of the format has only the lower byte of the key's version.
        let long = of.bytes().map_or(0, u32::from_be_bytes);
        let version = if long == 0 { short.into() } else { long };
        let service = realm.and_then(|realm| name.map(|name| Principal { realm, name }));
        let Some(service) = service.ok().filter(Principal::is_nfs) else {
            self.left_out.push(LeftOut::Service);
            return Ok(());
        };
        let Some(etype) = Etype::of(kind.into()) else {
            self.left_out.push(LeftOut::Kind(kind));
            return Ok(());
        };
        self.keys.push(ServiceKey {
            service,
            version,
            key: Key::new(etype, key.rest()).ok_or(NoKeytab)?,
        });
        Ok(())
    }
}

/// Bytes with their length before them.
fn counted<'a>(of: &mut Reader<'a>) -> Result<Reader<'a>, Wrong> {
    let length = u16::from_be_bytes(of.bytes()?);
    of.take(length.into()).map(Reader::new)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn entry(parts: &[&str], kind: u16, key: &[u8], version: &[u8]) -> Vec<u8> {
        let counted = |bytes: &[u8]| {
            let length = u16::try_from(bytes.len()).unwrap().to_be_bytes();
            [&length[..], bytes].concat()
        };
        let mut of = u16::try_from(parts.len()).unwrap().to_be_bytes().to_vec();
        of.extend(counted(b"EXAMPLE.ORG"));
        for part in parts {
            of.extend(counted(part.as_bytes()));
        }
        of.extend([0, 0, 0, 1, 0x65, 0, 0, 0, 3]);
        of.extend(kind.to_be_bytes());
        of.extend(counted(key));
        of.extend(version);
        let length = i32::try_from(of.len()).unwrap().to_be_bytes();
        [&length[..], &of].concat()
    }

    #[test]
    fn the_keys_that_can_be_used_are_taken() {
        let nfs = ["nfs", "node-1.example.org"];
        let mut removed = entry(&nfs, 18, &[9; 32], &[]);
        let length = i32::from_be_bytes(removed[..4].try_into().unwrap());
        removed[..4].copy_from_slice(&(-length).to_be_bytes());
        let file = [
            vec![5, 2],
            entry(&nfs, 18, &[1; 32], &[]),
            removed,
            entry(&nfs, 23, &[2; 16], &[]),
            entry(&["mallory"], 18, &[4; 32], &[]),
            entry(&["host", "node-1.example.org"], 18, &[5; 32], &[]),
            entry(&["nfs", "a/b"], 18, &[6; 32], &[]),
            entry(&[], 18, &[7; 32], &[]),
            entry(&nfs, 19, &[3; 16], &[0, 0, 1, 4]),
        ]
        .concat();
        let read = Keytab::read(&file).unwrap();
        let [kind, service] = [LeftOut::Kind(23), LeftOut::Service];
        // A FIPS build leaves out the kind with SHA-1 as well.
        if kiseki_crypto::approved::FIPS {
            let sha1 = LeftOut::Kind(18);
            assert_eq!(
                read.left_out,
                [sha1, kind, service, service, service, service]
            );
            let keys: Vec<_> = read.keys.iter().map(|k| k.key.etype()).collect();
            assert_eq!(keys, [Etype::Aes128Sha256]);
            return;
        }
        assert_eq!(read.left_out, [kind, service, service, service, service]);
        let keys: Vec<_> = read
            .keys
            .iter()
            .map(|k| (k.key.etype(), k.version))
            .collect();
        assert_eq!(keys, [(Etype::Aes256Sha1, 3), (Etype::Aes128Sha256, 260)]);
        assert_eq!(read.keys[0].service.realm, "EXAMPLE.ORG");
        assert_eq!(read.keys[1].service.name, nfs);
        for cut in 0..file.len() {
            // It may end between two entries.
            if let Ok(short) = Keytab::read(&file[..cut]) {
                assert!(short.keys.len() < 2, "{cut}");
            }
        }
    }

    #[test]
    fn what_is_no_keytab_is_refused() {
        let nfs = ["nfs", "a"];
        for (why, first, entry) in [
            ("an old form", [5, 1], entry(&nfs, 18, &[1; 32], &[])),
            ("a short key", [5, 2], entry(&nfs, 20, &[1; 16], &[])),
        ] {
            let file = [&first[..], &entry].concat();
            assert_eq!(Keytab::read(&file).err(), Some(NoKeytab), "{why}");
        }
        assert!(Keytab::read(b"").is_err());
    }

    proptest! {
        #[test]
        fn nothing_that_comes_ends_the_program(rest: Vec<u8>) {
            let _ = Keytab::read(&[&[5, 2][..], &rest].concat());
        }
    }
}
