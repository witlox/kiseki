//! What a tenant's admin says of its Kerberos realms, and the keys of its services there
//! (ADR-059 D3, step 9).
//!
//! A realm belongs to a provider, so that one person is one identity, whether they come
//! with a token or with a ticket. Nothing here reads a ticket.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{is_name, BadProvider, Refused};

/// The claim that names somebody if the admin says no other.
pub const SUBJECT: &str = "sub";
/// Services that a tenant has keys for at most.
pub const MAX_SERVICES: usize = 512;
/// Keys of one service: all four kinds of encryption, before and after a change of keys.
pub const MAX_SERVICE_KEYS: usize = 8;
/// What Linux asks the KDC for a ticket to is `nfs/<the server's name>`.
const NFS: &str = "nfs/";

/// Which text names somebody of a provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Naming {
    /// The claim of a token that has it.
    pub claim: String,
    /// Whose tickets name somebody too.
    pub realm: Option<Realm>,
}

impl Default for Naming {
    fn default() -> Self {
        Self {
            claim: SUBJECT.to_owned(),
            realm: None,
        }
    }
}

/// A Kerberos realm.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Realm {
    /// As its KDC writes it.
    pub name: String,
    /// The subject is `name@REALM`, and not `name`.
    pub in_subject: bool,
    /// The KDC takes `Alice` for `alice`. Then only names in lower-case ASCII count: if one
    /// person had two texts, what is denied to one would not be to the other.
    pub ignores_case: bool,
}

/// What a tenant's realm is is its own affair (`I-Acc8`).
impl std::fmt::Debug for Naming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Naming")
    }
}

impl Naming {
    pub(super) fn check(&self) -> Result<(), BadProvider> {
        if !is_name(&self.claim) {
            return Err(BadProvider::Claims);
        }
        let is_realm = |realm: &Realm| {
            let of_it = |c: char| c.is_ascii_graphic() && !matches!(c, '/' | '@' | '\\');
            is_name(&realm.name) && realm.name.chars().all(of_it)
        };
        let fine = self.realm.as_ref().is_none_or(is_realm);
        fine.then_some(()).ok_or(BadProvider::Realm)
    }

    pub(super) fn len(&self) -> usize {
        self.claim.len() + self.realm.as_ref().map_or(0, |realm| realm.name.len())
    }

    /// Whether `subject` is a text by which a provider with this may name somebody.
    #[must_use]
    pub fn takes(&self, subject: &str) -> bool {
        let Some(realm) = self.realm.as_ref().filter(|realm| realm.ignores_case) else {
            return is_name(subject);
        };
        let name = if realm.in_subject {
            let of_it = subject.strip_suffix(realm.name.as_str());
            of_it.and_then(|name| name.strip_suffix('@'))
        } else {
            Some(subject)
        };
        let lower = |name: &str| name.is_ascii() && !name.bytes().any(|b| b.is_ascii_uppercase());
        is_name(subject) && name.is_some_and(|name| !name.is_empty() && lower(name))
    }

    /// Whom a token with these `claims` names.
    pub(super) fn of_token(&self, claims: &Value) -> Result<String, Refused> {
        let subject = claims.get(&self.claim).and_then(Value::as_str);
        let subject = subject.filter(|subject| self.takes(subject));
        subject.map(str::to_owned).ok_or(Refused::Claim)
    }

    /// Whom a ticket names that the KDC of the realm gave to `name`, a principal without its
    /// realm. `None`: nobody.
    #[must_use]
    pub fn of_ticket(&self, name: &str) -> Option<String> {
        let realm = self.realm.as_ref()?;
        let subject = if realm.in_subject {
            format!("{name}@{}", realm.name)
        } else {
            name.to_owned()
        };
        self.takes(&subject).then_some(subject)
    }
}

/// A key that the KDC seals tickets with. Whoever has it can make a ticket for anybody.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub Zeroizing<Vec<u8>>);

