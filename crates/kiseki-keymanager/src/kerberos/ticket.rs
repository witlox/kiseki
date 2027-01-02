//! Taking a ticket (RFC 4120 §3.2.3, RFC 4121 §4.1): who shows it, and a context with them.

use zeroize::Zeroizing;

use super::context::Context;
use super::der::{
    application, field, put, put_number, Reader, INTEGER, OCTETS, OID, SEQUENCE, TEXT, TIME,
};
use super::etype::{Etype, Key, Wrong};

/// `1.2.840.113554.1.2.2`
pub(crate) const KERBEROS: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x12, 1, 2, 2];
pub(crate) const AP_REQ: [u8; 2] = [1, 0];
pub(crate) const AP_REP: [u8; 2] = [2, 0];

/// The uses of the keys (RFC 4120 §7.5.1).
pub(crate) const OF_TICKET: u32 = 2;
pub(crate) const OF_AUTHENTICATOR: u32 = 11;
pub(crate) const OF_ANSWER: u32 = 12;

/// Flags of a ticket, counted from the first bit (RFC 4120 §5.3, RFC 8062 §3).
const INVALID: u32 = 1 << (31 - 7);
const ANONYMOUS: u32 = 1 << (31 - 16);

/// The checksum in which GSS-API has its flags (RFC 4121 §4.1.1).
pub(crate) const GSS_FLAGS: i64 = 0x8003;
pub(crate) const MUTUAL: u32 = 2;
/// What a server may leave unread (RFC 4120 §5.2.6.1). Anything else limits the ticket.
const IF_RELEVANT: i64 = 1;

/// How far the clocks of the client and of this node may be apart, in seconds.
pub const CLOCKS: u64 = 300;
/// How long a context counts at most after the KDC gave or renewed the ticket (I-Acc9).
pub const LIFE: u64 = 12 * 3600;
/// Tickets of Active Directory have the groups of who shows them, and can be of 48 KiB.
const MAX_TOKEN: usize = 64 * 1024;
/// Parts of a name. All that are in use have one or two.
const MAX_PARTS: usize = 8;
/// How far those of the KDC and of this node may be apart when a ticket ends (A-Acc3).
const AT_THE_END: u64 = 5;

/// Somebody or a service, in a realm.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Principal {
    /// The realm.
    pub realm: String,
    /// The parts of the name.
    pub name: Vec<String>,
}

impl std::fmt::Debug for Principal {
    /// Who somebody is is a tenant's (I-Acc8).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Principal")
    }
}

impl Principal {
    /// The name as text, without the realm. Two names never have the same: see [`text`].
    #[must_use]
    pub fn unqualified(&self) -> String {
        self.name.join("/")
    }

    /// Whether tickets for it are for this server: `nfs/<name>`. Any key opens the tickets that
    /// were made with it, whoever they name. If that of another principal were taken, who knows
    /// the password of a user could be anybody.
    pub(crate) fn is_nfs(&self) -> bool {
        matches!(&self.name[..], [service, _] if service == "nfs")
    }

    fn read(realm: Reader<'_>, mut name: Reader<'_>) -> Result<Self, Wrong> {
        let realm = text(realm)?;
        // The kind of the name says nothing that counts (RFC 4120 §6.2).
        name.number_in(0)?;
        let mut parts = name.in_field(1, SEQUENCE)?;
        name.end()?;
        let mut of = Vec::new();
        while !parts.is_empty() {
            if of.len() == MAX_PARTS {
                return Err(Wrong);
            }
            of.push(text(parts.get(TEXT)?)?);
        }
        (!of.is_empty())
            .then_some(Self { realm, name: of })
            .ok_or(Wrong)
    }
}

/// A part of a name, or a realm. One with a sign that has a meaning in the text of a whole
/// name is refused, so that no two names look the same.
pub(crate) fn text(of: Reader<'_>) -> Result<String, Wrong> {
    let text = std::str::from_utf8(of.rest()).map_err(|_| Wrong)?;
    let bad = |c: char| c.is_control() || matches!(c, '/' | '@' | '\\');
    if text.is_empty() || text.len() > 255 || text.chars().any(bad) {
        return Err(Wrong);
    }
    Ok(text.to_owned())
}

