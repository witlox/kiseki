//! AWS Signature Version 4 as S3 uses it (ADR-058 D4): what a request says
//! about who sent it, and whether that holds.
//!
//! [`claim`] reads the head of a request. The caller finds the secret of the
//! key that the claim names, and [`Claim::verify`] judges the signature. What
//! the signature says about the body is judged once the body is there
//! ([`SignedBody`]).

use std::collections::HashMap;

use aws_lc_rs::{digest, hmac};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use kiseki_common::ids::OrgId;
use zeroize::Zeroizing;

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const UNSIGNED: &str = "UNSIGNED-PAYLOAD";
const TOKEN: &str = "x-amz-security-token";

/// How far the time of a request may be from the node's clock.
const MAX_SKEW_MS: u64 = 15 * 60 * 1000;

/// The longest that a signed URL is valid: 7 days, in seconds.
const MAX_EXPIRES: u64 = 7 * 24 * 60 * 60;

/// Why a signature is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// The signature, or what goes with it, cannot be read.
    Malformed(&'static str),
    /// As `Malformed`, for a signature in the URL.
    MalformedUrl(&'static str),
    /// It is of a kind that is not supported.
    Unsupported(&'static str),
    /// There is no such access key.
    UnknownAccessKey,
    /// The key did not sign this request.
    SignatureDoesNotMatch,
    /// The time of the request is too far from the node's clock.
    RequestTimeTooSkewed,
    /// The signed URL is no longer valid.
    Expired,
    /// The session token that is there does not hold, or there has to be one (ADR-059
    /// D4).
    InvalidToken,
    /// The session of the key is over.
    ExpiredToken,
}

impl AuthError {
    /// What the client is told: a status, the code of S3 and a text.
    #[must_use]
    pub fn answer(&self) -> (StatusCode, &'static str, &'static str) {
        let refused = StatusCode::FORBIDDEN;
        match self {
            Self::Malformed(why) => (StatusCode::BAD_REQUEST, "AuthorizationHeaderMalformed", why),
            Self::MalformedUrl(why) => (
                StatusCode::BAD_REQUEST,
                "AuthorizationQueryParametersError",
                why,
            ),
            Self::Unsupported(why) => (StatusCode::BAD_REQUEST, "InvalidRequest", why),
            Self::UnknownAccessKey => (
                refused,
                "InvalidAccessKeyId",
                "the access key does not exist",
            ),
            Self::SignatureDoesNotMatch => (
                refused,
                "SignatureDoesNotMatch",
                "the signature is not that of this request and key",
            ),
            Self::RequestTimeTooSkewed => (
                refused,
                "RequestTimeTooSkewed",
                "the time of the request is more than 15 minutes from the server's",
            ),
            Self::Expired => (refused, "AccessDenied", "the request has expired"),
            Self::InvalidToken => (
                refused,
                "InvalidToken",
                "the session token does not hold, or is not the one of the access key",
            ),
            Self::ExpiredToken => (
                StatusCode::BAD_REQUEST,
                "ExpiredToken",
                "the session has expired",
            ),
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (_, code, why) = self.answer();
        write!(f, "{code}: {why}")
    }
}

impl std::error::Error for AuthError {}

/// Maps access key IDs to (`secret_key`, `tenant_id`).
#[derive(Default)]
pub struct AccessKeyStore {
    keys: HashMap<String, (Zeroizing<String>, OrgId)>,
}

impl AccessKeyStore {
    /// Create a new empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an access key.
    pub fn insert(&mut self, access_key_id: String, secret_key: String, tenant_id: OrgId) {
        let key = (Zeroizing::new(secret_key), tenant_id);
        self.keys.insert(access_key_id, key);
    }

    /// Look up the secret key and tenant for an access key ID.
    #[must_use]
    pub fn lookup(&self, access_key_id: &str) -> Option<(&str, OrgId)> {
        let (secret, tenant) = self.keys.get(access_key_id)?;
        Some((secret.as_str(), *tenant))
    }
}

/// What the head of a request says: which key signed what. Nothing of it holds
/// before [`Claim::verify`]. It has no `Debug`: a session token is in it.
#[derive(Clone)]
pub struct Claim {
    access_key: String,
    session: Option<String>,
    timestamp: String,
    region: String,
    canonical: String,
    signature: String,
    body: BodyClaim,
}

/// What `x-amz-content-sha256` says about the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyClaim {
    Unsigned,
    Hash([u8; 32]),
    Chunks { trailer: bool },
}

/// What a request holds the body to that comes after it. Whoever reads the
/// body has to judge it by this.
#[must_use]
#[derive(Clone, Debug)]
pub enum SignedBody {
    /// The signature says nothing about it.
    Unsigned,
    /// The whole of it, as it is sent, has this SHA-256.
    Hash([u8; 32]),
    /// Every chunk is signed, each on top of the one before.
    Chunks(Box<Chain>),
}

/// The signature of a request, if it has one. `now_ms` is the node's clock.
///
/// # Errors
/// There is a signature and it cannot hold, whoever's key it names. It is then
/// to be refused, and not taken for a request without one.
pub fn claim(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    now_ms: u64,
) -> Result<Option<Claim>, AuthError> {
    let query = parameters(uri.query().unwrap_or_default());
    let in_url = query.iter().any(|(name, _)| {
        let of_a_signature = [
            "X-Amz-Algorithm",
            "X-Amz-Credential",
            "X-Amz-Signature",
            "AWSAccessKeyId",
            "Signature",
        ];
        of_a_signature
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known.as_bytes()))
    });
    let in_header = headers.contains_key("authorization");
    // One beside the signature that is in the other place would not be looked at.
    let token_in_url = query.iter().any(is_token);
    if (in_header && token_in_url) || (in_url && headers.contains_key(TOKEN)) {
        return Err(AuthError::Unsupported(
            "a session token goes where the signature is: both in headers or both in the URL",
        ));
    }
    // The handlers read a space where the signer may have meant a plus.
    if (in_url || in_header) && uri.query().is_some_and(|q| q.contains('+')) {
        return Err(AuthError::Malformed(
            "a '+' in the query of a signed request: write %2B or %20",
        ));
    }
    match (in_header, in_url) {
        // Whoever sends a token means to be somebody.
        (false, false) if token_in_url || headers.contains_key(TOKEN) => {
            Err(AuthError::InvalidToken)
        }
        (false, false) => Ok(None),
        (true, true) => Err(AuthError::Unsupported(
            "a signature in the Authorization header and another in the URL",
        )),
        (true, false) => in_the_header(method, uri, headers, &query, now_ms).map(Some),
        (false, true) => match in_the_url(method, uri, headers, &query, now_ms) {
            Err(AuthError::Malformed(why)) => Err(AuthError::MalformedUrl(why)),
            judged => judged.map(Some),
        },
    }
}