impl From<&[u8]> for Secret {
    fn from(key: &[u8]) -> Self {
        Self(Zeroizing::new(key.to_vec()))
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret")
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        self.0.as_slice().serialize(to)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        Vec::deserialize(from).map(|key| Self(Zeroizing::new(key)))
    }
}

/// A key as a keytab has it.
#[derive(Clone, PartialEq, Eq)]
pub struct NewKey {
    /// The service: a principal without its realm.
    pub service: String,
    /// The realm.
    pub realm: String,
    /// The KDC's number for it.
    pub version: u32,
    /// The number of its kind of encryption.
    pub kind: u16,
    /// The key.
    pub secret: Secret,
}

impl std::fmt::Debug for NewKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NewKey")
    }
}

/// A key of a service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceKey {
    /// Ours. What it vouched for ends when the key is removed, also if it comes back.
    pub number: u64,
    /// See [`NewKey::version`].
    pub version: u32,
    /// See [`NewKey::kind`].
    pub kind: u16,
    /// The key.
    pub secret: Secret,
}

/// A service that people get tickets for, and its keys.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    /// The principal without its realm.
    pub name: String,
    /// The realm.
    pub realm: String,
    /// In the order in which they came.
    pub keys: Vec<ServiceKey>,
}

/// What a tenant's services are called is its own affair (`I-Acc8`).
impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Service({} keys)", self.keys.len())
    }
}

/// The services of a tenant, each under an id that says nothing.
pub type Services = BTreeMap<Uuid, Service>;

/// Adds `new` to `services`. `next` gives the number for one more key.
///
/// # Errors
/// `NotOfTheRealm`, `NotNfs`, `TooManyServiceKeys`, `NoServiceKey`. Some of them may have been
/// added then.
pub(super) fn add(
    services: &mut Services,
    realm: &str,
    new: Vec<NewKey>,
    mut next: impl FnMut() -> u64,
) -> Result<(), BadProvider> {
    if new.is_empty() {
        return Err(BadProvider::NoServiceKey);
    }
    for key in new {
        if key.realm != realm {
            return Err(BadProvider::NotOfTheRealm);
        }
        let host = key.service.strip_prefix(NFS);
        if !host.is_some_and(|host| is_name(host) && !host.contains('/')) {
            return Err(BadProvider::NotNfs);
        }
        let is_it = |of: &&mut Service| of.name == key.service && of.realm == realm;
        let of = if let Some(of) = services.values_mut().find(is_it) {
            of
        } else {
            if services.len() == MAX_SERVICES {
                return Err(BadProvider::TooManyServiceKeys);
            }
            services.entry(Uuid::new_v4()).or_insert(Service {
                name: key.service,
                realm: key.realm,
                keys: Vec::new(),
            })
        };
        let (version, kind, secret) = (key.version, key.kind, key.secret);
        let same = |k: &ServiceKey| k.version == version && k.kind == kind && k.secret == secret;
        if of.keys.iter().any(same) {
            continue;
        }
        if of.keys.len() == MAX_SERVICE_KEYS {
            return Err(BadProvider::TooManyServiceKeys);
        }
        of.keys.push(ServiceKey {
            number: next(),
            version,
            kind,
            secret,
        });
    }
    Ok(())
}

/// Takes away the keys of `service` in `realm`: those of `version`, or all.
///
/// # Errors
/// `NoServiceKey`: there is none.
pub(super) fn take_away(
    services: &mut Services,
    realm: &str,
    service: &str,
    version: Option<u32>,
) -> Result<(), BadProvider> {
    let mut found = false;
    services.retain(|_, of| {
        if of.name == service && of.realm == realm {
            let before = of.keys.len();
            of.keys
                .retain(|key| version.is_some_and(|version| version != key.version));
            found |= of.keys.len() < before;
        }
        !of.keys.is_empty()
    });
    found.then_some(()).ok_or(BadProvider::NoServiceKey)
}

#[cfg(test)]
mod tests;
