//! RFC 9289 and ADR-059 D3: how a connection begins on a listener with TLS.
//!
//! A Linux client asks in the clear whether there is TLS, by a NULL call with the flavor
//! `AUTH_TLS`, and shakes hands when it is told `STARTTLS`. For `NFSv3` it also asks for the
//! root's handle in the clear, by the MOUNT protocol. Other clients begin with the
//! handshake. Nothing else is answered before it, and nothing that came before it counts
//! after it.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::ServerConfig;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

use crate::nfs3_mount::MOUNT3_PROGRAM;
use crate::nfs_gss::{unix_seconds, Gss, MAX_INIT, RPCSEC_GSS};
use crate::nfs_xdr::{
    auth_error, encode_reply_accepted, write_rm_message_async, RpcCallHeader, XdrReader, XdrWriter,
};
use crate::places::{Places, Source, OF_AN_ADDRESS};

pub(crate) const NFS_PROGRAM: u32 = 100_003;
/// The flavor by which a client asks for TLS (RFC 9289 §4.1).
pub(crate) const AUTH_TLS: u32 = 7;
/// `auth_stat` of RFC 5531 §9.
pub(crate) const AUTH_BADCRED: u32 = 1;
pub(crate) const AUTH_TOOWEAK: u32 = 5;

/// The first byte of a TLS record with a handshake. As an RPC it would be the beginning of
/// a fragment of more than 300 MB.
const TLS_HANDSHAKE: u8 = 0x16;
/// The most that a call in the clear may be, but for one that makes a context of Kerberos
/// ([`MAX_INIT`]). The longest is an `MNT` with its path.
const MAX_CLEAR: usize = 1024;
/// How long the part in the clear may take. Linux allows itself 10 s for the handshake.
const CLEAR_WAIT: Duration = Duration::from_secs(10);
const HANDSHAKE_WAIT: Duration = Duration::from_secs(20);

/// What a call is answered with before there is TLS; `None` if it needs TLS.
pub(crate) type InTheClear<'a> =
    &'a (dyn Fn(&RpcCallHeader, &[u8], bool) -> Option<Vec<u8>> + Sync);

/// How much of a call says whether it can be of the longer kind: its header, up to the flavor.
const TELLS: usize = 28;

/// What may be asked for next.
enum Next {
    Call(Vec<u8>),
    Handshake(Vec<u8>),
    End(Vec<u8>),
}

/// The door of one listener with TLS.
pub(crate) struct Opening {
    acceptor: TlsAcceptor,
    places: Places<Source>,
}

impl Opening {
    pub(crate) fn new(tls: &ServerConfig) -> Self {
        let mut tls = tls.clone();
        // RFC 9289 §5. A client that names no protocol is served too, as Linux does not.
        tls.alpn_protocols = vec![b"sunrpc".to_vec()];
        // Every connection shows its certificate.
        tls.send_tls13_tickets = 0;
        tls.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        Self {
            acceptor: TlsAcceptor::from(Arc::new(tls)),
            places: Places::new(OF_AN_ADDRESS),
        }
    }

    /// `stream` with TLS, and its place among those of its address that nobody has judged yet.
    /// `None` if it ended before that, as it may: a client asks only for a handle, or whether
    /// anybody is there.
    pub(crate) async fn open(
        &self,
        mut stream: TcpStream,
        peer: SocketAddr,
        clear: InTheClear<'_>,
        gss: Option<&Gss>,
    ) -> io::Result<Option<(TlsStream<TcpStream>, OwnedSemaphorePermit)>> {
        let place = self.places.take(Source::of(peer.ip())).await;
        let place = place.ok_or_else(|| late("too many connections of this address"))?;
        let ready = tokio::time::timeout(CLEAR_WAIT, before_tls(&mut stream, clear, gss)).await;
        if !ready.map_err(|_| late("no handshake was asked for"))?? {
            return Ok(None);
        }
        let shaken = tokio::time::timeout(HANDSHAKE_WAIT, self.acceptor.accept(stream)).await;
        shaken
            .map_err(|_| late("the handshake took too long"))?
            .map(|stream| Some((stream, place)))
    }
}

fn late(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, why)
}