/// Whether a request has a session token, in a header or in its URL.
#[must_use]
pub fn has_session_token(uri: &Uri, headers: &HeaderMap) -> bool {
    let query = parameters(uri.query().unwrap_or_default());
    headers.contains_key(TOKEN) || query.iter().any(is_token)
}

fn is_token((name, _): &Parameter) -> bool {
    name.eq_ignore_ascii_case(TOKEN.as_bytes())
}

fn in_the_header(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    query: &[Parameter],
    now_ms: u64,
) -> Result<Claim, AuthError> {
    const UNREADABLE: AuthError = AuthError::Malformed("the Authorization header cannot be read");
    let given = only(headers, "authorization")?.ok_or(UNREADABLE)?;
    let fields = given
        .strip_prefix(ALGORITHM)
        .and_then(|rest| rest.strip_prefix(' '))
        .ok_or(AuthError::Unsupported(
            "only AWS4-HMAC-SHA256 signatures are supported",
        ))?;
    let (mut credential, mut signed, mut signature) = (None, None, None);
    for field in fields.split(',') {
        let (name, value) = field.trim().split_once('=').ok_or(UNREADABLE)?;
        let place = match name {
            "Credential" => &mut credential,
            "SignedHeaders" => &mut signed,
            "Signature" => &mut signature,
            _ => return Err(UNREADABLE),
        };
        if place.replace(value).is_some() {
            return Err(UNREADABLE);
        }
    }
    let timestamp = only(headers, "x-amz-date")?;
    let timestamp = timestamp.ok_or(AuthError::Malformed("x-amz-date is missing"))?;
    let hash = only(headers, "x-amz-content-sha256")?;
    let hash = hash.ok_or(AuthError::Malformed("x-amz-content-sha256 is missing"))?;
    let (access_key, region) = scope_of(credential.ok_or(UNREADABLE)?, timestamp)?;
    let sent_ms = millis(timestamp)?;
    if now_ms.abs_diff(sent_ms) > MAX_SKEW_MS {
        return Err(AuthError::RequestTimeTooSkewed);
    }
    // It is one of the headers that have to be signed.
    let signed = signed_names(headers, signed.ok_or(UNREADABLE)?)?;
    let session = only(headers, TOKEN)?;
    Ok(Claim {
        access_key: access_key.to_owned(),
        session: session.map(str::to_owned),
        timestamp: timestamp.to_owned(),
        region: region.to_owned(),
        canonical: canonical(method, uri, query, headers, &signed, hash)?,
        signature: signature.ok_or(UNREADABLE)?.to_owned(),
        body: body_claim(hash)?,
    })
}

