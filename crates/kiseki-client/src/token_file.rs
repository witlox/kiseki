//! The token of the tenant's identity provider with which a client says who it
//! is, beside the tenant's certificate (ADR-059 D3, I-Acc1).
//!
//! Whoever runs the client writes it to a file and renews it there, as
//! Kubernetes does with a service account's. Nothing here checks it: that is
//! the cluster's part.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};
use parking_lot::RwLock;

/// How often the file is read again. A token has to be renewed at least this
/// long before the old one expires.
pub const READ_EVERY: Duration = Duration::from_secs(10);

/// How long the first reading may take: the file can be on a file system that
/// does not answer.
const READ_LIMIT: Duration = Duration::from_secs(10);

/// The cluster takes none that is longer.
const MAX_BYTES: u64 = 8 * 1024;

/// Whom a token is of. Two tokens of one identity differ in their times.
#[derive(Clone, PartialEq, Eq)]
struct Whose {
    issuer: String,
    subject: String,
}

/// A token as it was in the file.
pub(crate) struct Token {
    text: String,
    whose: Whose,
    /// Counts from 1, up by one for each that took the place of another.
    turn: u64,
}

impl Token {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn turn(&self) -> u64 {
        self.turn
    }

    /// Never in the words of a parser: they quote what they were given.
    fn of(text: &[u8], turn: u64) -> Result<Self, &'static str> {
        let text = std::str::from_utf8(text).map_err(|_| "it is no text")?;
        let text = text.trim();
        let mut parts = text.split('.');
        let (Some(_), Some(says), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("it is no signed token");
        };
        let says = BASE64_URL_SAFE_NO_PAD.decode(says).ok();
        let says = says.and_then(|says| serde_json::from_slice::<serde_json::Value>(&says).ok());
        let says = says.ok_or("what it says cannot be read")?;
        let said = |claim: &str| Some(says.get(claim)?.as_str()?.to_owned());
        let whose = said("iss").zip(said("sub"));
        let (issuer, subject) = whose.ok_or("it does not say whose it is")?;
        let whose = Whose { issuer, subject };
        let text = text.to_owned();
        Ok(Self { text, whose, turn })
    }
}

/// See the module.
pub struct TokenFile {
    file: PathBuf,
    now: RwLock<Arc<Token>>,
    turn: AtomicU64,
    /// Why the file could not be used when it was read last.
    wrong: RwLock<Option<String>>,
}

/// Without the token.
impl std::fmt::Debug for TokenFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut shown = f.debug_struct("TokenFile");
        shown.field("file", &self.file).finish_non_exhaustive()
    }
}

impl TokenFile {
    /// Reads the token, and from then on again every [`READ_EVERY`] for as long
    /// as the result is there. The client stays who it is now: a token of
    /// somebody else that comes into the file later is not used, since what the
    /// client has read already it may show to that one no more than to others.
    ///
    /// # Errors
    /// The file cannot be read within ten seconds, or has no token in it.
    pub async fn open(file: PathBuf) -> std::io::Result<Arc<Self>> {
        let read = tokio::task::spawn_blocking({
            let file = file.clone();
            move || read(&file)
        });
        let read = tokio::time::timeout(READ_LIMIT, read).await;
        let text = read.map_err(|_| {
            let why = format!("{}: no answer", file.display());
            std::io::Error::new(std::io::ErrorKind::TimedOut, why)
        })???;
        let token = Token::of(&text, 1)
            .map_err(|why| std::io::Error::other(format!("{}: {why}", file.display())))?;
        let opened = Arc::new(Self {
            file,
            now: RwLock::new(Arc::new(token)),
            turn: AtomicU64::new(1),
            wrong: RwLock::default(),
        });
        let held = Arc::downgrade(&opened);
        tokio::spawn(async move {
            let mut last = None;
            loop {
                tokio::time::sleep(READ_EVERY).await;
                let Some(held) = held.upgrade() else {
                    return;
                };
                // One that hangs keeps one thread, and the old token stays.
                let again = move || {
                    let again = held.read_again();
                    *held.wrong.write() = again.clone().err();
                    again
                };
                let again = tokio::task::spawn_blocking(again).await;
                let wrong = again.unwrap_or_else(|_| Err("reading it failed".to_owned()));
                let wrong = wrong.err();
                if let Some(why) = wrong.as_ref().filter(|_| wrong != last) {
                    tracing::warn!(why, "the token file: the token read before stays in use");
                }
                last = wrong;
            }
        });
        Ok(opened)
    }

    /// The token to show now.
    pub(crate) fn now(&self) -> Arc<Token> {
        Arc::clone(&self.now.read())
    }

    /// The turn of [`Self::now`].
    pub(crate) fn turn(&self) -> u64 {
        self.turn.load(Ordering::Acquire)
    }

    /// Why there is no newer one than [`Self::now`], if the file was read and is no good.
    pub(crate) fn wrong(&self) -> Option<String> {
        self.wrong.read().clone()
    }

