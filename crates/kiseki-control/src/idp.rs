//! What a token of a tenant's own identity provider says of who shows it
//! (`I-Acc1`, ADR-059 D2).
//!
//! The caller names the tenant, from the certificate or the request, and gives that
//! tenant's providers only. A token never says which tenant it is for.

pub mod kerberos;
pub mod providers;
pub mod session;

use aws_lc_rs::encoding::{AsDer, PublicKeyX509Der};
use aws_lc_rs::{digest, signature};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use kiseki_common::rights::{is_provider_url, Identity};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use kerberos::Naming;

/// Clocks of a provider and of a node differ by at most this many seconds (`A-Acc3`).
const CLOCKS_DIFFER_S: u64 = 5;
/// A token that is longer is not looked at.
pub const MAX_TOKEN_BYTES: usize = 8 * 1024;
/// A subject, a group and the other names of a provider are at most this long.
const MAX_NAME_BYTES: usize = 255;
/// Claims that must have a value, for one provider.
const MAX_CONDITIONS: usize = 8;
/// Signing keys of one provider.
const MAX_KEYS: usize = 32;
/// A published key set that is longer is not looked at.
pub const MAX_KEY_SET_BYTES: usize = 64 * 1024;

/// A tenant's identity provider, as the tenant's admin entered it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provider {
    /// An `https` URL, which a token names exactly like this.
    pub issuer: String,
    /// Whom a token has to be meant for. Otherwise one that somebody gave to another
    /// service of the provider would work here.
    pub audience: String,
    /// The claim that has the groups.
    pub groups_claim: String,
    /// Groups that begin with this count. Of the others nothing is known here.
    pub group_prefix: String,
    /// Claims, and the value that each must have.
    pub conditions: Vec<(String, String)>,
    /// Which text names somebody.
    pub naming: Naming,
    /// What the provider signs with.
    pub keys: Vec<SigningKey>,
}

impl std::fmt::Debug for Provider {
    /// What a tenant's providers are is its own affair, so no log gets it (`I-Acc8`).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Provider({} keys)", self.keys.len())
    }
}

/// A key that a provider signs with. What it vouched for ends when it is removed, so
/// it has a name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigningKey {
    /// The provider's name for it (`kid`).
    pub id: String,
    /// The key.
    pub public: PublicKey,
}

/// The public half of a signing key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PublicKey {
    /// For RS256: modulus and exponent.
    Rsa {
        /// Without leading zeros.
        modulus: Vec<u8>,
        /// Without leading zeros.
        exponent: Vec<u8>,
    },
    /// For ES256: `0x04`, x and y.
    P256 {
        /// 65 bytes.
        point: Vec<u8>,
    },
}

