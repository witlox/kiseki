//! Reads whole objects, part by part. The nodes open them, or, in a bucket that the two admins
//! opened for it, this client does (`I-NG6c`, ADR-042 §10.1).

use std::time::Duration;

use kiseki_common::ids::{ChunkId, CompositionId, NamespaceId, OrgId};
use kiseki_common::tenancy::SERVER_ONLY;
use kiseki_crypto::aead::Aead;
use kiseki_crypto::compress::unpack;
use kiseki_crypto::object_key::open_with_dek;
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use zeroize::Zeroizing;

use crate::native::TcpFramedClientError;

/// As much as is asked for at once of what the nodes open.
const PART: u64 = 8 << 20;

/// An answer that takes longer is dropped: somebody may have been told since that nobody gets
/// keys any more.
const WITHIN: Duration = Duration::from_secs(60);

/// How long to wait before a node that cannot answer now is asked again.
const AGAIN_AFTER: Duration = Duration::from_secs(1);

/// The pieces of an answer have no more content than that, also once they are unpacked (ADR-042
/// §10.1, B3).
const MOST: u64 = 64 << 20;

/// Who answers requests of the native service, by the framed binding.
#[async_trait::async_trait]
pub trait Answers: Send + Sync {
    /// What goes with the answer to `verb`, and the bytes that come behind it.
    ///
    /// # Errors
    /// It is refused, or there is no answer.
    async fn answer(
        &self,
        verb: &'static str,
        asked: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), TcpFramedClientError>;
}

/// One object, from its beginning to its end.
pub struct ObjectReader<S> {
    server: S,
    tenant: OrgId,
    namespace: NamespaceId,
    name: String,
    opens_here: bool,
    /// What the first answer was about: the object, and how long it is if that was said.
    is: Option<(CompositionId, Option<u64>)>,
    at: u64,
    is_done: bool,
    /// Why the last try of the part that is asked for gave nothing.
    last_reason: Option<String>,
}

impl<S: Answers> ObjectReader<S> {
    /// With `opens_here` the nodes are asked for sealed content and its keys, and for nothing
    /// else.
    pub fn new(
        server: S,
        (tenant, namespace): (OrgId, NamespaceId),
        name: &str,
        opens_here: bool,
    ) -> Self {
        Self {
            server,
            tenant,
            namespace,
            name: name.to_owned(),
            opens_here,
            is: None,
            at: 0,
            is_done: false,
            last_reason: None,
        }
    }

    /// What comes next, in order. None at the end.
    ///
    /// # Errors
    /// Why there is no more, for a person to read. What came before is then of no use.
    pub async fn next(&mut self) -> Result<Option<Vec<Vec<u8>>>, String> {
        if self.is_done {
            return Ok(None);
        }
        let part = tokio::time::timeout(WITHIN, self.ask()).await;
        let part = part.map_err(|_| match self.last_reason.take() {
            Some(why) => format!("there was no whole answer within a minute. The last try: {why}"),
            None => "there was no whole answer within a minute".to_owned(),
        })??;
        self.last_reason = None;
        Ok(Some(part))
    }

    async fn ask(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let control = Some(np::ControlFields {
            tenant_id: Some(pb::OrgId {
                value: self.tenant.0.to_string(),
            }),
            idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
            ..Default::default()
        });
        let namespace_id = Some(pb::NamespaceId {
            value: self.namespace.0.to_string(),
        });
        let id = self.is.map(|(id, _)| pb::CompositionId {
            value: id.0.to_string(),
        });
        let name = || self.name.clone();
        if self.opens_here {
            use np::read_sealed_request::Key;
            let asked = np::ReadSealedRequest {
                control,
                namespace_id,
                key: Some(id.map_or_else(|| Key::Name(name()), Key::CompositionId)),
                from: self.at,
            };
            let (answer, _) = self.answer("read_sealed", &asked).await?;
            // It has keys.
            let answer = Zeroizing::new(answer);
            self.opened(postcard::from_bytes(&answer).map_err(unreadable)?)
        } else {
            use np::get_object_request::Key;
            let asked = np::GetObjectRequest {
                control,
                namespace_id,
                key: Some(id.map_or_else(|| Key::Name(name()), Key::CompositionId)),
                range_start: self.at,
                range_end: self.at + PART,
            };
            let (answer, content) = self.answer("get_object", &asked).await?;
            let answer: np::GetObjectResponse =
                postcard::from_bytes(&answer).map_err(unreadable)?;
            self.is_of(answer.etag.as_ref(), None)?;
            let len = content.len() as u64;
            if len > PART {
                return Err(unreadable("more than was asked for"));
            }
            self.at += len;
            self.is_done = len < PART;
            Ok(vec![content])
        }
    }

