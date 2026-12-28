//! XDR (External Data Representation) codec for NFS wire protocol.
//!
//! Shared by NFSv3 and NFSv4.2. Implements RFC 4506 encoding for
//! the subset of types needed by the NFS procedures.
//!
//! XDR is big-endian, 4-byte aligned. Strings and opaque data are
//! length-prefixed and padded to 4-byte boundaries.

use std::io::{self, Read, Write};

/// Maximum NFS frame size (16 MB) to prevent OOM from malicious headers.
const MAX_NFS_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// XDR encoder — writes big-endian, 4-byte-aligned data.
pub struct XdrWriter {
    buf: Vec<u8>,
}

impl XdrWriter {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(1024),
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn write_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn write_bool(&mut self, v: bool) {
        self.write_u32(u32::from(v));
    }

    /// Write opaque data with length prefix, padded to 4-byte boundary.
    pub fn write_opaque(&mut self, data: &[u8]) {
        self.write_u32(data.len() as u32);
        self.buf.extend_from_slice(data);
        let pad = (4 - (data.len() % 4)) % 4;
        for _ in 0..pad {
            self.buf.push(0);
        }
    }

    /// Write a fixed-length opaque (no length prefix, still padded).
    pub fn write_opaque_fixed(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        let pad = (4 - (data.len() % 4)) % 4;
        for _ in 0..pad {
            self.buf.push(0);
        }
    }

    /// Write a string (same as opaque in XDR).
    pub fn write_string(&mut self, s: &str) {
        self.write_opaque(s.as_bytes());
    }
}

/// XDR decoder — reads big-endian, 4-byte-aligned data.
#[derive(Clone)]
pub struct XdrReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> XdrReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    /// What was not read yet.
    #[must_use]
    pub fn rest(&self) -> &'a [u8] {
        self.data.get(self.pos..).unwrap_or_default()
    }

    pub fn read_u32(&mut self) -> io::Result<u32> {
        if self.remaining() < 4 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "xdr: u32"));
        }
        let v = u32::from_be_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }

    pub fn read_u64(&mut self) -> io::Result<u64> {
        let hi = self.read_u32()? as u64;
        let lo = self.read_u32()? as u64;
        Ok((hi << 32) | lo)
    }

    pub fn read_i32(&mut self) -> io::Result<i32> {
        self.read_u32().map(|v| v as i32)
    }

    /// Read a strict XDR boolean (RFC 4506 §4.4: encoded as the value
    /// 0 or 1 — anything else is malformed).
    pub fn read_bool(&mut self) -> io::Result<bool> {
        match self.read_u32()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("RFC 4506 §4.4: bool must be 0 or 1, got {v}"),
            )),
        }
    }

    /// Read variable-length opaque data (RFC 4506 §4.10).
    /// Length-prefixed payload, padded with zero bytes to a 4-byte
    /// boundary. Pad bytes are mandatory; truncation past the
    /// payload but before the pad is a wire error.
    pub fn read_opaque(&mut self) -> io::Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        let pad = (4 - (len % 4)) % 4;
        if self.remaining() < len + pad {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "RFC 4506 §4.10: opaque payload+pad truncated",
            ));
        }
        let data = self.data[self.pos..self.pos + len].to_vec();
        self.pos += len + pad;
        Ok(data)
    }

    /// Read fixed-length opaque data (RFC 4506 §4.9). No length
    /// prefix; pad bytes (0..3) follow to round to a 4-byte boundary
    /// and MUST be present.
    pub fn read_opaque_fixed(&mut self, len: usize) -> io::Result<Vec<u8>> {
        let pad = (4 - (len % 4)) % 4;
        if self.remaining() < len + pad {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "RFC 4506 §4.9: fixed opaque payload+pad truncated",
            ));
        }
        let data = self.data[self.pos..self.pos + len].to_vec();
        self.pos += len + pad;
        Ok(data)
    }

    /// Read a string (RFC 4506 §4.11 — same wire shape as opaque).
    pub fn read_string(&mut self) -> io::Result<String> {
        let bytes = self.read_opaque()?;
        String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Read a length-bounded XDR string (`string<MAX>` in the spec
    /// grammar). Errors if the encoded length exceeds `max`.
    pub fn read_string_max(&mut self, max: usize) -> io::Result<String> {
        // Peek the length without committing the read.
        if self.remaining() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "xdr: string len",
            ));
        }
        let len = u32::from_be_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]) as usize;
        if len > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("xdr: string<{max}> got len={len}"),
            ));
        }
        self.read_string()
    }
}

