//! `kiseki-client nfs-certificate`: the certificate with which a machine says over NFS who it
//! is (ADR-059 D3).
//!
//! The machine makes it itself, for a key of its own. What counts in it is the pass that the
//! cluster gave for that key and for whom the token names. Whoever mounts NFS over TLS,
//! `tlshd` with Linux, shows it to the cluster.

use std::io::{Error, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::OrgId;
use kiseki_control::rights_text::escaped;
use kiseki_proto::v1::native::GetNfsPassResponse;
use kiseki_transport::nfs_pass::NFS_PASS;
use rcgen::{CertificateParams, DnType, KeyPair, PublicKeyData, SanType};

use crate::native_remote::NativeRemoteGateway;

/// The name of the private key's file.
pub const KEY: &str = "nfs.key";
/// The name of the certificate's file.
pub const CERTIFICATE: &str = "nfs.crt";
/// The name of the file that says for whom the certificate is.
pub const WHO: &str = "nfs.who";

/// How often it is looked whether it is time for a new certificate. The clock can jump, and a
/// machine can sleep.
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// A key is far shorter.
const MAX_BYTES: u64 = 64 * 1024;

/// Who gives passes: the cluster.
#[async_trait::async_trait]
pub trait GivesPasses: Send + Sync {
    /// A pass for the key `public` and for whom the client's token names now.
    ///
    /// # Errors
    /// Why not, for a person to read.
    async fn pass(
        &self,
        public: Vec<u8>,
        seconds: Option<u64>,
    ) -> Result<GetNfsPassResponse, String>;
}

/// A tenant's connection to the cluster.
pub struct OfTenant(pub NativeRemoteGateway, pub OrgId);

#[async_trait::async_trait]
impl GivesPasses for OfTenant {
    async fn pass(
        &self,
        public: Vec<u8>,
        seconds: Option<u64>,
    ) -> Result<GetNfsPassResponse, String> {
        self.0.nfs_pass(self.1, public, seconds).await
    }
}

/// A certificate as it was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// Whom it names: `SUBJECT of ISSUER`.
    pub who: String,
    /// When it was made.
    from: SystemTime,
    /// It counts until then.
    until: SystemTime,
}

impl Written {
    /// How long it counted when it was made.
    #[must_use]
    pub fn life(&self) -> Duration {
        self.until.duration_since(self.from).unwrap_or_default()
    }

    /// A third of its time is left, or less; or the clock says that it is not made yet.
    fn is_old(&self, now: SystemTime) -> bool {
        let left = self.until.duration_since(now).unwrap_or_default();
        left <= self.life() / 3 || now < self.from
    }
}

/// The files in a directory.
pub struct NfsCertificate<G> {
    gives: G,
    dir: PathBuf,
    seconds: Option<u64>,
}

impl<G: GivesPasses> NfsCertificate<G> {
    /// Finds the key that is in `dir`, or makes one there.
    ///
    /// # Errors
    /// Neither can be done, or others can have the key.
    pub fn in_directory(gives: G, dir: PathBuf, seconds: Option<u64>) -> std::io::Result<Self> {
        key_in(&dir)?;
        Ok(Self {
            gives,
            dir,
            seconds,
        })
    }

    /// Asks for a pass for the key that is there now, and puts a certificate with it in the
    /// place of the one that is there. It has to be for the same identity: a mount of the
    /// kernel goes on, with what it has read, as whomever the certificate names.
    ///
    /// # Errors
    /// Why there is no new one. The old one is as it was.
    pub async fn renew(&self) -> Result<Written, String> {
        let key = key_in(&self.dir).map_err(|e| e.to_string())?;
        let public = key.subject_public_key_info();
        let given = self.gives.pass(public, self.seconds).await?;
        let from = SystemTime::now();
        let until = UNIX_EPOCH.checked_add(Duration::from_secs(given.expires));
        let until = until.ok_or("the cluster gives a pass without an end")?;
        let who = given.who.unwrap_or_default();
        let who = format!("{} of {}", escaped(&who.name), escaped(&who.issuer));
        self.is_for(&who)?;
        let made = certificate(&key, &given.pass, from, until);
        let pem = made.map_err(|e| format!("no certificate can be made with the pass: {e}"))?;
        // Another key may have been put there meanwhile.
        let now = key_in(&self.dir).map_err(|e| e.to_string())?;
        if now.public_key_raw() != key.public_key_raw() {
            return Err("the key was replaced just now".into());
        }
        place(&self.dir, CERTIFICATE, 0o644, pem.as_bytes(), Over::Old)
            .map_err(|e| e.to_string())?;
        Ok(Written { who, from, until })
    }