/// The long-term key of a service.
#[derive(Clone, Debug)]
pub struct ServiceKey {
    /// Whose it is.
    pub service: Principal,
    /// Its version at the KDC.
    pub version: u32,
    /// The key.
    pub key: Key,
}

/// Why nobody is let in. It is for the operator's log, so it names nobody.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoContext {
    /// This cannot be read.
    #[error("it is no request of Kerberos that can be read")]
    Unreadable,
    /// The tenant has entered no key for it.
    #[error("there is no key for its service, version and encryption")]
    NoKey,
    /// The key does not open it, or what was in it does not open the rest.
    #[error("it was not made with the key that is here")]
    Forged,
    /// Its realm is another, or others vouched for it on the way.
    #[error("it is of another realm")]
    OtherRealm,
    /// It is not valid yet, or not any more.
    #[error("its ticket is over or has not begun")]
    Over,
    /// The client's clock, or a request that is sent again much later.
    #[error("the client's clock differs too much")]
    Clock,
    /// For somebody without a name, or a ticket that has to be confirmed first.
    #[error("its ticket is anonymous or not valid")]
    NotValid,
    /// It has a limit that this server does not know, or asks for something else.
    #[error("it asks for what is not served")]
    NotServed,
}

impl From<Wrong> for NoContext {
    fn from(_: Wrong) -> Self {
        Self::Unreadable
    }
}

/// Somebody showed a ticket that holds.
#[derive(Debug)]
pub struct Accepted {
    /// Who it is.
    pub client: Principal,
    /// Which of the keys opened the ticket.
    pub by: usize,
    /// When they logged in at the KDC, in seconds since 1970. Not after now.
    pub logged_in: u64,
    /// Until when this counts, which is after now.
    pub until: u64,
    /// The context with them.
    pub context: Context,
    /// What to send to the client. It proves that this is the service. It is empty if the client
    /// did not ask for that.
    pub answer: Vec<u8>,
    /// A digest of the ticket. A client shows it as often as it needs a context.
    pub ticket: [u8; 32],
    /// A digest of what the client showed. A copy of it has the same one.
    pub shown: [u8; 32],
    /// Until when a copy would be taken, and the digest has to be remembered.
    pub shown_until: u64,
}

/// Takes the first token of a client at `now`, in seconds since 1970.
///
/// # Errors
/// Why nobody is let in.
pub fn accept(keys: &[ServiceKey], token: &[u8], now: u64) -> Result<Accepted, NoContext> {
    if token.len() > MAX_TOKEN {
        return Err(NoContext::Unreadable);
    }
    let request = Request::read(token)?;
    let (by, ticket) = request.ticket(keys)?;
    let ticket = Ticket::read(&ticket)?;
    let until = ticket.holds(&keys[by].service.realm, now)?;
    let sealing = ticket.key.sealing(OF_AUTHENTICATOR)?;
    let shown = (request.shown.etype == Some(ticket.key.etype()))
        .then(|| sealing.open(request.shown.text.to_vec()).ok());
    let shown = shown.flatten().ok_or(NoContext::Forged)?;
    let shown = Authenticator::read(&shown)?;
    if shown.client != ticket.client {
        return Err(NoContext::Forged);
    }
    if shown.at.abs_diff(now) > CLOCKS {
        return Err(NoContext::Clock);
    }
    if request.mutual != (shown.flags & MUTUAL != 0) {
        return Err(NoContext::NotServed);
    }
    let theirs = shown.key.as_ref().unwrap_or(&ticket.key);
    // `rpc.gssd` with a libtirpc of today does not ask who the server is, and then takes no key
    // from it. TLS has said it.
    let (context, answer) = if request.mutual {
        // One of this end's own, each time: see [`Context`].
        let key = Key::random(theirs.etype())?;
        let mut first = [0; 4];
        aws_lc_rs::rand::fill(&mut first).map_err(|_| Wrong)?;
        // Room to count: an old client takes one that is large for a negative number.
        let first = u32::from_be_bytes(first) >> 2;
        let answer = answer(&ticket.key, &shown, &key, first)?;
        (Context::accepted(&key, true, first)?, answer)
    } else {
        // Both ends count from the client's number then.
        (Context::accepted(theirs, false, shown.first)?, Vec::new())
    };
    Ok(Accepted {
        ticket: digest(&request.ticket),
        shown: digest(&request.shown),
        shown_until: shown.at + CLOCKS,
        answer,
        context,
        client: ticket.client,
        by,
        logged_in: ticket.logged_in.min(now),
        until,
    })
}

