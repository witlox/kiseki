#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Layer 1 reference tests for **AWS Signature Version 4** (no IETF RFC; AWS
//! publishes the specification with examples). ADR-023 §D2.1, ADR-058 D4.
//!
//! Every signature here is one that AWS published, not one that we computed:
//!
//! - `get-vanilla` and `get-vanilla-query` of the `SigV4` test suite, whose
//!   service is literally `service`:
//!   <https://github.com/awsdocs/aws-doc-sdk-examples/tree/main/aws-sig-v4-test-suite>
//! - the examples of the S3 documentation, for a signature in a header, in a
//!   URL, and for a body in signed chunks:
//!   <https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html>,
//!   <https://docs.aws.amazon.com/AmazonS3/latest/API/sigv4-query-string-auth.html>,
//!   <https://docs.aws.amazon.com/AmazonS3/latest/API/sigv4-streaming.html>,
//!   <https://docs.aws.amazon.com/AmazonS3/latest/API/sigv4-streaming-trailers.html>
//!   (the chunks: `s3_body.rs`).
//!
//! Catalog row: `specs/architecture/protocol-compliance.md`, "AWS `SigV4`".

use axum::http::{HeaderMap, HeaderName, Method, Uri};
use kiseki_gateway::s3_auth::{canonical_request, claim, AuthError, Claim, SignedBody, Signer};

