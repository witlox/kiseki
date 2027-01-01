//! The system master key on a storage node (GH #109).
//!
//! The key comes from the system key manager, `kiseki-keyserver`
//! (ADR-007 amendment 2026-12-16), over mTLS with this node's `fabric`
//! certificate. Decided 2026-12-15/16 (#109 escalation):
//!
//! - **Fail closed.** At boot the node tries for
//!   `KISEKI_MASTER_KEY_BOOT_WAIT_SECS` (default 45 s). If it has no key
//!   by then it still comes up, but not ready: `/health` answers 503,
//!   every read and write refuses with a typed `ServiceUnavailable`, and
//!   a background task keeps trying.
//! - **Memory only.** The key is never written to disk by this module.
//! - **The fixed development key** (`[0x42; 32]`) is used only when
//!   `KISEKI_DEV_INSECURE_MASTER_KEY=1` is set and no keyserver is
//!   configured, and it is logged at error level on every boot.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `KISEKI_KEYSERVER_ADDRS` | `host:port,…` of the keyservers' `KeyManagerService` |
//! | `KISEKI_KEYSERVER_CA_PATH`, `_CERT_PATH`, `_KEY_PATH` | Client certificate for the keyserver (must carry `spiffe://cluster/fabric/<id>`); default: the node's `KISEKI_CA_PATH` / `KISEKI_CERT_PATH` / `KISEKI_KEY_PATH` |
//! | `KISEKI_MASTER_KEY_BOOT_WAIT_SECS` | How long boot waits for the key (default 45) |
//! | `KISEKI_DEV_INSECURE_MASTER_KEY` | `1` = development only: use a fixed, public key |
//! | `KISEKI_MASTER_KEY_POLL_SECS` | How often a node asks the keyserver for its epochs (default 30, at most 300, GH #358) |
//!
//! **Rotation (GH #358, I-K6).** A node holds every epoch the keyserver
//! retains, not only the current one: the current epoch seals, every held
//! epoch opens. At boot it fetches them all; afterwards a watch mirrors
//! the keyserver's list every `KISEKI_MASTER_KEY_POLL_SECS`, adding new
//! epochs, promoting the current one and dropping epochs the keyserver no
//! longer retains (explicit cutover). It never goes back to an earlier
//! epoch, whichever keyserver answers. If the keyserver cannot be reached
//! the node keeps the keys it holds.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::locks::LockOrDie as _;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::hkdf::master_key_check;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::master_keys::{MasterKeyRing, MasterKeySlot};
use kiseki_keymanager::keyserver_client::{
    fetch_master_key_epochs, KeyserverClientConfig, MasterKeyEpochs, Retiring,
};

use crate::config::TlsFiles;

/// The public development key. Never used unless
/// `KISEKI_DEV_INSECURE_MASTER_KEY=1` and no keyserver is configured.
const DEV_INSECURE_KEY: [u8; 32] = [0x42; 32];

/// Default boot wait for the key.
const DEFAULT_BOOT_WAIT: Duration = Duration::from_secs(45);
/// Default interval between epoch checks (GH #358).
const DEFAULT_POLL: Duration = Duration::from_secs(30);