fn digest(of: &Encrypted<'_>) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, of.text);
    let mut out = [0; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// The proof that this end could open the ticket, with the key for the context.
fn answer(key: &Key, shown: &Authenticator, new: &Key, first: u32) -> Result<Vec<u8>, Wrong> {
    let of = |number: u8, inner: &[u8]| put(field(number), &[inner]);
    let number = |n: u8, value: u32| of(n, &put_number(value));
    let subkey = put(
        SEQUENCE,
        &[
            &number(0, new.etype().number().into()),
            &Zeroizing::new(of(1, &Zeroizing::new(put(OCTETS, &[new.bytes()])))),
        ],
    );
    let subkey = Zeroizing::new(subkey);
    let part = put(
        SEQUENCE,
        &[
            &of(0, &shown.time),
            &of(1, &shown.micros),
            &Zeroizing::new(of(2, &subkey)),
            &number(3, first),
        ],
    );
    let part = Zeroizing::new(put(application(27), &[&Zeroizing::new(part)]));
    let sealed = key.sealing(OF_ANSWER)?.seal(&[&part])?;
    let sealed = put(
        SEQUENCE,
        &[
            &number(0, key.etype().number().into()),
            &of(2, &put(OCTETS, &[&sealed])),
        ],
    );
    let answer = put(SEQUENCE, &[&number(0, 5), &number(1, 15), &of(2, &sealed)]);
    let answer = put(application(15), &[&answer]);
    Ok(put(
        application(0),
        &[&put(OID, &[KERBEROS]), &AP_REP, &answer],
    ))
}

/// `EncryptedData`
struct Encrypted<'a> {
    etype: Option<Etype>,
    version: Option<i64>,
    text: &'a [u8],
}

impl<'a> Encrypted<'a> {
    fn read(mut from: Reader<'a>) -> Result<Self, Wrong> {
        let is = Self {
            etype: Etype::of(from.number_in(0)?),
            version: from.maybe_number_in(1)?,
            text: from.in_field(2, OCTETS)?.rest(),
        };
        from.end()?;
        Ok(is)
    }
}

/// `AP-REQ`, as GSS-API wraps it.
struct Request<'a> {
    mutual: bool,
    service: Principal,
    ticket: Encrypted<'a>,
    shown: Encrypted<'a>,
}

impl<'a> Request<'a> {
    fn read(token: &'a [u8]) -> Result<Self, NoContext> {
        let mut token = Reader::new(token).only(application(0))?;
        if token.get(OID)?.rest() != KERBEROS || token.bytes()? != AP_REQ {
            return Err(NoContext::NotServed);
        }
        let mut of = token.only(application(14))?.only(SEQUENCE)?;
        if of.number_in(0)? != 5 || of.number_in(1)? != 14 {
            return Err(NoContext::Unreadable);
        }
        // Bit 1: with the session key of another ticket. Bit 2: the server shows itself.
        let options = of.flags_in(2)?;
        let mut ticket = of.in_field(3, application(1))?.only(SEQUENCE)?;
        let shown = Encrypted::read(of.in_field(4, SEQUENCE)?)?;
        of.end()?;
        if ticket.number_in(0)? != 5 {
            return Err(NoContext::Unreadable);
        }
        let realm = ticket.in_field(1, TEXT)?;
        let service = Principal::read(realm, ticket.in_field(2, SEQUENCE)?)?;
        let part = Encrypted::read(ticket.in_field(3, SEQUENCE)?)?;
        ticket.end()?;
        if options & 1 << 30 != 0 {
            return Err(NoContext::NotServed);
        }
        Ok(Self {
            mutual: options & 1 << 29 != 0,
            service,
            ticket: part,
            shown,
        })
    }