/// Why a provider, or its keys, cannot be used. Told to the tenant's admin.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BadProvider {
    /// See [`Provider::issuer`].
    #[error("an issuer is an https URL without '#'")]
    Issuer,
    /// Without it, a token for any other service would do.
    #[error("the provider has no audience, or one that is too long")]
    Audience,
    /// No name of a claim, a value without end, or too many.
    #[error("a claim has no name, is too long, or there are more than {MAX_CONDITIONS}")]
    Claims,
    /// Nothing in the set can check a token.
    #[error("there is no RS256 or ES256 signing key with an id in the set")]
    NoKey,
    /// Two keys have one id, or there are too many.
    #[error("two keys have one id, or there are more than {MAX_KEYS}")]
    Keys,
    /// See [`providers::MAX_PROVIDERS`].
    #[error("a tenant has at most {} providers", providers::MAX_PROVIDERS)]
    TooMany,
    /// There is none with that issuer.
    #[error("the tenant has no such provider")]
    Unknown,
    /// One of the keys was taken away, or that cannot be ruled out any more.
    #[error("a key in the set was taken away; say so if it is to come back")]
    TakenAway,
    /// See [`providers::MAX_PROVIDER_BYTES`].
    #[error(
        "a provider has at most {} bytes with its keys",
        providers::MAX_PROVIDER_BYTES
    )]
    TooLarge,
    /// So many keys were taken away that no more can be remembered.
    #[error("too many keys were taken away to go by what the provider publishes; enter its keys")]
    TooManyRemoved,
    /// Not the name of a Kerberos realm.
    #[error("this is no name of a Kerberos realm")]
    Realm,
    /// Then a ticket would name two people.
    #[error("another provider of the tenant has this realm")]
    RealmTaken,
    /// A ticket has no claims, so nobody could say whether the conditions hold.
    #[error("a provider with a Kerberos realm cannot ask for claims with a value")]
    RealmWithConditions,
    /// The names in stored lists would mean other people from now on.
    #[error("whom the provider's names mean would change, also in all lists and policies that are there; say so if that is meant")]
    MeansOthers,
    /// It has no realm.
    #[error("the provider has no Kerberos realm")]
    NoRealm,
    /// Of another realm.
    #[error("the keytab has a key of another realm")]
    NotOfTheRealm,
    /// Of another service.
    #[error("the keytab has a key that is not of nfs/<name>")]
    NotNfs,
    /// There is none.
    #[error("there is no such key of a service")]
    NoServiceKey,
    /// See [`kerberos::MAX_SERVICES`].
    #[error(
        "a tenant has keys of at most {} services, and {} of each; take old ones away",
        kerberos::MAX_SERVICES,
        kerberos::MAX_SERVICE_KEYS
    )]
    TooManyServiceKeys,
    /// Not a key set (RFC 7517).
    #[error("this is no JSON Web Key Set")]
    NotAKeySet,
}

/// Why a token is not taken. For the server: it says nothing that the client does not
/// know, and has nothing of the token in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// Not a signed token, or one that this server does not understand.
    #[error("not a token that can be checked")]
    NotAToken,
    /// The tenant has no such provider.
    #[error("no provider of the tenant issued it")]
    UnknownIssuer,
    /// The provider has no such key here. It may have a new one.
    #[error("its signing key is not known")]
    UnknownKey,
    /// Somebody else signed it, or it was changed.
    #[error("its signature is wrong")]
    Signature,
    /// Its time is over.
    #[error("it has expired")]
    Expired,
    /// The tenant's admin has ended what was issued before.
    #[error("it was issued before the tenant's admin ended all sessions")]
    Ended,
    /// Its time has not come.
    #[error("it is not valid yet")]
    NotYet,
    /// It was given to another service.
    #[error("it is meant for somebody else")]
    Audience,
    /// It lacks something, or does not have the value that the provider's entry asks for.
    #[error("a claim is missing or has another value")]
    Claim,
}

/// What a token that holds says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vouched {
    /// Who shows it.
    pub identity: Identity,
    /// It holds before this second (Unix time).
    pub expires: u64,
    /// When it was issued, if it says so.
    pub issued: Option<u64>,
    /// The id of the key that signed it.
    pub key: String,
}

impl Provider {
    /// Whether this can be a provider, whatever its keys.
    ///
    /// # Errors
    /// See [`BadProvider`].
    pub fn check(&self) -> Result<(), BadProvider> {
        if !is_provider_url(&self.issuer) || self.issuer.len() > MAX_NAME_BYTES {
            return Err(BadProvider::Issuer);
        }
        if !is_name(&self.audience) {
            return Err(BadProvider::Audience);
        }
        let conditions = self.conditions.iter();
        if self.conditions.len() > MAX_CONDITIONS
            || !is_name(&self.groups_claim)
            || !(self.group_prefix.is_empty() || is_name(&self.group_prefix))
            || !conditions.clone().all(|(c, v)| is_name(c) && is_name(v))
        {
            return Err(BadProvider::Claims);
        }
        if self.naming.realm.is_some() && !self.conditions.is_empty() {
            return Err(BadProvider::RealmWithConditions);
        }
        self.naming.check()
    }