    async fn answer<Q: serde::Serialize + Sync>(
        &mut self,
        verb: &'static str,
        asked: &Q,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        let asked = postcard::to_allocvec(asked).map_err(|e| e.to_string())?;
        loop {
            let why = match self.server.answer(verb, asked.clone()).await {
                Ok(answer) => return Ok(answer),
                Err(why) => why,
            };
            let (status, reason) = match why {
                TcpFramedClientError::ServerError { status, reason } => (status, reason),
                why @ TcpFramedClientError::WireDecode(_) => return Err(why.to_string()),
                // Nothing is changed by it, so it can be asked of another connection.
                TcpFramedClientError::Io(_)
                | TcpFramedClientError::ConnectionClosed
                | TcpFramedClientError::NotSent => (WireStatus::Unavailable, why.to_string()),
            };
            let has_begun = self.is.is_some();
            return Err(match status {
                WireStatus::Unavailable => {
                    self.last_reason = Some(reason);
                    tokio::time::sleep(AGAIN_AFTER).await;
                    continue;
                }
                WireStatus::NotFound if has_begun => {
                    "the object was replaced or removed while it was read".to_owned()
                }
                WireStatus::UnknownVerb => format!("the server does not know {verb}: it is older"),
                _ if reason == SERVER_ONLY && has_begun => {
                    "the bucket was closed while the object was read: clients get no keys any more"
                        .to_owned()
                }
                _ if reason == SERVER_ONLY => "clients get no keys in this bucket. An admin of \
                     the tenant and one of the cluster have to allow it; without --decrypt-here \
                     the nodes decrypt"
                    .to_owned(),
                _ => reason,
            });
        }
    }

    /// Each answer has to be about the same object.
    fn is_of(&mut self, etag: Option<&np::Etag>, size: Option<u64>) -> Result<(), String> {
        let id = etag.and_then(|etag| uuid::Uuid::from_slice(&etag.value).ok());
        let id = CompositionId(id.ok_or_else(|| unreadable("it does not say of what it is"))?);
        if *self.is.get_or_insert((id, size)) == (id, size) {
            Ok(())
        } else {
            Err(unreadable("it is about another object"))
        }
    }

    /// The content of the pieces. Nothing that the answer says of them is taken on trust.
    fn opened(&mut self, answer: np::ReadSealedResponse) -> Result<Vec<Vec<u8>>, String> {
        let np::ReadSealedResponse {
            etag,
            size,
            mut pieces,
        } = answer;
        let keys: Vec<_> = pieces
            .iter_mut()
            .map(|piece| Zeroizing::new(std::mem::take(&mut piece.dek)))
            .collect();
        self.is_of(etag.as_ref(), Some(size))?;
        if pieces.is_empty() && self.at < size {
            return Err(unreadable("it has nothing, and this is not the end"));
        }
        let long = pieces
            .iter()
            .try_fold(0, |sum: u64, piece| sum.checked_add(piece.length));
        if long.is_none_or(|long| long > MOST) {
            return Err(unreadable("there is more in it than in any answer"));
        }
        let aead = Aead::new();
        let mut content = Vec::with_capacity(pieces.len());
        for (piece, key) in pieces.iter().zip(&keys) {
            let ends = self.at.checked_add(piece.length);
            let ends = ends.filter(|ends| *ends <= size && *ends > self.at);
            let Some(ends) = ends.filter(|_| piece.start == self.at) else {
                return Err(unreadable("a piece is not where the one before it ends"));
            };
            content.push(open(&aead, piece, key)?);
            self.at = ends;
        }
        self.is_done = self.at >= size;
        Ok(content)
    }
}

fn open(aead: &Aead, piece: &np::SealedPiece, key: &[u8]) -> Result<Vec<u8>, String> {
    let is_wrong = |_| unreadable("a piece is not made as pieces are");
    let mut dek = Zeroizing::new([0; 32]);
    if key.len() != dek.len() {
        return Err(unreadable("a key is not one"));
    }
    dek.copy_from_slice(key);
    let chunk = ChunkId(piece.chunk_id[..].try_into().map_err(is_wrong)?);
    let nonce = piece.nonce[..].try_into().map_err(is_wrong)?;
    let tag = piece.tag[..].try_into().map_err(is_wrong)?;
    let content = open_with_dek(aead, &dek, &chunk, nonce, tag, &piece.ciphertext);
    let content = content.map_err(|_| "a piece of the object does not open: it is damaged")?;
    let content = if piece.compressed {
        let len = usize::try_from(piece.length).map_err(unreadable)?;
        unpack(&content, len).map_err(|e| e.to_string())?
    } else {
        content
    };
    if content.len() as u64 != piece.length {
        return Err(unreadable("a piece is not as long as it says"));
    }
    Ok(content)
}

