//! A KDC and a client, for tests: whoever has the key of a service can make tickets for it.

#![allow(clippy::expect_used, clippy::missing_panics_doc)]

use super::context::Context;
use super::der::{
    application, field, put, put_number, Reader, BIT_STRING, OCTETS, OID, SEQUENCE, TEXT, TIME,
};
use super::etype::{Etype, Key};
use super::ticket::{Principal, ServiceKey, AP_REP, AP_REQ, GSS_FLAGS, KERBEROS};
use super::ticket::{MUTUAL, OF_ANSWER, OF_AUTHENTICATOR, OF_TICKET};

/// `name` in `realm`.
#[must_use]
pub fn principal(name: &str, realm: &str) -> Principal {
    Principal {
        realm: realm.to_owned(),
        name: name.split('/').map(str::to_owned).collect(),
    }
}

/// A key of `service` that nobody else has.
#[must_use]
pub fn service_key(service: &Principal, version: u32, etype: Etype) -> ServiceKey {
    ServiceKey {
        service: service.clone(),
        version,
        key: Key::random(etype).expect("randomness"),
    }
}

/// `keys` as the file that the tools of a KDC write.
#[must_use]
pub fn keytab(keys: &[ServiceKey]) -> Vec<u8> {
    let counted = |bytes: &[u8]| {
        let length = u16::try_from(bytes.len()).expect("short");
        [&length.to_be_bytes()[..], bytes].concat()
    };
    let mut file = vec![5, 2];
    for of in keys {
        let parts = u16::try_from(of.service.name.len()).expect("few");
        let mut entry = parts.to_be_bytes().to_vec();
        entry.extend(counted(of.service.realm.as_bytes()));
        for part in &of.service.name {
            entry.extend(counted(part.as_bytes()));
        }
        // The kind of the name, a time, and the version that the end repeats.
        entry.extend([0, 0, 0, 1, 0, 0, 0, 0, 0, 0, of.key.etype().number()]);
        entry.extend(counted(of.key.bytes()));
        entry.extend(of.version.to_be_bytes());
        let length = u32::try_from(entry.len()).expect("short");
        file.extend(length.to_be_bytes());
        file.extend(entry);
    }
    file
}

/// A client's first token, and all that is in it. [`Request::new`] makes a good one.
#[derive(Clone)]
pub struct Request {
    /// Who has the ticket.
    pub client: Principal,
    /// Who says that they show it.
    pub shown_by: Principal,
    /// The key between the client and the service.
    pub session: Key,
    /// A key that the client proposes.
    pub subkey: Option<Key>,
    /// The ticket's flags.
    pub flags: u32,
    /// The options of the request: that the server shows itself.
    pub options: u32,
    /// What the client wants of GSS-API.
    pub wants: u32,
    /// The kind of the checksum.
    pub checksum: u32,
    /// The realms that the ticket went through.
    pub transited: Vec<u8>,
    /// When the client logged in.
    pub logged_in: u64,
    /// When the ticket begins.
    pub begins: Option<u64>,
    /// When it is over.
    pub ends: u64,
    /// The kinds of what limits the ticket.
    pub limits: Vec<u32>,
    /// The same of the request.
    pub shown_limits: Vec<u32>,
    /// The client's clock.
    pub at: u64,
    /// Whether the version of the service's key is said.
    pub says_version: bool,
    /// Bytes more of what limits the ticket, as the groups of a user are.
    pub filling: usize,
}

impl Request {
    /// What `client` sends at `now`, with a ticket that is an hour old.
    #[must_use]
    pub fn new(client: &Principal, etype: Etype, now: u64) -> Self {
        Self {
            client: client.clone(),
            shown_by: client.clone(),
            session: Key::random(etype).expect("randomness"),
            subkey: None,
            flags: 0,
            options: 1 << 29,
            wants: MUTUAL,
            checksum: u32::try_from(GSS_FLAGS).expect("positive"),
            transited: Vec::new(),
            logged_in: now - 7200,
            begins: Some(now - 3600),
            ends: now + 3600,
            limits: vec![1],
            shown_limits: Vec::new(),
            at: now,
            says_version: true,
            filling: 0,
        }
    }