/// Where this node's master key comes from.
#[derive(Debug, Clone)]
pub enum MasterKeySource {
    /// The key manager, over mTLS.
    Keyserver(KeyserverClientConfig),
    /// The fixed development key (explicit opt-in only).
    DevInsecure,
    /// Nothing usable configured; the node stays keyless and not ready.
    Unconfigured(String),
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

impl MasterKeySource {
    /// Read the source from the environment, falling back to the node's
    /// own TLS files for the keyserver client certificate.
    #[must_use]
    pub fn from_env(node_tls: Option<&TlsFiles>) -> Self {
        let addrs: Vec<String> = std::env::var("KISEKI_KEYSERVER_ADDRS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
            .collect();
        let dev = std::env::var("KISEKI_DEV_INSECURE_MASTER_KEY").as_deref() == Ok("1");
        if addrs.is_empty() {
            return if dev {
                Self::DevInsecure
            } else {
                Self::Unconfigured(
                    "KISEKI_KEYSERVER_ADDRS is not set (and KISEKI_DEV_INSECURE_MASTER_KEY is not 1)"
                        .into(),
                )
            };
        }
        if dev {
            tracing::warn!("KISEKI_DEV_INSECURE_MASTER_KEY ignored: a keyserver is configured");
        }
        let explicit = (
            env_path("KISEKI_KEYSERVER_CA_PATH"),
            env_path("KISEKI_KEYSERVER_CERT_PATH"),
            env_path("KISEKI_KEYSERVER_KEY_PATH"),
        );
        let (ca_path, cert_path, key_path) = match (explicit, node_tls) {
            ((Some(ca), Some(cert), Some(key)), _) => (ca, cert, key),
            ((None, None, None), Some(t)) => {
                (t.ca_path.clone(), t.cert_path.clone(), t.key_path.clone())
            }
            ((None, None, None), None) => {
                return Self::Unconfigured(
                    "KISEKI_KEYSERVER_ADDRS is set but this node has no client certificate \
                     (set KISEKI_KEYSERVER_CA_PATH/_CERT_PATH/_KEY_PATH or the node TLS files)"
                        .into(),
                )
            }
            _ => {
                return Self::Unconfigured(
                    "set all of KISEKI_KEYSERVER_CA_PATH, _CERT_PATH and _KEY_PATH, or none".into(),
                )
            }
        };
        Self::Keyserver(KeyserverClientConfig {
            addrs,
            ca_path,
            cert_path,
            key_path,
        })
    }
}

/// `KISEKI_MASTER_KEY_BOOT_WAIT_SECS`, default 45 s.
#[must_use]
pub fn boot_wait_from_env() -> Duration {
    std::env::var("KISEKI_MASTER_KEY_BOOT_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(DEFAULT_BOOT_WAIT, Duration::from_secs)
}

/// One attempt. `Ok(None)` for an unconfigured source.
async fn try_once(
    source: &MasterKeySource,
    latest: &LatestEpoch,
) -> Result<Option<MasterKeyRing>, String> {
    match source {
        MasterKeySource::Keyserver(cfg) => {
            let update = fetch_master_key_epochs(cfg, &[]).await?;
            // D26c-ii: the profile is per cluster, keyservers included. A
            // node does not run against a key group of another profile.
            let own = kiseki_common::profile::Profile::from_env()
                .unwrap_or(kiseki_common::profile::Profile::Production);
            if let Err(why) = keygroup_profile_verdict(&update.profile, own) {
                tracing::error!("{why}; exiting");
                std::process::exit(1);
            }
            let ring = advance(None, update)?;
            latest.reaches(&ring).map_err(|e| e.to_string())?;
            Ok(Some(ring))
        }
        MasterKeySource::DevInsecure => Ok(Some(MasterKeyRing::single(SystemMasterKey::new(
            DEV_INSECURE_KEY,
            KeyEpoch(1),
        )))),
        MasterKeySource::Unconfigured(_) => Ok(None),
    }
}

/// D26c-iii (I-O10): the fixed, public development master key
/// (`KISEKI_DEV_INSECURE_MASTER_KEY=1`) is refused under the production
/// profile. Every tenant's data sealed under it is readable by anyone.
///
/// # Errors
/// `DevInsecure` under production.
pub fn dev_key_verdict(
    source: &MasterKeySource,
    profile: kiseki_common::profile::Profile,
) -> Result<(), String> {
    if matches!(source, MasterKeySource::DevInsecure) && profile.is_production() {
        return Err(
            "KISEKI_DEV_INSECURE_MASTER_KEY=1 selects a fixed, public key: refused \
                    under the production profile (set KISEKI_PROFILE=dev|test, or configure \
                    KISEKI_KEYSERVER_ADDRS) (D26c-iii)"
                .into(),
        );
    }
    Ok(())
}

/// D26c-ii: whether a node of profile `own` may use a key group that
/// reported `reported`. An empty report (a keyserver that predates the
/// field) is accepted.
///
/// # Errors
/// The key group reported another profile.
pub fn keygroup_profile_verdict(
    reported: &str,
    own: kiseki_common::profile::Profile,
) -> Result<(), String> {
    if reported.is_empty() || reported == own.name() {
        return Ok(());
    }
    Err(format!(
        "this node runs KISEKI_PROFILE={} but its key group's profile is {reported}; the \
         profile is per cluster, keyservers included (D26c-ii)",
        own.name()
    ))
}

/// The ring after the keyserver reported `update`: `held` plus the keys
/// just fetched, sealing under the reported current epoch, without the
/// epochs the keyserver no longer retains.
///
/// # Errors
/// The keyserver's current epoch is neither held nor fetched; it is before the
/// node's own; or the keyserver has another key under an epoch that the node
/// holds (both `I-K6`: it was restored from an older state).
pub fn advance(
    held: Option<&MasterKeyRing>,
    update: MasterKeyEpochs,
) -> Result<MasterKeyRing, String> {
    let MasterKeyEpochs {
        current,
        retained,
        fetched,
        checks,
        ..
    } = update;
    let mut ring = held.cloned();
    if let Some(held) = held {
        // The latest that it holds: while its disk is full it seals under an
        // earlier one (`next_ring`).
        let own = held.epochs().last().copied();
        let own = own.unwrap_or_else(|| held.current_epoch());
        if current.0 < own.0 {
            return Err(goes_back(current.0, own.0));
        }
        for (epoch, check) in &checks {
            let Some(key) = held.get(*epoch) else {
                continue;
            };
            if master_key_check(&key).map_err(|e| e.to_string())?[..] != check[..] {
                return Err(another_key(epoch.0));
            }
        }
    }
    for k in fetched {
        ring = Some(match ring {
            Some(r) => r.with(k),
            None => MasterKeyRing::single(k),
        });
    }
    let ring = ring.ok_or("the keyserver returned no master key")?;
    let ring = ring.promote(current).ok_or_else(|| {
        format!(
            "the keyserver's current epoch {} was not delivered",
            current.0
        )
    })?;
    Ok(ring.retain(&retained))
}

fn goes_back(now: u64, latest: u64) -> String {
    format!(
        "the keyserver's current epoch is {now}, and this node knows {latest} already: the \
         keyservers lag, or were restored from a backup that is too old, or this node's data is \
         of another cluster. Restore a newer backup, and do not rotate before that (I-K6)"
    )
}

fn another_key(epoch: u64) -> String {
    format!(
        "the keyserver has another key under epoch {epoch} than this node: the keyservers were \
         restored from a backup that is too old, and rotated since, or this node's data is of \
         another cluster. What was sealed under epoch {epoch} needs its own key: restore a newer \
         backup (I-K6)"
    )
}

/// Why a node may not seal under a ring's current epoch.
#[derive(Debug)]
pub enum Unfit {
    /// The keys are from an older state of the keyservers.
    Keys(String),
    /// The node's own disk did not take the epoch.
    Disk(String),
}

impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keys(why) => f.write_str(why),
            Self::Disk(why) => write!(
                f,
                "the keyservers answered, but this node's own disk does not take the epoch: {why}"
            ),
        }
    }
}