    /// Whether the certificate here is for `who`; the first one says for whom.
    fn is_for(&self, who: &str) -> Result<(), String> {
        let line = format!("{who}\n");
        let file = self.dir.join(WHO);
        match place(&self.dir, WHO, 0o600, line.as_bytes(), Over::Nothing) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            placed => return placed.map_err(|e| e.to_string()),
        }
        let is = read(&file).map_err(|e| about(&file, &e).to_string())?;
        if is == line {
            return Ok(());
        }
        Err(format!(
            "the certificate here is for {}, and the token names {who}. To change that, unmount, \
             remove {} and start again",
            is.trim_end().replace(char::is_control, "?"),
            file.display()
        ))
    }

    /// Renews the certificate for as long as this runs. `told` hears of each new one, and why
    /// there is none, once for as long as that is so.
    pub async fn keep(&self, mut now: Written, mut told: impl FnMut(Result<&Written, &str>)) {
        let mut wrong = None;
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if !now.is_old(SystemTime::now()) {
                continue;
            }
            match self.renew().await {
                Ok(new) => {
                    told(Ok(&new));
                    (now, wrong) = (new, None);
                }
                Err(why) => {
                    if wrong.as_ref() != Some(&why) {
                        told(Err(&why));
                    }
                    wrong = Some(why);
                }
            }
        }
    }
}

fn certificate(
    key: &KeyPair,
    pass: &str,
    from: SystemTime,
    until: SystemTime,
) -> Result<String, rcgen::Error> {
    let mut params = CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    let name = "kiseki NFS client";
    params.distinguished_name.push(DnType::CommonName, name);
    let pass = format!("{NFS_PASS}{pass}").as_str().try_into()?;
    params.subject_alt_names = vec![SanType::URI(pass)];
    // The cluster goes by the pass. A clock that is a little behind must not make others
    // refuse it.
    let before = from.checked_sub(Duration::from_secs(300));
    params.not_before = before.unwrap_or(UNIX_EPOCH).into();
    params.not_after = until.into();
    Ok(params.self_signed(key)?.pem())
}

/// `e`, with what it is about.
fn about(file: &Path, e: &Error) -> Error {
    Error::new(e.kind(), format!("{}: {e}", file.display()))
}

fn read(file: &Path) -> std::io::Result<String> {
    let mut text = String::new();
    let opened = std::fs::File::open(file)?;
    opened.take(MAX_BYTES).read_to_string(&mut text)?;
    Ok(text)
}

/// The user that this program runs as.
#[allow(unsafe_code)]
fn this_user() -> u32 {
    // SAFETY: it takes nothing, changes nothing and cannot fail.
    unsafe { libc::geteuid() }
}

/// The key in `file`, if it is of the user `of` alone.
fn read_key(file: &Path, of: u32) -> std::io::Result<KeyPair> {
    let read = || {
        let opened = std::fs::File::open(file)?;
        let is = opened.metadata()?;
        if is.uid() != of || is.permissions().mode() & 0o077 != 0 {
            return Err(Error::other(
                "others can read this key, or have put it here. Remove it and the certificate \
                 beside it: a new one is made then",
            ));
        }
        let mut pem = zeroize::Zeroizing::new(String::new());
        opened.take(MAX_BYTES).read_to_string(&mut pem)?;
        // Not in the words of the parser.
        KeyPair::from_pem(&pem).map_err(|_| Error::other("there is no key in it"))
    };
    read().map_err(|e| about(file, &e))
}