fn unreadable(why: impl std::fmt::Display) -> String {
    format!("the server's answer is wrong: {why}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_crypto::aead::random_key;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    type Answer = Result<(Vec<u8>, Vec<u8>), (WireStatus, String)>;

    /// Gives one answer after the other, and keeps what it was asked.
    struct Server(Mutex<VecDeque<Answer>>, Mutex<Vec<(&'static str, Vec<u8>)>>);

    #[async_trait::async_trait]
    impl Answers for &Server {
        async fn answer(
            &self,
            verb: &'static str,
            asked: Vec<u8>,
        ) -> Result<(Vec<u8>, Vec<u8>), TcpFramedClientError> {
            self.1.lock().unwrap().push((verb, asked));
            let Some(answer) = self.0.lock().unwrap().pop_front() else {
                return std::future::pending().await;
            };
            answer.map_err(|(status, reason)| match reason.as_str() {
                "closed" => TcpFramedClientError::ConnectionClosed,
                "not sent" => TcpFramedClientError::NotSent,
                "broken" => TcpFramedClientError::Io(std::io::ErrorKind::BrokenPipe.into()),
                _ => TcpFramedClientError::ServerError { status, reason },
            })
        }
    }

    impl Server {
        fn with(answers: impl IntoIterator<Item = Answer>) -> Self {
            Self(Mutex::new(answers.into_iter().collect()), Mutex::default())
        }

        /// All of the object, as a caller gets it.
        async fn read(&self, opens_here: bool) -> Result<Vec<u8>, String> {
            let of = (
                OrgId(uuid::Uuid::from_u128(7)),
                NamespaceId(uuid::Uuid::from_u128(5)),
            );
            let mut reader = ObjectReader::new(self, of, "k", opens_here);
            let mut all = Vec::new();
            while let Some(part) = reader.next().await? {
                all.extend(part.concat());
            }
            Ok(all)
        }
    }

    fn sealed(start: u64, content: &[u8], compressed: bool) -> np::SealedPiece {
        let inside = if compressed {
            let packed = kiseki_crypto::compress::pack(content).unwrap();
            packed.unwrap().to_vec()
        } else {
            content.to_vec()
        };
        let (dek, chunk) = (random_key().unwrap(), [3; 32]);
        let (mut ciphertext, nonce) = Aead::new().seal(&dek, &inside, &chunk).unwrap();
        let tag = ciphertext.split_off(ciphertext.len() - 16);
        np::SealedPiece {
            start,
            length: content.len() as u64,
            compressed,
            chunk_id: chunk.to_vec(),
            nonce: nonce.to_vec(),
            tag,
            ciphertext,
            dek: dek.to_vec(),
        }
    }

    #[allow(clippy::unnecessary_wraps)] // As the field is.
    fn etag(id: u128) -> Option<np::Etag> {
        let value = uuid::Uuid::from_u128(id).as_bytes().to_vec();
        Some(np::Etag { value })
    }

    #[allow(clippy::unnecessary_wraps)] // As the other answers are.
    fn said(id: u128, size: u64, pieces: Vec<np::SealedPiece>) -> Answer {
        let etag = etag(id);
        let answer = np::ReadSealedResponse { etag, size, pieces };
        Ok((postcard::to_allocvec(&answer).unwrap(), Vec::new()))
    }

    /// Over several answers, compressed or not. What goes on is asked for by the id.
    #[tokio::test]
    async fn an_object_is_opened_piece_by_piece() {
        use np::read_sealed_request::Key;
        let (a, b, c) = (vec![b'a'; 9000], vec![b'b'; 10], vec![b'c'; 5]);
        let first = vec![sealed(0, &a, true), sealed(9000, &b, false)];
        let server = Server::with([
            said(1, 9015, first),
            said(1, 9015, vec![sealed(9010, &c, false)]),
        ]);
        assert_eq!(server.read(true).await.unwrap(), [a, b, c].concat());
        let asked = server.1.lock().unwrap().clone();
        let asked: Vec<_> = asked
            .iter()
            .map(|(verb, asked)| {
                let asked: np::ReadSealedRequest = postcard::from_bytes(asked).unwrap();
                (*verb, asked.key.unwrap(), asked.from)
            })
            .collect();
        let id = pb::CompositionId {
            value: uuid::Uuid::from_u128(1).to_string(),
        };
        let name = Key::Name("k".into());
        assert_eq!(
            asked,
            [
                ("read_sealed", name, 0),
                ("read_sealed", Key::CompositionId(id), 9010)
            ]
        );
        let empty = Server::with([said(1, 0, vec![])]);
        assert_eq!(empty.read(true).await.unwrap(), Vec::<u8>::new());
    }

    /// ADR-042 §10.1, B7: nothing is taken on trust that would make it write something wrong.
    #[tokio::test]
    async fn a_wrong_answer_ends_it() {
        let piece = |start| sealed(start, b"0123", false);
        let changed = |change: fn(&mut np::SealedPiece)| {
            let mut wrong = piece(0);
            change(&mut wrong);
            vec![wrong]
        };
        for (pieces, why) in [
            (vec![], "not the end"),
            (vec![piece(1)], "not where"),
            (vec![piece(0), piece(5)], "not where"),
            (vec![piece(0), piece(0)], "not where"),
            (vec![piece(0), piece(4), piece(8)], "not where"),
            (changed(|p| p.length = 0), "not where"),
            (changed(|p| p.length = u64::MAX), "more in it"),
            (changed(|p| p.length = 9), "not where"),
            (changed(|p| p.length = 3), "as long as it says"),
            (changed(|p| p.ciphertext[0] ^= 1), "damaged"),
            (changed(|p| p.chunk_id[0] ^= 1), "damaged"),
            (changed(|p| p.dek[0] ^= 1), "damaged"),
            (changed(|p| p.dek.push(0)), "a key"),
            (changed(|p| p.nonce.push(0)), "not made"),
            (changed(|p| p.tag.clear()), "not made"),
            (changed(|p| p.chunk_id.clear()), "not made"),
        ] {
            let told = Server::with([said(1, 8, pieces)]).read(true).await;
            let told = told.unwrap_err();
            assert!(told.contains(why), "{why}: {told}");
        }
        // Packed it is short, and it would take the memory of this machine.
        let half = vec![0; (32 << 20) + 1];
        let pieces = vec![
            sealed(0, &half, true),
            sealed(half.len() as u64, &half, true),
        ];
        let told = Server::with([said(1, 2 * half.len() as u64, pieces)]);
        let told = told.read(true).await.unwrap_err();
        assert!(told.contains("more in it"), "{told}");
        for (id, size) in [(2, 8), (1, 9)] {
            let server = Server::with([said(1, 8, vec![piece(0)]), said(id, size, vec![piece(4)])]);
            assert!(server.read(true).await.unwrap_err().contains("another"));
        }
    }

    /// B7: whoever asks for it knows that it happened: no other request is made.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_told_and_nothing_else_is_tried() {
        let refused = |status, why: &str| Err((status, why.to_owned()));
        let begun = || said(1, 8, vec![sealed(0, b"0123", false)]);
        for (answers, why) in [
            (
                vec![refused(WireStatus::PreconditionFailed, SERVER_ONLY)],
                "have to allow it",
            ),
            (
                vec![
                    begun(),
                    refused(WireStatus::PreconditionFailed, SERVER_ONLY),
                ],
                "closed while",
            ),
            (
                vec![begun(), refused(WireStatus::NotFound, "x")],
                "replaced",
            ),
            (vec![refused(WireStatus::NotFound, "no name")], "no name"),
            (vec![refused(WireStatus::UnknownVerb, "x")], "older"),
            // There is no other answer.
            (
                vec![refused(WireStatus::Unavailable, "x")],
                "within a minute. The last try: x",
            ),
        ] {
            let start = tokio::time::Instant::now();
            let server = Server::with(answers);
            let told = server.read(true).await.unwrap_err();
            assert!(told.contains(why), "{why}: {told}");
            let asked = server.1.lock().unwrap();
            assert!(asked.iter().all(|(verb, _)| *verb == "read_sealed"));
            assert!(start.elapsed() <= Duration::from_secs(61));
        }
        let unavailable = |why| refused(WireStatus::Unavailable, why);
        let later = ["x", "closed", "not sent", "broken"].map(unavailable);
        let later = later.into_iter().chain([begun(), begun()]);
        let server = Server::with(later);
        // The second part is the first again.
        assert!(server.read(true).await.unwrap_err().contains("not where"));
    }

    /// Without the option the nodes open it.
    #[tokio::test]
    async fn an_object_is_read_part_by_part() {
        let whole: Vec<u8> = (0..PART + 5)
            .map(|n| u8::try_from(n % 251).unwrap())
            .collect();
        let (first, last) = whole.split_at(usize::try_from(PART).unwrap());
        let part = |id, data: &[u8]| {
            let answer = np::GetObjectResponse {
                etag: etag(id),
                ..Default::default()
            };
            Ok((postcard::to_allocvec(&answer).unwrap(), data.to_vec()))
        };
        let server = Server::with([part(1, first), part(1, last)]);
        assert_eq!(server.read(false).await.unwrap(), whole);
        let asked = server.1.lock().unwrap().clone();
        let asked: np::GetObjectRequest = postcard::from_bytes(&asked[1].1).unwrap();
        assert_eq!((asked.range_start, asked.range_end), (PART, 2 * PART));
        let server = Server::with([part(1, first), part(2, last)]);
        assert!(server.read(false).await.unwrap_err().contains("another"));
    }
}