    /// Whether the client wants the server to show itself.
    pub fn mutual(&mut self, wants: bool) {
        (self.options, self.wants) = if wants { (1 << 29, MUTUAL) } else { (0, 0) };
    }

    /// The context of a client that does not want that: it is there at once.
    #[must_use]
    pub fn unanswered(&self) -> Client {
        let key = self.subkey.as_ref().unwrap_or(&self.session);
        Client(Context::asked_for(key, false).expect("a key"))
    }

    /// The token, with a ticket for `service`.
    #[must_use]
    pub fn token(&self, service: &ServiceKey) -> Vec<u8> {
        self.with_ticket(service, &self.ticket(service))
    }

    /// What the KDC gives the client for `service`, who shows it as often as it needs a context.
    #[must_use]
    pub fn ticket(&self, service: &ServiceKey) -> Vec<u8> {
        let ticket = sequence(&[
            &in_field(0, &flags(self.flags)),
            &in_field(1, &key(&self.session)),
            &in_field(2, &put(TEXT, &[self.client.realm.as_bytes()])),
            &in_field(3, &name(&self.client)),
            &in_field(
                4,
                &sequence(&[
                    &number(0, 1),
                    &in_field(1, &put(OCTETS, &[&self.transited])),
                ]),
            ),
            &in_field(5, &time(self.logged_in)),
            &self
                .begins
                .map_or_else(Vec::new, |at| in_field(6, &time(at))),
            &in_field(7, &time(self.ends)),
            &limits(10, &self.limits, self.filling),
        ]);
        let version = self.says_version.then_some(service.version);
        sealed(
            &service.key,
            OF_TICKET,
            version,
            &put(application(3), &[&ticket]),
        )
    }

    /// The token, with that `ticket`.
    #[must_use]
    pub fn with_ticket(&self, service: &ServiceKey, ticket: &[u8]) -> Vec<u8> {
        let ticket = sequence(&[
            &number(0, 5),
            &in_field(1, &put(TEXT, &[service.service.realm.as_bytes()])),
            &in_field(2, &name(&service.service)),
            &in_field(3, ticket),
        ]);
        let gss = [
            &16_u32.to_le_bytes()[..],
            &[0; 16],
            &self.wants.to_le_bytes(),
        ]
        .concat();
        let sum = sequence(&[
            &number(0, self.checksum),
            &in_field(1, &put(OCTETS, &[&gss])),
        ]);
        let shown = sequence(&[
            &number(0, 5),
            &in_field(1, &put(TEXT, &[self.shown_by.realm.as_bytes()])),
            &in_field(2, &name(&self.shown_by)),
            &in_field(3, &sum),
            &number(4, 654_321),
            &in_field(5, &time(self.at)),
            &self
                .subkey
                .as_ref()
                .map_or_else(Vec::new, |k| in_field(6, &key(k))),
            &number(7, 77),
            &limits(8, &self.shown_limits, 0),
        ]);
        let shown = put(application(2), &[&shown]);
        let request = sequence(&[
            &number(0, 5),
            &number(1, 14),
            &in_field(2, &flags(self.options)),
            &in_field(3, &put(application(1), &[&ticket])),
            &in_field(4, &sealed(&self.session, OF_AUTHENTICATOR, None, &shown)),
        ]);
        let request = put(application(14), &[&request]);
        put(application(0), &[&put(OID, &[KERBEROS]), &AP_REQ, &request])
    }