fn in_the_url(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    query: &[Parameter],
    now_ms: u64,
) -> Result<Claim, AuthError> {
    const UNREADABLE: AuthError = AuthError::Malformed("the signature in the URL cannot be read");
    let field = |wanted: &str| {
        let mut all = query.iter().filter(|(name, _)| name == wanted.as_bytes());
        match (all.next(), all.next()) {
            (Some((_, value)), None) => std::str::from_utf8(value).map_err(|_| UNREADABLE),
            _ => Err(UNREADABLE),
        }
    };
    // Without one it is Signature Version 2, which boto3 still makes.
    if !matches!(field("X-Amz-Algorithm"), Ok(ALGORITHM)) {
        return Err(AuthError::Unsupported(
            "only signed URLs of Signature Version 4 (AWS4-HMAC-SHA256) are supported",
        ));
    }
    let timestamp = field("X-Amz-Date")?;
    let (access_key, region) = scope_of(field("X-Amz-Credential")?, timestamp)?;
    let expires = field("X-Amz-Expires")?;
    let digits = expires.bytes().all(|b| b.is_ascii_digit());
    let expires = expires.parse().ok().filter(|_| digits);
    let expires: u64 = expires
        .filter(|seconds| (1..=MAX_EXPIRES).contains(seconds))
        .ok_or(AuthError::Malformed("X-Amz-Expires is 1 to 604800 seconds"))?;
    let sent_ms = millis(timestamp)?;
    if sent_ms > now_ms.saturating_add(MAX_SKEW_MS) {
        return Err(AuthError::RequestTimeTooSkewed);
    }
    if now_ms >= sent_ms.saturating_add(expires * 1000) {
        return Err(AuthError::Expired);
    }
    // The URL's signature says nothing about the body, so a header must not
    // look as if it did.
    if only(headers, "x-amz-content-sha256")?.is_some_and(|hash| hash != UNSIGNED) {
        return Err(AuthError::Unsupported(
            "a signed URL goes with x-amz-content-sha256: UNSIGNED-PAYLOAD",
        ));
    }
    let signed = signed_names(headers, field("X-Amz-SignedHeaders")?)?;
    let signature = field("X-Amz-Signature")?.to_owned();
    let session = if query.iter().any(is_token) {
        Some(field("X-Amz-Security-Token")?.to_owned())
    } else {
        None
    };
    let mut rest = query.to_vec();
    rest.retain(|(name, _)| name != b"X-Amz-Signature");
    Ok(Claim {
        access_key: access_key.to_owned(),
        session,
        timestamp: timestamp.to_owned(),
        region: region.to_owned(),
        canonical: canonical(method, uri, &rest, headers, &signed, UNSIGNED)?,
        signature,
        body: BodyClaim::Unsigned,
    })
}

