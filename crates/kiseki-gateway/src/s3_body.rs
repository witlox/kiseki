//! The body of an S3 upload: taken out of its `aws-chunked` framing, and
//! compared with the length and the checksum that the client gives for it.
//!
//! AWS SDKs frame a body that they send as a stream:
//!
//! ```text
//! <size in hex>[;chunk-signature=<hex>]\r\n
//! <that many bytes>\r\n
//! ...
//! 0[;chunk-signature=<hex>]\r\n
//! [x-amz-checksum-crc32:<base64>\r\n]
//! [x-amz-trailer-signature:<hex>\r\n]
//! \r\n
//! ```
//!
//! The signatures are compared if the signature of the request holds the body
//! to them ([`SignedBody`]).

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use base64::Engine as _;

use crate::s3_auth::{AuthError, Chain, SignedBody};

/// What the client is told: a status, the code of S3 and a text.
pub(crate) type Wrong = (StatusCode, &'static str, String);

fn wrong(code: &'static str, why: impl Into<String>) -> Wrong {
    (StatusCode::BAD_REQUEST, code, why.into())
}

/// The longest line between two chunks. One with a signature takes 85 bytes and
/// the size.
const MAX_LINE: usize = 1024;

/// The most lines after the last chunk. Clients send one or two.
const MAX_TRAILERS: usize = 16;

const CHECKSUM: &str = "x-amz-checksum-";

const TRAILER_SIGNATURE: &str = "x-amz-trailer-signature";

/// Whether there is a framing around the bytes of the object.
fn is_framed(headers: &HeaderMap) -> bool {
    let has = |name, what: fn(&str) -> bool| {
        let mut all = headers.get_all(name).iter();
        all.any(|v| v.to_str().is_ok_and(what))
    };
    has("content-encoding", |v| {
        let mut all = v.split(',').map(str::trim);
        all.any(|e| e.eq_ignore_ascii_case("aws-chunked"))
    }) || has("x-amz-content-sha256", |v| v.starts_with("STREAMING-"))
}

fn refused(e: &AuthError) -> Wrong {
    let (status, code, why) = e.answer();
    (status, code, why.into())
}

/// The bytes of the object that the client sent. `signed` is what the
/// signature of the request says about the body.
///
/// # Errors
/// The body is not what the client says that it is. Nothing is to be stored.
pub(crate) fn object_bytes(
    headers: &HeaderMap,
    body: Bytes,
    signed: SignedBody,
) -> Result<Bytes, Wrong> {
    let chain = match signed {
        SignedBody::Unsigned => None,
        SignedBody::Hash(hash) if crate::s3_auth::sha256(&body).as_ref() == hash => None,
        SignedBody::Hash(_) => {
            return Err(wrong(
                "XAmzContentSHA256Mismatch",
                "x-amz-content-sha256 is not the hash of the content that was received",
            ))
        }
        SignedBody::Chunks(chain) => Some(chain),
    };
    let mut sums = Vec::new();
    for (name, value) in headers {
        if let Some(algorithm) = name.as_str().strip_prefix(CHECKSUM) {
            // These say something about the checksum.
            if !matches!(algorithm, "algorithm" | "type" | "mode") {
                sums.push(Sum::new(algorithm, value.as_bytes())?);
            }
        }
    }
    let data = if chain.is_some() || is_framed(headers) {
        let (data, trailer) = unframed(&body, chain)?;
        check_length(headers, data.len())?;
        for (name, value) in &trailer {
            if let Some(algorithm) = name.strip_prefix(CHECKSUM) {
                sums.push(Sum::new(algorithm, value.as_bytes())?);
            }
        }
        // Without the checksum that it announced, nothing would be compared.
        let announced = headers.get_all("x-amz-trailer").iter();
        let announced = announced.filter_map(|v| v.to_str().ok());
        for name in announced.flat_map(|v| v.split(',')).map(str::trim) {
            if !trailer.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
                let why = format!("the trailer {name} is missing");
                return Err(wrong("MalformedTrailerError", why));
            }
        }
        Bytes::from(data)
    } else {
        body
    };
    // As S3 does it. Each one would be computed over the whole body.
    if sums.len() > 1 {
        return Err(wrong("InvalidRequest", "more than one checksum was given"));
    }
    for sum in sums {
        if sum.algorithm.of(&data) != sum.value {
            return Err(wrong(
                "BadDigest",
                "the checksum does not match the content that was received",
            ));
        }
    }
    Ok(data)
}