    /// What is in the ticket, and which key opened it.
    fn ticket(&self, keys: &[ServiceKey]) -> Result<(usize, Zeroizing<Vec<u8>>), NoContext> {
        let mut why = NoContext::NoKey;
        for (at, key) in keys.iter().enumerate() {
            let version = self.ticket.version;
            if !key.service.is_nfs()
                || key.service != self.service
                || Some(key.key.etype()) != self.ticket.etype
                || version.is_some_and(|version| version != i64::from(key.version))
            {
                continue;
            }
            why = NoContext::Forged;
            let sealing = key.key.sealing(OF_TICKET)?;
            if let Ok(ticket) = sealing.open(self.ticket.text.to_vec()) {
                return Ok((at, ticket));
            }
        }
        Err(why)
    }
}

/// `EncryptionKey`, of a kind that is taken.
fn key(mut from: Reader<'_>) -> Result<Key, NoContext> {
    let etype = Etype::of(from.number_in(0)?).ok_or(NoContext::NotServed)?;
    let key = Key::new(etype, from.in_field(1, OCTETS)?.rest());
    from.end()?;
    key.ok_or(NoContext::Unreadable)
}

/// `AuthorizationData`: is there anything that this server has to know and does not?
fn unlimited(of: Option<Reader<'_>>) -> Result<(), NoContext> {
    let Some(mut of) = of else { return Ok(()) };
    while !of.is_empty() {
        let mut one = of.get(SEQUENCE)?;
        let kind = one.number_in(0)?;
        one.in_field(1, OCTETS)?;
        one.end()?;
        if kind != IF_RELEVANT {
            return Err(NoContext::NotServed);
        }
    }
    Ok(())
}

/// `EncTicketPart`
struct Ticket {
    flags: u32,
    key: Key,
    client: Principal,
    /// Whether other realms are named that vouched for the client.
    transited: bool,
    logged_in: u64,
    given: u64,
    ends: u64,
}

impl Ticket {
    fn read(text: &[u8]) -> Result<Self, NoContext> {
        let mut of = Reader::new(text).only(application(3))?.only(SEQUENCE)?;
        let flags = of.flags_in(0)?;
        let key = key(of.in_field(1, SEQUENCE)?)?;
        let realm = of.in_field(2, TEXT)?;
        let client = Principal::read(realm, of.in_field(3, SEQUENCE)?)?;
        let mut others = of.in_field(4, SEQUENCE)?;
        others.number_in(0)?;
        let transited = !others.in_field(1, OCTETS)?.is_empty();
        others.end()?;
        let logged_in = of.time_in(5)?;
        let begins = of.maybe_time_in(6)?;
        let ends = of.time_in(7)?;
        of.maybe_time_in(8)?;
        // Where it may be used from: addresses behind which anybody can be. The clients of
        // today ask for none.
        of.maybe_field(9, SEQUENCE)?;
        unlimited(of.maybe_field(10, SEQUENCE)?)?;
        of.end()?;
        Ok(Self {
            flags,
            key,
            client,
            transited,
            logged_in,
            given: begins.unwrap_or(logged_in),
            ends,
        })
    }

    /// Until when it does.
    fn holds(&self, realm: &str, now: u64) -> Result<u64, NoContext> {
        if self.client.realm != realm || self.transited {
            return Err(NoContext::OtherRealm);
        }
        if self.flags & (INVALID | ANONYMOUS) != 0 {
            return Err(NoContext::NotValid);
        }
        let until = (self.ends + AT_THE_END).min(self.given + LIFE);
        if self.given > now + CLOCKS || until <= now {
            return Err(NoContext::Over);
        }
        Ok(until)
    }
}

/// `Authenticator`
struct Authenticator {
    client: Principal,
    /// When it was made: as a number, and as it is written.
    at: u64,
    time: Vec<u8>,
    micros: Vec<u8>,
    flags: u32,
    key: Option<Key>,
    /// The number that the client counts from.
    first: u32,
}