impl Claim {
    /// The key that is to have signed the request.
    #[must_use]
    pub fn access_key(&self) -> &str {
        &self.access_key
    }

    /// The session token that is signed with the request, if there is one.
    #[must_use]
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Whether `secret` signed this request, and what that says of its body.
    ///
    /// # Errors
    /// `SignatureDoesNotMatch`.
    pub fn verify(&self, secret: &str) -> Result<SignedBody, AuthError> {
        let signer = Signer::new(secret, &self.timestamp, &self.region, "s3");
        signer.verify(&signer.of_request(&self.canonical), &self.signature)?;
        Ok(match self.body {
            BodyClaim::Unsigned => SignedBody::Unsigned,
            BodyClaim::Hash(hash) => SignedBody::Hash(hash),
            BodyClaim::Chunks { trailer } => SignedBody::Chunks(Box::new(Chain {
                signer,
                last: self.signature.clone(),
                trailer,
            })),
        })
    }
}

/// Signs what belongs to one request: its head, its chunks and its trailer.
#[derive(Clone, Debug)]
pub struct Signer {
    key: hmac::Key,
    timestamp: String,
    scope: String,
}

impl Signer {
    /// `timestamp` is `YYYYMMDDTHHMMSSZ`.
    #[must_use]
    pub fn new(secret: &str, timestamp: &str, region: &str, service: &str) -> Self {
        let date = timestamp.get(..8).unwrap_or_default();
        let mut key = Zeroizing::new(b"AWS4".to_vec());
        key.extend_from_slice(secret.as_bytes());
        for part in [date, region, service, "aws4_request"] {
            let mac = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), part.as_bytes());
            key = Zeroizing::new(mac.as_ref().to_vec());
        }
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
            timestamp: timestamp.to_owned(),
            scope: format!("{date}/{region}/{service}/aws4_request"),
        }
    }

    /// What is signed for a request with this canonical form.
    #[must_use]
    pub fn of_request(&self, canonical: &str) -> String {
        let hash = sha256_hex(canonical.as_bytes());
        format!("{ALGORITHM}\n{}\n{}\n{hash}", self.timestamp, self.scope)
    }

    fn of_chunk(&self, previous: &str, data: &[u8]) -> String {
        format!(
            "{ALGORITHM}-PAYLOAD\n{}\n{}\n{previous}\n{}\n{}",
            self.timestamp,
            self.scope,
            sha256_hex(b""),
            sha256_hex(data)
        )
    }

    fn of_trailer(&self, previous: &str, trailer: &str) -> String {
        format!(
            "{ALGORITHM}-TRAILER\n{}\n{}\n{previous}\n{}",
            self.timestamp,
            self.scope,
            sha256_hex(trailer.as_bytes())
        )
    }

    /// The signature of `text`, in hex.
    #[must_use]
    pub fn sign(&self, text: &str) -> String {
        hex_encode(hmac::sign(&self.key, text.as_bytes()).as_ref())
    }

    /// Compares in constant time.
    fn verify(&self, text: &str, signature: &str) -> Result<(), AuthError> {
        unhex(signature)
            .and_then(|tag| hmac::verify(&self.key, text.as_bytes(), &tag).ok())
            .ok_or(AuthError::SignatureDoesNotMatch)
    }
}

/// The signatures of the chunks of a body, each on top of the one before.
#[derive(Clone, Debug)]
pub struct Chain {
    signer: Signer,
    last: String,
    trailer: bool,
}

impl Chain {
    /// Whether a signed trailer comes after the last chunk.
    pub(crate) fn has_trailer(&self) -> bool {
        self.trailer
    }

    /// The next chunk. The last one is empty.
    pub(crate) fn chunk(&mut self, data: &[u8], signature: &str) -> Result<(), AuthError> {
        let text = self.signer.of_chunk(&self.last, data);
        self.signer.verify(&text, signature)?;
        signature.clone_into(&mut self.last);
        Ok(())
    }