    /// The groups, by the provider's names.
    ///
    /// An entry that denies something to a group must not be passed by because the token
    /// has its groups in a shape that nobody here reads: such a token is refused.
    fn groups(&self, claims: &Value) -> Result<Vec<String>, Refused> {
        // A provider leaves out a list that is too long, and says where to ask for it.
        let elsewhere = claims
            .get("_claim_names")
            .and_then(|c| c.get(&self.groups_claim));
        if elsewhere.is_some() || claims.get("hasgroups").is_some_and(|has| *has != false) {
            return Err(Refused::Claim);
        }
        let named = match claims.get(&self.groups_claim) {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::String(one)) => vec![one.as_str()],
            Some(Value::Array(many)) => {
                let names = many.iter().map(Value::as_str);
                names.collect::<Option<Vec<_>>>().ok_or(Refused::Claim)?
            }
            Some(_) => return Err(Refused::Claim),
        };
        if !named.iter().all(|group| is_name(group)) {
            return Err(Refused::Claim);
        }
        let mut groups: Vec<_> = named
            .into_iter()
            .filter(|group| group.starts_with(&self.group_prefix))
            .map(str::to_owned)
            .collect();
        // One identity is one value, in whatever order its groups were sent.
        groups.sort_unstable();
        groups.dedup();
        // It is remembered for as long as the token holds.
        groups.shrink_to_fit();
        Ok(groups)
    }

    fn vouches(&self, claims: &Value, key: &str, now: u64) -> Result<Vouched, Refused> {
        let meant_for = match claims.get("aud") {
            Some(Value::String(one)) => *one == self.audience,
            Some(Value::Array(many)) => many.iter().any(|one| *one == self.audience),
            _ => false,
        };
        if !meant_for {
            return Err(Refused::Audience);
        }
        let expires = second(claims, "exp")?.ok_or(Refused::Claim)?;
        // Without the 5 s: they would let it live longer than the provider said.
        if now >= expires {
            return Err(Refused::Expired);
        }
        let issued = second(claims, "iat")?;
        let from = second(claims, "nbf")?.max(issued);
        if from.is_some_and(|from| from > now.saturating_add(CLOCKS_DIFFER_S)) {
            return Err(Refused::NotYet);
        }
        for (claim, value) in &self.conditions {
            let has = match claims.get(claim) {
                Some(Value::String(text)) => text == value,
                Some(other @ (Value::Bool(_) | Value::Number(_))) => {
                    let text = other.to_string();
                    text == *value
                }
                _ => false,
            };
            if !has {
                return Err(Refused::Claim);
            }
        }
        Ok(Vouched {
            identity: Identity {
                issuer: self.issuer.clone(),
                subject: self.naming.of_token(claims)?,
                groups: self.groups(claims)?.into(),
            },
            expires,
            issued,
            key: key.to_owned(),
        })
    }
}

impl PublicKey {
    fn signed(&self, message: &[u8], signature: &[u8]) -> bool {
        let checked = match self {
            Self::Rsa { modulus, exponent } => signature::RsaPublicKeyComponents {
                n: modulus,
                e: exponent,
            }
            .verify(&signature::RSA_PKCS1_2048_8192_SHA256, message, signature),
            Self::P256 { point } => {
                signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                    .verify(message, signature)
            }
        };
        checked.is_ok()
    }

