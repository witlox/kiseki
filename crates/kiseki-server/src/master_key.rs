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
//! | `KISEKI_MASTER_KEY_POLL_SECS` | How often a node asks the keyserver for its epochs (default 30, GH #358) |
//!
//! **Rotation (GH #358, I-K6).** A node holds every epoch the keyserver
//! retains, not only the current one: the current epoch seals, every held
//! epoch opens. At boot it fetches them all; afterwards a watch mirrors
//! the keyserver's list every `KISEKI_MASTER_KEY_POLL_SECS`, adding new
//! epochs, promoting the current one and dropping epochs the keyserver no
//! longer retains (explicit cutover). If the keyserver cannot be reached
//! the node keeps the keys it holds.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::master_keys::{MasterKeyRing, MasterKeySlot};
use kiseki_keymanager::keyserver_client::{
    fetch_master_key_epochs, KeyserverClientConfig, MasterKeyEpochs,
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
async fn try_once(source: &MasterKeySource) -> Result<Option<MasterKeyRing>, String> {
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
            advance(None, update).map(Some)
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
/// The keyserver's current epoch is neither held nor fetched.
pub fn advance(
    held: Option<&MasterKeyRing>,
    update: MasterKeyEpochs,
) -> Result<MasterKeyRing, String> {
    let MasterKeyEpochs {
        current,
        retained,
        fetched,
        ..
    } = update;
    let mut ring = held.cloned();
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

/// `KISEKI_MASTER_KEY_POLL_SECS`, default 30 s, at least 1 s.
#[must_use]
pub fn poll_interval_from_env() -> Duration {
    std::env::var("KISEKI_MASTER_KEY_POLL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_POLL, |s| Duration::from_secs(s.max(1)))
}

/// After the node holds its keys: every `interval`, mirror the
/// keyserver's epochs into `slot` (GH #358). `on_promote` runs with the
/// new current key whenever the sealing epoch changes. Only for a
/// keyserver source; an unreachable keyserver leaves the slot as it is.
pub fn spawn_rotation_watch(
    source: &MasterKeySource,
    slot: MasterKeySlot,
    interval: Duration,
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
                Ok(update) => advance(Some(&held), update),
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
pub async fn acquire_at_boot(source: &MasterKeySource, wait: Duration) -> Option<MasterKeyRing> {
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
        match try_once(source).await {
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
    install: Arc<dyn Fn(MasterKeyRing) + Send + Sync>,
) {
    if matches!(source, MasterKeySource::Unconfigured(_)) {
        return;
    }
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            match try_once(&source).await {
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
        MasterKeyEpochs {
            profile: String::new(),
            current: KeyEpoch(current),
            retained: retained.iter().map(|e| KeyEpoch(*e)).collect(),
            fetched: fetched.iter().map(|e| k(*e)).collect(),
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

    #[test]
    fn an_undelivered_current_epoch_is_an_error_not_a_silent_keep() {
        let held = advance(None, update(1, &[1], &[1])).unwrap();
        assert!(advance(Some(&held), update(2, &[1, 2], &[])).is_err());
    }
}