/// The file of [`LatestEpoch`] in the data directory.
const LATEST_EPOCH: &str = "latest-key-epoch";

/// The latest epoch that this node has sealed under, and which key it had, kept
/// on its disk. After a restart the keyservers may lag or have been restored,
/// and the node seals under no earlier epoch and under no other key of the same
/// one (I-K6, ADR-003 "A node never goes back"). The file does not hold the key,
/// only its [`master_key_check`].
#[derive(Debug)]
pub struct LatestEpoch {
    /// `None`: a node without a data directory keeps nothing.
    at: Option<PathBuf>,
    latest: std::sync::Mutex<Option<(KeyEpoch, [u8; 16])>>,
}

/// `<epoch> <check in hex>`.
fn parse_latest(text: &str) -> Option<(KeyEpoch, [u8; 16])> {
    let (epoch, check) = text.trim().split_once(' ')?;
    let check = u128::from_str_radix(check, 16).ok()?;
    Some((KeyEpoch(epoch.parse().ok()?), check.to_be_bytes()))
}

impl LatestEpoch {
    /// As the node in `dir` left it.
    ///
    /// # Errors
    /// The file is there and cannot be read: it may say a later epoch.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        let at = dir.join(LATEST_EPOCH);
        let named = |why: String| std::io::Error::other(format!("{}: {why}", at.display()));
        let latest = match std::fs::read_to_string(&at) {
            Ok(text) => {
                let read = parse_latest(&text);
                Some(read.ok_or_else(|| named("no epoch with the check of its key".into()))?)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(named(e.to_string())),
        };
        Ok(Self {
            at: Some(at),
            latest: std::sync::Mutex::new(latest),
        })
    }