    /// Whether this can check a signature at all. One that cannot must not take the place
    /// of a good one.
    fn is_usable(&self) -> bool {
        let read = match self {
            Self::Rsa { modulus, exponent } => {
                let parts = signature::RsaPublicKeyComponents {
                    n: modulus,
                    e: exponent,
                };
                // Reading one does not look at this; checking a signature does.
                let unused = modulus
                    .first()
                    .map_or(0, |byte| byte.leading_zeros() as usize);
                if !(2048..=8192).contains(&(modulus.len() * 8 - unused)) {
                    return false;
                }
                let der: Result<PublicKeyX509Der<'_>, _> = parts.as_der();
                der.ok().and_then(|der| {
                    let how = &signature::RSA_PKCS1_2048_8192_SHA256;
                    signature::ParsedPublicKey::new(how, der.as_ref()).ok()
                })
            }
            Self::P256 { point } => {
                let how = &signature::ECDSA_P256_SHA256_FIXED;
                signature::ParsedPublicKey::new(how, point).ok()
            }
        };
        read.is_some()
    }

    fn fingerprint(&self) -> [u8; 32] {
        let mut all = digest::Context::new(&digest::SHA256);
        match self {
            Self::Rsa { modulus, exponent } => {
                all.update(b"RSA");
                all.update(&(modulus.len() as u64).to_be_bytes());
                all.update(modulus);
                all.update(exponent);
            }
            Self::P256 { point } => {
                all.update(b"P-256");
                all.update(point);
            }
        }
        let mut out = [0; 32];
        out.copy_from_slice(all.finish().as_ref());
        out
    }

    fn len(&self) -> usize {
        match self {
            Self::Rsa { modulus, exponent } => modulus.len() + exponent.len(),
            Self::P256 { point } => point.len(),
        }
    }

    const fn algorithm(&self) -> &'static str {
        match self {
            Self::Rsa { .. } => "RS256",
            Self::P256 { .. } => "ES256",
        }
    }
}

/// Who shows this token, as one of the tenant's `providers` says. `now` is Unix time in
/// seconds.
///
/// # Errors
/// See [`Refused`].
pub fn vouched<'a>(
    token: &str,
    providers: impl IntoIterator<Item = &'a Provider>,
    now: u64,
) -> Result<Vouched, Refused> {
    if token.len() > MAX_TOKEN_BYTES {
        return Err(Refused::NotAToken);
    }
    let (message, signature) = token.rsplit_once('.').ok_or(Refused::NotAToken)?;
    let (header, claims) = message.split_once('.').ok_or(Refused::NotAToken)?;
    let header = json(header)?;
    let claims = json(claims)?;
    let signature = URL_SAFE_NO_PAD.decode(signature);
    let signature = signature.map_err(|_| Refused::NotAToken)?;
    // Whoever does not know what is critical has to refuse it (RFC 7515 §4.1.11).
    if header.get("crit").is_some() {
        return Err(Refused::NotAToken);
    }
    // The provider signs other things with the same keys, such as word of a logout.
    if !header.get("typ").is_none_or(is_for_access) || claims.get("events").is_some() {
        return Err(Refused::NotAToken);
    }
    // It is bound to a key or a certificate, and nobody here checks who holds that.
    if claims.get("cnf").is_some() {
        return Err(Refused::Claim);
    }
    let (Some(algorithm), Some(id)) = (header["alg"].as_str(), header["kid"].as_str()) else {
        return Err(Refused::NotAToken);
    };
    if !matches!(algorithm, "RS256" | "ES256") {
        return Err(Refused::NotAToken);
    }
    // Nothing in it is believed before the signature holds. The issuer says with whose
    // key to look.
    let issuer = claims["iss"].as_str().ok_or(Refused::Claim)?;
    let provider = providers.into_iter().find(|p| p.issuer == issuer);
    let provider = provider.ok_or(Refused::UnknownIssuer)?;
    let key = provider.keys.iter().find(|key| key.id == id);
    let key = key.ok_or(Refused::UnknownKey)?;
    if key.public.algorithm() != algorithm || !key.public.signed(message.as_bytes(), &signature) {
        return Err(Refused::Signature);
    }
    provider.vouches(&claims, id, now)
}