/// RFC 5531 §8.2 — `opaque_auth.body` is `opaque<400>`. The 400-byte
/// cap is a hard MUST: any longer body is a wire-protocol error.
pub const RFC5531_OPAQUE_AUTH_BODY_MAX: usize = 400;

/// ONC RPC `opaque_auth` value (RFC 5531 §8.2).
#[derive(Debug, Clone)]
pub struct OpaqueAuth {
    pub flavor: u32,
    pub body: Vec<u8>,
}

impl OpaqueAuth {
    /// Decode an `opaque_auth` per RFC 5531 §8.2. Enforces the hard
    /// 400-byte cap on the body (`opaque<400>`).
    pub fn decode(r: &mut XdrReader<'_>) -> io::Result<Self> {
        let flavor = r.read_u32()?;
        let body = r.read_opaque()?;
        if body.len() > RFC5531_OPAQUE_AUTH_BODY_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "RFC 5531 §8.2: opaque_auth body must be \
                     <= {RFC5531_OPAQUE_AUTH_BODY_MAX} bytes; got {}",
                    body.len()
                ),
            ));
        }
        Ok(Self { flavor, body })
    }

    /// Strict variant: also rejects an `AUTH_NONE` (flavor=0) value
    /// with a non-empty body, per RFC 1057 §9.1's recommendation.
    /// Real clients always emit length=0 for `AUTH_NONE`; a non-zero
    /// length is treated as malformed.
    pub fn decode_strict(r: &mut XdrReader<'_>) -> io::Result<Self> {
        let v = Self::decode(r)?;
        if v.flavor == 0 && !v.body.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RFC 1057 §9.1: AUTH_NONE body must be empty",
            ));
        }
        Ok(v)
    }
}

/// ONC RPC message header (RFC 5531).
#[derive(Debug, Clone)]
pub struct RpcCallHeader {
    pub xid: u32,
    pub program: u32,
    pub version: u32,
    pub procedure: u32,
}

/// ONC RPC reply status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcReplyStatus {
    Accepted,
    Denied,
}

impl RpcCallHeader {
    /// Decode an ONC RPC call header from XDR (RFC 5531 §9).
    /// Enforces the 400-byte `opaque_auth.body` cap on both the
    /// credential and verifier (§8.2).
    pub fn decode(r: &mut XdrReader<'_>) -> io::Result<Self> {
        Self::decode_with_flavor(r).map(|(header, _)| header)
    }

    /// The same, and the flavor of the credential. What a credential says of who the
    /// client is stays unread: it proves nothing (ADR-059 D3).
    pub(crate) fn decode_with_flavor(r: &mut XdrReader<'_>) -> io::Result<(Self, u32)> {
        let header = Self::decode_first(r)?;
        // Credential + verifier — typed parse enforces the §8.2
        // 400-byte body cap.
        let flavor = OpaqueAuth::decode(r)?.flavor;
        let _verf = OpaqueAuth::decode(r)?;
        Ok((header, flavor))
    }

    /// The same without the credential and the verifier, which stay unread.
    pub(crate) fn decode_first(r: &mut XdrReader<'_>) -> io::Result<Self> {
        let xid = r.read_u32()?;
        let msg_type = r.read_u32()?;
        if msg_type != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected RPC CALL (0)",
            ));
        }
        let rpc_version = r.read_u32()?;
        if rpc_version != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported RPC version {rpc_version}"),
            ));
        }
        let program = r.read_u32()?;
        let version = r.read_u32()?;
        let procedure = r.read_u32()?;
        Ok(Self {
            xid,
            program,
            version,
            procedure,
        })
    }
}

/// The number of the user that the call `message` says it is of (`AUTH_SYS`). It proves
/// nothing, and only a client's own files are shown to it by that.
pub(crate) fn auth_sys_uid(message: &[u8]) -> Option<u32> {
    const AUTH_SYS: u32 = 1;
    let mut r = XdrReader::new(message);
    for _ in 0..6 {
        r.read_u32().ok()?;
    }
    let says = OpaqueAuth::decode(&mut r).ok()?;
    let mut body = XdrReader::new(&says.body);
    body.read_u32().ok()?; // stamp
    body.read_opaque().ok()?; // the machine's name
    let uid = body.read_u32().ok()?;
    // The highest is nobody's: `chown` takes it for "as it was".
    (says.flavor == AUTH_SYS && uid != u32::MAX).then_some(uid)
}

