//! Reads whole objects, part by part. The nodes open them, or, in a bucket that the two admins
//! opened for it, this client does (`I-NG6c`, ADR-042 §10.1). Then the content may come over a
//! sealed link (ADR-056).

use std::time::Duration;

use kiseki_common::ids::{ChunkId, CompositionId, NamespaceId, OrgId};
use kiseki_common::tenancy::SERVER_ONLY;
use kiseki_crypto::aead::{is_vouched, Aead};
use kiseki_crypto::compress::unpack;
use kiseki_crypto::object_key::open_with_dek;
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use np::SealedKey;
use zeroize::{Zeroize as _, Zeroizing};

use crate::native::TcpFramedClientError;
use crate::sealed_link::{Ends, Fetcher};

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

/// How the content comes.
pub enum By {
    /// The nodes open it.
    Nodes,
    /// The nodes are asked for sealed content and its keys, and for nothing else.
    Keys,
    /// The same, and the content comes over their sealed links.
    Link(Fetcher),
}

/// One object, from its beginning to its end.
pub struct ObjectReader<S> {
    server: S,
    tenant: OrgId,
    namespace: NamespaceId,
    name: String,
    by: By,
    /// What the first answer was about: the object, and how long it is if that was said.
    is: Option<(CompositionId, Option<u64>)>,
    at: u64,
    is_done: bool,
    /// Why the last try of the part that is asked for gave nothing.
    last_reason: Option<String>,
    /// And the last one at a sealed link, if it came so far.
    link_reason: Option<String>,
}

