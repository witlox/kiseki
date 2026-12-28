//! A client that calls in a context of `RPCSEC_GSS`, byte by byte as RFC 2203 has it. The
//! cipher is a toy; that of Kerberos has its tests where it is.
#![allow(dead_code)] // Each test uses a part of it

use aws_lc_rs::digest::{digest, SHA256};

pub const NFS: u32 = 100_003;
/// `rpc_gss_service_t`
pub const HEADER: u32 = 1;
pub const SIGNED: u32 = 2;
pub const SEALED: u32 = 3;

/// One end of a context.
#[derive(Clone)]
pub struct Toy {
    pub key: u8,
    pub server: bool,
}

impl Toy {
    fn mac(&self, server: bool, text: &[u8]) -> Vec<u8> {
        let of = [&[self.key, u8::from(server)], text].concat();
        digest(&SHA256, &of).as_ref()[..12].to_vec()
    }

    pub fn sign(&self, text: &[u8]) -> Vec<u8> {
        self.mac(self.server, text)
    }

    pub fn is_signed(&self, text: &[u8], signature: &[u8]) -> bool {
        self.mac(!self.server, text) == signature
    }

    fn hidden(&self, text: &[u8]) -> Vec<u8> {
        text.iter().map(|byte| byte ^ self.key).collect()
    }

    pub fn seal(&self, text: &[u8]) -> Vec<u8> {
        [self.sign(text), self.hidden(text)].concat()
    }

    pub fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        let (signature, text) = sealed.split_at_checked(12)?;
        let text = self.hidden(text);
        self.is_signed(&text, signature).then_some(text)
    }
}

pub fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

pub fn opaque(bytes: &[u8]) -> Vec<u8> {
    let length = u32::try_from(bytes.len()).unwrap();
    let filling = vec![0; (4 - bytes.len() % 4) % 4];
    [&length.to_be_bytes()[..], bytes, &filling].concat()
}

/// Reads what [`words`] and [`opaque`] write.
pub struct Reads<'a>(pub &'a [u8]);

impl<'a> Reads<'a> {
    pub fn word(&mut self) -> u32 {
        let (word, rest) = self.0.split_at(4);
        self.0 = rest;
        u32::from_be_bytes(word.try_into().unwrap())
    }

    pub fn opaque(&mut self) -> &'a [u8] {
        let length = self.word() as usize;
        let (bytes, rest) = self.0.split_at(length);
        self.0 = &rest[(4 - length % 4) % 4..];
        bytes
    }
}

fn credential([what, number, service]: [u32; 3], handle: &[u8]) -> Vec<u8> {
    let body = [words(&[1, what, number, service]), opaque(handle)].concat();
    [words(&[6]), opaque(&body)].concat()
}

/// The call that makes a context with `token`.
pub fn begins(xid: u32, token: &[u8]) -> Vec<u8> {
    [
        words(&[xid, 0, 2, NFS, 4, 0]),
        credential([1, 0, 1], &[]),
        words(&[0, 0]),
        opaque(token),
    ]
    .concat()
}

/// What the server says to that.
#[derive(Debug, PartialEq, Eq)]
pub struct Begun {
    pub handle: Vec<u8>,
    pub major: u32,
    pub minor: u32,
    pub window: u32,
    pub token: Vec<u8>,
    pub signature: Vec<u8>,
}

pub fn begun(answer: &[u8]) -> Begun {
    let mut r = Reads(answer);
    r.word();
    assert_eq!([r.word(), r.word()], [1, 0], "a reply, and accepted");
    let flavor = r.word();
    let signature = r.opaque().to_vec();
    assert_eq!(flavor == 6, !signature.is_empty());
    assert_eq!(r.word(), 0, "it went well");
    let begun = Begun {
        handle: r.opaque().to_vec(),
        major: r.word(),
        minor: r.word(),
        window: r.word(),
        token: r.opaque().to_vec(),
        signature,
    };
    assert_eq!(r.0, [0_u8; 0]);
    begun
}

/// The client's end of a context.
#[derive(Clone)]
pub struct Client {
    pub toy: Toy,
    pub handle: Vec<u8>,
    /// Of the last call.
    pub number: u32,
}

/// What came back.
#[derive(Debug, PartialEq, Eq)]
pub enum Said {
    /// How it went, and the results.
    Answer(u32, Vec<u8>),
    /// `auth_stat`
    Refused(u32),
}

impl Said {
    pub fn results(self) -> Vec<u8> {
        match self {
            Self::Answer(0, results) => results,
            other => panic!("{other:?}"),
        }
    }
}

impl Client {
    pub fn new(key: u8, handle: Vec<u8>) -> Self {
        let server = false;
        Self {
            toy: Toy { key, server },
            handle,
            number: 0,
        }
    }

    /// The next call, of `[program, version, procedure]`.
    pub fn call(&mut self, service: u32, of: [u32; 3], arguments: &[u8]) -> Vec<u8> {
        self.number += 1;
        self.again(service, of, arguments)
    }

    /// One with the number of the last.
    pub fn again(&self, service: u32, of: [u32; 3], arguments: &[u8]) -> Vec<u8> {
        let body = [&self.number.to_be_bytes(), arguments].concat();
        let arguments = match service {
            HEADER => arguments.to_vec(),
            SIGNED => [opaque(&body), opaque(&self.toy.sign(&body))].concat(),
            _ => opaque(&self.toy.seal(&body)),
        };
        self.with([0, self.number, service], of, &arguments)
    }

    /// One that ends the context.
    pub fn ends(&mut self, service: u32) -> Vec<u8> {
        self.number += 1;
        self.with([3, self.number, service], [NFS, 4, 0], &[])
    }

    /// A call with these three words in its credential, whose arguments are as they are.
    pub fn with(&self, says: [u32; 3], of: [u32; 3], arguments: &[u8]) -> Vec<u8> {
        let first = words(&[says[1], 0, 2, of[0], of[1], of[2]]);
        let signed = [first, credential(says, &self.handle)].concat();
        let signature = opaque(&self.toy.sign(&signed));
        [&signed, &words(&[6])[..], &signature, arguments].concat()
    }

    /// What `answer` says to the last call.
    pub fn read(&self, service: u32, answer: &[u8]) -> Said {
        let mut r = Reads(answer);
        assert_eq!([r.word(), r.word()], [self.number, 1], "a reply to it");
        if r.word() == 1 {
            assert_eq!(r.word(), 1, "AUTH_ERROR");
            return Said::Refused(r.word());
        }
        assert_eq!(r.word(), 6, "a signature");
        let number = self.number.to_be_bytes();
        assert!(self.toy.is_signed(&number, r.opaque()));
        let how = r.word();
        if service == HEADER || how != 0 {
            return Said::Answer(how, r.0.to_vec());
        }
        let body = r.opaque();
        let body = if service == SIGNED {
            assert!(self.toy.is_signed(body, r.opaque()));
            body.to_vec()
        } else {
            self.toy.open(body).expect("sealed by the server")
        };
        assert_eq!(r.0, [0_u8; 0]);
        assert_eq!(body[..4], number);
        Said::Answer(0, body[4..].to_vec())
    }
}