/// The answer to a call whose credential does not do: `why` is an `auth_stat` of RFC 5531.
pub(crate) fn auth_error(xid: u32, why: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_u32(xid);
    // REPLY, MSG_DENIED, AUTH_ERROR
    for word in [1, 1, 1, why] {
        w.write_u32(word);
    }
    w.into_bytes()
}

/// Encode an ONC RPC accepted reply header.
pub fn encode_reply_accepted(w: &mut XdrWriter, xid: u32, accept_stat: u32) {
    w.write_u32(xid); // XID
    w.write_u32(1); // REPLY
    w.write_u32(0); // MSG_ACCEPTED
                    // NULL verifier
    w.write_u32(0); // AUTH_NONE
    w.write_u32(0); // verifier body length
    w.write_u32(accept_stat); // SUCCESS=0, PROG_UNAVAIL=1, etc.
}

/// Read a Record Marking (RM) framed message from a TCP stream.
pub fn read_rm_message<R: Read>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let mut hdr = [0u8; 4];
        reader.read_exact(&mut hdr)?;
        let fragment_header = u32::from_be_bytes(hdr);
        let last = (fragment_header & 0x8000_0000) != 0;
        let len = (fragment_header & 0x7FFF_FFFF) as usize;

        // Cap frame size to prevent OOM from malicious headers (C-ADV-1).
        if buf.len() + len > MAX_NFS_FRAME_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "NFS frame exceeds 16MB limit",
            ));
        }

        let start = buf.len();
        buf.resize(start + len, 0);
        reader.read_exact(&mut buf[start..])?;

        if last {
            break;
        }
    }
    Ok(buf)
}

/// Write a Record Marking framed message to a TCP stream.
pub fn write_rm_message<W: Write>(writer: &mut W, data: &[u8]) -> io::Result<()> {
    let header = 0x8000_0000 | (data.len() as u32);
    writer.write_all(&header.to_be_bytes())?;
    writer.write_all(data)?;
    writer.flush()
}

/// Async variant of [`read_rm_message`] for the tokio-native NFS server. No more than the
/// first `keep` bytes are kept, and memory is taken as they arrive: what a header announces
/// need not come.
pub async fn read_rm_message_async<R>(reader: &mut R, keep: usize) -> io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    /// A WRITE, and what is said beside the data.
    const USUAL: usize = (1 << 20) + 4096;
    let mut buf = Vec::new();
    let mut whole = 0;
    loop {
        let fragment_header = reader.read_u32().await?;
        let last = (fragment_header & 0x8000_0000) != 0;
        let len = (fragment_header & 0x7FFF_FFFF) as usize;
        whole += len;
        if whole > MAX_NFS_FRAME_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "NFS frame exceeds 16MB limit",
            ));
        }
        let kept = len.min(keep - buf.len());
        buf.reserve(kept.min(USUAL));
        let mut part = (&mut *reader).take(kept as u64);
        let mut got = part.read_to_end(&mut buf).await? as u64;
        let mut rest = (&mut *reader).take((len - kept) as u64);
        got += tokio::io::copy(&mut rest, &mut tokio::io::sink()).await?;
        if got < len as u64 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if last {
            return Ok(buf);
        }
    }
}

/// Async variant of [`write_rm_message`].
pub async fn write_rm_message_async<W>(writer: &mut W, data: &[u8]) -> io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let header = 0x8000_0000 | (data.len() as u32);
    writer.write_all(&header.to_be_bytes()).await?;
    writer.write_all(data).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn xdr_u32_roundtrip() {
        let mut w = XdrWriter::new();
        w.write_u32(42);
        w.write_u32(0xDEAD_BEEF);

        let bytes = w.into_bytes();
        let mut r = XdrReader::new(&bytes);
        assert_eq!(r.read_u32().unwrap(), 42);
        assert_eq!(r.read_u32().unwrap(), 0xDEAD_BEEF);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn xdr_string_roundtrip() {
        let mut w = XdrWriter::new();
        w.write_string("hello");

        let bytes = w.into_bytes();
        let mut r = XdrReader::new(&bytes);
        assert_eq!(r.read_string().unwrap(), "hello");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn xdr_opaque_padded() {
        let mut w = XdrWriter::new();
        w.write_opaque(&[1, 2, 3]); // 3 bytes → padded to 4

        let bytes = w.into_bytes();
        assert_eq!(bytes.len(), 4 + 4); // 4 length + 3 data + 1 pad

        let mut r = XdrReader::new(&bytes);
        assert_eq!(r.read_opaque().unwrap(), vec![1, 2, 3]);
    }
}