    /// Of a node that keeps no data.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            at: None,
            latest: std::sync::Mutex::new(None),
        }
    }

    /// The node may seal under `ring`'s current epoch, and has it on its disk
    /// that it did.
    ///
    /// # Errors
    /// The node has sealed under a later one or under another key of the latest,
    /// or its disk does not take it.
    pub fn reaches(&self, ring: &MasterKeyRing) -> Result<(), Unfit> {
        let check = |key: &SystemMasterKey| {
            master_key_check(key).map_err(|e| Unfit::Keys(format!("check of a master key: {e}")))
        };
        let now = ring.current_epoch();
        let mut latest = self.latest.lock().lock_or_die("master_key.latest_epoch");
        if let Some((epoch, its)) = *latest {
            if now.0 < epoch.0 {
                return Err(Unfit::Keys(goes_back(now.0, epoch.0)));
            }
            if let Some(key) = ring.get(epoch) {
                if check(&key)? != its {
                    return Err(Unfit::Keys(another_key(epoch.0)));
                }
            }
            if now == epoch {
                return Ok(());
            }
        }
        let its = check(&ring.current())?;
        if let Some(at) = &self.at {
            let text = format!("{} {:032x}\n", now.0, u128::from_be_bytes(its));
            kiseki_common::durable_file::replace(at, text.as_bytes())
                .map_err(|e| Unfit::Disk(format!("{}: {e}", at.display())))?;
        }
        *latest = Some((now, its));
        Ok(())
    }
}

/// A keyserver takes a node for gone that has not asked for so long (ADR-003, "Destroying the
/// key"), so none may ask more rarely.
const POLL_AT_MOST: u64 = 300;

/// `KISEKI_MASTER_KEY_POLL_SECS`, default 30 s, 1 s to 5 minutes.
#[must_use]
pub fn poll_interval_from_env() -> Duration {
    std::env::var("KISEKI_MASTER_KEY_POLL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_POLL, poll_of)
}

fn poll_of(secs: u64) -> Duration {
    Duration::from_secs(secs.clamp(1, POLL_AT_MOST))
}

/// The ring of a running node after `update`. If its disk does not take the new
/// epoch, it goes on sealing under the old one, and opens what others sealed
/// under the new one.
fn next_ring(
    held: &MasterKeyRing,
    update: MasterKeyEpochs,
    latest: &LatestEpoch,
) -> Result<MasterKeyRing, String> {
    let next = advance(Some(held), update)?;
    match latest.reaches(&next) {
        Ok(()) => Ok(next),
        Err(e @ Unfit::Disk(_)) => {
            tracing::error!(error = %e, "going on under the epoch before");
            Ok(held.clone().opening_also(&next))
        }
        Err(e @ Unfit::Keys(_)) => Err(e.to_string()),
    }
}

/// After the node holds its keys: every `interval`, mirror the
/// keyserver's epochs into `slot` (GH #358). `on_promote` runs with the
/// new current key whenever the sealing epoch changes. `retiring` gets what is asked for
/// of the older ones, and `status` all that is said of it. Only for a
/// keyserver source; an unreachable keyserver leaves the slot as it is.
pub fn spawn_rotation_watch(
    source: &MasterKeySource,
    slot: MasterKeySlot,
    latest: Arc<LatestEpoch>,
    interval: Duration,
    (retiring, status): (
        tokio::sync::watch::Sender<Option<Retiring>>,
        Arc<crate::reseal::count::KeyStatus>,
    ),
    on_promote: Arc<dyn Fn(&SystemMasterKey) + Send + Sync>,
) {
    let MasterKeySource::Keyserver(cfg) = source.clone() else {
        return;
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            // Before the first key arrives the background acquisition
            // owns the slot.
            let Some(held) = slot.load_full() else {
                continue;
            };
            let next = match fetch_master_key_epochs(&cfg, &held.epochs()).await {
                Ok(update) => {
                    let wanted = update.retiring;
                    let said = update.retirement.clone().map(Arc::new);
                    next_ring(&held, update, &latest).inspect(|_| {
                        retiring.send_if_modified(|now| std::mem::replace(now, wanted) != wanted);
                        status.said.store(said);
                        let now = kiseki_control::iam::wall_clock_ms();
                        status
                            .heard_ms
                            .store(now, std::sync::atomic::Ordering::Relaxed);
                    })
                }
                Err(e) => Err(e),
            };
            match next {
                Ok(next)
                    if next.epochs() == held.epochs()
                        && next.current_epoch() == held.current_epoch() => {}
                Ok(next) => {
                    let promoted = next.current_epoch() != held.current_epoch();
                    tracing::info!(
                        current = next.current_epoch().0,
                        epochs = ?next.epochs().iter().map(|e| e.0).collect::<Vec<_>>(),
                        "system master key epochs changed (GH #358)"
                    );
                    let current = next.current();
                    slot.store(Some(Arc::new(next)));
                    if promoted {
                        on_promote(&current);
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "master key epoch check failed; keeping the keys held");
                }
            }
        }
    });
}