/// Answer what may be asked in the clear. Is a handshake what comes next?
async fn before_tls(
    stream: &mut TcpStream,
    clear: InTheClear<'_>,
    gss: Option<&Gss>,
) -> io::Result<bool> {
    let mut first = [0];
    if stream.peek(&mut first).await? == 0 {
        return Ok(false);
    }
    if first == [TLS_HANDSHAKE] {
        return Ok(true);
    }
    while let Some(message) = clear_call(stream, gss.is_some()).await? {
        match next(&message, clear, gss).await? {
            Next::Call(answer) => write_rm_message_async(stream, &answer).await?,
            Next::Handshake(answer) => {
                write_rm_message_async(stream, &answer).await?;
                return Ok(true);
            }
            Next::End(answer) => {
                write_rm_message_async(stream, &answer).await?;
                stream.shutdown().await?;
                return Ok(false);
            }
        }
    }
    Ok(false)
}

/// The next call: one fragment, and a short one. `None` if the client is gone.
async fn clear_call(stream: &mut TcpStream, tickets: bool) -> io::Result<Option<Vec<u8>>> {
    let mut head = [0; 4];
    match stream.read_exact(&mut head).await {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    };
    let head = u32::from_be_bytes(head);
    let length = usize::try_from(head & 0x7FFF_FFFF).unwrap_or(usize::MAX);
    let too_long = || {
        let why = "a call in the clear is too long";
        io::Error::new(io::ErrorKind::InvalidData, why)
    };
    let most = if tickets { MAX_INIT } else { MAX_CLEAR };
    if head & 0x8000_0000 == 0 || length > most {
        return Err(too_long());
    }
    let mut message = vec![0; length.min(MAX_CLEAR)];
    stream.read_exact(&mut message).await?;
    if length > MAX_CLEAR {
        let flavor = XdrReader::new(&message[TELLS - 4..]).read_u32()?;
        let header = RpcCallHeader::decode_first(&mut XdrReader::new(&message))?;
        if !Gss::may_begin(&header, flavor) {
            return Err(too_long());
        }
        message.resize(length, 0);
        stream.read_exact(&mut message[MAX_CLEAR..]).await?;
    }
    Ok(Some(message))
}

async fn next(message: &[u8], clear: InTheClear<'_>, gss: Option<&Gss>) -> io::Result<Next> {
    let (header, flavor) = RpcCallHeader::decode_with_flavor(&mut XdrReader::new(message))?;
    let known = [NFS_PROGRAM, MOUNT3_PROGRAM].contains(&header.program);
    Ok(match (flavor, header.procedure) {
        (AUTH_TLS, 0) if known => {
            let mut w = XdrWriter::new();
            // The xid, REPLY, MSG_ACCEPTED, a verifier of AUTH_NONE that says it, SUCCESS.
            for word in [header.xid, 1, 0, 0] {
                w.write_u32(word);
            }
            w.write_opaque(b"STARTTLS");
            w.write_u32(0);
            Next::Handshake(w.into_bytes())
        }
        (AUTH_TLS, _) => Next::End(auth_error(header.xid, AUTH_BADCRED)),
        (RPCSEC_GSS, _) => {
            let begun = match gss {
                Some(gss) => gss.begin(&header, message, unix_seconds()).await,
                None => None,
            };
            match begun {
                Some(answer) => Next::Call(answer),
                None => Next::End(auth_error(header.xid, AUTH_TOOWEAK)),
            }
        }
        (_, 0) if known => Next::Call(null(&header)),
        _ => {
            let tickets = match gss {
                Some(gss) if header.program == MOUNT3_PROGRAM => {
                    gss.has_realm().await.unwrap_or(true)
                }
                _ => false,
            };
            match clear(&header, message, tickets) {
                Some(answer) => Next::Call(answer),
                None => Next::End(auth_error(header.xid, AUTH_TOOWEAK)),
            }
        }
    })
}

/// The answer to a NULL, by which `mount` finds out which versions there are.
fn null(header: &RpcCallHeader) -> Vec<u8> {
    let (low, high) = match header.program {
        NFS_PROGRAM => (3, 4),
        _ => (3, 3),
    };
    let mut w = XdrWriter::new();
    if (low..=high).contains(&header.version) {
        encode_reply_accepted(&mut w, header.xid, 0);
    } else {
        encode_reply_accepted(&mut w, header.xid, 2); // PROG_MISMATCH
        w.write_u32(low);
        w.write_u32(high);
    }
    w.into_bytes()
}