fn check_length(headers: &HeaderMap, length: usize) -> Result<(), Wrong> {
    let Some(said) = headers.get("x-amz-decoded-content-length") else {
        return Err((
            StatusCode::LENGTH_REQUIRED,
            "MissingContentLength",
            "x-amz-decoded-content-length is missing".into(),
        ));
    };
    let said = said.to_str().ok().and_then(|v| v.trim().parse().ok());
    if said == Some(length) {
        return Ok(());
    }
    Err(wrong(
        "IncompleteBody",
        "the body does not have the length that x-amz-decoded-content-length says",
    ))
}

type Trailer = Vec<(String, String)>;

/// The bytes in the chunks, and the names (in lower case) and values after them.
fn unframed(body: &[u8], mut chain: Option<Box<Chain>>) -> Result<(Vec<u8>, Trailer), Wrong> {
    let incomplete = || wrong("IncompleteBody", "the chunks of the body cannot be read");
    let mut data = Vec::with_capacity(body.len());
    let mut rest = body;
    loop {
        let line = take_line(&mut rest).ok_or_else(incomplete)?;
        let (size, extension) = line.split_once(';').unwrap_or((line, ""));
        // `from_str_radix` takes a sign.
        let is_hex = !size.is_empty() && size.bytes().all(|b| b.is_ascii_hexdigit());
        let size = usize::from_str_radix(size, 16).ok().filter(|_| is_hex);
        let size = size.ok_or_else(incomplete)?;
        let (chunk, after) = rest.split_at_checked(size).ok_or_else(incomplete)?;
        if let Some(chain) = &mut chain {
            let signature = extension.strip_prefix("chunk-signature=");
            let signature = signature.ok_or_else(|| refused(&AuthError::SignatureDoesNotMatch))?;
            chain.chunk(chunk, signature).map_err(|e| refused(&e))?;
        }
        if size == 0 {
            break;
        }
        data.extend_from_slice(chunk);
        rest = after.strip_prefix(b"\r\n").ok_or_else(incomplete)?;
    }
    let mut trailer = Vec::new();
    // Some clients leave the last empty line out.
    while !rest.is_empty() {
        let line = take_line(&mut rest).ok_or_else(incomplete)?;
        if line.is_empty() {
            break;
        }
        let malformed = || wrong("MalformedTrailerError", "a trailer cannot be read");
        let (name, value) = line.split_once(':').ok_or_else(malformed)?;
        if trailer.len() == MAX_TRAILERS {
            return Err(wrong("MalformedTrailerError", "too many trailers"));
        }
        trailer.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    if !rest.is_empty() {
        return Err(incomplete());
    }
    if let Some(chain) = chain {
        check_trailer(&chain, &trailer)?;
    }
    Ok((data, trailer))
}

/// Whether the lines after the last chunk are those that were signed.
fn check_trailer(chain: &Chain, trailer: &Trailer) -> Result<(), Wrong> {
    if !chain.has_trailer() {
        let none = trailer.is_empty();
        return none.then_some(()).ok_or_else(|| {
            let why = "a trailer that x-amz-content-sha256 does not announce";
            wrong("MalformedTrailerError", why)
        });
    }
    let Some(((TRAILER_SIGNATURE, signature), lines)) = trailer
        .split_last()
        .map(|((name, value), lines)| ((name.as_str(), value), lines))
    else {
        return Err(refused(&AuthError::SignatureDoesNotMatch));
    };
    let mut signed = String::new();
    for (name, value) in lines {
        signed.extend([name, ":", value, "\n"]);
    }
    chain.trailer(&signed, signature).map_err(|e| refused(&e))
}

/// The text up to the next line end, which is taken out of `rest` with it.
fn take_line<'a>(rest: &mut &'a [u8]) -> Option<&'a str> {
    let look = &rest[..rest.len().min(MAX_LINE)];
    let end = look.windows(2).position(|w| w == b"\r\n")?;
    let line = std::str::from_utf8(&rest[..end]).ok()?;
    *rest = &rest[end + 2..];
    Some(line)
}