    /// The trailer, as lines of `name:value` that each end with `\n`.
    pub(crate) fn trailer(&self, lines: &str, signature: &str) -> Result<(), AuthError> {
        let text = self.signer.of_trailer(&self.last, lines);
        self.signer.verify(&text, signature)
    }
}

/// The canonical form of a request, which is what gets signed.
///
/// # Errors
/// A signed header is absent, there twice, or not ASCII.
pub fn canonical_request(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    signed: &[&str],
    payload_hash: &str,
) -> Result<String, AuthError> {
    let query = parameters(uri.query().unwrap_or_default());
    canonical(method, uri, &query, headers, signed, payload_hash)
}

fn canonical(
    method: &Method,
    uri: &Uri,
    query: &[Parameter],
    headers: &HeaderMap,
    signed: &[&str],
    payload_hash: &str,
) -> Result<String, AuthError> {
    let mut query: Vec<_> = query
        .iter()
        .map(|(n, v)| (encoded(n), encoded(v)))
        .collect();
    query.sort_unstable();
    let query: Vec<_> = query.iter().map(|(n, v)| format!("{n}={v}")).collect();
    let mut lines = String::new();
    for name in signed {
        let value = header_value(uri, headers, name)?;
        lines.extend([*name, ":", &value, "\n"]);
    }
    Ok(format!(
        "{method}\n{}\n{}\n{lines}\n{}\n{payload_hash}",
        uri.path(),
        query.join("&"),
        signed.join(";")
    ))
}

/// The value of a header as it is signed: trimmed, with single spaces inside.
///
/// One that is there twice is refused. It is signed as one with a comma, but
/// the handlers read the first only.
fn header_value(uri: &Uri, headers: &HeaderMap, name: &str) -> Result<String, AuthError> {
    if let Some(value) = only(headers, name)? {
        let words = value.trim().split(' ').filter(|word| !word.is_empty());
        return Ok(words.collect::<Vec<_>>().join(" "));
    }
    // HTTP/2 has it with the target.
    let host = uri.authority().filter(|_| name == "host");
    host.map(|host| host.as_str().to_owned())
        .ok_or(AuthError::Malformed("a signed header is not there"))
}

/// The names in `SignedHeaders`, if they cover what they must.
fn signed_names<'a>(headers: &HeaderMap, list: &'a str) -> Result<Vec<&'a str>, AuthError> {
    let names: Vec<&str> = list.split(';').collect();
    let lower = |name: &&str| !name.is_empty() && !name.bytes().any(|b| b.is_ascii_uppercase());
    if !names.iter().all(lower) || !names.is_sorted_by(|a, b| a < b) {
        return Err(AuthError::Malformed(
            "the signed headers are in lower case, sorted, and there once each",
        ));
    }
    let is_signed = |name: &str| names.binary_search(&name).is_ok();
    let mut amazon = headers.keys().map(axum::http::HeaderName::as_str);
    if !is_signed("host") || !amazon.all(|name| !name.starts_with("x-amz-") || is_signed(name)) {
        return Err(AuthError::Malformed(
            "host and every x-amz- header must be signed",
        ));
    }
    Ok(names)
}

/// The access key and the region of `<key>/<date>/<region>/s3/aws4_request`.
fn scope_of<'a>(credential: &'a str, timestamp: &str) -> Result<(&'a str, &'a str), AuthError> {
    let parts: Vec<&str> = credential.split('/').collect();
    let [key, date, region, "s3", "aws4_request"] = parts[..] else {
        return Err(AuthError::Malformed(
            "the credential is <key>/<date>/<region>/s3/aws4_request",
        ));
    };
    if key.is_empty() || Some(date) != timestamp.get(..8) {
        return Err(AuthError::Malformed(
            "the date in the credential is not that of the request",
        ));
    }
    Ok((key, region))
}