/// Boot: try for up to `wait`. `None` means the node comes up keyless.
pub async fn acquire_at_boot(
    source: &MasterKeySource,
    latest: &LatestEpoch,
    wait: Duration,
) -> Option<MasterKeyRing> {
    match source {
        MasterKeySource::DevInsecure => {
            tracing::error!(
                "KISEKI_DEV_INSECURE_MASTER_KEY=1: sealing data under a FIXED, PUBLIC \
                 development key. Anyone can decrypt it. Never use this outside development (GH #109)."
            );
        }
        MasterKeySource::Unconfigured(why) => {
            tracing::error!(
                reason = %why,
                "no system master key source: this node will refuse all data (GH #109)"
            );
            return None;
        }
        MasterKeySource::Keyserver(cfg) => {
            tracing::info!(keyservers = ?cfg.addrs, "fetching the system master key");
        }
    }
    let deadline = Instant::now() + wait;
    let mut backoff = Duration::from_millis(250);
    loop {
        match try_once(source, latest).await {
            Ok(Some(k)) => {
                tracing::info!(
                    epoch = k.current_epoch().0,
                    held = k.epochs().len(),
                    "system master key obtained"
                );
                return Some(k);
            }
            Ok(None) => return None,
            Err(e) if Instant::now() + backoff < deadline => {
                tracing::warn!(error = %e, "system master key not yet available; retrying");
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    waited = ?wait,
                    "no system master key at boot: coming up NOT READY and refusing data; \
                     retrying in the background (GH #109)"
                );
                return None;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// After a keyless boot: keep trying, and call `install` once with the
/// key. Does nothing for an unconfigured source.
pub fn spawn_background_acquisition(
    source: MasterKeySource,
    latest: Arc<LatestEpoch>,
    install: Arc<dyn Fn(MasterKeyRing) + Send + Sync>,
) {
    if matches!(source, MasterKeySource::Unconfigured(_)) {
        return;
    }
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            match try_once(&source, &latest).await {
                Ok(Some(k)) => {
                    tracing::info!(
                        epoch = k.current_epoch().0,
                        "system master key obtained; node ready"
                    );
                    install(k);
                    return;
                }
                Ok(None) => return,
                Err(e) => {
                    tracing::warn!(error = %e, "system master key still unavailable; retrying");
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
    });
}

/// A random key that stands in, before the real key arrives, only for
/// derivations that must exist at boot (native signing keys, the pNFS
/// layout MAC). It never seals data — the gateway refuses without the
/// real key — and is replaced, not rotated, when the real key arrives,
/// so nothing minted under it outlives that moment.
///
/// # Panics
/// If the system CSPRNG fails.
#[must_use]
pub fn ephemeral_boot_key() -> SystemMasterKey {
    let mut m = [0u8; 32];
    aws_lc_rs::rand::fill(&mut m).expect("CSPRNG");
    SystemMasterKey::new(m, KeyEpoch(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_asks_for_its_keys_at_least_every_five_minutes() {
        let secs = |n| poll_of(n).as_secs();
        assert_eq!(
            [0, 1, 30, 300, 301, 86_400].map(secs),
            [1, 1, 30, 300, 300, 300]
        );
    }

    /// D26c-iii: production refuses the development key; dev and test run it.
    #[test]
    fn production_refuses_the_development_key() {
        use kiseki_common::profile::Profile;
        let dev = MasterKeySource::DevInsecure;
        assert!(dev_key_verdict(&dev, Profile::Production).is_err());
        assert!(dev_key_verdict(&dev, Profile::Test).is_ok());
        assert!(dev_key_verdict(&dev, Profile::Dev).is_ok());
        let none = MasterKeySource::Unconfigured("x".into());
        assert!(dev_key_verdict(&none, Profile::Production).is_ok());
    }

    /// D26c-ii: a node runs only against a key group of its own profile;
    /// a keyserver that reports none is accepted.
    #[test]
    fn a_node_refuses_a_key_group_of_another_profile() {
        use kiseki_common::profile::Profile;
        assert!(keygroup_profile_verdict("test", Profile::Test).is_ok());
        assert!(keygroup_profile_verdict("", Profile::Production).is_ok());
        assert!(keygroup_profile_verdict("dev", Profile::Production).is_err());
        assert!(keygroup_profile_verdict("production", Profile::Test).is_err());
    }

    fn k(e: u64) -> SystemMasterKey {
        SystemMasterKey::new([u8::try_from(e).unwrap_or(0); 32], KeyEpoch(e))
    }

    fn update(current: u64, retained: &[u64], fetched: &[u64]) -> MasterKeyEpochs {
        let of = |e: &u64| (KeyEpoch(*e), master_key_check(&k(*e)).unwrap().to_vec());
        MasterKeyEpochs {
            profile: String::new(),
            checks: retained.iter().map(of).collect(),
            current: KeyEpoch(current),
            retained: retained.iter().map(|e| KeyEpoch(*e)).collect(),
            fetched: fetched.iter().map(|e| k(*e)).collect(),
            retiring: None,
            retirement: None,
        }
    }

    fn epochs(r: &MasterKeyRing) -> Vec<u64> {
        r.epochs().iter().map(|e| e.0).collect()
    }

    #[test]
    fn boot_holds_every_retained_epoch_and_seals_under_the_current_one() {
        let r = advance(None, update(2, &[1, 2], &[1, 2])).unwrap();
        assert_eq!((r.current_epoch().0, epochs(&r)), (2, vec![1, 2]));
    }

    #[test]
    fn a_rotation_adds_and_promotes_and_keeps_the_old_epoch() {
        let held = advance(None, update(1, &[1], &[1])).unwrap();
        let r = advance(Some(&held), update(2, &[1, 2], &[2])).unwrap();
        assert_eq!((r.current_epoch().0, epochs(&r)), (2, vec![1, 2]));
    }

    #[test]
    fn a_cut_over_epoch_is_dropped() {
        let held = advance(None, update(2, &[1, 2], &[1, 2])).unwrap();
        let r = advance(Some(&held), update(2, &[2], &[])).unwrap();
        assert_eq!(epochs(&r), vec![2]);
    }

    /// I-K6: a keyserver that lags, or was restored, answers from an older
    /// state. The node says so, and keeps what it holds.
    #[test]
    fn an_answer_from_an_older_state_is_refused() {
        let held = advance(None, update(2, &[1, 2], &[1, 2])).unwrap();
        let e = advance(Some(&held), update(1, &[1], &[])).unwrap_err();
        assert!(e.contains("knows 2 already"), "{e}");
    }

    /// Another key under the number that `k(e)` has.
    fn other(e: u64) -> SystemMasterKey {
        SystemMasterKey::new([99; 32], KeyEpoch(e))
    }

    /// I-K6: restored from an older backup and rotated since, the keyservers
    /// have another key under an epoch that the node holds.
    #[test]
    fn another_key_under_a_held_epoch_is_refused() {
        let held = advance(None, update(2, &[1, 2], &[1, 2])).unwrap();
        for current in [2, 3] {
            let mut u = update(current, &[1, 2, 3], &[3]);
            u.checks[1].1 = master_key_check(&other(2)).unwrap().to_vec();
            let e = advance(Some(&held), u).unwrap_err();
            assert!(e.contains("another key under epoch 2"), "{e}");
        }
        let mut old = update(3, &[1, 2, 3], &[3]);
        old.checks.clear();
        assert!(advance(Some(&held), old).is_ok(), "an older keyserver");
    }

    /// The same after a restart, when only the disk knows which key it was.
    #[test]
    fn another_key_under_the_latest_epoch_is_refused_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open = || LatestEpoch::open(dir.path()).unwrap();
        open().reaches(&MasterKeyRing::single(k(2))).unwrap();
        let rotated_again = MasterKeyRing::single(other(2)).with(k(3));
        for ring in [MasterKeyRing::single(other(2)), rotated_again] {
            let e = open().reaches(&ring).unwrap_err().to_string();
            assert!(e.contains("another key under epoch 2"), "{e}");
        }
        let kept = std::fs::read_to_string(dir.path().join(LATEST_EPOCH)).unwrap();
        assert!(kept.starts_with("2 "), "{kept}");
        open()
            .reaches(&MasterKeyRing::single(k(2)).with(k(3)))
            .unwrap();
        open().reaches(&MasterKeyRing::single(k(3))).unwrap();
    }

    /// A node whose disk is full still opens what the others seal under the new
    /// epoch, and seals under the old one until its disk takes the new one.
    #[test]
    fn a_disk_that_does_not_take_the_epoch_keeps_no_key_away() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        std::fs::create_dir(&gone).unwrap();
        let latest = LatestEpoch::open(&gone).unwrap();
        let held = MasterKeyRing::single(k(1));
        latest.reaches(&held).unwrap();
        std::fs::remove_dir_all(&gone).unwrap();
        let held = next_ring(&held, update(2, &[1, 2], &[2]), &latest).unwrap();
        assert_eq!((held.current_epoch().0, epochs(&held)), (1, vec![1, 2]));
        // An answer from before the new epoch does not take its key away.
        let older = next_ring(&held, update(1, &[1], &[]), &latest);
        assert!(older.unwrap_err().contains("knows 2 already"));
        std::fs::create_dir(&gone).unwrap();
        let held = next_ring(&held, update(2, &[1, 2], &[]), &latest).unwrap();
        assert_eq!((held.current_epoch().0, epochs(&held)), (2, vec![1, 2]));
    }

    /// I-K6: after a restart too, a node seals under no epoch before its latest.
    #[test]
    fn a_node_that_restarts_does_not_go_back() {
        let dir = tempfile::tempdir().unwrap();
        let ring = |e: u64| MasterKeyRing::single(k(e));
        LatestEpoch::open(dir.path())
            .unwrap()
            .reaches(&ring(3))
            .unwrap();
        let again = LatestEpoch::open(dir.path()).unwrap();
        assert!(again.reaches(&ring(2)).is_err());
        again.reaches(&ring(3)).unwrap();
        again.reaches(&ring(4)).unwrap();
        assert!(again.reaches(&ring(3)).is_err(), "without a restart");
        assert!(LatestEpoch::open(dir.path())
            .unwrap()
            .reaches(&ring(3))
            .is_err());
    }

    /// What cannot be read may say a later epoch.
    #[test]
    fn a_latest_epoch_that_cannot_be_read_is_not_none() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["x", "3", "3 x", ""] {
            std::fs::write(dir.path().join(LATEST_EPOCH), text).unwrap();
            let e = LatestEpoch::open(dir.path()).unwrap_err().to_string();
            assert!(e.contains(LATEST_EPOCH), "{e}");
        }
    }

    #[test]
    fn an_undelivered_current_epoch_is_an_error_not_a_silent_keep() {
        let held = advance(None, update(1, &[1], &[1])).unwrap();
        assert!(advance(Some(&held), update(2, &[1, 2], &[])).is_err());
    }
}