    fn read_again(&self) -> Result<(), String> {
        let named = |why: &dyn std::fmt::Display| format!("{}: {why}", self.file.display());
        let text = read(&self.file).map_err(|e| e.to_string())?;
        let old = self.now();
        let new = Token::of(&text, old.turn + 1).map_err(|why| named(&why))?;
        if new.whose != old.whose {
            return Err(named(&"it is of another identity than this client's"));
        }
        if new.text != old.text {
            let turn = new.turn;
            *self.now.write() = Arc::new(new);
            self.turn.store(turn, Ordering::Release);
        }
        Ok(())
    }
}

fn read(file: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let named = |e: std::io::Error| {
        let why = format!("{}: {e}", file.display());
        std::io::Error::new(e.kind(), why)
    };
    let mut text = Vec::new();
    let opened = std::fs::File::open(file).map_err(named)?;
    let read = opened.take(MAX_BYTES + 1).read_to_end(&mut text);
    if read.map_err(named)? as u64 > MAX_BYTES {
        return Err(named(std::io::Error::other("too long for a token")));
    }
    Ok(text)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn held(text: &str) -> TokenFile {
        TokenFile {
            file: PathBuf::from("token"),
            now: RwLock::new(Arc::new(Token::of(text.as_bytes(), 1).ok().unwrap())),
            turn: AtomicU64::new(1),
            wrong: RwLock::default(),
        }
    }

    impl TokenFile {
        /// As if the file had been read again.
        pub(crate) fn becomes(&self, text: &str, turn: u64) {
            *self.now.write() = Arc::new(Token::of(text.as_bytes(), turn).ok().unwrap());
            self.turn.store(turn, Ordering::Release);
        }
    }

    fn token(says: &str, signature: &str) -> String {
        let part = |text: &str| BASE64_URL_SAFE_NO_PAD.encode(text);
        format!("{}.{}.{signature}", part("{}"), part(says))
    }

    pub(crate) fn of(subject: &str, signature: &str) -> String {
        token(
            &format!(r#"{{"iss":"https://a","sub":"{subject}"}}"#),
            signature,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_that_is_renewed_in_the_file_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, of("alice", "one") + "\n").unwrap();
        let tokens = TokenFile::open(file.clone()).await.unwrap();
        assert_eq!(tokens.now().text(), of("alice", "one"));
        assert_eq!(tokens.turn(), 1);

        let becomes = |text: String, turn| {
            let (file, tokens) = (file.clone(), Arc::clone(&tokens));
            async move {
                std::fs::write(&file, text).unwrap();
                tokio::time::sleep(READ_EVERY).await;
                // Reading is done on another thread, which no clock here moves.
                for _ in 0..1000 {
                    if tokens.turn() == turn {
                        break;
                    }
                    tokio::task::spawn_blocking(|| {
                        std::thread::sleep(Duration::from_millis(1));
                    })
                    .await
                    .unwrap();
                }
                (tokens.turn(), tokens.now().text().to_owned())
            }
        };
        assert_eq!(
            becomes(of("alice", "two"), 2).await,
            (2, of("alice", "two"))
        );
    }

    #[test]
    fn a_client_does_not_become_somebody_else() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        let tokens = TokenFile {
            file: file.clone(),
            ..held(&of("alice", "one"))
        };
        let other_issuer = token(r#"{"iss":"https://b","sub":"alice"}"#, "one");
        for wrong in [of("bob", "one"), other_issuer, String::new(), "a.b".into()] {
            std::fs::write(&file, &wrong).unwrap();
            let why = tokens.read_again().unwrap_err();
            assert!(wrong.is_empty() || !why.contains(&wrong), "{why}");
            assert_eq!(tokens.now().text(), of("alice", "one"));
            assert_eq!(tokens.turn(), 1);
        }
        std::fs::remove_file(&file).unwrap();
        assert!(tokens.read_again().is_err());
        std::fs::write(&file, of("alice", "one")).unwrap();
        assert_eq!(tokens.read_again(), Ok(()));
        assert_eq!(tokens.turn(), 1, "the same token again");
        std::fs::write(&file, of("alice", "two")).unwrap();
        assert_eq!(tokens.read_again(), Ok(()));
        assert_eq!((tokens.turn(), tokens.now().turn()), (2, 2));
        assert!(!format!("{tokens:?}").contains(&of("alice", "two")));
    }

    #[test]
    fn a_file_without_a_token_is_no_token() {
        let long = "a".repeat(8 * 1024 + 1);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, long).unwrap();
        assert!(read(&file).is_err());
        for wrong in ["", "a.b.c", "a.b", "a.b.c.d", &token("{}", "x")] {
            assert!(Token::of(wrong.as_bytes(), 1).is_err(), "{wrong}");
        }
        let half = token(r#"{"iss":"https://a"}"#, "x");
        assert!(Token::of(half.as_bytes(), 1).is_err());
        assert!(Token::of(&[0xff], 1).is_err());
    }
}