const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn headers(all: &[(&'static str, &str)]) -> HeaderMap {
    let all = all.iter().map(|(name, value)| {
        let name = HeaderName::from_static(name);
        (name, value.parse().unwrap())
    });
    all.collect()
}

// ---------------------------------------------------------------------------
// The test suite
// ---------------------------------------------------------------------------

/// With a `+`. Until 2026-12-26 this file had the `/` of the S3 examples, and
/// signatures of its own that went with it.
const SUITE_SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

fn vendored(name: &str) -> String {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/wire-samples/aws-sigv4/get-vanilla/"
    );
    let text = std::fs::read_to_string(format!("{dir}{name}")).expect("a vendored file");
    text.trim_end_matches('\n').to_owned()
}

fn of_the_suite(uri: &str) -> (Signer, String) {
    let headers = headers(&[
        ("host", "example.amazonaws.com"),
        ("x-amz-date", "20150830T123600Z"),
    ]);
    let signer = Signer::new(SUITE_SECRET, "20150830T123600Z", "us-east-1", "service");
    let uri: Uri = uri.parse().unwrap();
    let names = ["host", "x-amz-date"];
    let canonical = canonical_request(&Method::GET, &uri, &headers, &names, EMPTY).unwrap();
    (signer, canonical)
}

#[test]
fn get_vanilla_is_signed_as_aws_signs_it() {
    let (signer, canonical) = of_the_suite("/");
    assert_eq!(canonical, vendored("get-vanilla.creq"));
    let text = signer.of_request(&canonical);
    assert_eq!(text, vendored("get-vanilla.sts"));
    assert_eq!(
        signer.sign(&text),
        "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
    );
}

#[test]
fn get_vanilla_query_is_signed_as_aws_signs_it() {
    let (signer, canonical) = of_the_suite("/?Param1=value1");
    assert_eq!(
        signer.sign(&signer.of_request(&canonical)),
        "a67d582fa61cc504c4bae71f336f98b97f1ea3c7a6bfe1b6e45aec72011b9aeb"
    );
}

// ---------------------------------------------------------------------------
// The examples of S3
// ---------------------------------------------------------------------------

const KEY: &str = "AKIAIOSFODNN7EXAMPLE";
const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
const TIME: &str = "20130524T000000Z";
/// `TIME`, in milliseconds since 1970.
const NOW: u64 = 1_369_353_600_000;
const HOST: &str = "examplebucket.s3.amazonaws.com";
const MINUTE: u64 = 60_000;

/// A request with a signature in its header, as in the S3 documentation.
struct Example {
    method: Method,
    uri: String,
    headers: Vec<(&'static str, String)>,
    signed: String,
    signature: String,
}

impl Example {
    fn new(method: Method, uri: &str, hash: &str, signed: &str, signature: &str) -> Self {
        let headers = [
            ("host", HOST),
            ("x-amz-content-sha256", hash),
            ("x-amz-date", TIME),
        ];
        Self {
            method,
            uri: uri.to_owned(),
            headers: headers.map(|(n, v)| (n, v.to_owned())).into(),
            signed: signed.to_owned(),
            signature: signature.to_owned(),
        }
    }

    fn with(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    fn set(&mut self, name: &str, value: &str) {
        let mut all = self.headers.iter_mut();
        value.clone_into(&mut all.find(|(n, _)| *n == name).unwrap().1);
    }

    fn authorization(&self) -> String {
        format!(
            "AWS4-HMAC-SHA256 Credential={KEY}/20130524/us-east-1/s3/aws4_request,\
             SignedHeaders={},Signature={}",
            self.signed, self.signature
        )
    }

    fn claim_with(&self, authorization: &str, now_ms: u64) -> Result<Claim, AuthError> {
        let mut all: Vec<_> = self.headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        all.push(("authorization", authorization));
        let uri = self.uri.parse().unwrap();
        let claim = claim(&self.method, &uri, &headers(&all), now_ms)?;
        Ok(claim.expect("there is a signature"))
    }

    fn judge(&self) -> Result<SignedBody, AuthError> {
        self.claim_with(&self.authorization(), NOW)?.verify(SECRET)
    }
}

const PLAIN: &str = "host;x-amz-content-sha256;x-amz-date";

fn get_object() -> Example {
    Example::new(
        Method::GET,
        "/test.txt",
        EMPTY,
        "host;range;x-amz-content-sha256;x-amz-date",
        "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
    )
    .with("range", "bytes=0-9")
}

fn list() -> Example {
    Example::new(
        Method::GET,
        "/?max-keys=2&prefix=J",
        EMPTY,
        PLAIN,
        "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
    )
}

#[test]
fn the_examples_of_s3_are_taken() {
    let content = "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072";
    let put_object = Example::new(
        Method::PUT,
        "/test%24file.text",
        content,
        "date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class",
        "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd",
    )
    .with("date", "Fri, 24 May 2013 00:00:00 GMT")
    .with("x-amz-storage-class", "REDUCED_REDUNDANCY");
    let Ok(SignedBody::Hash(hash)) = put_object.judge() else {
        panic!("{:?}", put_object.judge());
    };
    assert_eq!(hash[..2], [0x44, 0xce]);

    // A parameter without `=` is signed too.
    let lifecycle = Example::new(
        Method::GET,
        "/?lifecycle",
        EMPTY,
        PLAIN,
        "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543",
    );
    for example in [get_object(), lifecycle, list()] {
        let judged = example.judge();
        assert!(judged.is_ok(), "{}: {judged:?}", example.uri);
    }
    let claim = get_object().claim_with(&get_object().authorization(), NOW);
    assert_eq!(claim.unwrap().access_key(), KEY);
}

/// The same request, written another way: the order of the parameters, the
/// encoding of a letter, spaces in a header.
#[test]
fn what_means_the_same_has_the_same_signature() {
    for uri in ["/?prefix=J&max-keys=2", "/?max-keys=%32&&prefix=%4a"] {
        let mut same = list();
        uri.clone_into(&mut same.uri);
        assert!(same.judge().is_ok(), "{uri}");
    }
    let mut spaces = get_object();
    spaces.set("range", "  bytes=0-9 ");
    assert!(spaces.judge().is_ok());
}

/// Whatever is changed in a signed request, the signature no longer holds.
#[test]
fn a_changed_request_is_refused() {
    let mut changed = Vec::new();
    let mut change = |how: fn(&mut Example)| {
        let mut example = get_object();
        how(&mut example);
        changed.push(example);
    };
    change(|e| e.method = Method::DELETE);
    change(|e| "/test.txt2".clone_into(&mut e.uri));
    change(|e| "/test%2Etxt".clone_into(&mut e.uri));
    change(|e| "/test.txt?acl".clone_into(&mut e.uri));
    change(|e| "/test.txt?a=b%26c".clone_into(&mut e.uri));
    change(|e| e.set("host", "other.s3.amazonaws.com"));
    change(|e| e.set("range", "bytes=0-99"));
    change(|e| e.set("x-amz-date", "20130524T000001Z"));
    change(|e| e.set("x-amz-content-sha256", "UNSIGNED-PAYLOAD"));
    change(|e| e.signature.replace_range(..1, "0"));
    change(|e| e.signature.make_ascii_uppercase());
    change(|e| e.signature.truncate(62));
    change(|e| e.signature.clear());
    for example in changed {
        let judged = example.judge().map(|_| "taken");
        assert_eq!(
            judged,
            Err(AuthError::SignatureDoesNotMatch),
            "{} {:?} {}",
            example.uri,
            example.headers,
            example.signature
        );
    }
    let claim = get_object().claim_with(&get_object().authorization(), NOW);
    let other = claim.unwrap().verify("another secret");
    assert_eq!(other.unwrap_err(), AuthError::SignatureDoesNotMatch);
}

/// The forms in which a client says that it did not sign the body. SDKs use the
/// second for uploads over TLS. AWS has no published example of either in a
/// header, so these are signed here.
#[test]
fn a_body_need_not_be_signed() {
    for hash in ["UNSIGNED-PAYLOAD", "STREAMING-UNSIGNED-PAYLOAD-TRAILER"] {
        let mut example = Example::new(Method::PUT, "/k", hash, PLAIN, "");
        let all: Vec<_> = example.headers.iter().map(|(n, v)| (*n, &**v)).collect();
        let names: Vec<_> = PLAIN.split(';').collect();
        let uri = "/k".parse().unwrap();
        let canonical = canonical_request(&Method::PUT, &uri, &headers(&all), &names, hash);
        let signer = Signer::new(SECRET, TIME, "us-east-1", "s3");
        example.signature = signer.sign(&signer.of_request(&canonical.unwrap()));
        let judged = example.judge();
        assert!(matches!(judged, Ok(SignedBody::Unsigned)), "{judged:?}");
    }
}

/// A recorded request is of no use after 15 minutes.
#[test]
fn a_signature_in_a_header_holds_for_15_minutes() {
    let example = get_object();
    let at = |now| {
        let claim = example.claim_with(&example.authorization(), now);
        claim.map(|_| ())
    };
    for now in [NOW - 15 * MINUTE, NOW, NOW + 15 * MINUTE] {
        assert_eq!(at(now), Ok(()));
    }
    for now in [0, NOW - 15 * MINUTE - 1, NOW + 15 * MINUTE + 1, u64::MAX] {
        assert_eq!(at(now), Err(AuthError::RequestTimeTooSkewed), "{now}");
    }
}

/// What cannot be read, or leaves out what must be signed, is refused before
/// anybody looks for the key. It is never a request without a signature.
#[test]
fn a_signature_that_says_too_little_is_refused() {
    let good = get_object().authorization();
    let malformed = |authorization: &str| {
        let claim = get_object().claim_with(authorization, NOW);
        let why = claim.map(|_| ()).unwrap_err();
        assert!(matches!(why, AuthError::Malformed(_)), "{authorization}");
    };
    for (from, to) in [
        ("SignedHeaders=host;", "SignedHeaders="),
        (";x-amz-date", ""),
        (";x-amz-content-sha256", ""),
        ("host;range", "range;host"),
        ("host;range", "host;host;range"),
        ("host;range", "Host;range"),
        ("host;range", "host;if-match;range"),
        ("/20130524/", "/20130525/"),
        ("/s3/", "/iam/"),
        ("/aws4_request", ""),
        ("/us-east-1/", "/"),
        (KEY, ""),
        (",Signature=", ",Signature=0,Signature="),
        (",Signature=", ",Other=0,Signature="),
        (",Signature=", ",Signatur="),
        ("Credential=", "Credential"),
    ] {
        let changed = good.replacen(from, to, 1);
        assert_ne!(changed, good);
        malformed(&changed);
    }
    let unsupported = |example: Example, authorization: &str| {
        let claim = example.claim_with(authorization, NOW);
        let why = claim.map(|_| ()).unwrap_err();
        assert!(matches!(why, AuthError::Unsupported(_)), "{authorization}");
    };
    for other in [
        "",
        "AWS AKID:c2ln",
        "Bearer x",
        "AWS4-ECDSA-P256-SHA256 a=b",
    ] {
        unsupported(get_object(), other);
    }
    // Version 2 or 4 in the URL as well.
    for query in ["Signature=x", "x-amz-signature=x", "AWSAccessKeyId=x"] {
        let mut twice = get_object();
        twice.uri = format!("/test.txt?{query}");
        unsupported(twice, &good);
    }
    for hash in ["", "abcd", "STREAMING-AWS4-ECDSA-P256-SHA256-PAYLOAD"] {
        let mut example = get_object();
        example.set("x-amz-content-sha256", hash);
        unsupported(example, &good);
    }
    for (name, value) in [
        ("x-amz-date", "20130524T0000Z"),
        ("x-amz-date", "Fri, 24 May 2013 00:00:00 GMT"),
    ] {
        let mut example = get_object();
        example.set(name, value);
        let why = example.judge().map(|_| ()).unwrap_err();
        assert!(matches!(why, AuthError::Malformed(_)), "{value}");
    }
    // Twice, or without being signed.
    for (name, value) in [
        ("x-amz-date", TIME),
        ("x-amz-content-sha256", EMPTY),
        ("x-amz-meta-owner", "me"),
        // Signed as `bytes=0-9,20-29`, it would be read as `bytes=0-9`.
        ("range", "20-29"),
    ] {
        let why = get_object().with(name, value).judge();
        let why = why.map(|_| ()).unwrap_err();
        assert!(matches!(why, AuthError::Malformed(_)), "{name}");
    }
    // The handlers read a space, whatever the signer meant.
    let mut plus = list();
    "/?max-keys=2&prefix=a+b".clone_into(&mut plus.uri);
    let why = plus.judge().map(|_| ()).unwrap_err();
    assert!(matches!(why, AuthError::Malformed(_)));
}

#[test]
fn a_request_without_a_signature_is_told_apart() {
    let headers = headers(&[("host", HOST), ("x-amz-date", TIME)]);
    let uri = "/test.txt?prefix=X-Amz-Signature".parse().unwrap();
    assert!(claim(&Method::GET, &uri, &headers, NOW).unwrap().is_none());
}

/// HTTP/2 has the host with the target and not in a header.
#[test]
fn the_host_may_come_with_the_target() {
    let mut example = get_object();
    example.headers.retain(|(name, _)| *name != "host");
    let why = example.judge().map(|_| ()).unwrap_err();
    assert!(matches!(why, AuthError::Malformed(_)));
    example.uri = format!("https://{HOST}/test.txt");
    assert!(example.judge().is_ok());
}

// ---------------------------------------------------------------------------
// Signed URLs
// ---------------------------------------------------------------------------

const URL: &str = "/test.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256\
    &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
    &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
    &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404";

fn open(url: &str, more: &[(&'static str, &str)], now_ms: u64) -> Result<SignedBody, AuthError> {
    let mut all = vec![("host", HOST)];
    all.extend(more);
    let claim = claim(&Method::GET, &url.parse().unwrap(), &headers(&all), now_ms)?;
    claim.expect("there is a signature").verify(SECRET)
}

#[test]
fn the_signed_url_of_s3_is_taken_until_it_expires() {
    let day = 24 * 60 * MINUTE;
    for now in [NOW - 15 * MINUTE, NOW, NOW + day - 1] {
        let judged = open(URL, &[], now);
        assert!(matches!(judged, Ok(SignedBody::Unsigned)), "{judged:?}");
    }
    for now in [NOW + day, u64::MAX] {
        assert_eq!(open(URL, &[], now).unwrap_err(), AuthError::Expired);
    }
    assert_eq!(
        open(URL, &[], NOW - 15 * MINUTE - 1).unwrap_err(),
        AuthError::RequestTimeTooSkewed
    );
}

#[test]
fn a_changed_url_is_refused() {
    for (from, to) in [
        ("/test.txt", "/test2.txt"),
        ("Expires=86400", "Expires=86401"),
        ("&X-Amz-Signed", "&versionId=1&X-Amz-Signed"),
        ("us-east-1", "eu-west-1"),
        ("Signature=a", "Signature=b"),
    ] {
        let judged = open(&URL.replacen(from, to, 1), &[], NOW);
        assert_eq!(
            judged.unwrap_err(),
            AuthError::SignatureDoesNotMatch,
            "{to}"
        );
    }
    for (from, to) in [
        ("Expires=86400", "Expires=604801"),
        ("Expires=86400", "Expires=0"),
        ("Expires=86400", "Expires=%2B86400"),
        ("&X-Amz-Expires=86400", ""),
        ("&X-Amz-Expires", "&X-Amz-Expires=1&X-Amz-Expires"),
        ("&X-Amz-Date", "&x-amz-date"),
        ("&X-Amz-Signature", "&x-amz-signature"),
        ("SignedHeaders=host", "SignedHeaders=range"),
    ] {
        let why = open(&URL.replacen(from, to, 1), &[], NOW).unwrap_err();
        assert!(matches!(why, AuthError::MalformedUrl(_)), "{to}: {why:?}");
    }
    let of_4a = URL.replacen("AWS4-HMAC", "AWS4-ECDSA-P256", 1);
    for url in [of_4a.as_str(), "/k?AWSAccessKeyId=a&Expires=1&Signature=b"] {
        let why = open(url, &[], NOW).unwrap_err();
        let AuthError::Unsupported(text) = why else {
            panic!("{url}: {why:?}");
        };
        assert!(text.contains("Signature Version 4"), "{text}");
    }
}

/// A header that nobody signed must not tell the server what to do with a
/// signed URL, nor look as if it held the body to something.
#[test]
fn an_unsigned_amazon_header_beside_a_signed_url_is_refused() {
    let tagging = open(URL, &[("x-amz-tagging", "a=b")], NOW).unwrap_err();
    assert!(matches!(tagging, AuthError::MalformedUrl(_)));
    let hash = open(URL, &[("x-amz-content-sha256", EMPTY)], NOW).unwrap_err();
    assert!(matches!(hash, AuthError::Unsupported(_)));
}