/// A checksum that the client gives.
struct Sum {
    algorithm: Algorithm,
    value: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Algorithm {
    Crc32,
    Crc32c,
    Crc64Nvme,
    Sha1,
    Sha256,
}

impl Sum {
    fn new(algorithm: &str, value: &[u8]) -> Result<Self, Wrong> {
        let algorithm = match algorithm {
            "crc32" => Algorithm::Crc32,
            "crc32c" => Algorithm::Crc32c,
            "crc64nvme" => Algorithm::Crc64Nvme,
            "sha1" => Algorithm::Sha1,
            "sha256" => Algorithm::Sha256,
            other => {
                return Err((
                    StatusCode::NOT_IMPLEMENTED,
                    "NotImplemented",
                    format!("the checksum {other} is not supported"),
                ))
            }
        };
        let value = base64::engine::general_purpose::STANDARD.decode(value);
        let value = value.map_err(|_| wrong("InvalidRequest", "a checksum is not base64"))?;
        Ok(Self { algorithm, value })
    }
}

impl Algorithm {
    fn of(self, data: &[u8]) -> Vec<u8> {
        use aws_lc_rs::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY, SHA256};
        match self {
            Self::Crc32 => crc32fast::hash(data).to_be_bytes().to_vec(),
            Self::Crc32c => crc32c::crc32c(data).to_be_bytes().to_vec(),
            Self::Crc64Nvme => crc64_nvme(data).to_be_bytes().to_vec(),
            Self::Sha1 => digest(&SHA1_FOR_LEGACY_USE_ONLY, data).as_ref().to_vec(),
            Self::Sha256 => digest(&SHA256, data).as_ref().to_vec(),
        }
    }
}

/// What a byte does to the CRC-64/NVME, if 0 to 7 bytes come after it.
static CRC64_NVME: [[u64; 256]; 8] = {
    // The polynomial of the NVM Express specification, bits reversed.
    const POLYNOMIAL: u64 = 0x9a6c_9329_ac4b_c9b5;
    let mut table = [[0; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u64;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (POLYNOMIAL * (crc & 1));
            bit += 1;
        }
        table[0][byte] = crc;
        byte += 1;
    }
    let mut after = 1;
    while after < 8 {
        let mut byte = 0;
        while byte < 256 {
            let crc = table[after - 1][byte];
            table[after][byte] = (crc >> 8) ^ table[0][(crc & 0xff) as usize];
            byte += 1;
        }
        after += 1;
    }
    table
};