fn body_claim(hash: &str) -> Result<BodyClaim, AuthError> {
    match hash {
        // The checksum in an unsigned trailer is compared all the same.
        UNSIGNED | "STREAMING-UNSIGNED-PAYLOAD-TRAILER" => Ok(BodyClaim::Unsigned),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD" => Ok(BodyClaim::Chunks { trailer: false }),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER" => Ok(BodyClaim::Chunks { trailer: true }),
        hash => unhex(hash)
            .and_then(|bytes| bytes.try_into().ok())
            .map(BodyClaim::Hash)
            .ok_or(AuthError::Unsupported(
                "x-amz-content-sha256 is not a SHA-256 nor one of the values that are supported",
            )),
    }
}

/// The value of a header that is there at most once.
fn only<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, AuthError> {
    let mut all = headers.get_all(name).iter();
    match (all.next(), all.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => value
            .to_str()
            .map(Some)
            .map_err(|_| AuthError::Malformed("a signed header is not ASCII")),
        _ => Err(AuthError::Malformed("a signed header is there twice")),
    }
}

/// `YYYYMMDDTHHMMSSZ` as milliseconds since 1970.
fn millis(timestamp: &str) -> Result<u64, AuthError> {
    let read = || {
        let [date @ .., b'T', h1, h2, m1, m2, s1, s2, b'Z'] = timestamp.as_bytes() else {
            return None;
        };
        let number = |digits: &[u8]| {
            digits.iter().try_fold(0u64, |sum, digit| {
                let digit = digit.is_ascii_digit().then(|| digit - b'0')?;
                Some(sum * 10 + u64::from(digit))
            })
        };
        let [year @ .., n1, n2, d1, d2] = date else {
            return None;
        };
        if year.len() != 4 {
            return None;
        }
        let (year, month, day) = (number(year)?, number(&[*n1, *n2])?, number(&[*d1, *d2])?);
        let (hour, minute, second) = (
            number(&[*h1, *h2])?,
            number(&[*m1, *m2])?,
            number(&[*s1, *s2])?,
        );
        let in_range = (1..=12).contains(&month)
            && (1..=31).contains(&day)
            && year >= 1970
            && hour < 24
            && minute < 60
            && second <= 60;
        if !in_range {
            return None;
        }
        // Counted from 1 March, so that a leap day is the last of its year.
        let (year, month) = if month > 2 {
            (year, month - 3)
        } else {
            (year - 1, month + 9)
        };
        let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day;
        let days = days.checked_sub(719_469)?;
        Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000)
    };
    read().ok_or(AuthError::Malformed(
        "the time of the request is not YYYYMMDDTHHMMSSZ",
    ))
}

/// A name and its value, percent-decoded.
pub(crate) type Parameter = (Vec<u8>, Vec<u8>);

/// The parameters of a query, taken apart as the handlers do it.
pub(crate) fn parameters(query: &str) -> Vec<Parameter> {
    let pieces = query.split('&').filter(|piece| !piece.is_empty());
    let pair = |piece: &str| {
        let (name, value) = piece.split_once('=').unwrap_or((piece, ""));
        (decoded(name), decoded(value))
    };
    pieces.map(pair).collect()
}

fn decoded(text: &str) -> Vec<u8> {
    let mut rest = text.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    while let [first, after @ ..] = rest {
        let escaped = match after {
            [high, low, ..] if *first == b'%' => nibble(*high).zip(nibble(*low)),
            _ => None,
        };
        if let Some((high, low)) = escaped {
            out.push(high << 4 | low);
            rest = &after[2..];
        } else {
            out.push(*first);
            rest = after;
        }
    }
    out
}

/// Percent-encoded as AWS wants it: all but letters, digits and `-_.~`.
fn encoded(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len());
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(byte) {
            out.push(char::from(*byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn nibble(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

/// The bytes of a hash or a signature, which are in lower case.
fn unhex(text: &str) -> Option<Vec<u8>> {
    let lower = |b: &u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if text.len() != 64 || !text.as_bytes().iter().all(lower) {
        return None;
    }
    let pairs = text.as_bytes().chunks_exact(2);
    pairs
        .map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?))
        .collect()
}

pub(crate) fn sha256(data: &[u8]) -> digest::Digest {
    digest::digest(&digest::SHA256, data)
}

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(sha256(data).as_ref())
}

/// Hex-encode bytes to lowercase string.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