/// The key that is in `dir`, or a new one if there is none.
fn key_in(dir: &Path) -> std::io::Result<KeyPair> {
    match read_key(&dir.join(KEY), this_user()) {
        Err(e) if e.kind() == ErrorKind::NotFound => make_key(dir),
        read => read,
    }
}

/// Makes a key, unless another program has made one there meanwhile: then that one.
fn make_key(dir: &Path) -> std::io::Result<KeyPair> {
    let key = KeyPair::generate().map_err(Error::other)?;
    let pem = zeroize::Zeroizing::new(key.serialize_pem());
    match place(dir, KEY, 0o600, pem.as_bytes(), Over::Nothing) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => read_key(&dir.join(KEY), this_user()),
        placed => placed.map(|()| key),
    }
}

/// What a file may take the place of.
#[derive(Clone, Copy)]
enum Over {
    Nothing,
    Old,
}

/// Writes the file `name` in one step: whoever reads it sees all of it, or what was there.
fn place(dir: &Path, name: &str, mode: u32, what: &[u8], over: Over) -> std::io::Result<()> {
    let file = dir.join(name);
    // Programs in two containers can have one number.
    let new = dir.join(format!(".{name}.{}", uuid::Uuid::new_v4().simple()));
    let write = || {
        let mut to = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&new)?;
        // Whatever the umask took.
        to.set_permissions(PermissionsExt::from_mode(mode))?;
        to.write_all(what)?;
        to.sync_all()?;
        match over {
            Over::Old => std::fs::rename(&new, &file)?,
            Over::Nothing => std::fs::hard_link(&new, &file)?,
        }
        std::fs::File::open(dir)?.sync_all()
    };
    let written = write();
    let _ = std::fs::remove_file(&new);
    written.map_err(|e| about(&file, &e))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use kiseki_proto::v1::NamedByIssuer;
    use kiseki_transport::nfs_pass::{key_hash, shown_pass};

    use super::*;

    /// Gives a pass for each key, that says how many there were before.
    #[derive(Default)]
    struct Cluster {
        asked: Mutex<Vec<(Vec<u8>, Option<u64>)>>,
        refuses: Mutex<Option<String>>,
        life: AtomicU64,
        who: Mutex<&'static str>,
    }

    #[async_trait::async_trait]
    impl GivesPasses for &Cluster {
        async fn pass(
            &self,
            public: Vec<u8>,
            seconds: Option<u64>,
        ) -> Result<GetNfsPassResponse, String> {
            let mut asked = self.asked.lock().unwrap();
            asked.push((public, seconds));
            if let Some(why) = &*self.refuses.lock().unwrap() {
                return Err(why.clone());
            }
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            Ok(GetNfsPassResponse {
                pass: format!("pass-{}", asked.len()),
                expires: now.as_secs() + self.life.load(Ordering::Relaxed),
                who: Some(NamedByIssuer {
                    issuer: "https://login.example".into(),
                    name: (*self.who.lock().unwrap()).into(),
                }),
            })
        }
    }

    fn cluster() -> Cluster {
        let cluster = Cluster::default();
        cluster.life.store(3600, Ordering::Relaxed);
        *cluster.who.lock().unwrap() = "alice\n";
        cluster
    }

    fn mode(file: &Path) -> u32 {
        std::fs::metadata(file).unwrap().permissions().mode() & 0o7777
    }

    fn der(dir: &Path) -> Vec<u8> {
        let pem = std::fs::read(dir.join(CERTIFICATE)).unwrap();
        let first = rustls_pemfile::certs(&mut &*pem).next();
        first.unwrap().unwrap().to_vec()
    }

    #[tokio::test]
    async fn the_certificate_shows_the_pass_that_was_given_for_its_key() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        let dir = dir.path();
        let made = NfsCertificate::in_directory(&cluster, dir.into(), Some(900)).unwrap();
        let written = made.renew().await.unwrap();
        assert_eq!(written.who, "alice%0A of https://login.example");
        let life = written.life().as_secs();
        assert!((3590..=3600).contains(&life), "{life}");

        let (public, seconds) = cluster.asked.lock().unwrap()[0].clone();
        assert_eq!(seconds, Some(900));
        // As a node reads it.
        let shown = shown_pass(&der(dir)).unwrap().unwrap();
        assert_eq!(shown.pass, "pass-1");
        assert_eq!(shown.key, key_hash(&public));
        let ends = kiseki_transport::roles::valid_until_ms(&der(dir)).unwrap();
        let until = written.until.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(ends / 1000, until.as_secs());

        assert_eq!(mode(&dir.join(KEY)), 0o600);
        assert_eq!(mode(&dir.join(CERTIFICATE)), 0o644);
        let files = std::fs::read_dir(dir).unwrap().count();
        assert_eq!(files, 3, "something is left over");
        assert_eq!(mode(&dir.join(WHO)), 0o600);
    }

    /// ADR-059 D3: a mount outlives this program, and would go on as somebody else.
    #[tokio::test]
    async fn a_token_of_somebody_else_does_not_replace_it() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        let dir = dir.path();
        let start = || NfsCertificate::in_directory(&cluster, dir.into(), None).unwrap();
        start().renew().await.unwrap();
        *cluster.who.lock().unwrap() = "bob";
        let why = start().renew().await.unwrap_err();
        let says = "is for alice%0A of https://login.example, and the token names bob of";
        assert!(why.contains(says), "{why}");
        assert_eq!(shown_pass(&der(dir)).unwrap().unwrap().pass, "pass-1");
        // Unless somebody says so.
        std::fs::remove_file(dir.join(WHO)).unwrap();
        start().renew().await.unwrap();
        assert_eq!(shown_pass(&der(dir)).unwrap().unwrap().pass, "pass-3");
    }

    /// Somebody takes the key away before the cluster answers.
    struct Replaces<'a>(&'a Cluster, &'a Path);
    #[async_trait::async_trait]
    impl GivesPasses for Replaces<'_> {
        async fn pass(
            &self,
            public: Vec<u8>,
            seconds: Option<u64>,
        ) -> Result<GetNfsPassResponse, String> {
            std::fs::remove_file(self.1.join(KEY)).unwrap();
            self.0.pass(public, seconds).await
        }
    }

    /// Whoever replaces the key gets a certificate for the new one, also of a program that
    /// has run since before.
    #[tokio::test]
    async fn a_certificate_is_for_the_key_that_is_there() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        let dir = dir.path();
        let runs = NfsCertificate::in_directory(&cluster, dir.into(), None).unwrap();
        runs.renew().await.unwrap();
        let old = std::fs::read(dir.join(KEY)).unwrap();
        for file in [KEY, CERTIFICATE] {
            std::fs::remove_file(dir.join(file)).unwrap();
        }
        runs.renew().await.unwrap();
        assert_ne!(std::fs::read(dir.join(KEY)).unwrap(), old);
        let key = key_in(dir).unwrap().subject_public_key_info();
        assert_eq!(shown_pass(&der(dir)).unwrap().unwrap().key, key_hash(&key));

        // Also if it is replaced while the cluster is asked.
        let asks = Replaces(&cluster, dir);
        let late = NfsCertificate::in_directory(asks, dir.into(), None).unwrap();
        let why = late.renew().await.unwrap_err();
        assert!(why.contains("replaced"), "{why}");
        assert_eq!(shown_pass(&der(dir)).unwrap().unwrap().pass, "pass-2");
    }

    /// Somebody who puts their own key here would have the certificate that is made for it.
    #[test]
    fn a_key_of_another_user_is_not_used() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        NfsCertificate::in_directory(&cluster, dir.path().into(), None).unwrap();
        let file = dir.path().join(KEY);
        read_key(&file, this_user()).unwrap();
        let why = read_key(&file, this_user() + 1).unwrap_err().to_string();
        assert!(why.contains("have put it here"), "{why}");
    }

    #[tokio::test]
    async fn the_key_stays_and_the_certificate_is_replaced() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        let dir = dir.path();
        for _ in 0..2 {
            let made = NfsCertificate::in_directory(&cluster, dir.into(), None).unwrap();
            made.renew().await.unwrap();
        }
        let asked = cluster.asked.lock().unwrap().clone();
        assert_eq!(asked[0].0, asked[1].0);
        let shown = shown_pass(&der(dir)).unwrap().unwrap();
        assert_eq!(shown.pass, "pass-2");
        // A program that made a key at the same time finds the one that was first.
        let theirs = make_key(dir).unwrap();
        assert_eq!(theirs.subject_public_key_info(), asked[0].0);
    }

    #[tokio::test]
    async fn a_refusal_leaves_the_certificate_that_is_there() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        let dir = dir.path();
        let made = NfsCertificate::in_directory(&cluster, dir.into(), None).unwrap();
        made.renew().await.unwrap();
        *cluster.refuses.lock().unwrap() = Some("no".into());
        assert_eq!(made.renew().await, Err("no".into()));
        let shown = shown_pass(&der(dir)).unwrap().unwrap();
        assert_eq!(shown.pass, "pass-1");
    }

    #[test]
    fn a_key_that_others_can_read_is_not_used() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        let file = dir.path().join(KEY);
        let open = || {
            NfsCertificate::in_directory(&cluster, dir.path().into(), None)
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        open().unwrap();
        for bad in [0o640, 0o604, 0o660] {
            std::fs::set_permissions(&file, PermissionsExt::from_mode(bad)).unwrap();
            assert!(open().unwrap_err().contains("others can read"), "{bad:o}");
        }
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o600)).unwrap();
        open().unwrap();
        std::fs::write(&file, "secret").unwrap();
        let why = open().unwrap_err();
        assert!(why.ends_with("there is no key in it"), "{why}");
        // Nor is another one made in its place.
        assert_eq!(std::fs::read(&file).unwrap(), b"secret");
    }

    #[test]
    fn it_is_old_when_a_third_of_its_time_is_left() {
        let at = |s| UNIX_EPOCH + Duration::from_secs(s);
        let written = Written {
            who: String::new(),
            from: at(1000),
            until: at(1900),
        };
        assert!(!written.is_old(at(1000)));
        assert!(!written.is_old(at(1599)));
        assert!(written.is_old(at(1600)));
        assert!(written.is_old(at(9000)));
        assert!(written.is_old(at(999)), "the clock was put back");
    }

    #[tokio::test(start_paused = true)]
    async fn it_is_renewed_in_time_and_after_a_refusal() {
        let (dir, cluster) = (tempfile::tempdir().unwrap(), cluster());
        let made = NfsCertificate::in_directory(&cluster, dir.path().into(), None).unwrap();
        // Old at once: the clock of the wall does not go on in this test.
        cluster.life.store(0, Ordering::Relaxed);
        let first = made.renew().await.unwrap();
        *cluster.refuses.lock().unwrap() = Some("no".into());
        let mut told = Vec::new();
        let keep = made.keep(first, |new| {
            told.push(new.map(|_| ()).map_err(str::to_owned));
            if told.len() == 1 {
                // It is asked again without a word, until it is given.
                assert_eq!(cluster.asked.lock().unwrap().len(), 2);
            }
        });
        let ends_refusal = async {
            tokio::time::sleep(LOOK_EVERY * 4 + Duration::from_secs(1)).await;
            *cluster.refuses.lock().unwrap() = None;
            cluster.life.store(3600, Ordering::Relaxed);
            tokio::time::sleep(LOOK_EVERY * 10).await;
        };
        tokio::select! {
            () = keep => unreachable!(),
            () = ends_refusal => {}
        }
        assert_eq!(told, [Err("no".to_owned()), Ok(())]);
        // The first, four refused, and one that is not old.
        assert_eq!(cluster.asked.lock().unwrap().len(), 6);
    }
}