    /// The context that the server's `answer` makes, if it proves who the server is.
    #[must_use]
    pub fn answered(&self, answer: &[u8]) -> Option<Client> {
        let mut of = Reader::new(answer).only(application(0)).ok()?;
        assert_eq!(of.get(OID).ok()?.rest(), KERBEROS);
        assert_eq!(of.bytes().ok()?, AP_REP);
        let mut of = of.only(application(15)).ok()?.only(SEQUENCE).ok()?;
        assert_eq!((of.number_in(0), of.number_in(1)), (Ok(5), Ok(15)));
        let mut sealed = of.in_field(2, SEQUENCE).ok()?;
        of.end().ok()?;
        assert_eq!(
            sealed.number_in(0),
            Ok(self.session.etype().number().into())
        );
        let text = sealed.in_field(2, OCTETS).ok()?.rest();
        let part = self
            .session
            .sealing(OF_ANSWER)
            .ok()?
            .open(text.to_vec())
            .ok()?;
        let mut of = Reader::new(&part)
            .only(application(27))
            .ok()?
            .only(SEQUENCE)
            .ok()?;
        // The client's time, as it wrote it.
        assert_eq!(of.time_in(0), Ok(self.at));
        assert_eq!(of.number_in(1), Ok(654_321));
        let mut key = of.in_field(2, SEQUENCE).ok()?;
        let etype = Etype::of(key.number_in(0).ok()?)?;
        let key = Key::new(etype, key.in_field(1, OCTETS).ok()?.rest())?;
        of.number_in(3).ok()?;
        of.end().ok()?;
        Some(Client::new(&key))
    }
}

/// The client's end of a context.
pub struct Client(Context);

impl Client {
    /// With the key that the server gave.
    #[must_use]
    pub fn new(key: &Key) -> Self {
        Self(Context::asked_for(key, true).expect("a key"))
    }

    /// Its signature of `message`.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0.sign(message)
    }

    /// Whether `token` is the server's signature.
    #[must_use]
    pub fn verify(&self, message: &[u8], token: &[u8]) -> bool {
        self.0.verify(message, token)
    }

    /// `message` for the server alone.
    #[must_use]
    pub fn seal(&self, message: &[u8]) -> Vec<u8> {
        self.0.seal(message).expect("randomness")
    }

    /// What the server sealed.
    #[must_use]
    pub fn open(&self, token: &[u8]) -> Option<Vec<u8>> {
        self.0.open(token).map(|plain| plain.to_vec())
    }
}

fn sequence(parts: &[&[u8]]) -> Vec<u8> {
    put(SEQUENCE, parts)
}

fn in_field(number: u8, inner: &[u8]) -> Vec<u8> {
    put(field(number), &[inner])
}

fn number(field: u8, value: u32) -> Vec<u8> {
    in_field(field, &put_number(value))
}

fn flags(bits: u32) -> Vec<u8> {
    put(BIT_STRING, &[&[0], &bits.to_be_bytes()])
}

fn key(of: &Key) -> Vec<u8> {
    let etype = number(0, of.etype().number().into());
    sequence(&[&etype, &in_field(1, &put(OCTETS, &[of.bytes()]))])
}

fn name(of: &Principal) -> Vec<u8> {
    let parts: Vec<_> = of
        .name
        .iter()
        .map(|part| put(TEXT, &[part.as_bytes()]))
        .collect();
    let parts = in_field(1, &sequence(&[&parts.concat()]));
    sequence(&[&number(0, 1), &parts])
}

fn limits(at: u8, kinds: &[u32], filling: usize) -> Vec<u8> {
    let what = put(OCTETS, &[b"?", &vec![0; filling]]);
    let one = |kind: &u32| sequence(&[&number(0, *kind), &in_field(1, &what)]);
    let all: Vec<_> = kinds.iter().map(one).collect();
    if all.is_empty() {
        return all.concat();
    }
    in_field(at, &sequence(&[&all.concat()]))
}

fn sealed(with: &Key, usage: u32, version: Option<u32>, text: &[u8]) -> Vec<u8> {
    let text = with
        .sealing(usage)
        .and_then(|sealing| sealing.seal(&[text]));
    sequence(&[
        &number(0, with.etype().number().into()),
        &version.map_or_else(Vec::new, |version| number(1, version)),
        &in_field(2, &put(OCTETS, &[&text.expect("randomness")])),
    ])
}

fn time(at: u64) -> Vec<u8> {
    let (mut days, rest) = (at / 86400, at % 86400);
    let leap = |y: u64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let mut year = 1970;
    while days >= 365 + u64::from(leap(year)) {
        days -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for long in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if days < long {
            break;
        }
        days -= long;
        month += 1;
    }
    let (hour, minute, second) = (rest / 3600, rest / 60 % 60, rest % 60);
    let text = format!(
        "{year:04}{month:02}{:02}{hour:02}{minute:02}{second:02}Z",
        days + 1
    );
    put(TIME, &[text.as_bytes()])
}