impl<S: Answers> ObjectReader<S> {
    /// Nothing of it is asked for yet.
    pub fn new(server: S, (tenant, namespace): (OrgId, NamespaceId), name: &str, by: By) -> Self {
        Self {
            server,
            tenant,
            namespace,
            name: name.to_owned(),
            by,
            is: None,
            at: 0,
            is_done: false,
            last_reason: None,
            link_reason: None,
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
        let (last, link) = (self.last_reason.take(), self.link_reason.take());
        let part = part.map_err(|_| {
            let mut told = "there was no whole answer within a minute".to_owned();
            if let Some(why) = last {
                told = format!("{told}. The last try: {why}");
            }
            if let Some(why) = link {
                told = format!("{told}. The last one at a sealed link: {why}");
            }
            told
        })??;
        Ok(Some(part))
    }

    async fn ask(&mut self) -> Result<Vec<Vec<u8>>, String> {
        match self.by {
            By::Nodes => self.ask_nodes().await,
            By::Keys => {
                let (answer, _) = self.answer("read_sealed", &self.sealed()).await?;
                // It has keys.
                let answer = Zeroizing::new(answer);
                self.opened(postcard::from_bytes(&answer).map_err(unreadable)?)
            }
            By::Link(_) => loop {
                let (answer, _) = self.answer("read_sealed_keys", &self.sealed()).await?;
                let answer = Zeroizing::new(answer);
                let answer = postcard::from_bytes(&answer).map_err(unreadable)?;
                match self.fetched(answer).await {
                    Ok(answer) => return self.opened(answer),
                    Err(Ends::ForGood(why)) => return Err(why),
                    Err(Ends::AskAnew(why)) => self.link_reason = Some(why),
                }
                tokio::time::sleep(AGAIN_AFTER).await;
            },
        }
    }

    #[allow(clippy::unnecessary_wraps)] // As the field is.
    fn control(&self) -> Option<np::ControlFields> {
        Some(np::ControlFields {
            tenant_id: Some(pb::OrgId {
                value: self.tenant.0.to_string(),
            }),
            idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
            ..Default::default()
        })
    }

    #[allow(clippy::unnecessary_wraps)] // As the field is.
    fn in_namespace(&self) -> Option<pb::NamespaceId> {
        Some(pb::NamespaceId {
            value: self.namespace.0.to_string(),
        })
    }

    /// What the first answer was about.
    fn id(&self) -> Option<pb::CompositionId> {
        self.is.map(|(id, _)| pb::CompositionId {
            value: id.0.to_string(),
        })
    }

    fn sealed(&self) -> np::ReadSealedRequest {
        use np::read_sealed_request::Key;
        let name = || Key::Name(self.name.clone());
        np::ReadSealedRequest {
            control: self.control(),
            namespace_id: self.in_namespace(),
            key: Some(self.id().map_or_else(name, Key::CompositionId)),
            from: self.at,
        }
    }

    async fn ask_nodes(&mut self) -> Result<Vec<Vec<u8>>, String> {
        use np::get_object_request::Key;
        let name = || Key::Name(self.name.clone());
        let asked = np::GetObjectRequest {
            control: self.control(),
            namespace_id: self.in_namespace(),
            key: Some(self.id().map_or_else(name, Key::CompositionId)),
            range_start: self.at,
            range_end: self.at + PART,
        };
        let (answer, content) = self.answer("get_object", &asked).await?;
        let answer: np::GetObjectResponse = postcard::from_bytes(&answer).map_err(unreadable)?;
        self.is_of(answer.etag.as_ref(), None)?;
        let len = content.len() as u64;
        if len > PART {
            return Err(unreadable("more than was asked for"));
        }
        self.at += len;
        self.is_done = len < PART;
        Ok(vec![content])
    }

    /// The answer with its ciphertexts, as the node sent them: whoever changes one on the way,
    /// even with its key, cannot make the seal.
    async fn fetched(
        &mut self,
        answer: np::ReadSealedKeysResponse,
    ) -> Result<np::ReadSealedResponse, Ends> {
        let wrong = |why: &str| Ends::ForGood(unreadable(why));
        let seal_key = Zeroizing::new(answer.seal_key);
        let mut said = Said(answer.pieces);
        let (mut seals, mut lens) = (Vec::new(), Vec::new());
        for is in &said.0 {
            if is.piece.is_none() {
                return Err(wrong("a piece is missing"));
            }
            let seal = <[u8; 16]>::try_from(&is.seal[..]);
            seals.push(seal.map_err(|_| wrong("a seal is not one"))?);
            lens.push(is.stored as usize);
        }
        let whole = |pieces| np::ReadSealedResponse {
            etag: answer.etag,
            size: answer.size,
            pieces,
        };
        if lens.is_empty() {
            return Ok(whole(Vec::new()));
        }
        if lens.iter().map(|len| *len as u64).sum::<u64>() > MOST {
            return Err(wrong("there is more in it than in any answer"));
        }
        let mut key = Zeroizing::new([0; 32]);
        if seal_key.len() != key.len() {
            return Err(wrong("the key of the seals is not one"));
        }
        key.copy_from_slice(&seal_key);
        let ticket = answer.ticket.try_into();
        let ticket = ticket.map_err(|_| wrong("the ticket is not one"))?;
        let By::Link(link) = &mut self.by else {
            return Err(wrong("nobody asked for it"));
        };
        let fetched = link.fetch(&answer.address, ticket, &lens).await?;
        for (place, (sealed, seal)) in (0..).zip(fetched.iter().zip(&seals)) {
            if !is_vouched(&key, place, sealed, seal) {
                return Err(Ends::ForGood(format!(
                    "what came over the sealed link at {} is not what the node sent",
                    answer.address
                )));
            }
        }
        let pieces = std::mem::take(&mut said.0).into_iter().zip(fetched);
        let pieces = pieces.filter_map(|(is, ciphertext)| {
            let piece = is.piece?;
            Some(np::SealedPiece {
                ciphertext,
                ..piece
            })
        });
        Ok(whole(pieces.collect()))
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

/// The first half of an answer. Its keys are wiped if the second one does not come.
struct Said(Vec<SealedKey>);

impl Drop for Said {
    fn drop(&mut self) {
        let pieces = self.0.iter_mut().filter_map(|is| is.piece.as_mut());
        pieces.for_each(|piece| piece.dek.zeroize());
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

    pub(super) type Answer = Result<(Vec<u8>, Vec<u8>), (WireStatus, String)>;

    /// Gives one answer after the other, and keeps what it was asked.
    pub(super) struct Server(Mutex<VecDeque<Answer>>, Mutex<Vec<(&'static str, Vec<u8>)>>);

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
        pub(super) fn with(answers: impl IntoIterator<Item = Answer>) -> Self {
            Self(Mutex::new(answers.into_iter().collect()), Mutex::default())
        }

        /// All of the object, as a caller gets it.
        async fn read(&self, opens_here: bool) -> Result<Vec<u8>, String> {
            self.read_by(if opens_here { By::Keys } else { By::Nodes })
                .await
        }

        /// The verbs.
        pub(super) fn asked(&self) -> Vec<&'static str> {
            self.1
                .lock()
                .unwrap()
                .iter()
                .map(|(verb, _)| *verb)
                .collect()
        }

        pub(super) async fn read_by(&self, by: By) -> Result<Vec<u8>, String> {
            let of = (
                OrgId(uuid::Uuid::from_u128(7)),
                NamespaceId(uuid::Uuid::from_u128(5)),
            );
            let mut reader = ObjectReader::new(self, of, "k", by);
            let mut all = Vec::new();
            while let Some(part) = reader.next().await? {
                all.extend(part.concat());
            }
            Ok(all)
        }
    }

    pub(super) fn sealed(start: u64, content: &[u8], compressed: bool) -> np::SealedPiece {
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

#[cfg(test)]
mod link_tests {
    use super::tests::{sealed, Server};
    use super::*;
    use crate::sealed_link::tests::{fetcher, Node};
    use kiseki_crypto::aead::{random_key, vouch};
    use kiseki_proto::attestation::Answer as Said;

    type Keys = np::ReadSealedKeysResponse;

    /// The answer for these pieces with the ticket `n`, and what the link sends for it.
    fn apart(n: u8, size: u64, pieces: Vec<np::SealedPiece>, at: &str) -> (Keys, Vec<u8>) {
        let key = random_key().unwrap();
        let mut sent = vec![Said::Taken as u8];
        let pieces = (0..).zip(pieces).map(|(place, mut piece)| {
            let ciphertext = std::mem::take(&mut piece.ciphertext);
            sent.extend(&ciphertext);
            SealedKey {
                piece: Some(piece),
                stored: u32::try_from(ciphertext.len()).unwrap(),
                seal: vouch(&key, place, &ciphertext).unwrap().to_vec(),
            }
        });
        let pieces = pieces.collect();
        let value = uuid::Uuid::from_u128(1).as_bytes().to_vec();
        let keys = Keys {
            etag: Some(np::Etag { value }),
            size,
            pieces,
            ticket: vec![n; 32],
            address: at.to_owned(),
            seal_key: key.to_vec(),
        };
        (keys, sent)
    }

    fn two(from: u64) -> Vec<np::SealedPiece> {
        let long = [b'a'; 9000];
        vec![
            sealed(from, &long, true),
            sealed(from + 9000, b"end", false),
        ]
    }

    async fn read(links: Vec<Vec<Vec<u8>>>, answers: Vec<Keys>) -> Result<Vec<u8>, String> {
        let node = Node::says(links).await;
        let server = Server::with(answers.into_iter().map(|mut keys| {
            keys.address.clone_from(&node.address);
            Ok((postcard::to_allocvec(&keys).unwrap(), Vec::new()))
        }));
        let read = server.read_by(By::Link(fetcher().await)).await;
        let asked = server.asked();
        assert!(asked.iter().all(|verb| *verb == "read_sealed_keys"));
        read
    }

    /// Two answers over one link, and one that is asked for again as its ticket was over.
    #[tokio::test]
    async fn the_content_comes_over_the_link() {
        let whole = [&[b'a'; 9000][..], b"end"].concat();
        let (first, sent) = apart(1, 18_006, two(0), "");
        let (second, rest) = apart(2, 18_006, two(9003), "");
        let over = vec![vec![Said::Unknown as u8]];
        let links = vec![over, vec![sent, rest]];
        let (gone, _) = apart(3, 18_006, two(0), "");
        let got = read(links, vec![gone, first, second]).await;
        assert_eq!(got.unwrap(), [&whole[..], &whole].concat());
        let (empty, _) = apart(1, 0, vec![], "");
        assert_eq!(read(vec![], vec![empty]).await.unwrap(), b"");
    }

    /// Who has the key of a piece can make another that opens. It is not taken.
    #[tokio::test]
    async fn what_is_changed_on_the_way_is_not_taken() {
        let forged = {
            let mut piece = sealed(0, b"0123", false);
            let dek = Zeroizing::new(<[u8; 32]>::try_from(&piece.dek[..]).unwrap());
            let chunk = [3; 32];
            // That a tag is the same can be made too. Here it comes with the answer.
            let (mut other, nonce) = Aead::new().seal(&dek, b"4567", &chunk).unwrap();
            piece.tag = other.split_off(4);
            piece.nonce = nonce.to_vec();
            (piece, other)
        };
        let (piece, other) = forged;
        let (keys, _) = apart(1, 4, vec![piece], "");
        let sent = [&[Said::Taken as u8], &other[..]].concat();
        // Two that change places.
        let pieces = || vec![sealed(0, b"0123", false), sealed(4, b"4567", false)];
        let (both, mut changed) = apart(1, 8, pieces(), "");
        changed[1..].rotate_left(4);
        for (keys, sent) in [(keys, sent), (both, changed)] {
            let why = read(vec![vec![sent]], vec![keys]).await.unwrap_err();
            assert!(why.contains("not what the node sent"), "{why}");
        }
    }

    /// The last reason of the node does not hide that the link gave nothing.
    #[tokio::test]
    async fn after_a_minute_both_reasons_are_told() {
        let (mut keys, _) = apart(1, 9003, two(0), "");
        keys.address = Node::says(vec![vec![vec![Said::Unknown as u8]]])
            .await
            .address;
        let keys = Ok((postcard::to_allocvec(&keys).unwrap(), Vec::new()));
        let busy = Err((WireStatus::Unavailable, "no room".to_owned()));
        let server = Server::with([keys, busy]);
        let by = By::Link(fetcher().await);
        let read = tokio::spawn(async move { server.read_by(by).await });
        // Until the link has answered, time goes on by itself.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        tokio::time::pause();
        let why = read.await.unwrap().unwrap_err();
        assert!(why.contains("no room") && why.contains("not good"), "{why}");
    }

    #[tokio::test]
    async fn a_wrong_answer_ends_it_before_a_link_is_made() {
        for (change, why) in [
            (
                (|keys| keys.seal_key.clear()) as fn(&mut Keys),
                "key of the seals",
            ),
            (|keys| keys.ticket.push(0), "ticket"),
            (|keys| keys.pieces[0].seal.clear(), "a seal"),
            (|keys| keys.pieces[1].piece = None, "missing"),
            (|keys| keys.pieces[1].stored = 64 << 20, "more in it"),
            (|keys| keys.pieces.clear(), "not the end"),
        ] {
            let (mut keys, _) = apart(1, 9003, two(0), "");
            change(&mut keys);
            let told = read(vec![], vec![keys]).await.unwrap_err();
            assert!(told.contains(why), "{why}: {told}");
        }
    }

    /// B7: the command ends, and TLS is not taken instead.
    #[tokio::test]
    async fn a_refusal_ends_it() {
        let (keys, _) = apart(1, 9003, two(0), "");
        let refused = vec![vec![vec![Said::Refused as u8]]];
        let why = read(refused, vec![keys]).await.unwrap_err();
        assert!(why.contains("refuses this client"), "{why}");
        let without = "this node has no sealed link";
        let without = Err((WireStatus::PreconditionFailed, without.to_owned()));
        let server = Server::with([without]);
        let why = server.read_by(By::Link(fetcher().await)).await;
        assert!(why.unwrap_err().contains("no sealed link"));
        assert_eq!(server.asked(), ["read_sealed_keys"]);
    }
}