/// An ID token (of `OpenID` Connect) or an access token (RFC 9068).
fn is_for_access(kind: &Value) -> bool {
    let kind = kind.as_str().unwrap_or_default().to_ascii_lowercase();
    let kind = kind.strip_prefix("application/").unwrap_or(&kind);
    matches!(kind, "jwt" | "at+jwt")
}

/// The signing keys in a JSON Web Key Set (RFC 7517), as a provider publishes it. What
/// is in it besides, for other uses or algorithms, is left out.
///
/// # Errors
/// `NotAKeySet`, `NoKey`: also for an empty set, so that nobody takes a page that went
/// wrong for "all keys are gone". `Keys`.
pub fn signing_keys(set: &str) -> Result<Vec<SigningKey>, BadProvider> {
    if set.len() > MAX_KEY_SET_BYTES {
        return Err(BadProvider::NotAKeySet);
    }
    let set: Value = serde_json::from_str(set).map_err(|_| BadProvider::NotAKeySet)?;
    let set = set["keys"].as_array().ok_or(BadProvider::NotAKeySet)?;
    let keys: Vec<_> = set.iter().filter_map(signing_key).collect();
    check_keys(&keys)?;
    Ok(keys)
}

fn signing_key(key: &Value) -> Option<SigningKey> {
    let text = |field: &str| key.get(field).and_then(Value::as_str);
    let number = |field: &str| {
        let bytes = URL_SAFE_NO_PAD.decode(text(field)?).ok()?;
        let zeros = bytes.iter().take_while(|b| **b == 0).count();
        Some(bytes[zeros..].to_vec())
    };
    if text("use").is_some_and(|what| what != "sig") {
        return None;
    }
    let public = match text("kty")? {
        "RSA" => PublicKey::Rsa {
            modulus: number("n")?,
            exponent: number("e")?,
        },
        "EC" if text("crv") == Some("P-256") => {
            let mut point = vec![4];
            for field in ["x", "y"] {
                let half = URL_SAFE_NO_PAD.decode(text(field)?).ok()?;
                point.extend(Some(half).filter(|half| half.len() == 32)?);
            }
            PublicKey::P256 { point }
        }
        _ => return None,
    };
    if text("alg").is_some_and(|alg| alg != public.algorithm()) {
        return None;
    }
    let key = SigningKey {
        id: text("kid")?.to_owned(),
        public,
    };
    is_usable(&key).then_some(key)
}

fn is_usable(key: &SigningKey) -> bool {
    is_name(&key.id) && key.public.is_usable()
}

fn check_keys(keys: &[SigningKey]) -> Result<(), BadProvider> {
    if keys.is_empty() || !keys.iter().all(is_usable) {
        return Err(BadProvider::NoKey);
    }
    let twice = |(n, key): (usize, &SigningKey)| keys[..n].iter().any(|k| k.id == key.id);
    if keys.len() > MAX_KEYS || keys.iter().enumerate().any(twice) {
        return Err(BadProvider::Keys);
    }
    Ok(())
}

fn is_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control)
}

fn json(part: &str) -> Result<Value, Refused> {
    let bytes = URL_SAFE_NO_PAD.decode(part);
    let bytes = bytes.map_err(|_| Refused::NotAToken)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| Refused::NotAToken)?;
    value.is_object().then_some(value).ok_or(Refused::NotAToken)
}

/// A time in a claim, in whole seconds. It may have a fraction (RFC 7519 §2).
fn second(claims: &Value, claim: &str) -> Result<Option<u64>, Refused> {
    let Some(value) = claims.get(claim) else {
        return Ok(None);
    };
    let text = value.as_number().ok_or(Refused::Claim)?.to_string();
    // "1.9e16" is not the first second of 1970.
    if text.contains(['e', 'E']) {
        return Err(Refused::Claim);
    }
    let whole = text.split('.').next().unwrap_or_default();
    whole.parse().map(Some).map_err(|_| Refused::Claim)
}

#[cfg(test)]
pub(crate) mod tests;