fn crc64_nvme(data: &[u8]) -> u64 {
    let mut crc = u64::MAX;
    let mut words = data.chunks_exact(8);
    for word in &mut words {
        let mut mixed = crc.to_le_bytes();
        for (m, byte) in mixed.iter_mut().zip(word) {
            *m ^= byte;
        }
        crc = 0;
        for (after, byte) in mixed.iter().rev().enumerate() {
            crc ^= CRC64_NVME[after][usize::from(*byte)];
        }
    }
    for byte in words.remainder() {
        let low = crc.to_le_bytes()[0] ^ byte;
        crc = (crc >> 8) ^ CRC64_NVME[0][usize::from(low)];
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(all: &[(&'static str, &str)]) -> HeaderMap {
        let all = all.iter().map(|(name, value)| {
            let name = axum::http::HeaderName::from_static(name);
            (name, value.parse().unwrap())
        });
        all.collect()
    }

    fn code(got: Result<Bytes, Wrong>) -> &'static str {
        got.map_or_else(|(_, code, _)| code, |_| "taken")
    }

    /// The check values of the algorithms are those of `123456789`.
    #[test]
    fn the_checksums_are_the_known_ones() {
        let of = |a: Algorithm| crate::s3_auth::hex_encode(&a.of(b"123456789"));
        assert_eq!(of(Algorithm::Crc32), "cbf43926");
        assert_eq!(of(Algorithm::Crc32c), "e3069283");
        assert_eq!(of(Algorithm::Crc64Nvme), "ae8b14860a799888");
        assert_eq!(
            of(Algorithm::Sha1),
            "f7c3bc1d808e04732adf679965ccc34ca7ae3441"
        );
        let sha256 = "15e2b0d3c33891ebb0f1ef609ec419420c20e320ce94c65fbc8c3312448eb225";
        assert_eq!(of(Algorithm::Sha256), sha256);
    }

    /// Eight bytes at a time give what one at a time gives.
    #[test]
    fn the_long_way_round_is_the_same() {
        let data: Vec<u8> = (0..100_u8).map(|i| i.wrapping_mul(37)).collect();
        for length in 0..data.len() {
            let mut crc = u64::MAX;
            for byte in &data[..length] {
                let low = crc.to_le_bytes()[0] ^ byte;
                crc = (crc >> 8) ^ CRC64_NVME[0][usize::from(low)];
            }
            assert_eq!(crc64_nvme(&data[..length]), !crc, "{length}");
        }
    }

    /// The examples in the S3 documentation, "Signature calculations: transfer
    /// payload in multiple chunks", and the same with a trailer: 65 kB and 1 kB
    /// of `a`.
    fn example(kind: &str, seed: &str, chunks: [&str; 3], trailer: &str) -> (HeaderMap, Vec<u8>) {
        let mut body = Vec::new();
        for (length, signature) in [65_536, 1_024, 0].into_iter().zip(chunks) {
            body.extend(format!("{length:x};chunk-signature={signature}\r\n").bytes());
            body.extend(vec![b'a'; length]);
            if length > 0 {
                body.extend(b"\r\n");
            }
        }
        body.extend(format!("{trailer}\r\n").bytes());
        let mut signed = "content-encoding;content-length;host;x-amz-content-sha256;x-amz-date;\
                          x-amz-decoded-content-length;x-amz-storage-class"
            .to_owned();
        let mut all = vec![
            ("host", "s3.amazonaws.com"),
            ("x-amz-date", "20130524T000000Z"),
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ("x-amz-content-sha256", kind),
            ("content-encoding", "aws-chunked"),
            ("x-amz-decoded-content-length", "66560"),
        ];
        if trailer.is_empty() {
            assert_eq!(body.len(), 66_824);
            all.push(("content-length", "66824"));
        } else {
            all.push(("x-amz-trailer", "x-amz-checksum-crc32c"));
            signed = signed.replace("content-length;host", "host") + ";x-amz-trailer";
        }
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,\
             SignedHeaders={signed},Signature={seed}"
        );
        all.push(("authorization", &authorization));
        (headers(&all), body)
    }

    fn plain() -> (HeaderMap, Vec<u8>) {
        let chunks = [
            "ad80c730a21e5b8d04586a2213dd63b9a0e99e0e2307b0ade35a65485a288648",
            "0055627c9e194cb4542bae2aa5492e3c1575bbb81b612b7d234b86a503ef5497",
            "b6c6ea8a5354eaf15b3cb7646744f4275b71ea724fed81ceb9323e279d449df9",
        ];
        let seed = "4f232c4386841ef735655705268965c44a0e4690baa4adea153f7db9fa80a0a9";
        example("STREAMING-AWS4-HMAC-SHA256-PAYLOAD", seed, chunks, "")
    }

    fn with_trailer() -> (HeaderMap, Vec<u8>) {
        let chunks = [
            "b474d8862b1487a5145d686f57f013e54db672cee1c953b3010fb58501ef5aa2",
            "1c1344b170168f8e65b41376b44b20fe354e373826ccbbe2c1d40a8cae51e5c7",
            "2ca2aba2005185cf7159c6277faf83795951dd77a3a99e6e65d5c9f85863f992",
        ];
        let seed = "106e2a8a18243abcf37539882f36619c00e2dfc72633413f02d3b74544bfeb8e";
        let trailer = "x-amz-checksum-crc32c:sOO8/Q==\r\nx-amz-trailer-signature:\
                       d81f82fc3505edab99d459891051a732e8730629a2e4a59689829ca17fe2e435\r\n";
        let kind = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER";
        example(kind, seed, chunks, trailer)
    }

    /// Signs nothing itself: takes the seed's signature from the header.
    fn signed_bytes(headers: &HeaderMap, body: Vec<u8>) -> Result<Bytes, Wrong> {
        const NOW: u64 = 1_369_353_600_000;
        let uri = "/examplebucket/chunkObject.txt".parse().unwrap();
        let claim = crate::s3_auth::claim(&axum::http::Method::PUT, &uri, headers, NOW);
        let claim = claim.unwrap().expect("there is a signature");
        let signed = claim.verify("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY");
        object_bytes(headers, body.into(), signed.unwrap())
    }

    #[test]
    fn signed_chunks_are_put_together() {
        for (headers, body) in [plain(), with_trailer()] {
            let got = signed_bytes(&headers, body.clone()).unwrap();
            assert!(got == vec![b'a'; 66_560]);
            // A request without a signature that is looked at.
            let got = object_bytes(&headers, body.into(), SignedBody::Unsigned);
            assert!(got.unwrap() == vec![b'a'; 66_560]);
        }
    }

    /// Whatever somebody on the way changes, nothing is stored.
    #[test]
    fn changed_chunks_are_refused() {
        const REFUSED: &str = "SignatureDoesNotMatch";
        let changed = |(headers, body): (HeaderMap, Vec<u8>), from: &str, to: &str| {
            let at = body.windows(from.len()).position(|w| w == from.as_bytes());
            let at = at.expect(from);
            let mut other = body[..at].to_vec();
            other.extend(to.bytes());
            other.extend(&body[at + from.len()..]);
            code(signed_bytes(&headers, other))
        };
        // The content, in the first chunk and in the last.
        assert_eq!(changed(plain(), "8648\r\na", "8648\r\nb"), REFUSED);
        assert_eq!(changed(plain(), "a\r\n0;", "b\r\n0;"), REFUSED);
        // A signature: another one, none, or something else in its place.
        assert_eq!(
            changed(plain(), "0;chunk-signature=b", "0;chunk-signature=c"),
            REFUSED
        );
        assert_eq!(
            changed(plain(), "10000;chunk-signature=", "10000;"),
            REFUSED
        );
        let none =
            ";chunk-signature=b6c6ea8a5354eaf15b3cb7646744f4275b71ea724fed81ceb9323e279d449df9";
        assert_eq!(changed(plain(), none, ""), REFUSED);
        // The checksum in the trailer, its signature, or both gone.
        assert_eq!(changed(with_trailer(), "sOO8", "sOO9"), REFUSED);
        assert_eq!(
            changed(with_trailer(), "signature:d8", "signature:d9"),
            REFUSED
        );
        let signature = "x-amz-trailer-signature:d81f82fc3505edab99d459891051a732e8730629a2e4a59689829ca17fe2e435\r\n";
        assert_eq!(changed(with_trailer(), signature, ""), REFUSED);
        // One that the head of the request does not announce.
        let more = "9df9\r\nx-amz-checksum-crc32c:sOO8/Q==\r\n";
        let got = changed(plain(), "9df9\r\n", more);
        assert_eq!(got, "MalformedTrailerError");
        // The last chunks left out.
        let (headers, body) = plain();
        let second = body.windows(4).position(|w| w == b"400;").unwrap();
        let cut = signed_bytes(&headers, body[..second].to_vec());
        assert_eq!(code(cut), "IncompleteBody");
        // The same, closed with the end that a whole body has.
        let end = body.windows(5).position(|w| w == b"\r\n0;c").unwrap();
        let closed = [&body[..second], &body[end + 2..]].concat();
        assert_eq!(code(signed_bytes(&headers, closed)), REFUSED);
    }

    #[test]
    fn a_plain_body_has_the_hash_that_was_signed() {
        let hash: [u8; 32] = crate::s3_auth::sha256(b"mine").as_ref().try_into().unwrap();
        let send = |body: &'static str| {
            let got = object_bytes(&HeaderMap::new(), body.into(), SignedBody::Hash(hash));
            code(got)
        };
        assert_eq!(send("mine"), "taken");
        assert_eq!(send("theirs"), "XAmzContentSHA256Mismatch");
    }

    #[test]
    fn the_checksum_after_the_chunks_is_compared() {
        let headers = headers(&[
            ("content-encoding", "gzip, aws-chunked"),
            ("x-amz-content-sha256", "STREAMING-UNSIGNED-PAYLOAD-TRAILER"),
            ("x-amz-decoded-content-length", "9"),
            ("x-amz-trailer", "x-amz-checksum-crc32"),
        ]);
        let send = |body: &'static str| object_bytes(&headers, body.into(), SignedBody::Unsigned);
        let whole = "5\r\n12345\r\n4\r\n6789\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\r\n";
        assert_eq!(send(whole).unwrap(), "123456789");
        let no_empty_line = "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n";
        assert_eq!(send(no_empty_line).unwrap(), "123456789");
        let signed = "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\
                      x-amz-trailer-signature:63bd\r\n\r\n";
        assert_eq!(send(signed).unwrap(), "123456789");
        for (body, expected) in [
            // One byte is another one.
            (
                "9\r\n123456780\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\r\n",
                "BadDigest",
            ),
            (
                "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32:?\r\n\r\n",
                "InvalidRequest",
            ),
            ("9\r\n123456789\r\n0\r\n\r\n", "MalformedTrailerError"),
            (
                "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32\r\n\r\n",
                "MalformedTrailerError",
            ),
            (
                "9\r\n123456789\r\n0\r\nx-amz-checksum-md2:aa==\r\n\r\n",
                "NotImplemented",
            ),
            // Both are right, but a small body could ask for much work.
            (
                "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\
                 x-amz-checksum-crc32:y/Q5Jg==\r\n\r\n",
                "InvalidRequest",
            ),
        ] {
            assert_eq!(code(send(body)), expected, "{body:?}");
        }
    }

    /// Nothing of a body that is cut off or damaged is stored.
    #[test]
    fn a_broken_framing_is_refused() {
        let with = |length: &str| {
            headers(&[
                ("content-encoding", "aws-chunked"),
                ("x-amz-decoded-content-length", length),
            ])
        };
        let send =
            |body: &'static [u8]| code(object_bytes(&with("5"), body.into(), SignedBody::Unsigned));
        assert_eq!(send(b"5\r\n12345\r\n0\r\n\r\n"), "taken");
        for body in [
            &b""[..],
            b"5",
            b"5\r\n123",
            b"5\r\n12345",
            b"5\r\n12345\r\n",
            b"5\r\n1234567\r\n0\r\n\r\n",
            b"5\r\n12345670\r\n\r\n",
            b"+5\r\n12345\r\n0\r\n\r\n",
            b"\r\n12345\r\n0\r\n\r\n",
            b"5 \r\n12345\r\n0\r\n\r\n",
            b"ffffffffffffffff\r\n12345\r\n0\r\n\r\n",
            b"fffffffffffffffff\r\n12345\r\n0\r\n\r\n",
            b"\xff\r\n12345\r\n0\r\n\r\n",
            // Another request, or another length than it said.
            b"5\r\n12345\r\n0\r\n\r\n5",
            b"4\r\n1234\r\n0\r\n\r\n",
            b"12345",
        ] {
            assert_eq!(send(body), "IncompleteBody", "{body:?}");
        }
        for length in ["6", "", "-5", "five"] {
            let got = object_bytes(
                &with(length),
                "5\r\n12345\r\n0\r\n\r\n".into(),
                SignedBody::Unsigned,
            );
            assert_eq!(code(got), "IncompleteBody", "{length}");
        }
        let without = headers(&[("content-encoding", "aws-chunked")]);
        let got = object_bytes(&without, "0\r\n\r\n".into(), SignedBody::Unsigned);
        assert_eq!(code(got), "MissingContentLength");
        let empty = object_bytes(&with("0"), "0\r\n\r\n".into(), SignedBody::Unsigned);
        assert_eq!(empty.unwrap(), "");
    }

    #[test]
    fn the_checksum_of_a_plain_body_is_compared() {
        let with = |name, value| headers(&[(name, value)]);
        let right = with("x-amz-checksum-crc64nvme", "rosUhgp5mIg=");
        assert_eq!(
            object_bytes(&right, "123456789".into(), SignedBody::Unsigned).unwrap(),
            "123456789"
        );
        assert_eq!(
            code(object_bytes(
                &right,
                "12345678".into(),
                SignedBody::Unsigned
            )),
            "BadDigest"
        );
        let about = with("x-amz-checksum-algorithm", "CRC32");
        assert_eq!(
            object_bytes(&about, "1".into(), SignedBody::Unsigned).unwrap(),
            "1"
        );
        assert_eq!(
            object_bytes(&HeaderMap::new(), "1".into(), SignedBody::Unsigned).unwrap(),
            "1"
        );
    }

    /// Each line takes memory, and each is compared with the announced ones.
    #[test]
    fn many_trailers_are_not_read() {
        let framed = headers(&[
            ("content-encoding", "aws-chunked"),
            ("x-amz-decoded-content-length", "0"),
        ]);
        let with = |lines: usize| {
            let body = format!("0\r\n{}\r\n", "b:\r\n".repeat(lines));
            code(object_bytes(&framed, body.into(), SignedBody::Unsigned))
        };
        assert_eq!(with(MAX_TRAILERS), "taken");
        assert_eq!(with(MAX_TRAILERS + 1), "MalformedTrailerError");
    }
}
