//! The client's end of a sealed link (ADR-056): a connection without TLS, over which the
//! ciphertext comes for a ticket that a node gave over TLS.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::OrgId;
use kiseki_proto::attestation::{sent_within, Answer, CxiAttestationEnvelope, Ticket};
use rustls::sign::Signer;
use rustls::SignatureScheme;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::tls_files::{Reader, TlsFiles};

/// As long as a ticket is good.
const GOOD_FOR: Duration = Duration::from_secs(10);
/// How long to wait before a ticket is presented again.
const AGAIN_AFTER: Duration = Duration::from_secs(1);
/// A node checks nothing but the ticket on a link that is open, so it answers at once. If the link is
/// dead, there is time for a new one.
const OPEN_ANSWERS_WITHIN: Duration = Duration::from_secs(3);

/// Why a ticket gave nothing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ends {
    /// Another ticket can.
    AskAnew(String),
    /// None will.
    ForGood(String),
}

/// What proves to a node of which tenant this client is.
pub(crate) struct Proof {
    /// The certificate, and those between it and the CA's.
    pub(crate) chain: Vec<Vec<u8>>,
    /// The tenant, as the certificate names it.
    pub(crate) name: String,
    /// Of the certificate's key.
    signer: Box<dyn Signer>,
}

impl Proof {
    /// `None`: a sealed link takes no such key.
    pub(crate) fn of(
        chain: Vec<Vec<u8>>,
        name: String,
        key: &dyn rustls::sign::SigningKey,
    ) -> Option<Self> {
        let signer = key.choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])?;
        Some(Self {
            chain,
            name,
            signer,
        })
    }

    fn for_ticket(self, nonce: Ticket) -> Result<Vec<u8>, String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_err(|e| e.to_string())?.as_millis();
        let issued_at_ms = u64::try_from(now).map_err(|e| e.to_string())?;
        let signed = CxiAttestationEnvelope::signed(&self.name, issued_at_ms, &nonce);
        let signature = self.signer.sign(&signed).map_err(|e| e.to_string())?;
        let envelope = CxiAttestationEnvelope {
            cert_chain_der: self.chain,
            canonical_san: self.name,
            issued_at_ms,
            nonce,
            signature,
        };
        Ok(envelope.write())
    }
}

/// Fetches from one node after the other.
pub struct Fetcher {
    files: Reader,
    /// Where the last ticket was good. The next one may be presented on the same link.
    open: Option<(String, TcpStream)>,
}

impl Fetcher {
    /// As the tenant of the certificate in `files`.
    ///
    /// # Errors
    /// The files cannot be used, or the key is not one that a sealed link takes.
    pub async fn new(files: TlsFiles, tenant: OrgId) -> Result<Self, String> {
        let files = Reader::new(files, tenant);
        files.clone().proof().await.map_err(|e| e.to_string())?;
        Ok(Self { files, open: None })
    }

    /// What `ticket` stands for at `address`: pieces as long as `lens` says.
    pub(crate) async fn fetch(
        &mut self,
        address: &str,
        ticket: Ticket,
        lens: &[usize],
    ) -> Result<Vec<Vec<u8>>, Ends> {
        let until = Instant::now() + GOOD_FOR;
        let same = self.open.take().filter(|(at, _)| at == address);
        if let Some((_, mut link)) = same {
            // The node may have closed it, or the certificate is over: then a new one, which
            // also gets a better answer.
            let said = tokio::time::timeout(OPEN_ANSWERS_WITHIN, present(&mut link, &ticket));
            if matches!(said.await, Ok(Ok(Some(Answer::Taken)))) {
                return self.takes(address, link, lens).await;
            }
        }
        loop {
            // Anew for each link: its time is part of it.
            let sent = self.files.clone().proof().await;
            let sent = sent.map_err(|e| e.to_string());
            let sent = match sent.and_then(|proof| proof.for_ticket(ticket)) {
                Ok(sent) => sent,
                // One file may be replaced, and the other not yet. That does not take long, and
                // with files that stay wrong there is no use in more keys.
                Err(why) if Instant::now() + AGAIN_AFTER >= until => {
                    return Err(Ends::ForGood(why))
                }
                Err(_) => {
                    tokio::time::sleep(AGAIN_AFTER).await;
                    continue;
                }
            };
            let why = match connect(address, &sent, until).await {
                Ok((link, Some(Answer::Taken))) => return self.takes(address, link, lens).await,
                Ok((_, Some(Answer::Unknown))) => {
                    return Err(Ends::AskAnew("the ticket is not good any more".into()))
                }
                Ok((_, Some(Answer::Refused))) => {
                    return Err(Ends::ForGood(format!(
                        "the sealed link at {address} refuses this client: see whether its \
                         certificate is valid now, and whether the clocks of both agree. The \
                         node counts why in kiseki_native_sealed_link_refused_total"
                    )))
                }
                Ok((_, None)) => {
                    return Err(Ends::ForGood(format!(
                        "what answers at {address} is no sealed link"
                    )))
                }
                Ok((_, Some(Answer::NotNow))) => {
                    "it says to come again later: too many links or checks, or failures before"
                        .to_owned()
                }
                Err(why) => why.to_string(),
            };
            let why = format!("the sealed link at {address}: {why}");
            if Instant::now() + AGAIN_AFTER >= until {
                return Err(Ends::AskAnew(why));
            }
            tokio::time::sleep(AGAIN_AFTER).await;
        }
    }