impl Authenticator {
    fn read(text: &[u8]) -> Result<Self, NoContext> {
        let mut of = Reader::new(text).only(application(2))?.only(SEQUENCE)?;
        if of.number_in(0)? != 5 {
            return Err(NoContext::Unreadable);
        }
        let realm = of.in_field(1, TEXT)?;
        let client = Principal::read(realm, of.in_field(2, SEQUENCE)?)?;
        let mut sum = of.in_field(3, SEQUENCE)?;
        if sum.number_in(0)? != GSS_FLAGS {
            return Err(NoContext::NotServed);
        }
        let mut gss = sum.in_field(1, OCTETS)?;
        sum.end()?;
        // The length of the bindings to a channel, they, and the flags. What follows is a
        // ticket of the client's that it hands over: that is not taken up.
        if u32::from_le_bytes(gss.bytes()?) != 16 {
            return Err(NoContext::Unreadable);
        }
        gss.bytes::<16>()?;
        let flags = u32::from_le_bytes(gss.bytes()?);
        let micros = put(INTEGER, &[of.in_field(4, INTEGER)?.rest()]);
        let time = of.in_field(5, TIME)?;
        let subkey = of.maybe_field(6, SEQUENCE)?.map(key).transpose()?;
        // Some clients write a large one as a negative number.
        let [.., a, b, c, d] = of.maybe_number_in(7)?.unwrap_or(0).to_be_bytes();
        unlimited(of.maybe_field(8, SEQUENCE)?)?;
        of.end()?;
        Ok(Self {
            client,
            at: time.time()?,
            time: put(TIME, &[time.rest()]),
            micros,
            flags,
            key: subkey,
            first: u32::from_be_bytes([a, b, c, d]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::etype::tests::hex;
    use super::super::keytab::Keytab;
    use super::super::testing::{principal, service_key, Request as Asks};
    use super::*;

    const NOW: u64 = 1_798_433_940;
    const REALM: &str = "EXAMPLE.ORG";

    fn alice() -> Principal {
        principal("alice", REALM)
    }

    fn nfs() -> Principal {
        principal("nfs/node-1.example.org", REALM)
    }

    const ALL: [Etype; 4] = [
        Etype::Aes128Sha1,
        Etype::Aes256Sha1,
        Etype::Aes128Sha256,
        Etype::Aes256Sha384,
    ];

    /// Those of them that this build takes.
    fn taken() -> impl Iterator<Item = Etype> {
        ALL.into_iter()
            .filter(|kind| Etype::of(kind.number().into()).is_some())
    }

    /// The kind that most sites have, where a FIPS build takes it.
    const USUAL: Etype = if kiseki_crypto::approved::FIPS {
        Etype::Aes256Sha384
    } else {
        Etype::Aes256Sha1
    };

    #[test]
    fn a_ticket_says_who_shows_it_and_makes_a_context() {
        for etype in taken() {
            let keys = [service_key(&nfs(), 2, etype), service_key(&nfs(), 3, etype)];
            let mut asks = Asks::new(&alice(), etype, NOW);
            let own = || Some(Key::random(Etype::Aes256Sha384).unwrap());
            for (subkey, mutual) in [(None, true), (own(), true), (None, false), (own(), false)] {
                let mixed = subkey.is_some();
                asks.subkey = subkey;
                asks.mutual(mutual);
                let token = asks.token(&keys[1]);
                let there = accept(&keys, &token, NOW).unwrap();
                assert_eq!((&there.client, there.by), (&alice(), 1));
                let times = (there.logged_in, there.until, there.shown_until);
                assert_eq!(times, (NOW - 7200, NOW + 3605, NOW + 300));
                assert_eq!(there.answer.is_empty(), !mutual);
                let client = if mutual {
                    asks.answered(&there.answer).unwrap()
                } else {
                    asks.unanswered()
                };
                assert!(there.context.verify(b"a call", &client.sign(b"a call")));
                let signed = there.context.sign(b"done");
                assert!(client.verify(b"done", &signed));
                // Without an answer both ends count from what the client said.
                assert!(mutual || signed[8..16] == 77_u64.to_be_bytes());
                assert_eq!(
                    client.sign(b"").len(),
                    16 + if mixed { 24 } else { etype.mac_length() }
                );

                // A copy says that it is one. If the server gave the key, its context is another.
                let copy = accept(&keys, &token, NOW).unwrap();
                assert_eq!(copy.shown, there.shown);
                let same = copy.context.verify(b"a call", &client.sign(b"a call"));
                assert_eq!(same, !mutual);
                let other = accept(&keys, &asks.token(&keys[1]), NOW).unwrap();
                assert_ne!(other.shown, there.shown);
            }
        }
    }

    type Change = fn(&mut Asks);

    /// Changes one thing at a time.
    fn changed(cases: &[(&str, Change, Option<NoContext>)]) {
        let key = service_key(&nfs(), 2, USUAL);
        for (what, change, why) in cases {
            let mut asks = Asks::new(&alice(), Etype::Aes128Sha256, NOW);
            change(&mut asks);
            let there = accept(std::slice::from_ref(&key), &asks.token(&key), NOW);
            assert_eq!(there.err(), *why, "{what}");
        }
    }

    #[test]
    fn a_ticket_counts_in_its_time() {
        changed(&[
            ("as it is", |_| (), None),
            ("no version is said", |a| a.says_version = false, None),
            ("without a beginning", |a| a.begins = None, None),
            ("its end was just now", |a| a.ends = NOW - 4, None),
            ("a clock 5 min ahead", |a| a.at = NOW + 300, None),
            ("its KDC's clock too", |a| a.begins = Some(NOW + 300), None),
            ("over", |a| a.ends = NOW - 5, Some(NoContext::Over)),
            (
                "not begun",
                |a| a.begins = Some(NOW + 301),
                Some(NoContext::Over),
            ),
            (
                "not begun, by the login",
                |a| (a.begins, a.logged_in) = (None, NOW + 301),
                Some(NoContext::Over),
            ),
            (
                "an old request",
                |a| a.at = NOW - 301,
                Some(NoContext::Clock),
            ),
            (
                "one of tomorrow",
                |a| a.at = NOW + 301,
                Some(NoContext::Clock),
            ),
        ]);
    }

    /// What says until when it counts is after now, so nobody has to ask which is larger.
    #[test]
    fn a_context_ends_with_its_ticket_and_after_12_h() {
        let key = [service_key(&nfs(), 2, USUAL)];
        let until = |change: fn(&mut Asks)| {
            let mut asks = Asks::new(&alice(), Etype::Aes128Sha256, NOW);
            change(&mut asks);
            let there = accept(&key, &asks.token(&key[0]), NOW);
            there.map(|there| {
                assert!(there.logged_in <= NOW && there.until > NOW);
                (there.until - NOW, there.shown_until - NOW)
            })
        };
        assert_eq!(until(|a| a.ends = NOW - 4).unwrap(), (1, 300));
        assert_eq!(until(|a| a.ends = NOW + 86400).unwrap(), (39600, 300));
        assert_eq!(until(|a| a.at = NOW + 200).unwrap(), (3605, 500));
        let ahead = |a: &mut Asks| {
            (a.logged_in, a.begins, a.ends) = (NOW + 300, None, NOW + 86400);
        };
        assert_eq!(until(ahead).unwrap(), (43500, 300));
        assert_eq!(
            until(|a| (a.begins, a.ends) = (Some(NOW - LIFE + 1), NOW + 3600)).unwrap(),
            (1, 300)
        );
        assert_eq!(
            until(|a| (a.begins, a.ends) = (Some(NOW - LIFE), NOW + 3600)),
            Err(NoContext::Over)
        );
    }

    #[test]
    fn a_token_has_a_limit() {
        let key = [service_key(&nfs(), 2, USUAL)];
        let mut asks = Asks::new(&alice(), USUAL, NOW);
        let refused = |asks: &Asks| accept(&key, &asks.token(&key[0]), NOW).err();
        asks.transited = Vec::new();
        asks.filling = 60_000;
        assert_eq!(refused(&asks), None);
        asks.filling = 66_000;
        assert_eq!(refused(&asks), Some(NoContext::Unreadable));
        asks.filling = 0;
        for (parts, why) in [(8, None), (9, Some(NoContext::Unreadable))] {
            asks.client.name = vec!["a".into(); parts];
            asks.shown_by = asks.client.clone();
            assert_eq!(refused(&asks), why, "{parts}");
        }
        assert_eq!(
            accept(&key, &vec![0; MAX_TOKEN + 1], NOW).err(),
            Some(NoContext::Unreadable)
        );
        // Nothing may come after it.
        let mut longer = asks.token(&key[0]);
        longer.push(0);
        assert_eq!(
            accept(&key, &longer, NOW).err(),
            Some(NoContext::Unreadable)
        );
    }

    /// A keytab can have the key of a user, who knows it.
    #[test]
    fn only_a_key_of_nfs_vouches_for_somebody() {
        for service in ["mallory", "host/node-1.example.org", "nfs", "nfs/a/b"] {
            let key = [service_key(&principal(service, REALM), 2, USUAL)];
            let asks = Asks::new(&alice(), USUAL, NOW);
            let there = accept(&key, &asks.token(&key[0]), NOW);
            assert_eq!(there.err(), Some(NoContext::NoKey), "{service}");
        }
    }

    #[test]
    fn a_ticket_that_does_not_hold_is_refused() {
        changed(&[
            ("invalid", |a| a.flags = 1 << 24, Some(NoContext::NotValid)),
            (
                "anonymous",
                |a| a.flags = 1 << 15,
                Some(NoContext::NotValid),
            ),
            ("forwardable and renewable", |a| a.flags = 0x4080_0000, None),
            (
                "shown by somebody else",
                |a| a.shown_by = principal("bob", REALM),
                Some(NoContext::Forged),
            ),
            (
                "shown by one of the same name",
                |a| a.shown_by = principal("alice", "OTHER.ORG"),
                Some(NoContext::Forged),
            ),
            (
                "of another realm",
                |a| {
                    a.client = principal("alice", "OTHER.ORG");
                    a.shown_by = a.client.clone();
                },
                Some(NoContext::OtherRealm),
            ),
            (
                "through another realm",
                |a| a.transited = b"OTHER.ORG".to_vec(),
                Some(NoContext::OtherRealm),
            ),
            (
                "limits nobody knows",
                |a| a.limits = vec![1, 4],
                Some(NoContext::NotServed),
            ),
            (
                "limits of the request",
                |a| a.shown_limits = vec![8],
                Some(NoContext::NotServed),
            ),
            ("no limits", |a| a.limits = vec![], None),
            (
                "the server is to show itself in GSS-API alone",
                |a| a.options = 0,
                Some(NoContext::NotServed),
            ),
            (
                "the server is to show itself in Kerberos alone",
                |a| a.wants = 0,
                Some(NoContext::NotServed),
            ),
            (
                "with another ticket's key",
                |a| a.options |= 1 << 30,
                Some(NoContext::NotServed),
            ),
            (
                "not from GSS-API",
                |a| a.checksum = 16,
                Some(NoContext::NotServed),
            ),
            (
                "a name of two texts",
                |a| {
                    a.client.name = vec!["alice@EXAMPLE.ORG".into()];
                    a.shown_by = a.client.clone();
                },
                Some(NoContext::Unreadable),
            ),
        ]);
    }

    #[test]
    fn only_a_key_of_that_service_and_version_opens_it() {
        let key = service_key(&nfs(), 2, USUAL);
        let asks = Asks::new(&alice(), USUAL, NOW);
        let token = asks.token(&key);
        let with = |change: fn(&mut ServiceKey)| {
            let mut key = key.clone();
            change(&mut key);
            accept(&[key], &token, NOW).err()
        };
        assert_eq!(with(|_| ()), None);
        assert_eq!(with(|k| k.version = 3), Some(NoContext::NoKey));
        assert_eq!(
            with(|k| k.service.name[0] = "host".into()),
            Some(NoContext::NoKey)
        );
        assert_eq!(
            with(|k| k.service.realm = "OTHER.ORG".into()),
            Some(NoContext::NoKey)
        );
        assert_eq!(
            with(|k| k.key = Key::random(Etype::Aes128Sha256).unwrap()),
            Some(NoContext::NoKey)
        );
        assert_eq!(
            with(|k| k.key = Key::random(USUAL).unwrap()),
            Some(NoContext::Forged)
        );
        assert_eq!(accept(&[], &token, NOW).err(), Some(NoContext::NoKey));
    }

    #[test]
    fn what_was_changed_on_the_way_is_refused() {
        let key = service_key(&nfs(), 2, Etype::Aes256Sha384);
        let asks = Asks::new(&alice(), Etype::Aes256Sha384, NOW);
        let token = asks.token(&key);
        let keys = [key];
        for at in 0..token.len() {
            assert!(accept(&keys, &token[..at], NOW).is_err(), "{at}");
            for bit in 0..8 {
                let mut other = token.clone();
                other[at] ^= 1 << bit;
                // The kind of the service's name, and whether the client's options say more.
                if let Ok(there) = accept(&keys, &other, NOW) {
                    assert_eq!(there.client, alice());
                    assert!(asks.answered(&there.answer).is_some(), "{at}");
                }
            }
        }
    }

    /// Made by `tests/mit_kerberos/run.sh`, whose KDC is gone.
    #[test]
    fn tickets_of_mit_kerberos_are_taken() {
        let mut taken_ones = 0;
        for (text, etype) in [
            (
                include_str!("mit/aes256-cts-hmac-sha384-192.txt"),
                Etype::Aes256Sha384,
            ),
            (
                include_str!("mit/aes128-cts-hmac-sha256-128.txt"),
                Etype::Aes128Sha256,
            ),
            (
                include_str!("mit/aes256-cts-hmac-sha1-96.txt"),
                Etype::Aes256Sha1,
            ),
            (
                include_str!("mit/aes128-cts-hmac-sha1-96.txt"),
                Etype::Aes128Sha1,
            ),
            // As `rpc.gssd` asks, that wants nothing of the server.
            (include_str!("mit/no-answer.txt"), Etype::Aes256Sha384),
            // Of a KDC that gives out SHA-2 for the session too (`FIPS=1`).
            (
                include_str!("mit/sha2-only-aes256.txt"),
                Etype::Aes256Sha384,
            ),
            (
                include_str!("mit/sha2-only-aes128.txt"),
                Etype::Aes128Sha256,
            ),
        ] {
            let mut lines = text.lines();
            let at: u64 = lines.next().unwrap().parse().unwrap();
            let mut bytes = || hex(lines.next().unwrap());
            let keytab = Keytab::read(&bytes()).unwrap();
            if !taken().any(|kind| kind == etype) {
                assert!(keytab.keys.is_empty());
                continue;
            }
            assert_eq!(keytab.keys[0].key.etype(), etype);
            let token = bytes();
            let there = match accept(&keytab.keys, &token, at) {
                // The other KDC gave out keys of the session with SHA-1, whatever the service's key was.
                Err(NoContext::NotServed) if kiseki_crypto::approved::FIPS => continue,
                there => there.unwrap(),
            };
            assert_eq!(there.client, alice());
            assert!(there.logged_in <= at && there.until > at + 3600);
            let late = accept(&keytab.keys, &token, at + CLOCKS + 1);
            assert_eq!(late.err(), Some(NoContext::Clock));
            taken_ones += 1;
        }
        let all = if kiseki_crypto::approved::FIPS { 2 } else { 7 };
        assert_eq!(taken_ones, all);
    }

    #[test]
    fn a_log_gets_no_names() {
        let shown = format!("{:?}", service_key(&nfs(), 2, USUAL));
        assert!(!shown.contains("nfs") && !shown.contains(REALM), "{shown}");
    }
}