    async fn takes(
        &mut self,
        address: &str,
        mut link: TcpStream,
        lens: &[usize],
    ) -> Result<Vec<Vec<u8>>, Ends> {
        let bytes = lens.iter().map(|len| *len as u64).sum();
        let pieces = async {
            let mut pieces = Vec::with_capacity(lens.len());
            for len in lens {
                let mut piece = vec![0; *len];
                link.read_exact(&mut piece).await?;
                pieces.push(piece);
            }
            Ok::<_, std::io::Error>(pieces)
        };
        let pieces = tokio::time::timeout(sent_within(bytes), pieces).await;
        let pieces = pieces.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()));
        let pieces =
            pieces.map_err(|e| Ends::AskAnew(format!("the sealed link at {address}: {e}")))?;
        self.open = Some((address.to_owned(), link));
        Ok(pieces)
    }
}

/// A new link, and what the node says on it to who sends `envelope`.
async fn connect(
    address: &str,
    envelope: &[u8],
    until: Instant,
) -> std::io::Result<(TcpStream, Option<Answer>)> {
    let connected = async {
        let mut link = TcpStream::connect(address).await?;
        link.set_nodelay(true)?;
        let answer = present(&mut link, envelope).await?;
        Ok((link, answer))
    };
    let connected = tokio::time::timeout_at(until, connected).await;
    connected.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

/// `None`: the node says something that is no answer.
async fn present(link: &mut TcpStream, sent: &[u8]) -> std::io::Result<Option<Answer>> {
    link.write_all(sent).await?;
    Ok(Answer::of(link.read_u8().await?))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use kiseki_proto::attestation::Head;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    pub(crate) const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

    /// The files of a client whose key is of this kind.
    pub(crate) fn files(
        dir: &std::path::Path,
        kind: &'static rcgen::SignatureAlgorithm,
    ) -> TlsFiles {
        let key = rcgen::KeyPair::generate_for(kind).unwrap();
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        let name = format!("spiffe://kiseki/tenant/{}", TENANT.0);
        let name = rcgen::SanType::URI(name.try_into().unwrap());
        params.subject_alt_names.push(name);
        let cert = params.self_signed(&key).unwrap().pem();
        let (cert_file, key_file) = (dir.join("cert"), dir.join("key"));
        std::fs::write(&cert_file, cert).unwrap();
        std::fs::write(&key_file, key.serialize_pem()).unwrap();
        let ca = Some(cert_file.clone());
        let files = TlsFiles::of(ca, Some(cert_file), Some(key_file));
        files.unwrap().unwrap()
    }

    /// A node that says one thing after the other to what is presented, each on its link: a
    /// link ends where its list does.
    pub(crate) struct Node {
        pub(crate) address: String,
        /// The tickets that it was shown, and whether by an envelope.
        pub(crate) shown: Arc<Mutex<Vec<(u8, bool)>>>,
    }

    impl Node {
        pub(crate) async fn says(links: Vec<Vec<Vec<u8>>>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let shown = Arc::<Mutex<Vec<_>>>::default();
            let seen = Arc::clone(&shown);
            tokio::spawn(async move {
                for answers in VecDeque::from(links) {
                    let (mut link, _) = listener.accept().await.unwrap();
                    for (n, answer) in answers.iter().enumerate() {
                        let ticket = if n == 0 {
                            envelope(&mut link).await.nonce
                        } else {
                            let mut ticket = [0; 32];
                            if link.read_exact(&mut ticket).await.is_err() {
                                break;
                            }
                            ticket
                        };
                        seen.lock().unwrap().push((ticket[0], n == 0));
                        link.write_all(answer).await.unwrap();
                    }
                }
            });
            Self { address, shown }
        }
    }

    /// What a client sends first. It is signed by its certificate's key.
    async fn envelope(link: &mut TcpStream) -> CxiAttestationEnvelope {
        let mut head = [0; Head::LEN];
        link.read_exact(&mut head).await.unwrap();
        let head = Head::read(&head).unwrap();
        let mut rest = vec![0; head.rest().unwrap()];
        link.read_exact(&mut rest).await.unwrap();
        let sent = CxiAttestationEnvelope::read(&head, &rest).unwrap();
        let signed =
            CxiAttestationEnvelope::signed(&sent.canonical_san, sent.issued_at_ms, &sent.nonce);
        // A point on P-256, as a certificate has it: a bit string of 66 bytes.
        let certificate = &sent.cert_chain_der[0];
        let at = certificate.windows(4).position(|is| is == [3, 66, 0, 4]);
        let key = &certificate[at.unwrap() + 3..][..65];
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let known = provider.signature_verification_algorithms.mapping;
        let mut known = known.iter();
        let ours = known.find(|(scheme, _)| *scheme == SignatureScheme::ECDSA_NISTP256_SHA256);
        let is_signed = |by: &&dyn rustls::pki_types::SignatureVerificationAlgorithm| {
            by.verify_signature(key, &signed, &sent.signature).is_ok()
        };
        assert!(ours.unwrap().1.iter().any(is_signed));
        sent
    }

    pub(crate) async fn fetcher() -> Fetcher {
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(files(dir.path(), &rcgen::PKCS_ECDSA_P256_SHA256), TENANT);
        let fetcher = fetcher.await.unwrap();
        // The files are read for each link.
        std::mem::forget(dir);
        fetcher
    }

    const TAKEN: [u8; 3] = [0, 5, 6];
    const NOT_NOW: u8 = Answer::NotNow as u8;
    const UNKNOWN: u8 = Answer::Unknown as u8;
    const REFUSED: u8 = Answer::Refused as u8;

    #[tokio::test]
    async fn a_link_is_used_again_and_replaced_when_it_has_ended() {
        let node = Node::says(vec![
            vec![TAKEN.to_vec(), TAKEN.to_vec(), vec![REFUSED]],
            vec![TAKEN.to_vec()],
            vec![TAKEN.to_vec()],
        ])
        .await;
        let mut fetcher = fetcher().await;
        for n in 1..5 {
            let got = fetcher.fetch(&node.address, [n; 32], &[1, 0, 1]).await;
            assert_eq!(got, Ok(vec![vec![5], vec![], vec![6]]), "{n}");
        }
        let shown = node.shown.lock().unwrap().clone();
        let third = [(3, false), (3, true)];
        assert_eq!(shown[..2], [(1, true), (2, false)]);
        assert_eq!((&shown[2..4], shown[4]), (&third[..], (4, true)));
    }

    #[tokio::test]
    async fn a_ticket_is_shown_to_the_node_that_gave_it() {
        let first = Node::says(vec![vec![TAKEN.to_vec(), vec![UNKNOWN]]]).await;
        let second = Node::says(vec![vec![TAKEN.to_vec()]]).await;
        let mut fetcher = fetcher().await;
        for (n, node) in [(1, &first), (2, &second)] {
            let got = fetcher.fetch(&node.address, [n; 32], &[2]).await;
            assert_eq!(got, Ok(vec![vec![5, 6]]));
            assert_eq!(*node.shown.lock().unwrap(), [(n, true)]);
        }
        assert_eq!(*first.shown.lock().unwrap(), [(1, true)]);
    }

    /// The same ticket again at "not now", another one when it is over, none after a refusal.
    #[tokio::test]
    async fn each_answer_says_what_to_do() {
        let node = Node::says(vec![
            vec![vec![NOT_NOW]],
            vec![TAKEN.to_vec()],
            vec![vec![UNKNOWN]],
            vec![vec![REFUSED]],
            vec![vec![77]],
            vec![TAKEN[..2].to_vec()],
        ])
        .await;
        let mut fetcher = fetcher().await;
        let mut said = Vec::new();
        for n in 1..6 {
            let got = fetcher.fetch(&node.address, [n; 32], &[2]).await;
            said.push(match got {
                Ok(pieces) => pieces.concat(),
                Err(Ends::AskAnew(_)) => b"anew".to_vec(),
                Err(Ends::ForGood(_)) => b"no".to_vec(),
            });
        }
        assert_eq!(said, [&[5, 6][..], b"anew", b"no", b"no", b"anew"]);
        let shown = node.shown.lock().unwrap().clone();
        assert_eq!(
            shown.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [1, 1, 2, 3, 4, 5]
        );
        assert!(shown.iter().all(|(_, by_envelope)| *by_envelope));
    }

    #[tokio::test]
    async fn a_ticket_is_presented_for_as_long_as_it_is_good() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        let mut fetcher = fetcher().await;
        tokio::time::pause();
        let began = Instant::now();
        let got = fetcher.fetch(&address, [1; 32], &[2]).await;
        let Err(Ends::AskAnew(why)) = got else {
            panic!("nobody is there");
        };
        assert!(why.contains(&address) && why.contains("refused"), "{why}");
        let took = began.elapsed();
        assert!(
            took >= Duration::from_secs(8) && took <= GOOD_FOR,
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn a_key_that_no_link_takes_is_told_before_anything_is_asked() {
        for kind in [&rcgen::PKCS_ECDSA_P384_SHA384, &rcgen::PKCS_ED25519] {
            let dir = tempfile::tempdir().unwrap();
            let why = Fetcher::new(files(dir.path(), kind), TENANT).await;
            let why = why.err().unwrap();
            assert!(why.contains("P-256"), "{why}");
        }
    }

    /// Nothing ends the connection, and nothing comes. A new one works.
    #[tokio::test]
    async fn a_link_that_went_dead_is_replaced() {
        let node = Node::says(vec![vec![TAKEN.to_vec()], vec![TAKEN.to_vec()]]).await;
        let mut fetcher = fetcher().await;
        fetcher
            .fetch(&node.address, [1; 32], &[2])
            .await
            .expect("the first");
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let there = TcpStream::connect(dead.local_addr().unwrap()).await;
        fetcher.open = Some((node.address.clone(), there.unwrap()));
        let began = Instant::now();
        let got = fetcher.fetch(&node.address, [2; 32], &[2]).await;
        assert_eq!(got, Ok(vec![vec![5, 6]]));
        let took = began.elapsed();
        assert!(took >= OPEN_ANSWERS_WITHIN && took < GOOD_FOR, "{took:?}");
    }

    /// Content that stops coming.
    #[tokio::test]
    async fn what_does_not_come_to_an_end_is_asked_for_anew() {
        let (there, mut here) = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let there = TcpStream::connect(listener.local_addr().unwrap()).await;
            (there.unwrap(), listener.accept().await.unwrap().0)
        };
        here.write_all(&[5]).await.unwrap();
        let mut fetcher = fetcher().await;
        tokio::time::pause();
        let began = Instant::now();
        let got = fetcher.takes("here:1", there, &[2]).await;
        let Err(Ends::AskAnew(why)) = got else {
            panic!("there is only one byte");
        };
        assert!(why.contains("here:1"), "{why}");
        assert_eq!(began.elapsed().as_secs(), 10);
        assert!(fetcher.open.is_none());
    }

    /// A certificate and its key are two files, and are replaced one after the other.
    #[tokio::test]
    async fn files_that_are_being_replaced_are_read_again() {
        let kind = &rcgen::PKCS_ECDSA_P256_SHA256;
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (mine, _) = (files(dir.path(), kind), files(other.path(), kind));
        let mut fetcher = Fetcher::new(mine.clone(), TENANT).await.unwrap();
        std::fs::copy(other.path().join("cert"), dir.path().join("cert")).unwrap();
        let why = Fetcher::new(mine, TENANT).await.err().unwrap();
        assert!(why.contains("not the key of the certificate"), "{why}");
        let node = Node::says(vec![vec![TAKEN.to_vec()]]).await;
        let replaced = async {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            std::fs::copy(other.path().join("key"), dir.path().join("key")).unwrap();
        };
        let whole = fetcher.fetch(&node.address, [1; 32], &[2]);
        let (got, ()) = tokio::join!(whole, replaced);
        assert_eq!(got, Ok(vec![vec![5, 6]]));
        assert_eq!(node.shown.lock().unwrap().len(), 1);
        // If they stay wrong there is no use in another ticket.
        std::fs::remove_file(dir.path().join("key")).unwrap();
        fetcher.open = None;
        let began = Instant::now();
        let got = fetcher.fetch(&node.address, [2; 32], &[2]).await;
        let Err(Ends::ForGood(why)) = got else {
            panic!("there is no key");
        };
        assert!(why.contains("key") && !why.contains("link at"), "{why}");
        assert!(began.elapsed() <= GOOD_FOR);
    }
}
